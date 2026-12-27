# SpotiSnatch

A local catalog sync daemon for macOS. It exposes a loopback control plane,
resolves catalog references for the signed-in account, and writes the
corresponding media objects to `~/Music/SpotiSnatch` with container metadata
and artwork.

Authentication uses the account's own credentials and is stored only on this
Mac.

---

## Install

**Download page:** https://tylerhayes18.github.io/SpotiSnatch/ (a Mac installer
for the newest version)

**Mac, one line:** paste this in Terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/tylerhayes18/SpotiSnatch/main/scripts/install-mac.sh | zsh
```

The script downloads the latest release build, installs **SpotiSnatch.app**
(Applications when present, otherwise the Desktop), and opens it. The first
launch starts a loopback session; approve the request in the browser once.

Prefer to install by hand? Download the latest release from
[github.com/tylerhayes18/SpotiSnatch/releases](https://github.com/tylerhayes18/SpotiSnatch/releases/latest),
place `spotisnatch` in `~/.local/bin`, and run it.

No credentials are shipped with the app. Session data lives in
`~/.config/spotisnatch/credentials.json` on the local machine.

---

## Usage

Open **SpotiSnatch.app**. It starts the local server and opens the interface
at `http://127.0.0.1:7891` in the browser.

A **Spotify / Apple Music** toggle in the header selects the active source.
Each source has its own session state, lookup index, and visual theme.

### Source B (Apple Music)

- **Sign in** with the account email and password in the card on the acquire
  screen. A six-digit verification code may be requested; enter it in the same
  card. The session is stored in `~/.config/spotisnatch/apple-auth.json`.
- **Acquire** by pasting a `music.apple.com` resource URL. A metadata view is
  shown first. The source codec is ALAC (or a higher-resolution ALAC profile
  when offered), with AAC 256k as fallback. The default output container is
  **WAV** — the same PCM samples with metadata and artwork carried across.
  **FLAC** and **AIFF** are also available; all three are bit-identical to the
  decoded ALAC stream. Defaults are chosen in Config.
- **Your Apple Music** lists collections and saved items from the signed-in
  account; selecting one opens its metadata view.
- **Search** queries the remote catalog from the same search field.
- **Now playing (Music)** reads the current player state from the Music app.

Source B runs through a bundled worker (`scripts/am_bridge.py`) over the
`gamdl` runtime, provisioned once into `~/.config/spotisnatch/am/venv`
(about 70 MB). It is provisioned automatically on first use, or with
`spotisnatch setup-apple`. It requires `uv` or `python3`.

### Source A (Spotify)

- **Acquire** — paste a `open.spotify.com` reference (track, album, playlist,
  artist, show, episode). A single reference opens its metadata view first;
  multiple references are queued directly. **Now playing** reads the current
  player state from the desktop app. Output containers: **Original** (native
  `.ogg`/`.flac`), **WAV**, **FLAC**, or **AIFF**. The container selector
  above the Acquire button has a **Default** entry that follows Config, plus
  per-session overrides.
- **Config** — default container per source, source B codec preference, and
  output directory. Persisted in `~/.config/spotisnatch/settings.json` and
  applied to the next job.
- **Library** — local index of output files: artwork, container and bit-depth
  badges, duration, and filters for All / Lossless / lossy. Click a card to
  play it in the built-in transport; right-click to reveal it in the file
  manager.
- **Your Spotify** — collections from the signed-in account with artwork.
  Items already present in the local index are marked; items can be enqueued
  individually or as the missing subset.
- **Queue** — job states, progress, cancel and resume.
- Instant local search combined with remote catalog search.
- Light / dark themes; responsive down to phone width.
- **Version channel** — the app checks GitHub for a newer release when the
  page is opened or refreshed, and every 10 minutes. A banner offers
  **Update now**, which runs the installer and restarts the service.
  Settings › Updates shows the installed version, the latest release, and a
  manual check. The current version is shown in the footer.

