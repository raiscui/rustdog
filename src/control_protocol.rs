use std::io;

mod parsers;

pub(crate) use self::parsers::{
    normalize_object_field_name, object_inner, parse_compact_fields, parse_quoted_payload,
    resolve_compact_selector, split_object_field, split_object_fields, CompactWindowSelector,
};

use self::parsers::{
    parse_agent_ack_payload, parse_agent_name_payload, parse_cancel_payload, parse_cmd_payload,
    parse_computer_act_payload, parse_control_header, parse_file_cancel_payload,
    parse_forward_close_payload, parse_forward_payload, parse_key_payload, parse_open_app_payload,
    parse_pty_attach_payload, parse_pty_close_payload, parse_pty_detach_payload, parse_pty_payload,
    parse_screenshot_payload, parse_spawn_payload, parse_task_id_payload,
    parse_task_output_payload, parse_wait_payload, require_non_empty_payload,
};

use crate::control_ax::{
    parse_ax_action_payload, parse_ax_find_payload, parse_ax_focus_payload, parse_ax_get_payload,
    parse_ax_press_payload, parse_ax_press_sequence_payload, parse_ax_scroll_payload,
    parse_ax_set_value_payload, parse_ax_tree_payload, parse_type_text_payload, AxActionRequest,
    AxFindQuery, AxFindRequest, AxFocusRequest, AxGetRequest, AxMode, AxPressRequest,
    AxPressSequenceRequest, AxScrollRequest, AxSetValueRequest, AxTreeRequest, TypeTextRequest,
    DEFAULT_AX_DEPTH, DEFAULT_AX_INCLUDE_VALUES, DEFAULT_AX_MAX_ELEMENTS,
};
use crate::control_bootstrap::{parse_bootstrap_payload, BootstrapRequest};
use crate::control_flow::{parse_flow_payload, FlowRequest};
use crate::control_frames::SaveFileFrame;
use crate::control_gui_bench::{parse_gui_bench_payload, GuiBenchRequest};
use crate::control_mouse::{
    parse_click_payload, parse_drag_payload, parse_mouse_button_payload, parse_mouse_move_payload,
    parse_wheel_payload, ClickRequest, DragRequest, MouseButtonRequest, MouseMoveRequest,
    WheelRequest,
};
use crate::control_observation::{
    parse_observe_payload, ObserveRequest, SelectorGetRequest, SelectorRefindPolicy,
    SelectorRefindRequest, SelectorRefindSource, SelectorResolveRequest,
};
use crate::control_recording::control_handler::RecordRequest;
use crate::control_recording::protocol::{
    parse_record_cancel_payload, parse_record_mark_payload, parse_record_start_payload,
    parse_record_status_payload, parse_record_stop_payload,
};
use crate::control_web::{
    parse_web_act_payload, parse_web_find_payload, WebActRequest, WebFindRequest,
};
use crate::control_window::{
    parse_window_activate_payload, parse_window_close_payload, parse_window_find_payload,
    parse_window_resize_payload, WindowActivateRequest, WindowCloseRequest, WindowFindRequest,
    WindowResizeRequest,
};

/// 行级控制协议的解析结果。
///
/// 这里故意只处理“一整行文本”的判定:
/// - `@...` 进入控制协议
/// - `@@...` 退回字面 shell 文本
/// - 其他内容保持普通 shell 文本语义
#[derive(Debug, Clone, PartialEq)]
pub enum ControlParseResult {
    LiteralShellLine(String),
    Control(ControlRequest),
}

