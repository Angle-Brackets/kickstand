// SPDX-License-Identifier: GPL-3.0-only
// See telemetry.h. The numbers are in a page of this program's own memory. Kickstand's sysmodule maps that page
// when it takes a sample, without stopping the program, so telling it costs a few memory writes a frame:
//
//     sdmc:/kickstand/telemetry   "<process id> <page's address>\n", in hexadecimal, written once
//     the page                    Page below; daemon/services/src/published.rs reads it
//
// The page must be in the program's data, not its heap or stack: the kernel maps no others to a process.

#include <switch.h>
#include <malloc.h>
#include <stddef.h>
#include <stdio.h>

#include "telemetry.h"

#define NOTE "sdmc:/kickstand/telemetry"
#define MAGIC 0x4C54534B // "KSTL"
#define VERSION 1
#define TIMES 512
#define LEAST_REST_NS 50000000ull
#define HEAP_INTERVAL_NS 1000000000ull

typedef struct {
    u32 magic;
    u32 version;
    u64 address;      // the page's own, so that nothing else is taken for it
    u32 changes;      // odd while the rest is being written
    u32 reserved;
    u64 frames;       // presented so far
    u64 timed_frames; // those that followed another without a rest between
    u64 timed_ticks;  // and how long they took, in system ticks
    u64 heap_used;    // bytes; total 0 if not known
    u64 heap_total;
    u32 times[TIMES]; // ticks frame n (from 0) took, at n % TIMES; after a rest, since its end
} Page;
_Static_assert(offsetof(Page, frames) == 24 && offsetof(Page, times) == 64 && sizeof(Page) <= 0x1000, "the layout is a contract");

static union {
    Page page;
    u8 bytes[0x1000];
} g_shared __attribute__((aligned(0x1000)));
#define g_page g_shared.page

static u64 g_last_frame; // system ticks, 0 before the first
static u64 g_rest_began; // 0 when not resting
static u64 g_rest_seen;  // the last kickstand_idle of it
static u64 g_heap_at;

// The bounds of the heap, which libnx sets.
extern char* fake_heap_start;
extern char* fake_heap_end;

static void Announce(void) {
    static bool announced;
    if (announced) return;
    announced = true;
    u64 pid = 0;
    if (R_FAILED(svcGetProcessId(&pid, CUR_PROCESS_HANDLE))) return;
    g_page.version = VERSION;
    g_page.address = (u64)&g_page;
    __atomic_store_n(&g_page.magic, MAGIC, __ATOMIC_RELEASE);
    FILE* f = fopen(NOTE, "w");
    if (!f) return;
    fprintf(f, "%llx %llx\n", (unsigned long long)pid, (unsigned long long)&g_page);
    fclose(f);
}

static void Begin(void) {
    __atomic_store_n(&g_page.changes, g_page.changes + 1, __ATOMIC_RELAXED);
    __atomic_thread_fence(__ATOMIC_RELEASE);
}
static void End(void) {
    __atomic_store_n(&g_page.changes, g_page.changes + 1, __ATOMIC_RELEASE);
}

static void Heap(u64 now) {
    if (g_heap_at && now - g_heap_at < armNsToTicks(HEAP_INTERVAL_NS)) return;
    g_heap_at = now;
    const u64 used = mallinfo().uordblks;
    Begin();
    g_page.heap_used = used;
    g_page.heap_total = (u64)(fake_heap_end - fake_heap_start);
    End();
}

void kickstand_frame(void) {
    Announce();
    const u64 now = armGetSystemTick();
    const bool rested = g_rest_began && g_rest_seen - g_rest_began >= armNsToTicks(LEAST_REST_NS);
    const u64 since = rested ? g_rest_seen : g_last_frame;
    const u64 took = g_last_frame ? now - since : 0;
    Begin();
    g_page.times[g_page.frames % TIMES] = took < UINT32_MAX ? (u32)took : UINT32_MAX;
    g_page.frames++;
    if (g_last_frame && !rested) {
        g_page.timed_frames++;
        g_page.timed_ticks += took;
    }
    End();
    g_last_frame = now;
    g_rest_began = 0;
    Heap(now);
}

void kickstand_idle(void) {
    Announce();
    const u64 now = armGetSystemTick();
    if (!g_rest_began) g_rest_began = now;
    g_rest_seen = now;
    Heap(now);
}
