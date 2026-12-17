use super::*;
use crate::{
    control_mouse::{
        ClickRequest, MouseAnchor, MouseButtonName, MouseCoordinateSpace, MouseEndpoint,
        MouseSelectorTarget, DEFAULT_MOUSE_CLICK_HOLD_MS, DEFAULT_MOUSE_CLICK_INTERVAL_MS,
    },
    control_observation::{
        record_observation, resolve_observation_resource_epoch, ObservationRefEntry,
        ObservationRoot, SelectorRefindPolicy,
    },
    control_protocol::{parse_control_line, ComputerActRequest, ControlParseResult},
    control_resource_lane::with_resource_write,
};
use std::cell::Cell;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[cfg(windows)]
use crate::test_support::console_probe;

#[test]
fn shell_builder_suppresses_powershell_progress_without_hiding_errors() {
    // 只关闭 progress; 用户脚本和真实错误流必须原样保留.
    for shell in ["powershell", "powershell.exe", "pwsh", "pwsh.exe"] {
        let command = build_shell_command(shell, "Write-Error 'real-error'; exit 7");
        let args: Vec<_> = command.get_args().collect();
        let script = args.last().unwrap().to_str().unwrap();
        assert!(script.contains("$ProgressPreference='SilentlyContinue';"));
        assert!(script.ends_with("Write-Error 'real-error'; exit 7"));
        assert!(!script.contains("$ErrorActionPreference"));
        #[cfg(windows)]
        assert!(script.contains("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;"));
    }
}

#[cfg(windows)]
#[test]
fn shell_builder_should_not_allocate_a_console() {
    // 被测对象是 builder 的建台标志, 不是 PowerShell 自己能不能起来 —— 见
    // run_powershell_probe 里对两种环境性失败的说明。
    let output =
        run_powershell_probe(&console_probe::script()).expect("应启动无控制台的 PowerShell probe");

    console_probe::assert_no_console(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &console_probe::decode_stderr(&output.stderr),
    );
}

/// 负对照 (RAI-563): 探针编译失败时, 失败文本必须点名「探针不可用」。
///
/// CI 上真实发生过的形状是 `flow_shell_should_not_allocate_a_console` 报
/// `left: Some(1)` / `right: Some(0)` —— 仪器坏了, 却被读成「子进程分到了控制台」的
/// 同族错误。这里故意写坏 `MemberDefinition` (删掉一个 `)`), 让 `Add-Type` 必然编不过,
/// 再抓 `assert_no_console` 的 panic 文本。**没有这条负对照, 修法就只是换了一种说法。**
#[cfg(windows)]
#[test]
fn console_probe_should_report_instrument_failure_not_console_allocation() {
    let broken = console_probe::script().replacen("GetConsoleWindow();", "GetConsoleWindow(;", 1);
    assert_ne!(
        broken,
        console_probe::script(),
        "负对照必须真的写坏 MemberDefinition"
    );

    let output = run_powershell_probe(&broken).expect("应启动写坏的 console probe 进程");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = console_probe::decode_stderr(&output.stderr);

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        console_probe::assert_no_console(output.status.code(), &stdout, &stderr);
    }))
    .expect_err("编译失败的探针不应通过断言");

    let message = outcome
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            outcome
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
        })
        .unwrap_or_default();
    assert!(
        message.starts_with("console 探针不可用"),
        "失败文本必须点名仪器不可用, 实际: {message}"
    );
    assert!(
        message.contains(console_probe::COMPILE_FAILED_MARKER),
        "失败文本必须带上编译失败标记, 实际: {message}"
    );
    assert!(
        !message.contains("拿到了控制台"),
        "仪器坏时不许被读成控制台分配, 实际: {message}"
    );
}

