//! Isolated DbgEng KDNET worker. JSON-lines requests on stdin, responses on
//! stdout. The parent process owns preflight and VM/guest state.

mod engine;
mod protocol;

use std::io::{self, BufRead, Write};
use std::time::Duration;

use serde_json::{Value, json};

use crate::engine::EngineHandle;
use crate::protocol::{Command, KdState, Request, Response};

fn main() {
    let mut engine = EngineHandle::spawn();
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let lines = stdin.lock().lines();

    for line in lines {
        let line = match line {
            Ok(line) => line,
            Err(err) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string(&Response::error(0, format!("stdin error: {err}")))
                        .unwrap_or_default()
                );
                let _ = stdout.flush();
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(err) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string(&Response::error(0, format!("invalid request: {err}")))
                        .unwrap_or_default()
                );
                let _ = stdout.flush();
                continue;
            }
        };
        let id = request.id;
        let (response, stop) = dispatch(&mut engine, request.command);
        let response = match response {
            Ok(value) => Response::ok(id, value),
            Err(err) => Response::error(id, err),
        };
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::to_string(&response).unwrap_or_default()
        );
        let _ = stdout.flush();
        if stop {
            break;
        }
    }
    engine.shutdown();
}

fn dispatch(engine: &mut EngineHandle, command: Command) -> (Result<Value, String>, bool) {
    let state = engine.state();
    match command {
        Command::Connect(cfg) => {
            if state.connected {
                return (
                    Err("Kernel debugger is already connected.".to_string()),
                    false,
                );
            }
            let timeout = Duration::from_secs(cfg.startup_timeout_seconds.clamp(5, 300));
            match engine.connect(cfg, timeout) {
                Ok(state) => (Ok(json!(state)), false),
                Err(err) => (Err(err), false),
            }
        }
        Command::State => (Ok(json!(state)), false),
        Command::Execute {
            command,
            timeout_seconds,
        } => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            if !state.frozen {
                return (
                    Err(
                        "Target is running. Use kd_control action=break before executing commands."
                            .to_string(),
                    ),
                    false,
                );
            }
            let timeout = Duration::from_secs(timeout_seconds.clamp(1, 600));
            (engine.execute(&command, timeout).map(Value::String), false)
        }
        Command::Break { timeout_seconds } => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            let timeout = Duration::from_secs(timeout_seconds.clamp(1, 120));
            (engine.break_execution(timeout).map(|s| json!(s)), false)
        }
        Command::Continue => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            if !state.frozen {
                return (Err("Target is already running.".to_string()), false);
            }
            (
                engine
                    .continue_execution(Duration::from_secs(10))
                    .map(|s| json!(s)),
                false,
            )
        }
        Command::Step {
            mode,
            timeout_seconds,
        } => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            if !state.frozen {
                return (
                    Err("Target is running. Break before stepping.".to_string()),
                    false,
                );
            }
            let timeout = Duration::from_secs(timeout_seconds.clamp(1, 120));
            (engine.step(&mode, timeout).map(|s| json!(s)), false)
        }
        Command::WaitEvent { timeout_seconds } => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            let timeout = Duration::from_secs(timeout_seconds.clamp(1, 600));
            let (state, timed_out) = engine.wait_event(timeout);
            (Ok(json!({"state": state, "timed_out": timed_out})), false)
        }
        Command::SetBreakpoint {
            target,
            command,
            condition,
            one_shot,
        } => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            if !state.frozen {
                return (
                    Err("Target is running. Break before setting a breakpoint.".to_string()),
                    false,
                );
            }
            if condition.is_some_and(|c| !c.trim().is_empty()) {
                return (
                    Err(
                        "Breakpoint conditions are not wired yet; use command or a conditional \
                         script in the debuggee."
                            .to_string(),
                    ),
                    false,
                );
            }
            (
                engine
                    .set_breakpoint(
                        &target,
                        command,
                        one_shot.unwrap_or(false),
                        Duration::from_secs(10),
                    )
                    .map(|bp| json!(bp)),
                false,
            )
        }
        Command::ListBreakpoints => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            if !state.frozen {
                return (
                    Err(
                        "Target is running. Use kd_control action=break before listing breakpoints."
                            .to_string(),
                    ),
                    false,
                );
            }
            (
                engine
                    .list_breakpoints(Duration::from_secs(10))
                    .map(|list| json!(list)),
                false,
            )
        }
        Command::DeleteBreakpoint { bp_id } => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            if !state.frozen {
                return (
                    Err("Target is running. Break before deleting a breakpoint.".to_string()),
                    false,
                );
            }
            (
                engine
                    .delete_breakpoint(bp_id, Duration::from_secs(10))
                    .map(|_| Value::Null),
                false,
            )
        }
        Command::SetBreakpointEnabled { bp_id, enabled } => {
            if !state.connected {
                return (Err("Kernel debugger is not connected.".to_string()), false);
            }
            if !state.frozen {
                return (
                    Err("Target is running. Break before changing a breakpoint.".to_string()),
                    false,
                );
            }
            (
                engine
                    .set_breakpoint_enabled(bp_id, enabled, Duration::from_secs(10))
                    .map(|_| Value::Null),
                false,
            )
        }
        Command::Disconnect => {
            let result = engine.disconnect(Duration::from_secs(15));
            (result.map(|s| json!(s)), true)
        }
        Command::Shutdown => {
            engine.shutdown();
            (Ok(Value::Null), true)
        }
    }
}

#[allow(dead_code)]
fn disconnected_state() -> KdState {
    KdState::disconnected()
}
