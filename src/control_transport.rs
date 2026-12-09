use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use rand::random;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::{
    io::{self, BufReader, ErrorKind, Read, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    thread,
    time::Duration,
};
use url::Url;

use crate::control_line_read::{
    read_line_limited, LineOutcome, MAX_CONTROL_MESSAGE_BYTES,
};

const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HTTP_HANDSHAKE_BYTES: usize = 16 * 1024;
/// 单次 TCP 拨号的超时上限。
///
/// `TcpStream::connect` 不接受超时, 对端不可达时 (VPN 掉线 / 防火墙静默丢包)
/// 它会一直挂在 connect 上, 用户看到的只是"命令卡住了", 拿不到任何错误去判断
/// 是网络问题还是 daemon 没起来。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// `ConnectionRefused` 之后的指数退避 (毫秒)。
///
/// 只覆盖 "daemon 刚重启 / 刚 listen 上" 这种瞬时窗口: 上一次拨号落在端口还没
/// bind 完成的瞬间, 退避一次就能连上。刻意只压 3 次 —— daemon 侧自己也有 bind
/// 重试窗口 (`[daemon].retry_seconds`), 两边叠加会变成十几秒的假死, 那比直接
/// 报错更难排查。refused 本身是立即返回的, 所以这段退避的最坏代价是 1.4s。
const CONNECT_RETRY_BACKOFF_MS: [u64; 3] = [200, 400, 800];
// phase 2 起,控制面已经允许 `@savefile` 承载单张 JPEG/base64 screenshot。
// 64 KiB 对这类 payload 明显不够,这里先把 phase 1 的单消息上限抬到 8 MiB。
// 这仍然是“单条消息有边界”的保守口径,只是从命令级文本扩到了单文件结果。
// 单消息上限的单一真相源在 control_line_read::MAX_CONTROL_MESSAGE_BYTES。
// 2026-10-06: 原先本文件的 MAX_MESSAGE_BYTES (8 MiB) 只守 websocket payload,
// TCP line / 控制端 stdin / shell 监听三条路径全部无界读 (BufRead::read_line),
// 一条超长消息就能把 daemon 读到内存耗尽。现在三条路径统一走 read_line_limited。

#[derive(Debug, Copy, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ControlTransportKind {
    #[default]
    Tcp,
    #[serde(rename = "websocket")]
    WebSocket,
}

pub(crate) enum ControlTransport {
    Tcp(TcpLineTransport),
    WebSocket(WebSocketTextTransport),
    Iroh(crate::control_iroh::IrohLineTransport),
}

pub(crate) enum ControlTransportWriter {
    Tcp(TcpLineWriter),
    WebSocket(WebSocketTextWriter),
    Iroh(crate::control_iroh::IrohLineWriter),
}

impl ControlTransport {
    pub fn connect_tcp(host: &str, port: u16) -> io::Result<Self> {
        let stream = connect_tcp_stream(host, port)?;
        Self::from_tcp_stream(stream)
    }

    /// `connect_tcp` + 只对 `ConnectionRefused` 的指数退避重试。
    ///
    /// 只重试 refused: 它是"这个端口此刻没人 listen"的确定结论, 对端一旦起来,
    /// 重拨就能成。TimedOut / NetworkUnreachable / AddrNotAvailable 都是路由或
    /// 主机层面的结论, 重拨只是把同一个失败多复述几遍, 还会把调用方的超时预算
    /// 白白吃掉。
    pub fn connect_tcp_with_retry(host: &str, port: u16) -> io::Result<Self> {
        let mut retried = 0usize;
        loop {
            let err = match Self::connect_tcp(host, port) {
                Ok(transport) => return Ok(transport),
                Err(err) => err,
            };

            let Some(backoff_ms) = CONNECT_RETRY_BACKOFF_MS.get(retried) else {
                return Err(err);
            };
            if !is_retryable_connect_error(err.kind()) {
                return Err(err);
            }

            log::debug!(
                "control 连接 {host}:{port} 被拒绝, 第 {} 次重拨前等待 {backoff_ms}ms: {err}",
                retried + 1
            );
            thread::sleep(Duration::from_millis(*backoff_ms));
            retried += 1;
        }
    }

    pub fn connect_websocket(raw_url: &str) -> io::Result<Self> {
        let request = WebSocketClientRequest::parse(raw_url)?;
        let mut stream = connect_tcp_stream(request.host.as_str(), request.port)?;
        write_client_handshake(&mut stream, &request)?;
        read_server_handshake(&mut stream, &request.expected_accept)?;
        Ok(Self::WebSocket(WebSocketTextTransport::new(stream, true)))
    }

