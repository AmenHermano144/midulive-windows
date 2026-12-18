# Development

Requires 64-bit Windows 10 (1903) or Windows 11, stable Rust with the `x86_64-pc-windows-msvc` toolchain and Visual Studio 2022 Build Tools (**Desktop development with C++**: the MSVC linker and the Windows SDK, whose `rc.exe` embeds the icon and version).

```powershell
cargo run --release                         # run
cargo fast                                  # incremental development build, then run .\target\debug\midulive.exe
cargo test                                  # tests, including UI tests in a headless window (run them in debug)
python scripts\make-icon.py                 # regenerate the pixel-art icon (resources\Midulive.ico, needs Pillow)
.\scripts\licenses.ps1                      # regenerate THIRD_PARTY_LICENSES.md after changing dependencies
.\scripts\package.ps1                       # build dist\Midulive-X.Y.Z-windows-x64.zip
.\scripts\release.ps1 0.5.0                 # publish a release (see below)
```

`cargo fast` disables local ThinLTO only for the Midulive binary. It keeps the dev optimization level and leaves dependencies and release builds unchanged. Use the same command between edits to reuse the incremental cache.

Debug builds open a console window with the log; release builds are GUI-only and the command-line options (`--selftest`, `--import-obs`) attach to the console they're launched from.

## Platform credentials

Twitch and YouTube sign-in need OAuth apps of your own. They are not in the code, so a fork can't present itself as this app. Users can paste them in **Settings → Stream** (the Twitch and YouTube destinations); a build can also embed them, and then those fields are hidden. To embed them, put them in `.env.local` (ignored by git); `build.rs` reads it at compile time:

```sh
MIDULIVE_TWITCH_CLIENT_ID=...
MIDULIVE_YOUTUBE_CLIENT_ID=...
MIDULIVE_YOUTUBE_CLIENT_SECRET=...
```

Environment variables with the same names work too, at build time or at run time. If you create `.env.local` after a build, touch `build.rs`.

