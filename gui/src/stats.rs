//! The Stats tab: samples the daemon's live measurements and the machine once
//! a second, but only while the tab is open or a recording is running.

#[path = "../../shared/stats.rs"]
mod shared;
pub use shared::StreamStats;

use eframe::egui::{self, Color32, RichText};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HISTORY: usize = 60;

#[derive(Clone, Debug, Default)]
pub struct Nvidia {
    gpu: f32,
    encoder: f32,
    temp: f32,
    power: f32,
    encode_ms: f32,
}

#[derive(Clone, Debug, Default)]
pub struct Sample {
    /// `None` while nothing is streaming.
    stream: Option<StreamStats>,
    amd_busy: Option<f32>,
    amd_temp: Option<f32>,
    nvidia: Option<Nvidia>,
    cpu: f32,
    load: f32,
    cpu_daemon: f32,
    cpu_helper: f32,
    cpu_encoder: f32,
    mem_used_gb: f32,
    mem_total_gb: f32,
}

#[derive(Default)]
struct State {
    history: VecDeque<Sample>,
    /// Last time the tab was drawn; sampling stops soon after it closes.
    viewed: Option<Instant>,
    recording: Option<(PathBuf, std::fs::File)>,
    error: String,
}

#[derive(Clone, Default)]
pub struct StatsView(Arc<Mutex<State>>);

fn runtime_dir() -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    // Same order as `runtime::runtime_dir` in the daemon.
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| {
            let uid = std::fs::metadata("/proc/self").ok()?.uid();
            Some(PathBuf::from(format!("/run/user/{uid}"))).filter(|p| p.is_dir())
        })
        .unwrap_or_else(|| PathBuf::from(super::home()).join(".cache"))
        .join("uscreen")
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn read_stream(path: &Path) -> Option<StreamStats> {
    let s: StreamStats = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (now_ms().saturating_sub(s.time_ms) < 3500 && s.encoder_pid != 0).then_some(s)
}

fn number(path: impl AsRef<Path>) -> Option<f32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The `device` directory of the AMD GPU, if there is one.
fn amd_device() -> Option<PathBuf> {
    std::fs::read_dir("/sys/class/drm").ok()?.flatten().map(|e| e.path().join("device")).find(|d| {
        std::fs::read_to_string(d.join("vendor")).is_ok_and(|v| v.trim() == "0x1002")
            && d.join("gpu_busy_percent").exists()
    })
}

fn amd_temp(device: &Path) -> Option<f32> {
    let hwmon = std::fs::read_dir(device.join("hwmon")).ok()?.flatten().next()?.path();
    Some(number(hwmon.join("temp1_input"))? / 1000.0)
}

fn parse_nvidia(text: &str) -> Option<Nvidia> {
    let v: Vec<f32> =
        text.lines().next()?.split(',').map(|p| p.trim().parse().unwrap_or(0.0)).collect();
    let [gpu, encoder, temp, power, latency_us] = v.try_into().ok()?;
    Some(Nvidia { gpu, encoder, temp, power, encode_ms: latency_us / 1000.0 })
}

fn nvidia() -> Option<Nvidia> {
    let out = Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,utilization.encoder,temperature.gpu,power.draw,encoder.stats.averageLatency",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    parse_nvidia(&String::from_utf8_lossy(&out.stdout))
}

/// (busy, total) jiffies of the whole machine.
fn cpu_jiffies() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let v: Vec<u64> = text.lines().next().unwrap_or("").split_whitespace().skip(1).take(8)
        .filter_map(|n| n.parse().ok()).collect();
    let total: u64 = v.iter().sum();
    (total - v.get(3).unwrap_or(&0) - v.get(4).unwrap_or(&0), total)
}

fn process_jiffies(stat: &str) -> Option<u64> {
    // The command name may contain spaces, so count from its closing bracket.
    let mut f = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    Some(f.next()?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?)
}

#[derive(Default)]
struct Sampler {
    amd: Option<PathBuf>,
    cpu: (u64, u64),
    /// Per process: pid and its last jiffies.
    procs: [(u32, u64); 3],
    at: Option<Instant>,
}

