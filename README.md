# Swift

A small, hardware-accelerated screen recorder for Windows 10/11, written in Rust with egui, with a gaming-style **Instant Replay**: press a hotkey to save the last 10 s, 30 s, 1 min, and so on, as an MP4 clip.

- Builds to a single `swift.exe` (about 6 MB). It needs no runtime installs: no WebView2, no .NET, no FFmpeg DLLs. Everything it uses ships with Windows.
- Captures with **Windows.Graphics.Capture**. Scaling and BGRA→NV12 conversion run on the **D3D11 video processor**. Encoding uses the **Media Foundation H.264 or HEVC hardware encoder** (AMD AMF on Radeon). Audio is captured with **WASAPI** and encoded to AAC. Video and audio go into one MP4.
- Video frames stay on the GPU the whole time. The CPU never touches a pixel.
- Built to sit in the background while you game. It skips frames that didn't change, pauses itself when nobody can be playing, and the window is a separate process that only exists while it's open.

Historical results on a Ryzen 5 5625U (Radeon Vega iGPU), 1080p, release build. These predate the paged replay buffer. See [the new measurements](#background-performance-tests) for the current build.

| | CPU (whole chip) | GPU | RAM (private) |
|---|---|---|---|
| Replay 30 s @ 1080p60, static desktop (before VFR) | ~1.0 % | 3D 7 %, video 47 % | — |
| Same, *Skip unchanged frames* on | ≈0 when nothing moves (14 frames in 6 s instead of 360) | ≈0 | — |
| Replay 30 s @ 1080p60 while **Valorant** runs | ~2.3–2.6 % (~30 % of one core) | 3D ~3 %, video ~24 % | agent **123 MB** (≈64 MB of it is the pre-sized replay buffer) |
| The window, while open | ~0 when idle | — | **+87 MB**, freed when closed to the tray |
| Before the split (one process, window open) | | | 181 MB |

Those earlier runs reported zero dropped frames, including the in-game tests.

---

## Prerequisites

1. **Rust (stable) with the MSVC toolchain**:
   ```powershell
   winget install Rustlang.Rustup
   rustup default stable-x86_64-pc-windows-msvc
   ```
2. **Visual Studio 2022 Build Tools** with the **"Desktop development with C++"** workload. This gives you the MSVC linker and the Windows SDK, which includes `rc.exe` for the exe icon and manifest:
   ```powershell
   winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
   ```

The GNU toolchain (`x86_64-pc-windows-gnu` + MinGW-w64) also works. That is what this project was built and tested with (see "What was tested"). On GNU the exe gets its icon but not the manifest, because MinGW links its own default manifest. DPI awareness is still set at runtime.

## Build and run

```powershell
cargo build --release
```

```powershell
.\target\release\swift.exe
```

The result is `target\release\swift.exe`. Copy it anywhere; it is the whole app.

Release profile: `opt-level=3`, `lto="fat"`, `codegen-units=1`, `panic="abort"`, `strip=true`, and `windows_subsystem="windows"`, so no console window appears.

## Swift and gaming (tested with Valorant)

Measured on the 5625U with Valorant running at 120–170 FPS. Swift replay ran at 1080p60 with 0 dropped frames. Valorant's own stats overlay was readable in the saved clip.

- **Valorant / Vanguard:** Swift doesn't inject into or hook the game. It uses the same Windows capture API as the Xbox Game Bar and OBS's display/window capture, so it's anti-cheat friendly. Global hotkeys use the standard `RegisterHotKey` and work in-game.
- **Use "Windowed Fullscreen"** if a clip ever comes out black. Valorant's "Fullscreen" mode normally captures fine on Windows 11, but borderless never fails.
- **Starting capture causes one ~100–250 ms hitch** in the game: Windows reconfigures the compositor. Swift therefore starts capture once and doesn't stop and restart it mid-match. With *Only while a fullscreen game is open*, capture starts when the game window appears (usually in the lobby) and keeps running for 2 minutes after you alt-tab away.
- **iGPU sharing:** on a Vega iGPU, Swift's color conversion shares the GPU with the game (~3–7 % of the 3D engine), while encoding runs on the separate video engine. If you're GPU-bound, **720p** or **30 fps** replay roughly halves Swift's share.
- **AMD Software (Adrenalin)** has its own Instant Replay with default hotkeys such as Ctrl+Shift+S. Don't run both. If a key is taken, Swift shows *"… is already used by another app"*.
- Pick a clip key the game doesn't use. A key Swift registers globally is swallowed and won't reach the game.

## Instant Replay (clipping)

Instant Replay is **on by default**. While Swift is running, even minimized, in the tray, or behind a game, it keeps the last *N* seconds of your screen and audio, already encoded, in RAM. Press **Alt+F10** (changeable) and those seconds are saved as `Clip_YYYY-MM-DD_HH-MM-SS.mp4` in your output folder. You hear a short beep when the clip is written, which is useful in fullscreen games.

- **Length:** 10 s, 15 s, 30 s (default), 1 min, 2 min or 5 min. The clip starts on the keyframe just before that point, so it is never shorter than what you asked for, and at most about 1 s longer.
- **Cost:** the same capture and hardware encoder as recording, running all the time: about 1–2 % CPU at 1080p60 on a 5625U. RAM is the bitrate × length: about 48 MB for 30 s at 12 Mbps, or about 450 MB for 5 min (about ⅓ less with HEVC). The UI shows the estimate. Swift allocates 256 KiB pages as encoded bytes arrive. Quiet scenes can use much less RAM than the estimate. The ring retains up to 2 MiB of spare pages and reuses them as old keyframes expire.
- **Auto-pause:** replay always pauses while the screen is locked or the display is off. It can also pause on battery, or run *only while a fullscreen game is open* (both are options). While paused there is no capture and no encoding, so Swift is idle. The header shows `REPLAY PAUSED · reason`.
- **Saving a clip is instant.** The clip writer takes a snapshot of the index and shares the encoded pages with replay. It streams packets to MP4 on a background thread without re-encoding. A 30 s clip takes well under a second to save.
- **Clipping while recording works.** Recording and replay share one encoder, so pressing the clip key mid-recording costs nothing extra.
- When you turn replay off, the capture pipeline only runs while you are recording, so Swift is completely idle.

### Custom hotkeys

Click **Change…** next to *Save clip key* or *Record key*, then press the combo you want. You can use F1–F24 on their own, or any key with Ctrl / Alt / Shift. Plain letters, digits and Space need a modifier, so they don't hijack typing. Esc cancels. Swift rejects a combo that is already used by the other action, and the status line tells you if another app has already registered it. Hotkeys are global: they work in games and while Swift is hidden.

### Gaming notes

- **Use borderless / windowed fullscreen.** Windows.Graphics.Capture records what the desktop compositor shows. Most modern games use flip-model presentation even in "fullscreen", which works. Old games that use true *exclusive* fullscreen may record as black. Switch those games to borderless.
- **Capture a display, not the game window**, if the game recreates its window when you change modes or resolution.
- Swift's capture and encode threads ask Windows for multimedia scheduling (MMCSS "Capture" / "Audio"). They also try to raise their GPU scheduling priority. That only works when Swift runs as administrator; the log says whether it worked. This helps when the game pushes the CPU/GPU to 100 %.
- **Battery:** Instant Replay keeps the GPU's video encoder busy while it runs. Use *Pause on battery power* or *Only while a fullscreen game is open*.
- While replay is capturing a display, Swift's own window is hidden from **all** screen capture, including Discord and Teams screen share. It shows as black there. That is what keeps it out of your clips.

## Using it

| Control | What it does |
|---|---|
| **Source** | A display, or a single window. Click the box or **Refresh** to re-list windows. |
| **Resolution** | 1080p (default) or 720p (output height) |
| **Frame rate** | 30 fps (default) or 60 fps |
| **Codec** | **H.264** (default; plays everywhere) or **HEVC/H.265**: same quality at about ⅔ the bitrate, so smaller files and less replay RAM. Playing HEVC on Windows needs the free *HEVC Video Extensions*, and some apps (e.g. Discord previews) don't show it. If HEVC isn't available, Swift falls back to H.264 and says so. |
| **Encoder preset** | Performance / Balanced (default) / Quality. Maps to the encoder's quality-vs-speed setting. |
| **Bitrate** | **Auto** (default): 8 Mbps @1080p30, 12 Mbps @1080p60, 5 Mbps @720p30, 7.5 Mbps @720p60 (HEVC: ⅔ of that). Untick for a manual slider (1–50 Mbps). |
| **Skip unchanged frames** | On by default. When nothing on screen changes, nothing is converted or encoded; Swift waits for Windows' "new frame" signal and re-sends the last frame only twice a second. A static 6 s screen produced 14 frames instead of 360. Games change every frame, so this mostly saves power on the desktop and in menus. Files get a variable frame rate; turn this off if your video editor has trouble with that. |
| **Audio** | System audio (loopback of the default output device) and/or Microphone (default capture device), mixed into one AAC track (48 kHz stereo, 192 kbps) |
| **Show cursor** | Include the mouse pointer |
| **Instant replay** | On/off and length (10 s – 5 min). See above. |
| **Run** | *Only while a fullscreen game is open* and *Pause on battery power* (both off by default). Replay always pauses while the screen is locked or off. |
| **Save clip key** | Global hotkey that saves the replay buffer. Default **Alt+F10**. |
| **Clip sound** | Beep when a clip is saved (or a different sound if saving failed). |
| **Record key** | Global start/stop recording key. Default **F9**. |
| **Save to** | Output folder (default `Videos\Swift`) for both recordings (`Recording_YYYY-MM-DD_HH-MM-SS.mp4`) and clips (`Clip_…`). |
| **Hide to tray / Close / minimize to tray** | Closes the window and keeps Swift running in the tray. This frees the ~100 MB the window uses. Tray icon: left-click shows the window; the right-click menu has Start/Stop recording, Save replay clip, Show, Quit. The icon's ring turns red while recording. |

Capture settings (source, resolution, fps, bitrate, audio, cursor) are locked while recording. If replay is running, changing them restarts the replay buffer a moment later, which empties it. The header shows a green dot and `REPLAY 30/30 s` while the buffer is running and full.

While recording, the window shows a blinking red dot, a `REC HH:MM:SS` timer, the frame count and the number of dropped frames. The status line at the bottom shows which encoder is in use and any errors.

Closing the window (with *Close / minimize to tray* off), choosing Quit from the tray, or **shutting down / logging off Windows** while recording stops the recording and **finalizes the MP4 before exiting**.

`swift.exe --background` starts Swift in the tray without opening the window, which is handy for a shortcut in `shell:startup`.

Settings are saved to `%APPDATA%\Swift\swift.ini`. If a `swift.ini` exists next to the exe, that file is used instead (portable mode). The log is at `%APPDATA%\Swift\swift.log`.

## How to confirm hardware encoding is active

1. Swift's status line shows **`Encoder: AMDh264Encoder (H.264, hardware)`** (or `AMDh265Encoder (HEVC, hardware)`) (the name comes from the driver) once replay or a recording is running. The same line is in `%APPDATA%\Swift\swift.log` as `encoder selected: …`.
2. **Task Manager → Performance → GPU 0**: set one of the graphs to **Video Encode**. It rises while recording. The 3D graph moves a little too; that is the video processor doing the scaling and color conversion.
3. In Task Manager's **Details** tab, `swift.exe` should sit at about 0–2 % CPU while recording.

To compare against software encoding, start Swift with `SWIFT_FORCE_SOFTWARE=1` set. It then uses the Microsoft software H.264 encoder, which is the same path as the automatic fallback.

## Headless self-test (useful for bug reports)

```powershell
.\target\release\swift.exe --selftest 10
```

This records display 1 for 10 seconds using your saved settings, then writes the result (encoder, frames, dropped frames, file path) to `%APPDATA%\Swift\swift.log`. Options: `--fps 60`, `--height 720`, `--window "part of a window title"`, `--mic`, `--no-audio`, `--out C:\some\folder`. The exit code is 0 on success.

`--selftest 20 --clip 10` tests Instant Replay instead: it runs replay for 20 s, then saves a clip of the last 10 s. Other options: `--hevc` / `--h264` and `--cfr` / `--vfr`.

For a faster start with *Only while a fullscreen game is open*, set `SWIFT_PREWARM=1` before launching Swift. While waiting for a game, Swift prepares the graphics device and encoder without starting capture or opening audio. This reserves an encoder session and used about 18 MiB extra in testing, so it is off by default. Leave the variable unset to minimize paused memory. Swift rechecks the device, configuration and output size before reuse. Preparation failure falls back to normal startup.

`swift.exe --probe` prints what auto-pause sees: locked, display off, on battery, and whether a fullscreen app is in front. Run it with the game in front to check that it's detected.

---

## Architecture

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

**Two processes.** `swift.exe` is the **agent**: tray, hotkeys, controller and capture. It runs a plain Win32 message loop, with no UI framework and no OpenGL. The window is a second `swift.exe --ui` process that the agent starts when you open it. It talks to the agent over a named pipe that only your user account can open (ACL = your SID + SYSTEM). Closing it to the tray ends that process, which frees the ~100 MB the OpenGL driver allocates for it. The agent finalizes recordings on Quit and on Windows shutdown/log-off (`WM_ENDSESSION`).

The capture and video encoder threads share a bounded channel. The encoder and audio mixer append packets directly to replay. The hub handles commands and receives packets only during recording.

```
WGC → GPU convert → H.264/HEVC ─┬─→ paged ring → snapshot → MP4 clip writer
WASAPI → mixer → AAC ───────────┘
                 Both encoders ───→ recording queue → MP4 while recording
```

- **Zero-copy video:** WGC hands over a BGRA texture on our D3D11 device. `VideoProcessorBlt` scales it and converts it to NV12 (BT.709, limited range), writing straight into a texture from an `IMFVideoSampleAllocatorEx` pool. That sample goes straight into the hardware encoder MFT, which shares the same device through `MFT_MESSAGE_SET_D3D_MANAGER`.
- **Replay storage.** The video encoder copies from the locked Media Foundation buffer straight into the ring. Pages grow with actual encoded data. Starting a clip shares immutable pages and copies the index. Only the last partial page may need copying on the next append. The ring trims at the latest keyframe at or before the requested start. Clip snapshots can temporarily retain expired pages. Disabling replay releases its storage.
- **Recording.** A recording requests a keyframe and uses the same encoded packets. The MP4 writer runs outside the ring lock. The NV12 pool still allows 10 surfaces, with 4 frames in the input queue. Swift counts drops when it falls behind.
- **Background activity.** Session changes, display and AC notifications drive auto-pause. Games-only mode uses out-of-context foreground events and shell fullscreen notifications. A two-minute timer starts on focus loss. If notifications are unavailable Swift falls back to polling. The controller sleeps without a periodic timer while paused under normal conditions. It refreshes live stats every 250 ms during capture. Swift requests EcoQoS for the tray, controller, pipe, clip writer and UI and leaves media threads alone.
- **Diagnostics.** The log reports startup stages and process private memory. Sending `stats` to the existing agent pipe returns `frames`, `dropped`, `ring_bytes` (live and cached page capacity) and `buffered` (seconds). This keeps fast-changing values out of the normal idle UI status.
- **Frame pacing:** WGC only delivers a frame when something on screen changed. With *Skip unchanged frames* (default), the capture thread sleeps on WGC's `FrameArrived` event and converts and encodes only new frames, capped at 30/60 fps. It re-sends the last frame every 0.5 s, and the encoder forces a keyframe if none came out for 1.2 s, so clips still start on time. With it off, the thread ticks at a constant 30/60 fps and repeats the previous frame when nothing changed.
- **One clock for A/V sync:** video timestamps are QPC times (capture time with VFR, tick time with CFR). Audio packets are placed using WASAPI's `qpcPosition`, which is the same clock. Both are relative to the same start instant, so they cannot drift apart. Audio gaps (for example, loopback delivers nothing while nothing is playing) are filled with silence. The mixer runs 100 ms behind real time so late packets still land in the right place.
- **Errors, not panics:** no encoder, device lost, unwritable folder, a closed window, or a missing audio device all show up in the status line. Where possible the file is still finalized.

## Choices I made where the spec was open

- **`windows` crate instead of `windows-capture`.** Zero-copy needs the capture frame pool, the video processor and the MF encoder all on one D3D11 device that I create and control (video-support flag, multithread protection, MF device manager). `windows-capture` owns its own device and its encoder path copies frames through the CPU, so it didn't fit.
- **Output size keeps the source's aspect ratio.** "1080p" means 1080 lines tall; width comes from the source, rounded to a multiple of 16 and capped at 2560. A 1920×1080 screen gives exactly 1920×1080. A 16:10 screen gives 1728×1080. If a window is resized mid-recording, the picture is letterboxed inside the original frame size.
- **Rate control:** unconstrained VBR at the chosen average bitrate, with a keyframe every 1 s and no B-frames, so clips can start close to the requested moment. If an encoder ignores a setting, its default is used.
- **Instant Replay defaults:** on, 30 s, Alt+F10, with a beep. Auto-pause on lock/display-off is always on. *Games only* and *pause on battery* are off, so nothing surprising happens on first run. Clips start on a keyframe and are therefore up to about 1 s longer than requested, never shorter. If capture fails (for example a GPU driver reset), replay retries 3 times, 3 s apart. A closed window source is not retried.
- **Own window:** Swift never lists itself as a window source. While it is capturing a display (recording or replay) it hides its own window from all screen capture (`WDA_EXCLUDEFROMCAPTURE`, Windows 10 2004+). This also hides it from other screen-sharing apps. It is reset when capture stops.
- **Microphone off and system audio on by default.** Both use the current *default* devices. There is no device picker.
- **UI renderer:** eframe with `glow` (OpenGL), the smallest eframe backend. Its RAM use (~100 MB) is mostly the AMD OpenGL driver, which is why the window is its own process.
- **Single instance:** launching Swift again opens the window, or brings it to the front.
- **Audio polling.** Active audio and microphone capture use 25 ms polls. After ten silent loopback polls, Swift backs off to 60 ms and returns to 25 ms when audio resumes. The 200 ms device buffer and 100 ms mixing delay remain unchanged. Audio timestamps still use QPC.
- **Low-latency encoder mode is on.** It made no measurable difference to video-engine load on the Vega (24.3 % vs 24.5 %) and saved ~6 MB, so it stays on.

## Known limitations

- **Windows 10 1903+ is required** for capture. Turning off the yellow capture border needs Windows 11 (or Windows 10 build 20348+). The cursor toggle needs Windows 10 2004+. On older builds those options are ignored, and the reason is logged.
- A **minimized window source** produces no new frames; Swift repeats the last frame until the window is restored.
- **HDR displays** are captured as SDR (8-bit BGRA), so HDR content will look washed out or clipped.
- Window titles change, so a window source isn't remembered between runs. The chosen display is.
- If the **default audio device changes** mid-recording, that source goes silent until the next recording; the status line says so.
- No pause/resume, region selection, or per-app audio capture.
- Changing capture settings, or a window source closing, empties the replay buffer.
- Instant Replay records the *mixed* audio. You can't, for example, save a clip without your microphone after the fact.
- AV1 isn't offered (your encoder doesn't support it).
- *Only while a fullscreen game is open* also triggers for fullscreen videos (YouTube fullscreen, etc.). Windows reports both the same way.
- `taskkill` without `/F` may not close the agent, because Windows delivers that request to one of its hidden helper windows. Use the tray's Quit. Windows shutdown and log-off are handled.

