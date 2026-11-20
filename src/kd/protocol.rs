//! JSON-lines protocol shared by the MCP server and the KD worker process.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEBUG_STATUS_NO_CHANGE: u32 = 0;
pub const DEBUG_STATUS_GO: u32 = 1;
pub const DEBUG_STATUS_GO_HANDLED: u32 = 2;
pub const DEBUG_STATUS_GO_NOT_HANDLED: u32 = 3;
pub const DEBUG_STATUS_STEP_OVER: u32 = 4;
pub const DEBUG_STATUS_STEP_INTO: u32 = 5;
pub const DEBUG_STATUS_BREAK: u32 = 6;
pub const DEBUG_STATUS_NO_DEBUGGEE: u32 = 7;
pub const DEBUG_STATUS_STEP_BRANCH: u32 = 8;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ConnectConfig {
    pub engine_path: String,
    #[serde(default)]
    pub extension_path: String,
    #[serde(default)]
    pub symbol_path: String,
    #[serde(default)]
    pub scripts: Vec<String>,
    pub port: u16,
    pub key: String,
    #[serde(default = "default_startup_seconds")]
    pub startup_timeout_seconds: u64,
    #[serde(default = "default_command_seconds")]
    pub command_timeout_seconds: u64,
}

fn default_startup_seconds() -> u64 {
    30
}

fn default_command_seconds() -> u64 {
    30
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Connect(ConnectConfig),
    State,
    Execute {
        command: String,
        #[serde(default = "default_command_seconds")]
        timeout_seconds: u64,
    },
    Break {
        #[serde(default = "default_command_seconds")]
        timeout_seconds: u64,
    },
    Continue,
    Step {
        mode: String,
        #[serde(default = "default_command_seconds")]
        timeout_seconds: u64,
    },
    WaitEvent {
        #[serde(default = "default_command_seconds")]
        timeout_seconds: u64,
    },
    SetBreakpoint {
        target: String,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        condition: Option<String>,
        #[serde(default)]
        one_shot: Option<bool>,
    },
    ListBreakpoints,
    DeleteBreakpoint {
        bp_id: u32,
    },
    SetBreakpointEnabled {
        bp_id: u32,
        enabled: bool,
    },
    Disconnect,
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

#[allow(dead_code)]
impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(error.into()),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KdState {
    pub connected: bool,
    pub exec_status: u32,
    pub exec_status_text: String,
    /// True when guest commands cannot make progress (kernel is stopped).
    pub frozen: bool,
    pub break_reason: Option<String>,
    pub last_event: Option<String>,
    pub breakpoints: usize,
    pub session_lost: bool,
    pub extensions: Vec<String>,
    pub warnings: Vec<String>,
}

#[allow(dead_code)]
impl KdState {
    pub fn disconnected() -> Self {
        Self {
            connected: false,
            exec_status: DEBUG_STATUS_NO_DEBUGGEE,
            exec_status_text: exec_status_text(DEBUG_STATUS_NO_DEBUGGEE).to_string(),
            frozen: false,
            ..Self::default()
        }
    }

    pub fn update_status(&mut self, status: u32) {
        let status = status & 0x1f;
        self.exec_status = status;
        self.exec_status_text = exec_status_text(status).to_string();
        self.frozen = matches!(
            status,
            DEBUG_STATUS_BREAK
                | DEBUG_STATUS_STEP_INTO
                | DEBUG_STATUS_STEP_OVER
                | DEBUG_STATUS_STEP_BRANCH
        );
    }
}

pub fn exec_status_text(status: u32) -> &'static str {
    match status & 0x1f {
        DEBUG_STATUS_NO_CHANGE => "NoChange",
        DEBUG_STATUS_GO => "Go",
        DEBUG_STATUS_GO_HANDLED => "GoHandled",
        DEBUG_STATUS_GO_NOT_HANDLED => "GoNotHandled",
        DEBUG_STATUS_STEP_OVER => "StepOver",
        DEBUG_STATUS_STEP_INTO => "StepInto",
        DEBUG_STATUS_BREAK => "Break",
        DEBUG_STATUS_NO_DEBUGGEE => "NoDebuggee",
        DEBUG_STATUS_STEP_BRANCH => "StepBranch",
        _ => "Unknown",
    }
}