impl Sampler {
    /// Percent of one core used by process `slot` since the last sample.
    fn process(&mut self, slot: usize, pid: u32, seconds: f32) -> f32 {
        let now = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| process_jiffies(&s))
            .unwrap_or(0);
        let (old_pid, old) = std::mem::replace(&mut self.procs[slot], (pid, now));
        // USER_HZ is 100 on Linux, so one jiffy per second is one percent.
        if old_pid == pid && old > 0 { now.saturating_sub(old) as f32 / seconds } else { 0.0 }
    }

    fn sample(&mut self) -> Sample {
        let seconds = self.at.replace(Instant::now()).map_or(1.0, |t| t.elapsed().as_secs_f32()).max(0.1);
        let stream = read_stream(&runtime_dir().join(shared::file_name(0)));
        let daemon = number(super::pid_path()).unwrap_or(0.0) as u32;
        let (helper, encoder) = stream.as_ref().map_or((0, 0), |s| (s.helper_pid, s.encoder_pid));
        let cpu = cpu_jiffies();
        let total = cpu.1.saturating_sub(self.cpu.1).max(1);
        let busy = if self.cpu.1 == 0 { 0 } else { cpu.0.saturating_sub(self.cpu.0) };
        self.cpu = cpu;
        let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let gb = |key: &str| {
            mem.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<f32>().ok())
                .unwrap_or(0.0) / 1_048_576.0
        };
        Sample {
            amd_busy: self.amd.as_ref().and_then(|d| number(d.join("gpu_busy_percent"))),
            amd_temp: self.amd.as_ref().and_then(|d| amd_temp(d)),
            // Asking would wake a sleeping GPU, so only while it is encoding.
            nvidia: stream.as_ref().filter(|s| s.encoder.contains("nvenc")).and_then(|_| nvidia()),
            cpu: 100.0 * busy as f32 / total as f32,
            load: std::fs::read_to_string("/proc/loadavg").ok()
                .and_then(|t| t.split_whitespace().next()?.parse().ok()).unwrap_or(0.0),
            cpu_daemon: self.process(0, daemon, seconds),
            cpu_helper: self.process(1, helper, seconds),
            cpu_encoder: self.process(2, encoder, seconds),
            mem_used_gb: gb("MemTotal:") - gb("MemAvailable:"),
            mem_total_gb: gb("MemTotal:"),
            stream,
        }
    }
}

const CSV_HEADER: &str = "time_ms,fps_target,fps,fps_tablet,mbps,cap_mbps,frame_kb_avg,frame_kb_max,\
queue_frames,socket_queue_kb,dropped_total,wait_ms,copy_ms,convert_ms,encode_ms,ack_p50_ms,ack_p95_ms,\
decode_p50_ms,decode_p95_ms,amd_percent,nvenc_percent,cpu_percent,cpu_helper,cpu_encoder,cpu_daemon";