    pub fn from_tcp_stream(stream: TcpStream) -> io::Result<Self> {
        Ok(Self::Tcp(TcpLineTransport::new(stream)?))
    }

    pub fn read_message(&mut self) -> io::Result<Option<String>> {
        match self {
            Self::Tcp(transport) => transport.read_message(),
            Self::WebSocket(transport) => transport.read_message(),
            Self::Iroh(transport) => transport.read_message(),
        }
    }

    pub fn write_message(&mut self, message: &str) -> io::Result<()> {
        match self {
            Self::Tcp(transport) => transport.write_message(message),
            Self::WebSocket(transport) => transport.write_message(message),
            Self::Iroh(transport) => transport.write_message(message),
        }
    }

    pub fn try_clone_writer(&self) -> io::Result<ControlTransportWriter> {
        match self {
            Self::Tcp(transport) => transport
                .try_clone_writer()
                .map(ControlTransportWriter::Tcp),
            Self::WebSocket(transport) => transport
                .try_clone_writer()
                .map(ControlTransportWriter::WebSocket),
            Self::Iroh(transport) => Ok(ControlTransportWriter::Iroh(transport.try_clone_writer())),
        }
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(transport) => transport.set_read_timeout(timeout),
            Self::WebSocket(transport) => transport.set_read_timeout(timeout),
            Self::Iroh(transport) => {
                transport.set_read_timeout(timeout);
                Ok(())
            }
        }
    }

    pub fn close(self) -> io::Result<()> {
        match self {
            Self::Tcp(transport) => transport.close(),
            Self::WebSocket(transport) => transport.close(),
            Self::Iroh(transport) => transport.close(),
        }
    }
}

impl ControlTransportWriter {
    pub fn write_message(&mut self, message: &str) -> io::Result<()> {
        match self {
            Self::Tcp(writer) => writer.write_message(message),
            Self::WebSocket(writer) => writer.write_message(message),
            Self::Iroh(writer) => writer.write_message(message),
        }
    }

    /// 从写侧把整条链路关掉。
    ///
    /// 读侧线程可能正阻塞在 `read_message` 上; 只有 shutdown 才能把它叫醒 ——
    /// 仅丢弃句柄不会打断已在进行的读 (端口转发收尾时需要这条)。
    pub fn shutdown(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(writer) => writer.writer.shutdown(Shutdown::Both),
            Self::WebSocket(writer) => writer.stream.shutdown(Shutdown::Both),
            Self::Iroh(writer) => {
                let _ = writer;
                Ok(())
            }
        }
    }
}

/// 带超时的 TCP 拨号。
///
/// 只能先解析地址再逐个 `connect_timeout`: 解析失败按原样上抛 —— 那是地址写错,
/// 重试没有意义。同一台主机解析出多个地址时按顺序试, 保留最后一个真实拨号错误,
/// 这样调用方看到的仍然是内核给出的那一句 (例如 `Connection refused`)。
fn connect_tcp_stream(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last_error = None;
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_error = Some(err),
        }
    }

    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("{host}:{port} 没有解析出任何 socket 地址"),
        )
    }))
}

/// 只有 `ConnectionRefused` 值得重拨。
///
/// 它是"端口此刻没有 listener"的确定信号, daemon 起来之后重拨必然能成;
/// 其余 kind 描述的是主机可达性/路由层的事实, 重拨只是把同一个错误重复几遍。
fn is_retryable_connect_error(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::ConnectionRefused)
}

pub fn accept_websocket_stream(mut stream: TcpStream) -> io::Result<ControlTransport> {
    let request = read_http_head(&mut stream)?;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut headers);
    parsed.parse(&request).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("websocket 请求握手无法解析: {err}"),
        )
    })?;

    let method = parsed
        .method
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "websocket 握手缺少 HTTP 方法"))?;
    if method != "GET" {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("websocket 握手必须使用 GET,实际是 {method}"),
        ));
    }

    let upgrade = header_value(parsed.headers, "Upgrade")?;
    if !upgrade.eq_ignore_ascii_case("websocket") {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "websocket 握手缺少 Upgrade: websocket",
        ));
    }

    let connection = header_value(parsed.headers, "Connection")?;
    if !connection
        .split(',')
        .map(str::trim)
        .any(|value| value.eq_ignore_ascii_case("upgrade"))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "websocket 握手缺少 Connection: Upgrade",
        ));
    }

    let version = header_value(parsed.headers, "Sec-WebSocket-Version")?;
    if version != "13" {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("phase 1 只支持 Sec-WebSocket-Version: 13,实际是 {version}"),
        ));
    }

    let key = header_value(parsed.headers, "Sec-WebSocket-Key")?;
    let accept = websocket_accept_value(key);

    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    stream.flush()?;

    Ok(ControlTransport::WebSocket(WebSocketTextTransport::new(
        stream, false,
    )))
}

