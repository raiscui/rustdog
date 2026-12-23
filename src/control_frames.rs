use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

/// model-visible control response 的最后一道预算。
///
/// 命令自己的 `limit/depth/top_changes` 仍然有效,这里不替代它们,只防止任何
/// 成功或错误 response 绕过统一边界把巨型文本直接送进 agent context。
pub(crate) const CONTROL_RESPONSE_MAX_BYTES: usize = 48 * 1024;
pub(crate) const CONTROL_RESPONSE_MAX_LINES: usize = 2_000;
/// 回执超出 [`CONTROL_RESPONSE_MAX_BYTES`] 时被换成的错误码。它是**替换**, 不是对端的判定:
/// 读它的人只能得出"这份答案丢了", 不能得出"这条请求被拒了"。
pub(crate) const OUTPUT_BUDGET_EXCEEDED: &str = "output_budget_exceeded";

/// 控制面向外发送的统一 frame。
///
/// Phase 2 开始加入 `SaveFile`:
/// - `ResponseLine` 继续承载当前稳定的 `@response ...`
/// - `SaveFile` 作为第一个真实多 frame 能力,用于通知接收端直接落文件
/// - 后续再逐步加入 `Request` 等真正的双向主动帧
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFrame {
    ResponseLine(String),
    SaveFile(SaveFileFrame),
    PtyReady(PtyReadyFrame),
    PtyOutput(PtyOutputFrame),
    PtyExit(PtyExitFrame),
    PtyClosed(PtyClosedFrame),
    PtyDetached(PtyDetachedFrame),
    PtyAttached(PtyAttachedFrame),
    /// 端口转发帧族 (specs/rdog-port-forward-plan.md): 一条会话承载多条并发 TCP 流,
    /// 每个数据帧带 `stream_id`。与 `@pty-*` 同形态, 不新造传输。
    /// 会话内请求帧: 客户端请 daemon 为这条本地连接拨一条远端连接。
    /// 它不是「结果帧」, 解析入口 (`parse_inbound_result_message`) 会明确拒绝它。
    ForwardConnect(ForwardConnectFrame),
    ForwardReady(ForwardReadyFrame),
    ForwardConnected(ForwardConnectedFrame),
    ForwardConnectFailed(ForwardConnectFailedFrame),
    ForwardData(ForwardDataFrame),
    ForwardCredit(ForwardCreditFrame),
    ForwardEof(ForwardEofFrame),
    ForwardStreamClosed(ForwardStreamClosedFrame),
    ForwardClosed(ForwardClosedFrame),
    /// Task/Spawn Phase 2 进度帧族 (specs/rdog-task-spawn-control-plan.md §6.3)。
    /// 状态事件不是输出流; @spawn 任务不发 progress (无语义事件)。
    TaskStarted(TaskStartedFrame),
    TaskProgress(TaskProgressFrame),
    TaskCompleted(TaskCompletedFrame),
    TaskFailed(TaskFailedFrame),
}

/// `@savefile` frame 的最小稳定载荷。
///
/// 这里先只收口当前 screenshot 计划已经明确的字段。
/// 以后若需要更丰富的元信息,再继续往这个结构上长。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFileFrame {
    pub request_id: Option<u64>,
    pub filename: String,
    pub mime: String,
    pub encoding: String,
    pub data: String,
    pub quality: Option<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// `@task-started`: 任务进入 running。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStartedFrame {
    pub task_id: String,
    pub seq: u64,
    pub command: String,
}

/// `@task-progress`: 任务源主动汇报的步骤事件 (仅 @flow async / 伴生 agent)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskProgressFrame {
    pub task_id: String,
    pub seq: u64,
    pub step: String,
    pub detail: Option<String>,
}

/// `@task-completed`: 自然成功终态 (exit_code == 0)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCompletedFrame {
    pub task_id: String,
    pub seq: u64,
    pub exit_code: i32,
}

/// `@task-failed`: 非自然终态 (非零退出码); 取消复用本帧 + canceled:true。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFailedFrame {
    pub task_id: String,
    pub seq: u64,
    pub exit_code: i32,
    pub canceled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyReadyFrame {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyOutputFrame {
    pub session_id: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyExitFrame {
    pub session_id: String,
    pub exit_code: i32,
    pub reason: String,
    pub ended_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyClosedFrame {
    pub session_id: String,
    pub reason: String,
    pub ended_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyDetachedFrame {
    pub session_id: String,
    pub reason: String,
    pub detached_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyAttachedFrame {
    pub session_id: String,
    pub control_session_id: String,
    pub cols: u16,
    pub rows: u16,
    pub attached_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyStdinFrame {
    pub session_id: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyResizeFrame {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// `@forward-ready`: 转发会话建立成功 (唯一的建立成功信号)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardReadyFrame {
    pub forward_id: String,
    pub listen: String,
    pub remote: String,
    pub ttl_ms: u64,
    pub dial_policy: String,
    pub exposed: bool,
    pub expires_at: String,
    pub daemon_instance_id: Option<String>,
}

/// `@forward-connected`: 某条 stream 的远端拨号成功。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardConnectedFrame {
    pub forward_id: String,
    pub stream_id: u32,
    pub remote_addr: Option<String>,
}

/// `@forward-connect-failed`: 远端拨号失败, 这条本地连接立即关。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardConnectFailedFrame {
    pub forward_id: String,
    pub stream_id: u32,
    pub code: String,
    pub message: String,
}

/// `@forward-data`: 字节块 (双向)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardDataFrame {
    pub forward_id: String,
    pub stream_id: u32,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardCreditFrame {
    pub forward_id: String,
    pub stream_id: Option<u32>,
    pub chunks: u32,
}

/// `@forward-eof`: 半关闭, 对端只需 `shutdown(SHUT_WR)`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardEofFrame {
    pub forward_id: String,
    pub stream_id: u32,
}

/// `@forward-stream-closed`: 一条 stream 彻底结束。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardStreamClosedFrame {
    pub forward_id: String,
    pub stream_id: u32,
    pub reason: String,
}

/// `@forward-closed`: 整条转发会话的终态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardClosedFrame {
    pub forward_id: String,
    pub reason: String,
    pub ended_at: String,
}

/// 客户端在会话语义下发给 daemon 的「为这条本地连接拨一条远端连接」请求。
///
/// 它不是 control command (不进 control_protocol):
/// 只有已经建立 `@forward` 会话的那一端才会读它, 与 `@pty-stdin` 同层。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardConnectFrame {
    pub forward_id: String,
    pub stream_id: u32,
}

/// 单次控制执行产出的统一结果。
///
/// 这里不再假设“永远只会回一条字符串”。
/// Phase 1 虽然仍只会塞入一条 `ResponseLine`,
/// 但调用方已经开始依赖更通用的 outcome 容器。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlExecutionOutcome {
    pub outbound_frames: Vec<ControlFrame>,
}

impl ControlExecutionOutcome {
    /// 构造一个只包含单条响应文本的 outcome。
    pub fn from_response_line(line: String) -> Self {
        Self {
            outbound_frames: vec![ControlFrame::ResponseLine(bound_response_line(&line))],
        }
    }

