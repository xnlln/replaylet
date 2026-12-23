# User guide

## Using it

| Control | What it does |
|---|---|
| **Source** | A display, or a single window. Click the box or **Refresh** to re-list windows. |
| **Resolution** | 1080p (default) or 720p (output height) |
| **Frame rate** | 30 fps (default) or 60 fps |
| **Codec** | **H.264** (default; plays everywhere) or **HEVC/H.265**: same quality at about ⅔ the bitrate, so smaller files and less replay RAM. Playing HEVC on Windows needs the free *HEVC Video Extensions*, and some apps (e.g. Discord previews) don't show it. If HEVC isn't available, Replaylet falls back to H.264 and says so. |
| **Encoder preset** | Performance / Balanced (default) / Quality. Maps to the encoder's quality-vs-speed setting. |
| **Bitrate** | **Auto** (default): 8 Mbps @1080p30, 12 Mbps @1080p60, 5 Mbps @720p30, 7.5 Mbps @720p60 (HEVC: ⅔ of that). Untick for a manual slider (1–50 Mbps). |
| **Skip unchanged frames** | On by default. When nothing on screen changes, nothing is converted or encoded; Replaylet waits for Windows' "new frame" signal and re-sends the last frame only twice a second. A static 6 s screen produced 14 frames instead of 360. Games change every frame, so this mostly saves power on the desktop and in menus. Files get a variable frame rate; turn this off if your video editor has trouble with that. |
| **Audio** | System audio (loopback of the default output device) and/or Microphone (default capture device), mixed into one AAC track (48 kHz stereo, 192 kbps) |
| **Show cursor** | Include the mouse pointer |
| **Instant replay** | On/off and length (10 s – 5 min). See above. |
| **Run** | *Only while a fullscreen game is open* and *Pause on battery power* (both off by default). Replay always pauses while the screen is locked or off. |
| **Save clip key** | Global hotkey that saves the replay buffer. Default **Alt+F10**. |
| **Clip sound** | Beep when a clip is saved (or a different sound if saving failed). |
| **Record key** | Global start/stop recording key. Default **F9**. |
| **Save to** | Output folder (default `Videos\Replaylet`) for both recordings (`Recording_YYYY-MM-DD_HH-MM-SS.mp4`) and clips (`Clip_…`). |
| **Hide to tray / Close / minimize to tray** | Closes the window and keeps Replaylet running in the tray. This frees the ~100 MB the window uses. Tray icon: left-click shows the window; the right-click menu has Start/Stop recording, Save replay clip, Show, Quit. The icon's ring turns red while recording. |

Capture settings (source, resolution, fps, bitrate, audio, cursor) are locked while recording. If replay is running, changing them restarts the replay buffer a moment later, which empties it. The header shows a green dot and `REPLAY 30/30 s` while the buffer is running and full.

While recording, the window shows a blinking red dot, a `REC HH:MM:SS` timer, the frame count and the number of dropped frames. The status line at the bottom shows which encoder is in use and any errors.

Closing the window (with *Close / minimize to tray* off), choosing Quit from the tray, or **shutting down / logging off Windows** while recording stops the recording and **finalizes the MP4 before exiting**.

`replaylet.exe --background` starts Replaylet in the tray without opening the window, which is handy for a shortcut in `shell:startup`.

Settings are saved to `%APPDATA%\Replaylet\replaylet.ini`. If a `replaylet.ini` exists next to the exe, that file is used instead (portable mode). The log is at `%APPDATA%\Replaylet\replaylet.log`.

## Instant Replay (clipping)

Instant Replay is **on by default**. While Replaylet is running, even minimized, in the tray, or behind a game, it keeps the last *N* seconds of your screen and audio, already encoded, in RAM. Press **Alt+F10** (changeable) and those seconds are saved as `Clip_YYYY-MM-DD_HH-MM-SS.mp4` in your output folder. You hear a short beep when the clip is written, which is useful in fullscreen games.

