// SPDX-License-Identifier: GPL-3.0-only
//! Telemetry recording ([`proto::Request::TelemetryStart`]): battery current and voltage, CPU load, clocks,
//! temperatures, and the running application's memory, frame rate and heap, sampled on a thread of its own
//! into memory. Nothing goes over the network while it runs, nor is written to the SD card, since either would
//! show up in the power being measured (a small file is read every 5 s, at most). It never debugs or pauses the application.
//!
//! The kernel tells a core's idle time only to a thread running on that core (Mesosphere `kern_svc_info.cpp`,
//! `InfoType_IdleTickCount`), so for each sample the thread visits all four, at a priority above the
//! application's threads, for a few microseconds each.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use nx::result::{Result, ResultCode};
use nx::svc::{self, InfoId};
use proto::telemetry::{MAX_INTERVAL_MS, MAX_PAGE, MAX_SAMPLES, MIN_INTERVAL_MS};
use proto::{AppMemory, BatterySample, ErrorKind, FrameSample, HeapSample, Response, TelemetryPage, TelemetrySample, TimedFrames};
use services::pm::Watcher;
use services::published;
use services::salty::SharedPage;
use services::sensors::{self, Charger, Clock, FuelGauge, Thermometer};

use crate::{log, uptime_ms};

/// Above applications' threads (44 and up as a rule), so a busy core doesn't keep the sampler waiting.
const PRIORITY: i32 = 28;
/// The system core, where the rest of the daemon runs.
const HOME_CORE: i32 = 3;
/// How often to look for SaltyNX's page while it isn't there. Its port takes one client at a time, and
/// games use it as they start.
const SALTY_RETRY_MS: u64 = 5_000;
/// Where homebrew with libkickstand's telemetry says where its numbers are, and how often to look while the
/// running application isn't one.
const NOTE: &str = "/kickstand/telemetry";
const NOTE_RETRY_MS: u64 = 5_000;
/// Longest the thread sleeps before checking whether the recording was stopped or replaced.
const NAP_MS: u64 = 500;

static STARTED: AtomicBool = AtomicBool::new(false);
/// Counts recordings; the thread sleeps on it between them.
static GENERATION: AtomicU32 = AtomicU32::new(0);
static STATE: nx::sync::Mutex<State> = nx::sync::Mutex::new(State {
    running: false,
    interval_ms: 0,
    max_samples: 0,
    problems: Vec::new(),
    samples: Vec::new(),
});

struct State {
    running: bool,
    interval_ms: u32,
    max_samples: u32,
    problems: Vec<String>,
    samples: Vec<TelemetrySample>,
}

impl State {
    fn page(&self, samples: Vec<TelemetrySample>) -> Response {
        Response::Telemetry(TelemetryPage {
            running: self.running,
            interval_ms: self.interval_ms,
            total: self.samples.len() as u32,
            max_samples: self.max_samples,
            problems: self.problems.clone(),
            samples,
        })
    }
}

/// Starts the sampler thread (once; sysmodule only). It sleeps until a recording starts.
pub fn start_worker() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = nx::thread::Builder::new()
        .name("telemetry")
        .stack_size(0x8000)
        .priority(nx::thread::ThreadPriority::Set(PRIORITY))
        .spawn(worker);
    if let Err(rc) = spawned {
        STARTED.store(false, Ordering::Release);
        log!("no telemetry thread: {rc}");
    }
}

pub fn start(interval_ms: u32, max_samples: u32) -> Response {
    if !STARTED.load(Ordering::Acquire) {
        return Response::error(ErrorKind::Unsupported, "telemetry needs Kickstand's sysmodule (the NRO doesn't record it)");
    }
    let mut state = STATE.lock();
    state.running = false;
    state.samples = Vec::new();
    state.problems = Vec::new();
    state.interval_ms = interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
    state.max_samples = max_samples.clamp(1, MAX_SAMPLES);
    // All of it now, so the recording can't run out of memory part way.
    let wanted = state.max_samples as usize;
    if state.samples.try_reserve_exact(wanted).is_err() {
        return Response::error(ErrorKind::System, "not enough memory on the console for that many samples: record fewer");
    }
    state.running = true;
    GENERATION.fetch_add(1, Ordering::SeqCst);
    // SAFETY: GENERATION is a static u32.
    let _ = unsafe { svc::signal_to_address((&raw const GENERATION).cast(), svc::SignalType::Signal, 0, 1) };
    state.page(Vec::new())
}

pub fn read(from: u32) -> Response {
    let state = STATE.lock();
    let samples = state.samples.iter().skip(from as usize).take(MAX_PAGE).copied().collect();
    state.page(samples)
}

pub fn stop() -> Response {
    let mut state = STATE.lock();
    state.running = false;
    state.page(Vec::new())
}

