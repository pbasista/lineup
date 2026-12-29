"""Set up and cue real LineUp playback on a dedicated screenshot instance.

The caller must launch LineUp with a fresh data directory and verify the origin
belongs to that process. The HTTP API exposes library state, not data ownership.
"""

import http.client
import json
import re
import time
import warnings
from contextlib import closing
from urllib.parse import urlsplit


PLAYLISTS = (
    "https://www.youtube.com/watch?v=M_FXH0tmm5Y&list=PLUzFN5xVei7UatVhlxlw3576rgwg2RTXf",
    "https://www.youtube.com/watch?v=uc-CzXQJg8Y&list=PLjp0AEEJ0-fF8vFxTG-YtfzKwQWxqunP8",
    "https://www.youtube.com/watch?v=HX3wWoaT9hk&list=PL4C2OaC1jQqR3ICDBf4j1dH1Fk4uIo-Lx",
)


def _request(url, path, body=None, *, timeout):
    origin = urlsplit(url)
    if (origin.scheme not in {"http", "https"} or not origin.hostname or origin.username is not None
            or origin.path or origin.query or origin.fragment):
        raise ValueError("LineUp URL must be an HTTP(S) origin with no trailing slash")
    connect = http.client.HTTPConnection if origin.scheme == "http" else http.client.HTTPSConnection
    label = f"{url}{path} ({body['op']})" if body is not None else f"{url}{path}"
    try:
        with closing(connect(origin.hostname, origin.port, timeout=timeout)) as conn:
            if body is None:
                conn.request("GET", path)
            else:
                headers = {"Content-Type": "application/json", "Origin": url}
                conn.request("POST", path, json.dumps(body), headers)
            response = conn.getresponse()
            payload = response.read()
    except (OSError, http.client.HTTPException) as exc:
        raise RuntimeError(f"LineUp request failed: {label}: {exc}") from exc
    try:
        result = json.loads(payload)
    except ValueError:
        result = None
    if response.status != 200 or not isinstance(result, dict) or (body is not None and not result.get("ok")):
        detail = result.get("error") if isinstance(result, dict) else None
        raise RuntimeError(f"{label}: {detail or 'Unexpected LineUp response'} (HTTP {response.status})")
    return result


def state(url) -> dict:
    """Return the complete LineUp controller snapshot."""
    return _request(url, "/api/state", timeout=5)


def command(base, op, **kwargs) -> dict:
    """Send a native command and return its acknowledged result."""
    return _request(base, "/api/command", {"op": op, **kwargs}, timeout=12)


def _poll(url, seconds, interval):
    deadline = time.monotonic() + seconds
    while (remaining := deadline - time.monotonic()) > 0:
        yield _request(url, "/api/state", timeout=min(5, remaining))
        time.sleep(max(0, min(interval, deadline - time.monotonic())))


def _require_idle(snapshot, url):
    if (snapshot["queue"] or snapshot["current"] is not None or snapshot["playback_active"]
            or snapshot["presentation"]["active"] or snapshot["player"]["status"] != "idle"):
        raise RuntimeError(f"Refusing to set up a screenshot on a non-idle LineUp instance at {url}")


def _wait_for_extractor(url):
    for snapshot in _poll(url, 120, 2):
        if "player" not in snapshot:  # The listening socket can precede the initial snapshot.
            continue
        _require_idle(snapshot, url)
        lists = snapshot["playlists"]
        if (len(lists) != 1 or lists[0]["key"] != snapshot["active_playlist"]
                or lists[0]["items"] or snapshot["imports"]):
            raise RuntimeError(f"Refusing to modify LineUp at {url}: use a new, empty data directory")
        tools = snapshot["tools"]
        if tools["status"] == "ready":
            return lists[0]["key"]
        if tools["status"] == "error":
            raise RuntimeError(f"LineUp's YouTube extractor is not ready: {tools['error']}")
    raise RuntimeError(f"Timed out waiting for LineUp's YouTube extractor at {url}")


def _import_playlist(url, source, owned):
    # With no supplied name, the importer adopts the real title from YouTube.
    result = command(url, "playlist_import", url=source)
    key, job_key = result["playlist_key"], result["key"]
    owned.add(key)
    progress = "waiting for the first import update"
    for snapshot in _poll(url, 105, 2):  # The extractor itself allows 90 seconds per playlist.
        _require_idle(snapshot, url)
        lists = {playlist["key"]: playlist for playlist in snapshot["playlists"]}
        if lists.keys() != owned or any(job["key"] != job_key for job in snapshot["imports"]):
            raise RuntimeError(f"LineUp's library changed externally while importing {source}")
        if snapshot["imports"]:
            job = snapshot["imports"][0]
            progress = f"{job['status']}, {job['count']} tracks added"
            if job["status"] == "error":
                raise RuntimeError(f"LineUp could not import {source} ({progress}): {job['error']}")
        else:
            notice = snapshot["message"]
            if not lists[key]["items"] or notice.startswith(("Import stopped", "Import cancelled")):
                raise RuntimeError(f"LineUp did not fully import {source}: {notice or 'no tracks imported'}")
            return lists[key]
    raise RuntimeError(f"Timed out importing {source} ({progress})")