---

## What was tested, and what wasn't

### Background performance tests

The new tests ran on Windows 11 with the GNU release build and AMD hardware encoding. Valorant was unavailable. For the main comparison I captured the same 1920×1080 scrolling test pattern with system audio, a 30 s H.264 replay, 12 Mbps target and 60 fps cap. I allowed about 8 s for warm-up and sampled for 15 s. CPU is process time divided by elapsed time and logical processor count. GPU percentages sum per-process Windows GPU Engine counters by type. This driver labels encode activity “Video Codec 0”. Private memory uses MiB. The short samples end before the ring fills.

| Mode | Build | CPU % | 3D % | Video % | Private MiB | Hub context switches | Drops |
|---|---|---:|---:|---:|---:|---:|---:|
| Constant | Before | 1.04 | 8.56 | 24.98 | 122.22 | 1,487 | 0 |
| Constant | After | 0.95 | 6.34 | 23.28 | 94.36 | 0 | 0 |
| Variable | Before | 0.96 | 5.42 | 19.26 | 122.85 | 1,336 | 0 |
| Variable | After | 0.81 | 5.37 | 20.48 | 89.10 | 0 | 0 |

These final paired runs were made with compilation stopped. The clearest gains were lower private memory during fill and fewer thread handoffs. CPU and GPU results varied across runs. In particular, variable-rate video-engine utilization rose in this pair. The 144 Hz display and VFR pacing yielded roughly 50 encoded fps on the moving scene. A 60 fps cap does not guarantee 60 new frames every second.

