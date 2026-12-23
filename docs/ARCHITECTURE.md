# Architecture

```
src/
  main.rs      entry point: agent (default), window (--ui), --selftest, --probe; single instance
  agent.rs     background process: Win32 message loop, tray, global hotkeys, controller, UI pipe
  ipc.rs       agent <-> window protocol over a user-only named pipe
  ui.rs        the window process (egui); repaints only on input or a status change
  tray.rs      tray icon + menu (tray-icon / muda)
  recorder.rs  controller thread: pipeline lifecycle, recording, clips, auto-pause, --selftest
  power.rs     lock / display-off / battery / fullscreen-game detection
  gpu.rs       one D3D11 device (video support, multithread-protected) + MF DXGI device manager
  capture.rs   WGC frame pool → D3D11 video processor (scale + BGRA→NV12) → pooled NV12 MF samples
  venc.rs      H.264/HEVC encoder MFT driven directly (async HW MFT on GPU textures; SW fallback)
  aenc.rs      AAC encoder MFT
  audio.rs     WASAPI loopback + mic, timestamp-aligned mixing → AAC
  replay.rs    paged replay ring, clip snapshots and background recording writer
  mux.rs       MP4 writer for already-encoded packets (sink writer, passthrough)
  mfutil.rs    Media Foundation helpers (media types, samples, SPS/PPS parsing)
  sources.rs   display / window enumeration
  config.rs    settings + ini file
  log.rs, util.rs, icon_gen.rs (procedural icon, also used by build.rs to make the .ico)
```

**Two processes.** `replaylet.exe` is the **agent**: tray, hotkeys, controller and capture. It runs a plain Win32 message loop, with no UI framework and no OpenGL. The window is a second `replaylet.exe --ui` process that the agent starts when you open it. It talks to the agent over a named pipe that only your user account can open (ACL = your SID + SYSTEM). Closing it to the tray ends that process, which frees the ~100 MB the OpenGL driver allocates for it. The agent finalizes recordings on Quit and on Windows shutdown/log-off (`WM_ENDSESSION`).

The capture and video encoder threads share a bounded channel. The encoder and audio mixer append packets directly to replay. The hub handles commands and receives packets only during recording.

```
WGC → GPU convert → H.264/HEVC ─┬─→ paged ring → snapshot → MP4 clip writer
WASAPI → mixer → AAC ───────────┘
                 Both encoders ───→ recording queue → MP4 while recording
```

- **Zero-copy video:** WGC hands over a BGRA texture on our D3D11 device. `VideoProcessorBlt` scales it and converts it to NV12 (BT.709, limited range), writing straight into a texture from an `IMFVideoSampleAllocatorEx` pool. That sample goes straight into the hardware encoder MFT, which shares the same device through `MFT_MESSAGE_SET_D3D_MANAGER`.
- **Replay storage.** The video encoder copies from the locked Media Foundation buffer straight into the ring. Pages grow with actual encoded data. Starting a clip shares immutable pages and copies the index. Only the last partial page may need copying on the next append. The ring trims at the latest keyframe at or before the requested start. Clip snapshots can temporarily retain expired pages. Disabling replay releases its storage.
- **Recording.** A recording requests a keyframe and uses the same encoded packets. The MP4 writer runs outside the ring lock. The NV12 pool still allows 10 surfaces, with 4 frames in the input queue. Replaylet counts drops when it falls behind.
- **Background activity.** Session changes, display and AC notifications drive auto-pause. Games-only mode uses out-of-context foreground events and shell fullscreen notifications. A two-minute timer starts on focus loss. If notifications are unavailable Replaylet falls back to polling. The controller sleeps without a periodic timer while paused under normal conditions. It refreshes live stats every 250 ms during capture. Replaylet requests EcoQoS for the tray, controller, pipe, clip writer and UI and leaves media threads alone.
- **Diagnostics.** The log reports startup stages and process private memory. Sending `stats` to the existing agent pipe returns `frames`, `dropped`, `ring_bytes` (live and cached page capacity) and `buffered` (seconds). This keeps fast-changing values out of the normal idle UI status.
- **Frame pacing:** WGC only delivers a frame when something on screen changed. With *Skip unchanged frames* (default), the capture thread sleeps on WGC's `FrameArrived` event and converts and encodes only new frames, capped at 30/60 fps. It re-sends the last frame every 0.5 s, and the encoder forces a keyframe if none came out for 1.2 s, so clips still start on time. With it off, the thread ticks at a constant 30/60 fps and repeats the previous frame when nothing changed.
- **One clock for A/V sync:** video timestamps are QPC times (capture time with VFR, tick time with CFR). Audio packets are placed using WASAPI's `qpcPosition`, which is the same clock. Both are relative to the same start instant, so they cannot drift apart. Audio gaps (for example, loopback delivers nothing while nothing is playing) are filled with silence. The mixer runs 100 ms behind real time so late packets still land in the right place.
- **Errors, not panics:** no encoder, device lost, unwritable folder, a closed window, or a missing audio device all show up in the status line. Where possible the file is still finalized.

## Design choices

- **`windows` crate instead of `windows-capture`.** Zero-copy needs the capture frame pool, the video processor and the MF encoder all on one D3D11 device that the app creates and controls (video-support flag, multithread protection, MF device manager). `windows-capture` owns its own device and its encoder path copies frames through the CPU, so it didn't fit.
- **Output size keeps the source's aspect ratio.** "1080p" means 1080 lines tall; width comes from the source, rounded to a multiple of 16 and capped at 2560. A 1920×1080 screen gives exactly 1920×1080. A 16:10 screen gives 1728×1080. If a window is resized mid-recording, the picture is letterboxed inside the original frame size.
- **Rate control:** unconstrained VBR at the chosen average bitrate, with a keyframe every 1 s and no B-frames, so clips can start close to the requested moment. If an encoder ignores a setting, its default is used.
- **Instant Replay defaults:** on, 30 s, Alt+F10, with a beep. Auto-pause on lock/display-off is always on. *Games only* and *pause on battery* are off, so nothing surprising happens on first run. Clips start on a keyframe and are therefore up to about 1 s longer than requested, never shorter. If capture fails (for example a GPU driver reset), replay retries 3 times, 3 s apart. A closed window source is not retried.
- **Own window:** Replaylet never lists itself as a window source. While it is capturing a display (recording or replay) it hides its own window from all screen capture (`WDA_EXCLUDEFROMCAPTURE`, Windows 10 2004+). This also hides it from other screen-sharing apps. It is reset when capture stops.
- **Microphone off and system audio on by default.** Both use the current *default* devices. There is no device picker.
- **UI renderer:** eframe with `glow` (OpenGL), the smallest eframe backend. Its RAM use (~100 MB) is mostly the AMD OpenGL driver, which is why the window is its own process.
- **Single instance:** launching Replaylet again opens the window, or brings it to the front.
- **Audio polling.** Active audio and microphone capture use 25 ms polls. After ten silent loopback polls, Replaylet backs off to 60 ms and returns to 25 ms when audio resumes. The 200 ms device buffer and 100 ms mixing delay remain unchanged. Audio timestamps still use QPC.
- **Low-latency encoder mode is on.** It made no measurable difference to video-engine load on the Vega (24.3 % vs 24.5 %) and saved ~6 MB, so it stays on.
