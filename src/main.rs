mod config;
mod error;
mod guest;
mod kd;
mod server;
mod umd;
mod vm;
mod vmrun;
mod winutil;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rmcp::ServiceExt;
use tracing_subscriber::EnvFilter;

use crate::guest::GuestManager;
use crate::kd::KernelDebugManager;
use crate::server::NtworkServer;
use crate::umd::UmdManager;
use crate::vm::VmController;

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("ntwork-mcp: {err:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = parse_args()?;
    if cli.help {
        print_help();
        return Ok(());
    }
    if cli.version {
        println!("ntwork-mcp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    init_tracing();

    let (config, source) = config::load_config(cli.config.as_deref())?;
    for warning in &source.warnings {
        tracing::warn!("{warning}");
    }
    tracing::info!(
        config = %source.path.display(),
        instances = config.vm.instances.len(),
        default_vm = %config
            .vm
            .resolve_default()
            .map(|vm| vm.name.as_str())
            .unwrap_or("(none)"),
        "ntwork-mcp starting"
    );

    let controller = Arc::new(
        VmController::new(Arc::new(config), Some(source.path.clone()))
            .map_err(|err| anyhow::anyhow!("{err}"))?,
    );
    let guest = GuestManager::new(controller.clone());
    let umd = UmdManager::new(controller.clone(), guest.clone());
    let kernel = KernelDebugManager::new(controller.clone(), guest.clone());
    let server = NtworkServer::new(controller, guest, umd, kernel);

    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to start the MCP stdio server")?;
    service
        .waiting()
        .await
        .context("MCP server task terminated unexpectedly")?;
    Ok(())
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_env("NTWORK_MCP_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
}

#[derive(Debug, Default)]
struct Cli {
    config: Option<PathBuf>,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<Cli> {
    let mut cli = Cli::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => {
                let path = args.next().context("--config requires a path argument")?;
                cli.config = Some(PathBuf::from(path));
            }
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            other if other.starts_with("--config=") => {
                cli.config = Some(PathBuf::from(&other["--config=".len()..]));
            }
            other => bail!("unknown argument '{other}'. Use --help for usage."),
        }
    }
    Ok(cli)
}

fn print_help() {
    println!(
        "ntwork-mcp {version} — fast MCP server for VMware Workstation VM control\n\
         \n\
         Usage: ntwork-mcp [OPTIONS]\n\
         \n\
         Options:\n\
           -c, --config <PATH>  Config file (default: NTWORK_MCP_CONFIG, then config.json /\n\
                                 appsettings.json next to the executable or in the CWD)\n\
           -h, --help           Show this help\n\
           -V, --version        Show version\n\
         \n\
         The server speaks MCP over stdio; logs go to stderr. Set NTWORK_MCP_LOG (for example\n\
         \"debug\" or \"ntwork_mcp=debug\") to change log verbosity.\n\
         See config.example.json for the config format.",
        version = env!("CARGO_PKG_VERSION")
    );
}