/// 首版支持的控制命令。
#[derive(Debug, Clone, PartialEq)]
pub enum ControlCommand {
    Ping,
    Coding(crate::coding::model::CodingRequest),
    Key(KeyRequest),
    Paste(PasteRequest),
    Script(String),
    PtyOpen(PtyOpenRequest),
    /// 端口转发会话 (specs/rdog-port-forward-plan.md)。与 `@pty` 同层:
    /// 只在流式会话上被接收端认领, 不是 one-shot 请求。
    ForwardOpen(ForwardOpenRequest),
    ForwardClose(ForwardCloseRequest),
    PtyClose(PtyCloseRequest),
    PtyDetach(PtyDetachRequest),
    PtyAttach(PtyAttachRequest),
    Screenshot(ScreenshotRequest),
    /// CDP 远程通道 (specs/cdp-remote-lane-spec.md): 透传任意 CDP 方法
    Cdp(crate::control_cdp::CdpRequest),
    /// 列出 debug 端口上的 targets
    CdpTargets(u16),
    /// 双向分块文件传输 (specs/file-transfer-control-spec.md)
    /// 变体存原始 JSON payload (与 Script 同模式, 执行层解析)
    FilePutFile(String),
    FileGetFile(String),
    FileChunk(String),
    FileEnd(String),
    FileRead(String),
    FileCancel(String),
    FileList,
    /// 在指定页执行 JS (Runtime.evaluate)
    CdpEval(crate::control_cdp::CdpEvalRequest),
    /// 直接 spawn 可执行文件, 同步等退出 + 退出码 (不经 shell, 参数逐个原样)
    Run(crate::control_actions::RunRequest),
    MouseMove(MouseMoveRequest),
    MouseButton(MouseButtonRequest),
    Click(ClickRequest),
    Drag(DragRequest),
    Wheel(WheelRequest),
    AxTree(AxTreeRequest),
    AxFind(AxFindRequest),
    AxGet(AxGetRequest),
    AxFocus(AxFocusRequest),
    AxScroll(AxScrollRequest),
    AxAction(AxActionRequest),
    AxPress(AxPressRequest),
    AxPressSequence(AxPressSequenceRequest),
    AxSetValue(AxSetValueRequest),
    TypeText(TypeTextRequest),
    WindowFind(WindowFindRequest),
    WindowActivate(WindowActivateRequest),
    WindowClose(WindowCloseRequest),
    WindowResize(WindowResizeRequest),
    WebFind(WebFindRequest),
    WebAct(WebActRequest),
    GuiBench(GuiBenchRequest),
    Bootstrap(BootstrapRequest),
    Flow(FlowRequest),
    Capabilities,
    Observe(ObserveRequest),
    SelectorGet(SelectorGetRequest),
    SelectorResolve(SelectorResolveRequest),
    SelectorRefind(SelectorRefindRequest),
    SaveFile(SaveFileFrame),
    Wait(WaitRequest),
    OpenApp(OpenAppRequest),
    Cancel(CancelRequest),
    ComputerAct(ComputerActRequest),
    Record(RecordRequest),
    /// Phase 1 后台任务四原语 (specs/rdog-task-spawn-control-plan.md)。
    Spawn(SpawnRequest),
    TaskStatus(TaskIdRequest),
    TaskOutput(TaskOutputRequest),
    TaskCancel(TaskIdRequest),
    /// agent messaging Phase 3 (issue #71/#73): mailbox 的注册/补拉/ack。
    AgentRegister(AgentNameRequest),
    AgentInbox(AgentNameRequest),
    AgentAck(AgentAckRequest),
    AgentCard(AgentNameRequest),
    /// ticket 08 + 21: composite 复合命令 (e.g., hotkey_click = key down + click + key up)
    /// mod.rs dispatch_underlying 顺序执行每个 sub-command, 任一失败回滚已执行的 (modifier release)。
    Composite(Vec<ControlCommand>),
}

pub const DEFAULT_KEY_HOLD_MS: u64 = 200;
pub const DEFAULT_SCREENSHOT_QUALITY: u8 = 75;

/// `@wait` 的结构化请求。
///
/// 让 daemon 端 worker 线程 sleep 一段毫秒数,主要用于:
/// - `@computer-act` action=`wait` 的底层原语 (ticket 01, ADR-0003)
/// - `@flow` 步骤间的固定间隔 (LP 跟随项)
/// - 调试 / 节流场景
///
/// 不接受负数 / 非整数,只接受对象 payload
/// `@wait#N:{duration_ms:N}`。duration_ms==0 合法 (立即返回,无 sleep)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitRequest {
    pub duration_ms: u64,
}

/// `@spawn` 的结构化请求 (specs/rdog-task-spawn-control-plan.md Phase 1)。
///
/// `command` 是完整 shell 命令文本 (与 `@cmd` 同语义, 支持管道/引号);
/// `cwd` 可选, 缺省继承 daemon 工作目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub command: String,
    pub cwd: Option<String>,
}

/// `@task-status` / `@task-cancel` 的结构化请求: 单个 task id。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskIdRequest {
    pub task_id: String,
}

/// `@agent-register` / `@agent-inbox` 的结构化请求: 单个 agent name。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentNameRequest {
    pub agent_name: String,
}

/// `@agent-ack` 的结构化请求: agent name + 被确认的消息 id。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAckRequest {
    pub agent_name: String,
    pub message_id: String,
}

/// `@task-output` 的结构化请求: task id + 尾部行数 (默认 80)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOutputRequest {
    pub task_id: String,
    pub lines: usize,
}

/// `@open-app` 的结构化请求。
///
/// macOS 上由 daemon 走 `open -a <app_name>`;其他平台返回
/// `error_code:"platform_unsupported"` (LP1 跟进 Linux/Windows)。
///
/// `wait_ms` 是让被启动 app 完成初次绘制/加载的等待时长 (默认 1500ms),
/// 不是 timeout — `wait_ms==0` 合法 (立即返回,不等启动)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAppRequest {
    pub app_name: String,
    pub wait_ms: u64,
}

