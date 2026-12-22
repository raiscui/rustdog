use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[clap(name = "rustdog", version, arg_required_else_help(true))]
pub struct Opts {
    #[clap(subcommand)]
    pub command: Command,
    // #[clap(short, long)]
    // verbose: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum Transport {
    Tcp,
    Zenoh,
    Iroh,
    #[value(name = "zenoh-peer", hide = true)]
    ZenohPeerLegacy,
}

/// `rdog auth` 子命令。
#[derive(Debug, Clone, Subcommand)]
pub enum AuthCommand {
    /// Generate TLS certificate material under ~/.rdog/tls (idempotent)
    TlsInit,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Coding {
        #[command(flatten)]
        options: crate::coding::cli::CodingCli,
    },

    #[command(hide = true)]
    CodingHost {
        #[arg(long)]
        session_dir: PathBuf,
        #[arg(long)]
        instance_id: String,
    },

    /// 可视化反馈子进程 (由 daemon 自动 spawn 绘制识别框/点击标记, 不要手动调用)
    Overlay,

    /// Start a listener for incoming connections
    #[clap(alias = "l")]
    Listen {
        /// Interactive
        #[clap(short, long, name = "interactive")]
        interactive: bool,

        /// Block exit signals like CTRL-C
        #[clap(short, long, conflicts_with = "local-interactive")]
        block_signals: bool,

        /// Local interactive
        #[clap(
            short,
            long,
            name = "local-interactive",
            conflicts_with = "interactive"
        )]
        local_interactive: bool,

        /// Execute command when connection received
        #[clap(short, long)] // hidden
        exec: Option<String>,

        // Host:ip, IP if only 1 value provided
        #[clap(num_args = ..=2)]
        host: Vec<String>,
    },

    /// Connect to a controller and expose a local shell over that socket
    #[clap(alias = "c")]
    Connect {
        /// The shell to use
        #[clap(short, long)]
        shell: String,

        /// I/O mode for the exposed shell session.
        /// `control` 会进入显式的 `@...` 控制协议接收模式。
        #[clap(short = 'm', long, value_enum, default_value_t = crate::shell::ShellMode::Interactive)]
        mode: crate::shell::ShellMode,

        // Host:ip, IP if only 1 value provided
        #[clap(num_args = ..=2)]
        host: Vec<String>,
    },

    /// Connect as a line-based control sender over stdio
    Control {
        /// WebSocket URL for the remote control endpoint, for example `ws://127.0.0.1:5555/control`
        ///
        /// 注意: clap 层不再设 `conflicts_with = "host"`,
        /// 因为 `rdog control --url ws://... @<one-shot-line>` 这种调用形式
        /// 需要 `@<line>` 进 host。`resolve_inferred_control` 会拒绝
        /// `--url` 和非空 host 同时传入的真正冲突。
        #[clap(long)]
        url: Option<String>,

        /// Explicit transport to use for the control lane.
        ///
        /// 省略时由运行层根据 `--url`、Zenoh 选项和位置参数推断,
        /// 避免 clap 默认值吞掉“用户没有显式选择”的语义。
        #[clap(long, value_enum)]
        transport: Option<Transport>,

        /// Loopback-only iroh control profile (JSON).
        #[clap(long)]
        iroh_config: Option<PathBuf>,

        /// Namespace used by the Zenoh router/client control profile.
        #[clap(long)]
        namespace: Option<String>,

        /// Human-facing daemon target name in the Zenoh router/client control profile.
        #[clap(long = "target-name")]
        target_name: Option<String>,

        /// Optional router entry point fallback when autodiscovery is unavailable.
        #[clap(long = "entry-point")]
        entry_point: Vec<String>,

        /// Open a remote PTY session and run the command after `--`.
        #[clap(long)]
        pty: bool,

        /// Close a remote PTY session by id through the control plane.
        #[clap(long = "pty-close", conflicts_with = "pty")]
        pty_close: Option<String>,

        /// Detach from a remote PTY session by id without terminating the process.
        #[clap(long = "pty-detach", conflicts_with_all = ["pty", "pty_close"])]
        pty_detach: Option<String>,

        /// Attach to a detached remote PTY session by id.
        #[clap(long = "pty-attach", conflicts_with_all = ["pty", "pty_close", "pty_detach"])]
        pty_attach: Option<String>,

        /// Run a UI script JSON file through the control target selected by this command.
        #[clap(
            long = "ui-script",
            value_name = "FILE",
            conflicts_with_all = ["pty", "pty_close", "pty_detach", "pty_attach"]
        )]
        ui_script: Option<PathBuf>,

        /// 上传本地文件到被控端 (`@put-file` → `@file-chunk*` → `@file-end`), 逐块流式发送,
        /// 不在内存里拼整文件 (specs/rdog-bulk-direct-only-spec.md §1.3 G1)。
        #[clap(
            long = "put",
            value_name = "LOCAL",
            requires = "remote_path",
            conflicts_with_all = ["ui_script", "pty", "pty_close", "pty_detach", "pty_attach"]
        )]
        put: Option<PathBuf>,

        /// `--put` 的远端目标路径。
        #[clap(long = "remote-path", value_name = "REMOTE", requires = "put")]
        remote_path: Option<String>,

        /// 从被控端下载文件到本地 (`@get-file` → `@file-read*`), 拉取式逐块落盘。
        #[clap(
            long = "get",
            value_name = "REMOTE",
            conflicts_with_all = [
                "put",
                "ui_script",
                "pty",
                "pty_close",
                "pty_detach",
                "pty_attach"
            ]
        )]
        get: Option<String>,

        /// `--get` 的本地落地路径。
        #[clap(long = "local-path", value_name = "LOCAL", requires = "get")]
        local_path: Option<PathBuf>,

        /// `--put` 时显式从 0 重来 (并要求被控端删掉既有半成品), 不续传。
        ///
        /// 这一支会先取消本机记录里的那条旧会话 (`~/.rdog/bulk-transfer-ids/`, 每个
        /// 目标 + 本地路径 + 远端路径 一个文件)。会话带 owner 租约 (RAI-526): 只取消
        /// 自己的逻辑传输会话 (同一 owner token 的新准入 lane 可直接交接取消); 同键若由另一个
        /// 活跃进程持有, 在发取消前报 `file_transfer_owner_conflict`。取消未确认或租约
        /// 不可读时保留旧记录并报错。
        #[clap(long = "restart", requires = "put")]
        restart: bool,

        /// Iroh 上传路径策略。`auto` 优先直连, 仅在双方协商和授权允许时使用 relay。
        #[clap(long, value_enum, requires = "put")]
        upload_policy: Option<crate::bulk_path::UploadPolicy>,

        /// Iroh 上传在 stdout 输出一行 JSON 回执。
        #[clap(long, requires = "put")]
        upload_json: bool,

        /// 把本次尝试的本端 `rdog.bulk-path.v1` 证据快照写到这个文件
        /// (另一端有它自己的一半, 由验收工具 join)。
        ///
        /// 走 `--transport iroh` 时, daemon 在自己终态响应里挂的那半快照会被**原样**写到
        /// 同目录的 `bulk-path.daemon.json`; 收不到就不写, 只在 stderr 说明, 让 join 落到
        /// `bulk_path_endpoint_missing` 而不是被一份本端补出来的证据顶掉。
        #[clap(long = "bulk-path-json", value_name = "FILE")]
        bulk_path_json: Option<PathBuf>,

        /// iroh bulk 在本端路径门禁先拒时, 向 daemon 补取零文件负载证据 (默认关闭)。
        /// 用 `--bulk-path-json` 保存两端快照。
        #[clap(long = "bulk-zero-load-evidence", requires = "bulk_path_json")]
        bulk_zero_load_evidence: bool,

        /// Only parse and compile `--ui-script`, then print the generated control lines.
        #[clap(long = "dry-run", requires = "ui_script")]
        dry_run: bool,

        /// Directory used for `--ui-script` trace.jsonl, summary.json, and artifacts.
        #[clap(long = "trace-dir", requires = "ui_script")]
        trace_dir: Option<PathBuf>,

        /// TCP host/port, TCP port shorthand, Zenoh target-name shorthand,
        /// Zenoh 本机 fast path 入口(`self` 关键字或空 target),或
        /// `<target> @<one-shot-line> [@<one-shot-line> ...]` 多 line 形式。
        ///
        /// 规则:
        /// - 0..2 个常规位置参数: 维持旧行为(Zenoh target / TCP port / TCP host+port)
        /// - 末尾连续以 `@` 开头的 1..N 个 token: one-shot line 列表
        ///   - 单个: `rdog control mac.lab @ping`
        ///   - 多个: `rdog control mac.lab @ping @capabilities#1 @observe#3`
        ///   - 必须放在 host 最后,前面位置参数不能以 `@` 开头
        /// - `self` 关键字 = 本机 fast path:扫描 $TMPDIR/rdog-{ns}-*.pipe_uplink 找唯一 daemon
        ///   - `rdog control self @ping` 显式快捷
        ///   - `rdog control --namespace lab @ping` 空 target + --namespace 隐式快捷
        ///   - 都要求 `--namespace` 或 daemon_name 后缀可推断,且本机只能有 1 个 daemon
        ///
        /// 32 是经验上限:2 个 target 位置参数(target 或 host+port) + 30 个 one-shot line,
        /// 覆盖典型 GUI 任务 preflight + action 序列;再大就该走 stdin 形式。
        ///
        /// 不再设 `conflicts_with = "url"`,one-shot 入口
        /// `rdog control --url ws://... @<line>` 需要 `@<line>` 进 host 末尾。
        /// 真正的 `--url` + 非 `@` host 冲突在 `resolve_inferred_control` 里检测。
        #[clap(
            value_name = "HOST_OR_TARGET_OR_SELF[@ONE_SHOT_LINE]...",
            num_args = 0..=32,
        )]
        host: Vec<String>,

        /// Command argv for `--pty`; must appear after `--`.
        #[clap(last = true, value_name = "COMMAND", num_args = 0..)]
        pty_command: Vec<String>,
    },

    /// List reachable Rustdog daemons.
    #[clap(group(clap::ArgGroup::new("peers_probe_target").args(["entry_point", "directory"])))]
    Peers {
        /// Query this Zenoh router directly (repeatable).
        #[clap(long = "entry-point")]
        entry_point: Vec<String>,

        /// Probe an IPv4 LAN CIDR (/22 or narrower) instead of using multicast.
        #[clap(long, conflicts_with = "broadcast")]
        subnet: Option<String>,

        /// Discover daemons using an IPv4 LAN broadcast instead of multicast.
        #[clap(long)]
        broadcast: bool,

        /// UDP identity port for multicast discovery, --broadcast, or --subnet.
        #[clap(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,

        /// Directory URL from the iroh profile (HTTPS relay or iroh://IP:PORT).
        #[clap(long, requires = "iroh_config", conflicts_with_all = ["subnet", "broadcast", "port"])]
        directory: Option<String>,

        /// iroh client profile with the directory identity and reader key.
        #[clap(long, requires = "directory")]
        iroh_config: Option<PathBuf>,

        /// Read the last authorized directory snapshot without connecting or probing.
        #[clap(long, requires_all = ["directory", "iroh_config"], conflicts_with = "probe")]
        cached: bool,

        /// Ping peers from --directory or explicit --entry-point routes and report RTT.
        #[clap(long, requires = "peers_probe_target")]
        probe: bool,

        /// Print JSON instead of a text list (a snapshot object with --cached).
        #[clap(long)]
        json: bool,
    },

    /// Map a remote service or a group of explicit services onto this machine (`rdog forward`).
    ///
    /// specs/rdog-port-forward-plan.md: 监听在本机进程, 每条并发连接按 stream_id
    /// 复用到同一条控制会话, 由被控端 daemon 拨远端 loopback 目标。
    Forward {
        /// WebSocket URL for the control endpoint (`ws://...`).
        #[clap(long)]
        url: Option<String>,

        /// Explicit transport for the control lane.
        #[clap(long, value_enum)]
        transport: Option<Transport>,

        /// Namespace used by the Zenoh router/client control profile.
        #[clap(long)]
        namespace: Option<String>,

        /// Human-facing daemon target name in the Zenoh router/client control profile.
        #[clap(long = "target-name")]
        target_name: Option<String>,

        /// Optional router entry point fallback when autodiscovery is unavailable.
        #[clap(long = "entry-point")]
        entry_point: Vec<String>,

        /// 本端监听地址。非 loopback 监听必须显式指定此选项。
        #[clap(long)]
        listen: Option<String>,

        /// 将显式服务作为一组映射到 127.0.0.1 (可重复, 最多 8 条); `LOCAL_PORT=PORT` 省略远端主机。
        #[clap(long = "map", value_name = "LOCAL_PORT=REMOTE_HOST:PORT", conflicts_with_all = ["listen", "list", "close"])]
        mappings: Vec<String>,

        /// 会话寿命, 例如 `30m` / `2h` / `90s` (默认 30m)。
        #[clap(long)]
        ttl: Option<String>,

        /// 声明要拨非 loopback 目标; 是否允许由 daemon 的 `[forward].dial_policy` 决定。
        #[clap(long = "allow-remote-host")]
        allow_remote_host: bool,

        /// 回执与 `--list` 用 JSON 输出。
        #[clap(long)]
        json: bool,

        /// 列出本机活着的转发。
        #[clap(long, conflicts_with = "close")]
        list: bool,

        /// 结束一条转发或一组映射 (组 ID 或任一成员 ID 均结束整组)。
        #[clap(long, value_name = "ID")]
        close: Option<String>,

        /// `TARGET [LOCAL] [REMOTE]`；`LOCAL` 只接受 loopback 地址或端口简写。
        #[clap(value_name = "TARGET [LOCAL] [REMOTE]", num_args = 0..=3)]
        args: Vec<String>,
    },

    /// Run a UI script JSON file through the existing control plane
    UiScript {
        #[clap(subcommand)]
        command: UiScriptCommand,
    },

    /// Start config-driven daemon mode
    #[clap(alias = "d")]
    /// Authentication material management
    Auth {
        #[clap(subcommand)]
        command: AuthCommand,
    },

    /// Run a companion agent that consumes task messages from its inbox
    Agent {
        /// Agent name (DNS-style, e.g. `helper-a.lab`); must be unique in the namespace
        #[clap(long)]
        name: String,

        /// Namespace (defaults to the suffix of the agent name)
        #[clap(long)]
        namespace: Option<String>,

        /// Daemon target name (defaults to the local default daemon)
        #[clap(long)]
        target_name: Option<String>,

        /// Explicit Zenoh entry point(s) of the daemon router
        #[clap(long = "entry-point")]
        entry_point: Vec<String>,
    },

    /// Manage the local admission policy of an iroh daemon.
    Policy {
        #[clap(subcommand)]
        action: PolicyAction,

        /// Daemon profile that names the policy file to change.
        #[clap(short, long)]
        config: PathBuf,
    },

    /// Start the provisional loopback iroh directory and relay.
    Rendezvous {
        #[clap(short, long)]
        config: PathBuf,
    },

    Daemon {
        /// Optional daemon config file path
        #[clap(short, long)]
        config: Option<PathBuf>,

        /// Transport profile to use for daemon mode.
        #[clap(long, value_enum)]
        transport: Option<Transport>,

        /// Namespace used by the Zenoh router profile.
        #[clap(long)]
        namespace: Option<String>,

        /// Human-facing daemon name in the Zenoh router profile.
        #[clap(long = "name")]
        daemon_name: Option<String>,

        /// Deprecated legacy peer/peer entry-point override. Router mode rejects this.
        #[clap(long = "entry-point", hide = true)]
        entry_point: Vec<String>,
    },

    /// Start a Windows-only hidden resident daemon without changing existing daemon behavior
    #[clap(alias = "hd")]
    HiddenDaemon {
        /// Optional daemon config file path
        #[clap(short, long)]
        config: Option<PathBuf>,

        /// Internal re-entry flag for the detached hidden child process
        #[clap(long, hide = true)]
        child: bool,

        /// Internal resolved log file path for the detached hidden child process
        #[clap(long, hide = true)]
        log_file: Option<PathBuf>,
    },

    /// Manage daemon config files
    #[clap(alias = "cfg")]
    Config {
        #[clap(subcommand)]
        command: ConfigCommand,
    },

    /// 本机 fast path (`unixpipe` FIFO / Windows 命名管道) 的观测与残留回收
    #[clap(alias = "loc")]
    Local {
        #[clap(subcommand)]
        command: LocalCommand,
    },

    /// Recording control-plane CLI dispatcher
    /// (转译 5 个子命令到 line-control `@record-*` 文本行)
    Record {
        #[clap(subcommand)]
        subcommand: RecordSubcommand,
        url: Option<String>,
        #[clap(long, value_enum)]
        transport: Option<Transport>,
        #[clap(long)]
        namespace: Option<String>,
        #[clap(long = "target-name")]
        target_name: Option<String>,
        #[clap(long = "entry-point")]
        entry_point: Vec<String>,
        #[clap(value_name = "TARGET_OR_HOST", num_args = 0..=2)]
        host: Vec<String>,
    },

    /// bulk 直连证据 (`rdog.bulk-path.*`) 的验收工具
    #[clap(alias = "bulk")]
    BulkPath {
        #[clap(subcommand)]
        command: BulkPathCommand,
    },

    /// Structured diff of two AxSnapshot JSON files
    AxDiff {
        /// Path to the "before" AxSnapshot JSON
        #[clap(long)]
        before: Option<PathBuf>,

        /// Path to the "after" AxSnapshot JSON
        #[clap(long)]
        after: Option<PathBuf>,

        /// Output format: text | json | summary. Defaults to text.
        #[clap(long)]
        format: Option<String>,

        /// Only print summary counts, not per-field changes.
        #[clap(long)]
        quiet: bool,

        /// Limit text output to first N element changes.
        #[clap(long, value_name = "N")]
        top_changes: Option<usize>,

        /// Maximum recursion depth for nested element field comparisons.
        #[clap(long, default_value = "4")]
        max_depth: usize,
    },
}