    /// Phase 1 兼容层:
    /// 当前大多数调用方仍然只会消费一条 `@response ...` 文本。
    ///
    /// 这里故意在“不符合 Phase 1 假设”时显式失败,
    /// 避免后面新增多 frame 后被静默吞掉。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn into_single_response_line(self) -> String {
        match self.outbound_frames.as_slice() {
            [ControlFrame::ResponseLine(line)] => line.clone(),
            [] => panic!("control execution outcome unexpectedly had no outbound frames"),
            _ => panic!("control execution outcome unexpectedly had multiple outbound frames"),
        }
    }

    /// 把 outcome 序列化成单个文本 payload。
    ///
    /// 当前主要给 Zenoh 现有 query/reply 兼容桥使用:
    /// - reply payload 仍然是一段 UTF-8 文本
    /// - 多个 frame 用换行拼接
    pub fn to_multiline_wire_payload(&self) -> String {
        self.outbound_frames
            .iter()
            .map(ControlFrame::to_wire_message)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn bound_response_line(line: &str) -> String {
    bound_response_line_with_limits(line, CONTROL_RESPONSE_MAX_BYTES, CONTROL_RESPONSE_MAX_LINES)
}

/// 在预算超限时生成一个仍然可解析的结构化 response。
///
/// 只保留 prefix preview 和内容 digest,不声称存在可恢复的 session-local 分页存储。
/// 真正需要完整内容时,调用方应走已有 `@savefile` 或更窄的查询参数。
fn bound_response_line_with_limits(line: &str, max_bytes: usize, max_lines: usize) -> String {
    let total_bytes = line.len();
    let total_lines = if line.is_empty() {
        0
    } else {
        line.bytes().filter(|byte| *byte == b'\n').count() + 1
    };
    if total_bytes <= max_bytes && total_lines <= max_lines {
        return line.to_owned();
    }

    let preview_source = prefix_lines(line, max_lines);
    let preview_limit = max_bytes.saturating_sub(1024).max(1) / 2;
    let preview = utf8_prefix(preview_source, preview_limit);
    let digest = Sha256::digest(line.as_bytes());
    let artifact_id = format!("sha256:{digest:x}");
    let value = serde_json::json!({
        "ok": false,
        "error_code": OUTPUT_BUDGET_EXCEEDED,
        "error_message": "control response 超出统一 model-visible 输出预算",
        "output": {
            "preview": preview,
            "total_bytes": total_bytes,
            "total_lines": total_lines,
            "artifact_id": artifact_id,
            "continuation": {
                "available": false,
                "hint": "请改用 @savefile 或缩小 limit/depth/top_changes 查询"
            }
        }
    });
    let request_id = response_request_id(line);
    let envelope = match request_id {
        Some(id) => serde_json::json!({"id": id, "value": value}),
        None => serde_json::json!({"value": value}),
    };
    format!("@response {envelope}")
}

fn response_request_id(line: &str) -> Option<u64> {
    let payload = line.trim_start().strip_prefix("@response ")?;
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()?
        .get("id")
        .and_then(serde_json::Value::as_u64)
}

fn prefix_lines(input: &str, max_lines: usize) -> &str {
    if max_lines == 0 {
        return "";
    }
    let mut seen = 0;
    for (index, byte) in input.bytes().enumerate() {
        if byte == b'\n' {
            seen += 1;
            if seen >= max_lines {
                return &input[..=index];
            }
        }
    }
    input
}

fn utf8_prefix(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

impl ControlFrame {
    /// 序列化成当前 transport 可直接发送的单条文本消息。
    pub fn to_wire_message(&self) -> String {
        match self {
            Self::ResponseLine(line) => bound_response_line(line),
            Self::SaveFile(frame) => frame.to_wire_message(),
            Self::PtyReady(frame) => frame.to_wire_message(),
            Self::PtyOutput(frame) => frame.to_wire_message(),
            Self::PtyExit(frame) => frame.to_wire_message(),
            Self::PtyClosed(frame) => frame.to_wire_message(),
            Self::PtyDetached(frame) => frame.to_wire_message(),
            Self::PtyAttached(frame) => frame.to_wire_message(),
            Self::ForwardConnect(frame) => frame.to_wire_message(),
            Self::ForwardReady(frame) => frame.to_wire_message(),
            Self::ForwardConnected(frame) => frame.to_wire_message(),
            Self::ForwardConnectFailed(frame) => frame.to_wire_message(),
            Self::ForwardData(frame) => frame.to_wire_message(),
            Self::ForwardCredit(frame) => frame.to_wire_message(),
            Self::ForwardEof(frame) => frame.to_wire_message(),
            Self::ForwardStreamClosed(frame) => frame.to_wire_message(),
            Self::ForwardClosed(frame) => frame.to_wire_message(),
            Self::TaskStarted(frame) => frame.to_wire_message(),
            Self::TaskProgress(frame) => frame.to_wire_message(),
            Self::TaskCompleted(frame) => frame.to_wire_message(),
            Self::TaskFailed(frame) => frame.to_wire_message(),
        }
    }

    /// 解析 client 侧收到的结果 frame。
    ///
    /// 当前只识别:
    /// - `@response ...`
    /// - `@savefile {...}`
    /// - `@pty-*` 帧族
    /// - `@task-*` 进度帧族 (Task/Spawn Phase 2)
    pub fn parse_inbound_result_message(message: &str) -> io::Result<Self> {
        let trimmed = message.trim_end_matches(['\r', '\n']);

        if let Some(payload) = trimmed.strip_prefix("@savefile ") {
            return Ok(Self::SaveFile(SaveFileFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@pty-ready ") {
            return Ok(Self::PtyReady(PtyReadyFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@pty-output ") {
            return Ok(Self::PtyOutput(PtyOutputFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@pty-exit ") {
            return Ok(Self::PtyExit(PtyExitFrame::parse_object_payload(payload)?));
        }

        if let Some(payload) = trimmed.strip_prefix("@pty-closed ") {
            return Ok(Self::PtyClosed(PtyClosedFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@pty-detached ") {
            return Ok(Self::PtyDetached(PtyDetachedFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@pty-attached ") {
            return Ok(Self::PtyAttached(PtyAttachedFrame::parse_object_payload(
                payload,
            )?));
        }

        // `@forward-connect ` 与 `@forward-connected` / `@forward-connect-failed` 以
        // `connect` 后的空格分隔区分, 不会互相吞。`@forward-connect` 是会话内请求
        // (由 forward bridge 用 `ForwardConnectFrame::parse_wire_message` 单独读),
        // 不是结果帧 —— 落到这里说明对端把请求发给了不会处理它的接收路径。
        if let Some(payload) = trimmed.strip_prefix("@forward-connect-failed ") {
            return Ok(Self::ForwardConnectFailed(
                ForwardConnectFailedFrame::parse_object_payload(payload)?,
            ));
        }

        if let Some(payload) = trimmed.strip_prefix("@forward-connected ") {
            return Ok(Self::ForwardConnected(
                ForwardConnectedFrame::parse_object_payload(payload)?,
            ));
        }

        if trimmed.starts_with("@forward-connect ") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "@forward-connect 是转发会话内的流请求, 不能作为结果帧解析",
            ));
        }

        if let Some(payload) = trimmed.strip_prefix("@forward-ready ") {
            return Ok(Self::ForwardReady(ForwardReadyFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@forward-data ") {
            return Ok(Self::ForwardData(ForwardDataFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(frame) = ForwardCreditFrame::parse_wire_message(trimmed)? {
            return Ok(Self::ForwardCredit(frame));
        }

        if let Some(payload) = trimmed.strip_prefix("@forward-eof ") {
            return Ok(Self::ForwardEof(ForwardEofFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@forward-stream-closed ") {
            return Ok(Self::ForwardStreamClosed(
                ForwardStreamClosedFrame::parse_object_payload(payload)?,
            ));
        }

        if let Some(payload) = trimmed.strip_prefix("@forward-closed ") {
            return Ok(Self::ForwardClosed(
                ForwardClosedFrame::parse_object_payload(payload)?,
            ));
        }

        if let Some(payload) = trimmed.strip_prefix("@task-started ") {
            return Ok(Self::TaskStarted(TaskStartedFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@task-progress ") {
            return Ok(Self::TaskProgress(TaskProgressFrame::parse_object_payload(
                payload,
            )?));
        }

        if let Some(payload) = trimmed.strip_prefix("@task-completed ") {
            return Ok(Self::TaskCompleted(
                TaskCompletedFrame::parse_object_payload(payload)?,
            ));
        }

        if let Some(payload) = trimmed.strip_prefix("@task-failed ") {
            return Ok(Self::TaskFailed(TaskFailedFrame::parse_object_payload(
                payload,
            )?));
        }

        if trimmed.starts_with("@response ") {
            return Ok(Self::ResponseLine(trimmed.to_owned()));
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "当前只支持接收 @response / @savefile / @pty-* / @forward-* / @task-* 结果帧,实际收到: {trimmed}"
            ),
        ))
    }

    /// 把一个多行文本 payload 拆成多条结果 frame。
    ///
    /// 主要给当前 Zenoh query/reply 兼容桥使用。
    pub fn parse_inbound_result_payload(payload: &str) -> io::Result<Vec<Self>> {
        let mut frames = Vec::new();

        for line in payload.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            frames.push(Self::parse_inbound_result_message(trimmed)?);
        }

        if frames.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "控制结果 payload 为空,未包含任何 frame",
            ));
        }

        Ok(frames)
    }
}

impl TaskStartedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@task-started {{\"task\":\"{}\",\"seq\":{},\"command\":\"{}\"}}",
            escape_json_string(&self.task_id),
            self.seq,
            escape_json_string(&self.command),
        )
    }
}

impl TaskProgressFrame {
    pub fn to_wire_message(&self) -> String {
        match &self.detail {
            Some(detail) => format!(
                "@task-progress {{\"task\":\"{}\",\"seq\":{},\"step\":\"{}\",\"detail\":\"{}\"}}",
                escape_json_string(&self.task_id),
                self.seq,
                escape_json_string(&self.step),
                escape_json_string(detail),
            ),
            None => format!(
                "@task-progress {{\"task\":\"{}\",\"seq\":{},\"step\":\"{}\"}}",
                escape_json_string(&self.task_id),
                self.seq,
                escape_json_string(&self.step),
            ),
        }
    }
}

impl TaskCompletedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@task-completed {{\"task\":\"{}\",\"seq\":{},\"exit_code\":{}}}",
            escape_json_string(&self.task_id),
            self.seq,
            self.exit_code,
        )
    }
}

impl TaskFailedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@task-failed {{\"task\":\"{}\",\"seq\":{},\"exit_code\":{},\"canceled\":{}}}",
            escape_json_string(&self.task_id),
            self.seq,
            self.exit_code,
            self.canceled,
        )
    }
}

impl TaskStartedFrame {
    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut task_id = None::<String>;
        let mut seq = None::<u64>;
        let mut command = None::<String>;
        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "task" => task_id = Some(parse_json_string(raw_value)?),
                "seq" => {
                    seq = Some(
                        raw_value
                            .parse::<u64>()
                            .map_err(|_| invalid_frame_field("@task-started", "seq", raw_value))?,
                    )
                }
                "command" => command = Some(parse_json_string(raw_value)?),
                _ => return Err(invalid_frame_field("@task-started", &name, raw_value)),
            }
        }
        Ok(Self {
            task_id: require_string_field("@task-started", "task", task_id)?,
            seq: seq.unwrap_or(0),
            command: require_string_field("@task-started", "command", command)?,
        })
    }
}

impl TaskProgressFrame {
    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut task_id = None::<String>;
        let mut seq = None::<u64>;
        let mut step = None::<String>;
        let mut detail = None::<String>;
        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "task" => task_id = Some(parse_json_string(raw_value)?),
                "seq" => {
                    seq = Some(
                        raw_value
                            .parse::<u64>()
                            .map_err(|_| invalid_frame_field("@task-progress", "seq", raw_value))?,
                    )
                }
                "step" => step = Some(parse_json_string(raw_value)?),
                "detail" => detail = Some(parse_json_string(raw_value)?),
                _ => return Err(invalid_frame_field("@task-progress", &name, raw_value)),
            }
        }
        Ok(Self {
            task_id: require_string_field("@task-progress", "task", task_id)?,
            seq: seq.unwrap_or(0),
            step: require_string_field("@task-progress", "step", step)?,
            detail,
        })
    }
}

impl TaskCompletedFrame {
    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut task_id = None::<String>;
        let mut seq = None::<u64>;
        let mut exit_code = None::<i32>;
        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "task" => task_id = Some(parse_json_string(raw_value)?),
                "seq" => {
                    seq =
                        Some(raw_value.parse::<u64>().map_err(|_| {
                            invalid_frame_field("@task-completed", "seq", raw_value)
                        })?)
                }
                "exit_code" => exit_code = Some(parse_i32(raw_value, "exit_code")?),
                _ => return Err(invalid_frame_field("@task-completed", &name, raw_value)),
            }
        }
        Ok(Self {
            task_id: require_string_field("@task-completed", "task", task_id)?,
            seq: seq.unwrap_or(0),
            exit_code: exit_code.unwrap_or(-1),
        })
    }
}