/// `@cancel#seq` 的结构化请求。
///
/// 让 in-flight 命令 `target_seq` 被取消。被取消命令的 response
/// 携带 `error_code:"cancelled"`, `evidence.cancelled_at_step` 标明
/// 取消发生在哪个 await 点。
///
/// 若 `target_seq` 不在 cancel registry (已完成 / 从未存在),
/// 取消命令本身仍 OK,只是登记无 op — 返回 `unknown_target_seq`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRequest {
    pub target_seq: u64,
}

/// `@computer-act` 的结构化请求 (rdog 适配 Mano-CUA 16 动作中的 13 个 daemon-side action)。
///
/// 顶层 envelope: `schema` / `action` / `args` 三必填 + `verify` /
/// `observation_id` / `timeout_ms` / `trace` / `epoch` 五个可选
/// (后续 ticket 11/12/16/18 实际使用; `epoch` 由 feature/observe-epoch-stale-reject 引入)。
///
/// `args` 是 `serde_json::Value` 形式的对象,内部字段取决于 `action`。
/// 路由层 (`control_computer_act`) 把它转译成底层 `ControlCommand`。
///
/// `epoch` (可选): 客户端从 `@observe` 响应顶层读到的 `epoch` 值;提供时必须
/// 与 `observation_id` 同一对使用,daemon 在 dispatch 之前 fast-reject 不匹配的
/// epoch (返回 `STALE_OBSERVATION_EPOCH`)。不提供 = 走原 TTL 路径,行为不变。
#[derive(Debug, Clone, PartialEq)]
pub struct ComputerActRequest {
    pub schema: String,
    pub action: String,
    pub args: serde_json::Value,
    pub verify: Option<String>,
    pub postcondition: Option<ComputerActPostcondition>,
    pub observation_id: Option<String>,
    pub timeout_ms: Option<u64>,
    pub trace: Option<String>,
    pub epoch: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputerActPostconditionKind {
    Exists,
    NotExists,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputerActPostcondition {
    pub kind: ComputerActPostconditionKind,
    pub query: AxFindQuery,
}

/// `@paste` 的结构化请求。
///
/// 当前语义分两条线:
/// - 裸 `@paste` / `@paste#id`: 当前远端前台焦点的热键粘贴
/// - `@paste:"text"`: legacy 文本注入兼容层,不建议作为普通文本输入路径
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteRequest {
    pub kind: PasteRequestKind,
}

impl PasteRequest {
    pub fn hotkey() -> Self {
        Self {
            kind: PasteRequestKind::GlobalHotkey,
        }
    }

    pub fn legacy_text(text: impl Into<String>) -> Self {
        Self {
            kind: PasteRequestKind::LegacyTextInjection(text.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteRequestKind {
    GlobalHotkey,
    LegacyTextInjection(String),
}

/// `@key` 的结构化请求。
///
/// 旧字符串写法会先被提升成这个结构:
/// - `@key:"right-option"`
///   -> `KeyRequest { key: "right-option", hold_ms: 200, mode: PressRelease }`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRequest {
    pub key: String,
    pub hold_ms: u64,
    pub mode: KeyMode,
    pub delivery: KeyDelivery,
    pub pid: Option<i32>,
    pub window_id: Option<String>,
    pub response_mode: KeyResponseMode,
}

impl KeyRequest {
    pub fn legacy(key: impl Into<String>, hold_ms: u64, mode: KeyMode) -> Self {
        Self {
            key: key.into(),
            hold_ms,
            mode,
            delivery: KeyDelivery::Global,
            pid: None,
            window_id: None,
            response_mode: KeyResponseMode::Legacy,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum KeyMode {
    PressRelease,
    Press,
    Release,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum KeyDelivery {
    Global,
    PidTargeted,
    WindowTargeted,
}

impl KeyDelivery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::PidTargeted => "pid-targeted",
            Self::WindowTargeted => "window-targeted",
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum KeyResponseMode {
    Legacy,
    Structured,
}

/// `@screenshot` 的结构化请求。
///
/// 默认走完整虚拟桌面截图,这样截图证据和后续鼠标坐标能共享同一套
/// `os-logical` 坐标语义。显式 `display:"primary"` 保留为兼容入口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotRequest {
    pub target: ScreenshotTarget,
    /// 仅当 `target:"window"` 时存在。display 默认路径始终保持没有窗口目标。
    pub window: Option<ScreenshotWindowTarget>,
    pub display: ScreenshotDisplaySelector,
    pub layout: ScreenshotLayout,
    pub coordinate_space: ScreenshotCoordinateSpace,
    pub quality: u8,
    pub include_ax: bool,
    /// OCR 内容层 (specs/rdog-ocr-content-layer-plan.md): 请求识别文本框,
    /// 结果作为 manifest 的 `rdog.ocr.v1` 层返回。引擎不可用时请求级失败。
    pub include_ocr: bool,
    pub ax_required: bool,
    pub ax_mode: AxMode,
    pub ax_depth: u8,
    pub ax_max_elements: u16,
    pub ax_include_values: bool,
}

impl Default for ScreenshotRequest {
    fn default() -> Self {
        Self {
            target: ScreenshotTarget::Display,
            window: None,
            display: ScreenshotDisplaySelector::All,
            layout: ScreenshotLayout::Composite,
            coordinate_space: ScreenshotCoordinateSpace::OsLogical,
            quality: DEFAULT_SCREENSHOT_QUALITY,
            include_ax: false,
            include_ocr: false,
            ax_required: false,
            ax_mode: AxMode::Full,
            ax_depth: DEFAULT_AX_DEPTH,
            ax_max_elements: DEFAULT_AX_MAX_ELEMENTS,
            ax_include_values: DEFAULT_AX_INCLUDE_VALUES,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ScreenshotTarget {
    Display,
    Window,
}

/// 窗口截图只接受稳定到本次控制会话的定位器。
///
/// `window_id` 适合刚从 `@window-find` 获得的目标;ref 需要带 observation id,
/// 这样 daemon 可以在动作前重新绑定真实窗口,不会裁剪陈旧坐标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotWindowTarget {
    pub window_id: Option<String>,
    pub ref_id: Option<String>,
    pub observation_id: Option<String>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ScreenshotDisplaySelector {
    All,
    Primary,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ScreenshotLayout {
    Composite,
    Single,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ScreenshotCoordinateSpace {
    OsLogical,
}

/// 远程 PTY 会话打开请求。
///
/// `args` 是传给 `cmd` 的其余 argv,不再重复包含 `argv[0]`。
/// 这样对象协议只保留一个程序名真相源,看起来也更符合直觉。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyOpenRequest {
    pub cmd: String,
    pub args: Vec<String>,
    pub cols: u16,
    pub rows: u16,
}

/// `@forward` 的结构化请求 (specs/rdog-port-forward-plan.md)。
///
/// 端点归一与 loopback 判定在 `control_forward::ForwardEndpoint`, 因为客户端 CLI 与
/// daemon 准入策略必须用同一份判定 —— 协议层只保留收到的原始字符串。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardOpenRequest {
    pub remote: String,
    pub listen: Option<String>,
    pub ttl_ms: Option<u64>,
    pub allow_non_loopback_dial: bool,
    pub require_daemon_instance: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardCloseRequest {
    pub forward_id: String,
}

/// out-of-band PTY 关闭请求。
///
/// 这个请求不走 PTY stdin,避免 `~.` 这类 in-band escape 污染远端 TUI。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyCloseRequest {
    pub session_id: String,
}

/// out-of-band PTY detach 请求。
///
/// detach 只解绑当前 attached 控制端,不结束 PTY 进程。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyDetachRequest {
    pub session_id: String,
}

/// 重新接管一个 detached PTY session。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyAttachRequest {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// 一条结构化的 control 请求。
///
/// `request_id` 只作用于显式 `@...` 协议请求。
/// 普通 shell 行仍然按顺序流处理,不强行附会 id。
#[derive(Debug, Clone, PartialEq)]
pub struct ControlRequest {
    pub request_id: Option<u64>,
    pub command: ControlCommand,
}

/// 解析一行输入,决定它属于控制协议还是普通 shell 文本。
pub fn parse_control_line(line: &str) -> io::Result<ControlParseResult> {
    let line = line.trim_end_matches(['\r', '\n']);

    if let Some(escaped) = line.strip_prefix("@@") {
        return Ok(ControlParseResult::LiteralShellLine(format!("@{escaped}")));
    }

    if !line.starts_with('@') {
        return Ok(ControlParseResult::LiteralShellLine(line.to_owned()));
    }

    let command = line[1..].trim_start();
    // 2026-08-04 (LLM 兼容): 模型常写 `@window-find app:Terminal` /
    // `@window-find {json}` (空格分隔参数) 而非冒号分隔。这里把
    // "命令名 + 空格 + 参数" 归一化为标准 payload, 与冒号写法等价。
    // 仅当命令不含 ':' 且存在非空空格后缀时触发, 不干扰既有冒号语法。
    let command: String = if let Some(space_idx) = command.find(char::is_whitespace) {
        // 先遇到空格: 检查空格前是否是完整命令名 (不含 ':'),
        // 是则把剩余部分当作 payload 归一化为冒号形式。
        let head = &command[..space_idx];
        if head.contains(':') {
            command.to_owned()
        } else {
            let rest = command[space_idx..].trim();
            if rest.is_empty() {
                command.to_owned()
            } else {
                // `window-find app:Terminal` -> `window-find:app:Terminal`,
                // `window-find {json}` -> `window-find:{json}`。
                format!("{head}:{rest}")
            }
        }
    } else {
        command.to_owned()
    };
    let has_payload = command.contains(':');
    let (kind, request_id) = parse_control_header(&command)?;

    if kind.eq_ignore_ascii_case("ping") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Ping,
        }));
    }

    if kind.eq_ignore_ascii_case("screenshot") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Screenshot(ScreenshotRequest::default()),
        }));
    }

    if kind.eq_ignore_ascii_case("paste") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Paste(PasteRequest::hotkey()),
        }));
    }

    if kind.eq_ignore_ascii_case("capabilities") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Capabilities,
        }));
    }

    if kind.eq_ignore_ascii_case("bootstrap") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Bootstrap(BootstrapRequest::default()),
        }));
    }

    if kind.eq_ignore_ascii_case("observe") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Observe(ObserveRequest::default()),
        }));
    }
    if kind.eq_ignore_ascii_case("record-status") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Record(
                crate::control_recording::protocol::parse_record_status_payload("")?,
            ),
        }));
    }
    if kind.eq_ignore_ascii_case("record-stop") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Record(
                crate::control_recording::protocol::parse_record_stop_payload("")?,
            ),
        }));
    }
    if kind.eq_ignore_ascii_case("record-cancel") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::Record(
                crate::control_recording::protocol::parse_record_cancel_payload("")?,
            ),
        }));
    }

    // 2026-08-05 (LLM 兼容): 裸 @window-find 返回全部窗口 (空 query 在
    // backend 层匹配所有窗口)。模型常发无参数 window-find 期望看到窗口列表,
    // 旧行为报"无效控制指令"让模型无从修正。
    if kind.eq_ignore_ascii_case("window-find") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::WindowFind(WindowFindRequest {
                query: Default::default(),
                display_scope: None,
                limit: 20,
                include_state: true,
                include_recipes: true,
            }),
        }));
    }

    // `@file-list` 与上面几个裸动词同理: 无 payload 是它唯一的正常形态。
    // 不加这一支的话, 行协议上 `@file-list` 会落到下面"缺少 `:`"的错误分支 ——
    // 回收原语的回读入口就只能在单测里调函数, agent 拿不到。
    if kind.eq_ignore_ascii_case("file-list") && !has_payload {
        return Ok(ControlParseResult::Control(ControlRequest {
            request_id,
            command: ControlCommand::FileList,
        }));
    }

    let Some((_, payload)) = command.split_once(':') else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("无效控制指令: {line}"),
        ));
    };

    // 大多数控制命令保持既有的空白规整语义。`@cmd` 则必须保留 payload 的
    // 物理行边界,否则前导换行会在单行校验前被隐藏。
    let raw_payload = payload;
    let payload = raw_payload.trim();
    let control = match kind.trim().to_ascii_lowercase().as_str() {
        "coding" => {
            if payload.len() > 256 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "coding request exceeds wire limit",
                ));
            }
            let request: crate::coding::model::CodingRequest = serde_json::from_str(payload)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            request
                .validate()
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            ControlCommand::Coding(request)
        }
        "key" => ControlCommand::Key(parse_key_payload(payload)?),
        "paste" => {
            let payload = parse_quoted_payload(payload)?;
            require_non_empty_payload("paste", payload, |payload| {
                ControlCommand::Paste(PasteRequest::legacy_text(payload))
            })?
        }
        "script" => {
            let payload = parse_quoted_payload(payload)?;
            require_non_empty_payload("script", payload, ControlCommand::Script)?
        }
        "cmd" => {
            let payload = parse_cmd_payload(raw_payload)?;
            require_non_empty_payload("cmd", payload, ControlCommand::Script)?
        }
        "run" => ControlCommand::Run(crate::control_actions::parse_run_payload(payload)?),
        "pty" => ControlCommand::PtyOpen(parse_pty_payload(payload)?),
        "forward" => ControlCommand::ForwardOpen(parse_forward_payload(payload)?),
        "forward-close" => ControlCommand::ForwardClose(parse_forward_close_payload(payload)?),
        // @spawn 用 raw_payload (与 @cmd 同理): shell 文本必须保留物理行边界,
        // 不能被上层的 trim 隐藏前导/尾随空白
        "spawn" => ControlCommand::Spawn(parse_spawn_payload(raw_payload)?),
        "task-status" => ControlCommand::TaskStatus(parse_task_id_payload("task-status", payload)?),
        "task-output" => ControlCommand::TaskOutput(parse_task_output_payload(payload)?),
        "task-cancel" => ControlCommand::TaskCancel(parse_task_id_payload("task-cancel", payload)?),
        "agent-register" => {
            ControlCommand::AgentRegister(parse_agent_name_payload("agent-register", payload)?)
        }
        "agent-inbox" => {
            ControlCommand::AgentInbox(parse_agent_name_payload("agent-inbox", payload)?)
        }
        "agent-ack" => ControlCommand::AgentAck(parse_agent_ack_payload(payload)?),
        "agent-card" => ControlCommand::AgentCard(parse_agent_name_payload("agent-card", payload)?),
        "pty-close" => ControlCommand::PtyClose(parse_pty_close_payload(payload)?),
        "pty-detach" => ControlCommand::PtyDetach(parse_pty_detach_payload(payload)?),
        "pty-attach" => ControlCommand::PtyAttach(parse_pty_attach_payload(payload)?),
        "screenshot" => ControlCommand::Screenshot(parse_screenshot_payload(payload)?),
        "mouse-move" => ControlCommand::MouseMove(parse_mouse_move_payload(payload)?),
        "mouse-button" => ControlCommand::MouseButton(parse_mouse_button_payload(payload)?),
        "click" => ControlCommand::Click(parse_click_payload(payload)?),
        "drag" => ControlCommand::Drag(parse_drag_payload(payload)?),
        "wheel" => ControlCommand::Wheel(parse_wheel_payload(payload)?),
        "ax-tree" => ControlCommand::AxTree(parse_ax_tree_payload(payload)?),
        "ax-find" => ControlCommand::AxFind(parse_ax_find_payload(payload)?),
        "ax-get" => ControlCommand::AxGet(parse_ax_get_payload(payload)?),
        "ax-focus" => ControlCommand::AxFocus(parse_ax_focus_payload(payload)?),
        "ax-scroll" => ControlCommand::AxScroll(parse_ax_scroll_payload(payload)?),
        "ax-action" => ControlCommand::AxAction(parse_ax_action_payload(payload)?),
        "ax-press" => ControlCommand::AxPress(parse_ax_press_payload(payload)?),
        "ax-press-sequence" => {
            ControlCommand::AxPressSequence(parse_ax_press_sequence_payload(payload)?)
        }
        "ax-set-value" => ControlCommand::AxSetValue(parse_ax_set_value_payload(payload)?),
        "type-text" => ControlCommand::TypeText(parse_type_text_payload(payload)?),
        "window-find" => ControlCommand::WindowFind(parse_window_find_payload(payload)?),
        "window-activate" => {
            ControlCommand::WindowActivate(parse_window_activate_payload(payload)?)
        }
        "window-close" => ControlCommand::WindowClose(parse_window_close_payload(payload)?),
        "window-resize" => ControlCommand::WindowResize(parse_window_resize_payload(payload)?),
        "web-find" => ControlCommand::WebFind(parse_web_find_payload(payload)?),
        "web-act" => ControlCommand::WebAct(parse_web_act_payload(payload)?),
        "gui-bench" => ControlCommand::GuiBench(parse_gui_bench_payload(payload)?),
        "bootstrap" => ControlCommand::Bootstrap(parse_bootstrap_payload(payload)?),
        "flow" => ControlCommand::Flow(parse_flow_payload(payload)?),
        "observe" => ControlCommand::Observe(parse_observe_payload(payload)?),
        "selector-get" => ControlCommand::SelectorGet(parse_selector_get_payload(payload)?),
        "selector-resolve" => {
            ControlCommand::SelectorResolve(parse_selector_resolve_payload(payload)?)
        }
        "selector-refind" => {
            ControlCommand::SelectorRefind(parse_selector_refind_payload(payload)?)
        }
        "cdp" => ControlCommand::Cdp(crate::control_cdp::parse_cdp_request(payload)?),
        "put-file" => ControlCommand::FilePutFile(payload.to_owned()),
        "get-file" => ControlCommand::FileGetFile(payload.to_owned()),
        "file-chunk" => ControlCommand::FileChunk(payload.to_owned()),
        "file-end" => ControlCommand::FileEnd(payload.to_owned()),
        "file-read" => ControlCommand::FileRead(payload.to_owned()),
        "file-cancel" => ControlCommand::FileCancel(parse_file_cancel_payload(payload)?),
        "file-list" => ControlCommand::FileList,
        "cdp-targets" => {
            ControlCommand::CdpTargets(crate::control_cdp::parse_cdp_targets_request(payload)?)
        }
        "cdp-eval" => ControlCommand::CdpEval(crate::control_cdp::parse_cdp_eval_request(payload)?),
        "capabilities" => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "@capabilities 不接受 payload,请直接发送 @capabilities 或 @capabilities#id",
            ))
        }
        "savefile" => ControlCommand::SaveFile(SaveFileFrame::parse_object_payload(payload)?),
        "wait" => ControlCommand::Wait(parse_wait_payload(payload)?),
        "open-app" => ControlCommand::OpenApp(parse_open_app_payload(payload)?),
        "cancel#seq" => ControlCommand::Cancel(parse_cancel_payload(payload)?),
        "computer-act" => ControlCommand::ComputerAct(parse_computer_act_payload(payload)?),
        "record-start" => ControlCommand::Record(parse_record_start_payload(payload)?),
        "record-status" => ControlCommand::Record(parse_record_status_payload(payload)?),
        "record-mark" => ControlCommand::Record(parse_record_mark_payload(payload)?),
        "record-stop" => ControlCommand::Record(parse_record_stop_payload(payload)?),
        "record-cancel" => ControlCommand::Record(parse_record_cancel_payload(payload)?),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("不支持的控制指令类型: {}", kind.trim()),
            ))
        }
    };

    Ok(ControlParseResult::Control(ControlRequest {
        request_id,
        command: control,
    }))
}

