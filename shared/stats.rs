//! One second of live measurements: written by the daemon, read by the
//! settings window. The file lives in the private runtime directory.

use serde::{Deserialize, Serialize};

pub fn file_name(instance: u32) -> String {
    if instance == 0 { "stats.json".into() } else { format!("stats-{instance}.json") }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct StreamStats {
    /// Unix time of this sample, so a reader can tell a stale file.
    pub time_ms: u64,
    pub helper_pid: u32,
    pub encoder_pid: u32,
    pub encoder: String,
    pub ten_bit: bool,
    pub width: u32,
    pub height: u32,
    /// Refresh rate the desktop negotiated on the virtual display.
    pub refresh: u32,
    pub fps_target: u32,
    pub bitrate_cap_kbps: u32,
    pub clients: u32,

    pub fps: f32,
    /// Frames per second the tablet confirmed.
    pub fps_tablet: f32,
    pub mbps: f32,
    pub frame_kb_avg: f32,
    pub frame_kb_max: f32,
    /// Encoded frames waiting to be sent, and bytes the socket still holds.
    pub queue_frames: u32,
    pub socket_queue_kb: u32,
    /// Frames skipped since the daemon started.
    pub dropped_total: u64,

    /// Request to compositor answer, copy out, and grab to encoder input.
    pub wait_ms: f32,
    pub copy_ms: f32,
    pub convert_ms: f32,
    /// Encoder output to the tablet's confirmation, and the tablet's part.
    pub ack_p50_ms: f32,
    pub ack_p95_ms: f32,
    pub decode_p50_ms: f32,
    pub decode_p95_ms: f32,
}
