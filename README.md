# Swift

A small, hardware-accelerated screen recorder for Windows 10/11, written in Rust with egui, with a gaming-style **Instant Replay**: press a hotkey to save the last 10 s, 30 s, 1 min, and so on, as an MP4 clip.

- Builds to a single `swift.exe` (about 6 MB). It needs no runtime installs: no WebView2, no .NET, no FFmpeg DLLs. Everything it uses ships with Windows.
- Captures with **Windows.Graphics.Capture**. Scaling and BGRA→NV12 conversion run on the **D3D11 video processor**. Encoding uses the **Media Foundation H.264 hardware encoder** (AMD AMF on Radeon). Audio is captured with **WASAPI** and encoded to AAC. Video and audio go into one MP4.
- Video frames stay on the GPU the whole time. The CPU never touches a pixel.

Measured on a Ryzen 5 5625U (Radeon Vega iGPU), 1080p, release build:

| | CPU (whole chip) | RAM (working set) |
|---|---|---|
| Idle, window open | ~0.02 % | ~100 MB (mostly the AMD OpenGL driver used by the UI) |
| Recording 1080p30 + system audio | ~0.7 % (~9 % of one core) | ~60 MB headless / ~100 MB with UI |
| Recording 1080p60 + system audio | ~1.0 % (~12 % of one core) | ~70 MB headless |
| Instant Replay on (30 s @ 1080p60) + system audio | ~1.1 % (~13 % of one core) | ~60 MB working set, ~175 MB private (the replay buffer is ~48 MB of it) |

There were 0 dropped frames in every test run.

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

## Instant Replay (clipping)

Instant Replay is **on by default**. While Swift is running, even minimized, in the tray, or behind a game, it keeps the last *N* seconds of your screen and audio, already encoded, in RAM. Press **Alt+F10** (changeable) and those seconds are saved as `Clip_YYYY-MM-DD_HH-MM-SS.mp4` in your output folder. You hear a short beep when the clip is written, which is useful in fullscreen games.

- **Length:** 10 s, 15 s, 30 s (default), 1 min, 2 min or 5 min. The clip starts on the keyframe just before that point, so it is never shorter than what you asked for, and at most about 1 s longer.
- **Cost:** the same capture and hardware encoder as recording, running all the time: about 1 % CPU at 1080p60 on a 5625U. RAM is the bitrate × length: about 48 MB for 30 s at 12 Mbps, or about 450 MB for 5 min. The UI shows the estimate.
- **Saving a clip is instant.** The encoded packets are already in memory. They are copied straight into the MP4 on a background thread, with no re-encode. A 30 s clip takes well under a second to save.
- **Clipping while recording works.** Recording and replay share one encoder, so pressing the clip key mid-recording costs nothing extra.
- When you turn replay off, the capture pipeline only runs while you are recording, so Swift is completely idle.

### Custom hotkeys

Click **Change…** next to *Save clip key* or *Record key*, then press the combo you want. You can use F1–F24 on their own, or any key with Ctrl / Alt / Shift. Plain letters, digits and Space need a modifier, so they don't hijack typing. Esc cancels. Swift rejects a combo that is already used by the other action, and the status line tells you if another app has already registered it. Hotkeys are global: they work in games and while Swift is hidden.

### Gaming notes

- **Use borderless / windowed fullscreen.** Windows.Graphics.Capture records what the desktop compositor shows. Most modern games use flip-model presentation even in "fullscreen", which works. Old games that use true *exclusive* fullscreen may record as black. Switch those games to borderless.
- **Capture a display, not the game window**, if the game recreates its window when you change modes or resolution.
- Swift's capture and encode threads ask Windows for multimedia scheduling (MMCSS "Capture" / "Audio"). They also try to raise their GPU scheduling priority. That only works when Swift runs as administrator; the log says whether it worked. This helps when the game pushes the CPU/GPU to 100 %.
- **Battery:** Instant Replay keeps the GPU's video encoder busy all the time. On battery, turn it off when you don't need it.
- While replay is capturing a display, Swift's own window is hidden from **all** screen capture, including Discord and Teams screen share. It shows as black there. That is what keeps it out of your clips.