fn parse_selector_get_payload(input: &str) -> io::Result<SelectorGetRequest> {
    let inner = object_inner(input, "@selector-get")?;
    if inner.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@selector-get 对象 payload 不能为空",
        ));
    }

    let mut selector_id = None::<String>;
    let mut include_history = None::<bool>;
    for field in split_object_fields(inner)? {
        let (field_name, raw_value) = split_object_field(field)?;
        let field_name = normalize_object_field_name(field_name)?;
        match field_name.as_str() {
            "selector_id" => assign_selector_field(
                &mut selector_id,
                "selector_id",
                "@selector-get",
                parse_quoted_payload(raw_value.trim())?,
            )?,
            "include_history" => assign_selector_field(
                &mut include_history,
                "include_history",
                "@selector-get",
                parse_selector_bool("@selector-get", "include_history", raw_value.trim())?,
            )?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@selector-get 不支持字段: {field_name}"),
                ));
            }
        }
    }

    Ok(SelectorGetRequest {
        selector_id: require_selector_string("@selector-get.selector_id", selector_id)?,
        include_history: include_history.unwrap_or(false),
    })
}

fn parse_selector_resolve_payload(input: &str) -> io::Result<SelectorResolveRequest> {
    let inner = object_inner(input, "@selector-resolve")?;
    if inner.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@selector-resolve 对象 payload 不能为空",
        ));
    }

    let mut selector_id = None::<String>;
    let mut limit = None::<u16>;
    let mut dry_run = None::<bool>;
    let mut include_explanations = None::<bool>;
    for field in split_object_fields(inner)? {
        let (field_name, raw_value) = split_object_field(field)?;
        let field_name = normalize_object_field_name(field_name)?;
        let raw_value = raw_value.trim();
        match field_name.as_str() {
            "selector_id" => assign_selector_field(
                &mut selector_id,
                "selector_id",
                "@selector-resolve",
                parse_quoted_payload(raw_value)?,
            )?,
            "limit" => assign_selector_field(
                &mut limit,
                "limit",
                "@selector-resolve",
                parse_selector_limit("@selector-resolve", raw_value)?,
            )?,
            "dry_run" => assign_selector_field(
                &mut dry_run,
                "dry_run",
                "@selector-resolve",
                parse_selector_bool("@selector-resolve", "dry_run", raw_value)?,
            )?,
            "include_explanations" => assign_selector_field(
                &mut include_explanations,
                "include_explanations",
                "@selector-resolve",
                parse_selector_bool("@selector-resolve", "include_explanations", raw_value)?,
            )?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@selector-resolve 不支持字段: {field_name}"),
                ));
            }
        }
    }

    Ok(SelectorResolveRequest {
        selector_id: require_selector_string("@selector-resolve.selector_id", selector_id)?,
        limit: limit.unwrap_or(10),
        dry_run: dry_run.unwrap_or(true),
        include_explanations: include_explanations.unwrap_or(true),
    })
}

