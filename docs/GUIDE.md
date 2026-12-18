# Midulive guide

## Getting started

1. Open **Settings → Stream** (`Ctrl+,`), paste the stream key of each platform and turn it on. For Twitch and YouTube, **Connect** fills it in for you.
2. Add sources with **+** in the Sources panel. Drag them in the preview to move and resize (they snap to edges and center; hold `Shift` to resize freely).
3. Hold **Start Streaming** until it fills up (or press `Ctrl+Shift+S`). Stopping works the same way.

If Windows blocks the camera or microphone, turn on **Let desktop apps access your camera** (and microphone) in Settings → Privacy & security.

At 50 or 60 fps, **Eco preview** limits the preview to 30 fps while streaming and recording at the configured rate. Click the fps indicator in the status bar to turn it off for a full-rate preview.

## Shortcuts

| Keys | Action |
| --- | --- |
| `Ctrl+Shift+S` | Start / stop streaming |
| `Ctrl+Shift+R` | Start / stop recording |
| `Ctrl+1` … `Ctrl+9` | Switch scene |
| `Ctrl+,` | Settings |
| `Ctrl+Z` / `Ctrl+Y` | Undo / redo |
| `Ctrl+C` / `Ctrl+V` | Copy / paste a scene or source |
| Arrows | Nudge the selected source |
| `Ctrl++` / `Ctrl+-` | Chat text size |
| `Ctrl+Q` | Quit |

About, **Check for Updates** and **Quit** are also in the **⋯** menu of the title bar.

## Destinations

| Platform | Where to find the key | Notes |
| --- | --- | --- |
| YouTube | **Connect to YouTube**, or YouTube Studio → Go live | Supports HEVC |
| Twitch | **Connect to Twitch**, or Creator Dashboard → Settings → Stream | Up to 8500 kbps. Enhanced Broadcasting optional |
| Kick | Dashboard → Settings → Stream URL & Key | Use the server URL Kick gives you |
| Instagram | instagram.com → Create → Live video | Vertical. Audio is sent at 44.1 kHz, as Instagram requires |
| TikTok | LIVE Studio / LIVE Producer | Needs RTMP access on your account; paste the server URL too |
| X | Media Studio → Producer → Sources | Requires Premium |

The **Destinations** switches work mid-stream: turning one on joins it right away, turning one off asks first and the rest keep streaming. A destination that drops retries after 1, 2, 4 and 8 s, then every 10 s.

## Vertical canvas

Turn it on in **Settings → Video** (1080×1920, 720×1280 or 4:5). It has its own position, crop and visibility for every source, and is encoded separately. In **Settings → Stream**, pick which destinations get it (Instagram and TikTok switch to it automatically). The top bar switches which canvas the preview shows and edits. Recording always uses the main canvas.

**YouTube horizontal and vertical at once**: **Settings → Stream → Add YouTube vertical** creates a second YouTube output with its own key. It can go out as a separate live stream (YouTube shows it in the Shorts feed) or as part of the same one: in YouTube Studio's vertical preview, choose **Encoder** and that second key, then click **Go live** once both signals arrive. Chat follows both streams in the same panel, your messages go to both and viewer counts add up.

## Twitch

- **Connect to Twitch** (Settings → Stream → Twitch) opens the browser to authorize Midulive. If your build has no Twitch app built in, first paste the **Client ID** of an app you registered at [dev.twitch.tv/console](https://dev.twitch.tv/console/apps) (client type **Public**, `http://localhost` as redirect URL) in the field above the button; no password is ever typed in the app. The stream key, chat and stream info (title, category, tags, language) appear in the side panel.
- **Enhanced Broadcasting**: Twitch picks the qualities it wants for your PC; Midulive encodes them all on the graphics card and sends them over one connection. With **Dual Format** it also sends the vertical canvas.
- **Test mode**: Twitch receives the stream (Enhanced Broadcasting included) but doesn't publish it or notify followers. Check the result in Twitch Inspector.
- Chat moderation commands (`/ban`, `/slow`, `/raid`…) autocomplete as you type.

## YouTube

**Connect to YouTube** (Settings → Stream → YouTube) signs in with your Google account, fills in the server and key, and adds the live chat to the side panel while a stream is live.

## Chat

- Click a message to show it on stream, with its author's picture and emojis. Click it again (or its ✕ in the preview) to hide it.
- The **Chat** source shows the latest Twitch and/or YouTube messages on the canvas, in one of several styles (bubbles, panel, transparent, light) with adjustable text, colors and spacing. Without a live chat, the preview shows sample messages that never go out on stream.
- Messages removed by moderators disappear from the canvas too.

## Effects and sources

- **Effects** for any source with an image: rounded or circular mask, border, shadow and **background removal** for cameras (no green screen, on the GPU with Windows ML).
- **Scenes** switch with a cut, fade or fade through black, from 150 ms to 1.5 s.
- **Browser source**: any `http(s)` URL or local HTML file (a path like `C:\overlays\chat.html` works), with a transparent background and custom CSS, at up to 60 fps. It runs in WebView2 off-screen, only while visible in some scene, and only sends a frame when the page changes. Page audio is not captured.
- **Screen and window captures** use Windows.Graphics.Capture. On Windows 11 there is no yellow capture border. A minimized window can't be captured (Windows stops drawing it), and Windows toasts show up in screen captures: turn on **Do not disturb** while streaming if you don't want them on stream.

## Recording

`Ctrl+Shift+R` records to MP4 or FLV, reusing the stream's encoded video (no second encode). The MP4 is finalized every few minutes, so a crash or power cut keeps everything up to that point. Recording stops cleanly if less than 2 GB of disk space is left.

## Staying live

- **Adaptive bitrate**: if your upload can't keep up, the bitrate drops until the network recovers, then climbs back. A single slow destination drops frames without hurting the others.
- Cameras, microphones, screen and system audio captures reopen by themselves if Windows stops them, a device is unplugged or the default output changes. A lost encoder session is recreated without cutting the stream.
- **Pre-flight checks** warn about a muted or silent mic, a black source or a destination without a key.
- **Controls → Resync audio and video** flushes the send queues and restarts from a keyframe.
- The status bar shows GPU usage and whether compositing and encoding really run on the GPU and hardware. Click it for details and one-click fixes.

## Importing from OBS

With Midulive closed:

```powershell
.\Midulive.exe --import-obs --dry-run   # preview
.\Midulive.exe --import-obs             # import
```

Imports the active OBS profile and scene collection (from `%APPDATA%\obs-studio`; collections made with OBS on a Mac work too): canvas, encoder, bitrates, recording folder, stream service, Aitum Multistream outputs, microphone and the main canvas's scenes and sources. Your previous settings are backed up first, and a report lists anything without an equivalent. `--obs-dir <folder>` reads another OBS installation.

## Files

- Settings: `%APPDATA%\Midulive\config.json` (only your user can read it: it holds your stream keys).
- Log: `%LOCALAPPDATA%\Midulive\Logs\midulive.log`.
- Browser sources: `%LOCALAPPDATA%\Midulive\WebView2`.
