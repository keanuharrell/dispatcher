//! Agent browsing over the Chrome DevTools Protocol (ARCHITECTURE.md §8d):
//! a Dispatcher-launched Chrome with its own profile, reached over
//! `--remote-debugging-pipe`.
//!
//! - [`client`]: the CDP connection (NUL-framed JSON, flat sessions);
//! - [`launch`]: finding and starting Chrome with the pipe on fds 3/4;
//! - [`session`]: [`CdpSessions`], the running browsers and what agents do
//!   with them (navigate, snapshot, click, type, …), full-fidelity capture,
//!   in-page fetches and page-auth borrowing;
//! - [`snapshot`]: accessibility snapshots for LLM context.

pub mod client;
pub mod launch;
pub mod network;
pub mod session;
pub mod snapshot;

pub use client::{CdpClient, CdpError, CdpEvent};
pub use launch::{BrowserProcess, ChromeLauncher, LaunchSpec, Launcher, find_chrome};
pub use session::{CdpSession, CdpSessions, SessionInfo, default_data_dir};