/// 起一次 PowerShell probe, 对**环境性**启动失败做有界重试。
///
/// CI 上 1000+ 测试在 2 核 runner 上并行, 大量进程同时 spawn 时实测到两种与被测对象无关
/// 的失败 (2026-11-26 两次 windows job, 同一份代码一次绿一次红):
///   1. `CreateProcess` 返回 `ERROR_FILE_NOT_FOUND` -> Rust `NotFound`/"program not found";
///   2. PowerShell 起来了但托管运行时装载失败: stderr 里
///      `Internal Windows PowerShell error ... failed with error 8009001d`。
///
/// 只对这两种重试; 其它错误、以及 probe 正常结束但断言不成立 (退出码非 0 且不是启动失败、
/// stdout 不是 "0") 都照旧直接红 —— 建台标志一旦回退, 断言仍然会抓到。
#[cfg(windows)]
fn run_powershell_probe(script: &str) -> std::io::Result<std::process::Output> {
    const ATTEMPTS: usize = 3;

    fn startup_failed(output: &std::process::Output) -> bool {
        if output.status.success() {
            return false;
        }
        let stderr = console_probe::decode_stderr(&output.stderr);
        stderr.contains("Internal Windows PowerShell error") || stderr.contains("8009001d")
    }

    for attempt in 1..=ATTEMPTS {
        // 串行化 shell 子进程 (RAI-429): 同时涌入的 console-less 子进程越少,
        // PowerShell 托管运行时装载失败的窗口越小。
        let _shell_guard = crate::test_support::shell_spawn_guard();
        let outcome = build_shell_command("powershell.exe", script).output();
        let retryable = match &outcome {
            Ok(output) => startup_failed(output),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if !retryable || attempt == ATTEMPTS {
            return outcome;
        }
        std::thread::sleep(std::time::Duration::from_secs(attempt as u64));
    }
    unreachable!("loop always returns on the last attempt")
}

#[test]
fn shell_builder_preserves_non_powershell_command_text() {
    for shell in ["sh", "bash", "zsh"] {
        let command = build_shell_command(shell, "printf 'original text'");
        assert_eq!(command.get_args().last().unwrap(), "printf 'original text'");
    }
    #[cfg(windows)]
    assert_eq!(
        build_shell_command("cmd.exe", "echo 中文")
            .get_args()
            .last()
            .unwrap(),
        "chcp 65001 >nul & echo 中文"
    );
}

#[test]
fn shell_stderr_is_not_reported_as_nonzero_exit() {
    let _shell_guard = crate::test_support::shell_spawn_guard();
    let _cwd_guard = crate::test_support::cwd_test_guard();
    #[cfg(windows)]
    let (shell, script) = ("cmd.exe", "echo diagnostic 1>&2 & exit /b 0");
    #[cfg(not(windows))]
    let (shell, script) = ("/bin/sh", "printf diagnostic >&2; exit 0");
    let result = execute_script(shell, script).unwrap();
    let response: serde_json::Value =
        serde_json::from_str(result.response_value_json.as_deref().unwrap()).unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(response["ok"], false);
    assert_eq!(response["error_code"], "shell_stderr");
    assert!(response["stderr"].as_str().unwrap().contains("diagnostic"));
    assert_eq!(response["shell"], shell);
}

#[cfg(windows)]
#[test]
fn powershell_progress_should_be_silent_but_real_errors_preserved() {
    let _shell_guard = crate::test_support::shell_spawn_guard();
    let _cwd_guard = crate::test_support::cwd_test_guard();
    // Windows PowerShell 的重定向 progress 会生成 CLIXML, 不能作为脚本失败依据.
    let result = execute_script(
        "powershell.exe",
        "Write-Progress -Activity probe -Status running -PercentComplete 50; Write-Output '中文完成'",
    )
    .unwrap();
    assert_eq!(result.exit_code, 0);
    assert!(result.stderr.is_empty(), "{:?}", result);
    assert!(String::from_utf8_lossy(&result.stdout).contains("中文完成"));
    assert!(result.response_value_json.is_none());

    let result = execute_script("powershell.exe", "Write-Error 'real-error'; exit 7").unwrap();
    let response: serde_json::Value =
        serde_json::from_str(result.response_value_json.as_deref().unwrap()).unwrap();
    assert_eq!(result.exit_code, 7);
    assert_eq!(response["error_code"], "shell_exit_nonzero");
    assert!(String::from_utf8_lossy(&result.stderr).contains("real-error"));
}

#[test]
fn ax_get_ref_capture_uses_the_observation_target_window() {
    let observation = record_observation(
        "ax",
        "@ax-find",
        ObservationRoot {
            schema: "rdog.ax.v1".to_string(),
            platform: "test".to_string(),
            coordinate_space: "os-logical".to_string(),
        },
        vec![ObservationRefEntry {
            ref_id: "@e-target".to_string(),
            backend_id: "pid:73060/window:0/path:0.0".to_string(),
            kind: "element".to_string(),
        }],
    )
    .expect("测试 observation 应创建成功");
    let request = crate::control_ax::AxGetRequest {
        target: crate::control_ax::AxTarget {
            ref_id: Some("@e-target".to_string()),
            observation_id: Some(observation.observation_id),
            ..crate::control_ax::AxTarget::default()
        },
        depth: 1,
        max_elements: 20,
        include_values: true,
        epoch: None,
    };
    let global_called = Cell::new(false);

    let snapshot = capture_ax_get_snapshot_with(
        &request,
        |_| {
            global_called.set(true);
            Ok(crate::control_ax::AxSnapshot::complete(
                "test",
                Vec::new(),
                true,
            ))
        },
        |window_id, _| {
            assert_eq!(window_id, "pid:73060/window:0");
            Ok(crate::control_ax::AxSnapshot::complete(
                "test",
                Vec::new(),
                false,
            ))
        },
    )
    .expect("@ax-get 应使用 observation ref 所属窗口");

    assert!(!global_called.get());
    assert!(!snapshot.truncated);
}

#[test]
fn ax_tree_executor_uses_cached_observation_without_live_capture() {
    let observed = crate::control_ax::AxSnapshot::complete(
        "test",
        vec![crate::control_ax::AxWindow {
            id: "pid:73061/window:0".to_owned(),
            ref_id: None,
            pid: 73061,
            process_name: "Test".to_owned(),
            title: None,
            role: "AXWindow".to_owned(),
            subrole: None,
            rect: None,
            focused: None,
            elements: Vec::new(),
        }],
        false,
    )
    .with_observation("@ax-tree")
    .expect("测试 observation 应创建成功");
    let header = observed
        .observation
        .as_ref()
        .expect("应有 observation header");
    let request = crate::control_ax::AxTreeRequest {
        observation_id: Some(header.observation_id.clone()),
        epoch: Some(header.created_at_unix_ms),
        ..crate::control_ax::AxTreeRequest::default()
    };

    let result = super::execute_ax_tree(&request).expect("缓存 @ax-tree 应直接返回");
    let response = result.response_value_json.expect("应返回 AX tree JSON");
    assert!(response.contains(r#""kind":"ax-tree""#));
}

#[test]
fn cached_ax_get_executor_returns_stable_target_not_found_code() {
    let observed = crate::control_ax::AxSnapshot::complete(
        "test",
        vec![crate::control_ax::AxWindow {
            id: "pid:73062/window:0".to_owned(),
            ref_id: None,
            pid: 73062,
            process_name: "Test".to_owned(),
            title: None,
            role: "AXWindow".to_owned(),
            subrole: None,
            rect: None,
            focused: None,
            elements: Vec::new(),
        }],
        false,
    )
    .with_observation("@ax-tree")
    .expect("测试 observation 应创建成功");
    let header = observed
        .observation
        .as_ref()
        .expect("应有 observation header");
    let request = crate::control_ax::AxGetRequest {
        target: crate::control_ax::AxTarget {
            ref_id: Some("@e-missing".to_owned()),
            observation_id: Some(header.observation_id.clone()),
            ..crate::control_ax::AxTarget::default()
        },
        depth: 1,
        max_elements: 20,
        include_values: true,
        epoch: Some(header.created_at_unix_ms),
    };

    let error = super::execute_ax_get(&request).expect_err("缺失 ref 必须 fail closed");
    assert!(error.to_string().contains("target_not_found"));
}

#[test]
fn cached_ax_get_executor_returns_stale_code_for_expired_observation() {
    let request = crate::control_ax::AxGetRequest {
        target: crate::control_ax::AxTarget {
            ref_id: Some("@e-missing".to_owned()),
            observation_id: Some("obs-expired".to_owned()),
            ..crate::control_ax::AxTarget::default()
        },
        depth: 1,
        max_elements: 20,
        include_values: true,
        epoch: Some(0),
    };

    let error = super::execute_ax_get(&request).expect_err("过期 observation 必须 fail closed");
    assert!(error.to_string().contains("stale_observation_cache"));
}

#[test]
fn direct_ax_focus_ref_mutation_makes_old_computer_act_stale() {
    let observation = record_observation(
        "ax",
        "@ax-find",
        ObservationRoot {
            schema: "rdog.ax.v1".to_owned(),
            platform: "test".to_owned(),
            coordinate_space: "os-logical".to_owned(),
        },
        vec![ObservationRefEntry {
            ref_id: "@e-direct-write".to_owned(),
            backend_id: "pid:991234/window:0/path:0.0".to_owned(),
            kind: "element".to_owned(),
        }],
    )
    .expect("测试 observation 应创建成功");
    let observation_id = observation.observation_id;
    let snapshot = resolve_observation_resource_epoch(&observation_id, "@e-direct-write")
        .expect("资源快照应可解析")
        .expect("PID-backed ref 应有资源快照");

    let command = ControlCommand::AxFocus(crate::control_ax::AxFocusRequest {
        target: Some(crate::control_ax::AxTarget {
            ref_id: Some("@e-direct-write".to_owned()),
            observation_id: Some(observation_id.clone()),
            ..crate::control_ax::AxTarget::default()
        }),
        window_id: None,
        activate: false,
    });
    let _dispatch_result =
        SystemControlActionExecutor::default().execute(&command, "/bin/sh", None);

    assert!(with_resource_write(&snapshot, || Ok(())).is_err());

    let request = ComputerActRequest {
        schema: "rdog.computer-act.v1".to_owned(),
        action: "click".to_owned(),
        args: serde_json::json!({
            "target": {
                "ref": "@e-direct-write",
                "observation_id": observation_id,
            }
        }),
        verify: None,
        postcondition: None,
        observation_id: Some(observation_id),
        timeout_ms: None,
        trace: None,
        epoch: Some(observation.created_at_unix_ms),
    };
    let result = crate::control_computer_act::execute_computer_act(&request, None)
        .expect("旧 computer-act 应返回 stale envelope");
    let envelope: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("stale response 应包含 JSON"),
    )
    .expect("stale response JSON 应合法");

    assert_eq!(result.exit_code, 64);
    assert_eq!(envelope["error_code"], "stale_resource_epoch");
    assert_eq!(envelope["retry"]["strategy"], "re_observe_then_retry");
}

#[test]
fn direct_ref_mutation_executor_routes_cover_ax_window_and_web_commands() {
    let observation = record_observation(
        "ax",
        "@ax-find",
        ObservationRoot {
            schema: "rdog.ax.v1".to_owned(),
            platform: "test".to_owned(),
            coordinate_space: "os-logical".to_owned(),
        },
        vec![
            ObservationRefEntry {
                ref_id: "@e-ax".to_owned(),
                backend_id: "pid:991235/window:0/path:0.0".to_owned(),
                kind: "element".to_owned(),
            },
            ObservationRefEntry {
                ref_id: "@e-activate".to_owned(),
                backend_id: "pid:991236/window:0".to_owned(),
                kind: "window".to_owned(),
            },
            ObservationRefEntry {
                ref_id: "@e-close".to_owned(),
                backend_id: "pid:991237/window:0".to_owned(),
                kind: "window".to_owned(),
            },
            ObservationRefEntry {
                ref_id: "@e-resize".to_owned(),
                backend_id: "pid:991238/window:0".to_owned(),
                kind: "window".to_owned(),
            },
            ObservationRefEntry {
                ref_id: "@e-web".to_owned(),
                backend_id: "pid:991239/window:0/path:0.1".to_owned(),
                kind: "element".to_owned(),
            },
            ObservationRefEntry {
                ref_id: "@e-no-pid".to_owned(),
                backend_id: "window:local/path:0".to_owned(),
                kind: "element".to_owned(),
            },
        ],
    )
    .expect("测试 observation 应创建成功");
    let observation_id = observation.observation_id;
    let lines = [
        format!(
            r#"@ax-focus:{{target:{{ref:"@e-ax",observation_id:"{observation_id}"}},activate:false}}"#
        ),
        format!(
            r#"@window-activate:{{target:{{ref:"@e-activate",observation_id:"{observation_id}"}},recipe:"to_interact",allow_ambiguous:false,select:"frontmost"}}"#
        ),
        format!(
            r#"@window-close:{{target:{{ref:"@e-close",observation_id:"{observation_id}"}},strategy:"graceful"}}"#
        ),
        format!(
            r#"@window-resize:{{target:{{ref:"@e-resize",observation_id:"{observation_id}"}},size:{{width:1200,height:800,unit:"os-logical",box:"outer"}},origin:"keep",verify:true}}"#
        ),
        format!(
            r#"@web-act:{{target:{{window_ref:"@e-web",observation_id:"{observation_id}"}},match:{{text:"首页"}},action:"press"}}"#
        ),
    ];

    for line in lines {
        let ControlParseResult::Control(request) =
            parse_control_line(&line).expect("ref mutation command 应解析成功")
        else {
            panic!("ref mutation command 应进入 control lane");
        };
        let snapshot = resource_epoch_for_command(&request.command)
            .unwrap_or_else(|| panic!("PID-backed mutation 未进入 resource lane: {line}"));
        let _dispatch_result =
            SystemControlActionExecutor::default().execute(&request.command, "/bin/sh", None);
        assert!(
            with_resource_write(&snapshot, || Ok(())).is_err(),
            "真实 executor 分支没有推进 resource epoch: {line}"
        );
    }

    let no_pid_line = format!(
        r#"@ax-focus:{{target:{{ref:"@e-no-pid",observation_id:"{observation_id}"}},activate:false}}"#
    );
    let ControlParseResult::Control(no_pid_request) =
        parse_control_line(&no_pid_line).expect("non-PID ref command 应保持可解析")
    else {
        panic!("non-PID ref command 应进入 control lane");
    };
    assert!(resource_epoch_for_command(&no_pid_request.command).is_none());
}

#[derive(Default)]
struct FakeExecutor {
    calls: std::sync::Mutex<Vec<ControlCommand>>,
}

impl ControlActionExecutor for FakeExecutor {
    fn execute(
        &self,
        command: &ControlCommand,
        _shell: &str,
        _cancel: Option<&crate::cancellation::CancellationToken>,
    ) -> io::Result<ActionExecutionResult> {
        self.calls
            .lock()
            .expect("fake executor lock should work")
            .push(command.clone());
        Ok(ActionExecutionResult {
            exit_code: 0,
            stdout: b"FAKE_OK".to_vec(),
            stderr: Vec::new(),
            response_value_json: None,
        })
    }
}

#[derive(Default)]
struct RecordingKeyInputEventSink {
    requests: std::sync::Mutex<Vec<KeyRequest>>,
}

impl KeyInputEventSink for RecordingKeyInputEventSink {
    fn publish_key_event(&self, request: &KeyRequest) -> io::Result<()> {
        self.requests
            .lock()
            .expect("recording sink lock should work")
            .push(request.clone());
        Ok(())
    }
}

struct AlwaysFailingKeyInputEventSink;

impl KeyInputEventSink for AlwaysFailingKeyInputEventSink {
    fn publish_key_event(&self, _request: &KeyRequest) -> io::Result<()> {
        Err(io::Error::other("keyboard event publish failed"))
    }
}

#[test]
fn execute_control_command_should_delegate_builtins_to_executor() {
    let executor = FakeExecutor::default();
    let output = executor
        .execute(
            &ControlCommand::Key(KeyRequest::legacy("F11", 200, KeyMode::PressRelease)),
            "/bin/sh",
            None,
        )
        .unwrap();

    assert_eq!(output.exit_code, 0);
    assert_eq!(output.stdout, b"FAKE_OK");
    assert_eq!(
        executor
            .calls
            .lock()
            .expect("fake executor lock should work")
            .as_slice(),
        &[ControlCommand::Key(KeyRequest::legacy(
            "F11",
            200,
            KeyMode::PressRelease,
        ))]
    );
}

#[test]
fn execute_control_command_should_run_script_via_shell() {
    let _cwd_guard = crate::test_support::cwd_test_guard();
    let executor = SystemControlActionExecutor::default();
    let (shell, script, expected_stdout) = script_test_case();
    let output = executor
        .execute(&ControlCommand::Script(script.to_owned()), shell, None)
        .unwrap();

    assert_eq!(output.exit_code, 0);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end_matches(['\r', '\n']),
        expected_stdout
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.stderr.is_empty()
            || is_deleted_cwd_shell_warning(&stderr)
            || is_verbatim_cwd_shell_warning(&stderr),
        "unexpected shell stderr: {stderr}"
    );
}

#[test]
fn target_window_id_from_ax_target_should_resolve_observation_ref() {
    let header = record_observation(
        "ax",
        "@ax-tree",
        ObservationRoot {
            schema: "rdog.ax.v1".to_owned(),
            platform: "macos".to_owned(),
            coordinate_space: "os-logical".to_owned(),
        },
        vec![ObservationRefEntry {
            ref_id: "@e2".to_owned(),
            backend_id: "pid:9/window:3/path:0.1".to_owned(),
            kind: "element".to_owned(),
        }],
    )
    .expect("observation should record");
    let target = crate::control_ax::AxTarget {
        ref_id: Some("@e2".to_owned()),
        observation_id: Some(header.observation_id),
        ..crate::control_ax::AxTarget::default()
    };

    let window_id = target_window_id_from_ax_target(Some(&target))
        .expect("ref target should resolve")
        .expect("resolved ref should carry a window id");

    assert_eq!(window_id, "pid:9/window:3");
}

#[test]
fn ax_focus_should_not_run_when_window_activation_verification_failed() {
    let request = crate::control_ax::AxFocusRequest {
        target: None,
        window_id: Some("pid:9/window:2".to_owned()),
        activate: true,
    };
    let focus_called = Cell::new(false);
    let result = execute_ax_focus_with(
        &request,
        |_| Ok(failed_window_activation_report()),
        |_| {
            focus_called.set(true);
            Ok(crate::control_ax::AxFocusReport::success(
                "test",
                None,
                Some("pid:9/window:2".to_owned()),
                true,
            ))
        },
    )
    .unwrap();

    assert!(!focus_called.get(), "activation失败后不能继续执行AX focus");
    let response: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("ax-focus失败应该返回结构化响应"),
    )
    .unwrap();
    assert_eq!(response["kind"], "ax-focus");
    assert_eq!(response["status"], "failed");
    assert_eq!(response["performed"], false);
    assert_eq!(response["error_code"], "WINDOW_FOCUS_NOT_ACQUIRED");
    assert_eq!(response["activation"]["verify"]["status"], "failed");
}