fn parse_selector_refind_payload(input: &str) -> io::Result<SelectorRefindRequest> {
    let inner = object_inner(input, "@selector-refind")?;
    if inner.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@selector-refind 对象 payload 不能为空",
        ));
    }

    let mut selector_id = None::<String>;
    let mut limit = None::<u16>;
    let mut policy = None::<SelectorRefindPolicy>;
    let mut min_confidence_milli = None::<u16>;
    let mut include_explanations = None::<bool>;
    let mut include_history = None::<bool>;
    let mut source = None::<SelectorRefindSource>;

    for field in split_object_fields(inner)? {
        let (field_name, raw_value) = split_object_field(field)?;
        let field_name = normalize_object_field_name(field_name)?;
        let raw_value = raw_value.trim();
        match field_name.as_str() {
            "selector_id" => assign_selector_field(
                &mut selector_id,
                "selector_id",
                "@selector-refind",
                parse_quoted_payload(raw_value)?,
            )?,
            "limit" => assign_selector_field(
                &mut limit,
                "limit",
                "@selector-refind",
                parse_selector_limit("@selector-refind", raw_value)?,
            )?,
            "policy" => assign_selector_field(
                &mut policy,
                "policy",
                "@selector-refind",
                parse_selector_refind_policy(raw_value)?,
            )?,
            "min_confidence" => assign_selector_field(
                &mut min_confidence_milli,
                "min_confidence",
                "@selector-refind",
                parse_selector_min_confidence(raw_value)?,
            )?,
            "include_explanations" => assign_selector_field(
                &mut include_explanations,
                "include_explanations",
                "@selector-refind",
                parse_selector_bool("@selector-refind", "include_explanations", raw_value)?,
            )?,
            "include_history" => assign_selector_field(
                &mut include_history,
                "include_history",
                "@selector-refind",
                parse_selector_bool("@selector-refind", "include_history", raw_value)?,
            )?,
            "source" => assign_selector_field(
                &mut source,
                "source",
                "@selector-refind",
                parse_selector_refind_source(raw_value)?,
            )?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@selector-refind 不支持字段: {field_name}"),
                ));
            }
        }
    }

    Ok(SelectorRefindRequest {
        selector_id: require_selector_string("@selector-refind.selector_id", selector_id)?,
        limit: limit.unwrap_or(crate::control_observation::refind::DEFAULT_REFIND_LIMIT),
        policy: policy.unwrap_or(SelectorRefindPolicy::Safe),
        min_confidence_milli: min_confidence_milli
            .unwrap_or(crate::control_observation::refind::DEFAULT_REFIND_MIN_CONFIDENCE_MILLI),
        include_explanations: include_explanations.unwrap_or(true),
        include_history: include_history.unwrap_or(false),
        source,
    })
}