/// Whether recording `generation` is still the one running; its interval if so.
fn current(generation: u32) -> Option<u64> {
    let state = STATE.lock();
    (state.running && GENERATION.load(Ordering::SeqCst) == generation).then_some(u64::from(state.interval_ms))
}

fn worker() {
    let mut done = 0;
    let mut page = None;
    loop {
        let generation = GENERATION.load(Ordering::SeqCst);
        if generation == done {
            // SAFETY: GENERATION is a static u32. Returns at once if it has changed.
            let _ = unsafe { svc::wait_for_address((&raw const GENERATION).cast(), svc::ArbitrationType::WaitIfEqual, done, -1) };
            continue;
        }
        record(generation, &mut page);
        done = generation;
    }
}

fn record(generation: u32, page: &mut Option<SharedPage>) {
    // Opened for the recording only: system services allow few sessions.
    let mut sources = Sources::open(page);
    let mut before = core_times();
    let mut next = uptime_ms();
    while let Some(interval) = current(generation) {
        next += interval;
        loop {
            let now = uptime_ms();
            if now >= next {
                // Late (the console slept): carry on from now instead of catching up.
                next = next.max(now.saturating_sub(interval));
                break;
            }
            let _ = svc::sleep_thread(((next - now).min(NAP_MS) * 1_000_000) as i64);
            if current(generation).is_none() {
                return;
            }
        }
        // Requests keep the console awake for a while; a long recording gets none.
        crate::awake::extend(2 * u64::from(MAX_INTERVAL_MS));
        let after = core_times();
        let mut sample = sources.sample();
        sample.cores = core::array::from_fn(|core| busy(before[core]?, after[core]?));
        before = after;

        let mut state = STATE.lock();
        if !state.running || GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        state.samples.push(sample);
        if state.problems.len() != sources.problems.len() {
            state.problems = sources.problems.iter().map(|(what, rc)| format!("{what}: {rc}")).collect();
        }
        if state.samples.len() >= state.max_samples as usize {
            state.running = false;
        }
    }
}

/// (system ticks, idle ticks) of every core, `None` for one this process may not run on.
fn core_times() -> [Option<(u64, u64)>; 4] {
    let pin = |core: i32| svc::set_thread_core_mask(svc::CURRENT_THREAD_PSEUDO_HANDLE, core, 1 << core);
    let times = core::array::from_fn(|core| {
        pin(core as i32).ok()?;
        let idle = svc::get_info(InfoId::IdleTickCount, 0, u64::MAX).ok()?;
        Some((svc::get_system_tick(), idle))
    });
    let _ = pin(HOME_CORE);
    times
}

/// Thousandths of the time between two readings of a core that it wasn't idle.
fn busy(before: (u64, u64), after: (u64, u64)) -> Option<u16> {
    let elapsed = after.0.checked_sub(before.0).filter(|&t| t > 0)?;
    let idle = after.1.checked_sub(before.1)?.min(elapsed);
    Some(((elapsed - idle) * 1000 / elapsed) as u16)
}

fn ticks_to_us(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000 / u128::from(nx::arm::get_system_tick_frequency())) as u64
}

struct Sources<'a> {
    gauge: Option<FuelGauge>,
    charger: Option<Charger>,
    soc: Option<Thermometer>,
    pcb: Option<Thermometer>,
    clocks: [Option<Clock>; 3],
    apps: Option<Watcher>,
    page: &'a mut Option<SharedPage>,
    salty_tried_ms: Option<u64>,
    /// The application that publishes its own numbers: its pid, the page's address and its last frame count.
    publisher: Option<(u64, usize, Option<u64>)>,
    note_read_ms: Option<u64>,
    /// The first failure of each source.
    problems: Vec<(&'static str, ResultCode)>,
}

