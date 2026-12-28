// SPDX-License-Identifier: GPL-3.0-only
//! SaltyNX's shared memory page, where its NX-FPS plugin (or homebrew itself) publishes the frame rate, and
//! homebrew may publish its heap use. Command ids from SaltyNX `saltysd_proc/source/service.c`, the block's
//! layout from Status Monitor's `NxFpsSharedBlock` (facts only).

use core::ffi::CStr;

use nx::ipc::client::IClientObject;
use nx::ipc::sf;
use nx::result::Result;
use nx::{service, svc, vmem};

#[nx_derive::ipc_trait]
pub trait SaltyInterface {
    /// Ends the session: the server closes it instead of answering.
    #[ipc_rid(0)]
    fn end_session(&self);
    #[ipc_rid(7)]
    fn get_shared_memory_handle(&self) -> sf::CopyHandle;
}

nx::ipc_client_define_client_default!(SaltyPort);
impl ISaltyInterfaceClient for SaltyPort {}

impl service::INamedPort for SaltyPort {
    fn get_name() -> &'static CStr {
        c"SaltySD"
    }

    fn post_initialize(&mut self) -> Result<()> {
        Ok(())
    }
}

const PAGE_SIZE: usize = 0x1000;
const FPS_MAGIC: u32 = 0x46_5053;
/// The packed NX-FPS block's size, and where in it things are.
const FPS_SIZE: usize = 173;
const FPS_NOW: usize = 4;
const FPS_AVG: usize = 5;
/// How long each of the last 10 frames took, in system ticks.
const FPS_TICKS: usize = 15;
const FPS_FRAME_NUMBER: usize = 165;
/// The heap block follows the NX-FPS block, 4-byte aligned.
const HEAP_OFFSET: usize = (FPS_SIZE + 3) & !3;
const HEAP_SIZE: usize = 24;
const HEAP_MAGIC: u32 = u32::from_le_bytes(*b"HEAP");

pub struct Frames {
    pub fps: u8,
    pub fps_avg: f32,
    pub frame_number: u64,
    /// The longest of the last 10 frames, in system ticks; 0 if they weren't timed one by one.
    pub slowest_ticks: u32,
}

pub struct Published {
    pub frames: Frames,
    /// Bytes allocated, and in all.
    pub heap: Option<(u64, u64)>,
}

/// The page, mapped for the rest of the process's life (SaltyNX makes it once per boot).
pub struct SharedPage(*const u8);

// SAFETY: it's only read, with volatile loads.
unsafe impl Send for SharedPage {}

impl SharedPage {
    /// Fails at once when SaltyNX isn't running or its only session is taken: try again later.
    pub fn open() -> Result<Self> {
        let mut port = service::new_named_port_object::<SaltyPort>()?;
        let shared = port.get_shared_memory_handle();
        // SaltyNX serves one client at a time and doesn't know the usual close message, so end the session
        // its way (which reports the session closed) and only close our handle.
        let _ = port.end_session();
        let session = port.get_info().handle;
        // SAFETY: an empty session, which nothing uses again.
        unsafe { port.set_info(nx::ipc::ObjectInfo::new()) };
        let _ = svc::close_handle(session);

        let shared = shared?.handle;
        let map = || {
            let address = vmem::allocate(PAGE_SIZE)?;
            // The page was made for read-write mappings, and the kernel takes no other.
            let permission = svc::MemoryPermission::Read() | svc::MemoryPermission::Write();
            // SAFETY: a free range of our address space.
            unsafe { svc::map_shared_memory(shared, address, PAGE_SIZE, permission) }.map(|()| address.cast_const())
        };
        map().map(SharedPage).inspect_err(|_| {
            let _ = svc::close_handle(shared);
        })
    }

    /// A copy of `N` bytes at `offset`, which must be inside the page.
    fn bytes<const N: usize>(&self, offset: usize) -> [u8; N] {
        assert!(offset + N <= PAGE_SIZE);
        // SAFETY: inside the mapped page.
        core::array::from_fn(|i| unsafe { self.0.add(offset + i).read_volatile() })
    }

    fn u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.bytes(offset))
    }

    fn u64(&self, offset: usize) -> u64 {
        u64::from_le_bytes(self.bytes(offset))
    }

    /// What the running application publishes, if anything.
    pub fn read(&self) -> Option<Published> {
        let at = (0..=PAGE_SIZE - FPS_SIZE).step_by(4).find(|&at| self.u32(at) == FPS_MAGIC)?;
        let heap_at = at + HEAP_OFFSET;
        let heap = (heap_at + HEAP_SIZE <= PAGE_SIZE
            && self.u32(heap_at) == HEAP_MAGIC
            && self.u32(heap_at + 4) == HEAP_SIZE as u32)
            .then(|| (self.u64(heap_at + 8), self.u64(heap_at + 16)));
        let ticks: [u32; 10] = core::array::from_fn(|i| self.u32(at + FPS_TICKS + 4 * i));
        // Homebrew that only counts frames gives all ten the average, which no measured frames would share.
        let timed = ticks.iter().any(|&t| t != ticks[0]);
        Some(Published {
            frames: Frames {
                fps: self.bytes::<1>(at + FPS_NOW)[0],
                fps_avg: f32::from_le_bytes(self.bytes(at + FPS_AVG)),
                frame_number: self.u64(at + FPS_FRAME_NUMBER),
                slowest_ticks: if timed { ticks.into_iter().max().unwrap_or(0) } else { 0 },
            },
            heap,
        })
    }
}
