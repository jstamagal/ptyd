//! ptyd: drive terminal programs from an agent, over MCP (`server`) or JSON
//! lines (`stdio`).

pub mod keys;
pub mod procstate;
pub mod pty;
pub mod render;
pub mod screen;
#[cfg(feature = "mcp")]
pub mod server;
pub mod session;
pub mod stdio;
pub mod tool;
pub mod view;
pub mod wait;
