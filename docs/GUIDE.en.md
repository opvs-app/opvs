<div align="center">

# OPVS User Guide

**The complete walkthrough of the interface, modes, Watch-Party, Hi-Fi audio, plugins, and keyboard shortcuts.**

[**← Back to README**](../README.en.md) &nbsp;·&nbsp; [**Руководство на русском**](GUIDE.md)

</div>

---

## Table of Contents

1. [60-Second Quick Start](#1-60-second-quick-start)
2. [Navigation & TopBar](#2-navigation--topbar)
3. [Omnibox — One Bar for Everything](#3-omnibox--one-bar-for-everything)
4. [Video Player & PlayerBar](#4-video-player--playerbar)
5. [Hi-Fi Audio Station (WASAPI, AutoEQ, Signal Path)](#5-hi-fi-audio-station-wasapi-autoeq-signal-path)
6. [Web Theater & OPVS Shield v2](#6-web-theater--opvs-shield-v2)
7. [Watch-Party: E2EE Rooms, Voice & P2P Streaming](#7-watch-party-e2ee-rooms-voice--p2p-streaming)
8. [Media Library & Playlists](#8-media-library--playlists)
9. [Plugins (Luau), yt-dlp & Shikimori](#9-plugins-luau-yt-dlp--shikimori)
10. [Updates, Catalog & Installing FFmpeg / yt-dlp](#10-updates-catalog--installing-ffmpeg--yt-dlp)
11. [Default Keyboard Shortcuts](#11-default-keyboard-shortcuts)
12. [Settings, Skins & Storage Modes](#12-settings-skins--storage-modes)
13. [FAQ & Diagnostics (F12)](#13-faq--diagnostics-f12)

---

## 1. 60-Second Quick Start

- **Play a movie or music:** drag and drop a file/folder right into the OPVS window, press **`Ctrl + O`**, or add your media folders in **Settings (`☰`) → Library Folders (Indexer)**.
- **Open a website (YouTube, Twitch, Netflix, streaming site):** click the **OPVS** logo (Home) to pick a quick-launch app — or just paste any URL into the **Omnibox** at the top and hit **`Enter`**.
- **Watch with a friend:** click **Room** in the top-left → enter a nickname → **Create E2EE Room** → copy the invite code and send it over.
- **Download 1080p/4K videos from YouTube & other sites:** open **Settings (`☰`) → Updates & Catalog** → click **Install** next to **`yt-dlp.exe Binary`** and **`FFmpeg for yt-dlp Plugin (1080p/4K)`**.

---

## 2. Navigation & TopBar

During video playback, the top bar automatically fades away when your mouse is idle and slides back in when you hover near the top edge.

| Control                                       | What it does                                                                                                                                                         |
| :-------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`OPVS` Logo**                               | Opens **Home** (quick-launch web services & bookmarks) without interrupting playback.                                                                                |
| **`Room` Pill**                               | Opens the **Watch-Party** card. While in a room, displays the room code, connection indicator, and peer count.                                                       |
| **Chat Icon** _(in a room)_                   | Opens the room chat & voice call drawer (with an unread message badge).                                                                                              |
| **`Share` / `TOGETHER` Button** _(in a room)_ | Switches the current local file into synchronized room playback.                                                                                                     |
| **`Player` / `Library`**                      | Toggles between the playback stage and your local media library.                                                                                                     |
| **Omnibox** _(center)_                        | Unified search across local files, the web, direct URLs, and plugins.                                                                                                |
| **Web Toolbar** _(only while a site is open)_ | `Sync All` / `Share`, `♥` (bookmark), `↻` (reload), **`1x`** (bypass if a site player is falsely blocked), `×` (close site and completely unload WebView2 from RAM). |
| **Globe Icon (TURN)**                         | Quick toggle/status for TURN relay on restrictive NAT networks.                                                                                                      |
| **`AD` Button**                               | Status and quick toggle for **OPVS Shield v2** (highlighted when a web session is active).                                                                           |
| **Pin Icon (`T`)**                            | Toggle **Always on Top**.                                                                                                                                            |
| **Mini-Player Icon (`I`)**                    | Switch to compact **Mini-Player** mode.                                                                                                                              |
| **Menu `☰`**                                 | Opens the unified **Settings** drawer on the right.                                                                                                                  |

> **Tip:** empty space on the TopBar acts as a native title bar — drag it to move the window, or double-click to maximize/restore.

---

## 3. Omnibox — One Bar for Everything

The Omnibox in the center of the TopBar searches your local library, web services, and active plugins at once.

- **Provider Pill on the left (`All ▾`):** click to cycle search scope (`All` → `Local` → `Web` → `Download` → `Shikimori`, etc.).
- **Quick prefixes:**
  - `loc: query` — search only your local library;
  - `web: query` — search the web / open URL;
  - `dl: url` — send a link directly to the **yt-dlp** plugin for quality selection and download.
- **Direct URLs:** paste any link (with the clipboard icon on the right or `Ctrl + V`) and hit `Enter`. Direct media streams (`.mp4`, `.mkv`, `.m3u8`) play natively in `libmpv`, while web pages open in the built-in Web Theater.
- **Input isolation:** while the Omnibox is focused, all single-key player shortcuts (`Space`, `I`, `F`, `S`, etc.) are disabled so typing never triggers playback actions. Press **`Esc`** to close the Omnibox and return focus to the player.

---

## 4. Video Player & PlayerBar

OPVS keeps **two clean worlds**: local files/streams show `PlayerBar`; opening a website smoothly hides `PlayerBar` so the site's own player gets the full canvas.

- **Timeline frame previews:** hover over the video seekbar to preview the exact frame at any timestamp.
- **Skip Opening:** click the on-screen button or press **`S`** to jump **+85 seconds** forward.
- **Mouse wheel on video:** smoothly adjusts volume.
- **Double-click video:** toggles fullscreen (`F`).
- **Right-click video / cover art:** opens the context menu.
- **Control Panel (`F7`):** video adjustments (brightness, contrast, saturation, gamma, aspect ratio), audio/subtitle track selectors, and Hi-Fi DSP.
- **Queue / Playlist (`P`):** opens the side playlist drawer.
- **Detachable floating windows:** both **OPVS Playlist** and **OPVS Control** can be popped out into standalone windows (detach button in the drawer header). A detached **OPVS Playlist** stays visible even when you minimize the main window to the system tray.

---

## 5. Hi-Fi Audio Station (WASAPI, AutoEQ, Signal Path)

Playing audio files (`FLAC`, `MP3`, `WAV`, `OPUS`, `ALAC`, `APE`, `WV`, `DSD`, `CUE` sheets) automatically switches OPVS into **Audio Stage**.

- **Waveform Seekbar:** renders the actual audio waveform of the track along the timeline.
- **Full-res album art:** click the cover art to inspect it at native resolution.
- **Signal Path:** click the format badge (`HI-FI` / `FLAC 24-bit ...`) in the center or bottom-right of `PlayerBar` to inspect the full audio chain — from source format and **SoXR VHQ** resampler to the active output device.
- **WASAPI Exclusive & DSP (`F7` → Audio):**
  - pick your output device and enable **WASAPI Exclusive** (bit-exact output bypassing the Windows mixer);
  - **SoXR VHQ** resampling and **ReplayGain** normalization;
  - **AutoEQ (8,849 profiles):** search your headphone model and apply a tuned parametric EQ in one click.
- **Windows SMTC:** hardware media keys and the Windows 11 media overlay work even when OPVS is minimized to the tray.

---

## 6. Web Theater & OPVS Shield v2

- **Launch:** pick a service on Home (click the `OPVS` logo), save custom bookmarks, or paste any URL into the Omnibox. Full **Widevine DRM** support (Netflix, Spotify Web, YouTube, Twitch, etc.).
- **OPVS Shield v2:** built-in network & cosmetic ad/tracker blocker works out of the box with zero browser extensions.
  - Manage filter list updates, domain whitelisting, or blocker mode in **Settings (`☰`) → Modules & Web AdBlock**.
  - If an overly strict rule breaks a video player on a streaming site, click **`1x`** on the Web Toolbar.
- **Zero idle RAM waste:** closing the web tab (**`×`** on the Web Toolbar) or starting a local file completely unloads WebView2 from memory.

---

## 7. Watch-Party: E2EE Rooms, Voice & P2P Streaming

### Creating & Joining a Room

1. Click **Room** in the top-left corner.
2. Enter your nickname and click **Create E2EE Room** (`AES-GCM` keys are generated locally — no accounts needed).
3. Click **Copy Invite** and share the code — your friend pastes it into the invite field and clicks **Join**.

### Synchronized Playback (Local Files & Web)

- **Local files:** if everyone has the file locally, click **Share** in the room card or TopBar. Play/pause, seeks, and speed sync directly over P2P.
- **Web Theater:** open a video on YouTube or any streaming site and click **Share / Sync All** on the Web Toolbar — everyone loads the same page and stays in sync.

### P2P Streaming from Host PC (No File Needed for Friends)

1. Enable **P2P Broadcast** in the room card (hardware-encoded via NVENC HEVC 10-bit / H.264).
2. Friends click **Watch Stream** in their room card.
3. **Independent audio tracks:** turn on **Multi-Audio** so every viewer can switch their own audio track (original, dub, commentary) on the fly without affecting the host.

### Voice Chat & DSP

- Open **Room Chat** (chat icon next to the room code) and join voice.
- In **Settings (`☰`) → Voice & DSP**, you can configure:
  - microphone/output devices + live mic test;
  - **RNNoise** neural noise suppression;
  - **Noise Gate** & **Compressor**;
  - **Audio Ducking** (automatically dips movie volume while someone speaks).
- On strict NATs where direct P2P cannot connect, configure a TURN relay in **Settings (`☰`) → Network & TURN**.

---

## 8. Media Library & Playlists

1. Open the **Library** tab (or **Settings (`☰`) → Library Folders (Indexer)**) and add your movie, anime, and music folders.
2. The background indexer scans files, reads tags & `CUE` sheets, builds separate **Video** and **Audio** folder trees, and fetches video thumbnails.
3. Use **in-library search**, type filters, **Play Random**, and **right-click** any folder or item (enqueue, play, reveal in Explorer).
4. **Playlists:** in the Queue drawer (`P`), save and switch custom playlists, and drag the drawer's left edge to resize it freely.

---

## 9. Plugins (Luau), yt-dlp & Shikimori

Manage all extensions in **Settings (`☰`) → Plugins (Luau)** (enable/disable, plugin settings, reload, or open `plugins/`).

### yt-dlp Downloader

1. First install the binaries from the built-in Catalog (see [Section 10](#10-updates-catalog--installing-ffmpeg--yt-dlp)).
2. Switch the Omnibox pill to **Download** (or type `dl: ` followed by a video/audio URL).
3. Pick a quality (`4K`, `2K`, `1080p`, `720p`, `Audio only`) — a live progress bar appears at the bottom with cancel and quick-open actions.
4. Change the downloads folder or MP4 merge behavior in the plugin's settings.

### Shikimori Tracker

- Automatically tracks anime episodes for both local files and the Web Theater.
- Marks watched episodes directly in the playlist and shows a quick status pill on the player/web bar.
- Configure OAuth2 sign-in, mirrors, and folder bindings in **Settings (`☰`) → Plugins (Luau) → Shikimori → Settings**.

---

## 10. Updates, Catalog & Installing FFmpeg / yt-dlp

Open **Settings (`☰`) → Updates & Catalog**:

- **OPVS Updates:** checks GitHub Releases and installs updates with SHA-256 verification.
- **1-Click `yt-dlp.exe` & `FFmpeg` Installation:**
  - **`yt-dlp.exe Binary`** — required for the downloader plugin;
  - **`FFmpeg for yt-dlp Plugin (1080p/4K)`** — optional component that unlocks high-resolution muxing (1080p / 2K / 4K). Installed strictly inside `plugins/yt-dlp/bin/` and never touches the player core.
- If the list doesn't populate immediately, click the catalog refresh button in the same section.

---

## 11. Default Keyboard Shortcuts

All shortcuts bind to physical keys (working identically on any keyboard layout) and can be freely rebound in **Settings (`☰`) → Hotkeys**.

| Key                             | Action                                     |
| :------------------------------ | :----------------------------------------- |
| **`Space`**                     | Play / Pause                               |
| **`←`** / **`→`**               | Seek -5s / +5s                             |
| **`Ctrl + ←`** / **`Ctrl + →`** | Seek -30s / +30s                           |
| **`↑`** / **`↓`**               | Volume +5% / -5%                           |
| **`M`**                         | Mute                                       |
| **`PgUp`** / **`PgDn`**         | Previous / Next Track                      |
| **`R`**                         | Cycle Repeat (Off / Track / List)          |
| **`Z`** / **`X`** / **`C`**     | Speed: `1.0x` / `-0.1x` / `+0.1x`          |
| **`,`** / **`.`**               | Previous / Next Frame                      |
| **`F`**                         | Fullscreen                                 |
| **`S`**                         | Skip Opening (+85s)                        |
| **`T`**                         | Always on Top                              |
| **`I`**                         | Mini-Player                                |
| **`P`**                         | Playlist / Queue                           |
| **`F7`**                        | Control Panel (EQ / Video / Tracks)        |
| **`F12`**                       | Diagnostics & Live Logs                    |
| **`Ctrl + O`**                  | Open File                                  |
| **`Esc`**                       | Close Omnibox / overlays / exit fullscreen |

---

## 12. Settings, Skins & Storage Modes

- **Skins & Appearance:** Light/Dark mode, built-in and custom skins, live **HEX/HSV accent** picker, and background texture.
- **Language:** instant **RU / EN** switch without restarting.
- **System & Window (Windows):** minimize to tray, start with Windows (optionally minimized), pause on minimize, and one-click file associations with the **24-format Icon Pack**.
- **Where data is stored:**
  - **Installed (`OPVS_Setup`):** settings & library DB in `%APPDATA%\OPVS`; cache & plugins in `%LOCALAPPDATA%\OPVS`.
  - **Portable (`portable.flag` next to `opvs.exe` or `--portable` flag):** everything stays right inside the app folder.

---

## 13. FAQ & Diagnostics (F12)

- **No 1080p / 4K options in `yt-dlp`:** check **Settings → Updates & Catalog** and make sure **FFmpeg for yt-dlp Plugin** is installed.
- **A streaming site's player won't load:** click **`1x`** on the Web Toolbar or temporarily whitelist the domain in **Modules & Web AdBlock**.
- **Need to report a bug with logs:** press **`F12`** (or **Settings → Diagnostics**) to open live logs and copy the diagnostic dump.
