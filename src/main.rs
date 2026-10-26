mod keys;
mod procstate;
mod pty;
mod render;
mod screen;
mod server;
mod session;
mod view;
mod wait;

use std::path::PathBuf;

use anyhow::Result;
use rmcp::ServiceExt;

fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state"));
    base.join("ptyd/sessions")
}

const USAGE: &str = "usage: ptyd [mcp]

  mcp   serve the terminal tools over MCP on stdin/stdout (the default)

Sessions record to $XDG_STATE_HOME/ptyd/sessions (~/.local/state/ptyd/sessions).";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("mcp") => {
            let server = server::Ptyd::new(state_dir());
            let running = server.serve(rmcp::transport::stdio()).await?;
            running.waiting().await?;
            Ok(())
        }
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => {
            eprintln!("ptyd: unknown command {other:?}\n{USAGE}");
            std::process::exit(2);
        }
    }
}