pub(crate) struct TcpLineTransport {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    /// 读行状态 (半行累积 + 丢弃标记, 跨调用复用; 避免每行重新分配)
    line_state: crate::control_line_read::LineReadState,
}

pub(crate) struct TcpLineWriter {
    writer: TcpStream,
}

impl TcpLineTransport {
    fn new(stream: TcpStream) -> io::Result<Self> {
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            line_state: crate::control_line_read::LineReadState::new(),
        })
    }

    fn read_message(&mut self) -> io::Result<Option<String>> {
        loop {
            match read_line_limited(
                &mut self.reader,
                &mut self.line_state,
                MAX_CONTROL_MESSAGE_BYTES,
            )? {
                // 超限行: 已被消费丢弃, 流仍对齐 —— 记日志后继续服务,
                // 不终止连接 (可恢复的坏行 != 连接死亡)。
                LineOutcome::TooLong { consumed_bytes } => {
                    log::warn!(
                        "控制消息超过 {} 字节上限, 已丢弃 ({} 字节); 连接保持",
                        MAX_CONTROL_MESSAGE_BYTES,
                        consumed_bytes
                    );
                    continue;
                }
                LineOutcome::Eof => return Ok(None),
                LineOutcome::Line(line) => {
                    if line.is_empty() {
                        continue;
                    }
                    return Ok(Some(line));
                }
            }
        }
    }

    fn write_message(&mut self, message: &str) -> io::Result<()> {
        self.writer.write_all(message.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }

    fn try_clone_writer(&self) -> io::Result<TcpLineWriter> {
        Ok(TcpLineWriter {
            writer: self.writer.try_clone()?,
        })
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(timeout)
    }

    fn close(mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.shutdown(Shutdown::Both)
    }
}

impl TcpLineWriter {
    fn write_message(&mut self, message: &str) -> io::Result<()> {
        self.writer.write_all(message.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }
}

pub(crate) struct WebSocketTextTransport {
    stream: TcpStream,
    write_masked: bool,
}

pub(crate) struct WebSocketTextWriter {
    stream: TcpStream,
    write_masked: bool,
}

impl WebSocketTextTransport {
    fn new(stream: TcpStream, write_masked: bool) -> Self {
        Self {
            stream,
            write_masked,
        }
    }

    fn read_message(&mut self) -> io::Result<Option<String>> {
        loop {
            let frame = WebSocketFrame::read_from(&mut self.stream)?;

            match frame.opcode {
                WebSocketOpcode::Text => {
                    let text = String::from_utf8(frame.payload).map_err(|err| {
                        io::Error::new(
                            ErrorKind::InvalidData,
                            format!("websocket text frame 不是合法 UTF-8: {err}"),
                        )
                    })?;

                    if text.trim().is_empty() {
                        continue;
                    }

                    return Ok(Some(text));
                }
                WebSocketOpcode::Binary => {
                    let _ = WebSocketFrame::close(Vec::new())
                        .write_to(&mut self.stream, self.write_masked);
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "phase 1 websocket control 不支持 binary frame",
                    ));
                }
                WebSocketOpcode::Ping => {
                    WebSocketFrame::pong(frame.payload)
                        .write_to(&mut self.stream, self.write_masked)?;
                }
                WebSocketOpcode::Pong => {}
                WebSocketOpcode::Close => {
                    let _ = WebSocketFrame::close(frame.payload)
                        .write_to(&mut self.stream, self.write_masked);
                    return Ok(None);
                }
            }
        }
    }

    fn write_message(&mut self, message: &str) -> io::Result<()> {
        WebSocketFrame::text(message.as_bytes().to_vec())
            .write_to(&mut self.stream, self.write_masked)
    }

    fn try_clone_writer(&self) -> io::Result<WebSocketTextWriter> {
        Ok(WebSocketTextWriter {
            stream: self.stream.try_clone()?,
            write_masked: self.write_masked,
        })
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    fn close(mut self) -> io::Result<()> {
        let _ = WebSocketFrame::close(Vec::new()).write_to(&mut self.stream, self.write_masked);
        self.stream.shutdown(Shutdown::Both)
    }
}