## Using it

| Control | What it does |
|---|---|
| **Source** | A display, or a single window. Click the box or **Refresh** to re-list windows. |
| **Resolution** | 1080p (default) or 720p (output height) |
| **Frame rate** | 30 fps (default) or 60 fps |
| **Encoder preset** | Performance / Balanced (default) / Quality. Maps to the encoder's quality-vs-speed setting. |
| **Bitrate** | **Auto** (default): 8 Mbps @1080p30, 12 Mbps @1080p60, 5 Mbps @720p30, 7.5 Mbps @720p60. Untick for a manual slider (1–50 Mbps). |
| **Audio** | System audio (loopback of the default output device) and/or Microphone (default capture device), mixed into one AAC track (48 kHz stereo, 192 kbps) |
| **Show cursor** | Include the mouse pointer |
| **Instant replay** | On/off and length (10 s – 5 min). See above. |
| **Save clip key** | Global hotkey that saves the replay buffer. Default **Alt+F10**. |
| **Clip sound** | Beep when a clip is saved (or a different sound if saving failed). |
| **Record key** | Global start/stop recording key. Default **F9**. |
| **Save to** | Output folder (default `Videos\Swift`) for both recordings (`Recording_YYYY-MM-DD_HH-MM-SS.mp4`) and clips (`Clip_…`). |
| **Hide to tray / Minimize to tray** | Tray icon: left-click shows the window; the right-click menu has Start/Stop recording, Save replay clip, Show, Quit. The icon's ring turns red while recording. |

Capture settings (source, resolution, fps, bitrate, audio, cursor) are locked while recording. If replay is running, changing them restarts the replay buffer a moment later, which empties it. The header shows a green dot and `REPLAY 30/30 s` while the buffer is running and full.

While recording, the window shows a blinking red dot, a `REC HH:MM:SS` timer, the frame count and the number of dropped frames. The status line at the bottom shows which encoder is in use and any errors.

Closing the window, or choosing Quit from the tray, while recording stops the recording and **finalizes the MP4 before exiting**.

Settings are saved to `%APPDATA%\Swift\swift.ini`. If a `swift.ini` exists next to the exe, that file is used instead (portable mode). The log is at `%APPDATA%\Swift\swift.log`.

## How to confirm hardware encoding is active

1. Swift's status line shows **`Encoder: AMDh264Encoder (hardware)`** (the name comes from the driver) once replay or a recording is running. The same line is in `%APPDATA%\Swift\swift.log` as `encoder selected: …`.
2. **Task Manager → Performance → GPU 0**: set one of the graphs to **Video Encode**. It rises while recording. The 3D graph moves a little too; that is the video processor doing the scaling and color conversion.
3. In Task Manager's **Details** tab, `swift.exe` should sit at about 0–2 % CPU while recording.

To compare against software encoding, start Swift with `SWIFT_FORCE_SOFTWARE=1` set. It then uses the Microsoft software H.264 encoder, which is the same path as the automatic fallback.

## Headless self-test (useful for bug reports)

```powershell
.\target\release\swift.exe --selftest 10
```

This records display 1 for 10 seconds using your saved settings, then writes the result (encoder, frames, dropped frames, file path) to `%APPDATA%\Swift\swift.log`. Options: `--fps 60`, `--height 720`, `--window "part of a window title"`, `--mic`, `--no-audio`, `--out C:\some\folder`. The exit code is 0 on success.

`--selftest 20 --clip 10` tests Instant Replay instead: it runs replay for 20 s, then saves a clip of the last 10 s.

---

## Architecture