impl TaskFailedFrame {
    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut task_id = None::<String>;
        let mut seq = None::<u64>;
        let mut exit_code = None::<i32>;
        let mut canceled = false;
        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "task" => task_id = Some(parse_json_string(raw_value)?),
                "seq" => {
                    seq = Some(
                        raw_value
                            .parse::<u64>()
                            .map_err(|_| invalid_frame_field("@task-failed", "seq", raw_value))?,
                    )
                }
                "exit_code" => exit_code = Some(parse_i32(raw_value, "exit_code")?),
                "canceled" => canceled = raw_value.trim() == "true",
                _ => return Err(invalid_frame_field("@task-failed", &name, raw_value)),
            }
        }
        Ok(Self {
            task_id: require_string_field("@task-failed", "task", task_id)?,
            seq: seq.unwrap_or(0),
            exit_code: exit_code.unwrap_or(-1),
            canceled,
        })
    }
}

impl PtyReadyFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-ready {{\"session_id\":\"{}\",\"cols\":{},\"rows\":{}}}",
            escape_json_string(&self.session_id),
            self.cols,
            self.rows
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut session_id = None::<String>;
        let mut cols = None::<u16>;
        let mut rows = None::<u16>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "cols" => cols = Some(parse_u16(raw_value, "cols")?),
                "rows" => rows = Some(parse_u16(raw_value, "rows")?),
                _ => return Err(unknown_pty_field("@pty-ready", &name)),
            }
        }

        Ok(Self {
            session_id: require_string_field("@pty-ready", "session_id", session_id)?,
            cols: cols.unwrap_or(80),
            rows: rows.unwrap_or(24),
        })
    }
}

impl PtyOutputFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-output {{\"session_id\":\"{}\",\"encoding\":\"base64\",\"data\":\"{}\"}}",
            escape_json_string(&self.session_id),
            escape_json_string(&self.data)
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut session_id = None::<String>;
        let mut encoding = None::<String>;
        let mut data = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "encoding" => encoding = Some(parse_json_string(raw_value)?),
                "data" => data = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@pty-output", &name)),
            }
        }

        let encoding = encoding.unwrap_or_else(|| "base64".to_owned());
        if !encoding.eq_ignore_ascii_case("base64") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("@pty-output 只支持 base64 编码,实际是 {encoding}"),
            ));
        }

        Ok(Self {
            session_id: require_string_field("@pty-output", "session_id", session_id)?,
            data: require_string_field("@pty-output", "data", data)?,
        })
    }
}

