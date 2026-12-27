#!/usr/bin/env python3
"""Apple Music bridge for SpotiSnatch.

A long-lived helper that wraps the gamdl library (Apple Account sign-in,
catalog search/preview, your library, and lossless ALAC / AAC downloads) and
speaks newline-delimited JSON over stdin/stdout with the Rust app:

    in   {"id": 1, "cmd": "search", "q": "daft punk"}
    out  {"id": 1, "ok": true, "data": {...}}
    out  {"event": "login_need_credentials"}            (unsolicited)

Only one process may use an Apple Account file at a time, so all work goes
through this single bridge.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
import traceback
from pathlib import Path
from typing import Any

import gamdl
from gamdl.api import AppleMusicApi
from gamdl.download import Downloader, PathFormatter
from gamdl.drm import Drm
from gamdl.media import MediaResolver, Song
from gamdl.media.song.enums import SongCodec
from gamdl.media.url import AppleMusicUrlInfo

OUT = sys.stdout


def emit(obj: dict[str, Any]) -> None:
    OUT.write(json.dumps(obj, ensure_ascii=False) + "\n")
    OUT.flush()


def log(msg: str) -> None:
    print(f"[am_bridge] {msg}", file=sys.stderr, flush=True)


# ------------------------------------------------------------------ helpers

def cover_url(artwork: dict[str, Any] | None, size: int = 600) -> str | None:
    """Apple artwork templates carry {w} {h}; swap them for a square size."""
    if not isinstance(artwork, dict):
        return None
    url = artwork.get("url")
    if not isinstance(url, str) or not url:
        return None
    return url.replace("{w}", str(size)).replace("{h}", str(size))


def item_from_track(attrs: dict[str, Any], item_id: str) -> dict[str, Any]:
    return {
        "id": str(item_id),
        "uri": f"apple:{item_id}",
        "title": attrs.get("name") or "",
        "artist": attrs.get("artistName") or "",
        "album": attrs.get("albumName") or "",
        "duration_ms": int(attrs.get("durationInMillis") or 0),
        "cover": cover_url(attrs.get("artwork")),
        "kind": "song",
    }


def explain_store_401(exc: Exception) -> str:
    """Turn gamdl's bare 'Store returned HTTP 401' into a plain explanation.

    Apple answers the music-token exchange with HTTP 401 when the signed-in
    Apple Account has no active Apple Music subscription. gamdl drops the
    response body, so the user only ever sees 'Store returned HTTP 401'.
    """
    text = str(exc)
    if "HTTP 401" not in text:
        return text
    return ("Apple says this Apple Account has no active Apple Music subscription. "
            "Sign in with the Apple Account that has Apple Music, or subscribe in the Music app. "
            "(Store returned HTTP 401: No Active Apple Music Subscription)")


def clean_title(s: str) -> str:
    return " ".join(str(s or "").split())


class Bridge:
    def __init__(self, state_path: Path) -> None:
        self.state_path = state_path
        self.api: AppleMusicApi | None = None
        self.api_lock = asyncio.Lock()
        self.login_state: str | None = None  # pending | need_credentials | need_2fa | done | error:...
        self.creds_future: asyncio.Future | None = None
        self.tfa_future: asyncio.Future | None = None
        self.pending_cred: tuple[str, str] | None = None
        self.pending_2fa: str | None = None
        self.silent_attempt: asyncio.Task | None = None
        self.subscription = False
        self.last_error: str | None = None
        self.cancel: set[Any] = set()
        self.storefront: str = "us"
        self.account_name: str | None = None

    # -------------------------------------------------------------- auth ----

    async def try_silent_connect(self) -> bool:
        """Connect with a saved Apple session if there is one. No prompts.

        Safe to call concurrently: only one attempt runs and the others wait for
        its result, so a status call never races an in-flight connect.
        """
        if self.api is not None:
            return True
        if not self.state_path.exists():
            return False
        async with self.api_lock:
            if self.api is not None:
                return True
            if self.silent_attempt is None:
                self.silent_attempt = asyncio.create_task(self._do_silent_connect())
            attempt = self.silent_attempt
        return await attempt

    async def _do_silent_connect(self) -> bool:
        try:
            api = await AppleMusicApi.from_apple_auth(self.state_path)
        except Exception as e:  # noqa: BLE001
            msg = explain_store_401(e)
            self.last_error = msg
            log(f"silent connect failed: {type(e).__name__}: {msg}")
            return False
        self._adopt(api)
        return True

    def _adopt(self, api: AppleMusicApi) -> None:
        self.api = api
        self.storefront = getattr(api, "storefront", None) or "us"
        info = getattr(api, "account_info", None) or {}
        sub = (info.get("meta") or {}).get("subscription") or {}
        self.subscription = bool(sub.get("active"))
        self.account_name = None

    async def _prompt_credentials(self) -> tuple[str, str]:
        if self.pending_cred is not None:
            email, password = self.pending_cred
            self.pending_cred = None
            return email, password
        self.login_state = "need_credentials"
        emit({"event": "login_need_credentials"})
        loop = asyncio.get_running_loop()
        self.creds_future = loop.create_future()
        email, password = await self.creds_future
        self.login_state = "pending"
        return email, password

    async def _prompt_2fa(self) -> str:
        if self.pending_2fa is not None:
            code = self.pending_2fa
            self.pending_2fa = None
            return code
        self.login_state = "need_2fa"
        emit({"event": "login_need_2fa"})
        loop = asyncio.get_running_loop()
        self.tfa_future = loop.create_future()
        code = await self.tfa_future
        self.login_state = "pending"
        return code

    async def login_start(self) -> dict[str, Any]:
        async with self.api_lock:
            if self.api is not None:
                return {"ok": True}
            self.login_state = "pending"
            self.subscription = False
            self.silent_attempt = None

            async def run() -> None:
                try:
                    api = await AppleMusicApi.from_apple_auth(
                        self.state_path,
                        get_credentials=self._prompt_credentials,
                        get_2fa_code=self._prompt_2fa,
                        sign_in_again=True,
                    )
                    self._adopt(api)
                    self.last_error = None
                    self.login_state = "done"
                    emit({"event": "login_done", "storefront": self.storefront})
                except Exception as e:  # noqa: BLE001
                    msg = explain_store_401(e)[:400]
                    self.last_error = msg
                    self.login_state = f"error: {msg}"
                    emit({"event": "login_error", "message": msg})

            asyncio.create_task(run())
            return {"ok": True, "pending": True}

    def login_cred(self, email: str, password: str) -> dict[str, Any]:
        if self.creds_future and not self.creds_future.done():
            self.creds_future.set_result((email, password))
            return {"ok": True}
        self.pending_cred = (email, password)
        return {"ok": True}

    def login_2fa(self, code: str) -> dict[str, Any]:
        if self.tfa_future and not self.tfa_future.done():
            self.tfa_future.set_result(code)
            return {"ok": True}
        self.pending_2fa = code
        return {"ok": True}

    async def logout(self) -> dict[str, Any]:
        async with self.api_lock:
            if self.api is not None:
                try:
                    await self.api.aclose()
                except Exception:  # noqa: BLE001
                    pass
                self.api = None
            try:
                await AppleMusicApi.logout_apple_auth(self.state_path)
            except Exception as e:  # noqa: BLE001
                return {"ok": False, "error": str(e)[:200]}
            self.login_state = None
            self.silent_attempt = None
            return {"ok": True}

    # ------------------------------------------------------------- status ----

    async def status(self) -> dict[str, Any]:
        authed = await self.try_silent_connect()
        return {
            "authed": authed,
            "login": self.login_state,
            "storefront": self.storefront if authed else None,
            "subscription": bool(getattr(self, "subscription", False)) if authed else False,
            "last_error": self.last_error,
        }

    # -------------------------------------------------------------- search ----

    async def search(self, q: str) -> dict[str, Any]:
        api = await self._api_public()
        r = await api.get_search_results(q, types="songs,albums,artists,playlists", limit=8)
        res = r.get("results") or {}
        songs = [item_from_track(s.get("attributes") or {}, s.get("id", "")) for s in (res.get("songs") or {}).get("data") or []]
        albums = []
        for a in (res.get("albums") or {}).get("data") or []:
            at = a.get("attributes") or {}
            albums.append({
                "id": a.get("id", ""),
                "uri": a.get("url") or f"https://music.apple.com/{self.storefront}/album/{a.get('id','')}",
                "title": at.get("name") or "",
                "artist": at.get("artistName") or "",
                "cover": cover_url(at.get("artwork")),
                "kind": "album",
            })
        playlists = []
        for p in (res.get("playlists") or {}).get("data") or []:
            at = p.get("attributes") or {}
            playlists.append({
                "id": p.get("id", ""),
                "uri": at.get("url") or "",
                "title": at.get("name") or "",
                "artist": at.get("curatorName") or "",
                "cover": cover_url(at.get("artwork")),
                "kind": "playlist",
            })
        artists = []
        for a in (res.get("artists") or {}).get("data") or []:
            at = a.get("attributes") or {}
            artists.append({
                "id": a.get("id", ""),
                "uri": at.get("url") or f"https://music.apple.com/{self.storefront}/artist/{a.get('id','')}",
                "title": at.get("name") or "",
                "cover": cover_url(at.get("artwork")),
                "kind": "artist",
            })
        return {"songs": songs, "albums": albums, "playlists": playlists, "artists": artists}

    # ------------------------------------------------------------- preview ----

    async def preview(self, url: str) -> dict[str, Any]:
        if url.startswith("apple:"):
            song_id = url.split(":", 1)[1]
            api = await self._api_public()
            j = await api.get_song(song_id, extend="extendedAssetUrls", include="lyrics,albums")
            data = (j.get("data") or [{}])[0]
            at = data.get("attributes") or {}
            item = item_from_track(at, data.get("id", ""))
            return {"ok": True, "kind": "song", "title": f"{item['artist']} — {item['title']}", "cover": item["cover"], "total": 1, "items": [item]}
        if url.startswith("apple:libplaylist:"):
            pl_id = url.split(":", 2)[2]
            api = await self._needs_account()
            meta = await api.get_library_playlist(pl_id, include="", limit=1)
            data = (meta.get("data") or [{}])[0]
            at = data.get("attributes") or {}
            items = []
            async for tr in api.iter_playlist_tracks(pl_id, is_library=True, limit=100):
                a2 = tr.get("attributes") or {}
                cat = ((tr.get("relationships") or {}).get("catalog") or {}).get("data") or []
                cid = str(cat[0].get("id")) if cat and isinstance(cat[0], dict) and cat[0].get("id") else str(tr.get("id", ""))
                items.append(item_from_track(a2, cid))
            return {"ok": True, "kind": "playlist", "title": at.get("name") or "Playlist", "cover": cover_url(at.get("artwork")), "total": len(items), "items": items}
        if url == "apple:libsongs":
            api = await self._needs_account()
            items = []
            async for tr in api.iter_library_songs(limit=100):
                if len(items) >= 300:
                    break
                at = tr.get("attributes") or {}
                cat = ((tr.get("relationships") or {}).get("catalog") or {}).get("data") or []
                cid = str(cat[0].get("id")) if cat and isinstance(cat[0], dict) and cat[0].get("id") else str(tr.get("id", ""))
                item = item_from_track(at, cid)
                items.append(item)
            return {"ok": True, "kind": "playlist", "title": "Library Songs", "cover": None, "total": len(items), "items": items}
        info = AppleMusicUrlInfo.parse(url)
        storefront = self.storefront
        if info.kind == "song" and info.sub_id is None and info.media_id:
            api = await self._api_public()
            j = await api.get_song(info.media_id, extend="extendedAssetUrls", include="lyrics,albums")
            data = (j.get("data") or [{}])[0]
            at = data.get("attributes") or {}
            item = item_from_track(at, data.get("id", ""))
            return {
                "ok": True,
                "kind": "song",
                "title": f"{item['artist']} — {item['title']}",
                "cover": item["cover"],
                "total": 1,
                "items": [item],
            }
        if info.kind == "album" and info.media_id:
            api = await self._api_public()
            j = await api.get_album(info.media_id)
            data = (j.get("data") or [{}])[0]
            at = data.get("attributes") or {}
            tracks = (data.get("relationships") or {}).get("tracks", {}).get("data") or []
            items = [item_from_track(t.get("attributes") or {}, t.get("id", "")) for t in tracks]
            return {
                "ok": True,
                "kind": "album",
                "title": f"{at.get('artistName','')} — {at.get('name','')}",
                "cover": cover_url(at.get("artwork")),
                "total": len(items),
                "items": items,
            }
        if info.kind == "playlist" and info.media_id:
            api = await self._api_public()
            j = await api.get_playlist(info.media_id)
            data = (j.get("data") or [{}])[0]
            at = data.get("attributes") or {}
            tracks = (data.get("relationships") or {}).get("tracks", {}).get("data") or []
            items = [item_from_track(t.get("attributes") or {}, t.get("id", "")) for t in tracks]
            return {
                "ok": True,
                "kind": "playlist",
                "title": at.get("name") or "",
                "cover": cover_url(at.get("artwork")),
                "total": len(items),
                "items": items,
            }
        if info.kind == "artist" and info.media_id:
            api = await self._api_public()
            j = await api.get_artist(info.media_id, include="", views="top-songs", limit=20)
            data = (j.get("data") or [{}])[0]
            at = data.get("attributes") or {}
            tracks = (((data.get("views") or {}).get("top-songs") or {}).get("data")) or []
            items = [item_from_track(t.get("attributes") or {}, t.get("id", "")) for t in tracks]
            return {
                "ok": True,
                "kind": "artist",
                "title": f"{at.get('name','')} — Top Songs",
                "cover": cover_url(at.get("artwork")),
                "total": len(items),
                "items": items,
            }
        if info.kind == "song" and info.sub_id:
            api = await self._api_public()
            j = await api.get_song(info.sub_id)
            data = (j.get("data") or [{}])[0]
            at = data.get("attributes") or {}
            item = item_from_track(at, data.get("id", ""))
            return {"ok": True, "kind": "song", "title": f"{item['artist']} — {item['title']}", "cover": item["cover"], "total": 1, "items": [item]}
        # Library links and anything else we don't preview yet
        raise ValueError("This Apple Music link type isn't previewable yet")

    # ------------------------------------------------------------- library ----

    async def library(self) -> dict[str, Any]:
        api = await self._needs_account()
        items: list[dict[str, Any]] = []
        count = 0
        async for pl in api.iter_library_playlists(include="catalog"):
            at = pl.get("attributes") or {}
            count += 1
            items.append({
                "id": pl.get("id", ""),
                "uri": f"apple:libplaylist:{pl.get('id','')}",
                "title": at.get("name") or "",
                "artist": at.get("curatorName") or "Your Library",
                "cover": cover_url(at.get("artwork")),
                "kind": "playlist",
            })
            if count >= 200:
                break
        songs = 0
        try:
            async for s in api.iter_library_songs():
                songs += 1
        except Exception as e:  # noqa: BLE001
            log(f"library songs count failed: {e}")
        items.insert(0, {
            "id": "libsongs",
            "uri": "apple:libsongs",
            "title": "Library Songs",
            "artist": f"{songs} song{'s' if songs != 1 else ''}" if songs else "Your Library",
            "cover": None,
            "kind": "songs",
        })
        return {"ok": True, "playlists": items, "songs": songs}

    # ------------------------------------------------------------ download ----

    async def download(self, req_id: Any, urls: list[str], out_dir: str, want: str, codec_priority: list[str], keep_original: bool | None = None) -> None:
        """Resolve each URL and download every song, streaming progress events."""
        self.cancelled = False
        if keep_original is not None:
            self.keep_original = bool(keep_original)
        try:
            api = await self._needs_account()
            drm = Drm.from_account(api, drm_fallback="auto", disable_kotone=False)
            formatter = PathFormatter(Path(out_dir))
            downloader = Downloader(drm=drm, path_formatter=formatter, concurrency=6)
            codes = [SongCodec(c) for c in codec_priority]

            def on_event(ev) -> None:
                try:
                    emit({"event": "download_progress", "id": req_id, "media_id": ev.media_id,
                          "stage": getattr(ev.stage, "value", str(ev.stage)),
                          "state": getattr(ev.state, "value", str(ev.state))})
                except Exception:  # noqa: BLE001
                    pass

            total = 0
            done = 0
            failed = 0
            for url in urls:
                if self.cancelled:
                    break
                res = MediaResolver(api)
                songs: list = []
                if url.startswith("apple:libplaylist:"):
                    pl_id = url.split(":", 2)[2]
                    async for m in res.from_playlist(pl_id, is_library=True, select_all=True):
                        if isinstance(m, Song):
                            songs.append(m)
                elif url == "apple:libsongs":
                    from gamdl.media import Media
                    async for tr in api.iter_library_songs(limit=100):
                        m = Media.from_metadata(tr, api=api)
                        if isinstance(m, Song):
                            songs.append(m)
                elif url.startswith("apple:"):
                    song_id = url.split(":", 1)[1]
                    async for m in res.from_song(song_id):
                        if isinstance(m, Song):
                            songs.append(m)
                else:
                    async for m in res.from_url(url):
                        if isinstance(m, Song):
                            songs.append(m)
                total += len(songs)
                emit({"event": "download_plan", "id": req_id, "total": total, "title": url})
                for i, song in enumerate(songs):
                    if self.cancelled:
                        break
                    try:
                        md = await song.get_metadata()
                        at = md.get("attributes") or {}
                        title = at.get("name") or song.id
                        artist = at.get("artistName") or ""
                        # Library items carry a library id; prefer the catalog id so
                        # the file matches catalog previews and "already downloaded".
                        cat_id = str(song.id)
                        try:
                            rel = (md.get("relationships") or {}).get("catalog", {}).get("data") or []
                            if rel and isinstance(rel[0], dict) and rel[0].get("id"):
                                cat_id = str(rel[0]["id"])
                        except Exception:  # noqa: BLE001
                            pass
                        emit({"event": "download_item", "id": req_id, "index": i + 1, "total": len(songs),
                              "title": title, "artist": artist})
                        dest = Path(out_dir) / self._filename(artist, title, cat_id)
                        dest.parent.mkdir(parents=True, exist_ok=True)
                        # Already have it in the requested container? Skip the
                        # whole download instead of re-fetching and converting.
                        if want in ("wav", "flac", "aiff"):
                            final = dest.with_suffix("." + want)
                            if final.exists() and final.stat().st_size > 1024:
                                done += 1
                                emit({"event": "download_done_item", "id": req_id, "index": i + 1, "total": len(songs),
                                      "title": title, "artist": artist, "path": str(final),
                                      "status": "skipped", "codec": None, "format": want,
                                      "bytes": final.stat().st_size})
                                continue
                        result = await downloader.download(
                            song,
                            output=dest,
                            overwrite=False,
                            codec_priority=codes,
                            event_callback=on_event,
                            tag=True,
                            include_cover=True,
                        )
                        done += 1
                        path = Path(result.path)
                        codec = getattr(result.codec, "value", str(result.codec)) if result.codec else None
                        if want in ("wav", "flac", "aiff") and path.suffix.lower() == ".m4a":
                            path = await self._convert(path, want, codec, Path(out_dir))
                        emit({"event": "download_done_item", "id": req_id, "index": i + 1, "total": len(songs),
                              "title": title, "artist": artist, "path": str(path),
                              "status": getattr(result.status, "value", str(result.status)),
                              "codec": codec, "format": path.suffix.lower().lstrip("."),
                              "bytes": path.stat().st_size if path.exists() else 0})
                    except Exception as e:  # noqa: BLE001
                        failed += 1
                        log(f"download item failed: {type(e).__name__}: {e}")
                        emit({"event": "download_item_error", "id": req_id, "index": i + 1,
                              "title": (await self._safe_title(song)), "error": f"{type(e).__name__}: {str(e)[:240]}"})
            emit({"event": "download_finished", "id": req_id, "total": total, "done": done, "failed": failed})
        except Exception as e:  # noqa: BLE001
            log(f"download failed: {traceback.format_exc()}")
            emit({"event": "download_error", "id": req_id, "error": f"{type(e).__name__}: {str(e)[:300]}"})

    cancelled: bool = False
    keep_original: bool = False

    @staticmethod
    def _sanitize(name: str, max_len: int = 120) -> str:
        bad = '/\\:*?"<>|'
        out = "".join(("_" if c in bad else (" " if ord(c) < 32 else c)) for c in name)
        out = out.strip().strip(".").strip()
        return out[:max_len] if len(out) > max_len else out

    def _filename(self, artist: str, title: str, song_id: str) -> str:
        a = self._sanitize(clean_title(artist)) or "Unknown Artist"
        t = self._sanitize(clean_title(title)) or "Untitled"
        return f"{a} - {t} ({song_id}).m4a"

    async def _convert(self, src: Path, want: str, codec: str | None, out_dir: Path) -> Path:
        """Make a playable lossless copy of a finished download.

        The browser's audio element cannot decode ALAC (.m4a), so Apple's
        lossless downloads are rewritten as uncompressed WAV (or FLAC / AIFF)
        with the same PCM samples — no quality loss. Tags and cover art move
        across: WAV gets an ID3v2 chunk (tags + cover), FLAC keeps Vorbis
        comments, AIFF gets ID3v2.
        """
        src = Path(src)
        target = {"wav": ".wav", "flac": ".flac", "aiff": ".aiff"}[want]
        dst = src.with_suffix(target)
        # Bit depth straight from the decoded stream, so a 24-bit ALAC master is
        # never squeezed into 16-bit PCM. FLAC encodes at the source's own depth.
        bit_24 = await self._source_is_24bit(src) or bool(codec and ("24" in str(codec) or "hires" in str(codec)))
        if want == "flac":
            args = ["-c:a", "flac"]
        elif want == "wav":
            args = ["-c:a", "pcm_s24le" if bit_24 else "pcm_s16le"]
        else:
            args = ["-c:a", "pcm_s24be" if bit_24 else "pcm_s16be", "-f", "aiff"]
        # FLAC carries the cover as an attached picture stream; WAV's muxer
        # rejects video streams, so those two get ID3v2 tags+cover after.
        cover_args = (
            ["-map", "0:v?", "-c:v", "copy", "-disposition:v:0", "attached_pic"]
            if want == "flac" else []
        )
        ffmpeg = self._find_tool("ffmpeg")
        if ffmpeg:
            proc = await asyncio.create_subprocess_exec(
                ffmpeg, "-v", "error", "-y", "-i", str(src), "-map", "0:a", *cover_args, *args,
                "-map_metadata", "0", str(dst),
                stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE,
            )
            _, err = await proc.communicate()
            if proc.returncode != 0 or not dst.exists():
                log(f"ffmpeg convert failed: {err.decode('utf-8','replace')[:200]}; trying afconvert")
                ffmpeg = None
        else:
            ffmpeg = None
        if not ffmpeg:
            # macOS's built-in converter: same PCM, no tags, so the tag step below runs for all.
            await self._afconvert(src, dst, want, bit_24)
        # WAV and AIFF from ffmpeg lose cover art; re-attach tags+cover via ID3v2.
        if want in ("wav", "aiff"):
            try:
                self._tag_container(src, dst)
            except Exception as e:  # noqa: BLE001
                log(f"tagging converted {dst.name} failed: {e}")
        elif want == "flac":
            # afconvert leaves FLAC untagged; ffmpeg's FLAC already has tags.
            try:
                self._tag_flac(src, dst)
            except Exception as e:  # noqa: BLE001
                log(f"tagging converted {dst.name} failed: {e}")
        if not self.keep_original:
            try:
                src.unlink()
            except OSError:
                pass
        return dst

    @staticmethod
    def _find_tool(name: str) -> str | None:
        """Locate a converter. The desktop app starts us with macOS's bare PATH."""
        import shutil
        found = shutil.which(name)
        if found:
            return found
        for d in ("/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"):
            p = Path(d) / name
            if p.is_file():
                return str(p)
        return None

    @staticmethod
    async def _afconvert(src: Path, dst: Path, want: str, bit_24: bool) -> None:
        """macOS's built-in converter: ffmpeg isn't installed on every Mac."""
        af = "/usr/bin/afconvert"
        if not Path(af).exists():
            raise RuntimeError("No audio converter found (install ffmpeg with `brew install ffmpeg`, then retry)")
        table = {
            "wav": ("WAVE", "LEI24" if bit_24 else "LEI16"),
            "aiff": ("AIFF", "BEI24" if bit_24 else "BEI16"),
            "flac": ("flac", "flac"),
        }
        fmt, data = table[want]
        proc = await asyncio.create_subprocess_exec(
            af, "-f", fmt, "-d", data, str(src), str(dst),
            stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE,
        )
        _, err = await proc.communicate()
        if proc.returncode != 0 or not dst.exists():
            raise RuntimeError(f"afconvert failed: {err.decode('utf-8','replace')[:200]}")

    @staticmethod
    def _tag_flac(src: Path, dst: Path) -> None:
        """afconvert writes FLAC without tags; copy them from the ALAC source."""
        from mutagen import File as MFile
        from mutagen.flac import FLAC, Picture
        d = FLAC(str(dst))
        # afconvert writes a WAVEFORMATEXTENSIBLE_CHANNEL_MASK comment, so a
        # non-empty tag block doesn't mean it's tagged; check for a title.
        if d.get("title"):
            return  # ffmpeg (or an earlier tag step) already wrote the tags
        s = MFile(str(src))
        st = getattr(s, "tags", None)
        if not st:
            return
        for key in ("\xa9nam", "\xa9ART", "\xa9alb", "aART", "\xa9day"):
            v = st.get(key)
            if v:
                name = {"\xa9nam": "title", "\xa9ART": "artist", "\xa9alb": "album", "aART": "albumartist", "\xa9day": "date"}[key]
                d[name] = str(v[0]) if isinstance(v, list) and v else str(v)
        trck = st.get("trkn")
        if trck and isinstance(trck, list) and trck[0] and trck[0][0]:
            d["tracknumber"] = str(trck[0][0])
        data = None
        for v in st.values():
            for item in (v if isinstance(v, list) else [v]):
                if item.__class__.__name__ == "MP4Cover":
                    data = bytes(item)
                    break
            if data:
                break
        if data:
            pic = Picture()
            pic.type = 3
            pic.mime = "image/png" if data[:8] == b"\x89PNG\r\n\x1a\n" else "image/jpeg"
            pic.data = data
            d.add_picture(pic)
        d.save()

    @staticmethod
    async def _source_is_24bit(src: Path) -> bool:
        ffprobe = Bridge._find_tool("ffprobe")
        if not ffprobe:
            try:
                from mutagen import File as MFile
                info = MFile(str(src)).info
                return int(getattr(info, "bits_per_sample", 0) or 0) > 16
            except Exception:  # noqa: BLE001
                return False
        try:
            proc = await asyncio.create_subprocess_exec(
                ffprobe, "-v", "error", "-select_streams", "a:0",
                "-show_entries", "stream=sample_fmt,bits_per_raw_sample,bits_per_sample",
                "-of", "default=nw=1:nk=1", str(src),
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
            )
            out, _ = await proc.communicate()
        except OSError:
            return False
        values = out.decode("utf-8", "replace").split()
        for v in values:
            if v in ("s32", "s32p", "s64", "s64p"):
                return True
            if v.isdigit() and int(v) > 16:
                return True
        return False

    @staticmethod
    def _tag_container(src: Path, dst: Path) -> None:
        """Copy title/artist/album/cover from the ALAC source into WAV/AIFF ID3v2."""
        from mutagen import File as MFile
        from mutagen.id3 import ID3, APIC, TIT2, TPE1, TALB, TPE2, TDRC, TRCK, TPOS
        from mutagen.wave import WAVE
        from mutagen.aiff import AIFF

        srcf = MFile(str(src))
        st = getattr(srcf, "tags", None)
        if not st:
            return
        def first(*keys):
            for k in keys:
                v = st.get(k)
                if v:
                    try:
                        return str(v[0]) if isinstance(v, list) else str(v)
                    except Exception:  # noqa: BLE001
                        return str(v)
            return None
        if dst.suffix.lower() == ".aiff":
            out = AIFF(str(dst))
        else:
            out = WAVE(str(dst))
        if out.tags is None:
            out.add_tags()
        t = out.tags
        title = first("\xa9nam", "title")
        artist = first("\xa9ART", "artist")
        album = first("\xa9alb", "album")
        album_artist = first("aART", "albumartist")
        date = first("\xa9day", "date")
        trck = first("trkn", "tracknumber")
        if title: t.add(TIT2(encoding=3, text=[title]))
        if artist: t.add(TPE1(encoding=3, text=[artist]))
        if album: t.add(TALB(encoding=3, text=[album]))
        if album_artist: t.add(TPE2(encoding=3, text=[album_artist]))
        if date: t.add(TDRC(encoding=3, text=[date]))
        if trck: t.add(TRCK(encoding=3, text=[trck]))
        cov = getattr(srcf, "tags", None)
        data = None
        if cov:
            for v in cov.values():
                for item in (v if isinstance(v, list) else [v]):
                    if item.__class__.__name__ == "MP4Cover":
                        data = bytes(item)
                        break
                if data:
                    break
        if data:
            mime = "image/png" if data[:8] == b"\x89PNG\r\n\x1a\n" else "image/jpeg"
            t.add(APIC(encoding=3, mime=mime, type=3, desc="cover", data=data))
        out.save()

    async def _safe_title(self, song: Any) -> str:
        try:
            md = await song.get_metadata()
            return (md.get("attributes") or {}).get("name") or getattr(song, "id", "")
        except Exception:  # noqa: BLE001
            return getattr(song, "id", "")

    async def _api_public(self) -> AppleMusicApi:
        """Use the signed-in API if we have one, else the catalog-only web token."""
        if self.api is not None:
            return self.api
        if self._public_api is None:
            self._public_api = await AppleMusicApi._from_tokens(storefront=self.storefront or "us", language="en-US")
        return self._public_api

    async def _needs_account(self) -> AppleMusicApi:
        if self.api is None:
            ok = await self.try_silent_connect()
            if not ok:
                raise RuntimeError("Not signed in to Apple Music. Sign in with your Apple Account first.")
        assert self.api is not None
        return self.api

    _public_api: AppleMusicApi | None = None