```
src/
  main.rs      entry point, single-instance guard, eframe window
  ui.rs        egui UI, hotkey capture (idle = no repaints; 2–4 Hz only while a timer is shown)
  tray.rs      tray icon + menu (tray-icon / muda)
  recorder.rs  controller thread (commands from UI / hotkeys / tray), pipeline lifecycle, --selftest
  gpu.rs       one D3D11 device (video support, multithread-protected) + MF DXGI device manager
  capture.rs   WGC frame pool → D3D11 video processor (scale + BGRA→NV12) → pooled NV12 MF samples
  venc.rs      H.264 encoder MFT driven directly (async HW MFT on GPU textures; SW fallback)
  aenc.rs      AAC encoder MFT
  audio.rs     WASAPI loopback + mic, timestamp-aligned mixing → AAC
  replay.rs    packet hub: replay ring buffer + active recording; writes clips
  mux.rs       MP4 writer for already-encoded packets (sink writer, passthrough)
  mfutil.rs    Media Foundation helpers (media types, samples, SPS/PPS parsing)
  sources.rs   display / window enumeration
  config.rs    settings + ini file
  log.rs, util.rs, icon_gen.rs (procedural icon, also used by build.rs to make the .ico)
```

Pipeline threads: **capture → video encoder**, **audio (+ AAC)**, and the **hub**. They run while Instant Replay is on or a recording is active. On top of those are the long-lived **controller** thread and the UI thread.

```
WGC ─► capture (GPU convert) ─► H.264 MFT ─┐
WASAPI ─► audio mixer ─► AAC MFT ──────────┼─► hub ─┬─► replay ring (last N s, in RAM)
                                           │        └─► recording MP4 (if recording)
                              "save clip" ─┘            clip = ring copy ─► MP4 (own thread)
```

- **Zero-copy video:** WGC hands over a BGRA texture on our D3D11 device. `VideoProcessorBlt` scales it and converts it to NV12 (BT.709, limited range), writing straight into a texture from an `IMFVideoSampleAllocatorEx` pool. That sample goes straight into the hardware encoder MFT, which shares the same device through `MFT_MESSAGE_SET_D3D_MANAGER`.
- **Encode once, use twice:** encoded packets (H.264 with a 1 s GOP and no B-frames, and AAC) go to the hub. The hub keeps a ring of the last N seconds and also feeds the open recording file. Starting a recording asks the encoder for a keyframe, so the file starts right away. MP4s are written in passthrough mode with no re-encode.
- **Bounded memory:** the NV12 pool is capped at 10 surfaces and the encoder input channel at 4 frames. The replay ring holds N + ~3 s of compressed data. If the encoder falls behind, new frames are dropped and counted ("dropped" in the UI). Memory does not grow.
- **Constant frame rate:** the capture thread ticks at 30/60 fps. On each tick it takes the newest WGC frame, or re-sends the previous one if nothing on screen changed. WGC only delivers frames when something changes; this keeps the MP4 at a steady 30/60 fps.
- **One clock for A/V sync:** video timestamps are tick times on the QPC clock. Audio packets are placed using WASAPI's `qpcPosition`, which is the same clock. Both are relative to the same start instant, so they cannot drift apart. Audio gaps (for example, loopback delivers nothing while nothing is playing) are filled with silence. The mixer runs 100 ms behind real time so late packets still land in the right place.
- **Errors, not panics:** no encoder, device lost, unwritable folder, a closed window, or a missing audio device all show up in the status line. Where possible the file is still finalized.

## Choices I made where the spec was open

