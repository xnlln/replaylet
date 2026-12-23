<p align="center"><img src="assets/logo.svg" width="120" alt=""></p>

<h1 align="center">Replaylet</h1>

<p align="center">A tiny screen recorder for Windows that remembers the last 30 seconds.<br>
Something good just happened? Press <b>Alt+F10</b> and it's saved as an MP4.</p>

<p align="center"><img src="assets/demo.gif" width="800" alt="Pressing Alt+F10 while a test picture plays; the Replaylet window then shows Clip saved"></p>

- **Instant replay** of the last 10 seconds to 5 minutes, plus normal recording. Both can run at once.
- **Light enough for gaming.** The graphics card does the work, so 1080p60 replay used about 1 % of a laptop CPU on the desktop and under 3 % during Valorant.
- **One 6 MB exe.** Nothing to install, no account, no internet connection.
- **H.264 or HEVC**, 720p or 1080p, 30 or 60 fps, with system sound and microphone.

## Get it

1. Download the zip from [Releases](https://github.com/xnlln/replaylet/releases) and unpack it anywhere.
2. Run `replaylet.exe`. Windows may warn about an unknown publisher because the app isn't signed: choose *More info*, then *Run anyway*.
3. Press **Alt+F10** to save a clip, or **F9** to start and stop a recording. Files go to `Videos\Replaylet`.

It needs Windows 10 version 1903 or newer. Every option is explained in the [user guide](docs/GUIDE.md).

> **Privacy:** instant replay is on from the first start. It keeps the last seconds of your screen and sound in memory only. Nothing reaches the disk until you press the key, and nothing ever leaves your PC. You can turn it off in the window.

## How it works

```
screen → GPU scale and convert → hardware encoder ─┬→ replay buffer in RAM → clip.mp4
sound  → mixer → AAC encoder ──────────────────────┘→ recording.mp4
```

- **Frames stay on the graphics card.** Windows.Graphics.Capture hands over a GPU texture, the D3D11 video processor converts it, and the hardware encoder reads it in place.
- **Saving is instant.** The buffer holds video that is already encoded, in shared pages. A clip takes a snapshot of those pages and writes them out without encoding again, while replay carries on.
- **Two processes.** Capture, tray and hotkeys live in a small background process. The window is a separate one, so closing it frees its roughly 90 MB.
- **It sleeps when it can.** An unchanged screen is not encoded again, and replay pauses while the screen is locked or off.

More in [Architecture](docs/ARCHITECTURE.md).

## Measured

1080p60 replay of a constantly moving picture, on a Ryzen 5 5625U laptop with integrated graphics:

| | |
|---|---|
| CPU | 0.8 to 1.0 % of the whole chip (2.3 to 2.6 % with Valorant running, in an earlier build) |
| Memory | about 100 MB, of which 40 MB is a 30 s buffer |
| Dropped frames | 0 of 112,516 in a 37 minute run ([but see this open issue](docs/TESTING.md#known-issue-dropped-frames-that-come-and-go)) |

Methods, older results and what has *not* been tested are in [Testing](docs/TESTING.md).

## Limits

- HDR screens are recorded as SDR, so bright scenes look washed out.
- Old games in true exclusive fullscreen can record as black. Use borderless mode.
- If you switch headphones while recording, system sound stops until the next recording.
- No region capture, pause button or separate audio tracks.
- Only tested on AMD graphics. Intel and NVIDIA use the same Windows interface but are unproven, so [reports](https://github.com/xnlln/replaylet/issues) are welcome.

## Build it

With [Rust](https://rustup.rs) on Windows:

```powershell
cargo build --release
cargo test
```

The result is `target\release\replaylet.exe`. `tools\package.ps1` makes the release zip.

## License

[MIT](LICENSE). The libraries inside the exe are listed in [THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt).
