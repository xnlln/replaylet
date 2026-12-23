# Testing

`cargo test` runs 20 unit tests. They cover the replay buffer (page reuse, keyframes, late audio, cleaning up after a failed clip), the settings file, the messages between the two processes, output sizes, H.264 and HEVC headers, hotkeys, audio timing and the pause timer. GitHub runs them on every push with both Windows toolchains.

Capture and encoding need a real screen and graphics card, so they are checked by hand with the self-test below.

## Headless self-test (useful for bug reports)

```powershell
.\target\release\replaylet.exe --selftest 10
```

This records display 1 for 10 seconds using your saved settings, then writes the result (encoder, frames, dropped frames, file path) to `%APPDATA%\Replaylet\replaylet.log`. Options: `--fps 60`, `--height 720`, `--window "part of a window title"`, `--mic`, `--no-audio`, `--out C:\some\folder`. The exit code is 0 on success.

`--selftest 20 --clip 10` tests Instant Replay instead: it runs replay for 20 s, then saves a clip of the last 10 s. Other options: `--hevc` / `--h264` and `--cfr` / `--vfr`.

For a faster start with *Only while a fullscreen game is open*, set `REPLAYLET_PREWARM=1` before launching Replaylet. While waiting for a game, Replaylet prepares the graphics device and encoder without starting capture or opening audio. This reserves an encoder session and used about 18 MiB extra in testing, so it is off by default. Leave the variable unset to minimize paused memory. Replaylet rechecks the device, configuration and output size before reuse. Preparation failure falls back to normal startup.

`replaylet.exe --probe` prints what auto-pause sees: locked, display off, on battery, and whether a fullscreen app is in front. Run it with the game in front to check that it's detected.

## Known issue: dropped frames that come and go

On 23 December 2026, on a Ryzen 5 5625U with AMD hardware encoding, 60 fps captures **without sound** dropped about one frame in five for several minutes (up to a third in the running app). Captures with sound dropped none in the same minutes, and the build from before the rename behaved the same way.

It then stopped and could not be brought back: 11 more runs of the same build without sound dropped nothing, including three with the CPU at 100 %. The laptop stayed on mains power. The cause is unknown. Raising the system timer to 1 ms was tried and left out, because nothing showed that it helped.

If you see drops, please open an issue with your graphics card, whether sound was on, and the "pipeline stopped" line from `replaylet.log`.

## What was tested, and what wasn't

The app was called Swift when these results were recorded. Dates and builds are in the commit history.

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
- The smaller pools did not measurably reduce private memory. The stricter WGC interval produced 1,120 frames vs 1,189 over similar runs. Replaylet retains 3 WGC buffers, 4 initial and up to 10 NV12 surfaces, and the existing 90% interval request where supported. CFR skips the unused frame notification. Dirty-only rendering would need a way to reconstruct complete frames after skipping updates.
- In one cold start private memory went from 3.1 MiB to 16.4 after D3D, 23.5 after encoder setup, 24.4 after audio and 35.9 after WGC and the allocator. These are process snapshots, not GPU residency. D3D took 80 ms, encoder setup 236 ms (167 ms activation), StartCapture 1.4 ms and the first video processor call 22 ms.
- In a controlled games-only wait followed by a recording request, prewarming reduced the time from pipeline initialization to capture pacing from 341 to 54 ms. Private memory while waiting went from 2.75 to 20.57 MiB, thread count from 9 to 18, and both recordings had zero drops. This measured startup latency. The effect on game frame times is unknown.
- A full-motion trial at below-normal process priority reported 0.56% CPU, 10.85% 3D, 23.30% video, 94.84 MiB and zero drops vs 1.24%, 11.06%, 23.36%, 94.77 MiB and zero drops at normal priority. CPU varied considerably between runs. The default priority remains unchanged without game frame-time evidence.
- An experimental foreground-window location subscription caused 12,411 main-thread context switches in 15 s. Switching to shell fullscreen notifications plus foreground events reduced that to zero in the sample. The full-motion games-only run changed from 1.10% CPU, 6.87% 3D, 23.30% video and 95.08 MiB to 0.98%, 8.96%, 24.62% and 100.98 MiB. The second run dropped 2 frames vs 0. A separate concurrent capture/build run dropped one frame, and an early four-second layered-window stress run on an intermediate build dropped 33. Changes in GPU clocks and competing work limit comparisons.
- System audio was active. The adaptive backoff and timestamp placement passed unit tests. Theoretical silent polls fall from 40 to about 17 per second. Silent endpoint power savings and UI power use were not measured.

#### Functional tests

Release tests covered AMD H.264 CFR and HEVC VFR clips, static VFR, silent-track omission at 720p30, software H.264, saving a 30.32 s clip during recording, shortening replay to 5 s, disabling and restarting replay and quitting during recording. Reducing the duration dropped allocated ring pages from 45.25 to 9.75 MiB, then to zero when disabled. The final recording on quit lasted 4.00 s.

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
- **Agent / window split:** status, settings, clip, start/stop and quit over the pipe. Closing the window to the tray keeps the agent running; launching `replaylet.exe` again reopens the window, and a third launch doesn't create a duplicate. With tray mode off, closing the window quits both processes.
- **Shutdown:** sending the agent Windows' `WM_QUERYENDSESSION` + `WM_ENDSESSION` mid-recording finalized a valid 5.2 s MP4 in 83 ms.
- **Games-only mode** with no game in front: replay stays paused (`waiting for a fullscreen game`), and pressing the clip key explains why.
- Low-latency mode A/B: no measurable difference in video-engine load (24.3 % vs 24.5 %).
- Software fallback (`REPLAYLET_FORCE_SOFTWARE=1`) produced a valid MP4.
- Window source capture (960×1080 window → 640×720): correct aspect ratio, no capture border.
- GUI: renders correctly; idle CPU ≈ 0.02 %; the global F9 hotkey starts and stops recording; closing the window mid-recording finalizes the MP4; minimize-to-tray hides the window, and it restores and repaints correctly; Replaylet's own window is excluded from display capture.

**Not tested — please check these first:**

- **Valorant detection for *Only while a fullscreen game is open*:** during testing the game was never in front. Run `replaylet.exe --probe` from a shortcut or terminal while Valorant is in front (or Alt+Tab back quickly); it should print `fullscreen_app=true`.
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
