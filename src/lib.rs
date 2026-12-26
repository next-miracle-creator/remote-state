#![forbid(unsafe_code)]

pub mod agent;
pub mod agent_ops;
pub mod agent_ui;
pub mod app;
pub mod cli;
pub mod embedded_tui;
pub mod ext;
pub mod harness_proxy;
pub mod hosts;
pub mod json;
pub mod keys;
pub mod local;
pub mod magpie;
pub mod model;
pub mod net;
pub mod probe;
pub mod proxy;
pub mod proxy_ops;
pub mod reconcile;
pub mod render;
pub mod status;
pub mod tunnel_owner;

/// Run the CLI/TUI with a compile-time selected extension.
///
/// The generic binary uses [`ext::DefaultExtension`]; downstream builds call
/// this with their own [`ext::Extension`] before parsing arguments.
pub use app::{set_clipboard, style};

pub fn main(extension: &'static dyn ext::Extension) -> ! {
    ext::install(extension);
    app::main_entry();
}
