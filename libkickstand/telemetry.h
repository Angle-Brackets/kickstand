// SPDX-License-Identifier: GPL-3.0-only
// Tells Kickstand's telemetry how a libnx homebrew runs: its frames, how long each took, and the heap it has
// allocated. No SaltyNX needed. It is separate from the reload part (kickstand.h): use either or both, and
// this one needs no linker flags. Without Kickstand's folder on the SD card nothing happens.
//
//   while (appletMainLoop()) {
//       if (!somethingToDraw()) {
//           kickstand_idle();
//           waitForInput();
//           continue;
//       }
//       draw();
//       present();
//       kickstand_frame();
//   }
//
// Call both from one thread, the one that presents.
#pragma once

#ifdef __cplusplus
extern "C" {
#endif

/// A frame was presented.
void kickstand_frame(void);

/// There is nothing to draw now. For programs that draw only when something changed: call it each time round
/// the loop while that lasts, waking up included. The rest then isn't taken for a slow frame. Rests under
/// 50 ms still count as part of the frame, since a game that is done early waits too.
void kickstand_idle(void);

#ifdef __cplusplus
}
#endif
