// SPDX-License-Identifier: GPL-3.0-only
//! Telemetry recordings ([`proto::Request::TelemetryStart`]): starting and fetching them, the summary, the
//! CSV and the live view. The console does the sampling; nothing is sent to it while a recording runs.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use proto::telemetry::{MAX_INTERVAL_MS, MAX_SAMPLES, MIN_INTERVAL_MS};
use proto::{Request, TelemetryPage, TelemetrySample};
use serde::Serialize;

use crate::client::Client;

const MIB: f64 = 1024.0 * 1024.0;

/// A summary, and where the samples were saved.
pub struct Report {
    pub summary: Summary,
    pub csv: Option<PathBuf>,
}

impl Report {
    pub fn text(&self) -> String {
        let mut text = self.summary.text();
        if let Some(csv) = &self.csv {
            let _ = writeln!(text, "samples: {}", csv.display());
        }
        text
    }
}

/// When the application draws, which decides what a low frame rate means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drawing {
    /// All the time, like most games: a second with few frames is a hitch.
    Always,
    /// Only when something changed: a second with few frames, or none, may just have had little to show.
    OnDemand,
}

impl Drawing {
    pub fn on_demand(yes: bool) -> Drawing {
        if yes { Drawing::OnDemand } else { Drawing::Always }
    }
}

/// The interval and number of samples for a recording of `seconds`. Unless it's given, the interval is a
/// second, or as much longer as the console's limit on samples needs.
fn plan(seconds: f64, interval_ms: Option<u32>) -> Result<(u32, u32)> {
    ensure!(seconds.is_finite() && seconds > 0.0, "seconds must be more than 0");
    let total_ms = seconds * 1000.0;
    let interval = match interval_ms {
        Some(ms) => {
            ensure!((MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&ms), "interval_ms must be {MIN_INTERVAL_MS} to {MAX_INTERVAL_MS}");
            ms
        }
        None => ((total_ms / f64::from(MAX_SAMPLES)).ceil() as u32).max(1000),
    };
    let samples = (total_ms / f64::from(interval)).ceil().max(1.0);
    ensure!(
        interval <= MAX_INTERVAL_MS && samples <= f64::from(MAX_SAMPLES),
        "the console holds {MAX_SAMPLES} samples: use a longer interval or record for less time"
    );
    Ok((interval, samples as u32))
}

/// How long to wait for a recording of `seconds` to finish.
pub fn duration(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds) + Duration::from_millis(300)
}

pub async fn start(client: &Client, seconds: f64, interval_ms: Option<u32>) -> Result<TelemetryPage> {
    let (interval_ms, max_samples) = plan(seconds, interval_ms)?;
    client.telemetry(Request::TelemetryStart { interval_ms, max_samples }).await
}

pub fn started(page: &TelemetryPage) -> String {
    let seconds = f64::from(page.interval_ms) * f64::from(page.max_samples) / 1000.0;
    format!("recording a sample every {} ms, for {seconds:.0} s at most; telemetry stop ends it and gives the results", page.interval_ms)
}

/// Every sample recorded, and the console's last word on the recording.
async fn fetch(client: &Client) -> Result<(TelemetryPage, Vec<TelemetrySample>)> {
    let mut samples = Vec::new();
    loop {
        let mut page = client.telemetry(Request::TelemetryRead { from: samples.len() as u32 }).await?;
        let got = page.samples.len();
        samples.append(&mut page.samples);
        if got == 0 || samples.len() >= page.total as usize {
            ensure!(!samples.is_empty(), "nothing recorded yet: start a recording, and give it at least one interval");
            return Ok((page, samples));
        }
    }
}

/// Summarizes the recording without ending it.
pub async fn so_far(client: &Client, drawing: Drawing) -> Result<Report> {
    let (page, samples) = fetch(client).await?;
    Ok(Report { summary: Summary::new(&samples, page.problems, page.running, drawing), csv: None })
}