async def main() -> None:
    state_path = Path(os.environ.get("SPOTISNATCH_AM_AUTH", "") or (Path.home() / ".config" / "spotisnatch" / "apple-auth.json"))
    state_path.parent.mkdir(parents=True, exist_ok=True)
    bridge = Bridge(state_path)
    # Try a saved session quietly on startup.
    asyncio.create_task(bridge.try_silent_connect())

    loop = asyncio.get_running_loop()
    reader = asyncio.StreamReader()
    protocol = asyncio.StreamReaderProtocol(reader)
    await loop.connect_read_pipe(lambda: protocol, sys.stdin)

    tasks: set[asyncio.Task] = set()

    async def handle(line: str) -> None:
        try:
            msg = json.loads(line)
        except Exception:  # noqa: BLE001
            return
        req_id = msg.get("id")
        cmd = msg.get("cmd")
        try:
            if cmd == "status":
                data = await bridge.status()
            elif cmd == "search":
                data = await bridge.search(msg.get("q", ""))
            elif cmd == "preview":
                data = await bridge.preview(msg.get("url", ""))
            elif cmd == "library":
                data = await bridge.library()
            elif cmd == "login_start":
                data = await bridge.login_start()
                emit({"id": req_id, "ok": True, "data": data})
                return
            elif cmd == "login_cred":
                data = bridge.login_cred(msg.get("email", ""), msg.get("password", ""))
            elif cmd == "login_2fa":
                data = bridge.login_2fa(msg.get("code", ""))
            elif cmd == "logout":
                data = await bridge.logout()
            elif cmd == "cancel":
                bridge.cancelled = True
                data = {"ok": True}
            elif cmd == "config":
                bridge.keep_original = bool(msg.get("keep_original", False))
                data = {"ok": True}
            elif cmd == "download":
                job = msg.get("job", req_id)
                emit({"id": req_id, "ok": True, "data": {"started": True}})
                t = asyncio.create_task(bridge.download(job, msg.get("urls", []), msg.get("out", ""), msg.get("want", "wav"), msg.get("codecs", ["alac", "aac"]), msg.get("keep_original")))
                tasks.add(t)
                t.add_done_callback(tasks.discard)
                return
            else:
                emit({"id": req_id, "ok": False, "error": f"unknown command {cmd}"})
                return
            emit({"id": req_id, "ok": True, "data": data})
        except Exception as e:  # noqa: BLE001
            emit({"id": req_id, "ok": False, "error": f"{type(e).__name__}: {str(e)[:300]}"})

    pending: set[asyncio.Task] = set()
    while True:
        try:
            raw = await reader.readline()
        except Exception:  # noqa: BLE001
            break
        if not raw:
            break
        line = raw.decode("utf-8", "replace").strip()
        if not line:
            continue
        t = asyncio.create_task(handle(line))
        pending.add(t)
        t.add_done_callback(pending.discard)
    # stdin closed: finish what was asked before exiting.
    if pending:
        await asyncio.gather(*pending, return_exceptions=True)


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