fn parse_selector_refind_policy(input: &str) -> io::Result<SelectorRefindPolicy> {
    match parse_quoted_payload(input)?.as_str() {
        "safe" => Ok(SelectorRefindPolicy::Safe),
        "manual" => Ok(SelectorRefindPolicy::Manual),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("@selector-refind.policy 不支持: {other}"),
        )),
    }
}

fn parse_selector_min_confidence(input: &str) -> io::Result<u16> {
    let value = input.parse::<f64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "@selector-refind.min_confidence 必须是 0.0 到 1.0 之间的数字",
        )
    })?;
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@selector-refind.min_confidence 必须在 0.0 到 1.0 之间",
        ));
    }
    Ok((value * 1000.0).round() as u16)
}

fn parse_selector_refind_source(input: &str) -> io::Result<SelectorRefindSource> {
    let inner = object_inner(input, "@selector-refind.source")?;
    if inner.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "@selector-refind.source 不能为空对象",
        ));
    }

    let mut observation_id = None::<String>;
    let mut ref_id = None::<String>;
    for field in split_object_fields(inner)? {
        let (field_name, raw_value) = split_object_field(field)?;
        let field_name = normalize_object_field_name(field_name)?;
        let raw_value = raw_value.trim();
        match field_name.as_str() {
            "observation_id" => assign_selector_field(
                &mut observation_id,
                "observation_id",
                "@selector-refind.source",
                parse_quoted_payload(raw_value)?,
            )?,
            "ref" | "ref_id" => assign_selector_field(
                &mut ref_id,
                "ref",
                "@selector-refind.source",
                parse_quoted_payload(raw_value)?,
            )?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("@selector-refind.source 不支持字段: {field_name}"),
                ));
            }
        }
    }

    Ok(SelectorRefindSource {
        observation_id: require_selector_string(
            "@selector-refind.source.observation_id",
            observation_id,
        )?,
        ref_id: require_selector_string("@selector-refind.source.ref", ref_id)?,
    })
}

fn assign_selector_field<T>(
    slot: &mut Option<T>,
    field_name: &str,
    kind: &str,
    value: T,
) -> io::Result<()> {
    if slot.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} 字段重复: {field_name}"),
        ));
    }
    *slot = Some(value);
    Ok(())
}

fn require_selector_string(kind: &str, value: Option<String>) -> io::Result<String> {
    let value = value.unwrap_or_default();
    if value.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} 不能为空"),
        ));
    }
    Ok(value)
}

fn parse_selector_bool(kind: &str, field_name: &str, input: &str) -> io::Result<bool> {
    match input {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind}.{field_name} 必须是 true 或 false"),
        )),
    }
}

fn parse_selector_limit(kind: &str, input: &str) -> io::Result<u16> {
    let value = input.parse::<u16>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind}.limit 必须是正整数"),
        )
    })?;
    if value == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind}.limit 必须大于 0"),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests;