/// `rdog record <subcommand> [args] [host...]` 的共享 transport / target 选项。
///
/// 这个 struct 只在 dispatcher 内部使用, 字段全部由 `Command::Record` 解析后填入。
#[derive(Debug, Clone)]
pub struct RecordCommandShared {
    pub url: Option<String>,
    pub transport: Option<Transport>,
    pub namespace: Option<String>,
    pub target_name: Option<String>,
    pub entry_point: Vec<String>,
    /// target / host / port 位置参数, 跟 `Command::Control` 同源。
    pub host: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum BulkPathCommand {
    /// 把两端快照 join 成一份判读 (`rdog.bulk-path.v1` → `rdog.bulk-path-join.v1`)
    ///
    /// 按 `transfer_id` 分桶、桶内按 `attempt_id` 分, 左右由每份快照自己的 `endpoint` 决定.
    /// 缺一端 / 两端 `attempt_id` 不一致 / schema 不符一律给 `unknown` + 原因码, **绝不拿一端的数
    /// 替另一端填** (specs/rdog-bulk-direct-only-spec.md §4.3).
    ///
    /// **退出码只回答"有没有得出结论", 不是"通过没有"**: 0 = 每组都得出过结论 (结论本身看输出里的
    /// `relay_bytes_zero` 是 `true` / `false` / `null`; `false` 同样退 0), 1 = 有分组没得出结论,
    /// 2 = 参数或 IO 错误.
    ///
    /// stdout 只有那一份 `rdog.bulk-path-join.v1` JSON; 人读摘要 (逐组打印 `relay_bytes_zero` 与
    /// 是否构成结论) 走 stderr, 不掺进 stdout.
    Join {
        /// 快照文件或目录 (目录里取 `*.json`), 可给多个
        #[clap(value_name = "PATH", required = true, num_args = 1..)]
        inputs: Vec<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum PolicyAction {
    /// List the admitted parties with their fingerprint, note and registration time.
    List,
    /// Admit a party and record who it is.
    Admit {
        /// Endpoint id in hex, as the daemon prints it.
        #[clap(long)]
        subject: Option<String>,

        /// Key file whose public half is the party to admit.
        #[clap(long = "subject-key")]
        subject_key: Option<PathBuf>,

        /// Free-form note kept beside the party.
        #[clap(long, default_value = "")]
        note: String,
    },
    /// Refuse new sessions and renewals; live sessions run to their own lease end.
    Revoke {
        #[clap(long)]
        subject: Option<String>,

        #[clap(long = "subject-key")]
        subject_key: Option<PathBuf>,

        #[clap(long, default_value = "")]
        note: String,
    },
    /// Revoke and then terminate the live sessions of that party.
    Emergency {
        #[clap(long)]
        subject: Option<String>,

        #[clap(long = "subject-key")]
        subject_key: Option<PathBuf>,

        #[clap(long, default_value = "")]
        note: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum UiScriptCommand {
    /// Compile and run a UI script JSON file
    Run {
        /// Only parse and compile the script, then print the generated control lines.
        #[clap(long)]
        dry_run: bool,

        /// WebSocket URL for the remote control endpoint, for example `ws://127.0.0.1:5555/control`
        #[clap(long)]
        url: Option<String>,

        /// Explicit transport to use for the control lane.
        #[clap(long, value_enum)]
        transport: Option<Transport>,

        /// Namespace used by the Zenoh router/client control profile.
        #[clap(long)]
        namespace: Option<String>,

        /// Human-facing daemon target name in the Zenoh router/client control profile.
        #[clap(long = "target-name")]
        target_name: Option<String>,

        /// Optional router entry point fallback when autodiscovery is unavailable.
        #[clap(long = "entry-point")]
        entry_point: Vec<String>,

        /// Directory used for trace.jsonl, summary.json, and script artifacts.
        #[clap(long = "trace-dir")]
        trace_dir: Option<PathBuf>,

        /// Optional control target followed by the script path.
        ///
        /// Shapes:
        /// - `rdog ui-script run script.json` uses the local-default daemon.
        /// - `rdog ui-script run self script.json` uses the local fast path explicitly.
        /// - `rdog ui-script run mac.lab script.json` uses a named Zenoh target.
        /// - `rdog ui-script run 127.0.0.1 5555 script.json` uses TCP host/port.
        #[clap(value_name = "TARGET_OR_SCRIPT", num_args = 1..=3)]
        positional: Vec<String>,
    },
}

/// `rdog record <subcommand>` 的 5 个 line-control subcommand。
#[derive(Subcommand, Debug)]
pub enum RecordSubcommand {
    /// `@record-start` - 打开一个新 recording session
    Start {
        /// semantic (默认) 或 physical profile
        #[clap(long, default_value = "semantic")]
        profile: String,
        /// 自动停止时长, humantime 三件套 (s/m/h). 不传表示手动 stop.
        /// 例: `--duration 30s` / `--duration 1.5m` / `--duration 1h`.
        /// Rust 字段名直接是 `duration` (不是 `duration_ms`), 让 clap 自动产生
        /// `--duration` flag; 类型 `Option<u64>` 表示毫秒。
        #[clap(long, value_parser = crate::control_recording::humantime::parse_humantime)]
        duration: Option<u64>,
    },
    /// `@record-status` - 查询当前 session 状态
    Status,
    /// `@record-mark` - 在 journal 写一个 mark barrier
    Mark {
        #[clap(long)]
        label: Option<String>,
        #[clap(long)]
        redaction_active: bool,
    },
    /// `@record-stop` - 收尾 + 提交 + 单帧 base64 `@savefile` delivery
    Stop,
    /// `@record-cancel` - 立即停止, 不提交 Bundle
    Cancel,
}

/// `rdog local` 子命令: 看本机 fast path 落了什么、清掉死进程残留。
#[derive(Subcommand, Debug)]
pub enum LocalCommand {
    /// 列出本机 fast path 的 pipe、对应 namespace/name、pid 与存活状态
    List,
    /// 回收死进程残留 (默认 dry-run,`--force` 才真正删除)
    Clean {
        /// 真正删除残留;省略时只报告会删什么
        #[clap(long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Create local platform-specific config templates
    Init {
        /// Overwrite existing platform config templates
        #[clap(short, long)]
        force: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::{Command, Opts, Transport};
    use clap::Parser;
    use std::path::PathBuf;

    #[test]
    fn hidden_daemon_should_parse_visible_config_argument() {
        let opts = Opts::parse_from(["rdog", "hidden-daemon", "--config", "custom.toml"]);

        match opts.command {
            Command::HiddenDaemon {
                config,
                child,
                log_file,
            } => {
                assert_eq!(config, Some(PathBuf::from("custom.toml")));
                assert!(!child);
                assert_eq!(log_file, None);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn hidden_daemon_should_parse_internal_child_arguments() {
        let opts = Opts::parse_from([
            "rdog",
            "hidden-daemon",
            "--child",
            "--log-file",
            "rdog_hidden.log",
        ]);

        match opts.command {
            Command::HiddenDaemon {
                config,
                child,
                log_file,
            } => {
                assert_eq!(config, None);
                assert!(child);
                assert_eq!(log_file, Some(PathBuf::from("rdog_hidden.log")));
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_zenoh_arguments() {
        let opts = Opts::parse_from([
            "rdog",
            "control",
            "--transport",
            "zenoh",
            "--namespace",
            "lab",
            "--target-name",
            "mini-a.lab",
            "--entry-point",
            "tcp/127.0.0.1:7447",
        ]);

        match opts.command {
            Command::Control {
                url,
                transport,
                namespace,
                target_name,
                entry_point,
                host,
                ..
            } => {
                assert_eq!(url, None);
                assert_eq!(transport, Some(Transport::Zenoh));
                assert_eq!(namespace.as_deref(), Some("lab"));
                assert_eq!(target_name.as_deref(), Some("mini-a.lab"));
                assert_eq!(entry_point, vec!["tcp/127.0.0.1:7447".to_string()]);
                assert!(host.is_empty());
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_websocket_url_without_host_port() {
        let opts = Opts::parse_from(["rdog", "control", "--url", "ws://127.0.0.1:5555/control"]);

        match opts.command {
            Command::Control {
                url,
                transport,
                namespace,
                target_name,
                entry_point,
                host,
                ..
            } => {
                assert_eq!(url.as_deref(), Some("ws://127.0.0.1:5555/control"));
                assert_eq!(transport, None);
                assert_eq!(namespace, None);
                assert_eq!(target_name, None);
                assert!(entry_point.is_empty());
                assert!(host.is_empty());
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_single_positional_target_candidate() {
        let opts = Opts::parse_from(["rdog", "control", "mini-a.lab"]);

        match opts.command {
            Command::Control {
                url,
                transport,
                namespace,
                target_name,
                entry_point,
                host,
                ..
            } => {
                assert_eq!(url, None);
                assert_eq!(transport, None);
                assert_eq!(namespace, None);
                assert_eq!(target_name, None);
                assert!(entry_point.is_empty());
                assert_eq!(host, vec!["mini-a.lab".to_string()]);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_ui_script_compatibility_entry() {
        let opts = Opts::parse_from([
            "rdog",
            "control",
            "--ui-script",
            "tests/fixtures/ui_script/ping_control_line.json",
            "--dry-run",
            "--trace-dir",
            "rdog_script_runs/control-ui-script",
            "self",
        ]);

        match opts.command {
            Command::Control {
                ui_script,
                dry_run,
                trace_dir,
                host,
                pty,
                ..
            } => {
                assert_eq!(
                    ui_script,
                    Some(PathBuf::from(
                        "tests/fixtures/ui_script/ping_control_line.json"
                    ))
                );
                assert!(dry_run);
                assert_eq!(
                    trace_dir,
                    Some(PathBuf::from("rdog_script_runs/control-ui-script"))
                );
                assert_eq!(host, vec!["self".to_string()]);
                assert!(!pty);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_reject_dry_run_without_ui_script() {
        let err = Opts::try_parse_from(["rdog", "control", "--dry-run"])
            .expect_err("control --dry-run is only valid with --ui-script");

        assert!(err.to_string().contains("--ui-script"));
    }

    #[test]
    fn bulk_zero_load_evidence_requires_an_output_file() {
        let err = Opts::try_parse_from([
            "rdog",
            "control",
            "--transport",
            "iroh",
            "lab/bulk",
            "--get",
            "remote.bin",
            "--local-path",
            "local.bin",
            "--bulk-zero-load-evidence",
        ])
        .expect_err("zero-load probes require somewhere to save the evidence");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert!(err.to_string().contains("--bulk-path-json"));
    }

    #[test]
    fn control_should_parse_pty_command_after_double_dash() {
        let opts = Opts::parse_from(["rdog", "control", "mac.lab", "--pty", "--", "codex"]);

        match opts.command {
            Command::Control {
                pty,
                host,
                pty_command,
                pty_close,
                pty_detach,
                pty_attach,
                ..
            } => {
                assert!(pty);
                assert_eq!(host, vec!["mac.lab".to_string()]);
                assert_eq!(pty_command, vec!["codex".to_string()]);
                assert_eq!(pty_close, None);
                assert_eq!(pty_detach, None);
                assert_eq!(pty_attach, None);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_pty_detach_and_attach() {
        let detach_opts =
            Opts::parse_from(["rdog", "control", "mac.lab", "--pty-detach", "sess-1"]);
        match detach_opts.command {
            Command::Control {
                pty,
                pty_close,
                pty_detach,
                pty_attach,
                ..
            } => {
                assert!(!pty);
                assert_eq!(pty_close, None);
                assert_eq!(pty_detach.as_deref(), Some("sess-1"));
                assert_eq!(pty_attach, None);
            }
            command => panic!("unexpected command: {command:?}"),
        }

        let attach_opts =
            Opts::parse_from(["rdog", "control", "mac.lab", "--pty-attach", "sess-2"]);
        match attach_opts.command {
            Command::Control {
                pty,
                pty_close,
                pty_detach,
                pty_attach,
                ..
            } => {
                assert!(!pty);
                assert_eq!(pty_close, None);
                assert_eq!(pty_detach, None);
                assert_eq!(pty_attach.as_deref(), Some("sess-2"));
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_target_with_one_shot_line() {
        // `rdog control mac.lab @ping` 在 clap 层只把 `@ping` 收进 host
        // (num_args 0..=3 允许尾部 `@...`);main.rs 会再把它剥出来当 one-shot。
        let opts = Opts::parse_from(["rdog", "control", "mac.lab", "@ping"]);

        match opts.command {
            Command::Control {
                host,
                pty,
                pty_close,
                pty_detach,
                pty_attach,
                ..
            } => {
                assert_eq!(host, vec!["mac.lab".to_string(), "@ping".to_string()]);
                assert!(!pty);
                assert_eq!(pty_close, None);
                assert_eq!(pty_detach, None);
                assert_eq!(pty_attach, None);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_host_port_with_one_shot_line() {
        let opts = Opts::parse_from(["rdog", "control", "127.0.0.1", "5555", "@capabilities#1"]);

        match opts.command {
            Command::Control { host, pty, .. } => {
                assert_eq!(
                    host,
                    vec![
                        "127.0.0.1".to_string(),
                        "5555".to_string(),
                        "@capabilities#1".to_string()
                    ]
                );
                assert!(!pty);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_url_with_one_shot_line() {
        let opts = Opts::parse_from([
            "rdog",
            "control",
            "--url",
            "ws://127.0.0.1:5555/control",
            "@ping#7",
        ]);

        match opts.command {
            Command::Control { url, host, pty, .. } => {
                assert_eq!(url.as_deref(), Some("ws://127.0.0.1:5555/control"));
                assert_eq!(host, vec!["@ping#7".to_string()]);
                assert!(!pty);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_target_name_with_one_shot_line() {
        let opts = Opts::parse_from(["rdog", "control", "--target-name", "mac.lab", "@observe#1"]);

        match opts.command {
            Command::Control {
                target_name,
                host,
                pty,
                ..
            } => {
                assert_eq!(target_name.as_deref(), Some("mac.lab"));
                assert_eq!(host, vec!["@observe#1".to_string()]);
                assert!(!pty);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_parse_one_shot_line_with_object_payload() {
        // 验证对象 payload(用单引号 shell 引用)能完整保留进 host
        let opts = Opts::parse_from([
            "rdog",
            "control",
            "mac.lab",
            r#"@key#7:{key:"right-control",hold_ms:200}"#,
        ]);

        match opts.command {
            Command::Control { host, .. } => {
                assert_eq!(
                    host,
                    vec![
                        "mac.lab".to_string(),
                        r#"@key#7:{key:"right-control",hold_ms:200}"#.to_string()
                    ]
                );
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_accept_many_at_lines_as_positionals() {
        // num_args 0..=32 允许一组 target + 多个 one-shot line 在 host 里
        let opts = Opts::parse_from([
            "rdog",
            "control",
            "mac.lab",
            "@ping",
            "@capabilities#1",
            r#"@observe#3:{mode:"hybrid"}"#,
        ]);

        match opts.command {
            Command::Control { host, .. } => {
                assert_eq!(host.len(), 4);
                assert_eq!(host[0], "mac.lab");
                assert_eq!(host[1], "@ping");
                assert_eq!(host[2], "@capabilities#1");
                assert_eq!(host[3], r#"@observe#3:{mode:"hybrid"}"#);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_accept_thirty_two_positionals() {
        // 验证 num_args 0..=32 上限: 1 target + 31 @cmd#i = 32 host positionals
        let mut args: Vec<String> = vec![
            "rdog".to_string(),
            "control".to_string(),
            "mac.lab".to_string(),
        ];
        for i in 0..31 {
            args.push(format!(r#"@cmd#{i}"#));
        }
        let opts = Opts::parse_from(args);

        match opts.command {
            Command::Control { host, .. } => {
                assert_eq!(host.len(), 32);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn control_should_reject_thirty_three_positionals() {
        // num_args = 0..=32 应当让 clap 拒绝第 33 个位置参数
        let mut args: Vec<String> = vec![
            "rdog".to_string(),
            "control".to_string(),
            "mac.lab".to_string(),
        ];
        for i in 0..32 {
            args.push(format!(r#"@cmd#{i}"#));
        }
        let result = Opts::try_parse_from(args);

        assert!(
            result.is_err(),
            "expected clap to reject 33 positionals, got {result:?}"
        );
    }

    #[test]
    fn control_without_one_shot_line_should_stay_compatible() {
        // 验证现有调用形式 `rdog control mac.lab` 不受影响
        let opts = Opts::parse_from(["rdog", "control", "mac.lab"]);

        match opts.command {
            Command::Control { host, .. } => {
                assert_eq!(host, vec!["mac.lab".to_string()]);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn daemon_should_parse_zenoh_arguments() {
        let opts = Opts::parse_from([
            "rdog",
            "daemon",
            "--transport",
            "zenoh",
            "--namespace",
            "lab",
            "--name",
            "mini-a.lab",
            "--entry-point",
            "tcp/127.0.0.1:7447",
        ]);

        match opts.command {
            Command::Daemon {
                config,
                transport,
                namespace,
                daemon_name,
                entry_point,
            } => {
                assert_eq!(config, None);
                assert_eq!(transport, Some(Transport::Zenoh));
                assert_eq!(namespace.as_deref(), Some("lab"));
                assert_eq!(daemon_name.as_deref(), Some("mini-a.lab"));
                assert_eq!(entry_point, vec!["tcp/127.0.0.1:7447".to_string()]);
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }
}
