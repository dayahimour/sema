//! Graphical embedded Local Web UI (`axum` on `127.0.0.1` + SSE) and live Terminal UI (`ratatui`).

pub mod tui;
pub mod web;

pub use tui::run_tui;
pub use web::{WebUiConfig, build_router, run_web_ui};