impl WebSocketTextWriter {
    fn write_message(&mut self, message: &str) -> io::Result<()> {
        WebSocketFrame::text(message.as_bytes().to_vec())
            .write_to(&mut self.stream, self.write_masked)
    }
}

#[derive(Debug)]
struct WebSocketClientRequest {
    host: String,
    port: u16,
    host_header: String,
    request_target: String,
    nonce: String,
    expected_accept: String,
}

impl WebSocketClientRequest {
    fn parse(raw_url: &str) -> io::Result<Self> {
        let url = Url::parse(raw_url).map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("无效 websocket URL `{raw_url}`: {err}"),
            )
        })?;

        match url.scheme() {
            "ws" => {}
            "wss" => {
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "phase 1 websocket control 暂不支持 wss://",
                ))
            }
            scheme => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("不支持的 websocket URL scheme `{scheme}`"),
                ))
            }
        }

        let host = url
            .host_str()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "websocket URL 缺少 host"))?
            .to_owned();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "websocket URL 缺少可用端口"))?;
        let path = if url.path().is_empty() {
            "/"
        } else {
            url.path()
        };
        let request_target = match url.query() {
            Some(query) => format!("{path}?{query}"),
            None => path.to_owned(),
        };
        let host_header = if port == 80 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let nonce = BASE64_STANDARD.encode(random::<[u8; 16]>());
        let expected_accept = websocket_accept_value(&nonce);

        Ok(Self {
            host,
            port,
            host_header,
            request_target,
            nonce,
            expected_accept,
        })
    }
}

fn write_client_handshake(
    stream: &mut TcpStream,
    request: &WebSocketClientRequest,
) -> io::Result<()> {
    write!(
        stream,
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {}\r\n\r\n",
        request.request_target,
        request.host_header,
        request.nonce
    )?;
    stream.flush()
}

fn websocket_accept_value(key: &str) -> String {
    let mut digest = Sha1::new();
    digest.update(key.as_bytes());
    digest.update(WEBSOCKET_GUID.as_bytes());
    BASE64_STANDARD.encode(digest.finalize())
}

fn read_server_handshake(stream: &mut TcpStream, expected_accept: &str) -> io::Result<()> {
    let response = read_http_head(stream)?;
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut parsed = httparse::Response::new(&mut headers);
    parsed.parse(&response).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("websocket 响应握手无法解析: {err}"),
        )
    })?;

    let status = parsed
        .code
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "握手响应缺少状态码"))?;
    if status != 101 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("websocket 握手失败,响应状态不是 101: {status}"),
        ));
    }

    let accept_header = header_value(parsed.headers, "Sec-WebSocket-Accept")?;
    if accept_header != expected_accept {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "websocket 握手返回的 Sec-WebSocket-Accept 不匹配",
        ));
    }

    Ok(())
}

fn read_http_head(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 1024];

    loop {
        let bytes_read = stream.read(&mut chunk)?;
        if bytes_read == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "websocket 握手在头部结束前就断开了",
            ));
        }

        buffer.extend_from_slice(&chunk[..bytes_read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(buffer);
        }

        if buffer.len() > MAX_HTTP_HANDSHAKE_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "websocket 握手头过大",
            ));
        }
    }
}

fn header_value<'a>(headers: &'a [httparse::Header<'a>], name: &str) -> io::Result<&'a str> {
    let header = headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("websocket 握手缺少头: {name}"),
            )
        })?;

    std::str::from_utf8(header.value).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("websocket 头 `{name}` 不是合法 UTF-8: {err}"),
        )
    })
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum WebSocketOpcode {
    Text,
    Binary,
    Close,
    Ping,
    Pong,
}

struct WebSocketFrame {
    opcode: WebSocketOpcode,
    payload: Vec<u8>,
}

impl WebSocketFrame {
    fn text(payload: Vec<u8>) -> Self {
        Self {
            opcode: WebSocketOpcode::Text,
            payload,
        }
    }

    fn pong(payload: Vec<u8>) -> Self {
        Self {
            opcode: WebSocketOpcode::Pong,
            payload,
        }
    }

    fn close(payload: Vec<u8>) -> Self {
        Self {
            opcode: WebSocketOpcode::Close,
            payload,
        }
    }