impl PtyExitFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-exit {{\"session_id\":\"{}\",\"exit_code\":{},\"reason\":\"{}\",\"ended_at\":\"{}\"}}",
            escape_json_string(&self.session_id),
            self.exit_code,
            escape_json_string(&self.reason),
            escape_json_string(&self.ended_at),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut session_id = None::<String>;
        let mut exit_code = None::<i32>;
        let mut reason = None::<String>;
        let mut ended_at = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "exit_code" => exit_code = Some(parse_i32(raw_value, "exit_code")?),
                "reason" => reason = Some(parse_json_string(raw_value)?),
                "ended_at" => ended_at = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@pty-exit", &name)),
            }
        }

        Ok(Self {
            session_id: require_string_field("@pty-exit", "session_id", session_id)?,
            exit_code: exit_code.unwrap_or(-1),
            reason: require_string_field("@pty-exit", "reason", reason)?,
            ended_at: require_string_field("@pty-exit", "ended_at", ended_at)?,
        })
    }
}

impl PtyClosedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-closed {{\"session_id\":\"{}\",\"reason\":\"{}\",\"ended_at\":\"{}\"}}",
            escape_json_string(&self.session_id),
            escape_json_string(&self.reason),
            escape_json_string(&self.ended_at),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut session_id = None::<String>;
        let mut reason = None::<String>;
        let mut ended_at = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "reason" => reason = Some(parse_json_string(raw_value)?),
                "ended_at" => ended_at = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@pty-closed", &name)),
            }
        }

        Ok(Self {
            session_id: require_string_field("@pty-closed", "session_id", session_id)?,
            reason: require_string_field("@pty-closed", "reason", reason)?,
            ended_at: require_string_field("@pty-closed", "ended_at", ended_at)?,
        })
    }
}

impl PtyStdinFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-stdin {{\"session_id\":\"{}\",\"encoding\":\"base64\",\"data\":\"{}\"}}",
            escape_json_string(&self.session_id),
            escape_json_string(&self.data)
        )
    }

    pub fn parse_wire_message(message: &str) -> io::Result<Option<Self>> {
        let trimmed = message.trim_end_matches(['\r', '\n']);
        let Some(payload) = trimmed.strip_prefix("@pty-stdin ") else {
            return Ok(None);
        };

        let mut session_id = None::<String>;
        let mut encoding = None::<String>;
        let mut data = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "encoding" => encoding = Some(parse_json_string(raw_value)?),
                "data" => data = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@pty-stdin", &name)),
            }
        }

        let encoding = encoding.unwrap_or_else(|| "base64".to_owned());
        if !encoding.eq_ignore_ascii_case("base64") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("@pty-stdin 只支持 base64 编码,实际是 {encoding}"),
            ));
        }

        Ok(Some(Self {
            session_id: require_string_field("@pty-stdin", "session_id", session_id)?,
            data: require_string_field("@pty-stdin", "data", data)?,
        }))
    }
}

impl PtyResizeFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-resize {{\"session_id\":\"{}\",\"cols\":{},\"rows\":{}}}",
            escape_json_string(&self.session_id),
            self.cols,
            self.rows
        )
    }

    pub fn parse_wire_message(message: &str) -> io::Result<Option<Self>> {
        let trimmed = message.trim_end_matches(['\r', '\n']);
        let Some(payload) = trimmed.strip_prefix("@pty-resize ") else {
            return Ok(None);
        };

        let mut session_id = None::<String>;
        let mut cols = None::<u16>;
        let mut rows = None::<u16>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "cols" => cols = Some(parse_u16(raw_value, "cols")?),
                "rows" => rows = Some(parse_u16(raw_value, "rows")?),
                _ => return Err(unknown_pty_field("@pty-resize", &name)),
            }
        }

        Ok(Some(Self {
            session_id: require_string_field("@pty-resize", "session_id", session_id)?,
            cols: require_pty_dimension("@pty-resize", "cols", cols)?,
            rows: require_pty_dimension("@pty-resize", "rows", rows)?,
        }))
    }
}

impl PtyDetachedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-detached {{\"session_id\":\"{}\",\"reason\":\"{}\",\"detached_at\":\"{}\"}}",
            escape_json_string(&self.session_id),
            escape_json_string(&self.reason),
            escape_json_string(&self.detached_at),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut session_id = None::<String>;
        let mut reason = None::<String>;
        let mut detached_at = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "reason" => reason = Some(parse_json_string(raw_value)?),
                "detached_at" => detached_at = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@pty-detached", &name)),
            }
        }

        Ok(Self {
            session_id: require_string_field("@pty-detached", "session_id", session_id)?,
            reason: require_string_field("@pty-detached", "reason", reason)?,
            detached_at: require_string_field("@pty-detached", "detached_at", detached_at)?,
        })
    }
}

impl PtyAttachedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@pty-attached {{\"session_id\":\"{}\",\"control_session_id\":\"{}\",\"cols\":{},\"rows\":{},\"attached_at\":\"{}\"}}",
            escape_json_string(&self.session_id),
            escape_json_string(&self.control_session_id),
            self.cols,
            self.rows,
            escape_json_string(&self.attached_at),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut session_id = None::<String>;
        let mut control_session_id = None::<String>;
        let mut cols = None::<u16>;
        let mut rows = None::<u16>;
        let mut attached_at = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "session_id" => session_id = Some(parse_json_string(raw_value)?),
                "control_session_id" => control_session_id = Some(parse_json_string(raw_value)?),
                "cols" => cols = Some(parse_u16(raw_value, "cols")?),
                "rows" => rows = Some(parse_u16(raw_value, "rows")?),
                "attached_at" => attached_at = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@pty-attached", &name)),
            }
        }

        Ok(Self {
            session_id: require_string_field("@pty-attached", "session_id", session_id)?,
            control_session_id: require_string_field(
                "@pty-attached",
                "control_session_id",
                control_session_id,
            )?,
            cols: cols.unwrap_or(80),
            rows: rows.unwrap_or(24),
            attached_at: require_string_field("@pty-attached", "attached_at", attached_at)?,
        })
    }
}

impl ForwardReadyFrame {
    pub fn to_wire_message(&self) -> String {
        let instance = self
            .daemon_instance_id
            .as_deref()
            .map(|id| format!(",\"daemon_instance_id\":\"{}\"", escape_json_string(id)))
            .unwrap_or_default();
        format!(
            "@forward-ready {{\"forward_id\":\"{}\",\"listen\":\"{}\",\"remote\":\"{}\",\"ttl_ms\":{},\"dial_policy\":\"{}\",\"exposed\":{},\"expires_at\":\"{}\"{instance}}}",
            escape_json_string(&self.forward_id),
            escape_json_string(&self.listen),
            escape_json_string(&self.remote),
            self.ttl_ms,
            escape_json_string(&self.dial_policy),
            self.exposed,
            escape_json_string(&self.expires_at),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut forward_id = None::<String>;
        let mut listen = None::<String>;
        let mut remote = None::<String>;
        let mut ttl_ms = None::<u64>;
        let mut dial_policy = None::<String>;
        let mut exposed = None::<bool>;
        let mut expires_at = None::<String>;
        let mut daemon_instance_id = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "listen" => listen = Some(parse_json_string(raw_value)?),
                "remote" => remote = Some(parse_json_string(raw_value)?),
                "ttl_ms" => ttl_ms = Some(parse_u64(raw_value, "ttl_ms")?),
                "dial_policy" => dial_policy = Some(parse_json_string(raw_value)?),
                "exposed" => exposed = Some(parse_json_bool(raw_value, "exposed")?),
                "expires_at" => expires_at = Some(parse_json_string(raw_value)?),
                "daemon_instance_id" => daemon_instance_id = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@forward-ready", &name)),
            }
        }

