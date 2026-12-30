//! Collects the last second of stream measurements and publishes them for the
//! settings window. See `shared/stats.rs` for the fields.

#[path = "../../shared/stats.rs"]
mod shared;
pub use shared::StreamStats;

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_SAMPLES: usize = 1024;

#[derive(Default)]
struct Window {
    base: StreamStats,
    started: Option<Instant>,
    frames: u32,
    bytes: u64,
    largest: usize,
    acks: u32,
    ack_us: Vec<u32>,
    decode_us: Vec<u32>,
    helper: Option<(Instant, [f32; 3])>,
}

#[derive(Clone, Default)]
pub struct StatsHub(Arc<Mutex<Window>>);

/// Counters shared with the stream server, which has no access to the hub.
#[derive(Default)]
pub struct SendCounters {
    pub dropped: AtomicU64,
    /// Largest number of bytes left in the socket since the last sample.
    pub unsent: AtomicU32,
}

fn percentile_ms(sorted: &[u32], p: f64) -> f32 {
    match sorted.len() {
        0 => 0.0,
        n => sorted[((n - 1) as f64 * p).round() as usize] as f32 / 1000.0,
    }
}

impl StatsHub {
    /// Settings and process ids: everything that is not measured per frame.
    pub fn describe(&self, change: impl FnOnce(&mut StreamStats)) {
        if let Ok(mut w) = self.0.lock() {
            change(&mut w.base);
        }
    }

    pub fn on_encoded(&self, bytes: usize) {
        if let Ok(mut w) = self.0.lock() {
            w.frames += 1;
            w.bytes += bytes as u64;
            w.largest = w.largest.max(bytes);
        }
    }

    pub fn on_ack(&self, ack_us: u32, decode_us: Option<u32>) {
        if let Ok(mut w) = self.0.lock() {
            w.acks += 1;
            if w.ack_us.len() < MAX_SAMPLES {
                w.ack_us.push(ack_us);
                w.decode_us.extend(decode_us);
            }
        }
    }

    /// The helper's `STATS <wait> <copy> <convert>` line, in milliseconds.
    pub fn on_helper(&self, line: &str) {
        let v: Vec<f32> = line.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        if let (Ok(v), Ok(mut w)) = (<[f32; 3]>::try_from(v), self.0.lock()) {
            w.helper = Some((Instant::now(), v));
        }
    }

    fn take(&self) -> Option<StreamStats> {
        let mut w = self.0.lock().ok()?;
        let now = Instant::now();
        let elapsed = w.started.replace(now).map_or(1.0, |t| (now - t).as_secs_f32()).max(0.05);
        let (frames, bytes, largest, acks) = (
            std::mem::take(&mut w.frames),
            std::mem::take(&mut w.bytes),
            std::mem::take(&mut w.largest),
            std::mem::take(&mut w.acks),
        );
        let mut ack = std::mem::take(&mut w.ack_us);
        let mut decode = std::mem::take(&mut w.decode_us);
        ack.sort_unstable();
        decode.sort_unstable();
        // The helper is silent while nothing changes; old numbers would mislead.
        let [wait_ms, copy_ms, convert_ms] = match w.helper {
            Some((at, v)) if now - at < Duration::from_secs(3) => v,
            _ => [0.0; 3],
        };
        Some(StreamStats {
            time_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            fps: frames as f32 / elapsed,
            fps_tablet: acks as f32 / elapsed,
            mbps: bytes as f32 * 8.0 / 1e6 / elapsed,
            frame_kb_avg: if frames > 0 { bytes as f32 / frames as f32 / 1000.0 } else { 0.0 },
            frame_kb_max: largest as f32 / 1000.0,
            wait_ms,
            copy_ms,
            convert_ms,
            ack_p50_ms: percentile_ms(&ack, 0.5),
            ack_p95_ms: percentile_ms(&ack, 0.95),
            decode_p50_ms: percentile_ms(&decode, 0.5),
            decode_p95_ms: percentile_ms(&decode, 0.95),
            ..w.base.clone()
        })
    }
}

/// Publishes a sample every second until dropped, then removes the file.
pub struct Publisher {
    task: tokio::task::JoinHandle<()>,
    path: std::path::PathBuf,
}

impl Publisher {
    pub fn start(hub: StatsHub, instance: u32, tx: crate::stream::VideoSender) -> Self {
        let path = crate::runtime::runtime_dir().join(shared::file_name(instance));
        let target = path.clone();
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let tmp = target.with_extension("tmp");
            loop {
                tick.tick().await;
                let Some(mut s) = hub.take() else { continue };
                s.clients = tx.packets.receiver_count() as u32;
                s.queue_frames = tx.packets.len() as u32;
                s.dropped_total = tx.counters.dropped.load(Ordering::Relaxed);
                s.socket_queue_kb = tx.counters.unsent.swap(0, Ordering::Relaxed) / 1000;
                // Renamed into place, so a reader never sees half a file.
                if let Ok(json) = serde_json::to_vec(&s) {
                    if std::fs::write(&tmp, json).is_ok() {
                        let _ = std::fs::rename(&tmp, &target);
                    }
                }
            }
        });
        Self { task, path }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_covers_one_window_and_keeps_the_description() {
        let hub = StatsHub::default();
        hub.describe(|s| s.fps_target = 120);
        hub.take();
        for bytes in [1000, 3000] {
            hub.on_encoded(bytes);
        }
        hub.on_ack(10_000, Some(4_000));
        hub.on_ack(20_000, None);
        hub.on_helper("8.5 2.5 1.0");
        hub.on_helper("garbage");
        let s = hub.take().unwrap();
        assert_eq!((s.fps_target, s.frame_kb_avg, s.frame_kb_max), (120, 2.0, 3.0));
        assert_eq!((s.wait_ms, s.copy_ms, s.convert_ms), (8.5, 2.5, 1.0));
        assert_eq!((s.ack_p95_ms, s.decode_p50_ms), (20.0, 4.0));
        assert!(s.fps > 0.0 && s.mbps > 0.0);
        let next = hub.take().unwrap();
        assert_eq!((next.fps, next.ack_p50_ms, next.fps_target), (0.0, 0.0, 120));
    }
}
