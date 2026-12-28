//! Tanks Manager - a Windows XP/7 style task manager for GTK 3 desktops.
//!
//! `backend` is everything that touches /proc and knows nothing of GTK;
//! `ui` is everything on screen.

pub mod app;
pub mod backend;
pub mod ui;

pub const APP_ID: &str = "de.synthelicz.TanksManager";
pub const APP_NAME: &str = "Tanks Manager";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
