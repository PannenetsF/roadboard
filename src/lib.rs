//! roadboard: a 7-state task tree over an Obsidian roadmap.md, with herdr
//! agent dispatch. The markdown file is the source of truth; the SQLite DB and
//! daemon are an execution ledger.

mod attachments;
pub mod binding;
pub mod cli;
pub mod client;
pub mod config;
pub mod daemon;
pub mod details;
pub mod dispatch;
mod editor;
pub mod error;
pub mod events;
pub mod herdr_cli;
mod image_paste;
pub mod model;
pub mod obsidian;
pub mod obsidian_js;
pub mod parser;
pub mod paths;
pub mod projects;
pub mod prompt;
pub mod protocol;
pub mod reconcile;
pub mod remote;
pub mod remote_shim;
pub mod skill;
pub mod store;
pub mod tui;
pub mod watcher;
pub mod web_ws;

pub use error::{RoadError, RoadResult};