#### Replay stability

The longer run ended early by request after 37 complete minutes. VFR replay stayed active for every minute sample. The last sample showed **112,516 frames and zero drops**. After the initial fill, the 30 s H.264 ring stayed between 38.5 and 40.0 MiB. Private memory rose from 99.6 to 102.0 MiB, with 757–769 handles and 19–23 threads. The test used a synthetic window and system audio. A two-hour soak, a competitive game, real lock/unlock, AC transitions, display power changes and Windows 10 were not verified in this round.

#### Where the work went

Windows denied the WPR CPU session (0xc5585011). I sampled per-thread cycle counts and context switches instead. In a 15 s full-motion CFR baseline the named encoder, audio, capture and hub threads used 1,110, 553, 505 and 59 million cycles respectively. An unnamed worker used 1,153 million. The data cannot attribute driver work or identify lock contention. The hub switched contexts 1,489 times before direct ingestion and zero times afterward. With replay disabled the idle controller went from 81 switches to zero in 15 s.

The following development comparisons used a mostly offscreen, low-bitrate test window. These samples isolate changes and do not predict gameplay performance. The first five rows are successive CFR builds or settings. CPU and GPU load fluctuated, including during idle-priority builds. Small differences are inconclusive.

| Trial | CPU % | 3D % | Video % | Private MiB | Drops |
|---|---:|---:|---:|---:|---:|
| Instrumented baseline | 0.82 | 12.10 | 22.50 | 122.33 | 0 |
| Direct paged replay and event-driven controller | 1.08 | 8.39 | 23.84 | 60.79 | 0 |
| Plus adaptive audio | 1.08 | 11.52 | 22.93 | 60.87 | 0 |
| Plus EcoQoS | 0.57 | 11.30 | 22.96 | 61.22 | 0 |
| ARGB32 via GPU texture copy, H.264 | 1.24 | 26.89 | 23.71 | 86.50 | 0 |
| NV12 maximum 6 instead of 10, baseline CFR | 0.61 | 11.60 | 22.55 | 122.46 | 0 |
| Original WGC pool and interval, VFR | 0.99 | 8.86 | 19.14 | 122.52 | 0 |
| Two WGC frames, VFR | 0.87 | 8.82 | 19.11 | 122.72 | 0 |
| Full target interval, VFR | 0.95 | 8.01 | 17.94 | 122.52 | 0 |

