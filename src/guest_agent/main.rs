//! Self-contained Windows guest agent for ntwork-mcp.
//!
//! The agent runs as a SYSTEM scheduled task and exposes a slavecomputer-style
//! HTTP API (commands, jobs, files) plus a desktop-input endpoint. Desktop input
//! is performed by a short-lived helper in the active interactive session; a
//! Session 0 service cannot call SendInput against the user's desktop.

mod desktop;
mod input;
mod install;
mod screen;
mod server;

use std::path::PathBuf;

fn argument(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version") {
        println!("ntwork-guest-agent {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|arg| arg == "--input-helper") {
        let port = argument(&args, "--port")
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        let token = argument(&args, "--token").unwrap_or_default();
        if let Err(err) = input::helper_main(port, &token) {
            eprintln!("input helper: {err}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|arg| arg == "--capture-helper") {
        let port = argument(&args, "--port")
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        let token = argument(&args, "--token").unwrap_or_default();
        if let Err(err) = screen::helper_main(port, &token) {
            eprintln!("capture helper: {err}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|arg| arg == "--desktop-helper") {
        let port = argument(&args, "--port")
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        let token = argument(&args, "--token").unwrap_or_default();
        if let Err(err) = desktop::helper_main(port, &token) {
            eprintln!("desktop helper: {err}");
            std::process::exit(1);
        }
        return;
    }

    let listen = argument(&args, "--listen").unwrap_or_else(|| "0.0.0.0:24447".to_string());
    let data_dir = argument(&args, "--data")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);

    if args.iter().any(|arg| arg == "--uninstall") {
        match install::uninstall() {
            Ok(()) => println!("ntwork-mcp guest agent uninstalled."),
            Err(err) => {
                eprintln!("uninstall failed: {err}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|arg| arg == "--install") {
        match install::install(&listen, &data_dir) {
            Ok(()) => println!("ntwork-mcp guest agent installed and started."),
            Err(err) => {
                eprintln!("install failed: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Err(err) = server::run(&listen, data_dir) {
        eprintln!("guest agent: {err}");
        std::process::exit(1);
    }
}

fn default_data_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join("data")))
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\ntwork-mcp\data"))
}
