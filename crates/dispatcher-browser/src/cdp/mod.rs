//! Agent browsing over the Chrome DevTools Protocol (ARCHITECTURE.md §8d):
//! a Dispatcher-launched Chrome with its own profile, reached over
//! `--remote-debugging-pipe`.
//!
//! - [`client`]: the CDP connection (NUL-framed JSON, flat sessions);
//! - [`launch`]: finding and starting Chrome with the pipe on fds 3/4.

pub mod client;
pub mod launch;

pub use client::{CdpClient, CdpError, CdpEvent};
pub use launch::{BrowserProcess, ChromeLauncher, LaunchSpec, Launcher, find_chrome};
