use std::path::PathBuf;
use std::process::ExitCode;

use rmcp::ServiceExt;

fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state"));
    base.join("ptyd/sessions")
}

const USAGE: &str = "usage: ptyd [mcp | session]

  mcp       serve the terminal tools over MCP on stdin/stdout (the default)
  session   drive one session over JSON lines on stdin/stdout (src/stdio.rs)

Sessions record to $XDG_STATE_HOME/ptyd/sessions (~/.local/state/ptyd/sessions).";

#[tokio::main]
async fn mcp() -> anyhow::Result<()> {
    let server = ptyd::server::Ptyd::new(state_dir());
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("mcp") => match mcp() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("ptyd: {e:#}");
                ExitCode::FAILURE
            }
        },
        Some("session") => ptyd::stdio::main(),
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("ptyd: unknown command {other:?}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
