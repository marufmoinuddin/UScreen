//! Limits shared by the daemon and the settings window.

/// Highest bitrate ceiling offered. In constant-quality mode it only bounds
/// bursts, but it also bounds the size of one frame (`bitrate / fps`), and the
/// tablet needs longer to decode a bigger frame.
pub const MAX_BITRATE_KBPS: u32 = 300_000;
pub const MIN_BITRATE_KBPS: u32 = 1_000;

/// The generated EDID advertises at most 145 Hz.
pub const MAX_FPS: u32 = 144;
pub const MIN_FPS: u32 = 10;

/// 0 leaves the tablet screen's scale to the desktop.
pub const MAX_DISPLAY_SCALE: u32 = 300;

pub fn clamp_display_scale(percent: u32) -> u32 {
    if percent == 0 { 0 } else { percent.clamp(50, MAX_DISPLAY_SCALE) }
}
