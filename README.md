# Takelo

Small, fast, open source screen recorder for Windows. Scenes, sources, a sound mixer and instant clips, in one file of less than 1 MB.

![Takelo main window](docs/white.png)

## Download

Get `Takelo.exe` from the [latest release](https://github.com/Gambo00/Takelo/releases/latest). One file, nothing to install. Runs on Windows 10 (version 2004 or newer) and Windows 11.

The file has no paid signature, so Windows SmartScreen may warn: *More info* > *Run anyway*. [Below](#why-you-can-trust-it) you see how to check that the file is genuine.

## Start

1. Start `Takelo.exe`.
2. Your main monitor is already there. Press **Record**.
3. Press **Stop**. The video is in `Videos\Takelo`.

## What it can do

- **Sources:** monitors, single program windows, pictures and text. Move and resize them directly in the preview.
- **Scenes:** prepare several layouts and switch between them, also while recording.
- **Sound:** what the PC plays and the microphone, each with its own volume. The microphone is off until you switch it on.
- **Instant clips:** keeps the last 15 seconds to 5 minutes. One key saves them after something great has happened.
- **Up to 4K and 120 frames per second** as MP4 (H.264 and AAC), the format that common players and video editors expect.
- **Keys that work while another program is in front:** Ctrl+F9 starts and stops, Ctrl+F10 saves a clip, Ctrl+F11 switches the microphone. You can change them.
- **Safe against crashes:** if the recording is cut off, everything up to the last seconds can still be played.

The bar at the bottom turns over while Takelo records, so one glance is enough:

![Black design while recording](docs/black.png)

## Small footprint

Measured with the finished program on one PC (Ryzen 5 5600X, RTX 3070 Ti, 1920 x 1080 at 60 frames per second):

| | Memory | Processor |
| --- | --- | --- |
| Open, with preview | 21 MB | about 0.6 % |
| Recording a monitor | 35 MB | about 0.3 to 0.9 % for the recording itself |

The graphics card does the heavy work. Without a suitable one the encoder of Windows takes over and needs more processor time. With the quality *Good*, 1080p at 60 frames per second needs at most about 173 MB per minute, and far less when little moves.

Instant clips are kept in a temporary file, not in memory. It is deleted when Takelo closes.

## Why you can trust it

- **Everything is open.** The complete source code is here. Its only outside building block is the [Windows library for Rust](https://github.com/microsoft/windows-rs) from Microsoft.
- **The download comes from this code.** GitHub builds it in public, not a private PC. Compare the checksum with the one in the release, or let GitHub confirm it:

  ```powershell
  Get-FileHash Takelo.exe
  gh attestation verify Takelo.exe --repo Gambo00/Takelo
  ```

- **It never connects to the internet.** No account, no tracking, no update check. Your videos stay on your PC.
- **The microphone is off** until you switch it on, and Takelo does not even open it before.

This is an early version. It has automatic tests, but nobody has tried it on many different PCs yet. If something does not work, please open an [issue](https://github.com/Gambo00/Takelo/issues).

## Limits

- No live streaming and no webcam yet.
- On Windows 10 a yellow frame appears around a window while it is being recorded. Windows draws it and it is not in the video. Monitors have no frame.
- Films in protected players (for example Netflix) stay black.
- Sound of the PC is recorded as a whole, not for single programs.

## Build it yourself

Install [Rust](https://rustup.rs), then:

```powershell
.\build.ps1          # builds build\Takelo.exe
.\build.ps1 -Test    # also runs the tests
.\build.ps1 -Real    # also records the real screen for a moment and checks the files with ffmpeg
```

| File in `src` | Content |
| --- | --- |
| `capture.rs`, `audio.rs` | Where pictures and sound come from |
| `gpu.rs`, `engine.rs` | Builds the picture and keeps everything running |
| `encode.rs`, `mp4.rs`, `replay.rs` | Compresses, writes files, keeps the instant clips |
| `ui.rs`, `app.rs` | Drawing, controls and the window |
| `scene.rs`, `system.rs` | Settings and small services of Windows |

`Takelo.exe --data <folder>` keeps settings and recordings in that folder, for example on a USB stick.

## License

[MIT](LICENSE). Use it, change it and share it for free, also at work.
