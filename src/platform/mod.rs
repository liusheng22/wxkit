use std::path::{Path, PathBuf};
use std::time::Duration;

mod volume;
pub use volume::volume_available_bytes;

pub struct CaptureOptions<'a> {
    pub wechat_bin: &'a Path,
    pub wxid: &'a str,
    #[cfg_attr(windows, allow(dead_code))]
    pub no_interactive: bool,
    pub timeout: Duration,
    pub log_file: &'a Path,
}

pub struct CaptureSummary {
    pub captured: usize,
    pub timed_out: bool,
    pub log_file: PathBuf,
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