        Ok(Self {
            forward_id: require_string_field("@forward-ready", "forward_id", forward_id)?,
            listen: listen.unwrap_or_default(),
            remote: remote.unwrap_or_default(),
            ttl_ms: ttl_ms.unwrap_or(0),
            dial_policy: dial_policy.unwrap_or_else(|| "loopback_only".to_owned()),
            exposed: exposed.unwrap_or(false),
            expires_at: expires_at.unwrap_or_default(),
            daemon_instance_id,
        })
    }
}

impl ForwardConnectedFrame {
    pub fn to_wire_message(&self) -> String {
        let mut payload = format!(
            "@forward-connected {{\"forward_id\":\"{}\",\"stream_id\":{}",
            escape_json_string(&self.forward_id),
            self.stream_id,
        );
        if let Some(remote_addr) = &self.remote_addr {
            payload.push_str(&format!(
                ",\"remote_addr\":\"{}\"",
                escape_json_string(remote_addr)
            ));
        }
        payload.push('}');
        payload
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut forward_id = None::<String>;
        let mut stream_id = None::<u32>;
        let mut remote_addr = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "stream_id" => stream_id = Some(parse_u32(raw_value, "stream_id")?),
                "remote_addr" => remote_addr = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@forward-connected", &name)),
            }
        }

        Ok(Self {
            forward_id: require_string_field("@forward-connected", "forward_id", forward_id)?,
            stream_id: stream_id
                .ok_or_else(|| missing_forward_field("@forward-connected", "stream_id"))?,
            remote_addr,
        })
    }
}

impl ForwardConnectFailedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@forward-connect-failed {{\"forward_id\":\"{}\",\"stream_id\":{},\"code\":\"{}\",\"message\":\"{}\"}}",
            escape_json_string(&self.forward_id),
            self.stream_id,
            escape_json_string(&self.code),
            escape_json_string(&self.message),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut forward_id = None::<String>;
        let mut stream_id = None::<u32>;
        let mut code = None::<String>;
        let mut message = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "stream_id" => stream_id = Some(parse_u32(raw_value, "stream_id")?),
                "code" => code = Some(parse_json_string(raw_value)?),
                "message" => message = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@forward-connect-failed", &name)),
            }
        }

        Ok(Self {
            forward_id: require_string_field("@forward-connect-failed", "forward_id", forward_id)?,
            stream_id: stream_id
                .ok_or_else(|| missing_forward_field("@forward-connect-failed", "stream_id"))?,
            code: require_string_field("@forward-connect-failed", "code", code)?,
            message: message.unwrap_or_default(),
        })
    }
}

impl ForwardDataFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@forward-data {{\"forward_id\":\"{}\",\"stream_id\":{},\"encoding\":\"base64\",\"data\":\"{}\"}}",
            escape_json_string(&self.forward_id),
            self.stream_id,
            escape_json_string(&self.data),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut forward_id = None::<String>;
        let mut stream_id = None::<u32>;
        let mut encoding = None::<String>;
        let mut data = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "stream_id" => stream_id = Some(parse_u32(raw_value, "stream_id")?),
                "encoding" => encoding = Some(parse_json_string(raw_value)?),
                "data" => data = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@forward-data", &name)),
            }
        }

        let encoding = encoding.unwrap_or_else(|| "base64".to_owned());
        if !encoding.eq_ignore_ascii_case("base64") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("@forward-data 只支持 base64 编码,实际是 {encoding}"),
            ));
        }

        Ok(Self {
            forward_id: require_string_field("@forward-data", "forward_id", forward_id)?,
            stream_id: stream_id
                .ok_or_else(|| missing_forward_field("@forward-data", "stream_id"))?,
            data: data.unwrap_or_default(),
        })
    }
}

impl ForwardCreditFrame {
    pub fn to_wire_message(&self) -> String {
        let stream_id = self
            .stream_id
            .map_or_else(String::new, |id| format!(",\"stream_id\":{id}"));
        format!(
            "@forward-credit {{\"forward_id\":\"{}\"{stream_id},\"chunks\":{}}}",
            escape_json_string(&self.forward_id),
            self.chunks,
        )
    }

    pub fn parse_wire_message(message: &str) -> io::Result<Option<Self>> {
        let Some(payload) = message.strip_prefix("@forward-credit ") else {
            return Ok(None);
        };
        let mut forward_id = None;
        let mut stream_id = None;
        let mut chunks = None;
        for (name, value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(value)?),
                "stream_id" => stream_id = Some(parse_u32(value, "stream_id")?),
                "chunks" => chunks = Some(parse_u32(value, "chunks")?),
                _ => return Err(unknown_pty_field("@forward-credit", &name)),
            }
        }
        Ok(Some(Self {
            forward_id: require_string_field("@forward-credit", "forward_id", forward_id)?,
            stream_id,
            chunks: chunks.ok_or_else(|| missing_forward_field("@forward-credit", "chunks"))?,
        }))
    }
}

impl ForwardEofFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@forward-eof {{\"forward_id\":\"{}\",\"stream_id\":{}}}",
            escape_json_string(&self.forward_id),
            self.stream_id,
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut forward_id = None::<String>;
        let mut stream_id = None::<u32>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "stream_id" => stream_id = Some(parse_u32(raw_value, "stream_id")?),
                _ => return Err(unknown_pty_field("@forward-eof", &name)),
            }
        }

        Ok(Self {
            forward_id: require_string_field("@forward-eof", "forward_id", forward_id)?,
            stream_id: stream_id
                .ok_or_else(|| missing_forward_field("@forward-eof", "stream_id"))?,
        })
    }
}

impl ForwardStreamClosedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@forward-stream-closed {{\"forward_id\":\"{}\",\"stream_id\":{},\"reason\":\"{}\"}}",
            escape_json_string(&self.forward_id),
            self.stream_id,
            escape_json_string(&self.reason),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut forward_id = None::<String>;
        let mut stream_id = None::<u32>;
        let mut reason = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "stream_id" => stream_id = Some(parse_u32(raw_value, "stream_id")?),
                "reason" => reason = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@forward-stream-closed", &name)),
            }
        }

        Ok(Self {
            forward_id: require_string_field("@forward-stream-closed", "forward_id", forward_id)?,
            stream_id: stream_id
                .ok_or_else(|| missing_forward_field("@forward-stream-closed", "stream_id"))?,
            reason: reason.unwrap_or_else(|| "peer_closed".to_owned()),
        })
    }
}

impl ForwardClosedFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@forward-closed {{\"forward_id\":\"{}\",\"reason\":\"{}\",\"ended_at\":\"{}\"}}",
            escape_json_string(&self.forward_id),
            escape_json_string(&self.reason),
            escape_json_string(&self.ended_at),
        )
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let mut forward_id = None::<String>;
        let mut reason = None::<String>;
        let mut ended_at = None::<String>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "reason" => reason = Some(parse_json_string(raw_value)?),
                "ended_at" => ended_at = Some(parse_json_string(raw_value)?),
                _ => return Err(unknown_pty_field("@forward-closed", &name)),
            }
        }

        Ok(Self {
            forward_id: require_string_field("@forward-closed", "forward_id", forward_id)?,
            reason: require_string_field("@forward-closed", "reason", reason)?,
            ended_at: ended_at.unwrap_or_default(),
        })
    }
}

impl ForwardConnectFrame {
    pub fn to_wire_message(&self) -> String {
        format!(
            "@forward-connect {{\"forward_id\":\"{}\",\"stream_id\":{}}}",
            escape_json_string(&self.forward_id),
            self.stream_id,
        )
    }