fn failed_window_activation_report() -> crate::control_window::WindowActionReport {
    crate::control_window::WindowActionReport {
        kind: "window-action",
        schema: crate::control_window::WINDOW_SCHEMA,
        platform: "macos".to_owned(),
        action: "activate",
        status: "failed".to_owned(),
        window_id: Some("pid:9/window:2".to_owned()),
        snapshot_id: Some("window-snapshot-test".to_owned()),
        observed_at_unix_ms: Some(42),
        strategy: None,
        target_pid: None,
        process_scope: None,
        termination_attempted: None,
        failed_step: Some("verify_focus".to_owned()),
        error_code: Some("WINDOW_FOCUS_NOT_ACQUIRED"),
        before_rect: None,
        requested_size: None,
        requested_rect: None,
        after_rect: None,
        delta: None,
        verify: Some(crate::control_window::WindowActionVerifyReport::Activate(
            crate::control_window::WindowActivateVerifyReport {
                status: "failed".to_owned(),
                focused: false,
                frontmost: true,
                hidden: false,
                minimized: false,
                timeout_ms: 2_000,
                elapsed_ms: 2_000,
            },
        )),
        guard: None,
        clamp_reason: None,
        steps: Vec::new(),
    }
}

#[test]
fn selector_mouse_target_without_auto_refind_should_return_no_action_before_backend() {
    let executor = SystemControlActionExecutor::default();
    let result = executor
        .execute(
            &ControlCommand::Click(ClickRequest {
                x: None,
                y: None,
                target: Some(MouseEndpoint::Selector(MouseSelectorTarget {
                    selector_id: "sel-v1-action".to_owned(),
                    auto_refind: false,
                    policy: SelectorRefindPolicy::Safe,
                    min_confidence_milli: 900,
                    anchor: MouseAnchor::Center,
                })),
                guard: None,
                button: MouseButtonName::Left,
                count: 1,
                hold_ms: DEFAULT_MOUSE_CLICK_HOLD_MS,
                interval_ms: DEFAULT_MOUSE_CLICK_INTERVAL_MS,
                coordinate_space: MouseCoordinateSpace::OsLogical,
            }),
            "/bin/sh",
            None,
        )
        .expect("selector handoff should not require mouse backend");

    assert_eq!(result.exit_code, 0);
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
    let response_json = result
        .response_value_json
        .expect("selector handoff should produce structured response");
    let response_value: serde_json::Value =
        serde_json::from_str(&response_json).expect("response should parse");
    assert_eq!(response_value["performed"].as_bool(), Some(false));
    assert_eq!(
        response_value["target_resolution"]["gate_decision"].as_str(),
        Some("handoff_required")
    );
}

