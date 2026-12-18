# Swift

A small, hardware-accelerated screen recorder for Windows 10/11, written in Rust with egui.

- Builds to a single `swift.exe` (about 6 MB). It needs no runtime installs: no WebView2, no .NET, no FFmpeg DLLs. Everything it uses ships with Windows.
- Captures with **Windows.Graphics.Capture**. Scaling and BGRA→NV12 conversion run on the **D3D11 video processor**. Encoding uses the **Media Foundation H.264 hardware encoder** (AMD AMF on Radeon). Audio is captured with **WASAPI** and encoded to AAC. Video and audio go into one MP4.
- Video frames stay on the GPU the whole time. The CPU never touches a pixel.

Measured on a Ryzen 5 5625U (Radeon Vega iGPU), recording 1080p, release build:

| | CPU (whole chip) | RAM (working set) |
|---|---|---|
| Idle, window open | ~0.02 % | ~100 MB (mostly the AMD OpenGL driver used by the UI) |
| Recording 1080p30 + system audio | ~0.7 % (~9 % of one core) | ~60 MB headless / ~100 MB with UI |
| Recording 1080p60 + system audio | ~1.0 % (~12 % of one core) | ~70 MB headless |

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
| **Save to** | Output folder (default `Videos\Swift`). Files are named `Recording_YYYY-MM-DD_HH-MM-SS.mp4`. |
| **Hotkey** | Global start/stop key. Default **F9**; presets include F7, F8, F10, Ctrl+F9, Alt+F9, Ctrl+Shift+R, Ctrl+Alt+R. Works while Swift is minimized or in the tray. |
| **Hide to tray / Minimize to tray** | Tray icon: left-click shows the window; right-click menu has Start/Stop, Show, Quit. The icon's ring turns red while recording. |

While recording, the window shows a blinking red dot, a `REC HH:MM:SS` timer, the frame count and the number of dropped frames. The status line at the bottom shows which encoder is in use and any errors.

Closing the window, or choosing Quit from the tray, while recording stops the recording and **finalizes the MP4 before exiting**.

Settings are saved to `%APPDATA%\Swift\swift.ini`. If a `swift.ini` exists next to the exe, that file is used instead (portable mode). The log is at `%APPDATA%\Swift\swift.log`.

## How to confirm hardware encoding is active

1. Swift's status line shows **`Encoder: AMD H.264 hardware encoder (hardware)`** after you start a recording. The same line is in `%APPDATA%\Swift\swift.log` as `encoder selected: …`.
2. **Task Manager → Performance → GPU 0**: set one of the graphs to **Video Encode**. It rises while recording. The 3D graph moves a little too; that is the video processor doing the scaling and color conversion.
3. In Task Manager's **Details** tab, `swift.exe` should sit at about 0–2 % CPU while recording.

To compare against software encoding, start Swift with `SWIFT_FORCE_SOFTWARE=1` set. It then uses the Microsoft software H.264 encoder, which is the same path as the automatic fallback.

## Headless self-test (useful for bug reports)

```powershell
.\target\release\swift.exe --selftest 10
```

This records display 1 for 10 seconds using your saved settings, then writes the result (encoder, frames, dropped frames, file path) to `%APPDATA%\Swift\swift.log`. Options: `--fps 60`, `--height 720`, `--window "part of a window title"`, `--mic`, `--no-audio`, `--out C:\some\folder`. The exit code is 0 on success.

---

## Architecture

```
src/
  main.rs      entry point, single-instance guard, eframe window
  ui.rs        egui UI (idle = no repaints; 4 Hz repaint only while recording)
  tray.rs      tray icon + menu (tray-icon / muda)
  recorder.rs  controller thread (commands from UI / hotkey / tray), recording lifecycle, --selftest
  gpu.rs       one D3D11 device (video support, multithread-protected) + MF DXGI device manager
  capture.rs   WGC frame pool → D3D11 video processor (scale + BGRA→NV12) → pooled NV12 MF samples
  encoder.rs   MF sink writer: H.264 (HW MFT, SW fallback) + AAC → MP4
  audio.rs     WASAPI loopback + mic, timestamp-aligned mixing
  sources.rs   display / window enumeration
  config.rs    settings + ini file
  log.rs, util.rs, icon_gen.rs (procedural icon, also used by build.rs to make the .ico)
```

Threads per recording: **capture**, **audio**, **encoder**, plus the long-lived **controller** thread and the UI thread.

