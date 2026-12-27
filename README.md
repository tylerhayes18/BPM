# SpotiSnatch

A personal Spotify downloader for macOS. It saves **Spotify's own audio
streams** — the best quality your account gets (FLAC lossless when licensed,
otherwise Vorbis 320k) — decrypted, tagged with cover art, into
`~/Music/SpotiSnatch`.

Uses your own Spotify Premium account. Not for redistribution.

---

## Install (for a friend, or your agent)

**Download page:** https://tylerhayes18.github.io/SpotiSnatch/ (the newest version, with steps for opening
it the first time)

**Mac, one line, nothing else to install.** Paste this in Terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/tylerhayes18/SpotiSnatch/main/scripts/install-mac.sh | zsh
```

Or hand your agent this prompt:

> Install SpotiSnatch by running: `curl -fsSL https://raw.githubusercontent.com/tylerhayes18/SpotiSnatch/main/scripts/install-mac.sh | zsh`
> Then open the SpotiSnatch app on my Desktop and sign me in with my Spotify account.

The script downloads the prebuilt app, puts **SpotiSnatch.app** on your Desktop,
and clears Gatekeeper's "downloaded from the internet" block. Then it opens the
app. Sign in with your own Spotify Premium account when the browser asks — this
one-time step is required and creates your own private login on your Mac.