- **`windows` crate instead of `windows-capture`.** Zero-copy needs the capture frame pool, the video processor and the MF encoder all on one D3D11 device that I create and control (video-support flag, multithread protection, MF device manager). `windows-capture` owns its own device and its encoder path copies frames through the CPU, so it didn't fit.
- **Output size keeps the source's aspect ratio.** "1080p" means 1080 lines tall; width comes from the source, rounded to a multiple of 16 and capped at 2560. A 1920×1080 screen gives exactly 1920×1080. A 16:10 screen gives 1728×1080. If a window is resized mid-recording, the picture is letterboxed inside the original frame size.
- **Rate control:** unconstrained VBR at the chosen average bitrate, with a keyframe every 1 s and no B-frames, so clips can start close to the requested moment. If an encoder ignores a setting, its default is used.
- **Instant Replay defaults:** on, 30 s, Alt+F10, with a beep. Clips start on a keyframe and are therefore up to about 1 s longer than requested, never shorter. If capture fails (for example a GPU driver reset), replay retries 3 times, 3 s apart. A closed window source is not retried.
- **Own window:** Swift never lists itself as a window source. While it is capturing a display (recording or replay) it hides its own window from all screen capture (`WDA_EXCLUDEFROMCAPTURE`, Windows 10 2004+). This also hides it from other screen-sharing apps. It is reset when capture stops.
- **Microphone off and system audio on by default.** Both use the current *default* devices. There is no device picker.
- **UI renderer:** eframe with `glow` (OpenGL), the smallest eframe backend. Its RAM use (~100 MB) is mostly the AMD OpenGL driver, not Swift.
- **Single instance:** launching Swift again brings the existing window to the front.

## Known limitations

- **Windows 10 1903+ is required** for capture. Turning off the yellow capture border needs Windows 11 (or Windows 10 build 20348+). The cursor toggle needs Windows 10 2004+. On older builds those options are ignored, and the reason is logged.
- A **minimized window source** produces no new frames; Swift repeats the last frame until the window is restored.
- **HDR displays** are captured as SDR (8-bit BGRA), so HDR content will look washed out or clipped.
- Window titles change, so a window source isn't remembered between runs. The chosen display is.
- If the **default audio device changes** mid-recording, that source goes silent until the next recording; the status line says so.
- No pause/resume, region selection, or per-app audio capture.
- Changing capture settings, or a window source closing, empties the replay buffer.
- Instant Replay records the *mixed* audio. You can't, for example, save a clip without your microphone after the fact.
- AV1 isn't offered (your encoder doesn't support it). HEVC isn't exposed in the UI.

---

## What was tested, and what wasn't

Everything below was built and run on a **Ryzen 5 5625U / Radeon Vega / Windows 11 Pro**, using the **GNU** toolchain, because the MSVC Build Tools weren't installed on that machine.

**Tested and working:**

- Release and debug builds (GNU). `cargo check --release --target x86_64-pc-windows-msvc` passes.
- 1080p30, 1080p60 and 720p60 display recordings: the AMD hardware encoder was selected, 0 dropped frames. ffprobe showed H.264 High, correct frame counts and frame rate, BT.709 tags, AAC 48 kHz stereo, and video and audio both starting at ~0 s with matching durations. Files decode with no errors.
- Instant Replay: a 10 s clip after 14 s of buffering came out 10.03 s (602 frames, with audio) and was written about 0.5 s after the request. In the GUI, a clip taken while the buffer held only 9 s saved those 8.7 s. A clip saved mid-recording (24 s), and the recording itself (10.6 s), both decode cleanly.
- Custom hotkey capture: clicking *Change…* and pressing Ctrl+Shift+S saved that combo. Pressing it globally then saved a clip, and F9 started and stopped recording at the same time.
- Software fallback (`SWIFT_FORCE_SOFTWARE=1`) produced a valid MP4.
- Window source capture (960×1080 window → 640×720): correct aspect ratio, no capture border.
- GUI: renders correctly; idle CPU ≈ 0.02 %; the global F9 hotkey starts and stops recording; closing the window mid-recording finalizes the MP4; minimize-to-tray hides the window, and it restores and repaints correctly; Swift's own window is excluded from display capture.

**Not tested — please check these first:**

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
