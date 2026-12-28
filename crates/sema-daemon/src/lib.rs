//! Persistent local Sema coordinator daemon, Unix Domain Socket IPC server,
//! race-free auto-spawn client, and background lease reaper.

pub mod client;
pub mod process;
pub mod server;

pub use client::DaemonClient;
pub use process::is_pid_alive;
pub use server::{DaemonHandle, DaemonServer};