Prefer to do it by hand? Grab the latest release from
[github.com/tylerhayes18/SpotiSnatch/releases](https://github.com/tylerhayes18/SpotiSnatch/releases/latest),
drop `spotisnatch` into `~/.local/bin`, and run it.

No Spotify credentials are shipped with the app. Your sign-in lives only in
`~/.config/spotisnatch/credentials.json` on your own Mac.

---

## Using it

Double-click **SpotiSnatch.app** on the Desktop. It starts a small local server
and opens the UI at `http://127.0.0.1:7891` in your browser.

A **Spotify / Apple Music** switch sits in the header. Each side is its own
environment with its own sign-in, search, library and look.

### Apple Music (new)

Flip the header switch to **Apple Music**. The whole look changes to an
Apple-style interface (SF-ish type, red accent, pill controls).

- **Sign in** with your Apple Account email and password in the card on the
  Download screen. Apple may ask for a six-digit verification code; enter it in
  the same card. The login is stored on this Mac in
  `~/.config/spotisnatch/apple-auth.json`.
- **Download** works the same way: paste an Apple Music song/album/playlist/
  artist link (or `https://music.apple.com/…`) and preview first, then download.
  Formats are **ALAC lossless** (or hi-res ALAC when Apple offers it), falling
  back to **AAC 256k**. Apple's ALAC arrives wrapped in `.m4a`, which browsers
  can't decode, so the default output is **WAV** — the same PCM samples,
  re-wrapped with tags and cover art. **FLAC** and **AIFF** are available too;
  all three are bit-identical to the ALAC stream. Pick the default in Settings.
- **Your Apple Music** lists your Apple Music library playlists and your
  library songs, with covers; click one to preview and download.
- **Search** the Apple Music catalog from the same search box (songs, albums,
  playlists, artists).
- **Now playing (Music)** pulls the track currently playing in the Apple Music
  app.

Apple support is a small bundled bridge (`scripts/am_bridge.py`) to the
`gamdl` library, installed once into `~/.config/spotisnatch/am/venv`
(about 70 MB). The app installs it automatically the first time the Apple
Music side is opened, or run `spotisnatch setup-apple`. It needs `uv` or
`python3` on the machine.

- **Download** — paste a Spotify link (track, album, playlist, artist, show,
  episode) and hit Download. One link shows a preview with cover art and the
  track list first. **Now playing** grabs the track currently playing in the
  Spotify desktop app. Output format: **Original** (Spotify's own `.ogg`/`.flac`),
  **WAV**, **FLAC**, or **AIFF**. The format bar above the Download button has a
  **Default** button that follows the format saved in Settings, and WAV / FLAC /
  AIFF / Original override it for the session.
- **Settings** — choose the default file format for each service (Spotify:
  Original / WAV / FLAC / AIFF; Apple Music: WAV / FLAC / AIFF / Original .m4a),
  Apple quality (prefer lossless over AAC; keep the original `.m4a` next to the
  converted file), and the download folder. Settings persist in
  `~/.config/spotisnatch/settings.json` and take effect on the next download.
- **Library** — everything you've downloaded, read from disk: album art, format
  badges (FLAC 16-bit, Vorbis), duration, filter by All / Lossless / 320k. Click
  a card to play it in the built-in player; right-click to reveal it in Finder.
- **Your Spotify** — your playlists and Liked Songs with covers. Click one to
  see it: tracks already in your library are marked **HAVE IT**, and every row
  has its own download button. With one click you can download only the tracks
  you don't have yet.
- **Queue** — live jobs, what each is doing, cancel or resume.
- Search the library instantly, and search Spotify at the same time.
- Light / dark theme; works on a phone-width window.
- **Updates** — SpotiSnatch checks GitHub for a newer release when you open or refresh the page, and every 10 minutes. When
  one exists a banner offers **Update now**, which downloads the new version and
  relaunches the app. Settings › Updates shows your version, the latest release,
  and a manual check. The current version is shown in the footer.

If Spotify rate-limits the audio license, a banner shows a live countdown and
downloads resume by themselves.

### Terminal

```sh
spotisnatch get 'https://open.spotify.com/track/...'   # one link; album/playlist/etc
spotisnatch login        # sign in only
spotisnatch status       # sign-in state, output folder, cooldown
spotisnatch --format wav get <link>
```

`spotisnatch://track/ID` links handed to the app queue straight into it.

---

## Quality

The downloader asks Spotify's extended-metadata for the track's audio files,
which includes **FLAC lossless** entries that plain track metadata doesn't
list. Formats are tried best-first:

`FLAC 24-bit → FLAC → AAC 320 → MP3 320 → OGG 320 → …`

If Spotify refuses a format's license, the next one is tried. Lossless FLAC
needs Spotify's lossless entitlement on your account; without it tracks still
come down at Vorbis 320k.

WAV / AIFF are uncompressed PCM containers written by `ffmpeg` from the
finished stream — lossless when the source was FLAC. If `ffmpeg` isn't
installed, the app uses macOS's built-in `/usr/bin/afconvert` (ALAC, FLAC and
Ogg Vorbis are all decoded the same way, bit-identical). FLAC output keeps a FLAC
source untouched and encodes a lossy source as lossless-compressed FLAC. WAV
and AIFF get ID3v2 tags plus cover art; converted files are bit-identical to
what was decoded (verified by PCM checksum). Converting an already-FLAC stream
to FLAC is a no-op, and a `keep original` Apple setting leaves the source
`.m4a` beside the converted file.

---

## How the crypto works

Spotify refuses the legacy audio-key API (`error audio key 0 1`, see
librespot#1649) for newer accounts. SpotiSnatch handles that:

1. Tries the legacy audio key + `AudioFile` path (librespot 0.8).
2. On refusal, uses the modern **PlayPlay v5** flow: `POST /playplay/v1/key/{file_id}`
   → 24-byte license → the PlayPlay engine derives the cipher → the encrypted
   object comes from Spotify's `storage-resolve` CDN → decrypted locally.
3. Strips Spotify's 0xa7-byte proprietary Ogg header, verifies the container
   (`OggS`/`fLaC`), writes tags and cover art (Vorbis comments / ID3).

**License quota.** The PlayPlay license endpoint is rate-limited per account:
a burst goes through, then 403/429 for a while. A shared gate serializes
requests, caches granted licenses, pauses on 429 (60s, doubling to 15 min) and
on 403 (15s, doubling to 2 min), persists the cooldown to
`~/.config/spotisnatch/rate.json`, and resumes waiting jobs automatically.
Jobs persist to `~/.config/spotisnatch/jobs.json` too.

The PlayPlay engine (`src/playplay5/`, `data/*.bin.gz`) is a clean-room P-code
runtime derived from SpotiRip-Lossless (CC BY-NC-SA 4.0), ported to Rust in
[Davidonchik/rustify](https://github.com/Davidonchik/rustify) (MIT); the v2
deobfuscator came from a GitHub issue attachment on librespot#1649. Used only
for interoperability with your own Spotify account.

---

## Building from source

Needs Rust (`rustup`) and, for the desktop launcher, Xcode's `swiftc`.

```sh
git clone https://github.com/tylerhayes18/SpotiSnatch.git
cd SpotiSnatch
./install.sh          # builds, installs the binary + SpotiSnatch.app on your Desktop
```

`./install.sh --agent` also installs an optional LaunchAgent that keeps the
local server running in the background. It is not enabled by default.

### Publishing a release

Set the version in `Cargo.toml`, commit, then run `scripts/release.sh --publish NOTES.md`. It builds and uploads the
three files that the download page, the installer and self-update each need.

## Files

- `docs/` — the download page (GitHub Pages)
- `scripts/release.sh` — builds and publishes a release
- `src/main.rs` — CLI, localhost web server, job queue, OAuth, now-playing
- `src/engine.rs` — link parsing, metadata, format choice, download/decrypt/tag/convert,
  license gate, local library scan, search
- `src/playplay5/` — PlayPlay v5 key derivation + cipher (vendored)
- `src/ui.html` — the web UI
- `app/SpotiSnatchApp.swift` — the native desktop launcher / URL handler
- `icon/` — the app icon source and `.icns`
- `scripts/install-mac.sh` — the no-Rust installer used by the one-liner above
- `install.sh` — build + install from source (`--agent` adds the LaunchAgent)
- `~/Music/SpotiSnatch` — downloads
