use std::io;

use super::{
    normalize_object_field_name, object_inner, parse_quoted_payload, require_non_empty_payload,
    split_object_field, split_object_fields,
};
use crate::control_protocol::{ForwardCloseRequest, ForwardOpenRequest};

/// `@forward:{remote:"127.0.0.1:9222",listen:"127.0.0.1:9222",ttl_ms:1800000}`
///
/// 只收对象形态: 端口转发有两个端点 + 寿命 + 策略开关, 字符串简写会逼人记位置。
/// 端点字段的解析/归一 (默认 host、默认端口、loopback 判定) 在
/// `control_forward::ForwardEndpoint` —— 协议层只负责「拿到了哪些原始字符串」。
pub(crate) fn parse_forward_payload(input: &str) -> io::Result<ForwardOpenRequest> {
    let inner = object_inner(input, "@forward")?;
    if inner.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@forward 对象 payload 不能为空",
        ));
    }

    let mut remote = None::<String>;
    let mut listen = None::<String>;
    let mut ttl_ms = None::<u64>;
    let mut allow_non_loopback_dial = None::<bool>;
    let mut require_daemon_instance = false;

    for field in split_object_fields(inner)? {
        let (field_name, raw_value) = split_object_field(field)?;
        let field_name = normalize_object_field_name(field_name)?;
        let raw_value = raw_value.trim();

        match field_name.as_str() {
            "remote" => remote = Some(parse_quoted_payload(raw_value)?),
            "listen" => listen = Some(parse_quoted_payload(raw_value)?),
            "ttl_ms" => ttl_ms = Some(parse_forward_u64("ttl_ms", raw_value)?),
            "allow_non_loopback_dial" => {
                allow_non_loopback_dial =
                    Some(parse_forward_bool("allow_non_loopback_dial", raw_value)?)
            }
            "require_daemon_instance" => {
                require_daemon_instance = parse_forward_bool("require_daemon_instance", raw_value)?
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@forward 对象 payload 包含未知字段: {field_name}"),
                ))
            }
        }
    }

    Ok(ForwardOpenRequest {
        remote: require_non_empty_payload("forward.remote", remote.unwrap_or_default(), |value| {
            value
        })?,
        listen: listen.filter(|value| !value.is_empty()),
        ttl_ms,
        allow_non_loopback_dial: allow_non_loopback_dial.unwrap_or(false),
        require_daemon_instance,
    })
}

pub(crate) fn parse_forward_close_payload(input: &str) -> io::Result<ForwardCloseRequest> {
    let inner = object_inner(input, "@forward-close")?;
    if inner.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@forward-close 对象 payload 不能为空",
        ));
    }

    let mut forward_id = None::<String>;

    for field in split_object_fields(inner)? {
        let (field_name, raw_value) = split_object_field(field)?;
        let field_name = normalize_object_field_name(field_name)?;
        let raw_value = raw_value.trim();

        match field_name.as_str() {
            "forward_id" => forward_id = Some(parse_quoted_payload(raw_value)?),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@forward-close 对象 payload 包含未知字段: {field_name}"),
                ))
            }
        }
    }

    Ok(ForwardCloseRequest {
        forward_id: require_non_empty_payload(
            "forward-close.forward_id",
            forward_id.unwrap_or_default(),
            |value| value,
        )?,
    })
}

fn parse_forward_u64(field_name: &str, input: &str) -> io::Result<u64> {
    input.parse::<u64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@forward 的 `{field_name}` 必须是无符号整数: {input}"),
        )
    })
}

fn parse_forward_bool(field_name: &str, input: &str) -> io::Result<bool> {
    match input {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@forward 的 `{field_name}` 必须是 true/false: {other}"),
        )),
    }
}