    fn read_from(stream: &mut TcpStream) -> io::Result<Self> {
        let mut header = [0_u8; 2];
        stream.read_exact(&mut header)?;

        let fin = header[0] & 0b1000_0000 != 0;
        if !fin {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "phase 1 websocket control 不支持分片 frame",
            ));
        }

        let opcode = match header[0] & 0b0000_1111 {
            0x1 => WebSocketOpcode::Text,
            0x2 => WebSocketOpcode::Binary,
            0x8 => WebSocketOpcode::Close,
            0x9 => WebSocketOpcode::Ping,
            0xA => WebSocketOpcode::Pong,
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("phase 1 websocket control 不支持 opcode: {other:#x}"),
                ))
            }
        };

        let masked = header[1] & 0b1000_0000 != 0;
        let payload_len = read_payload_len(stream, header[1] & 0b0111_1111)?;
        if payload_len > MAX_CONTROL_MESSAGE_BYTES {
            return Err(io::Error::new(ErrorKind::InvalidData, "websocket 消息过大"));
        }

        let masking_key = if masked {
            let mut key = [0_u8; 4];
            stream.read_exact(&mut key)?;
            Some(key)
        } else {
            None
        };

        let mut payload = vec![0_u8; payload_len];
        stream.read_exact(&mut payload)?;

        if let Some(masking_key) = masking_key {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= masking_key[index % 4];
            }
        }

        Ok(Self { opcode, payload })
    }

    fn write_to(self, stream: &mut TcpStream, mask: bool) -> io::Result<()> {
        let opcode = match self.opcode {
            WebSocketOpcode::Text => 0x1,
            WebSocketOpcode::Binary => 0x2,
            WebSocketOpcode::Close => 0x8,
            WebSocketOpcode::Ping => 0x9,
            WebSocketOpcode::Pong => 0xA,
        };

        let mut header = vec![0b1000_0000 | opcode];
        write_payload_len(&mut header, self.payload.len(), mask)?;
        stream.write_all(&header)?;

        if mask {
            let masking_key = random::<[u8; 4]>();
            stream.write_all(&masking_key)?;

            let mut masked_payload = self.payload;
            for (index, byte) in masked_payload.iter_mut().enumerate() {
                *byte ^= masking_key[index % 4];
            }
            stream.write_all(&masked_payload)?;
        } else {
            stream.write_all(&self.payload)?;
        }

        stream.flush()
    }
}

fn read_payload_len(stream: &mut TcpStream, marker: u8) -> io::Result<usize> {
    match marker {
        value @ 0..=125 => Ok(value as usize),
        126 => {
            let mut extended = [0_u8; 2];
            stream.read_exact(&mut extended)?;
            Ok(u16::from_be_bytes(extended) as usize)
        }
        127 => {
            let mut extended = [0_u8; 8];
            stream.read_exact(&mut extended)?;
            let value = u64::from_be_bytes(extended);
            usize::try_from(value).map_err(|_| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    "websocket 消息长度超出当前平台 usize 上限",
                )
            })
        }
        _ => Err(io::Error::new(
            ErrorKind::InvalidData,
            "websocket payload length marker 非法",
        )),
    }
}