    pub fn parse_wire_message(message: &str) -> io::Result<Option<Self>> {
        let trimmed = message.trim_end_matches(['\r', '\n']);
        let Some(payload) = trimmed.strip_prefix("@forward-connect ") else {
            return Ok(None);
        };

        let mut forward_id = None::<String>;
        let mut stream_id = None::<u32>;

        for (name, raw_value) in parse_object_fields(payload)? {
            match name.as_str() {
                "forward_id" => forward_id = Some(parse_json_string(raw_value)?),
                "stream_id" => stream_id = Some(parse_u32(raw_value, "stream_id")?),
                _ => return Err(unknown_pty_field("@forward-connect", &name)),
            }
        }

        Ok(Some(Self {
            forward_id: require_string_field("@forward-connect", "forward_id", forward_id)?,
            stream_id: stream_id
                .ok_or_else(|| missing_forward_field("@forward-connect", "stream_id"))?,
        }))
    }
}

impl SaveFileFrame {
    pub fn to_wire_message(&self) -> String {
        let mut payload = String::new();
        payload.push('{');

        let mut first = true;
        append_json_field_number(&mut payload, &mut first, "id", self.request_id);
        append_json_field_string(&mut payload, &mut first, "filename", &self.filename);
        append_json_field_string(&mut payload, &mut first, "mime", &self.mime);
        append_json_field_string(&mut payload, &mut first, "encoding", &self.encoding);
        append_json_field_number(&mut payload, &mut first, "quality", self.quality);
        append_json_field_number(&mut payload, &mut first, "width", self.width);
        append_json_field_number(&mut payload, &mut first, "height", self.height);
        append_json_field_string(&mut payload, &mut first, "data", &self.data);
        payload.push('}');

        format!("@savefile {payload}")
    }

    pub fn save_to_directory(&self, base_dir: &Path) -> io::Result<PathBuf> {
        if !self.encoding.eq_ignore_ascii_case("base64") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("当前 @savefile 只支持 base64 编码,实际是 {}", self.encoding),
            ));
        }

        let sanitized_name = sanitize_filename(&self.filename)?;
        fs::create_dir_all(base_dir)?;
        let target_path = allocate_save_path(base_dir, &sanitized_name);
        let bytes = BASE64_STANDARD
            .decode(self.data.as_bytes())
            .map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@savefile base64 数据无法解码: {err}"),
                )
            })?;
        fs::write(&target_path, bytes)?;
        Ok(target_path)
    }

    pub fn parse_object_payload(payload: &str) -> io::Result<Self> {
        let trimmed = payload.trim();
        let inner = trimmed
            .strip_prefix('{')
            .and_then(|value| value.strip_suffix('}'))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "@savefile payload 必须是 JSON object 形态",
                )
            })?
            .trim();

        if inner.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "@savefile payload 不能为空",
            ));
        }

        let mut request_id = None;
        let mut filename = None::<String>;
        let mut mime = None::<String>;
        let mut encoding = None::<String>;
        let mut data = None::<String>;
        let mut quality = None::<u8>;
        let mut width = None::<u32>;
        let mut height = None::<u32>;

        for field in split_object_fields(inner)? {
            let (name, raw_value) = split_object_field(field)?;
            let name = normalize_field_name(name)?;
            let raw_value = raw_value.trim();

            match name.as_str() {
                "id" => request_id = Some(parse_optional_u64(raw_value)?),
                "filename" => filename = Some(parse_json_string(raw_value)?),
                "mime" => mime = Some(parse_json_string(raw_value)?),
                "encoding" => encoding = Some(parse_json_string(raw_value)?),
                "data" => data = Some(parse_json_string(raw_value)?),
                "quality" => quality = Some(parse_u8(raw_value, "quality")?),
                "width" => width = Some(parse_u32(raw_value, "width")?),
                "height" => height = Some(parse_u32(raw_value, "height")?),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("@savefile payload 包含未知字段: {name}"),
                    ))
                }
            }
        }

        Ok(Self {
            request_id: request_id.flatten(),
            filename: filename.ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "@savefile 缺少 filename")
            })?,
            mime: mime
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "@savefile 缺少 mime"))?,
            encoding: encoding.ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "@savefile 缺少 encoding")
            })?,
            data: data
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "@savefile 缺少 data"))?,
            quality,
            width,
            height,
        })
    }
}

fn parse_object_fields(payload: &str) -> io::Result<Vec<(String, &str)>> {
    let trimmed = payload.trim();
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("PTY frame payload 必须是 JSON object 形态: {payload}"),
            )
        })?
        .trim();

    if inner.is_empty() {
        return Ok(Vec::new());
    }

    split_object_fields(inner)?
        .into_iter()
        .map(|field| {
            let (name, raw_value) = split_object_field(field)?;
            Ok((normalize_field_name(name)?, raw_value.trim()))
        })
        .collect()
}

fn require_string_field(kind: &str, field_name: &str, value: Option<String>) -> io::Result<String> {
    let value = value.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} 缺少必填字段 `{field_name}`"),
        )
    })?;

    if value.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} 的 `{field_name}` 不能为空"),
        ));
    }

    Ok(value)
}

fn require_pty_dimension(kind: &str, field_name: &str, value: Option<u16>) -> io::Result<u16> {
    let value = value.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} 缺少必填字段 `{field_name}`"),
        )
    })?;

    if value == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} 的 `{field_name}` 必须大于 0"),
        ));
    }

    Ok(value)
}

fn unknown_pty_field(kind: &str, field_name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{kind} payload 包含未知字段: {field_name}"),
    )
}

/// 默认保存目录。
///
/// 当前统一收敛到工作目录下的 `rdog_downloads/`。
/// 后续若要做可配置路径,以这里为单一收口点继续扩展。
pub fn default_savefile_directory() -> io::Result<PathBuf> {
    Ok(std::env::current_dir()?.join("rdog_downloads"))
}

fn append_json_field_string(buffer: &mut String, first: &mut bool, key: &str, value: &str) {
    append_field_prefix(buffer, first, key);
    let escaped = escape_json_string(value);
    let _ = write!(buffer, "\"{escaped}\"");
}

fn append_json_field_number<T>(buffer: &mut String, first: &mut bool, key: &str, value: Option<T>)
where
    T: std::fmt::Display,
{
    let Some(value) = value else {
        return;
    };
    append_field_prefix(buffer, first, key);
    let _ = write!(buffer, "{value}");
}

fn append_field_prefix(buffer: &mut String, first: &mut bool, key: &str) {
    if !*first {
        buffer.push(',');
    }
    *first = false;
    let _ = write!(buffer, "\"{key}\":");
}

fn sanitize_filename(input: &str) -> io::Result<String> {
    let candidate = Path::new(input)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("非法保存文件名: {input}"),
            )
        })?;

    Ok(candidate.to_owned())
}

fn allocate_save_path(base_dir: &Path, filename: &str) -> PathBuf {
    let initial = base_dir.join(filename);
    if !initial.exists() {
        return initial;
    }

    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("download");
    let extension = path.extension().and_then(|ext| ext.to_str());

    for index in 2.. {
        let candidate_name = match extension {
            Some(extension) => format!("{stem}-{index}.{extension}"),
            None => format!("{stem}-{index}"),
        };
        let candidate = base_dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }

    unreachable!("unbounded filename allocation loop should always return");
}

fn split_object_fields(input: &str) -> io::Result<Vec<&str>> {
    let mut fields = Vec::new();
    let mut start = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (index, byte) in input.as_bytes().iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }

        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b',' if !in_string => {
                let field = input[start..index].trim();
                if field.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("@savefile payload 存在空字段: {input}"),
                    ));
                }
                fields.push(field);
                start = index + 1;
            }
            _ => {}
        }
    }

    if in_string {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@savefile payload 存在未闭合字符串: {input}"),
        ));
    }

    let tail = input[start..].trim();
    if tail.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@savefile payload 末尾存在空字段: {input}"),
        ));
    }
    fields.push(tail);
    Ok(fields)
}