/// `result`'s value; a failure is noted in `problems`, once per `what`.
fn noted<T>(problems: &mut Vec<(&'static str, ResultCode)>, what: &'static str, result: Result<T>) -> Option<T> {
    result
        .inspect_err(|&rc| {
            if !problems.iter().any(|(w, _)| *w == what) {
                problems.push((what, rc));
            }
        })
        .ok()
}

const BATTERY: &str = "battery fuel gauge (i2c)";
const CHARGER: &str = "charger (psm)";
const TEMPERATURE: &str = "temperatures (ts)";
const CLOCK: &str = "clocks (clkrst)";
const APPLICATION: &str = "application memory (pm:dmnt)";
const SALTY: &str = "frame rate and heap (the application has no libkickstand telemetry, and SaltyNX is not running or busy)";

impl<'a> Sources<'a> {
    fn open(page: &'a mut Option<SharedPage>) -> Self {
        let mut problems = Vec::new();
        let p = &mut problems;
        Sources {
            gauge: noted(p, BATTERY, FuelGauge::open()),
            charger: noted(p, CHARGER, Charger::open()),
            soc: noted(p, TEMPERATURE, Thermometer::open(sensors::SENSOR_SOC)),
            pcb: noted(p, TEMPERATURE, Thermometer::open(sensors::SENSOR_PCB)),
            clocks: sensors::CLOCKS.map(|module| noted(p, CLOCK, Clock::open(module))),
            apps: noted(p, APPLICATION, Watcher::open()),
            page,
            salty_tried_ms: None,
            publisher: None,
            note_read_ms: None,
            problems,
        }
    }

    /// What the application `pid` says about itself through libkickstand.
    fn own_numbers(&mut self, pid: u64, now: u64) -> Option<(FrameSample, Option<HeapSample>)> {
        if self.publisher.is_none_or(|(of, ..)| of != pid) {
            self.publisher = None;
            if self.note_read_ms.is_some_and(|at| now < at + NOTE_RETRY_MS) {
                return None;
            }
            self.note_read_ms = Some(now);
            let (note, _) = crate::sd::read(NOTE, 0, 64).ok()?;
            let (of, address) = published::parse_note(core::str::from_utf8(&note).ok()?)?;
            // Of an application that has exited.
            if of != pid {
                return None;
            }
            self.publisher = Some((pid, address, None));
        }
        let (_, address, since) = self.publisher?;
        let read = self.apps.as_ref()?.with_process(pid, |process| published::read(process, address, since));
        let Ok(Some(own)) = read else {
            // Another NRO in the same process, as a rule: it may have left a note of its own.
            self.publisher = None;
            return None;
        };
        self.publisher = Some((pid, address, Some(own.frames)));
        let frames = FrameSample {
            fps: 254,
            fps_avg_centi: 25_400,
            frame_number: own.frames,
            slowest_us: ticks_to_us(u64::from(own.slowest_ticks)) as u32,
            timed: Some(TimedFrames { frames: own.timed_frames, us: ticks_to_us(own.timed_ticks) }),
        };
        Some((frames, own.heap.map(|(used, total)| HeapSample { used, total })))
    }

    /// Everything but the cores.
    fn sample(&mut self) -> TelemetrySample {
        let p = &mut self.problems;
        let now = uptime_ms();
        let battery = self.gauge.as_ref().and_then(|g| noted(p, BATTERY, g.read())).map(|b| BatterySample {
            current_ua: b.current_ua,
            avg_current_ua: b.avg_current_ua,
            voltage_uv: b.voltage_uv,
            charge_256ths: b.charge_256ths,
            remaining_uah: b.remaining_uah,
        });
        let charger = self.charger.as_ref().and_then(|c| noted(p, CHARGER, c.connected()));
        let soc_mc = self.soc.as_ref().and_then(|t| noted(p, TEMPERATURE, t.read()));
        let pcb_mc = self.pcb.as_ref().and_then(|t| noted(p, TEMPERATURE, t.read()));
        let clocks_khz = core::array::from_fn(|i| self.clocks[i].as_ref().and_then(|c| noted(p, CLOCK, c.khz())));

        let pid = self.apps.as_ref().and_then(Watcher::application_pid);
        let app = pid.zip(self.apps.as_ref()).and_then(|(pid, apps)| {
            let (used, total) = noted(p, APPLICATION, apps.memory(pid))?;
            Some(AppMemory { pid, used, total })
        });
        let own = pid.and_then(|pid| self.own_numbers(pid, now));
        let p = &mut self.problems;
        if own.is_some() {
            p.retain(|(what, _)| *what != SALTY);
        }
        // The page can hold a block of an application that has just exited, so only with one running.
        let mut published = None;
        if pid.is_some() && own.is_none() {
            if self.page.is_none() && self.salty_tried_ms.is_none_or(|at| now >= at + SALTY_RETRY_MS) {
                self.salty_tried_ms = Some(now);
                match SharedPage::open() {
                    Ok(page) => {
                        *self.page = Some(page);
                        // It was only busy before.
                        p.retain(|(what, _)| *what != SALTY);
                    }
                    Err(rc) => {
                        noted::<()>(p, SALTY, Err(rc));
                    }
                }
            }
            published = self.page.as_ref().and_then(SharedPage::read);
        }
        let (frames, heap) = own.unzip();
        TelemetrySample {
            at_ms: now,
            cores: [None; 4],
            battery,
            charger,
            soc_mc,
            pcb_mc,
            clocks_khz,
            app,
            frames: frames.or_else(|| published.as_ref().map(|b| FrameSample {
                fps: b.frames.fps,
                fps_avg_centi: (b.frames.fps_avg * 100.0) as u32,
                frame_number: b.frames.frame_number,
                slowest_us: ticks_to_us(u64::from(b.frames.slowest_ticks)) as u32,
                timed: None,
            })),
            heap: heap.flatten().or_else(|| published.and_then(|b| b.heap).map(|(used, total)| HeapSample { used, total })),
        }
    }
}