fn write_payload_len(header: &mut Vec<u8>, payload_len: usize, mask: bool) -> io::Result<()> {
    let mask_bit = if mask { 0b1000_0000 } else { 0 };

    match payload_len {
        0..=125 => header.push(mask_bit | payload_len as u8),
        126..=65535 => {
            header.push(mask_bit | 126);
            header.extend_from_slice(&(payload_len as u16).to_be_bytes());
        }
        _ => {
            let extended = u64::try_from(payload_len).map_err(|_| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "websocket payload 长度无法转换为 u64",
                )
            })?;
            header.push(mask_bit | 127);
            header.extend_from_slice(&extended.to_be_bytes());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_ports::allocate_tcp_port;
    use std::{thread, time::Duration};

    fn bind_loopback_listener() -> std::net::TcpListener {
        let mut last_error = None;

        for _ in 0..20 {
            match std::net::TcpListener::bind(("127.0.0.1", 0)) {
                Ok(listener) => return listener,
                Err(err) => {
                    last_error = Some(err);
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }

        panic!(
            "listener should bind after retries: {:?}",
            last_error.expect("bind retry should record last error")
        );
    }

    #[test]
    fn only_connection_refused_should_be_retryable() {
        // 重试策略的单一真相源: refused 可重拨, 其余是路由/主机层结论不可重拨。
        assert!(is_retryable_connect_error(ErrorKind::ConnectionRefused));

        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::NetworkUnreachable,
            ErrorKind::AddrNotAvailable,
            ErrorKind::NetworkDown,
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidInput,
        ] {
            assert!(
                !is_retryable_connect_error(kind),
                "{kind:?} 不该触发重拨"
            );
        }
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows 下端口释放/重绑时机不稳定,建连退避由 unix 侧用例覆盖"
    )]
    fn connect_tcp_with_retry_should_succeed_when_listener_binds_late() {
        let port = allocate_tcp_port();

        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let listener = std::net::TcpListener::bind(("127.0.0.1", port)).expect("late bind");
            let (_stream, _) = listener.accept().expect("late accept");
            thread::sleep(Duration::from_millis(50));
        });

        // 第一次拨号必然 refused, 退避 200ms 后的第二次拨号应当成功。
        let transport = ControlTransport::connect_tcp_with_retry("127.0.0.1", port)
            .expect("retry should redial after ConnectionRefused");
        let _ = transport.close();

        server.join().expect("server thread should finish");
    }

    #[test]
    fn connect_tcp_stream_should_surface_refused_for_closed_loopback_port() {
        // 退避逻辑挂在 ConnectionRefused 上, 这条断言守住的是那个前提本身:
        // "没人 listen" 在各平台上都归一到同一个 kind, 不会退化成不可重试的形态。
        let port = allocate_tcp_port();

        let err = connect_tcp_stream("127.0.0.1", port).expect_err("closed port should be refused");
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    }

    #[test]
    fn websocket_client_request_should_reject_non_ws_scheme() {
        let err = WebSocketClientRequest::parse("http://127.0.0.1:8080").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn websocket_client_request_should_reject_wss_in_phase1() {
        let err = WebSocketClientRequest::parse("wss://127.0.0.1:8080").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn websocket_client_request_should_preserve_query_string_in_request_target() {
        let request = WebSocketClientRequest::parse("ws://127.0.0.1:8080/control?mode=json&v=1")
            .expect("ws request should parse");

        assert_eq!(request.host, "127.0.0.1");
        assert_eq!(request.port, 8080);
        assert_eq!(request.host_header, "127.0.0.1:8080");
        assert_eq!(request.request_target, "/control?mode=json&v=1");
        assert!(!request.nonce.is_empty(), "nonce should not be empty");
        assert!(
            !request.expected_accept.is_empty(),
            "expected accept should not be empty"
        );
    }

    #[cfg_attr(
        windows,
        ignore = "当前 Windows 环境下 TcpListener provider 初始化不稳定,业务链路由更高层 websocket 测试覆盖"
    )]
    #[test]
    fn websocket_client_transport_should_mask_outbound_frames() {
        let listener = bind_loopback_listener();
        let port = listener
            .local_addr()
            .expect("listener should expose local addr")
            .port();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("server should accept client");
            let request = read_http_head(&mut stream).expect("server should read handshake");
            let mut headers = [httparse::EMPTY_HEADER; 64];
            let mut parsed = httparse::Request::new(&mut headers);
            parsed
                .parse(&request)
                .expect("server should parse websocket request");
            let key = header_value(parsed.headers, "Sec-WebSocket-Key")
                .expect("handshake should carry key");
            let accept = websocket_accept_value(key);
            write!(
                stream,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .expect("server should write handshake response");
            stream
                .flush()
                .expect("server should flush handshake response");

            // 读完整帧再收尾: 客户端 write_to 把 帧头/mask/负载 分三次
            // write_all 发出, 只读 2 字节帧头就关 socket 会与后续 write 竞态,
            // linux 调度下稳定 BrokenPipe (macOS 只是通常先落地, 属同一竞态)。
            let mut header = [0_u8; 2];
            stream
                .read_exact(&mut header)
                .expect("server should read first frame header");
            assert_ne!(
                header[1] & 0b1000_0000,
                0,
                "client -> server websocket frame must carry mask bit"
            );
            // 短帧 (len <= 125): 低 7 位就是负载长度, "@ping" 必然走短帧。
            let payload_len = usize::from(header[1] & 0x7F);
            assert_eq!(payload_len, 5, "frame should carry the @ping payload");
            let mut mask_and_payload = [0_u8; 4 + 5];
            stream
                .read_exact(&mut mask_and_payload)
                .expect("server should read masking key and payload");
        });

        let mut client =
            ControlTransport::connect_websocket(format!("ws://127.0.0.1:{port}").as_str())
                .expect("client should connect websocket");
        client
            .write_message("@ping")
            .expect("client should send websocket message");
        let _ = client.close();

        server.join().expect("server thread should finish");
    }
}