fn csv_line(s: &Sample) -> String {
    let t = s.stream.clone().unwrap_or_default();
    let nv = s.nvidia.clone().unwrap_or_default();
    let mut out = format!("{},{}", now_ms(), t.fps_target);
    for v in [
        t.fps, t.fps_tablet, t.mbps, t.bitrate_cap_kbps as f32 / 1000.0, t.frame_kb_avg, t.frame_kb_max,
        t.queue_frames as f32, t.socket_queue_kb as f32, t.dropped_total as f32, t.wait_ms, t.copy_ms,
        t.convert_ms, nv.encode_ms, t.ack_p50_ms, t.ack_p95_ms, t.decode_p50_ms, t.decode_p95_ms,
        s.amd_busy.unwrap_or(0.0), nv.encoder, s.cpu, s.cpu_helper, s.cpu_encoder, s.cpu_daemon,
    ] {
        out.push_str(&format!(",{}", (v * 100.0).round() / 100.0));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Level {
    Good,
    Idle,
    Warn,
}

/// What limits the stream right now, in words.
fn verdict(s: &Sample, dropped_recently: u64) -> (Level, String) {
    let Some(t) = &s.stream else {
        return (Level::Idle, "Nothing is streaming.".into());
    };
    if t.clients == 0 {
        return (Level::Idle, "Waiting for the tablet to connect.".into());
    }
    let budget = 1000.0 / t.fps_target.max(1) as f32;
    let capture = t.wait_ms + t.copy_ms;
    if dropped_recently > 0 || t.queue_frames > 2 {
        return (Level::Warn, format!(
            "The USB link or the tablet cannot keep up ({dropped_recently} frames skipped in the last \
             minute). Try a lower bitrate."));
    }
    if t.decode_p95_ms > (2.5 * budget).max(20.0) {
        return (Level::Warn, format!(
            "The tablet decodes slowly ({:.0} ms for the slowest frames). A lower bitrate or a smaller \
             resolution shortens the delay.", t.decode_p95_ms));
    }
    if t.fps >= 0.93 * t.fps_target as f32 {
        return (Level::Good, "Smooth: running at the target frame rate.".into());
    }
    // Capture could deliver far more than was asked of it.
    if capture == 0.0 || t.wait_ms > 2.5 * budget || t.fps * capture < 600.0 {
        return (Level::Idle, "Little is changing on the tablet's screen, so few frames are needed.".into());
    }
    if capture > 1.03 * budget {
        return (Level::Warn, format!(
            "Limited by screen capture: {:.1} ms waiting for the desktop + {:.1} ms copying, with {:.1} ms \
             available per frame. A smaller resolution helps; more bitrate does not.",
            t.wait_ms, t.copy_ms, budget));
    }
    if s.nvidia.as_ref().is_some_and(|n| n.encoder > 90.0) {
        return (Level::Warn, "Limited by the video encoder.".into());
    }
    (Level::Idle, "Below the target, with no single part at its limit. Content that updates slower than \
                   the target, such as video, looks like this.".into())
}

impl StatsView {
    pub fn start(&self) {
        let shared = self.0.clone();
        std::thread::spawn(move || {
            let mut sampler: Option<Sampler> = None;
            loop {
                std::thread::sleep(Duration::from_millis(if sampler.is_some() { 1000 } else { 250 }));
                let active = shared.lock().is_ok_and(|s| {
                    s.recording.is_some() || s.viewed.is_some_and(|t| t.elapsed() < Duration::from_secs(3))
                });
                if !active {
                    if sampler.take().is_some() {
                        if let Ok(mut s) = shared.lock() { s.history.clear(); }
                    }
                    continue;
                }
                let sample = match &mut sampler {
                    Some(s) => s.sample(),
                    // The first sample only sets the starting point for CPU use.
                    None => {
                        let mut s = Sampler { amd: amd_device(), ..Default::default() };
                        s.sample();
                        sampler = Some(s);
                        continue;
                    }
                };
                let Ok(mut state) = shared.lock() else { return };
                if let Some((_, file)) = &mut state.recording {
                    if let Err(e) = writeln!(file, "{}", csv_line(&sample)) {
                        state.error = format!("Recording stopped: {e}");
                        state.recording = None;
                    }
                }
                if state.history.len() == HISTORY { state.history.pop_front(); }
                state.history.push_back(sample);
            }
        });
    }

    pub fn show(&self, ui: &mut egui::Ui) {
        let Ok(mut state) = self.0.lock() else { return };
        state.viewed = Some(Instant::now());
        let Some(now) = state.history.back().cloned() else {
            ui.label(RichText::new("Collecting the first measurements…").weak());
            return;
        };
        let dropped = |s: &Sample| s.stream.as_ref().map(|t| t.dropped_total);
        let first = state.history.iter().find_map(dropped).unwrap_or(0);
        let recent = dropped(&now).unwrap_or(first).saturating_sub(first);

        let (level, text) = verdict(&now, recent);
        let (icon, color) = match level {
            Level::Good => ("✔", Color32::from_rgb(0x0a, 0xac, 0x23)),
            Level::Idle => ("ℹ", ui.visuals().weak_text_color()),
            Level::Warn => ("⚠", Color32::from_rgb(0xfb, 0xb3, 0x15)),
        };
        egui::Frame::group(ui.style()).inner_margin(10.0).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(RichText::new(icon).color(color).size(16.0));
                ui.add(egui::Label::new(RichText::new(text).strong()).wrap());
            });
            if let Some(t) = &now.stream {
                ui.label(RichText::new(format!(
                    "{} × {} at {} Hz, {}{}", t.width, t.height, t.refresh, t.encoder,
                    if t.ten_bit { ", 10-bit" } else { "" })).weak());
            }
        });
        ui.add_space(8.0);

        type Pick = fn(&Sample) -> Option<f32>;
        let t = now.stream.clone().unwrap_or_default();
        let budget = if t.fps_target > 0 { Some(1000.0 / t.fps_target as f32) } else { None };
        let graphs: [(&str, &str, Option<f32>, &str, Pick); 8] = [
            ("Frame rate", "fps", (t.fps_target > 0).then_some(t.fps_target as f32), "target",
                |s| s.stream.as_ref().map(|t| t.fps)),
            ("Bitrate", "Mbps", None, "", |s| s.stream.as_ref().map(|t| t.mbps)),
            ("Encoder to tablet, typical", "ms", None, "", |s| s.stream.as_ref().map(|t| t.ack_p50_ms)),
            ("Tablet decode, slowest 5 %", "ms", None, "", |s| s.stream.as_ref().map(|t| t.decode_p95_ms)),
            ("Capture: wait + copy", "ms", budget, "per frame",
                |s| s.stream.as_ref().map(|t| t.wait_ms + t.copy_ms)),
            ("Processor", "%", None, "", |s| Some(s.cpu)),
            ("AMD GPU", "%", None, "", |s| s.amd_busy),
            ("NVIDIA encoder", "%", None, "", |s| s.nvidia.as_ref().map(|n| n.encoder)),
        ];
        let columns = if ui.available_width() >= 640.0 { 4 } else { 2 };
        let gap = 10.0;
        let width = (ui.available_width() - gap * (columns - 1) as f32) / columns as f32;
        egui::Grid::new("graphs").num_columns(columns).spacing([gap, 10.0]).show(ui, |ui| {
            for (i, (name, unit, target, target_name, pick)) in graphs.into_iter().enumerate() {
                let values: Vec<Option<f32>> = state.history.iter().map(pick).collect();
                graph(ui, name, unit, &values, target.map(|v| (v, target_name)), width);
                if i % columns == columns - 1 { ui.end_row(); }
            }
        });
        ui.label(RichText::new("Graphs show the last 60 seconds. Point at one for its values.").weak().small());
        ui.add_space(8.0);

        let ms = |v: f32| if v > 0.0 { format!("{v:.1} ms") } else { "–".into() };
        let mut rows: Vec<(&str, String)> = vec![
            ("Frames sent / confirmed by tablet", format!("{:.0} / {:.0} fps", t.fps, t.fps_tablet)),
            ("Bitrate, now / ceiling", format!("{:.0} / {} Mbps", t.mbps, t.bitrate_cap_kbps / 1000)),
            ("Frame size, average / largest", format!("{:.0} / {:.0} KB", t.frame_kb_avg, t.frame_kb_max)),
            ("Waiting to be sent", format!("{} frames, {} KB", t.queue_frames, t.socket_queue_kb)),
            ("Frames skipped, last minute / total", format!("{recent} / {}", t.dropped_total)),
            ("1. Waiting for the desktop", ms(t.wait_ms)),
            ("2. Copying the picture", ms(t.copy_ms)),
            ("3. Converting and handing over", ms(t.convert_ms)),
            ("4. Encoding (NVIDIA)", ms(now.nvidia.as_ref().map_or(0.0, |n| n.encode_ms))),
            ("5. Encoder to tablet, typical / slowest 5 %", format!("{} / {}", ms(t.ack_p50_ms), ms(t.ack_p95_ms))),
            ("    of which on the tablet", format!("{} / {}", ms(t.decode_p50_ms), ms(t.decode_p95_ms))),
            ("Processor, all cores", format!("{:.0} %, load {:.1}", now.cpu, now.load)),
            ("One core: capture / encoder / daemon", format!(
                "{:.0} / {:.0} / {:.0} %", now.cpu_helper, now.cpu_encoder, now.cpu_daemon)),
            ("Memory", format!("{:.1} of {:.1} GB", now.mem_used_gb, now.mem_total_gb)),
        ];
        if let Some(busy) = now.amd_busy {
            rows.push(("AMD GPU", format!("{busy:.0} %, {:.0} °C", now.amd_temp.unwrap_or(0.0))));
        }
        if let Some(n) = &now.nvidia {
            rows.push(("NVIDIA GPU / encoder", format!(
                "{:.0} % / {:.0} %, {:.0} °C, {:.0} W", n.gpu, n.encoder, n.temp, n.power)));
        }
        egui::Grid::new("stats").num_columns(2).striped(true).spacing([16.0, 5.0]).show(ui, |ui| {
            for (name, value) in rows {
                ui.label(name);
                ui.label(RichText::new(value).monospace());
                ui.end_row();
            }
        });
        ui.add_space(8.0);

        if let Some((path, _)) = &state.recording {
            let path = path.display().to_string();
            if ui.button("Stop recording").clicked() { state.recording = None; }
            ui.label(RichText::new(format!("Recording to {path}")).weak().small());
        } else if ui.button("Record to CSV").clicked() {
            let path = PathBuf::from(super::home())
                .join(format!(".local/share/uscreen/stats-{}.csv", now_ms() / 1000));
            match std::fs::File::create(&path).and_then(|mut f| writeln!(f, "{CSV_HEADER}").map(|_| f)) {
                Ok(file) => {
                    state.error.clear();
                    state.recording = Some((path, file));
                }
                Err(e) => state.error = format!("Cannot record to {}: {e}", path.display()),
            }
        }
        if !state.error.is_empty() {
            ui.colored_label(ui.visuals().error_fg_color, &state.error);
        }
    }
}