- **Twitch**: register an app at [dev.twitch.tv/console/apps](https://dev.twitch.tv/console/apps) with client type **Public** (`http://localhost` works as redirect URL). Sign-in uses the OAuth device code flow. The Client ID can also be set in **Settings → Stream**.
- **YouTube**: create an OAuth client of type **Desktop app** in [Google Cloud Console](https://console.cloud.google.com/apis/credentials), enable **YouTube Data API v3** and add your account as a test user. The secret of a desktop client is not confidential. It can also be set in **Settings → Stream**. The live chat is polled (5 quota units per request, 10,000 a day by default): every 4 s while busy, up to 12 s when quiet.

## Releases

```powershell
.\scripts\release.ps1 0.5.0       # build, (sign) and publish v0.5.0
.\scripts\package.ps1             # only build and zip the current version in dist\
```

`package.ps1` builds the release binary, copies it as `Midulive\Midulive.exe` with `LICENSE`, `NOTICE.md`, `TRADEMARKS.md` and `THIRD_PARTY_LICENSES.md`, and zips the folder as `dist\Midulive-X.Y.Z-windows-x64.zip` with its SHA-256 and the release notes grouped from the conventional commits since the previous tag. If `MIDULIVE_SIGN_CERT` names the thumbprint of a code-signing certificate in your store, the executable is signed with `signtool` (with an RFC 3161 timestamp) before zipping.

`release.ps1` commits `chore(release): vX.Y.Z` (the version in `Cargo.toml`), runs `package.ps1`, pushes the commit with the tag and creates the GitHub release with the zip, its SHA-256 and the notes. It needs `gh` signed in with push access to the repository. If anything fails before the push, it undoes the release commit.

### How the app updates

The packaged app (`Midulive.exe` inside its `Midulive` folder) asks GitHub for the latest release of `AmenHermano144/midulive-windows` when it opens and every 6 hours (**Settings → General → Check for updates**, or **⋯ → Check for Updates…**). If it's newer, an **Update** button shows up in the title bar. Clicking it (never while streaming or recording) downloads the zip, checks its SHA-256, extracts it next to the app (`.Midulive-update`, same volume) and requires the new `Midulive.exe` to carry the announced version in its version resource. If the running executable is Authenticode-signed, the new one must be signed by the same publisher, so a tampered release can't be installed even if its SHA-256 matches. Unsigned builds rely on HTTPS and the SHA-256.

The app then quits and a copy of the new executable relaunches with `--finish-update`. It waits for the app to close (Windows can't rename a folder while an executable inside it is running), swaps the two folders with three renames that roll back if one fails, and opens the new version. If the app's folder isn't writable (Program Files), the button opens the release page instead.

The profile remembers the last version that opened it (`last_version`). When a newer one opens it, the app reads the notes of every release in between from GitHub and shows them as a timeline. Without network, it tries again the next time.

The download and verification have a network test (`cargo test -- --ignored downloads_and_verifies_the_latest_release`), and `MIDULIVE_UPDATE_FROM` (see Diagnostics) rehearses the whole update against the latest release.

## Diagnostics

The app logs to `%LOCALAPPDATA%\Midulive\Logs\midulive.log` (`MIDULIVE_LOG_DIR` to change it): the GPU and encoders it found, streams starting and stopping, every destination's connections and reconnections, adaptive bitrate changes, devices and captures that reopen, and the exact thread and location of a crash. `MIDULIVE_CONFIG_DIR` uses an alternative settings folder.

`MIDULIVE_UPDATE_FROM=0.1.0` makes the app look for updates as if it were that version, to rehearse an update against the latest release.

`MIDULIVE_FAULTS` simulates failures to rehearse recovery (seconds after each capture starts; each happens once): `screen-stop`, `camera-stall`, `mic-stall`.

```powershell
$env:MIDULIVE_FAULTS = "screen-stop=15,camera-stall=20,mic-stall=25"; .\Midulive.exe
```

End-to-end test without the UI (composites, encodes, records and streams):

```powershell
cargo run -- --selftest --secs 5 rtmp://127.0.0.1:1935/live
cargo run -- --selftest --list    # detected displays, windows, cameras and microphones
$env:MIDULIVE_FRAME_TIMINGS = 1; cargo run --release -- --selftest --1080p60 --secs 10   # per-frame timings
cargo run --release -- --selftest --1080p60 --secs 20 --measure-gpu --video clip.mp4 --image logo.png
cargo run --release -- --selftest --1080p60 --secs 12 --video clip.mp4 --reveal --transition
```

With `--measure-gpu`, the `gpu` samples add up the CPU time spent submitting compositor work (both canvases, in ns) and count the scaled previews. The regular CPU and memory samples cover the app process (one core = 100%, private bytes in MiB), excluding the separate WebView2 processes. Use `--cover --remove-bg` with a video to exercise covered sources. Use `--reveal` to remove an opaque cover halfway through a recording and verify that the video resumes in sync with its audio.

Other selftest options include `--hevc`, `--software`, `--flv`, `--camera`, `--mic`, `--display`, `--window <id>`, `--video <path>`, `--browser <url>`, `--effects`, `--remove-bg`, `--vertical`, `--late-vertical`, `--preview-vertical`, `--transition`, `--chat <interval-ms>`, `--snapshot <file.png>`.

Long-running tests:

```powershell
cargo test --locked day_long_recording -- --ignored                        # 26 h of accelerated recording index
cargo test --locked repeated_publications_release_native_sessions -- --ignored   # 50 stream/record start-stops
cargo test --release ui_frame_costs -- --ignored --nocapture               # CPU per window repaint
```

## How it stays light

- One Direct3D 11 device (multithread-protected) is shared by capture, compositing, scaling and encoding: screen frames are copied GPU to GPU, the compositor writes NV12 into textures with a render target per plane, and the hardware encoders read those textures through the Media Foundation DXGI device manager. Video never goes through the CPU except the preview, which is rendered at its on-screen size and read back once per frame on the compositing thread.
- An unchanged scene isn't recomposited. Windows.Graphics.Capture and the WebView2 visual capture only deliver frames when their content changes.
- Expensive work only exists while used: the vertical encoder, person segmentation and each web page. With no preview, stream or recording, screen capture drops to 1 fps and the camera eventually stops (its light goes off).
- Both canvases share the reduced copies of strongly downscaled textures. Live textures are keyed by frame publication because the pools recycle textures. Covered videos with known duration can skip image decoding while their audio and clock keep running.
- Image loads (decoded with WIC and uploaded to the GPU off the compositing thread) invalidate the scene on completion. Hidden rasters stay available for up to 180 seconds within 256 MiB. When the system's memory load passes 85 % the limits fall to 15 seconds and 32 MiB, and above 95 % all hidden images are released.
- The chat keeps up to 512 cached files or 16 MiB of compressed data, whichever comes first. Chat sources share unchanged message content and reuse column buffers of matching dimensions.
- Text, countdowns and chat messages are laid out with DirectWrite and drawn with Direct2D in memory, off the compositing thread for the chat column.
- Own RTMP/RTMPS client and MP4/FLV muxers, no ffmpeg. Each destination writes straight from the shared packet buffer.
- Chat clients and dropped destinations sleep until there is something to do.

## Architecture

```
src/
  config.rs            persistent settings (scenes, sources, destinations, output)
  i18n.rs              English / Spanish UI text
  engine/
    core.rs            compositing thread (two canvases, transitions), encoding, adaptive bitrate, stats
    compositor.rs      scene → layers, image cache, chat and alert cards (rendered by platform::render)
    segment.rs         background removal (platform::ml)
    browser.rs         browser source (platform::web)
    devices.rs         screens, windows, computer audio, cameras and microphones
    media.rs           video file player
    video_encoder.rs   H.264 / HEVC sessions, keyframe clock, recovery
    enhanced.rs        Twitch Enhanced Broadcasting (multitrack Enhanced RTMP)
    audio.rs           mixer and AAC
    rtmp.rs, flv.rs    RTMP(S) client, FLV / AMF0
    output.rs          multistream fan-out with reconnection
    recorder.rs        MP4 / FLV recording
  twitch/              OAuth (device code), Helix API, IRC chat, chat commands
  youtube/             OAuth (PKCE, local port), Data API, chat polling
  ui/                  GPUI interface
vendor/gpui-pre/       GPUI 0.3.12 with performance patches and the Windows manifest (see its MIDULIVE.md)
crates/platform/       safe wrappers over Windows APIs: all `unsafe` FFI lives here
  d3d.rs, frame.rs     shared Direct3D 11 device, GPU/CPU frames and pools
  render.rs            compositor shaders (HLSL), box reduction, NV12 scaling
  capture.rs           Windows.Graphics.Capture (displays, windows)
  audio.rs, camera.rs  WASAPI capture and loopback, Media Foundation cameras
  media.rs             Media Foundation file reader (hardware decoding)
  encode.rs, aac.rs    Media Foundation H.264 / HEVC and AAC encoders
  draw.rs              DirectWrite / Direct2D / WIC
  web.rs               WebView2 composition hosting captured with WGC
  ml.rs                person segmentation with Windows ML
  input.rs, net.rs     global mouse buttons, WSAPoll
  process.rs, fs.rs, sysinfo.rs, trust.rs   process, files, GPU counters, version and signatures
```

The app crate has no `unsafe` code: `src/main.rs` declares `#![forbid(unsafe_code)]`. Everything that needs it (Win32, COM and WinRT calls, callbacks, mapped GPU memory) lives in `crates/platform`, with a `SAFETY` comment on every block (`cargo clippy -p midulive-platform -- -W clippy::undocumented_unsafe_blocks`).

## Translations

Every visible string carries both languages next to the code that uses it: `tr("Escenas", "Scenes")` for fixed text and `trf!("{n} fuentes", "{n} sources")` for formatted text. Tests run in Spanish. Logs and the `--selftest` / `--import-obs` command-line output are not translated.

## Third-party licenses

[`THIRD_PARTY_LICENSES.md`](../THIRD_PARTY_LICENSES.md) lists the licenses of every Rust crate in the app, the Lucide icons (ISC) and the trademark notice for platform logos. `package.ps1` copies it next to the executable. Regenerate it with `.\scripts\licenses.ps1` (needs `cargo install --locked cargo-about --features cli`). The GPUI crate in `vendor/` uses Apache-2.0 and has a `MIDULIVE.md` describing the local changes.