fn split_object_field(field: &str) -> io::Result<(&str, &str)> {
    let mut in_string = false;
    let mut escaped = false;

    for (index, byte) in field.as_bytes().iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }

        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b':' if !in_string => {
                let field_name = field[..index].trim();
                let field_value = field[index + 1..].trim();
                if field_name.is_empty() || field_value.is_empty() {
                    break;
                }
                return Ok((field_name, field_value));
            }
            _ => {}
        }
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("@savefile 字段格式非法: {field}"),
    ))
}

fn normalize_field_name(field_name: &str) -> io::Result<String> {
    let trimmed = field_name.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@savefile 字段名不能为空",
        ));
    }
    Ok(trimmed.trim_matches('"').to_ascii_lowercase())
}

fn parse_optional_u64(input: &str) -> io::Result<Option<u64>> {
    if input.eq_ignore_ascii_case("null") {
        return Ok(None);
    }

    input.parse::<u64>().map(Some).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@savefile 的 id 必须是无符号整数或 null: {input}"),
        )
    })
}

fn parse_u8(input: &str, field_name: &str) -> io::Result<u8> {
    input.parse::<u8>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@savefile 的 {field_name} 必须是无符号整数: {input}"),
        )
    })
}

fn parse_u16(input: &str, field_name: &str) -> io::Result<u16> {
    input.parse::<u16>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("PTY frame 的 {field_name} 必须是无符号整数: {input}"),
        )
    })
}

fn parse_u32(input: &str, field_name: &str) -> io::Result<u32> {
    input.parse::<u32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@savefile 的 {field_name} 必须是无符号整数: {input}"),
        )
    })
}

fn parse_u64(input: &str, field_name: &str) -> io::Result<u64> {
    input.parse::<u64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{field_name} 必须是无符号整数: {input}"),
        )
    })
}

fn parse_json_bool(input: &str, field_name: &str) -> io::Result<bool> {
    match input.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{field_name} 必须是 true/false: {other}"),
        )),
    }
}

fn missing_forward_field(kind: &str, field_name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{kind} 缺少必填字段 `{field_name}`"),
    )
}

/// 帧对象 payload 的未知/非法字段统一错误 (task 帧族与 pty 同风格)。
fn invalid_frame_field(kind: &str, field_name: &str, raw_value: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{kind} 帧包含未知或非法字段 {field_name}: {raw_value}"),
    )
}

fn parse_i32(input: &str, field_name: &str) -> io::Result<i32> {
    input.parse::<i32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("PTY frame 的 {field_name} 必须是整数: {input}"),
        )
    })
}

fn parse_json_string(input: &str) -> io::Result<String> {
    let bytes = input.as_bytes();
    if bytes.len() < 2 || bytes.first() != Some(&b'"') || bytes.last() != Some(&b'"') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@savefile 的字符串字段必须使用双引号包裹: {input}"),
        ));
    }

    let mut decoded = String::with_capacity(input.len().saturating_sub(2));
    let mut chars = input[1..input.len() - 1].chars();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            decoded.push(ch);
            continue;
        }

        let escaped = chars.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("@savefile 字符串转义不完整: {input}"),
            )
        })?;

        match escaped {
            '"' => decoded.push('"'),
            '\\' => decoded.push('\\'),
            '/' => decoded.push('/'),
            'b' => decoded.push('\u{08}'),
            'f' => decoded.push('\u{0C}'),
            'n' => decoded.push('\n'),
            'r' => decoded.push('\r'),
            't' => decoded.push('\t'),
            'u' => {
                let hex = chars.by_ref().take(4).collect::<String>();
                if hex.len() != 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("@savefile unicode 转义不完整: {input}"),
                    ));
                }
                let code = u32::from_str_radix(&hex, 16).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("@savefile unicode 转义非法: {input}"),
                    )
                })?;
                let Some(decoded_char) = char::from_u32(code) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("@savefile unicode 转义非法: {input}"),
                    ));
                };
                decoded.push(decoded_char);
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@savefile 字符串转义不支持该值: \\{other}"),
                ));
            }
        }
    }

    Ok(decoded)
}