/// Commands that would change execution state or destroy the DbgEng session.
/// They are rejected by kd_execute; dedicated tools handle execution control.
pub fn blocked_command(command: &str) -> Option<&'static str> {
    let mut in_quotes = false;
    let mut segment = String::new();
    let mut segments = Vec::new();
    for ch in command.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        }
        if ch == ';' && !in_quotes {
            segments.push(segment.trim().to_string());
            segment.clear();
        } else {
            segment.push(ch);
        }
    }
    segments.push(segment.trim().to_string());

    for segment in segments {
        let mut rest = segment.trim();
        // Strip common thread qualifiers such as "~0 " or "~* ".
        if rest.starts_with('~') {
            if let Some(pos) = rest.find(char::is_whitespace) {
                rest = rest[pos..].trim();
            } else {
                continue;
            }
        }
        let word = rest.split_whitespace().next().unwrap_or("");
        let lower = word.to_ascii_lowercase();
        let blocked = matches!(
            lower.as_str(),
            "g" | "gc"
                | "gh"
                | "gn"
                | "gu"
                | "t"
                | "ta"
                | "tc"
                | "tt"
                | "th"
                | "pt"
                | "pa"
                | "pc"
                | "ph"
                | "p"
                | "wt"
                | "q"
                | "qq"
                | ".detach"
                | ".restart"
                | ".reboot"
        );
        if blocked {
            return Some(match lower.as_str() {
                "g" | "gc" | "gh" | "gn" => "go",
                "gu" => "go",
                "t" | "ta" | "tc" | "tt" | "th" => "step-into",
                "p" | "pa" | "pc" | "ph" | "pt" => "step-over",
                "wt" => "trace",
                "q" | "qq" => "quit",
                ".detach" => "detach",
                ".restart" | ".reboot" => "reboot",
                _ => "execution-control",
            });
        }
    }
    None
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BreakpointInfo {
    pub id: u32,
    pub offset: u64,
    pub expression: Option<String>,
    pub command: Option<String>,
    pub enabled: bool,
    pub one_shot: bool,
    pub flags: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_names_follow_dbgeng_values() {
        assert_eq!(exec_status_text(1), "Go");
        assert_eq!(exec_status_text(4), "StepOver");
        assert_eq!(exec_status_text(5), "StepInto");
        assert_eq!(exec_status_text(6), "Break");
        assert_eq!(exec_status_text(7), "NoDebuggee");
    }

    #[test]
    fn status_snapshot_marks_frozen() {
        let mut state = KdState::disconnected();
        state.update_status(DEBUG_STATUS_BREAK);
        assert!(state.frozen);
        state.update_status(DEBUG_STATUS_GO);
        assert!(!state.frozen);
    }

    #[test]
    fn execution_control_commands_are_blocked() {
        assert!(blocked_command("g").is_some());
        assert!(blocked_command("~0 g").is_some());
        assert!(blocked_command("bp nt!NtCreateFile; g").is_some());
        assert!(blocked_command("p").is_some());
        assert!(blocked_command(".detach").is_some());
        assert!(blocked_command("!process 0 0").is_none());
        assert!(blocked_command("dx @$curprocess").is_none());
        assert!(blocked_command("r").is_none());
    }

    #[test]
    fn protocol_roundtrip_keeps_command_tag() {
        let req = Request {
            id: 9,
            command: Command::Continue,
        };
        let text = serde_json::to_string(&req).unwrap();
        assert!(text.contains("\"cmd\":\"continue\""));
        let parsed: Request = serde_json::from_str(&text).unwrap();
        assert!(matches!(parsed.command, Command::Continue));
    }
}