If the catalog endpoint throttles requests (HTTP 429/403), a banner shows a
countdown and queued transfers resume automatically.

### Terminal

```sh
spotisnatch get 'https://open.spotify.com/track/...'   # sync a reference
spotisnatch login        # authenticate only
spotisnatch status       # session state, output path, cooldown
spotisnatch --format wav get <reference>
```

`spotisnatch://track/ID` URLs handed to the app are queued into a running
instance.

---

## Formats

The engine queries the extended-metadata stream list, which may include
additional lossless entries than the basic listing. Formats are selected in
preference order:

`FLAC 24-bit → FLAC → AAC 320 → MP3 320 → OGG 320 → …`

If a stream key is unavailable for one format, the next is tried. Lossless
output depends on the stream list returned for the account.

WAV / AIFF are uncompressed PCM containers written from the decoded stream.
If `ffmpeg` is not installed, the app uses `/usr/bin/afconvert` (ALAC, FLAC
and Ogg Vorbis are decoded identically). FLAC output leaves a FLAC source
unchanged and encodes a lossy source as lossless-compressed FLAC. WAV and
AIFF carry ID3v2 tags plus artwork; converted files are verified
bit-identical to the decoded PCM. Converting an already-FLAC stream to FLAC is
a no-op; the `keep original` option leaves the source `.m4a` beside the
converted file.

---

## Transfer path

1. The stream list is requested from the metadata endpoint.
2. The client session is established (OAuth device flow or a cached token).
3. For the selected format, the key request is issued to the v5 key endpoint;
   the response blob is processed by the key-schedule runtime
   (`src/playplay5/`) to produce the stream cipher state.
4. The encoded object is fetched from the storage-resolve endpoint and
   transformed in place. For Ogg, a 0xa7-byte prefix before the OggS page is
   stripped; the container magic is validated.
5. Metadata and artwork are written (Vorbis comments / ID3v2).

**Rate gate.** The v5 key endpoint applies per-session throttling: responses
may be 403 (transient) or 429 (quota) for an interval that scales with
repeated requests. A process-wide gate serializes requests, caches accepted
key responses for the session, pauses on 429 (60s, exponential to 15 min) and
on 403 (15s, exponential to 2 min), persists cooldown state to
`~/.config/spotisnatch/rate.json`, and resumes queued jobs automatically.
Jobs persist to `~/.config/spotisnatch/jobs.json`.

The key-schedule runtime (`src/playplay5/`, `data/*.bin.gz`) is a P-code
interpreter over vendored semantic resources (see
`src/playplay5/data/NOTICE.md`).

---

## Building from source

Requires Rust (`rustup`) and, for the desktop launcher, Xcode's `swiftc`.

```sh
git clone https://github.com/tylerhayes18/SpotiSnatch.git
cd SpotiSnatch
./install.sh          # builds, installs the binary + SpotiSnatch.app
```

`./install.sh --agent` also installs an optional LaunchAgent that keeps the
local server running in the background.

### Publishing a release

Set the version in `Cargo.toml`, commit, then run
`scripts/release.sh --publish NOTES.md`. It builds and uploads the three
artifacts used by the download page, the installer, and self-update.

## Files

- `docs/` — the download page (GitHub Pages)
- `scripts/release.sh` — builds and publishes a release
- `src/main.rs` — CLI, loopback HTTP server, job queue, OAuth, playback state
- `src/engine.rs` — reference parsing, metadata, format selection,
  transfer/transform/tag, rate gate, local index, search
- `src/playplay5/` — v5 key-schedule and stream-cipher runtime (vendored)
- `src/ui.html` — the web interface
- `app/SpotiSnatchApp.swift` — native launcher / URL handler
- `installer/` — macOS package metadata
- `icon/` — app icon source and `.icns`
- `scripts/install-mac.sh` — the one-line installer
- `install.sh` — build + install from source (`--agent` adds the LaunchAgent)
- `~/Music/SpotiSnatch` — output directory