fn escape_json_string(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());

    for ch in input.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{08}' => escaped.push_str("\\b"),
            '\u{0C}' => escaped.push_str("\\f"),
            ch if ch.is_control() => {
                let _ = write!(escaped, "\\u{:04x}", ch as u32);
            }
            ch => escaped.push(ch),
        }
    }

    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(name: &str) -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should move forward")
            .as_millis();
        std::env::temp_dir().join(format!("rdog-{name}-{millis}-{}", std::process::id()))
    }

    #[test]
    fn save_file_frame_should_roundtrip_wire_message() {
        let frame = SaveFileFrame {
            request_id: Some(7),
            filename: "shot.jpg".to_owned(),
            mime: "image/jpeg".to_owned(),
            encoding: "base64".to_owned(),
            data: "QUJD".to_owned(),
            quality: Some(75),
            width: Some(1920),
            height: Some(1080),
        };

        let wire = frame.to_wire_message();
        let parsed =
            ControlFrame::parse_inbound_result_message(&wire).expect("wire message should parse");

        assert_eq!(parsed, ControlFrame::SaveFile(frame));
    }

    #[test]
    fn outcome_should_serialize_and_parse_multiline_wire_payload() {
        let outcome = ControlExecutionOutcome {
            outbound_frames: vec![
                ControlFrame::SaveFile(SaveFileFrame {
                    request_id: Some(7),
                    filename: "shot.jpg".to_owned(),
                    mime: "image/jpeg".to_owned(),
                    encoding: "base64".to_owned(),
                    data: "QUJD".to_owned(),
                    quality: Some(75),
                    width: Some(100),
                    height: Some(60),
                }),
                ControlFrame::ResponseLine(r#"@response {"id":7,"value":0}"#.to_owned()),
            ],
        };

        let payload = outcome.to_multiline_wire_payload();
        let parsed =
            ControlFrame::parse_inbound_result_payload(&payload).expect("payload should parse");

        assert_eq!(parsed, outcome.outbound_frames);
    }

    #[test]
    fn response_budget_keeps_small_success_and_error_lines_unchanged() {
        let success = r#"@response {"id":7,"value":0}"#;
        let error = r#"@response {"id":7,"code":64,"error":"bad input"}"#;

        assert_eq!(bound_response_line_with_limits(success, 128, 2), success);
        assert_eq!(bound_response_line_with_limits(error, 128, 2), error);
    }

    #[test]
    fn response_budget_preserves_exact_byte_and_line_boundaries() {
        let exact_bytes = "界".repeat(4);
        assert_eq!(
            bound_response_line_with_limits(&exact_bytes, exact_bytes.len(), 1),
            exact_bytes
        );
        let over_bytes = format!("{exact_bytes}x");
        let bounded = bound_response_line_with_limits(&over_bytes, exact_bytes.len(), 1);
        assert!(bounded.contains("output_budget_exceeded"));

        let exact_lines = "a\nb";
        assert_eq!(
            bound_response_line_with_limits(exact_lines, 128, 2),
            exact_lines
        );
        let over_lines = "a\nb\nc";
        let bounded = bound_response_line_with_limits(over_lines, 128, 2);
        assert!(bounded.contains("output_budget_exceeded"));
    }

    #[test]
    fn response_budget_returns_utf8_safe_structured_preview() {
        let original = format!(
            "@response {{\"id\":7,\"value\":\"{}\"}}",
            "界".repeat(20_000)
        );
        let bounded = ControlExecutionOutcome::from_response_line(original.clone())
            .into_single_response_line();
        assert!(bounded.len() < original.len());

        let payload = bounded
            .strip_prefix("@response ")
            .expect("bounded response should keep response prefix");
        let value: serde_json::Value =
            serde_json::from_str(payload).expect("bounded response should remain valid JSON");
        assert_eq!(value["id"], 7);
        assert_eq!(value["value"]["error_code"], "output_budget_exceeded");
        assert!(value["value"]["output"]["preview"].is_string());
        assert!(value["value"]["output"]["artifact_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("sha256:")));
    }

    #[test]
    fn response_budget_records_total_lines_and_truncates_by_line() {
        let original = "第一行\n第二行\n第三行\n第四行";
        let bounded = bound_response_line_with_limits(original, 4096, 2);
        let value: serde_json::Value = serde_json::from_str(
            bounded
                .strip_prefix("@response ")
                .expect("bounded response should keep response prefix"),
        )
        .expect("bounded response should be valid JSON");
        assert_eq!(value["value"]["output"]["total_lines"], 4);
        assert!(value["value"]["output"]["preview"]
            .as_str()
            .is_some_and(|preview| preview.contains("第二行") && !preview.contains("第三行")));
    }

    #[test]
    fn direct_response_frame_is_bounded_at_wire_boundary() {
        let original = format!("@response {{\"value\":\"{}\"}}", "x".repeat(60_000));
        let frame = ControlFrame::ResponseLine(original.clone());
        let wire = frame.to_wire_message();
        assert!(wire.len() < original.len());
        assert!(wire.contains("output_budget_exceeded"));
    }

    #[test]
    fn pty_frames_should_roundtrip_wire_messages() {
        let frames = vec![
            ControlFrame::PtyReady(PtyReadyFrame {
                session_id: "session-1".to_owned(),
                cols: 120,
                rows: 40,
            }),
            ControlFrame::PtyOutput(PtyOutputFrame {
                session_id: "session-1".to_owned(),
                data: "QUJD".to_owned(),
            }),
            ControlFrame::PtyExit(PtyExitFrame {
                session_id: "session-1".to_owned(),
                exit_code: 0,
                reason: "process_exit".to_owned(),
                ended_at: "1778042000".to_owned(),
            }),
            ControlFrame::PtyClosed(PtyClosedFrame {
                session_id: "session-1".to_owned(),
                reason: "force_close".to_owned(),
                ended_at: "1778042001".to_owned(),
            }),
        ];

        for frame in frames {
            let wire = frame.to_wire_message();
            let parsed =
                ControlFrame::parse_inbound_result_message(&wire).expect("PTY frame should parse");
            assert_eq!(parsed, frame);
        }
    }

    #[test]
    fn pty_stdin_frame_should_roundtrip_wire_message() {
        let frame = PtyStdinFrame {
            session_id: "session-1".to_owned(),
            data: "QUJD".to_owned(),
        };

        let parsed = PtyStdinFrame::parse_wire_message(&frame.to_wire_message())
            .expect("PTY stdin parse should succeed")
            .expect("PTY stdin frame should be present");

        assert_eq!(parsed, frame);
    }

    #[test]
    fn pty_resize_frame_should_roundtrip_wire_message() {
        let frame = PtyResizeFrame {
            session_id: "session-1".to_owned(),
            cols: 132,
            rows: 43,
        };

        let parsed = PtyResizeFrame::parse_wire_message(&frame.to_wire_message())
            .expect("PTY resize parse should succeed")
            .expect("PTY resize frame should be present");

        assert_eq!(parsed, frame);
    }

    #[test]
    fn pty_resize_frame_should_reject_zero_dimensions() {
        let err = PtyResizeFrame::parse_wire_message(
            r#"@pty-resize {"session_id":"session-1","cols":0,"rows":43}"#,
        )
        .expect_err("zero cols should be rejected");

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn save_file_frame_should_save_decoded_bytes_to_directory() {
        let dir = unique_temp_dir("savefile");
        let frame = SaveFileFrame {
            request_id: None,
            filename: "shot.jpg".to_owned(),
            mime: "image/jpeg".to_owned(),
            encoding: "base64".to_owned(),
            data: BASE64_STANDARD.encode(b"ABC"),
            quality: Some(75),
            width: None,
            height: None,
        };

        let saved = frame
            .save_to_directory(&dir)
            .expect("@savefile should save successfully");
        let bytes = fs::read(&saved).expect("saved file should exist");

        assert_eq!(bytes, b"ABC");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_file_frame_should_auto_rename_when_target_exists() {
        let dir = unique_temp_dir("savefile-rename");
        fs::create_dir_all(&dir).expect("temp dir should create");
        fs::write(dir.join("shot.jpg"), b"OLD").expect("seed file should write");

        let frame = SaveFileFrame {
            request_id: None,
            filename: "shot.jpg".to_owned(),
            mime: "image/jpeg".to_owned(),
            encoding: "base64".to_owned(),
            data: BASE64_STANDARD.encode(b"NEW"),
            quality: None,
            width: None,
            height: None,
        };

        let saved = frame
            .save_to_directory(&dir)
            .expect("@savefile should save with renamed file");

        assert_eq!(
            saved.file_name().and_then(|name| name.to_str()),
            Some("shot-2.jpg")
        );
        assert_eq!(fs::read(&saved).expect("renamed file should exist"), b"NEW");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Task/Spawn Phase 2 四帧 wire 格式逐字段验收 (spec §6.3)。
    #[test]
    fn task_frames_wire_format_should_match_spec() {
        let started = ControlFrame::TaskStarted(TaskStartedFrame {
            task_id: "t-a1b2c3d4".to_owned(),
            seq: 7,
            command: "cargo build --release".to_owned(),
        });
        assert_eq!(
            started.to_wire_message(),
            "@task-started {\"task\":\"t-a1b2c3d4\",\"seq\":7,\"command\":\"cargo build --release\"}"
        );

        let progress_no_detail = ControlFrame::TaskProgress(TaskProgressFrame {
            task_id: "t-a1b2c3d4".to_owned(),
            seq: 9,
            step: "build".to_owned(),
            detail: None,
        });
        assert_eq!(
            progress_no_detail.to_wire_message(),
            "@task-progress {\"task\":\"t-a1b2c3d4\",\"seq\":9,\"step\":\"build\"}"
        );

        let progress_with_detail = ControlFrame::TaskProgress(TaskProgressFrame {
            task_id: "t-a1b2c3d4".to_owned(),
            seq: 9,
            step: "build".to_owned(),
            detail: Some("42/120 crates".to_owned()),
        });
        assert_eq!(
            progress_with_detail.to_wire_message(),
            "@task-progress {\"task\":\"t-a1b2c3d4\",\"seq\":9,\"step\":\"build\",\"detail\":\"42/120 crates\"}"
        );

        let completed = ControlFrame::TaskCompleted(TaskCompletedFrame {
            task_id: "t-a1b2c3d4".to_owned(),
            seq: 10,
            exit_code: 0,
        });
        assert_eq!(
            completed.to_wire_message(),
            "@task-completed {\"task\":\"t-a1b2c3d4\",\"seq\":10,\"exit_code\":0}"
        );

        // canceled 终态复用 @task-failed + canceled:true (spec §6.3, 不设独立帧)
        let canceled = ControlFrame::TaskFailed(TaskFailedFrame {
            task_id: "t-a1b2c3d4".to_owned(),
            seq: 10,
            exit_code: -1,
            canceled: true,
        });
        assert_eq!(
            canceled.to_wire_message(),
            "@task-failed {\"task\":\"t-a1b2c3d4\",\"seq\":10,\"exit_code\":-1,\"canceled\":true}"
        );

        let failed = ControlFrame::TaskFailed(TaskFailedFrame {
            task_id: "t-a1b2c3d4".to_owned(),
            seq: 10,
            exit_code: 2,
            canceled: false,
        });
        assert_eq!(
            failed.to_wire_message(),
            "@task-failed {\"task\":\"t-a1b2c3d4\",\"seq\":10,\"exit_code\":2,\"canceled\":false}"
        );
    }
}
