// SPDX-License-Identifier: GPL-3.0-only
//! Tells Kickstand's telemetry how the app runs, as `telemetry.c` does for libnx apps (which has the layout and
//! says how it's read). Call [`frame`] after presenting, and [`idle`] each time round the loop while there is
//! nothing to draw; both from the thread that presents. nx has no count of the heap in use, so an app that
//! keeps one gives it to [`heap`].

use alloc::format;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use nx::fs::{self, FileOpenOption};
use nx::svc;

const NOTE: &str = "sdmc:/kickstand/telemetry";
const MAGIC: u32 = u32::from_le_bytes(*b"KSTL");
const VERSION: u32 = 1;
const TIMES: usize = 512;
/// A shorter rest is part of the frame: a game that is done early waits too.
const LEAST_REST_MS: u64 = 50;

#[repr(C, align(0x1000))]
struct Page {
    magic: AtomicU32,
    version: AtomicU32,
    address: AtomicU64,
    changes: AtomicU32,
    reserved: u32,
    frames: AtomicU64,
    timed_frames: AtomicU64,
    timed_ticks: AtomicU64,
    heap_used: AtomicU64,
    heap_total: AtomicU64,
    times: [AtomicU32; TIMES],
}
const _: () = assert!(core::mem::offset_of!(Page, frames) == 24 && core::mem::offset_of!(Page, times) == 64 && size_of::<Page>() == 0x1000);

/// Writable data, which the kernel maps to the sysmodule (it does no read-only data or heap).
struct Shared(UnsafeCell<Page>);
// SAFETY: every field is atomic.
unsafe impl Sync for Shared {}
static SHARED: Shared = Shared(UnsafeCell::new(Page {
    magic: AtomicU32::new(0),
    version: AtomicU32::new(VERSION),
    address: AtomicU64::new(0),
    changes: AtomicU32::new(0),
    reserved: 0,
    frames: AtomicU64::new(0),
    timed_frames: AtomicU64::new(0),
    timed_ticks: AtomicU64::new(0),
    heap_used: AtomicU64::new(0),
    heap_total: AtomicU64::new(0),
    times: [const { AtomicU32::new(0) }; TIMES],
}));

static LAST_FRAME: AtomicU64 = AtomicU64::new(0);
static REST_BEGAN: AtomicU64 = AtomicU64::new(0);
static REST_SEEN: AtomicU64 = AtomicU64::new(0);

/// The page, announced on the SD card the first time.
fn page() -> &'static Page {
    // SAFETY: only shared references are ever made.
    let page = unsafe { &*SHARED.0.get() };
    if page.magic.load(Ordering::Relaxed) != MAGIC {
        let address = &raw const *page as u64;
        page.address.store(address, Ordering::Relaxed);
        page.magic.store(MAGIC, Ordering::Release);
        if let Ok(pid) = svc::get_process_id(svc::CURRENT_PROCESS_PSEUDO_HANDLE) {
            crate::sd_card();
            let _ = fs::remove_file(NOTE);
            // Fails without Kickstand's folder, and then nobody reads the page.
            if let Ok(mut file) = fs::open_file(NOTE, FileOpenOption::Create() | FileOpenOption::Write() | FileOpenOption::Append()) {
                let _ = file.write_array::<u8, true>(format!("{pid:x} {address:x}\n").as_bytes());
            }
        }
    }
    page
}

fn change(page: &Page, f: impl FnOnce()) {
    page.changes.fetch_add(1, Ordering::Relaxed);
    fence(Ordering::Release);
    f();
    page.changes.fetch_add(1, Ordering::Release);
}

/// A frame was presented.
pub fn frame() {
    let page = page();
    let now = nx::arm::get_system_tick();
    let last = LAST_FRAME.swap(now, Ordering::Relaxed);
    let (began, seen) = (REST_BEGAN.swap(0, Ordering::Relaxed), REST_SEEN.load(Ordering::Relaxed));
    let rested = began != 0 && seen - began >= nx::arm::get_system_tick_frequency() * LEAST_REST_MS / 1000;
    let took = if last == 0 { 0 } else { now - if rested { seen } else { last } };
    change(page, || {
        let number = page.frames.fetch_add(1, Ordering::Relaxed);
        page.times[number as usize % TIMES].store(took.min(u64::from(u32::MAX)) as u32, Ordering::Relaxed);
        if last != 0 && !rested {
            page.timed_frames.fetch_add(1, Ordering::Relaxed);
            page.timed_ticks.fetch_add(took, Ordering::Relaxed);
        }
    });
}

/// There is nothing to draw now: the rest until the next frame isn't a slow frame.
pub fn idle() {
    page();
    let now = nx::arm::get_system_tick();
    if REST_BEGAN.load(Ordering::Relaxed) == 0 {
        REST_BEGAN.store(now, Ordering::Relaxed);
    }
    REST_SEEN.store(now, Ordering::Relaxed);
}

/// Bytes of the heap in use, and in all.
pub fn heap(used: u64, total: u64) {
    let page = page();
    change(page, || {
        page.heap_used.store(used, Ordering::Relaxed);
        page.heap_total.store(total, Ordering::Relaxed);
    });
}