fn script_test_case() -> (&'static str, &'static str, &'static str) {
    #[cfg(windows)]
    {
        ("cmd.exe", "echo SCRIPT_OK", "SCRIPT_OK")
    }

    #[cfg(not(windows))]
    {
        ("/bin/sh", "printf SCRIPT_OK", "SCRIPT_OK")
    }
}

fn is_deleted_cwd_shell_warning(stderr: &str) -> bool {
    // 并发单测里 `figment::Jail` 会切换并清理进程级 cwd。
    // `/bin/sh` 继承到这个瞬间状态时,可能只是在启动阶段打印 getcwd 警告。
    stderr.contains("getcwd") && stderr.contains("No such file")
}

/// cmd.exe 在 cwd 是 `\\?\` verbatim 路径时打的告警。
///
/// 并发单测里 `figment::Jail` 把进程级 cwd 切到自己的临时目录, 那个路径带
/// `\\?\` 前缀; cmd.exe 认不了这种 cwd, 会打印
/// "UNC paths are not supported. Defaulting to Windows directory."。
///
/// 这是**环境噪音**, 不是脚本失败: 脚本本身照常执行 (stdout / exit_code 都对),
/// 同一台机器上换成普通 cwd 就完全没有这条 stderr (2026-10-22 真机实测对照)。
/// unix 侧的 `is_deleted_cwd_shell_warning` 放的是同一类环境噪音, 两边对称。
///
/// **判据必须语言无关**: 英文 runner 上是 "UNC paths are not supported",
/// 而中文 Windows 上是另一套中文文案 —— 两条共同的语言无关特征是
/// 告警里带 verbatim 路径 (`\\?\C:\...`) 且提到 "CMD.EXE"。
/// (2026-10-06 windows CI 实测: 这条告警让
/// `execute_control_command_should_run_script_via_shell` 挂在 stderr 断言上)
fn is_verbatim_cwd_shell_warning(stderr: &str) -> bool {
    stderr.contains("UNC paths are not supported")
        || stderr.contains("Defaulting to Windows directory")
        || (stderr.contains("CMD.EXE") && stderr.contains(r"\\?\"))
}

#[test]
fn is_verbatim_cwd_shell_warning_should_match_both_locales() {
    // 英文 runner (2026-10-06 CI 实测原文)
    let english = "'\\\\?\\C:\\Users\\runneradmin\\AppData\\Local\\Temp\\.tmpUNiCFR'\r\n\
                    CMD.EXE was started with the above path as the current directory.\r\n\
                    UNC paths are not supported.  Defaulting to Windows directory.\r\n";
    assert!(is_verbatim_cwd_shell_warning(english));

    // 中文 Windows (2026-10-22 真机实测: 文案是中文的, 但共同特征不变)
    let chinese = "'\\\\?\\C:\\Users\\vdcoo\\AppData\\Local\\Temp\\rdog-probe-54724'\r\n\
                   CMD.EXE 是作为当前目录的路径启动的。\r\n\
                   UNC 路径不支持，默认值为 Windows 目录。\r\n";
    assert!(is_verbatim_cwd_shell_warning(chinese));

    // 普通 cwd 下不该命中 (真机对照: stderr 为空)
    assert!(!is_verbatim_cwd_shell_warning(""));
    // 别的 stderr 噪声不该被当成这类告警
    assert!(!is_verbatim_cwd_shell_warning("some other shell error\n"));
}

#[test]
fn execute_key_should_publish_event_after_successful_key_plan() {
    let sink = RecordingKeyInputEventSink::default();
    let request = KeyRequest::legacy("F11", 200, KeyMode::PressRelease);
    let performed = Arc::new(AtomicBool::new(false));
    let performed_for_closure = Arc::clone(&performed);

    let result = execute_key_with_dependencies(
        &request,
        move |_| {
            performed_for_closure.store(true, Ordering::Relaxed);
            Ok(())
        },
        Some(&sink),
    )
    .expect("key execution should succeed");

    assert_eq!(result.exit_code, 0);
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
    assert!(performed.load(Ordering::Relaxed));
    assert_eq!(
        sink.requests
            .lock()
            .expect("recording sink lock should work")
            .as_slice(),
        &[request]
    );
}

#[test]
fn is_single_char_key_should_accept_chars_and_reject_combos() {
    // 单字符: 数字/字母/运算符 都是 AX press 候选。
    assert!(is_single_char_key("1"));
    assert!(is_single_char_key("a"));
    assert!(is_single_char_key("+"));
    assert!(is_single_char_key("*"));
    assert!(is_single_char_key("/"));
    assert!(is_single_char_key("="));

    // 修饰键组合 / 命名键 / 空 不适用 AX press。
    assert!(!is_single_char_key("Cmd+T"));
    assert!(!is_single_char_key("Shift+8"));
    assert!(!is_single_char_key("Esc"));
    assert!(!is_single_char_key("Return"));
    assert!(!is_single_char_key(""));
}

#[test]
fn try_ax_press_single_char_should_fallback_when_not_single_char() {
    // 快捷键/命名键不进入 AX press, 直接返回 None (fallback 到 enigo)。
    let combo = KeyRequest::legacy("Cmd+T", 200, KeyMode::PressRelease);
    assert!(try_ax_press_single_char(&combo)
        .expect("fallback 不是错误")
        .is_none());

    let named = KeyRequest::legacy("Esc", 200, KeyMode::PressRelease);
    assert!(try_ax_press_single_char(&named)
        .expect("fallback 不是错误")
        .is_none());
}

#[test]
fn execute_key_should_not_publish_event_when_key_plan_fails() {
    let sink = RecordingKeyInputEventSink::default();
    let err = execute_key_with_dependencies(
        &KeyRequest::legacy("F11", 200, KeyMode::PressRelease),
        |_| Err(io::Error::other("key input failed")),
        Some(&sink),
    )
    .expect_err("key execution should fail");

    assert_eq!(err.to_string(), "key input failed");
    assert!(sink
        .requests
        .lock()
        .expect("recording sink lock should work")
        .is_empty());
}

#[test]
fn execute_key_should_fail_when_event_publish_fails() {
    let err = execute_key_with_dependencies(
        &KeyRequest::legacy("F11", 200, KeyMode::PressRelease),
        |_| Ok(()),
        Some(&AlwaysFailingKeyInputEventSink),
    )
    .expect_err("publish failure should bubble up");

    assert!(err.to_string().contains("keyboard event publish failed"));
}

#[test]
fn structured_global_key_success_response_should_report_structured_global_success() {
    let mut request = KeyRequest::legacy("F11", 200, KeyMode::PressRelease);
    request.response_mode = KeyResponseMode::Structured;
    let response_json = structured_global_key_success_response(&request)
        .expect("structured global response should serialize")
        .expect("structured mode should produce a response");
    let response_value: serde_json::Value =
        serde_json::from_str(&response_json).expect("response json should parse");

    assert_eq!(response_value["kind"].as_str(), Some("key"));
    assert_eq!(
        response_value["backend"].as_str(),
        Some("global-input-simulation")
    );
    assert_eq!(response_value["delivery"].as_str(), Some("global"));
    assert_eq!(response_value["key"].as_str(), Some("F11"));
    assert_eq!(response_value["performed"].as_bool(), Some(true));
    assert_eq!(response_value["status"].as_str(), Some("ok"));
    assert!(response_value.get("target_pid").is_none());
    assert!(response_value.get("window_id").is_none());
}

#[test]
fn clear_key_should_include_continue_hint_even_in_legacy_mode() {
    // 清除类按键 (escape/backspace/delete) 即使 legacy 模式也返回结构化响应 + hint,
    // 防止模型"快捷键清除后流程断裂"。非清除类按键保持 legacy 裸 0 (None)。
    for key in ["Escape", "esc", "Backspace", "Delete", "clear"] {
        let request = KeyRequest::legacy(key, 200, KeyMode::PressRelease);
        let response_json = structured_global_key_success_response(&request)
            .expect("clear key should serialize")
            .expect("clear key should produce structured response even in legacy mode");
        let response_value: serde_json::Value =
            serde_json::from_str(&response_json).expect("response json should parse");
        assert_eq!(response_value["key"].as_str(), Some(key));
        let hint = response_value["hint"]
            .as_str()
            .expect("clear key must hint");
        assert!(
            hint.contains("not finished") && hint.contains("final confirm"),
            "hint must guide continue: {hint}"
        );
    }

    // 非清除类按键: legacy 模式保持裸 0 (None)。
    let request = KeyRequest::legacy("F11", 200, KeyMode::PressRelease);
    assert!(structured_global_key_success_response(&request)
        .expect("serialize should work")
        .is_none());

    // 单字符 c / C 不加 hint (文本输入场景 c 是普通字符)。
    for key in ["c", "C"] {
        let request = KeyRequest::legacy(key, 200, KeyMode::PressRelease);
        assert!(
            structured_global_key_success_response(&request)
                .expect("serialize should work")
                .is_none(),
            "{key} 不应加清除 hint"
        );
    }
}

#[test]
fn execute_paste_hotkey_should_use_platform_shortcut_and_structured_report() {
    let hotkey_performed = Arc::new(AtomicBool::new(false));
    let text_injected = Arc::new(AtomicBool::new(false));
    let hotkey_performed_for_closure = Arc::clone(&hotkey_performed);
    let text_injected_for_closure = Arc::clone(&text_injected);

    let result = execute_paste_with_dependencies(
        &PasteRequest::hotkey(),
        move |request| {
            hotkey_performed_for_closure.store(true, Ordering::Relaxed);
            assert_eq!(request.key, platform_paste_shortcut());
            assert_eq!(request.hold_ms, DEFAULT_KEY_HOLD_MS);
            assert_eq!(request.mode, KeyMode::PressRelease);
            Ok(())
        },
        move |_| {
            text_injected_for_closure.store(true, Ordering::Relaxed);
            Ok(())
        },
    )
    .expect("paste hotkey should execute through hotkey branch");

    assert!(hotkey_performed.load(Ordering::Relaxed));
    assert!(!text_injected.load(Ordering::Relaxed));
    assert_eq!(result.exit_code, 0);
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());

    let response_json = result
        .response_value_json
        .expect("hotkey paste should produce structured response");
    let response_value: serde_json::Value =
        serde_json::from_str(&response_json).expect("paste response should parse");
    assert_eq!(response_value["kind"].as_str(), Some("paste"));
    assert_eq!(response_value["delivery"].as_str(), Some("global-hotkey"));
    assert_eq!(
        response_value["delivered_via"].as_str(),
        Some(platform_paste_delivered_via())
    );
    assert_eq!(response_value["used_hotkey"].as_bool(), Some(true));
    assert_eq!(response_value["used_keyboard"].as_bool(), Some(true));
    assert_eq!(response_value["requires_focus"].as_bool(), Some(true));
    assert_eq!(response_value["performed"].as_bool(), Some(true));
    assert_eq!(response_value["status"].as_str(), Some("ok"));
}

#[test]
fn execute_paste_legacy_text_should_keep_text_injection_compatibility() {
    let hotkey_performed = Arc::new(AtomicBool::new(false));
    let text_injected = Arc::new(AtomicBool::new(false));
    let hotkey_performed_for_closure = Arc::clone(&hotkey_performed);
    let text_injected_for_closure = Arc::clone(&text_injected);

    let result = execute_paste_with_dependencies(
        &PasteRequest::legacy_text("hello"),
        move |_| {
            hotkey_performed_for_closure.store(true, Ordering::Relaxed);
            Ok(())
        },
        move |text| {
            text_injected_for_closure.store(true, Ordering::Relaxed);
            assert_eq!(text, "hello");
            Ok(())
        },
    )
    .expect("legacy paste should execute through text injection branch");

    assert!(!hotkey_performed.load(Ordering::Relaxed));
    assert!(text_injected.load(Ordering::Relaxed));
    assert_eq!(result.exit_code, 0);
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
    assert!(result.response_value_json.is_none());
}

#[test]
fn parse_key_action_should_support_function_keys_and_modifiers() {
    let action = parse_key_action("ctrl+v").unwrap();

    assert_eq!(
        action,
        KeyAction {
            modifiers: vec![Key::Control],
            main_key: Key::Unicode('v'),
        }
    );

    let action = parse_key_action("F11").unwrap();
    assert_eq!(
        action,
        KeyAction {
            modifiers: Vec::new(),
            main_key: Key::F11,
        }
    );
}

#[test]
fn parse_key_action_should_support_side_specific_modifier_tokens() {
    let action = parse_key_action("right-control+c").unwrap();
    assert_eq!(
        action,
        KeyAction {
            modifiers: vec![Key::RControl],
            main_key: Key::Unicode('c'),
        }
    );

    let action = parse_key_action("left-shift+tab").unwrap();
    assert_eq!(
        action,
        KeyAction {
            modifiers: vec![Key::LShift],
            main_key: Key::Tab,
        }
    );
}

#[cfg(target_os = "macos")]
#[test]
fn parse_key_action_should_support_right_option_as_single_key() {
    let action = parse_key_action("right-option").unwrap();
    assert_eq!(
        action,
        KeyAction {
            modifiers: Vec::new(),
            main_key: Key::ROption,
        }
    );
}

#[test]
fn parse_key_action_should_reject_unsupported_key_names() {
    let err = parse_key_action("ctrl+hyper").unwrap_err();

    assert!(err.to_string().contains("首版不支持的 @key 按键"));
}

#[test]
fn parse_key_action_should_support_literal_plus_as_main_key() {
    // 纯 `+` 是字面加号, 不能因为 split('+') 而被当作空和弦
    let action = parse_key_action("+").unwrap();
    assert_eq!(
        action,
        KeyAction {
            modifiers: Vec::new(),
            main_key: Key::Unicode('+'),
        }
    );

    // `Cmd++` = Cmd 修饰 + 字面 `+` 主键
    let action = parse_key_action("cmd++").unwrap();
    assert_eq!(
        action,
        KeyAction {
            modifiers: vec![Key::Meta],
            main_key: Key::Unicode('+'),
        }
    );

    // 常规和弦不受影响: Shift+= 仍是修饰键 + `=`
    let action = parse_key_action("shift+=").unwrap();
    assert_eq!(
        action,
        KeyAction {
            modifiers: vec![Key::Shift],
            main_key: Key::Unicode('='),
        }
    );
}

#[test]
fn button_text_should_match_operator_semantic_aliases() {
    // 数字/字母精确匹配
    assert!(button_text_matches_key("5", "5"));
    assert!(!button_text_matches_key("55", "5"));
    assert!(!button_text_matches_key("5", "6"));

    // 运算符与本地化按钮描述 (计算器) 的语义别名匹配
    for (key, texts) in [
        ("+", &["加", "加号", "add", "plus"][..]),
        ("-", &["减", "减号", "subtract", "minus"][..]),
        ("*", &["乘", "乘号", "multiply", "times"][..]),
        ("/", &["除", "除号", "divide"][..]),
        ("=", &["等于", "等号", "equals", "equal"][..]),
        (".", &["点", "小数点", "decimal", "period"][..]),
        ("%", &["百分比", "percent"][..]),
    ] {
        for text in texts {
            assert!(
                button_text_matches_key(text, key),
                "{key} 应匹配按钮文本 {text}"
            );
        }
    }

    // 不相关的按钮文本不应误匹配
    assert!(!button_text_matches_key("全部清除", "+"));
    assert!(!button_text_matches_key("7", "+"));
    assert!(!button_text_matches_key("更改正负号", "-"));
}

#[test]
fn build_key_execution_plan_should_default_to_press_release_with_hold() {
    let plan = build_key_execution_plan(&KeyRequest::legacy(
        "right-control+c",
        200,
        KeyMode::PressRelease,
    ))
    .unwrap();

    assert_eq!(
        plan,
        vec![
            KeyPlanStep::Press(Key::RControl),
            KeyPlanStep::Press(Key::Unicode('c')),
            KeyPlanStep::Hold(200),
            KeyPlanStep::Release(Key::Unicode('c')),
            KeyPlanStep::Release(Key::RControl),
        ]
    );
}

#[test]
fn build_key_execution_plan_should_support_press_only() {
    let plan =
        build_key_execution_plan(&KeyRequest::legacy("right-control+c", 200, KeyMode::Press))
            .unwrap();

    assert_eq!(
        plan,
        vec![
            KeyPlanStep::Press(Key::RControl),
            KeyPlanStep::Press(Key::Unicode('c')),
        ]
    );
}

#[test]
fn build_key_execution_plan_should_support_release_only() {
    let plan = build_key_execution_plan(&KeyRequest::legacy(
        "right-control+c",
        200,
        KeyMode::Release,
    ))
    .unwrap();

    assert_eq!(
        plan,
        vec![
            KeyPlanStep::Release(Key::Unicode('c')),
            KeyPlanStep::Release(Key::RControl),
        ]
    );
}

#[test]
fn to_io_error_should_upgrade_uipi_failures_to_permission_denied() {
    let err = to_io_error("simulating input failed: (not all input events were sent. they may have been blocked by UIPI)");

    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(err.to_string().contains("UIPI"));
    assert!(err.to_string().contains("相同或更高权限级别"));
}

#[test]
fn to_io_error_should_upgrade_macos_accessibility_failures_to_permission_denied() {
    let err = to_io_error("the application does not have the permission to simulate input");

    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(err.to_string().contains("辅助功能权限"));
    assert!(err.to_string().contains("重启该进程"));
}

// ============================================================================
// Phase F-3.5: `@open-app` PermissionDenied / app_not_found / ok error envelope
// 注入 mock (PermissionDenied live trigger 验证 trait 注入路径)
// ============================================================================
/// Helper 构造一个指定退出码的 ExitStatus (mock 测试帮手函数).
///
/// `ExitStatusExt::from_raw` 的 raw 含义逐平台不同, 所以按平台分支:
/// - Unix: 接收的是 wait4() status word (而不是裸 exit code). 退出码 `c` 在
///   wait status 里编码为 `(c << 8)`, 低 7 位必须为 0 (signal=None). 直接
///   `from_raw(c)` 会让 `.code()` 返 None, 不是 Some(c).
/// - Windows: raw 就是进程退出码本身, `from_raw(c)` 直接得到 `.code() == Some(c)`.
///
/// 两个分支的对外契约一致: `.code() == Some(c as i32)`, `c == 0` 时 exit_ok()。
///
/// 为什么不能给 helper 本身加 `#[cfg(unix)]`: `MockOpenAppSuccess` 同时被
/// 下方 macOS 行为测试和 `#[cfg(not(target_os = "macos"))]` 的
/// `execute_open_app_emits_platform_unsupported_envelope_ignoring_mock` 消费,
/// Windows 上后者要跑, 所以 Windows 分支必须存在。
fn fake_exit_status(code: u8) -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(i32::from(code) << 8)
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(u32::from(code))
    }
}