- Both AMD encoders advertised NV12 and ARGB32, and rejected RGB32. H.264 ARGB32 kept limited-range BT.709 tags but raised 3D load sharply. The HEVC experiment reported device loss and exited. Both experiments were removed. The regular NV12 HEVC path passed afterward.
- The smaller pools did not measurably reduce private memory. The stricter WGC interval produced 1,120 frames vs 1,189 over similar runs. Swift retains 3 WGC buffers, 4 initial and up to 10 NV12 surfaces, and the existing 90% interval request where supported. CFR skips the unused frame notification. Dirty-only rendering would need a way to reconstruct complete frames after skipping updates.
- In one cold start private memory went from 3.1 MiB to 16.4 after D3D, 23.5 after encoder setup, 24.4 after audio and 35.9 after WGC and the allocator. These are process snapshots, not GPU residency. D3D took 80 ms, encoder setup 236 ms (167 ms activation), StartCapture 1.4 ms and the first video processor call 22 ms.
- In a controlled games-only wait followed by a recording request, prewarming reduced the time from pipeline initialization to capture pacing from 341 to 54 ms. Private memory while waiting went from 2.75 to 20.57 MiB, thread count from 9 to 18, and both recordings had zero drops. This measured startup latency. The effect on game frame times is unknown.
- A full-motion trial at below-normal process priority reported 0.56% CPU, 10.85% 3D, 23.30% video, 94.84 MiB and zero drops vs 1.24%, 11.06%, 23.36%, 94.77 MiB and zero drops at normal priority. CPU varied considerably between runs. The default priority remains unchanged without game frame-time evidence.
- An experimental foreground-window location subscription caused 12,411 main-thread context switches in 15 s. Switching to shell fullscreen notifications plus foreground events reduced that to zero in the sample. The full-motion games-only run changed from 1.10% CPU, 6.87% 3D, 23.30% video and 95.08 MiB to 0.98%, 8.96%, 24.62% and 100.98 MiB. The second run dropped 2 frames vs 0. A separate concurrent capture/build run dropped one frame, and an early four-second layered-window stress run on an intermediate build dropped 33. Changes in GPU clocks and competing work limit comparisons.
- System audio was active. The adaptive backoff and timestamp placement passed unit tests. Theoretical silent polls fall from 40 to about 17 per second. Silent endpoint power savings and UI power use were not measured.