/// Ends the recording, saves its samples and summarizes them.
pub async fn finish(client: &Client, csv: Option<PathBuf>, drawing: Drawing) -> Result<Report> {
    client.telemetry(Request::TelemetryStop).await?;
    let (page, samples) = fetch(client).await?;
    let path = match csv {
        Some(path) => path,
        None => crate::tools::default_capture_path("csv")?,
    };
    std::fs::write(&path, to_csv(&samples)).with_context(|| format!("saving {}", path.display()))?;
    Ok(Report { summary: Summary::new(&samples, page.problems, false, drawing), csv: Some(path) })
}

/// Records until cancelled, handing over each sample and a line about it as it comes.
pub async fn live(client: &Client, interval_ms: u32, mut show: impl FnMut(&TelemetrySample, &str)) -> Result<()> {
    let interval_ms = interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
    loop {
        client.telemetry(Request::TelemetryStart { interval_ms, max_samples: MAX_SAMPLES }).await?;
        let mut last: Option<TelemetrySample> = None;
        let mut from = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(u64::from(interval_ms))).await;
            let page = client.telemetry(Request::TelemetryRead { from }).await?;
            for sample in &page.samples {
                show(sample, &live_line(sample, last.as_ref()));
                last = Some(*sample);
            }
            from += page.samples.len() as u32;
            if !page.running && from >= page.total {
                ensure!(page.total >= page.max_samples, "the recording was stopped from elsewhere");
                break;
            }
        }
    }
}

/// Milliwatts, negative while discharging.
fn power_mw(s: &TelemetrySample) -> Option<f64> {
    s.battery.map(|b| f64::from(b.current_ua) * f64::from(b.voltage_uv) / 1e9)
}

/// Frames per second between two samples of the same application, by its frame counter: what was really
/// shown, hitches included. `None` if the counter isn't kept (homebrew that fills in the block itself may
/// not) or started over.
fn counted_fps(a: &TelemetrySample, b: &TelemetrySample) -> Option<f64> {
    let same_app = a.app.map(|x| x.pid) == b.app.map(|x| x.pid);
    let (fa, fb) = (a.frames?.frame_number, b.frames?.frame_number);
    let ms = b.at_ms.checked_sub(a.at_ms).filter(|&ms| ms > 0)?;
    (same_app && fb > 0).then_some(())?;
    Some(fb.checked_sub(fa)? as f64 * 1000.0 / ms as f64)
}

/// Frames that were drawn one after another between two samples, and the milliseconds they took. Only
/// libkickstand tells the rests of an application that had nothing to draw from slow frames.
fn timed(a: &TelemetrySample, b: &TelemetrySample) -> Option<(u64, f64)> {
    let (fa, fb) = (a.frames?.timed?, b.frames?.timed?);
    let same_app = a.app.map(|x| x.pid) == b.app.map(|x| x.pid);
    same_app.then_some(())?;
    Some((fb.frames.checked_sub(fa.frames)?, fb.us.checked_sub(fa.us)? as f64 / 1000.0))
}

/// The rate the block itself reports. 254 stands for "not measured yet".
fn reported_fps(s: &TelemetrySample) -> Option<f64> {
    s.frames.map(|f| f64::from(f.fps_avg_centi) / 100.0).filter(|&f| f < 254.0)
}

fn live_line(s: &TelemetrySample, last: Option<&TelemetrySample>) -> String {
    let mut parts = Vec::new();
    if let Some(fps) = last.and_then(|l| counted_fps(l, s)).or_else(|| reported_fps(s)) {
        parts.push(format!("{fps:5.1} fps"));
    }
    if let Some(f) = s.frames.filter(|f| f.slowest_us > 0) {
        parts.push(format!("slowest {:.1} ms", f64::from(f.slowest_us) / 1000.0));
    }
    let core = |c: &Option<u16>| c.map_or("-".into(), |c| format!("{:.0}", f64::from(c) / 10.0));
    parts.push(format!("cpu {}%", s.cores.iter().map(core).collect::<Vec<_>>().join("/")));
    if let Some(mw) = power_mw(s) {
        parts.push(format!("battery {:+.2} W", mw / 1000.0));
    }
    if let Some(t) = s.soc_mc {
        parts.push(format!("SoC {:.0} C", f64::from(t) / 1000.0));
    }
    if let Some(h) = s.heap {
        parts.push(format!("heap {:.1}/{:.0} MiB", h.used as f64 / MIB, h.total as f64 / MIB));
    }
    parts.join("  ")
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    pub average: f64,
    pub min: f64,
    pub max: f64,
}

