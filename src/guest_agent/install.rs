//! Scheduled-task installation for the self-contained guest agent.

use std::path::Path;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const TASK_NAME: &str = "ntwork-mcp-agent";
const FIREWALL_RULE: &str = "ntwork-mcp-agent";

pub fn install(listen: &str, data_dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|err| format!("current exe: {err}"))?;
    std::fs::create_dir_all(data_dir)
        .map_err(|err| format!("create data dir '{}': {err}", data_dir.display()))?;
    let port = listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid listen address '{listen}'"))?;
    let task_command = format!(
        "\"{}\" --background --listen \"{}\" --data \"{}\"",
        exe.display(),
        listen,
        data_dir.display()
    );

    stop_task();
    run(
        "schtasks.exe",
        &[
            "/Create",
            "/TN",
            TASK_NAME,
            "/TR",
            &task_command,
            "/SC",
            "ONSTART",
            "/RU",
            "SYSTEM",
            "/RL",
            "HIGHEST",
            "/F",
        ],
    )?;

    let _ = run(
        "netsh.exe",
        &[
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            &format!("name={FIREWALL_RULE}"),
        ],
    );
    run(
        "netsh.exe",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={FIREWALL_RULE}"),
            "dir=in",
            "action=allow",
            "protocol=TCP",
            &format!("localport={port}"),
            "profile=any",
            "remoteip=LocalSubnet",
        ],
    )?;
    run("schtasks.exe", &["/Run", "/TN", TASK_NAME])?;
    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    let _ = run("schtasks.exe", &["/End", "/TN", TASK_NAME]);
    let _ = run("schtasks.exe", &["/Delete", "/TN", TASK_NAME, "/F"]);
    let _ = run(
        "netsh.exe",
        &[
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            &format!("name={FIREWALL_RULE}"),
        ],
    );
    Ok(())
}

fn stop_task() {
    let _ = run("schtasks.exe", &["/End", "/TN", TASK_NAME]);
    let _ = run("schtasks.exe", &["/Delete", "/TN", TASK_NAME, "/F"]);
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(program);
    command.args(args);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = command
        .output()
        .map_err(|err| format!("cannot run {program}: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        Err(format!(
            "{program} failed ({}): {}{}{}",
            output.status,
            stdout,
            if stderr.is_empty() { "" } else { " / " },
            stderr
        ))
    }
}