def _words(text):
    return " ".join(re.findall(r"[^\W_]+", text.casefold()))


def _select(playlist, title, source):
    query = _words(title)
    matches = {}
    exact = {}
    for item in playlist["items"]:
        actual = _words(item["title"])
        if f" {query} " not in f" {actual} " or item["status"] != "ready":
            continue
        if source == PLAYLISTS[2] and query == "2002":
            if not re.search(r"\bj\s*fla(?:music|official)?\b", f"{actual} {_words(item['channel'])}"):
                continue
        matches.setdefault(item["id"], item)
        if actual == query:
            exact.setdefault(item["id"], item)
    candidates = exact or matches
    if not candidates:
        raise RuntimeError(f"No playable track titled {title!r} in {playlist['name']!r} ({source})")
    if len(candidates) != 1:
        titles = ", ".join(repr(item["title"]) for item in candidates.values())
        raise RuntimeError(f"Title {title!r} is ambiguous in {playlist['name']!r}: {titles}")
    return next(iter(candidates.values()))


def _playback(snapshot, key):
    if snapshot["current"] != key:
        raise RuntimeError(f"LineUp changed tracks: expected {key}, found {snapshot['current']!r}")
    player = snapshot["player"]
    tv = snapshot["tv"]
    notice = snapshot["message"] or tv["notice"] or tv["track_notice"]
    status = player["status"]
    if not snapshot["playback_active"]:
        raise RuntimeError(f"LineUp playback is {status}: {notice or 'check the player and TV output'}")
    return player, notice


def _cue(url, key, position):
    for snapshot in _poll(url, 120, 0.5):
        player, notice = _playback(snapshot, key)
        if player["status"] == "playing" and player["duration"] > 0:
            break
    else:
        raise RuntimeError(f"Playback did not start: {notice or player['status']}")
    if "scene_capture_ready" not in player:
        raise RuntimeError("Rebuild LineUp with scene capture support and pass LINEUP_CAPTURE_SCENES through any wrapper")
    if position >= player["duration"]:
        raise ValueError(f"Capture position must precede the end at {player['duration']:g}s")

    # The controller keeps 'seeking' set until audio advances after resume.
    # Wait for the TV's own sample completion, not the echoed seek position.
    started = time.monotonic()
    command(url, "pause")
    # Leave enough lead for the automatic preview on resume to expire from
    # the server's one-second frame cache before the requested refresh.
    command(url, "seek", position=max(0, position - 1.5))
    for snapshot in _poll(url, 30, 0.25):
        player, notice = _playback(snapshot, key)
        if player["status"] == "paused" and player.get("scene_capture_ready") and not notice:
            if not player["scenes"] and position > 8:
                warnings.warn("No preview frames available for this clip", stacklevel=2)
            print(f"Cued {position:g}s in {time.monotonic() - started:.2f}s; scenes: {player['scenes']}", flush=True)
            return
    raise RuntimeError(f"TV scene generation did not finish: {notice or player['preview']}")


def prepare(url, playlists=PLAYLISTS, title="2002", position=83, volume=0) -> str:
    """Import playlists in order, then play the matching title in the last one."""
    playlists = tuple(playlists)
    if not playlists or not _words(title):
        raise ValueError("Supply one or more YouTube playlists and a track title")
    if type(volume) is not int or not 0 <= volume <= 100:
        raise ValueError("LineUp volume must be an integer from 0 to 100")
    initial = _wait_for_extractor(url)
    owned = {initial}
    for source in playlists:
        playlist = _import_playlist(url, source, owned)
        print(f"Imported {playlist['name']!r} ({len(playlist['items'])} tracks)", flush=True)
    item = _select(playlist, title, source)
    # Only delete the empty list from the dedicated, freshly initialized library.
    snapshot = state(url)
    _require_idle(snapshot, url)
    if snapshot["active_playlist"] != initial or {p["key"] for p in snapshot["playlists"]} != owned:
        raise RuntimeError("The screenshot library changed during setup")
    command(url, "playlist_delete", key=initial)
    # Keep SponsorBlock markers, but never skip across the intended capture time.
    command(url, "settings", patch={"mode": "audio", "volume": volume, "tv_theme": "dark",
                                    "scenes": "auto", "categories": []})
    key = item["key"]
    command(url, "playlist_play", playlist=playlist["key"], key=key, restart=True)
    print(f"Selected {item['title']!r} ({item['id']}); waiting for playback and TV scenes", flush=True)
    _cue(url, key, position)
    return key