/// Mock: 模拟 `Command::new("open")` 进程 spawn 失败 (PATH 缺失或不存在的 binary),
/// 这是 daemon 真实环境触发 PermissionDenied 的路径。
struct MockOpenAppPermissionDenied;

impl OpenAppCommand for MockOpenAppPermissionDenied {
    fn run(&self, app_name: &str) -> io::Result<std::process::Output> {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("`open` 命令不可用: PATH 隔离导致 spawn 失败 (app_name={app_name:?})"),
        ))
    }
}

/// Mock: 模拟 `open` 命令能 spawn 但 exit 1 (典型 app not found 场景)。
/// 通过伪造 ExitStatus 来精确模拟 `status.code() == Some(1)` 路径。
struct MockOpenAppAppNotFound;

impl OpenAppCommand for MockOpenAppAppNotFound {
    fn run(&self, _app_name: &str) -> io::Result<std::process::Output> {
        let status = fake_exit_status(1);
        Ok(std::process::Output {
            status,
            stdout: Vec::new(),
            stderr: b"Unable to find application
"
            .to_vec(),
        })
    }
}

/// Mock: 模拟 `open` 命令成功 (exit 0), 走 happy path ok envelope。
struct MockOpenAppSuccess;

impl OpenAppCommand for MockOpenAppSuccess {
    fn run(&self, _app_name: &str) -> io::Result<std::process::Output> {
        let status = fake_exit_status(0);
        Ok(std::process::Output {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

// 以下三个测试断言的是 run_open_app_on_macos 分支的行为 (通过 mock 驱动)。
// 非 macOS 平台上 open_app_payload_for_current_platform 走 platform_unsupported
// 分支, 完全绕过 mock, 断言必然不成立 — 因此仅 macOS 上编译执行 (2026-08-28
// ubuntu CI 首次跑到 unit tests 时暴露, linux 侧行为由下方非 macOS 测试覆盖)。
#[cfg(target_os = "macos")]
#[test]
fn execute_open_app_emits_permission_denied_envelope_when_spawn_fails() {
    let request = OpenAppRequest {
        app_name: "NonExistent.App".to_string(),
        wait_ms: 0,
    };

    // 注入 mock: spawn 直接返 Err(NotFound)
    let result = execute_open_app(&request, &MockOpenAppPermissionDenied)
        .expect("executor itself should not error; envelope encodes the failure");

    // exit_code != 0 表示上层要按失败处理 (64 与现有 parse error 同 code)
    assert_ne!(result.exit_code, 0);

    // payload 必须含 permission_denied envelope 关键字段
    let payload: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("payload should be present"),
    )
    .expect("payload should be valid JSON");

    assert_eq!(payload.get("ok"), Some(&serde_json::json!(false)));
    assert_eq!(
        payload.get("error_code"),
        Some(&serde_json::json!("permission_denied"))
    );
    assert!(
        payload.get("error_message").is_some(),
        "permission_denied envelope must include error_message"
    );

    // Phase F-1/F-2 contract: retry.strategy="never" + retry.hint 必填
    let retry = payload
        .get("retry")
        .expect("permission_denied envelope must include retry");
    assert_eq!(
        retry.get("strategy"),
        Some(&serde_json::json!("never")),
        "permission_denied retry.strategy must be 'never'"
    );
    assert!(
        retry.get("hint").is_some(),
        "permission_denied retry.hint must be present"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn execute_open_app_emits_app_not_found_envelope_when_open_exits_nonzero() {
    let request = OpenAppRequest {
        app_name: "FakeApp".to_string(),
        wait_ms: 0,
    };

    // 注入 mock: open 退出码 1 + stderr (app not found)
    let result = execute_open_app(&request, &MockOpenAppAppNotFound)
        .expect("executor itself should not error");

    assert_ne!(result.exit_code, 0);

    let payload: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("payload should be present"),
    )
    .expect("payload should be valid JSON");

    // 注意: app_not_found 区别于 permission_denied,
    // 不走 permission_denied_envelope_json (无 retry 字段, evidence 必填)
    assert_eq!(payload.get("ok"), Some(&serde_json::json!(false)));
    assert_eq!(
        payload.get("error_code"),
        Some(&serde_json::json!("app_not_found"))
    );

    let evidence = payload
        .get("evidence")
        .expect("app_not_found envelope must include evidence");
    assert_eq!(
        evidence.get("exit_code"),
        Some(&serde_json::json!(1)),
        "evidence.exit_code must mirror open process status"
    );
    assert_eq!(
        evidence.get("app_name"),
        Some(&serde_json::json!("FakeApp"))
    );

    // app_not_found 没有 retry 字段 (设计区别于 permission_denied)
    assert!(
        payload.get("retry").is_none(),
        "app_not_found envelope must not include retry (区别于 permission_denied)"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn execute_open_app_emits_ok_envelope_when_open_succeeds() {
    let request = OpenAppRequest {
        app_name: "TextEdit".to_string(),
        wait_ms: 0,
    };

    // happy path: open 退出码 0
    let result = execute_open_app(&request, &MockOpenAppSuccess)
        .expect("executor itself should not error on success");

    // 成功路径 exit_code == 0
    assert_eq!(result.exit_code, 0);

    let payload: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("payload should be present"),
    )
    .expect("payload should be valid JSON");

    assert_eq!(payload.get("ok"), Some(&serde_json::json!(true)));
    assert_eq!(
        payload.get("dispatched_to"),
        Some(&serde_json::json!("@open-app"))
    );
    assert_eq!(
        payload.get("app_name"),
        Some(&serde_json::json!("TextEdit"))
    );
    assert_eq!(payload.get("wait_ms"), Some(&serde_json::json!(0)));

    // happy path 不应包含 error_code / retry / evidence
    assert!(payload.get("error_code").is_none());
    assert!(payload.get("retry").is_none());
    assert!(payload.get("evidence").is_none());
}

/// 非 macOS 平台: `@open-app` 走 platform_unsupported 分支, 注入的 mock
/// 必须被完全绕过 (即使 mock 声称成功), 返回带 retry 策略的
/// platform_unsupported envelope。这是该平台分支唯一的行为契约,
/// 与上方三个 macOS 行为测试互为镜像 (2026-08-28 ubuntu CI 暴露后补齐)。
#[cfg(not(target_os = "macos"))]
#[test]
fn execute_open_app_emits_platform_unsupported_envelope_ignoring_mock() {
    let request = OpenAppRequest {
        app_name: "TextEdit".to_string(),
        wait_ms: 0,
    };

    // 注入声称成功的 mock: 非 macOS 分支根本不会调用它
    let result =
        execute_open_app(&request, &MockOpenAppSuccess).expect("executor itself should not error");

    // platform_unsupported 属失败路径, exit_code 非 0
    assert_ne!(result.exit_code, 0);

    let payload: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("payload should be present"),
    )
    .expect("payload should be valid JSON");

    assert_eq!(payload.get("ok"), Some(&serde_json::json!(false)));
    assert_eq!(
        payload.get("error_code"),
        Some(&serde_json::json!("platform_unsupported"))
    );

    // platform_unsupported envelope 必须带 manual_only retry 策略,
    // 告诉客户端不要自动重试 (与 Phase F-1 契约一致)
    let retry = payload
        .get("retry")
        .expect("platform_unsupported envelope must include retry");
    assert_eq!(
        retry.get("strategy"),
        Some(&serde_json::json!("manual_only"))
    );
}

// ============================================================================
// Phase F-3.5 follow-up: `@cancel#seq` self-target bug fix unit tests
//
// Bug: control_core.rs:141 `command =>` 默认分支会把 Cancel 命令自己的 seq
//      先 register 进 cancel_registry, 然后 execute_cancel(..., &self.cancel_registry)
//      .signal(self_seq) 会返 true, 让 `@cancel#seq#N:{target_seq:N}` 误报成功。
//
// Fix: control_core.rs default 分支加 `is_cancel_command` guard, 跳过 register/unregister。
//      这两个 unit test 在 executor 层面锁住 execute_cancel 语义
//      (单测不依赖 control_core routing, smoke_cancel_seq test 5 是集成证明).
// ============================================================================

/// `execute_cancel` 在目标 seq 不在 registry 时返 envelope error_code=unknown_target_seq。
///
/// 这是 self-target bug 的根因场景: cancel 命令自己的 seq 不该在 registry 里。
/// 测试不预 register, 直接调 execute_cancel, 期望 unknown_target_seq envelope.
#[test]
fn execute_cancel_emits_unknown_target_seq_when_target_not_in_registry() {
    use crate::control_protocol::CancelRequest;

    let registry = crate::cancellation::CancelRegistry::new();
    let request = CancelRequest { target_seq: 999 };

    let result = execute_cancel(&request, &registry)
        .expect("executor itself should not error; envelope encodes the failure");

    // exit_code != 0 表示上层要按失败处理
    assert_ne!(result.exit_code, 0);

    let payload: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("payload should be present"),
    )
    .expect("payload should be valid JSON");

    assert_eq!(payload.get("ok"), Some(&serde_json::json!(false)));
    assert_eq!(
        payload.get("error_code"),
        Some(&serde_json::json!("unknown_target_seq"))
    );
    assert_eq!(
        payload.get("dispatched_to"),
        Some(&serde_json::json!("@cancel#seq"))
    );
    assert_eq!(payload.get("target_seq"), Some(&serde_json::json!(999)));

    // evidence 字段必须说明 registry state (设计区别于其它 error_code)
    let evidence = payload
        .get("evidence")
        .expect("unknown_target_seq envelope must include evidence");
    assert_eq!(
        evidence.get("registry_state"),
        Some(&serde_json::json!("empty_or_completed"))
    );
}

/// `execute_cancel` 在目标 seq 已 register 时返 ok=true, signaled=true.
///
/// 这是 non-self-target happy path: 取消一个真实在跑的 cmd (e.g. test 1
/// `@wait` 注册 seq=1 后 `@cancel#seq#2:{target_seq:1}` 取消它). 此测试
/// 验 happy path envelope shape, 锁住 fix 没破坏现有 cancel 行为.
#[test]
fn execute_cancel_emits_ok_when_target_signal_succeeds() {
    use crate::control_protocol::CancelRequest;

    let registry = crate::cancellation::CancelRegistry::new();
    // 预注册 seq=42 模拟"有一个 in-flight 命令在跑"
    let _token = registry.register(42);

    let request = CancelRequest { target_seq: 42 };
    let result =
        execute_cancel(&request, &registry).expect("executor itself should not error on success");

    assert_eq!(result.exit_code, 0);

    let payload: serde_json::Value = serde_json::from_str(
        result
            .response_value_json
            .as_deref()
            .expect("payload should be present"),
    )
    .expect("payload should be valid JSON");

    assert_eq!(payload.get("ok"), Some(&serde_json::json!(true)));
    assert_eq!(payload.get("signaled"), Some(&serde_json::json!(true)));
    assert_eq!(
        payload.get("dispatched_to"),
        Some(&serde_json::json!("@cancel#seq"))
    );
    assert_eq!(payload.get("target_seq"), Some(&serde_json::json!(42)));

    // happy path 没有 error_code / evidence 字段
    assert!(payload.get("error_code").is_none());
    assert!(payload.get("evidence").is_none());

    // 关键不变量: 取消成功后, 调用方负责 unregister. 测试模拟"调用方忘了 unregister"
    // 也通过 (token 继续存活, 不会破坏 cancel 语义).
}
