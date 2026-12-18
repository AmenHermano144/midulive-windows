<p align="center">
  <img src="docs/icon.png" width="128" height="128" alt="Midulive icon">
</p>

<h1 align="center">Midulive for Windows</h1>

<p align="center">
  <b>Go live everywhere at once. Native on Windows, light on your PC.</b><br>
  A native alternative to OBS, written in Rust. Windows port of <a href="https://github.com/midudev/midulive">Midulive</a> by midudev.
</p>

<p align="center">
  <a href="https://github.com/AmenHermano144/midulive-windows/releases/latest"><b>Download for Windows</b></a>
  &nbsp;·&nbsp;
  <a href="docs/GUIDE.md">Guide</a>
  &nbsp;·&nbsp;
  <a href="docs/DEVELOPMENT.md">Build from source</a>
</p>

<p align="center">
  <img src="docs/screenshot.png" alt="Midulive on Windows 11 with a horizontal and a vertical canvas, ready to stream to YouTube, Twitch, Kick and Instagram">
</p>

## Features

- **Multistream** to YouTube, Twitch, Kick, Instagram, TikTok, X, Facebook or any RTMP server. Encoded once, sent everywhere; a dropped destination reconnects on its own.
- **Horizontal and vertical at the same time**: a second 9:16 canvas with its own layout for TikTok, Instagram and YouTube Shorts.
- **Twitch and YouTube built in**: sign in and the stream key sets itself. Both chats in one panel, stream title and category without leaving the app, Twitch Enhanced Broadcasting.
- **Sources**: screen, window, camera, mic, computer audio, images, video, text, countdowns, web pages and on-screen chat.
- **Camera background removal** without a green screen, on the GPU with Windows ML (no extra runtime to install).
- **Hardware encoding on any GPU**: H.264 and HEVC on NVIDIA (NVENC), AMD (AMF) and Intel (Quick Sync) through Media Foundation, with a software H.264 fallback.
- **Recording** to MP4 straight from the stream, no second encode. The file stays playable even if your PC loses power.
- **Built for long streams**: adaptive bitrate when your upload struggles, and cameras, mics and captures that recover by themselves.
- **Updates itself**: when a new version is out, an **Update** button shows up in the title bar. One click downloads it, checks it and restarts Midulive on it, showing what's new since the version you had. Never in the middle of a stream.
- **Imports your OBS setup**: scenes, sources, audio filters and stream settings, from OBS on Windows or macOS.
- In **English and Spanish**.

## Light by design

Video never touches the CPU: capture (Windows.Graphics.Capture), compositing (Direct3D 11), scaling and hardware encoding (Media Foundation) share the same GPU textures on one Direct3D device. Only the preview is read back, at the size it's shown on screen. When nothing on screen changes, nothing is redrawn, and screen and browser captures only deliver frames when their content changes. No Electron, no bundled Chromium, no ffmpeg.

| Windows API | What it does |
| --- | --- |
| Direct3D 11 | Compositing (HLSL port of the Metal shader), NV12 output straight to the encoder |
| Windows.Graphics.Capture | Screens and windows, with or without the cursor, no yellow border on Windows 11 |
| WASAPI | Microphones and computer audio (loopback of the default output) |
| Media Foundation | Cameras, video files (hardware decoding), H.264 / HEVC / AAC encoding |
| DirectWrite · Direct2D · WIC | Text, countdowns, chat and alert cards, images |
| WebView2 | Browser sources, rendered off-screen with transparency |
| Windows ML (DirectML) | Person segmentation for background removal (MediaPipe Selfie Segmentation) |

## Install

1. Download the latest `Midulive-…-windows-x64.zip` from [Releases](https://github.com/AmenHermano144/midulive-windows/releases/latest).
2. Unzip it somewhere your user can write to, such as `%LOCALAPPDATA%\Programs`. Updates replace that folder, so Program Files only works if you update by hand.
3. Open `Midulive\Midulive.exe`, add your stream keys in **Settings → Stream** (`Ctrl+,`) and hold **Start Streaming**.

Requires 64-bit Windows 10 (version 1903) or Windows 11 and a graphics card with Direct3D 11. Browser sources use the WebView2 Runtime, which comes with Windows 11 and with Microsoft Edge on Windows 10.

## Build from source

You need [Rust](https://rustup.rs) (the `x86_64-pc-windows-msvc` toolchain) and Visual Studio 2022 Build Tools with the **Desktop development with C++** workload (for the linker and the Windows SDK's resource compiler).

```powershell
git clone https://github.com/AmenHermano144/midulive-windows; cd midulive-windows
cargo run --release
```

Signing in to Twitch or YouTube needs your own app credentials in `.env.local`: see [Development](docs/DEVELOPMENT.md#platform-credentials).

## Thanks

To [midudev](https://github.com/midudev) for [Midulive](https://github.com/midudev/midulive), the macOS app this port is based on, and to [OBS Studio](https://obsproject.com) and everyone who has built it over the years. For more than a decade they have made live streaming free and open for everyone, and their work is the bar every streaming app is measured against. Midulive shares no code with OBS Studio, but this port follows the paths OBS opened on Windows (Windows.Graphics.Capture, WASAPI loopback, Media Foundation encoders). Thank you.

## License

Based on Midulive by midudev (https://github.com/midudev/midulive).

Midulive is free software under the [GNU GPL v3](LICENSE), with two [additional terms](NOTICE.md):

- **Credit**: anything built from Midulive must say *"Based on Midulive by midudev"* in its About window.
- **Name and icon**: forks need their own name and icon. See [TRADEMARKS.md](TRADEMARKS.md).

Third-party notices are in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Platform logos are trademarks of their owners.
