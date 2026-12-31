<div align="center">

<img src="assets/opvs_icon.png" width="120" alt="OPVS Logo" />

# OPVS

### One native Rust media suite instead of a player, Hi-Fi audio station, browser, and watch-party app

_OPVS — Connecting People. Just like the good old days, except instead of Snake on a 3310, it's 4K movies, lossless FLAC, and synced watch parties with friends._

[![Release](https://img.shields.io/badge/Release-v1.0.0-2563EB?style=for-the-badge&logo=github)](https://github.com/opvs-app/opvs/releases/latest)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64-0078D6?style=for-the-badge&logo=windows11&logoColor=white)](https://github.com/opvs-app/opvs/releases/latest)
[![Rust](https://img.shields.io/badge/Rust-Native-18181B?style=for-the-badge&logo=rust&logoColor=white)](#under-the-hood)
[![Compositor](https://img.shields.io/badge/DirectComposition-4--Layer-7C3AED?style=for-the-badge)](#high-refresh-ui-with-0-fps-idle)
[![License](https://img.shields.io/badge/License-GPLv3-16A34A?style=for-the-badge)](LICENSE)

<br />

[**Русский**](README.md) &nbsp;·&nbsp; **English** &nbsp;·&nbsp; [**User Guide**](docs/GUIDE.en.md) &nbsp;·&nbsp; [**Download v1.0.0**](https://github.com/opvs-app/opvs/releases/latest) &nbsp;·&nbsp; [**Report Bug / Feature Idea**](https://github.com/opvs-app/opvs/issues)

</div>

---

> 🎄 **Happy Holidays & Happy New Year 2027, everyone!**  
> Big love to everyone stopping by over the holidays. Dropping the first public release of **OPVS v1.0.0** right under the tree. Here's to a year where everything builds cleanly on the first try, movies play with zero ads and zero desync, your favorite tracks hit just right, and you've always got good company to share a screen and an evening with. Grab it and enjoy the show!

---

## Sound familiar?

It's Friday night. You just want to watch a movie, spin a FLAC album, or catch an episode with a friend — and suddenly you're juggling five different apps:

- a classic video player with an interface straight out of 2007;
- a separate audio player just for WASAPI, CUE sheets, and a proper EQ;
- a browser drowning in tabs, ads, and extensions;
- a voice chat app just to talk while watching;
- a clunky watch-party website demanding sign-ups while still drifting out of sync.

**OPVS replaces that entire stack with a single fast, native Rust application.**  
No accounts. No telemetry. No Electron eating 2 GB of RAM while sitting idle.

---

## Why OPVS has no direct equivalent

There are plenty of great single-purpose tools out there — but **nothing else brings all of this together inside one native GPU pipeline**:

| Feature                                                                        | Classic Video Player | Hi-Fi Audio Player | Browser + AdBlock | Watch-Party Sites + Voice | **OPVS** |
| :----------------------------------------------------------------------------- | :------------------: | :----------------: | :---------------: | :-----------------------: | :------: |
| Hardware video (`libmpv`, D3D11, HDR→SDR)                                      |          ✅          |         ❌         |        ❌         |            ❌             |  **✅**  |
| Hi-Fi audio (`WASAPI Exclusive`, `SoXR VHQ`, `CUE`, **8,849 AutoEQ**)          |          ❌          |         ✅         |        ❌         |            ❌             |  **✅**  |
| Built-in **Widevine DRM** Web Theater + native AdBlock                         |          ❌          |         ❌         |        ✅         |            ⚠️             |  **✅**  |
| E2EE sync rooms (`AES-GCM`) for **both local files & web**                     |          ❌          |         ❌         |        ❌         |            ⚠️             |  **✅**  |
| Direct **P2P voice** + **Audio Ducking** + noise suppression, zero accounts    |          ❌          |         ❌         |        ❌         |            ⚠️             |  **✅**  |
| **P2P local file streaming** (NVENC HEVC 10-bit) + **per-viewer audio tracks** |          ❌          |         ❌         |        ❌         |            ❌             |  **✅**  |
| Sandboxed **Luau** plugins (`yt-dlp`, `Shikimori`) + built-in catalog          |          ❌          |         ⚠️         |        ⚠️         |            ❌             |  **✅**  |
| 4-layer **DirectComposition** (D2D1 glass, 180+ Hz active, **0 FPS** idle)     |          ❌          |         ❌         |        ❌         |            ❌             |  **✅**  |

> [!TIP]
> **Built to respect your hardware.**  
> Watching a local movie? The web engine isn't even loaded. Close a website? WebView2 is completely unloaded from RAM. Stop moving the cursor? The UI drops straight to **0 FPS**.

---

## Everything you get out of the box

### 🎬 Movies & shows — local files or the web

- **Powered by `libmpv`:** smooth D3D11 hardware decoding (`vo=gpu-next`, `hwdec=auto-safe`), accurate HDR→SDR tone mapping, audio/subtitle tracks, chapters, and live frame previews while scrubbing the timeline.
- **Built-in Web Theater:** YouTube, Twitch, Netflix, Spotify Web, and streaming sites with full **Widevine DRM** support. Open a site and the player bar smoothly steps out of the way.
- **OPVS Shield v2:** native network & cosmetic ad/tracker blocking built right into the engine — zero extensions to install, clean pages from the first second.

### 🤝 Watch-Party without accounts, middlemen, or desync

- **End-to-end encrypted rooms (`AES-GCM`):** create a room in one click, drop the invite code to a friend, and watch together in sync — whether it's a local MKV or a web stream.
- **Direct P2P WebRTC Mesh:** playback sync, chat, and voice go peer-to-peer for ultra-low ping, with automatic Dual-Active WSS and STUN/TURN fallback when NAT gets tough.
- **Smart room voice chat:** built-in noise suppression and **Audio Ducking** — when your friend talks, the movie gently dips and fades right back up when they finish.
- **Stream straight from your drive:** your friend doesn't have the file? Stream it directly from the host PC with hardware **NVENC HEVC 10-bit / H.264**. Best part: **every viewer can switch their own audio track on the fly** (original, dub, commentary — completely independent from the host).

### 🎧 Hi-Fi audio station for listeners who care

- **Audiophile-grade pipeline:** `WASAPI Exclusive`, `SoXR VHQ` resampling, `ReplayGain`, full `FLAC`, `DSD`, and `CUE` sheet support (both single-image and multi-file rips).
- **8,849 AutoEQ profiles built in:** pick your headphones from the catalog and apply a tuned parametric EQ in one click.
- **Made to look as good as it sounds:** **Waveform Seekbar**, full **Signal Path** visualization, full-resolution album art viewer, and native **Windows SMTC** integration (hardware media keys & Windows 11 OSD work even from the system tray).

### ⚡ High-refresh UI with 0 FPS idle

- **4-layer DirectComposition:** video (`libmpv`), web (`WebView2`), hardware **D2D1 glass blur** with native DWM drop shadows, and the `Slint` + `Skia` DX12 UI all live on dedicated GPU layers. Real glass blur over live video and web content without stutter.
- **Fluid when you move, silent when you watch:** 144 / 180 / 240 Hz animations during interaction, **0 redraws** at rest.
- **Omnibox & live media library:** a background indexer watches your folders in real time and delivers sub-millisecond fuzzy search across tens of thousands of files, complete with a folder tree, video thumbnails, and quick prefixes (`loc:`, `web:`, `dl:`).
- **Tailored to your setup:** detachable **OPVS Playlist** (stays open even when the main window hides to tray) and **OPVS Control**, freely resizable panels, custom themes/skins, live HSV/HEX accent picker, and fully customizable keybindings.

### 🧩 Sandboxed Luau plugins & built-in catalog

- Extensions run inside a safe **Luau** sandbox with granular permissions and SHA-256 verified auto-updates.
- **Included out of the box:**
  - **yt-dlp Downloader** — download video and audio from 1,000+ sites with a quality picker and live progress bar. Optional `yt-dlp.exe` and `FFmpeg` (unlocking 1080p/2K/4K muxing) install in **1 click** from _Settings → Updates & Catalog_, completely isolated from the player core.
  - **Shikimori Tracker** — automatic anime episode tracking for both local files and the Web Theater, playlist watched indicators, search, and OAuth2.

---

## The honest story behind OPVS

> [!NOTE]
> OPVS didn't start as a startup or a product roadmap. It started with one simple, relatable goal: **just watch a movie or anime with a friend** — without bloated proprietary sites, half-screen ads, forced accounts, and _"wait, pause, I'm 3 seconds behind"_.
>
> Over **two months**, that small idea grew wings and was **rewritten from scratch three times** until it became a full native Rust media suite with its own 4-layer Windows GPU compositor.
>
> There's no big company behind it, no formal software engineering background, and **no autonomous AI agents** churning out unreviewed code. Everything was built hand-in-hand in live pair-programming with **Gemini** — file by file, through hundreds of manual builds, GPU profiling sessions, tests, and architectural audits. Built to be a joy to use every single day — and now shared with everyone.

---

<details>
<summary><b>🔧 Under the hood (for the architecture & systems crowd)</b></summary>

- **Language & UI:** Rust (12-crate workspace), `Slint` (`SkiaWGPU30Renderer` on `wgpu` DX12), custom native Win32 platform layer without third-party windowing wrappers.
- **4-layer GPU pipeline:**
  1. `Layer 1` — child `libmpv` HWND (`vo=gpu-next`, `d3d11-flip=yes`).
  2. `Layer 2` — `ICoreWebView2CompositionController` with precise hit-tested input routing.
  3. `Layer 3` — hardware D2D1 effect graph (`GaussianBlur` → `Saturation`) + native `Compositor::CreateDropShadow()`.
  4. `Layer 4` — DX12 Skia UI (`PreMultiplied`), zero redraws when idle.
- **Zero-bloat core:** no bundled `ffmpeg.exe` / `yt-dlp.exe` — audio decoding & waveforms run in pure Rust (`symphonia`, `lofty`), video thumbnails via Windows Shell (`IShellItemImageFactory`).
- **Networking:** `webrtc-rs` (DataChannel Mesh for Syncplay, voice, and P2P video) + `AES-GCM` room encryption + Dual-Active WSS fallback.
- **Privacy-verified builds:** release scripts automatically scan `opvs.exe` to ensure zero local path or username leaks.

</details>

<details>
<summary><b>📸 Screenshots</b></summary>

<br />

|               Web Theater + Watch-Party + D2D1 Glass                |                    Clean YouTube with OPVS Shield v2                     |
| :-----------------------------------------------------------------: | :----------------------------------------------------------------------: |
| <img src="docs/screenshots/web_glass.png" alt="OPVS Web & Glass" /> | <img src="docs/screenshots/web_youtube.png" alt="OPVS YouTube Shield" /> |

|                  Omnibox + Waveform Seekbar                   |                         Hi-Fi Audio Stage + Signal Path                          |
| :-----------------------------------------------------------: | :------------------------------------------------------------------------------: |
| <img src="docs/screenshots/omnibox.png" alt="OPVS Omnibox" /> | <img src="docs/screenshots/hifi_signal_path.png" alt="OPVS Hi-Fi Signal Path" /> |

</details>

---

## 📦 Installation (Windows 10 / 11 x64)

Pick whichever fits you best:

| Package                                                                                  | Best for                                                                                                                                                                                       |
| :--------------------------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **[`OPVS_Setup_v1.0.0.exe`](https://github.com/opvs-app/opvs/releases/latest)**          | **Recommended.** Per-user installer (**no admin rights needed**) with shortcuts and an optional custom **Icon Pack** for **24 media formats** (`.mkv`, `.mp4`, `.flac`, `.cue`, `.mp3`, etc.). |
| **[`OPVS-v1.0.0-portable-win64.zip`](https://github.com/opvs-app/opvs/releases/latest)** | **Portable build.** Extract anywhere (even a USB drive) and run `opvs.exe` — all configs and data stay right next to the binary.                                                               |

> **Requirements:** Windows 10/11 (x64) and Microsoft Edge WebView2 Runtime (pre-installed on Windows 11).  
> **Want 1080p/4K downloads?** Open _Settings → Updates & Catalog_ and click Install next to `yt-dlp.exe` and `FFmpeg`.

---

## 🛠️ Building from source

```powershell
# Prerequisites: Rust (MSVC toolchain), Windows 10/11 x64, assets/libmpv-2.dll
cargo build --release -p opvs-app

# Full anonymized release build (Portable ZIP + Inno Setup installer + SHA256SUMS)
.\scripts\build_release.ps1
```

---

## 💬 Feedback & License

OPVS is open-source under the **GNU General Public License v3.0** ([`LICENSE`](LICENSE)).  
If OPVS makes your setup cleaner — **drop a star ⭐ on the repo**, it genuinely means a lot. Found a bug, have an idea, or made a slick custom theme/plugin? Hop into [Issues](https://github.com/opvs-app/opvs/issues) — you're always welcome!

_OPVS — Connecting People._ 🎬🎧