impl Stats {
    fn of(values: impl IntoIterator<Item = f64>) -> Option<Stats> {
        let v: Vec<f64> = values.into_iter().collect();
        (!v.is_empty()).then(|| Stats {
            average: v.iter().sum::<f64>() / v.len() as f64,
            min: v.iter().copied().fold(f64::INFINITY, f64::min),
            max: v.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        })
    }
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Fps {
    /// Over the whole recording by the frame counter, else the average of what was reported. Of an
    /// application that draws on demand, only over the intervals that had new frames.
    pub average: f64,
    /// The application told its rests from slow frames (libkickstand): the other figures are of the time it
    /// drew frame after frame, and `still_percent` is the rest of the time.
    pub while_drawing: bool,
    /// All frames over all of the time.
    pub overall: f64,
    /// Whether it comes from the frame counter.
    pub counted: bool,
    /// The fastest interval between samples.
    pub max: f64,
    /// The slowest interval; none for an application that draws on demand, where it says nothing.
    pub min: Option<f64>,
    /// The average of the slowest 1% of intervals (at least one); none like `min`.
    pub low_1_percent: Option<f64>,
    /// How much of the time had no new frame, by whole intervals.
    pub still_percent: f64,
    /// The longest frame seen (without libkickstand only the last 10 before each sample are); none if frames weren't timed.
    pub slowest_frame_ms: Option<f64>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Heap {
    pub start_mib: f64,
    pub end_mib: f64,
    pub peak_mib: f64,
    pub total_mib: f64,
    /// The trend (least squares), for spotting leaks. Only for recordings of 30 s or more.
    pub growth_mib_per_minute: Option<f64>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Summary {
    pub running: bool,
    pub samples: usize,
    pub seconds: f64,
    /// Drawn from the battery (positive), only while no charger was connected.
    pub power_mw: Option<Stats>,
    pub energy_mwh: Option<f64>,
    pub battery_percent_start: Option<f64>,
    pub battery_percent_end: Option<f64>,
    /// Percent of each core's time.
    pub cores: [Option<Stats>; 4],
    /// CPU, GPU, memory.
    pub clocks_mhz: [Option<Stats>; 3],
    pub soc_c: Option<Stats>,
    pub pcb_c: Option<Stats>,
    pub app_memory_mib: Option<Stats>,
    pub fps: Option<Fps>,
    pub heap: Option<Heap>,
    pub warnings: Vec<String>,
}

impl Summary {
    pub fn new(samples: &[TelemetrySample], problems: Vec<String>, running: bool, drawing: Drawing) -> Summary {
        let mut warnings: Vec<String> = problems.into_iter().map(|p| format!("couldn't read {p}")).collect();
        let (Some(first), Some(last)) = (samples.first(), samples.last()) else { unreachable!("fetch refuses an empty recording") };
        let ms = |s: &TelemetrySample| s.at_ms.saturating_sub(first.at_ms) as f64;

        let charging = samples.iter().any(|s| s.charger == Some(true));
        if charging {
            warnings.push("a charger or the dock was connected, so there's no power figure: unplug it and record again".into());
        }
        let power: Vec<(f64, f64)> =
            if charging { Vec::new() } else { samples.iter().filter_map(|s| Some((ms(s), -power_mw(s)?))).collect() };
        // Trapezoids between samples, in mW x ms.
        let energy = power.windows(2).map(|w| (w[0].1 + w[1].1) / 2.0 * (w[1].0 - w[0].0)).sum::<f64>();
        if !power.is_empty() && ms(last) < 60_000.0 {
            warnings.push("under a minute is short for comparing power: the display, Wi-Fi and clocks vary from second to second".into());
        }

        let mut pids: Vec<u64> = samples.iter().filter_map(|s| s.app.map(|a| a.pid)).collect();
        pids.dedup();
        if pids.len() > 1 || (!pids.is_empty() && samples.iter().any(|s| s.app.is_none())) {
            warnings.push("the running application started, closed or changed during the recording".into());
        }

        let fps = fps(samples, drawing);
        if drawing == Drawing::Always && fps.as_ref().is_some_and(|f| f.still_percent > 0.0 && !f.while_drawing) {
            warnings.push("some of the time no new frame came: if the application only draws when something changed, summarize it as drawing on demand".into());
        }

        let percent = |s: &TelemetrySample| s.battery.map(|b| f64::from(b.charge_256ths) / 256.0);
        Summary {
            running,
            samples: samples.len(),
            seconds: ms(last) / 1000.0,
            power_mw: Stats::of(power.iter().map(|p| p.1)),
            energy_mwh: (power.len() > 1).then_some(energy / 3_600_000.0),
            battery_percent_start: percent(first),
            battery_percent_end: percent(last),
            cores: std::array::from_fn(|i| Stats::of(samples.iter().filter_map(|s| s.cores[i].map(|c| f64::from(c) / 10.0)))),
            clocks_mhz: std::array::from_fn(|i| Stats::of(samples.iter().filter_map(|s| s.clocks_khz[i].map(|c| f64::from(c) / 1000.0)))),
            soc_c: Stats::of(samples.iter().filter_map(|s| s.soc_mc.map(|t| f64::from(t) / 1000.0))),
            pcb_c: Stats::of(samples.iter().filter_map(|s| s.pcb_mc.map(|t| f64::from(t) / 1000.0))),
            app_memory_mib: Stats::of(samples.iter().filter_map(|s| s.app.map(|a| a.used as f64 / MIB))),
            fps,
            heap: heap(samples),
            warnings,
        }
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        let state = if self.running { ", still recording" } else { "" };
        let _ = writeln!(out, "{} samples over {:.0} s{state}", self.samples, self.seconds);
        if let Some(p) = self.power_mw {
            let _ = write!(out, "power: {:.0} mW average ({:.0} to {:.0})", p.average, p.min, p.max);
            if let Some(e) = self.energy_mwh {
                let _ = write!(out, ", {e:.1} mWh used");
            }
            out.push('\n');
        }
        if let (Some(a), Some(b)) = (self.battery_percent_start, self.battery_percent_end) {
            let _ = writeln!(out, "battery: {a:.1}% to {b:.1}%");
        }
        if self.cores.iter().any(Option::is_some) {
            out.push_str("cpu load:");
            for (i, core) in self.cores.iter().enumerate() {
                match core {
                    Some(c) => {
                        let _ = write!(out, " core {i} {:.1}% (max {:.0})", c.average, c.max);
                    }
                    None => {
                        let _ = write!(out, " core {i} unknown");
                    }
                }
                out.push_str(if i < 3 { "," } else { "\n" });
            }
        }
        for (name, clock) in ["cpu clock", "gpu clock", "memory clock"].iter().zip(&self.clocks_mhz) {
            if let Some(c) = clock {
                let _ = writeln!(out, "{name}: {:.0} MHz average ({:.0} to {:.0})", c.average, c.min, c.max);
            }
        }
        for (name, t) in [("SoC", self.soc_c), ("board", self.pcb_c)] {
            if let Some(t) = t {
                let _ = writeln!(out, "{name} temperature: {:.1} C average (max {:.1})", t.average, t.max);
            }
        }
        match &self.fps {
            Some(f) => {
                let how = if f.counted { "" } else { " as reported, without a frame counter" };
                match (f.low_1_percent, f.min) {
                    (Some(low), Some(min)) if f.while_drawing => {
                        let _ = write!(
                            out,
                            "fps: {:.1} average while drawing, {low:.1} 1% low, {min:.1} lowest; {:.1} over all of the time",
                            f.average, f.overall
                        );
                    }
                    _ if f.while_drawing => {
                        let _ = write!(out, "fps: never drew frame after frame; {:.1} over all of the time", f.overall);
                    }
                    (Some(low), Some(min)) => {
                        let _ = write!(out, "fps: {:.1} average{how}, {low:.1} 1% low, {min:.1} lowest", f.average);
                    }
                    _ => {
                        let _ = write!(out, "fps (drawn on demand): {:.1} average{how} while new frames came, {:.1} highest", f.average, f.max);
                    }
                }
                if f.while_drawing {
                    let _ = write!(out, ", resting {:.0}% of it", f.still_percent);
                } else if f.still_percent > 0.0 {
                    let _ = write!(out, ", no new frame {:.0}% of the time", f.still_percent);
                }
                if let Some(ms) = f.slowest_frame_ms {
                    let _ = write!(out, ", slowest frame seen {ms:.1} ms");
                }
                out.push('\n');
            }
            None => out.push_str("fps: not available (needs homebrew with libkickstand's telemetry, or SaltyNX with its NX-FPS plugin)\n"),
        }
        if let Some(m) = self.app_memory_mib {
            let _ = writeln!(out, "application memory (kernel's count): {:.0} MiB (max {:.0})", m.average, m.max);
        }
        match &self.heap {
            Some(h) => {
                let _ = write!(out, "heap: {:.1} to {:.1} MiB, peak {:.1} of {:.0}", h.start_mib, h.end_mib, h.peak_mib, h.total_mib);
                if let Some(g) = h.growth_mib_per_minute {
                    let _ = write!(out, ", trend {g:+.2} MiB a minute");
                }
                out.push('\n');
            }
            None => out.push_str("heap: not available (needs homebrew with libkickstand's telemetry, or that publishes a HEAP block)\n"),
        }
        for w in &self.warnings {
            let _ = writeln!(out, "warning: {w}");
        }
        out
    }
}

fn fps(samples: &[TelemetrySample], drawing: Drawing) -> Option<Fps> {
    // Rates, and for how long each held.
    let mut rates: Vec<(f64, f64)> = samples
        .windows(2)
        .filter_map(|w| Some((counted_fps(&w[0], &w[1])?, w[1].at_ms.checked_sub(w[0].at_ms)? as f64)))
        .collect();
    let counted = !rates.is_empty();
    if !counted {
        rates = samples.iter().filter_map(reported_fps).map(|rate| (rate, 1.0)).collect();
    }
    if rates.is_empty() {
        return None;
    }
    let time = |rates: &[(f64, f64)]| rates.iter().map(|r| r.1).sum::<f64>();
    let all = time(&rates);
    let overall = rates.iter().map(|r| r.0 * r.1).sum::<f64>() / all;
    let mut still_percent = 100.0 * rates.iter().filter(|r| r.0 == 0.0).map(|r| r.1).sum::<f64>() / all;
    let drawn: Vec<(u64, f64)> = samples.windows(2).filter_map(|w| timed(&w[0], &w[1])).collect();
    let while_drawing = !drawn.is_empty();
    if while_drawing {
        // A frame counts in the interval it ends in, so the sum can be a little more than the whole.
        still_percent = (100.0 * (1.0 - drawn.iter().map(|d| d.1).sum::<f64>() / all)).max(0.0);
        rates = drawn.iter().filter(|d| d.0 > 0 && d.1 > 0.0).map(|&(n, ms)| (n as f64 * 1000.0 / ms, ms)).collect();
    } else if drawing == Drawing::OnDemand {
        rates.retain(|r| r.0 > 0.0);
    }
    rates.sort_by(|a, b| a.0.total_cmp(&b.0));
    let slowest = &rates[..rates.len().div_ceil(100)];
    let low = ((while_drawing || drawing == Drawing::Always) && !rates.is_empty()).then(|| slowest.iter().map(|r| r.0).sum::<f64>() / slowest.len() as f64);
    Some(Fps {
        average: if rates.is_empty() { 0.0 } else { rates.iter().map(|r| r.0 * r.1).sum::<f64>() / time(&rates) },
        while_drawing,
        overall,
        counted,
        max: rates.last().map_or(0.0, |r| r.0),
        min: low.and(rates.first()).map(|r| r.0),
        low_1_percent: low,
        still_percent,
        slowest_frame_ms: samples.iter().filter_map(|s| s.frames).map(|f| f.slowest_us).max().filter(|&us| us > 0).map(|us| f64::from(us) / 1000.0),
    })
}

fn heap(samples: &[TelemetrySample]) -> Option<Heap> {
    let points: Vec<(f64, f64)> =
        samples.iter().filter_map(|s| Some((s.at_ms as f64 / 60_000.0, s.heap?.used as f64 / MIB))).collect();
    let (first, last) = (points.first()?, points.last()?);
    let n = points.len() as f64;
    let (mean_t, mean_h) = (points.iter().map(|p| p.0).sum::<f64>() / n, points.iter().map(|p| p.1).sum::<f64>() / n);
    let spread: f64 = points.iter().map(|p| (p.0 - mean_t).powi(2)).sum();
    let slope = points.iter().map(|p| (p.0 - mean_t) * (p.1 - mean_h)).sum::<f64>() / spread;
    Some(Heap {
        start_mib: first.1,
        end_mib: last.1,
        peak_mib: points.iter().map(|p| p.1).fold(0.0, f64::max),
        total_mib: samples.iter().rev().find_map(|s| s.heap)?.total as f64 / MIB,
        growth_mib_per_minute: (last.0 - first.0 >= 0.5).then_some(slope),
    })
}

const COLUMNS: &str = "seconds,power_mw,current_ma,avg_current_ma,voltage_mv,battery_percent,remaining_mah,charger,\
core0_percent,core1_percent,core2_percent,core3_percent,cpu_mhz,gpu_mhz,memory_mhz,soc_c,pcb_c,\
fps,fps_drawing,fps_reported,slowest_frame_ms,heap_used_bytes,heap_total_bytes,app_used_bytes,app_total_bytes,app_pid";

/// One line per sample; what wasn't read is empty. `power_mw` is what the battery gives, so it's negative
/// while charging.
fn to_csv(samples: &[TelemetrySample]) -> String {
    fn cell(v: Option<f64>, digits: usize) -> String {
        v.map_or_else(String::new, |v| format!("{v:.digits$}"))
    }
    fn whole(v: Option<u64>) -> String {
        v.map_or_else(String::new, |v| v.to_string())
    }
    let mut out = format!("{COLUMNS}\n");
    for (i, s) in samples.iter().enumerate() {
        let b = s.battery;
        let mut row = vec![
            cell(Some(s.at_ms.saturating_sub(samples[0].at_ms) as f64 / 1000.0), 3),
            cell(power_mw(s).map(|p| -p), 1),
            cell(b.map(|b| f64::from(b.current_ua) / 1000.0), 2),
            cell(b.map(|b| f64::from(b.avg_current_ua) / 1000.0), 2),
            cell(b.map(|b| f64::from(b.voltage_uv) / 1000.0), 1),
            cell(b.map(|b| f64::from(b.charge_256ths) / 256.0), 2),
            cell(b.map(|b| f64::from(b.remaining_uah) / 1000.0), 1),
            whole(s.charger.map(u64::from)),
        ];
        row.extend(s.cores.iter().map(|c| cell(c.map(|c| f64::from(c) / 10.0), 1)));
        row.extend(s.clocks_khz.iter().map(|c| cell(c.map(|c| f64::from(c) / 1000.0), 1)));
        row.extend([
            cell(s.soc_mc.map(|t| f64::from(t) / 1000.0), 1),
            cell(s.pcb_mc.map(|t| f64::from(t) / 1000.0), 1),
            cell(i.checked_sub(1).and_then(|p| counted_fps(&samples[p], s)), 2),
            cell(i.checked_sub(1).and_then(|p| timed(&samples[p], s)).filter(|t| t.1 > 0.0).map(|(n, ms)| n as f64 * 1000.0 / ms), 2),
            cell(reported_fps(s), 2),
            cell(s.frames.filter(|f| f.slowest_us > 0).map(|f| f64::from(f.slowest_us) / 1000.0), 2),
            whole(s.heap.map(|h| h.used)),
            whole(s.heap.map(|h| h.total)),
            whole(s.app.map(|a| a.used)),
            whole(s.app.map(|a| a.total)),
            whole(s.app.map(|a| a.pid)),
        ]);
        out.push_str(&row.join(","));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{AppMemory, BatterySample, FrameSample, HeapSample, TimedFrames};

    /// `n` samples a second apart: 1 A at 4 V, 60 fps, a heap growing by 1 MiB a second.
    fn recording(n: u64) -> Vec<TelemetrySample> {
        (0..n)
            .map(|i| TelemetrySample {
                at_ms: 5_000 + i * 1000,
                cores: [Some(500), Some(1000), Some(0), None],
                battery: Some(BatterySample { current_ua: -1_000_000, voltage_uv: 4_000_000, ..Default::default() }),
                charger: Some(false),
                app: Some(AppMemory { pid: 1, ..Default::default() }),
                frames: Some(FrameSample { fps: 60, fps_avg_centi: 6000, frame_number: 100 + i * 60, slowest_us: 16_667, timed: None }),
                heap: Some(HeapSample { used: (10 + i) << 20, total: 100 << 20 }),
                ..Default::default()
            })
            .collect()
    }

    fn summary(samples: &[TelemetrySample]) -> Summary {
        Summary::new(samples, Vec::new(), false, Drawing::Always)
    }

    #[test]
    fn power_and_energy() {
        let s = summary(&recording(3601));
        assert_eq!(s.power_mw.unwrap().average, 4000.0);
        assert!((s.energy_mwh.unwrap() - 4000.0).abs() < 1e-6);
        assert_eq!(s.cores[1].unwrap().average, 100.0);
        assert!(s.cores[3].is_none());
        assert_eq!(s.warnings, Vec::<String>::new());
    }

    #[test]
    fn no_power_figure_with_a_charger() {
        let mut r = recording(10);
        r[4].charger = Some(true);
        let s = summary(&r);
        assert!(s.power_mw.is_none() && s.energy_mwh.is_none());
        assert!(s.warnings[0].contains("charger"));
    }

    #[test]
    fn a_hitch_shows_in_the_lows() {
        let mut r = recording(100);
        // 30 frames went missing in one second; the block's own average doesn't say.
        r[50..].iter_mut().for_each(|s| s.frames.as_mut().unwrap().frame_number -= 30);
        let f = summary(&r).fps.unwrap();
        assert!(f.counted);
        assert_eq!((f.min, f.low_1_percent, f.max), (Some(30.0), Some(30.0), 60.0));
        assert!((f.average - (60.0 * 98.0 + 30.0) / 99.0).abs() < 1e-9);
    }

    #[test]
    fn frozen_game_is_0_fps_and_no_counter_falls_back() {
        let mut r = recording(10);
        r.iter_mut().for_each(|s| s.frames.as_mut().unwrap().frame_number = 500);
        let frozen = summary(&r);
        assert!(frozen.warnings.iter().any(|w| w.contains("on demand")));
        assert_eq!(frozen.fps.map(|f| (f.average, f.still_percent)), Some((0.0, 100.0)));
        r.iter_mut().for_each(|s| s.frames.as_mut().unwrap().frame_number = 0);
        let f = summary(&r).fps.unwrap();
        assert!(!f.counted);
        assert_eq!(f.average, 60.0);
    }

    #[test]
    fn drawing_on_demand_leaves_still_time_out() {
        // 4 intervals at 60 fps, one at 20, and 5 with nothing to draw.
        let mut r = recording(11);
        let numbers = [100, 160, 220, 280, 340, 360, 360, 360, 360, 360, 360];
        r.iter_mut().zip(numbers).for_each(|(s, n)| s.frames.as_mut().unwrap().frame_number = n);
        let s = Summary::new(&r, Vec::new(), false, Drawing::OnDemand);
        assert!(!s.warnings.iter().any(|w| w.contains("on demand")));
        let f = s.fps.clone().unwrap();
        assert_eq!((f.average, f.max, f.still_percent), (52.0, 60.0, 50.0));
        assert_eq!((f.min, f.low_1_percent), (None, None));
        assert!(s.text().contains("fps (drawn on demand): 52.0 average while new frames came, 60.0 highest, no new frame 50% of the time"), "{}", s.text());

        r.iter_mut().for_each(|s| s.frames.as_mut().unwrap().frame_number = 360);
        let f = Summary::new(&r, Vec::new(), false, Drawing::OnDemand).fps.unwrap();
        assert_eq!((f.average, f.max, f.still_percent), (0.0, 0.0, 100.0));
    }

    #[test]
    fn libkickstand_tells_rests_from_slow_frames() {
        // A second at 60 fps, one of half drawing and half rest, one at 30 fps, one of rest with 9 lone frames.
        let mut r = recording(5);
        let counts = [(0, 0, 0), (60, 60, 1_000_000), (91, 90, 1_500_000), (121, 120, 2_500_000), (130, 120, 2_500_000)];
        r.iter_mut().zip(counts).for_each(|(s, (n, frames, us))| {
            s.frames = Some(FrameSample { fps: 254, fps_avg_centi: 25_400, frame_number: n, slowest_us: 40_000, timed: Some(TimedFrames { frames, us }) });
        });
        let s = summary(&r);
        let f = s.fps.clone().unwrap();
        assert_eq!((f.average, f.min, f.max), (48.0, Some(30.0), 60.0));
        assert_eq!((f.overall, f.still_percent, f.slowest_frame_ms), (32.5, 37.5, Some(40.0)));
        assert!(!s.warnings.iter().any(|w| w.contains("on demand")));
        assert!(s.text().contains("fps: 48.0 average while drawing, 30.0 1% low, 30.0 lowest; 32.5 over all of the time, resting 38% of it"), "{}", s.text());
        assert!(!live_line(&r[0], None).contains("fps"));

        r.iter_mut().for_each(|s| s.frames.as_mut().unwrap().timed = Some(TimedFrames::default()));
        assert!(summary(&r).text().contains("never drew frame after frame"));
    }

    #[test]
    fn another_application_starts_the_count_over() {
        let mut r = recording(10);
        r[5..].iter_mut().for_each(|s| {
            s.app.as_mut().unwrap().pid = 2;
            s.frames.as_mut().unwrap().frame_number += 100_000;
        });
        let s = summary(&r);
        assert_eq!(s.fps.unwrap().average, 60.0);
        assert!(s.warnings.iter().any(|w| w.contains("changed")));
    }

    #[test]
    fn heap_trend() {
        let h = summary(&recording(61)).heap.unwrap();
        assert_eq!((h.start_mib, h.end_mib, h.peak_mib), (10.0, 70.0, 70.0));
        assert!((h.growth_mib_per_minute.unwrap() - 60.0).abs() < 1e-6);
        assert!(summary(&recording(10)).heap.unwrap().growth_mib_per_minute.is_none());
    }

    #[test]
    fn csv_rows_match_the_header() {
        let mut r = recording(3);
        r.push(TelemetrySample { at_ms: 9_000, ..Default::default() });
        let csv = to_csv(&r);
        let columns = COLUMNS.split(',').count();
        assert!(csv.lines().all(|l| l.split(',').count() == columns), "{csv}");
        assert_eq!(csv.lines().count(), 5);
        assert!(csv.lines().nth(2).unwrap().starts_with("1.000,4000.0,-1000.00,"));
    }

    #[test]
    fn plans() {
        assert_eq!(plan(60.0, None).unwrap(), (1000, 60));
        assert_eq!(plan(7200.0, None).unwrap(), (2000, 3600));
        assert_eq!(plan(1.0, Some(250)).unwrap(), (250, 4));
        assert!(plan(7200.0, Some(1000)).is_err());
        assert!(plan(60.0, Some(10)).is_err());
        assert!(plan(0.0, None).is_err() && plan(f64::NAN, None).is_err());
    }
}
