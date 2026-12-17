//! `sshm` — a terminal manager for SSH, SFTP and FTP connections.
//!
//! The crate is split into a library (testable state/logic modules) and a
//! binary (terminal lifecycle, SSH hand-off and process exit code).

/// Terminal event polling.
pub mod event;

/// Command-line parsing.
pub mod cli;

/// Connections, validation and persistent configuration.
pub mod config;

/// Single-line form input.
pub mod input;

/// Secure password storage.
pub mod password_store;

/// Protocol backends (SFTP and FTP).
pub mod remote;

/// Transfer planning, execution and background queue.
pub mod transfer;

/// Application state, key dispatch and workflows.
pub mod app;

/// Dual-pane browser state and its worker.
pub mod browser;

/// Widget rendering.
pub mod ui;

/// Terminal wrapper.
pub mod tui;