#### Functional tests

Six unit tests cover page reuse during a snapshot, keyframe selection and late audio, recording-only packet delivery, grace timing, audio backoff and sound after silence. Release tests covered AMD H.264 CFR and HEVC VFR clips, static VFR, silent-track omission at 720p30, software H.264, saving a 30.32 s clip during recording, shortening replay to 5 s, disabling and restarting replay and quitting during recording. Reducing the duration dropped allocated ring pages from 45.25 to 9.75 MiB, then to zero when disabled. The final recording on quit lasted 4.00 s.

Every generated MP4 was checked with ffprobe, FFmpeg decode to null and stream-copy remux. Video started on keyframes with BT.709 limited range and packet timestamps increased within each stream. AAC tracks were 48 kHz stereo. The mixer and AAC pipeline can leave a short audio tail difference (up to about 0.2 s in these files). Long-term perceptual sync was not tested. The GNU release build and MSVC release type-check passed. Clippy still reports style warnings.

The final games-only event change was checked with the agent running. The MP4 suite preceded that event-only change. It did not exercise the UI or actual game focus transitions.

### Earlier validation

The following results are from the earlier build on the **Ryzen 5 5625U / Radeon Vega / Windows 11 Pro** with the GNU toolchain.

**Tested and working:**

- Release and debug builds (GNU). `cargo check --release --target x86_64-pc-windows-msvc` passes.
- 1080p30, 1080p60 and 720p60 display recordings: the AMD hardware encoder was selected, 0 dropped frames. ffprobe showed H.264 High, correct frame counts and frame rate, BT.709 tags, AAC 48 kHz stereo, and video and audio both starting at ~0 s with matching durations. Files decode with no errors.
- Instant Replay: a 10 s clip after 14 s of buffering came out 10.03 s (602 frames, with audio) and was written about 0.5 s after the request. In the GUI, a clip taken while the buffer held only 9 s saved those 8.7 s. A clip saved mid-recording (24 s), and the recording itself (10.6 s), both decode cleanly.
- Custom hotkey capture: clicking *Change…* and pressing Ctrl+Shift+S saved that combo. Pressing it globally then saved a clip, and F9 started and stopped recording at the same time. (Tested before the window/agent split; the capture logic is unchanged and now hands the keys to the agent.)
- **With Valorant running:** replay at 1080p60 with 0 dropped frames, and clips decode cleanly. Valorant showed 128–149 FPS while capturing (82 FPS at one moment, while the player was moving). Starting capture caused a 232 ms and a 102 ms hitch in Valorant's frame-time graph.
- **Skip unchanged frames:** a static window gave 14 frames in 6 s (vs 360 at constant rate), with monotonic timestamps, a keyframe every ~1.5 s, and a clean remux.
- **HEVC:** `AMDh265Encoder` selected; Main profile, `hvc1` tag; recordings and clips decode cleanly.
- **New replay buffer:** 5 s clips in H.264 (5.1 s) and HEVC (6.0 s), with audio.
- **Agent / window split:** status, settings, clip, start/stop and quit over the pipe. Closing the window to the tray keeps the agent running; launching `swift.exe` again reopens the window, and a third launch doesn't create a duplicate. With tray mode off, closing the window quits both processes.
- **Shutdown:** sending the agent Windows' `WM_QUERYENDSESSION` + `WM_ENDSESSION` mid-recording finalized a valid 5.2 s MP4 in 83 ms.
- **Games-only mode** with no game in front: replay stays paused (`waiting for a fullscreen game`), and pressing the clip key explains why.
- Low-latency mode A/B: no measurable difference in video-engine load (24.3 % vs 24.5 %).
- Software fallback (`SWIFT_FORCE_SOFTWARE=1`) produced a valid MP4.
- Window source capture (960×1080 window → 640×720): correct aspect ratio, no capture border.
- GUI: renders correctly; idle CPU ≈ 0.02 %; the global F9 hotkey starts and stops recording; closing the window mid-recording finalizes the MP4; minimize-to-tray hides the window, and it restores and repaints correctly; Swift's own window is excluded from display capture.

