// SPDX-License-Identifier: GPL-3.0-only
//! What a homebrew linked with libkickstand's telemetry (`libkickstand/telemetry.c`, which has the layout) says
//! about itself: a page of its own memory, mapped here for the moment of reading. The application isn't
//! stopped, and does nothing for it.

use core::sync::atomic::{Ordering, fence};

use nx::result::{Result, ResultCode};
use nx::svc::{self, Handle};
use nx::vmem;

const PAGE_SIZE: usize = 0x1000;
const MAGIC: u32 = u32::from_le_bytes(*b"KSTL");
const VERSION: u32 = 1;
const ADDRESS: usize = 8;
const CHANGES: usize = 16;
const FRAMES: usize = 24;
const TIMED_FRAMES: usize = 32;
const TIMED_TICKS: usize = 40;
const HEAP_USED: usize = 48;
const HEAP_TOTAL: usize = 56;
const TIMES: usize = 64;
const TIMES_KEPT: u64 = 512;
/// The application writes for well under a microsecond at a time.
const TRIES: usize = 5;

#[derive(Clone, Copy)]
pub struct Published {
    pub frames: u64,
    /// Frames that followed another without a rest between, and the system ticks they took.
    pub timed_frames: u64,
    pub timed_ticks: u64,
    /// The longest of the frames since the one asked about, in system ticks.
    pub slowest_ticks: u32,
    /// Bytes allocated, and in all.
    pub heap: Option<(u64, u64)>,
}

/// The note an application leaves on the SD card: its process id and its page's address.
pub fn parse_note(note: &str) -> Option<(u64, usize)> {
    let mut words = note.split_ascii_whitespace();
    let pid = u64::from_str_radix(words.next()?, 16).ok()?;
    let address = usize::from_str_radix(words.next()?, 16).ok()?;
    (address != 0 && address.is_multiple_of(PAGE_SIZE)).then_some((pid, address))
}

/// The page at `address` of `process`; `None` if it's another thing (the application was replaced by the next
/// NRO in the same process), an error if nothing can be mapped there. `since` is the frame count of the
/// last reading, for the slowest frame.
pub fn read(process: Handle, address: usize, since: Option<u64>) -> Result<Option<Published>> {
    let to = vmem::allocate(PAGE_SIZE)?;
    let code = |rc: ResultCode| if rc.is_success() { Ok(()) } else { Err(rc) };
    // SAFETY: a free range of our address space; the kernel checks the other side.
    code(unsafe { svc::asm::map_process_memory(to, process, address, PAGE_SIZE) })?;
    let published = Page(to).published(address, since);
    // Fails if the application gave the page up meanwhile. It then stays mapped here, and the next reading
    // takes another free range.
    // SAFETY: what was mapped above, and nothing refers to it any more.
    let _ = unsafe { svc::asm::unmap_process_memory(to, process, address, PAGE_SIZE) };
    Ok(published)
}

/// A mapped page.
struct Page(*const u8);

impl Page {
    fn u32(&self, at: usize) -> u32 {
        // SAFETY: inside the page, and aligned.
        unsafe { self.0.add(at).cast::<u32>().read_volatile() }
    }

    fn u64(&self, at: usize) -> u64 {
        // SAFETY: as above.
        unsafe { self.0.add(at).cast::<u64>().read_volatile() }
    }

    fn published(&self, address: usize, since: Option<u64>) -> Option<Published> {
        if self.u32(0) != MAGIC || self.u32(4) != VERSION || self.u64(ADDRESS) != address as u64 {
            return None;
        }
        for _ in 0..TRIES {
            let changes = self.u32(CHANGES);
            fence(Ordering::Acquire);
            let frames = self.u64(FRAMES);
            // More than are kept, or a count that started over: those that are there.
            let first = match since {
                Some(since) if since <= frames => since,
                Some(_) => 0,
                None => frames,
            }
            .max(frames.saturating_sub(TIMES_KEPT));
            let heap = (self.u64(HEAP_USED), self.u64(HEAP_TOTAL));
            let published = Published {
                frames,
                timed_frames: self.u64(TIMED_FRAMES),
                timed_ticks: self.u64(TIMED_TICKS),
                slowest_ticks: (first..frames).map(|n| self.u32(TIMES + 4 * (n % TIMES_KEPT) as usize)).max().unwrap_or(0),
                heap: (heap.1 > 0).then_some(heap),
            };
            fence(Ordering::Acquire);
            if changes.is_multiple_of(2) && self.u32(CHANGES) == changes {
                return Some(published);
            }
            let _ = svc::sleep_thread(20_000);
        }
        None
    }
}