- **Length:** 10 s, 15 s, 30 s (default), 1 min, 2 min or 5 min. The clip starts on the keyframe just before that point, so it is never shorter than what you asked for, and at most about 1 s longer.
- **Cost:** the same capture and hardware encoder as recording, running all the time: about 1–2 % CPU at 1080p60 on a 5625U. RAM is the bitrate × length: about 48 MB for 30 s at 12 Mbps, or about 450 MB for 5 min (about ⅓ less with HEVC). The UI shows the estimate. Replaylet allocates 256 KiB pages as encoded bytes arrive. Quiet scenes can use much less RAM than the estimate. The ring retains up to 2 MiB of spare pages and reuses them as old keyframes expire.
- **Auto-pause:** replay always pauses while the screen is locked or the display is off. It can also pause on battery, or run *only while a fullscreen game is open* (both are options). While paused there is no capture and no encoding, so Replaylet is idle. The header shows `REPLAY PAUSED · reason`.
- **Saving a clip is instant.** The clip writer takes a snapshot of the index and shares the encoded pages with replay. It streams packets to MP4 on a background thread without re-encoding. A 30 s clip takes well under a second to save.
- **Clipping while recording works.** Recording and replay share one encoder, so pressing the clip key mid-recording costs nothing extra.
- When you turn replay off, the capture pipeline only runs while you are recording, so Replaylet is completely idle.

### Custom hotkeys

Click **Change…** next to *Save clip key* or *Record key*, then press the combo you want. You can use F1–F24 on their own, or any key with Ctrl / Alt / Shift. Plain letters, digits and Space need a modifier, so they don't hijack typing. Esc cancels. Replaylet rejects a combo that is already used by the other action, and the status line tells you if another app has already registered it. Hotkeys are global: they work in games and while Replaylet is hidden.

### Gaming notes

- **Use borderless / windowed fullscreen.** Windows.Graphics.Capture records what the desktop compositor shows. Most modern games use flip-model presentation even in "fullscreen", which works. Old games that use true *exclusive* fullscreen may record as black. Switch those games to borderless.
- **Capture a display, not the game window**, if the game recreates its window when you change modes or resolution.
- Replaylet's capture and encode threads ask Windows for multimedia scheduling (MMCSS "Capture" / "Audio"). They also try to raise their GPU scheduling priority. That only works when Replaylet runs as administrator; the log says whether it worked. This helps when the game pushes the CPU/GPU to 100 %.
- **Battery:** Instant Replay keeps the GPU's video encoder busy while it runs. Use *Pause on battery power* or *Only while a fullscreen game is open*.
- While replay is capturing a display, Replaylet's own window is hidden from **all** screen capture, including Discord and Teams screen share. It shows as black there. That is what keeps it out of your clips.

## Replaylet and gaming (tested with Valorant)

Measured on the 5625U with Valorant running at 120–170 FPS. Replaylet replay ran at 1080p60 with 0 dropped frames. Valorant's own stats overlay was readable in the saved clip.

- **Anti-cheat:** Replaylet doesn't inject into or hook the game. It uses the same Windows capture API as OBS's display and window capture, and global hotkeys use the standard `RegisterHotKey`. It was tested alongside Valorant (Vanguard), but no game's anti-cheat has approved it.
- **Use "Windowed Fullscreen"** if a clip ever comes out black. Valorant's "Fullscreen" mode normally captures fine on Windows 11, but borderless never fails.
- **Starting capture causes one ~100–250 ms hitch** in the game: Windows reconfigures the compositor. Replaylet therefore starts capture once and doesn't stop and restart it mid-match. With *Only while a fullscreen game is open*, capture starts when the game window appears (usually in the lobby) and keeps running for 2 minutes after you alt-tab away.
- **iGPU sharing:** on a Vega iGPU, Replaylet's color conversion shares the GPU with the game (~3–7 % of the 3D engine), while encoding runs on the separate video engine. If you're GPU-bound, **720p** or **30 fps** replay roughly halves Replaylet's share.
- **AMD Software (Adrenalin)** has its own Instant Replay with default hotkeys such as Ctrl+Shift+S. Don't run both. If a key is taken, Replaylet shows *"… is already used by another app"*.
- Pick a clip key the game doesn't use. A key Replaylet registers globally is swallowed and won't reach the game.

## How to confirm hardware encoding is active

1. Replaylet's status line shows **`Encoder: AMDh264Encoder (H.264, hardware)`** (or `AMDh265Encoder (HEVC, hardware)`) (the name comes from the driver) once replay or a recording is running. The same line is in `%APPDATA%\Replaylet\replaylet.log` as `encoder selected: …`.
2. **Task Manager → Performance → GPU 0**: set one of the graphs to **Video Encode**. It rises while recording. The 3D graph moves a little too; that is the video processor doing the scaling and color conversion.
3. In Task Manager's **Details** tab, `replaylet.exe` should sit at about 0–2 % CPU while recording.

To compare against software encoding, start Replaylet with `REPLAYLET_FORCE_SOFTWARE=1` set. It then uses the Microsoft software H.264 encoder, which is the same path as the automatic fallback.