**Not tested — please check these first:**

- **Valorant detection for *Only while a fullscreen game is open*:** during testing the game was never in front. Run `swift.exe --probe` from a shortcut or terminal while Valorant is in front (or Alt+Tab back quickly); it should print `fullscreen_app=true`.
- **Auto-pause on lock / display off / battery:** the checks use documented APIs, but the screen was never locked and the laptop never unplugged during testing.
- **The new window**, visually: it renders black in screenshots while replay runs, because it hides itself from capture.

1. **An MSVC build and link** (`cargo build --release` with the VS Build Tools), including that the icon and manifest get embedded. Right-click the exe → Properties should show the icon.
2. **Tray icon clicks:** left-click to show, and the right-click menu (Start/Stop, Save replay clip, Show, Quit). The underlying code paths were exercised, but no actual tray clicks were made.
3. **Instant Replay inside real games:** borderless and exclusive fullscreen, and a GPU-bound game at 100 % load (watch for dropped frames in the UI). Also check that the clip hotkey isn't swallowed by a game or anti-cheat that grabs the keyboard.
4. **5-minute replay buffer** at high bitrate, and running replay for hours. RAM should stay flat; it is bounded by design, but this hasn't been measured over hours.
5. **Microphone recording** (`Microphone` toggle), alone and mixed with system audio.
6. **A/V sync by ear/eye:** record a video playing on screen for a few minutes and check lip sync at the end. Timestamps line up by design and in ffprobe, but there was no clap test.
7. **Long recordings** (30+ minutes) and file sizes at your usual bitrate.
8. **Resizing a window source** mid-recording, and closing it (recording should stop and save).
9. **A second monitor**, and unplugging one mid-recording.
10. **Unwritable output folder** (e.g. `C:\Windows`): you should see an error in the status line, not a crash.
11. **Sleep/resume or a GPU driver reset** while recording: it should stop with a "graphics device was lost" message.