/// One measure over the last minute: its name, its value now, and a thin line.
fn graph(ui: &mut egui::Ui, name: &str, unit: &str, values: &[Option<f32>],
         target: Option<(f32, &str)>, width: f32) {
    ui.vertical(|ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(RichText::new(name).weak().size(11.0));
        let now = values.last().copied().flatten();
        let show = |v: f32| if v < 20.0 && unit == "ms" { format!("{v:.1} {unit}") } else { format!("{v:.0} {unit}") };
        ui.horizontal(|ui| {
            ui.label(RichText::new(now.map_or("–".into(), show)).strong().size(17.0));
            if let Some((v, what)) = target {
                ui.label(RichText::new(format!("{what} {}", show(v))).weak().size(10.0));
            }
        });
        let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 38.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let visuals = ui.visuals();
        let line = if visuals.dark_mode { Color32::from_rgb(0x33, 0x8c, 0xed) } else { Color32::from_rgb(0x25, 0x7d, 0xe0) };
        let grid = egui::Stroke::new(1.0_f32, visuals.widgets.noninteractive.bg_stroke.color);
        painter.line_segment([rect.left_bottom(), rect.right_bottom()], grid);
        let floor = if unit == "%" { 100.0 } else { 1.0 };
        let top = values.iter().flatten().copied().chain(target.map(|t| t.0)).fold(floor, f32::max) * 1.08;
        let y = |v: f32| rect.bottom() - 1.0 - (v / top).clamp(0.0, 1.0) * (rect.height() - 3.0);
        let step = rect.width() / (HISTORY - 1) as f32;
        let x = |i: usize| rect.right() - (values.len() - 1 - i) as f32 * step;
        if let Some((v, _)) = target {
            painter.extend(egui::Shape::dashed_line(
                &[egui::pos2(rect.left(), y(v)), egui::pos2(rect.right(), y(v))],
                egui::Stroke::new(1.0_f32, visuals.weak_text_color()), 4.0, 4.0));
        }
        // A gap in the data stays a gap in the line.
        for run in values.iter().enumerate().collect::<Vec<_>>().split(|(_, v)| v.is_none()) {
            let points: Vec<_> = run.iter().map(|(i, v)| egui::pos2(x(*i), y(v.unwrap_or(0.0)))).collect();
            painter.add(egui::Shape::line(points, egui::Stroke::new(2.0_f32, line)));
        }
        if let (Some(pointer), false) = (response.hover_pos(), values.is_empty()) {
            let back = ((rect.right() - pointer.x) / step).round() as usize;
            if let Some(i) = (values.len() - 1).checked_sub(back) {
                painter.line_segment([egui::pos2(x(i), rect.top()), egui::pos2(x(i), rect.bottom())], grid);
                if let Some(v) = values[i] {
                    painter.circle_filled(egui::pos2(x(i), y(v)), 4.0, line);
                    response.on_hover_text(format!("{}, {back} s ago", show(v)));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(fps: f32, wait: f32, copy: f32) -> Sample {
        Sample {
            stream: Some(StreamStats {
                fps, wait_ms: wait, copy_ms: copy, fps_target: 120, clients: 1, ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_verdict_names_the_real_limit() {
        assert_eq!(verdict(&Sample::default(), 0).0, Level::Idle);
        assert_eq!(verdict(&stream(119.0, 5.0, 2.0), 0).0, Level::Good);
        assert!(verdict(&stream(70.0, 11.0, 3.0), 0).1.contains("screen capture"));
        for still in [stream(5.0, 200.0, 2.0), stream(5.0, 9.8, 3.0)] {
            assert!(verdict(&still, 0).1.contains("Little is changing"));
        }
        assert!(verdict(&stream(119.0, 5.0, 2.0), 9).1.contains("9 frames skipped"));
        let mut slow = stream(119.0, 5.0, 2.0);
        slow.stream.as_mut().unwrap().decode_p95_ms = 40.0;
        assert!(verdict(&slow, 0).1.contains("decodes slowly"));
    }

    #[test]
    fn system_readings_are_parsed() {
        let n = parse_nvidia("12, 27, 61, 24.50, 3300\n").unwrap();
        assert_eq!((n.gpu, n.encoder, n.temp, n.power, n.encode_ms), (12.0, 27.0, 61.0, 24.5, 3.3));
        assert_eq!(parse_nvidia("[N/A], 27, 61, [N/A], 0").unwrap().gpu, 0.0);
        assert!(parse_nvidia("").is_none());
        assert_eq!(process_jiffies("7 (a b) c) S 1 2 3 4 5 6 7 8 9 10 30 12 0 0"), Some(42));
        assert_eq!(csv_line(&stream(1.0, 2.0, 3.0)).split(',').count(), CSV_HEADER.split(',').count());
    }
}