- **Zero-copy video:** WGC hands over a BGRA texture on our D3D11 device. `VideoProcessorBlt` scales it and converts it to NV12 (BT.709, limited range), writing straight into a texture from an `IMFVideoSampleAllocatorEx` pool. That sample goes to the sink writer, which shares the same device through `MF_SINK_WRITER_D3D_MANAGER`, so the AMD encoder reads the GPU texture directly.
- **Bounded memory:** the NV12 pool is capped at 10 surfaces and the encoder channel at 8 messages. If the encoder falls behind, new frames are dropped and counted ("dropped" in the UI). Memory does not grow.
- **Constant frame rate:** the capture thread ticks at 30/60 fps. On each tick it takes the newest WGC frame, or re-sends the previous one if nothing on screen changed. WGC only delivers frames when something changes; this keeps the MP4 at a steady 30/60 fps.
- **One clock for A/V sync:** video timestamps are tick times on the QPC clock. Audio packets are placed using WASAPI's `qpcPosition`, which is the same clock. Both are relative to the same start instant, so they cannot drift apart. Audio gaps (for example, loopback delivers nothing while nothing is playing) are filled with silence. The mixer runs 100 ms behind real time so late packets still land in the right place.
- **Errors, not panics:** no encoder, device lost, unwritable folder, a closed window, or a missing audio device all show up in the status line. Where possible the file is still finalized.

## Choices I made where the spec was open

- **`windows` crate instead of `windows-capture`.** Zero-copy needs the capture frame pool, the video processor and the MF encoder all on one D3D11 device that I create and control (video-support flag, multithread protection, MF device manager). `windows-capture` owns its own device and its encoder path copies frames through the CPU, so it didn't fit.
- **Output size keeps the source's aspect ratio.** "1080p" means 1080 lines tall; width comes from the source, rounded to a multiple of 16 and capped at 2560. A 1920×1080 screen gives exactly 1920×1080. A 16:10 screen gives 1728×1080. If a window is resized mid-recording, the picture is letterboxed inside the original frame size.
- **Rate control:** unconstrained VBR at the chosen average bitrate, with a keyframe every 2 s. If an encoder refuses these settings, Swift falls back to the encoder's defaults and logs it.
- **Own window:** Swift never lists itself as a window source. During a display recording it hides its own window from all screen capture (`WDA_EXCLUDEFROMCAPTURE`, Windows 10 2004+). This also hides it from other screen-sharing apps while recording. It is reset when you stop.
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
- AV1 isn't offered (your encoder doesn't support it). HEVC isn't exposed in the UI.

---

## What was tested, and what wasn't

Everything below was built and run on a **Ryzen 5 5625U / Radeon Vega / Windows 11 Pro**, using the **GNU** toolchain, because the MSVC Build Tools weren't installed on that machine.

**Tested and working:**

- Release and debug builds (GNU). `cargo check --release --target x86_64-pc-windows-msvc` passes.
- 1080p30, 1080p60 and 720p60 display recordings: the AMD hardware encoder was selected, 0 dropped frames. ffprobe showed H.264 High, correct frame counts and frame rate, BT.709 tags, AAC 48 kHz stereo, video and audio both starting at ~0 s with matching durations, and a keyframe every 2 s.
- Software fallback (`SWIFT_FORCE_SOFTWARE=1`) produced a valid MP4.
- Window source capture (960×1080 window → 640×720): correct aspect ratio, no capture border.
- GUI: renders correctly; idle CPU ≈ 0.02 %; the global F9 hotkey starts and stops recording; closing the window mid-recording finalizes the MP4; minimize-to-tray hides the window, and it restores and repaints correctly; Swift's own window is excluded from display capture.

**Not tested — please check these first:**

1. **An MSVC build and link** (`cargo build --release` with the VS Build Tools), including that the icon and manifest get embedded. Right-click the exe → Properties should show the icon.
2. **Tray icon clicks:** left-click to show, and the right-click menu (Start/Stop, Show, Quit). The underlying code paths were exercised, but no actual tray clicks were made.
3. **Microphone recording** (`Microphone` toggle), alone and mixed with system audio.
4. **A/V sync by ear/eye:** record a video playing on screen for a few minutes and check lip sync at the end. Timestamps line up by design and in ffprobe, but there was no clap test.
5. **Long recordings** (30+ minutes) and file sizes at your usual bitrate.
6. **Resizing a window source** mid-recording, and closing it (recording should stop and save).
7. **A second monitor**, and unplugging one mid-recording.
8. **Unwritable output folder** (e.g. `C:\Windows`): you should see an error in the status line, not a crash.
9. **Sleep/resume or a GPU driver reset** while recording: it should stop with a "graphics device was lost" message.
