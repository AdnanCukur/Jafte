//! jafte: a fast text editor for very large files.

pub mod app;
pub mod fonts;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod save;
pub mod search;
pub mod tabs;
pub mod text;
pub mod ui;
pub mod view;
