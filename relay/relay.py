"""Sonic listen-along & music hub relay.

Holds one shared "jam" per Plex account, and (because it runs on the same machine
as Plex and slskd) proxies Soulseek search/downloads and high-res album cover
search so Sonic desktop and iPhone connect through one address with just your
Plex sign-in token.

Standard library only. All endpoints (except /jam/ping) need X-Plex-Token:
  GET  /jam/ping                              -> {"ok": true}
  GET  /jam/state?since=V&client=ID           -> the jam, waiting up to 25 s
  POST /jam/state   {client, state}           -> replace the shared playback state
  POST /jam/member  {client, name, avatar}    -> join or refresh
  POST /jam/leave   {client}                  -> leave

  GET  /hub/ping                              -> {"ok": true, "slskd": bool}
  GET  /slsk/search?q=...&kind=all|album|track -> search Soulseek + covers
  POST /slsk/download {username, files, title, artist, cover, kind}
                                              -> download an album or song in the background
  GET  /slsk/downloads                        -> this account's downloads, one row per album/song
  POST /slsk/job {id, action}                 -> cancel, retry or clear a download ("" = all finished)
  GET  /covers/search?q=...&artist=...&album=... -> high-res cover art candidates

Every jam reply carries "epoch", which changes when the relay restarts.
"""

import json
import os
import posixpath
import re
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

PORT = int(os.environ.get("JAM_PORT", "8790"))
MEMBER_TIMEOUT = 60  # seconds without a check-in before someone counts as gone
MAX_BODY = 4 * 1024 * 1024
MAX_AVATAR = 64 * 1024  # base64 characters; apps send ~10 KB
EPOCH = uuid.uuid4().hex

SLSKD_URLS = [
    u.strip().rstrip("/")
    for u in (
        os.environ.get("SLSKD_URL", "").split(",")
        if os.environ.get("SLSKD_URL", "").strip()
        else ["http://127.0.0.1:5030", "http://slskd:5030", "http://host.docker.internal:5030"]
    )
    if u.strip()
]
SLSKD_API_KEY = os.environ.get("SLSKD_API_KEY", "").strip()
SLSKD_USERNAME = os.environ.get("SLSKD_USERNAME", "").strip()
SLSKD_PASSWORD = os.environ.get("SLSKD_PASSWORD", "").strip()
ALLOWED_ACCOUNTS = {
    a.strip() for a in os.environ.get("HUB_ALLOWED_ACCOUNTS", "").split(",") if a.strip()
}

AUDIO_EXTS = {
    ".mp3", ".flac", ".wav", ".aiff", ".aif", ".alac",
    ".m4a", ".aac", ".opus", ".ogg", ".oga", ".wma", ".wv", ".ape",
}
LOSSLESS_EXTS = {".flac", ".wav", ".aiff", ".aif", ".alac", ".wv", ".ape"}
CONVERT_EXTS = {".opus", ".ogg", ".oga", ".m4a", ".aac", ".wma"}

lock = threading.Condition()
rooms = {}  # account id -> {"version", "state", "members"}
tokens = {}  # token -> (account id, checked at)

# Plex runs on the same machine; it's asked to look for new files when a download ends.
PLEX_URLS = [
    u.strip().rstrip("/")
    for u in os.environ.get("PLEX_URL", "http://host.docker.internal:32400,http://127.0.0.1:32400").split(",")
    if u.strip()
]
JOBS_FILE = os.environ.get("HUB_JOBS", os.path.join(tempfile.gettempdir(), "sonic-downloads.json"))

slskd_lock = threading.Lock()
slskd_base = None
slskd_jwt = None


def now_ms():
    return int(time.time() * 1000)


def account_for(token):
    """The Plex account a token belongs to (checked with plex.tv, cached 10 min)."""
    if not token:
        return None
    if os.environ.get("JAM_TEST") == "1":  # local tests only: the token is the account
        return token
    cached = tokens.get(token)
    if cached and time.time() - cached[1] < 600:
        return cached[0]
    request = urllib.request.Request(
        "https://plex.tv/api/v2/user",
        headers={
            "Accept": "application/json",
            "X-Plex-Token": token,
            "X-Plex-Client-Identifier": "sonic-jam-relay",
            "X-Plex-Product": "Sonic Jam",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=8) as response:
            account = str(json.load(response).get("id") or "")
    except urllib.error.HTTPError as error:
        if error.code in (401, 403):
            tokens.pop(token, None)
            return None
        return cached[0] if cached else None
    except Exception:
        return cached[0] if cached else None
    if not account:
        return None
    if len(tokens) > 1000:
        tokens.clear()
    tokens[token] = (account, time.time())
    return account


def room_for(account):
    room = rooms.get(account)
    if room is None:
        room = rooms[account] = {"version": 1, "state": None, "members": {}}
    return room


def prune(room):
    cutoff = time.time() - MEMBER_TIMEOUT
    gone = [client for client, member in room["members"].items() if member["seen"] < cutoff]
    for client in gone:
        del room["members"][client]
    if gone:
        room["version"] += 1
        if not room["members"]:
            room["state"] = None
    return bool(gone)


def snapshot(room):
    return {
        "epoch": EPOCH,
        "version": room["version"],
        "server_now": now_ms(),
        "state": room["state"],
        "members": [
            {"client": client, "name": m["name"], "avatar": m["avatar"]}
            for client, m in sorted(room["members"].items(), key=lambda item: item[1]["joined"])
        ],
    }


# ---- slskd helper ----

def _slskd_auth_headers():
    headers = {"Accept": "application/json"}
    if SLSKD_API_KEY:
        headers["X-API-Key"] = SLSKD_API_KEY
    elif slskd_jwt:
        headers["Authorization"] = f"Bearer {slskd_jwt}"
    return headers


def _find_slskd_base():
    global slskd_base
    with slskd_lock:
        if slskd_base:
            return slskd_base
    for candidate in SLSKD_URLS:
        try:
            req = urllib.request.Request(f"{candidate}/api/v0/application", headers=_slskd_auth_headers())
            with urllib.request.urlopen(req, timeout=2.5) as resp:
                if resp.status < 500:
                    with slskd_lock:
                        slskd_base = candidate
                    return candidate
        except urllib.error.HTTPError as e:
            if e.code in (401, 403):
                with slskd_lock:
                    slskd_base = candidate
                return candidate
        except Exception:
            continue
    return None


def _slskd_login(base):
    global slskd_jwt
    if SLSKD_API_KEY or not (SLSKD_USERNAME and SLSKD_PASSWORD):
        return False
    payload = json.dumps({"username": SLSKD_USERNAME, "password": SLSKD_PASSWORD}).encode()
    req = urllib.request.Request(
        f"{base}/api/v0/session",
        data=payload,
        headers={"Content-Type": "application/json", "Accept": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            data = json.load(resp)
            token = data.get("token")
            if token:
                with slskd_lock:
                    slskd_jwt = token
                return True
    except Exception:
        pass
    return False


def slskd_request(method, path, body=None, timeout=12):
    global slskd_base, slskd_jwt
    base = _find_slskd_base()
    if not base:
        raise RuntimeError("Soulseek (slskd) isn't reachable on the server.")
    for attempt in range(2):
        headers = _slskd_auth_headers()
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(f"{base}{path}", data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read()
                if not raw:
                    return None
                return json.loads(raw)
        except urllib.error.HTTPError as err:
            if err.code == 401 and attempt == 0 and _slskd_login(base):
                continue
            msg = err.read().decode("utf-8", errors="ignore")[:240]
            raise RuntimeError(f"slskd returned HTTP {err.code}: {msg or err.reason}")
        except Exception as err:
            if attempt == 0:
                with slskd_lock:
                    slskd_base = None
                base = _find_slskd_base()
                if base:
                    continue
            raise RuntimeError(f"Couldn't reach slskd: {err}")


def slskd_ping():
    try:
        base = _find_slskd_base()
        if not base:
            return False
        slskd_request("GET", "/api/v0/application", timeout=3)
        return True
    except Exception:
        return False


# ---- Cover art lookup (iTunes Search API, free, no key) ----

def _itunes_search(term, entity="album", limit=20):
    params = urllib.parse.urlencode({"term": term, "media": "music", "entity": entity, "limit": str(limit)})
    req = urllib.request.Request(
        f"https://itunes.apple.com/search?{params}",
        headers={"User-Agent": "SonicPlayer/1.0", "Accept": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=7) as resp:
            return json.load(resp).get("results", [])
    except Exception:
        return []


def _hi_res_art(url):
    if not url:
        return ""
    return re.sub(r"/\d+x\d+bb\.(jpg|png|webp)$", r"/1200x1200bb.jpg", url)


def _preview_art(url):
    if not url:
        return ""
    return re.sub(r"/\d+x\d+bb\.(jpg|png|webp)$", r"/300x300bb.jpg", url)


def search_covers(query, artist="", album=""):
    term = " ".join(p for p in [artist.strip(), album.strip()] if p) or query.strip()
    if not term:
        return []
    results = _itunes_search(term, entity="album", limit=15)
    covers = []
    seen = set()
    for item in results:
        raw = item.get("artworkUrl100") or item.get("artworkUrl60") or ""
        hi = _hi_res_art(raw)
        if not hi or hi in seen:
            continue
        seen.add(hi)
        covers.append({
            "url": hi,
            "preview": _preview_art(raw),
            "title": str(item.get("collectionName") or item.get("trackName") or ""),
            "artist": str(item.get("artistName") or ""),
            "year": str(item.get("releaseDate") or "")[:4],
            "track_count": int(item.get("trackCount") or 0),
            "size": 1200,
        })
    return covers


def _norm(text):
    text = (text or "").replace("\u2010", "-").replace("\u2011", "-").replace("\u2013", "-").replace("\u2014", "-")
    text = text.replace("&", " and ")
    return re.sub(r"[^a-z0-9]+", " ", text.lower()).strip()


def _norm_words(text):
    return {w for w in _norm(text).split() if len(w) > 1 or w.isdigit()}


def _strip_album_noise(text):
    text = (text or "").replace("\u2010", "-").replace("\u2011", "-").replace("\u2013", "-").replace("\u2014", "-")
    # Drop bracketed format/year/edition tags.
    text = re.sub(r"\s*[\[(][^)\]]*(flac|mp3|320|256|192|v0|v2|24.?bit|16.?bit|44\.?1|96khz|web|cd|vinyl|lp|ep|lossless|hi.?res|digital|media|remaster|explicit|clean|deluxe|edition)[^)\]]*[\])]", " ", text, flags=re.I)
    # Drop leading date/year prefix like "1999 - " or "2006-10-24 - ".
    text = re.sub(r"^\s*[\[(]?\d{4}(?:[-.]\d{2}){0,2}[\])]?\s*[-._\s]\s*", "", text)
    # Drop trailing bare year in parens.
    text = re.sub(r"\s*\(\d{4}\)\s*$", "", text)
    return re.sub(r"\s{2,}", " ", text).strip(" -._")


_GENERIC_DIRS = {
    "music", "shared", "uploads", "upload", "completed", "complete", "downloads",
    "download", "albums", "album", "flac", "mp3", "lossless", "audio", "library",
    "soulseek", "slsk", "misc", "unsorted", "incoming", "rips", "cd", "web", "vinyl",
    "discography", "studio", "studio albums", "digital media", "failed imports",
    "failed_imports", "sorted", "collection", "media", "data", "files", "songs",
}


def _match_cover(art_pool, artist, title):
    t_words = _norm_words(title)
    a_words = _norm_words(artist)
    best_score = 0.0
    best_url = ""
    for item in art_pool:
        it_words = _norm_words(item["title"])
        ia_words = _norm_words(item["artist"])
        if not t_words or not it_words:
            continue
        # The title has to match: another album by the same artist is the wrong picture.
        overlap = len(t_words & it_words) / max(len(t_words), len(it_words))
        if overlap < 0.5:
            continue
        score = 4.0 * overlap
        if a_words and ia_words:
            a_overlap = len(a_words & ia_words) / min(len(a_words), len(ia_words))
            if a_overlap < 0.5:
                continue
            score += 2.5 * a_overlap
        if score > best_score:
            best_score = score
            best_url = item["preview"] or item["url"]
    return best_url


# Cache recently failed/rejected audio peers briefly so we skip them automatically.
_bad_peers_lock = threading.Lock()
_bad_peers_cache = (0.0, set())


def _bad_peers():
    global _bad_peers_cache
    now = time.time()
    with _bad_peers_lock:
        if now - _bad_peers_cache[0] < 30.0:
            return _bad_peers_cache[1]
    bad = set()
    try:
        dls = slskd_request("GET", "/api/v0/transfers/downloads", timeout=5) or []
        for u in dls:
            if not isinstance(u, dict):
                continue
            uname = str(u.get("username") or "")
            for d in u.get("directories") or []:
                for f in (d or {}).get("files") or []:
                    fname = str((f or {}).get("filename") or "")
                    if _file_ext(fname) not in AUDIO_EXTS:
                        continue
                    st = str((f or {}).get("state") or "").lower()
                    if any(k in st for k in ("rejected", "timedout", "errored", "aborted")):
                        bad.add(uname)
    except Exception:
        pass
    with _bad_peers_lock:
        _bad_peers_cache = (now, bad)
    return bad


# ---- Soulseek quality ranking (320 kbps MP3 preferred, lossless converts to 320) ----

def _file_ext(filename):
    normalized = filename.replace("\\", "/")
    return posixpath.splitext(normalized)[1].lower()


def _file_parts(filename):
    normalized = filename.replace("\\", "/")
    segs = [s for s in normalized.split("/") if s and not s.startswith("@@")]
    if not segs:
        return "", "", "", ""
    base = segs[-1]
    folder = posixpath.dirname(normalized)
    folder_name = segs[-2] if len(segs) >= 2 else ""
    if len(segs) >= 3 and re.fullmatch(r"(cd|disc|disk)\s*\d+", _norm(folder_name)):
        segs = segs[:-2] + segs[-1:]
        folder_name = segs[-2]
    # Walk up past generic folders like "Albums", "FLAC", "CD1", "Disc 1".
    parent_name = ""
    for cand in reversed(segs[:-2]):
        low = _norm(cand)
        if low in _GENERIC_DIRS or re.fullmatch(r"(cd|disc|disk)\s*\d+", low) or re.fullmatch(r"\d{4}", low):
            continue
        parent_name = cand
        break
    return folder, folder_name, parent_name, base


def _quality_info(file_obj):
    ext = _file_ext(file_obj.get("filename") or "")
    bit_rate = int(file_obj.get("bitRate") or 0)
    is_vbr = bool(file_obj.get("isVariableBitRate"))
    if ext == ".mp3" and bit_rate >= 310 and not is_vbr:
        return 100, "MP3 320"
    if ext in LOSSLESS_EXTS:
        label = ext.lstrip(".").upper()
        return 92, f"{label} → 320 MP3"
    if ext == ".mp3" and bit_rate >= 256:
        return 68, f"MP3 {bit_rate}"
    if ext in CONVERT_EXTS:
        label = ext.lstrip(".").upper()
        if bit_rate >= 192 or bit_rate == 0:
            return 82, f"{label} → 320 MP3"
        return 35, f"{label} {bit_rate} → 320"
    if ext == ".mp3" and bit_rate >= 192:
        return 45, f"MP3 {bit_rate}"
    if ext == ".mp3" and bit_rate > 0:
        return 20, f"MP3 {bit_rate}"
    return 15, ext.lstrip(".").upper() or "Audio"


def _clean_title(text):
    name = posixpath.splitext(text)[0]
    name = re.sub(r"^\d{1,3}\s*[-._)\s]\s*", "", name).strip()
    return name or text


def _album_folder_rank(avg_q, free_slot, queue_len, upload_speed, is_bad, track_count, expected_tracks):
    # 1. Avoid peers that recently rejected/failed audio downloads.
    not_bad = 0 if is_bad else 1
    # 2. Prefer complete album count (neither a tiny fragment nor a giant dump).
    if expected_tracks > 0:
        diff = abs(track_count - expected_tracks)
        complete_tier = 2 if track_count >= max(2, int(expected_tracks * 0.85)) and diff <= 4 else (1 if track_count >= max(2, int(expected_tracks * 0.6)) else 0)
        count_score = -diff
    else:
        complete_tier = 1 if 3 <= track_count <= 30 else 0
        count_score = min(track_count, 25)
    # 3. Prefer unlocked free-slot peers with no/tiny queue (won't block or stall).
    if free_slot and queue_len == 0:
        slot_tier = 3
    elif free_slot and queue_len <= 5:
        slot_tier = 2
    elif free_slot or queue_len <= 5:
        slot_tier = 1
    else:
        slot_tier = 0
    # 4. Enforce quality rule: MP3 320 (100) > Lossless->320 (92) > High-bitrate convert->320 (82) > lower.
    q_tier = 4 if avg_q >= 97 else (3 if avg_q >= 88 else (2 if avg_q >= 78 else (1 if avg_q >= 55 else 0)))
    # 5. Fast upload speed (capped MB/s bucket so quality/free slot matter more than 400 vs 20 MB/s).
    speed_bucket = min(int(upload_speed // 500_000), 40)
    return (not_bad, complete_tier, slot_tier, q_tier, speed_bucket, count_score, -queue_len)


def _best_quality_label(items):
    counts = {}
    for f, _ in items:
        score, label = _quality_info(f)
        counts[(score, label)] = counts.get((score, label), 0) + 1
    best = max(counts.items(), key=lambda kv: (kv[1], kv[0][0]))[0]
    return best[1]


def _slskd_collect(query):
    """Run one Soulseek search. slskd returns no responses at all until a search has completed."""
    search_id = str(uuid.uuid4())
    path = f"/api/v0/searches/{search_id}"
    slskd_request("POST", "/api/v0/searches", {
        "id": search_id,
        "searchText": query,
        "searchTimeout": 5000,  # ms without a new answer before it ends by itself
        "responseLimit": 250,
        "fileLimit": 20000,
    }, timeout=10)
    responses = []
    try:
        started = time.time()
        cancelled = False
        while time.time() - started < 20:
            time.sleep(0.5)
            state = slskd_request("GET", path, timeout=6) or {}
            if state.get("isComplete"):
                # The answers are saved a moment after the search is marked complete.
                responses = slskd_request("GET", f"{path}/responses", timeout=12) or []
                if responses or not int(state.get("responseCount") or 0):
                    break
            elif not cancelled and time.time() - started > 10:
                cancelled = True
                slskd_request("PUT", path, None, timeout=4)
    finally:
        try:
            slskd_request("DELETE", path, None, timeout=4)
        except Exception:
            pass
    return responses


_SONG_NOISE = {"feat", "ft", "featuring", "with", "the", "and", "original", "mix", "album", "version",
               "remaster", "remastered", "explicit", "clean", "flac", "mp3", "320", "kbps", "official", "audio"}


def _song_words(title, artist_words):
    """The words that name a song, without track numbers, the artist or format tags."""
    title = re.sub(r"[\[(]\s*(feat|ft|featuring|with)\b[^)\]]*[\])]", " ", title, flags=re.I)
    title = re.sub(r"^\s*(\d{1,4}|[a-d]\d{1,2}|\d{1,2}-\d{1,2})\s*[-._)\s]+", "", title, flags=re.I)
    words = set(_norm(title).split())
    # A song named after its artist ("Bad Company") keeps its words.
    return (words - _SONG_NOISE - artist_words) or words


def _pick_songs(songs, candidates, q_words, limit=25):
    """One clean row per real song, each with the best file for it; other close files after."""
    out, used = [], set()
    for song in songs:
        a_words = set(_norm(song["artist"]).split())
        want = _song_words(song["title"], a_words)
        key = (frozenset(want), _norm(song["artist"]))
        if key in used:
            continue
        found = [c for c in candidates
                 if a_words <= c["_path"] and _song_words(c["title"], a_words) == want]
        if not found:
            continue
        used.add(key)
        found.sort(key=lambda c: c["_rank"], reverse=True)
        best = found[0]
        _remember(best["username"], best["files"], found)
        out.append({**best, "title": song["title"], "artist": song["artist"],
                    "album": song["album"], "cover": song["cover"],
                    "_shared": len({c["username"] for c in found})})
    # The version most people share is nearly always the one meant.
    out.sort(key=lambda o: o.pop("_shared"), reverse=True)
    names = [(frozenset(_song_words(o["title"], set(_norm(o["artist"]).split()))),
              set(_norm(o["artist"]).split())) for o in out]
    extras = {}
    for c in candidates:
        if not q_words <= c["_path"]:
            continue
        if any(a <= c["_path"] and _song_words(c["title"], a) == w for w, a in names):
            continue
        k = frozenset(_song_words(c["title"], set(_norm(c["artist"]).split())))
        if k not in extras or c["_rank"] > extras[k]["_rank"]:
            extras[k] = c
    # Files whose own name holds more of the search come first.
    rest = sorted(extras.values(), key=lambda c: (len(q_words & set(_norm(c["title"]).split())), c["_rank"]), reverse=True)
    out += [dict(c) for c in rest[:max(0, (8 if out else limit))]]
    for o in out:
        o.pop("_rank", None)
        o.pop("_path", None)
    return out[:limit]


# Everyone else who shares a search result, so a download can move on when somebody refuses,
# goes offline or never starts sending.
_others_lock = threading.Lock()
_others = {}  # (username, first file) -> (time, [{"username", "files"}, ...])
MAX_OTHERS = 5


def _source_key(username, files):
    return username, min((str(f.get("filename") or "") for f in files), default="")


def _remember(username, files, candidates):
    """Keeps the best few other people (one entry each) for a result. Candidates are best first."""
    others, people = [], {username}
    for c in candidates:
        if c["username"] not in people:
            people.add(c["username"])
            others.append({"username": c["username"], "files": c["files"]})
            if len(others) >= MAX_OTHERS:
                break
    with _others_lock:
        if len(_others) > 2000:
            for key in sorted(_others, key=lambda k: _others[k][0])[:1000]:
                del _others[key]
        _others[_source_key(username, files)] = (time.time(), others)


def _folder_files(folder):
    return [
        {"filename": str(f.get("filename")), "size": int(f.get("size") or 0)}
        for f, _ in sorted(folder["items"], key=lambda pair: pair[1].lower())
    ]


_searches_lock = threading.Lock()
_searches = {}  # (query, kind) -> (time, reply)


def slsk_search(query, kind="all"):
    """Searches, or repeats the answer of the same search from the last few minutes."""
    key = (_norm(query) or query.strip().lower(), kind)
    with _searches_lock:
        for old in [k for k, (at, _) in _searches.items() if time.time() - at > 300]:
            del _searches[old]
        if key in _searches:
            return _searches[key][1]
    reply = _slsk_search(query, kind)
    if reply["results"]:
        with _searches_lock:
            while len(_searches) >= 30:
                del _searches[min(_searches, key=lambda k: _searches[k][0])]
            _searches[key] = (time.time(), reply)
    return reply


def _slsk_search(query, kind="all"):
    query = query.strip()
    if not query:
        return {"results": [], "covers": []}

    # Look up real albums + high-res cover art in parallel while slskd searches.
    art_pool = []
    def fetch_art():
        nonlocal art_pool
        items = _itunes_search(query, entity="album", limit=50)
        seen = set()
        for item in items:
            raw = item.get("artworkUrl100") or item.get("artworkUrl60") or ""
            title = str(item.get("collectionName") or "").strip()
            artist = str(item.get("artistName") or "").strip()
            if not raw or not title:
                continue
            key = (_norm(artist), _norm(_strip_album_noise(title)))
            if key in seen:
                continue
            seen.add(key)
            art_pool.append({
                "title": title,
                "clean_title": _strip_album_noise(title),
                "artist": artist,
                "preview": _preview_art(raw),
                "url": _hi_res_art(raw),
                "year": str(item.get("releaseDate") or "")[:4],
                "track_count": int(item.get("trackCount") or 0),
            })
    art_thread = threading.Thread(target=fetch_art, daemon=True)
    art_thread.start()

    songs = []
    def fetch_songs():
        for item in _itunes_search(query, entity="song", limit=40):
            raw = item.get("artworkUrl100") or ""
            title = str(item.get("trackName") or "").strip()
            artist = str(item.get("artistName") or "").strip()
            if raw and title and artist:
                songs.append({"title": title, "artist": artist, "cover": _hi_res_art(raw),
                              "album": str(item.get("collectionName") or "").strip()})
    song_thread = threading.Thread(target=fetch_songs, daemon=True)
    if kind == "track":
        song_thread.start()

    bad_peers = _bad_peers()

    responses = _slskd_collect(query)

    art_thread.join(timeout=5)
    if kind == "track":
        song_thread.join(timeout=5)

    q_words = _norm_words(query)
    folder_candidates = []  # all unlocked full-album folders across all peers
    song_candidates = []    # every single file, for the "Songs" tab
    tracks = {}             # track results (for "Songs" tab or fallback)

    for peer in responses:
        if not isinstance(peer, dict):
            continue
        username = str(peer.get("username") or "")
        if not username:
            continue
        upload_speed = int(peer.get("uploadSpeed") or 0)
        free_slot = bool(peer.get("hasFreeUploadSlot"))
        queue_len = int(peer.get("queueLength") or 0)
        is_bad = username in bad_peers

        # Keep ONLY unlocked audio files (never pick locked/share-gated peers).
        peer_files = [
            f for f in (peer.get("files") or [])
            if isinstance(f, dict)
            and not f.get("isLocked")
            and _file_ext(str(f.get("filename") or "")) in AUDIO_EXTS
        ]
        if not peer_files:
            continue

        by_folder = {}
        for f in peer_files:
            fname = str(f.get("filename") or "")
            folder, folder_name, parent_name, base = _file_parts(fname)
            by_folder.setdefault(folder, (folder_name, parent_name, []))[2].append((f, base))

        if kind in ("all", "album"):
            for folder, (folder_name, parent_name, items) in by_folder.items():
                if len(items) < 2 or len(items) > 60:
                    continue
                # Deduplicate duplicate files inside a folder by base name.
                seen_base = {}
                for f, base in items:
                    bk = _norm(posixpath.splitext(base)[0])
                    if bk not in seen_base or _quality_info(f)[0] > _quality_info(seen_base[bk][0])[0]:
                        seen_base[bk] = (f, base)
                items = list(seen_base.values())
                if len(items) < 2:
                    continue

                scores = [_quality_info(f)[0] for f, _ in items]
                avg_q = sum(scores) / len(scores)
                album_clean = _strip_album_noise(folder_name) or folder_name
                artist_clean = _strip_album_noise(parent_name)
                if _norm(artist_clean) in _GENERIC_DIRS:
                    artist_clean = ""
                # Handle folders named "Artist - Album" when parent isn't the artist.
                if " - " in album_clean and not artist_clean:
                    left, right = album_clean.split(" - ", 1)
                    artist_clean, album_clean = left.strip(), right.strip()

                path_norm = _norm(f"{artist_clean} {album_clean} {folder_name} {parent_name}")
                folder_candidates.append({
                    "username": username,
                    "free_slot": free_slot,
                    "queue_len": queue_len,
                    "upload_speed": upload_speed,
                    "is_bad": is_bad,
                    "items": items,
                    "avg_q": avg_q,
                    "quality": _best_quality_label(items),
                    "album_clean": album_clean,
                    "artist_clean": artist_clean,
                    "album_words": _norm_words(album_clean),
                    "artist_words": _norm_words(artist_clean),
                    "path_norm": path_norm,
                    "path_words": _norm_words(path_norm),
                    "size": sum(int(f.get("size") or 0) for f, _ in items),
                })

        if kind in ("all", "track"):
            for f in peer_files:
                fname = str(f.get("filename") or "")
                folder, folder_name, parent_name, base = _file_parts(fname)
                q_score, q_label = _quality_info(f)
                title = _clean_title(base)
                artist_clean = _strip_album_noise(parent_name)
                if _norm(artist_clean) in _GENERIC_DIRS:
                    artist_clean = ""
                album_clean = _strip_album_noise(folder_name) or folder_name
                match_text = _norm(f"{artist_clean} {album_clean} {title}")
                hits = sum(1 for w in q_words if w in match_text)
                if q_words and hits == 0:
                    continue
                if kind == "track":
                    song_candidates.append({
                        "_rank": (0 if is_bad else 1, 1 if q_score >= 68 else 0, 2 if (free_slot and queue_len == 0) else (1 if free_slot else 0),
                                  q_score, min(upload_speed // 500_000, 40), -queue_len),
                        "_path": set(_norm(fname).split()),
                        "kind": "track", "title": title, "artist": artist_clean, "album": album_clean,
                        "quality": q_label, "quality_score": q_score, "username": username,
                        "track_count": 1, "size": int(f.get("size") or 0),
                        "cover": _match_cover(art_pool, artist_clean, album_clean or title),
                        "files": [{"filename": fname, "size": int(f.get("size") or 0)}],
                    })
                    continue
                slot_tier = 2 if (free_slot and queue_len == 0) else (1 if free_slot else 0)
                q_tier = 3 if q_score >= 97 else (2 if q_score >= 88 else (1 if q_score >= 78 else 0))
                rank = (hits, 0 if is_bad else 1, slot_tier, q_tier, min(upload_speed // 500_000, 40), -queue_len)
                dedup = _norm(title)
                if not dedup:
                    continue
                existing = tracks.get(dedup)
                if existing is None or rank > existing["_rank"]:
                    artist_disp = artist_clean
                    tracks[dedup] = {
                        "_rank": rank,
                        "kind": "track",
                        "title": title,
                        "artist": artist_disp,
                        "album": album_clean,
                        "quality": q_label,
                        "quality_score": q_score,
                        "username": username,
                        "track_count": 1,
                        "size": int(f.get("size") or 0),
                        "cover": _match_cover(art_pool, artist_clean, album_clean or title),
                        "files": [{"filename": fname, "size": int(f.get("size") or 0)}],
                    }

    results = []
    if kind in ("all", "album"):
        matched_albums = []
        used_folder_keys = set()

        # Pass 1: Match real iTunes albums (clean names, guaranteed cover art, full track counts!).
        for art in art_pool:
            at_words = _norm_words(art["clean_title"])
            aa_words = _norm_words(art["artist"])
            expected = art["track_count"] or 0
            if not at_words:
                continue
            best = None
            best_rank = None
            fitting = []
            for fc in folder_candidates:
                # Folder must strongly match the album title words.
                title_hit = len(at_words & fc["path_words"]) / max(1, len(at_words))
                if title_hit < 0.7:
                    continue
                artist_hit = len(aa_words & fc["path_words"]) / len(aa_words) if aa_words else 1.0
                if artist_hit < 0.6:
                    continue
                # Skip huge compilation/discography dumps relative to real track count.
                n_tracks = len(fc["items"])
                if expected >= 4 and (n_tracks < max(2, int(expected * 0.55)) or n_tracks > expected + 12):
                    continue
                rank = (
                    round(title_hit + artist_hit, 2),
                    *_album_folder_rank(
                        fc["avg_q"], fc["free_slot"], fc["queue_len"],
                        fc["upload_speed"], fc["is_bad"], n_tracks, expected,
                    ),
                )
                fitting.append((rank, fc))
                if best_rank is None or rank > best_rank:
                    best_rank = rank
                    best = fc
            if best is not None:
                fitting.sort(key=lambda pair: pair[0], reverse=True)
                best_files = _folder_files(best)
                _remember(best["username"], best_files, [
                    {"username": fc["username"], "files": _folder_files(fc)} for _, fc in fitting[:12]
                ])
                used_folder_keys.add((_norm(best["artist_clean"]), _norm(best["album_clean"])))
                yr = f" ({art['year']})" if art["year"] else ""
                artist_disp = f"{art['artist']}{yr}"
                # Prioritize iTunes albums that closely match what the user typed.
                art_match = len(q_words & _norm_words(f"{art['artist']} {art['clean_title']}"))
                matched_albums.append({
                    "_sort": (art_match, 1 if best["free_slot"] else 0, best_rank[1], best_rank[2], best_rank[3], best_rank[4]),
                    "kind": "album",
                    "title": art["title"],
                    "artist": artist_disp,
                    "album": art["title"],
                    "quality": best["quality"],
                    "quality_score": round(best["avg_q"]),
                    "username": best["username"],
                    "track_count": len(best["items"]),
                    "size": best["size"],
                    "cover": art["preview"] or art["url"],
                    "files": best_files,
                })

        # Pass 2: Also include Soulseek albums not on iTunes (OSTs, demos, bootlegs, etc.).
        extra_albums = {}
        same_album = {}
        for fc in folder_candidates:
            ek = (_norm(fc["artist_clean"]), _norm(fc["album_clean"]))
            if ek in used_folder_keys or not fc["album_clean"]:
                continue
            # Must genuinely match the search query words.
            hits = len(q_words & fc["path_words"])
            min_hits = len(q_words) if len(q_words) <= 2 else max(2, int(len(q_words) * 0.6))
            if q_words and hits < min_hits:
                continue
            rank = (
                hits,
                *_album_folder_rank(
                    fc["avg_q"], fc["free_slot"], fc["queue_len"],
                    fc["upload_speed"], fc["is_bad"], len(fc["items"]), 0,
                ),
            )
            dedup = _norm(fc["album_clean"])
            same_album.setdefault(dedup, []).append((rank, fc))
            existing = extra_albums.get(dedup)
            if existing is None or rank > existing["_rank"]:
                artist_disp = fc["artist_clean"]
                extra_albums[dedup] = {
                    "_rank": rank,
                    "_sort": (hits, 1 if fc["free_slot"] else 0, rank[1], rank[2], rank[3], rank[4]),
                    "kind": "album",
                    "title": fc["album_clean"],
                    "artist": artist_disp,
                    "album": fc["album_clean"],
                    "quality": fc["quality"],
                    "quality_score": round(fc["avg_q"]),
                    "username": fc["username"],
                    "track_count": len(fc["items"]),
                    "size": fc["size"],
                    "cover": _match_cover(art_pool, fc["artist_clean"], fc["album_clean"]),
                    "files": _folder_files(fc),
                }
        for dedup, item in extra_albums.items():
            # Only the same album by the same artist may stand in for it.
            people = sorted(same_album[dedup], key=lambda pair: pair[0], reverse=True)
            _remember(item["username"], item["files"], [
                {"username": fc["username"], "files": _folder_files(fc)}
                for _, fc in people[:12] if item["artist"] and _norm(fc["artist_clean"]) == _norm(item["artist"])
            ])

        # Real albums first. Extras (bootlegs, soundtracks...) follow only if they add a new
        # album with its own picture; ones without a picture show only when nothing else matched.
        matched_albums.sort(key=lambda x: x["_sort"], reverse=True)
        extras = sorted(extra_albums.values(), key=lambda x: x["_sort"], reverse=True)
        pictured = [x for x in extras if x["cover"]]
        seen_titles, seen_covers = set(), set()
        for item in matched_albums + (pictured if matched_albums or pictured else extras):
            title_key = (_norm(_strip_album_noise(item["title"])), _norm(re.sub(r"\s*\(\d{4}\)$", "", item["artist"])))
            if title_key in seen_titles or (item["cover"] and item["cover"] in seen_covers):
                continue
            seen_titles.add(title_key)
            seen_covers.add(item["cover"])
            item.pop("_sort", None)
            item.pop("_rank", None)
            results.append(item)
            if len(results) >= 30:
                break

    # Songs only when user chooses "Songs" tab, OR as fallback if zero full albums matched.
    if kind == "track":
        results.extend(_pick_songs(songs, song_candidates, q_words))
    elif kind == "all" and not results:
        song_out = sorted(tracks.values(), key=lambda x: x["_rank"], reverse=True)[:25]
        for item in song_out:
            item.pop("_rank", None)
        results.extend(song_out)

    return {"results": results, "covers": art_pool[:8]}


# ---- Downloads: one job per album or song ----
#
# A job asks one person for its songs, watches slskd, and when a song fails or nothing moves
# for a while it asks the next person who shares the same album for what's still missing.

jobs_lock = threading.RLock()
jobs = []  # newest first
job_tokens = {}  # job id -> Plex token, in memory only, for asking Plex to look for new files

TICK = float(os.environ.get("HUB_TICK", "2"))
WAIT_LIMIT = float(os.environ.get("HUB_WAIT_LIMIT", "120"))  # seconds without movement before trying someone else
KEEP_FINISHED = 24 * 3600
ACTIVE = ("active", "adding")


def _save_jobs():
    with jobs_lock:
        data = json.dumps(jobs)
    try:
        with open(JOBS_FILE + ".new", "w", encoding="utf-8") as out:
            out.write(data)
        os.replace(JOBS_FILE + ".new", JOBS_FILE)
    except OSError as err:
        print(f"Couldn't save the download list: {err}", flush=True)


def load_jobs():
    """Picks up unfinished downloads after a restart."""
    try:
        with open(JOBS_FILE, encoding="utf-8") as saved:
            loaded = json.load(saved)
    except (OSError, ValueError):
        return
    with jobs_lock:
        jobs[:] = [j for j in loaded if isinstance(j, dict) and j.get("id")]
        unfinished = [j for j in jobs if j["state"] in ACTIVE]
    for job in unfinished:
        threading.Thread(target=run_job, args=(job,), daemon=True).start()


def _song_id(filename, artist):
    base = posixpath.basename(filename.replace("\\", "/"))
    return " ".join(sorted(_song_words(_clean_title(base), set(_norm(artist).split()))))


def _clean_files(files):
    out = []
    for f in files[:100] if isinstance(files, list) else []:
        if isinstance(f, dict) and f.get("filename"):
            out.append({"filename": str(f["filename"]), "size": int(f.get("size") or 0)})
    return out


def slsk_download(account, token, body):
    username = str(body.get("username") or "").strip()
    files = _clean_files(body.get("files"))
    if not username or not files:
        raise ValueError("Missing username or files")
    artist = re.sub(r"\s*\(\d{4}\)$", "", str(body.get("artist") or ""))[:200]
    _, folder_name, _, base = _file_parts(files[0]["filename"])
    kind = "track" if len(files) == 1 else "album"
    title = str(body.get("title") or "")[:200] or (
        _clean_title(base) if kind == "track" else _strip_album_noise(folder_name) or folder_name)
    with _others_lock:
        others = _others.get(_source_key(username, files), (0, []))[1]
    with jobs_lock:
        for job in jobs:
            first = job["sources"][0]
            if (job["account"] == account and job["state"] in ACTIVE
                    and _source_key(first["username"], first["files"]) == _source_key(username, files)):
                return {"ok": True, "queued": len(files), "id": job["id"]}
        job = {
            "id": uuid.uuid4().hex,
            "account": account,
            "kind": kind,
            "title": title,
            "artist": artist,
            "cover": str(body.get("cover") or "")[:500],
            "created": time.time(),
            "ended": 0,
            "state": "active",
            "sources": [{"username": username, "files": files}] + others,
            "songs": [
                {"name": _song_id(f["filename"], artist), "source": 0, "username": username,
                 "filename": f["filename"], "size": f["size"], "state": "new", "bytes": 0,
                 "speed": 0, "tries": 0, "old": []}
                for f in files
            ],
        }
        jobs.insert(0, job)
        del jobs[200:]
        job_tokens[job["id"]] = token
    _save_jobs()
    threading.Thread(target=run_job, args=(job,), daemon=True).start()
    return {"ok": True, "queued": len(files), "id": job["id"]}


_transfers_lock = threading.Lock()
_transfers = (0.0, [])


def _all_transfers(fresh=False):
    """slskd's downloads as one list, shared for a moment between jobs and apps."""
    global _transfers
    with _transfers_lock:
        if not fresh and time.time() - _transfers[0] < min(1.5, TICK):
            return _transfers[1]
        out = []
        for user in slskd_request("GET", "/api/v0/transfers/downloads", timeout=8) or []:
            for directory in (user or {}).get("directories") or []:
                for f in (directory or {}).get("files") or []:
                    if isinstance(f, dict):
                        out.append({**f, "username": str(user.get("username") or "")})
        _transfers = (time.time(), out)
        return out


def _ask(username, songs):
    """Queues songs with one person. False when they can't be reached."""
    wanted = {s["filename"] for s in songs}
    try:
        old = {}
        for t in _all_transfers(fresh=True):
            if t["username"] == username and t.get("filename") in wanted:
                old.setdefault(t["filename"], []).append(t.get("id"))
        slskd_request(
            "POST", f"/api/v0/transfers/downloads/{urllib.parse.quote(username, safe='')}",
            [{"filename": s["filename"], "size": s["size"]} for s in songs], timeout=30)
    except Exception as err:
        print(f"Download request failed: {err}", flush=True)
        return False
    with jobs_lock:
        for s in songs:
            s["old"] = old.get(s["filename"], [])
    return True


def _stop_transfers(pairs):
    """Cancels unfinished slskd downloads, given as (username, id)."""
    for username, transfer in pairs:
        try:
            slskd_request(
                "DELETE", f"/api/v0/transfers/downloads/{urllib.parse.quote(username, safe='')}/{transfer}", timeout=6)
        except Exception:
            pass


def _next_source(job, song):
    """Moves a song to the next person who has it. False when there's nobody left."""
    for index in range(song["source"] + 1, len(job["sources"])):
        source = job["sources"][index]
        for f in source["files"]:
            if job["kind"] == "track" or (
                    song["name"] and _song_id(f["filename"], job["artist"]) == song["name"]):
                song.update(source=index, username=source["username"], filename=f["filename"],
                            size=f["size"], state="new", bytes=0, speed=0, tries=0, old=[])
                return True
    return False


def _step(job, moved):
    """One look at a job. `moved` is when each person last sent something."""
    with jobs_lock:
        asking = {}
        for song in job["songs"]:
            if song["state"] == "new":
                asking.setdefault(song["username"], []).append(song)
    for username, songs in asking.items():
        ok = _ask(username, songs)
        with jobs_lock:
            if job["state"] != "active":
                break
            moved[username] = time.time()
            for song in songs:
                if ok:
                    song.update(state="waiting", asked=time.time())
                elif not _next_source(job, song):
                    song["state"] = "failed"
    if asking and job["state"] == "active":
        _all_transfers(fresh=True)

    latest = {}
    for t in _all_transfers():
        key = (t["username"], t.get("filename"))
        if key not in latest or str(t.get("requestedAt") or "") > str(latest[key].get("requestedAt") or ""):
            latest[key] = t

    stop = []
    now = time.time()
    with jobs_lock:
        if job["state"] != "active":
            return
        pending = [s for s in job["songs"] if s["state"] in ("waiting", "downloading")]
        for song in pending:
            t = latest.get((song["username"], song["filename"]))
            if t is None or t.get("id") in song["old"]:
                if now - song.get("asked", now) > 30:  # slskd never took it
                    _retry(job, song)
                continue
            state = str(t.get("state") or "").lower()
            song["id"] = t.get("id")
            done = int(t.get("bytesTransferred") or 0)
            if done != song["bytes"]:
                moved[song["username"]] = now
            song["bytes"] = done
            song["speed"] = int(t.get("averageSpeed") or 0) if "inprogress" in state else 0
            if "succeeded" in state:
                song.update(state="done", bytes=song["size"], speed=0)
                moved[song["username"]] = now
            elif "completed" in state:
                _retry(job, song, refused="rejected" in state)
            else:
                song["state"] = "downloading" if "inprogress" in state else "waiting"
        # Nobody's sending anything: ask someone else, unless there is nobody else.
        for song in pending:
            if (song["state"] in ("waiting", "downloading")
                    and now - moved.setdefault(song["username"], now) > WAIT_LIMIT):
                before = (song["username"], song.get("id"))
                if _next_source(job, song) and before[1]:
                    stop.append(before)
        if all(s["state"] in ("done", "failed") for s in job["songs"]):
            if any(s["state"] == "done" for s in job["songs"]):
                job["state"] = "adding"
            else:
                job.update(state="failed", ended=now)
    _stop_transfers(stop)


def _retry(job, song, refused=False):
    """A song failed: once more from the same person (not if they refused), then someone else."""
    if not refused and song["tries"] < 1:
        song.update(state="new", bytes=0, speed=0, tries=song["tries"] + 1)
    elif not _next_source(job, song):
        song.update(state="failed", bytes=0, speed=0)


def _scan_plex(token):
    """Asks Plex to look for new files in its music libraries."""
    headers = {"Accept": "application/json", "X-Plex-Token": token}
    for base in PLEX_URLS:
        try:
            req = urllib.request.Request(f"{base}/library/sections", headers=headers)
            with urllib.request.urlopen(req, timeout=6) as resp:
                sections = json.load(resp)["MediaContainer"].get("Directory") or []
            for section in sections:
                if section.get("type") == "artist":
                    req = urllib.request.Request(f"{base}/library/sections/{section['key']}/refresh", headers=headers)
                    urllib.request.urlopen(req, timeout=10).close()
            return True
        except Exception as err:
            print(f"Plex scan through {base} failed: {getattr(err, 'code', type(err).__name__)}", flush=True)
    return False


def run_job(job):
    moved = {}
    shown = None
    while job["state"] == "active":
        try:
            _step(job, moved)
        except Exception as err:  # slskd restarting, say: try again
            print(f"Download check failed: {err}", flush=True)
        states = [s["state"] for s in job["songs"]]
        if states != shown:
            shown = states
            _save_jobs()
        if job["state"] == "active":
            time.sleep(TICK)
    if job["state"] == "cancelled":
        files = {(s["username"], s["filename"]) for s in job["songs"]}
        try:
            _stop_transfers([
                (t["username"], t.get("id")) for t in _all_transfers(fresh=True)
                if (t["username"], t.get("filename")) in files and "completed" not in str(t.get("state")).lower()
            ])
        except Exception as err:
            print(f"Couldn't cancel on slskd: {err}", flush=True)
    if job["state"] == "adding":
        # Files that aren't MP3 are converted right after they arrive; Plex should find the result.
        converted = any(_file_ext(s["filename"]) != ".mp3" for s in job["songs"] if s["state"] == "done")
        time.sleep(TICK * (12 if converted else 3))
        token = job_tokens.get(job["id"])
        if token:
            _scan_plex(token)
            time.sleep(TICK * 4)
        with jobs_lock:
            if job["state"] == "adding":
                failed = any(s["state"] == "failed" for s in job["songs"])
                job.update(state="partial" if failed else "done", ended=time.time())
    _save_jobs()


def job_action(account, token, job_id, action):
    with jobs_lock:
        mine = [j for j in jobs if j["account"] == account and (j["id"] == job_id or not job_id)]
        if action == "clear":
            for job in mine:
                if job["state"] not in ACTIVE:
                    jobs.remove(job)
                    job_tokens.pop(job["id"], None)
        elif not job_id or not mine:
            raise ValueError("That download isn't in the list any more.")
        elif action == "cancel":
            job = mine[0]
            if job["state"] == "active":
                job["state"] = "cancelled"  # its thread stops the transfers
            if job["state"] != "adding":
                jobs.remove(job)
                job_tokens.pop(job["id"], None)
        elif action == "retry":
            job = mine[0]
            if job["state"] in ("failed", "partial"):
                for song in job["songs"]:
                    if song["state"] == "failed":
                        song["source"] = -1
                        if not _next_source(job, song):
                            song.update(source=0, state="new", tries=0)
                job.update(state="active", ended=0)
                job_tokens[job["id"]] = token
                threading.Thread(target=run_job, args=(job,), daemon=True).start()
        else:
            raise ValueError("Unknown action")
    _save_jobs()
    return {"ok": True}


def _songs_text(count):
    return f"{count} song" + ("" if count == 1 else "s")


def _speed_text(speed):
    return f" · {speed / 1048576:.1f} MB/s" if speed >= 104858 else f" · {speed // 1024} KB/s" if speed >= 1024 else ""


def _job_row(job):
    songs = job["songs"]
    done = sum(s["state"] == "done" for s in songs)
    speed = sum(s["speed"] for s in songs)
    size = sum(s["size"] for s in songs)
    have = sum(min(s["bytes"], s["size"]) for s in songs)
    percent = 100.0 * have / size if size else 100.0 * done / len(songs)
    album = len(songs) > 1
    status = job["state"]
    # `state` keeps slskd's words, which older app versions read.
    if status == "active":
        if any(s["state"] == "downloading" for s in songs):
            status, state = "downloading", "InProgress"
            detail = (f"{done} of {_songs_text(len(songs))}" if album else f"{percent:.0f}%") + _speed_text(speed)
        elif all(s["state"] == "new" and s["source"] == 0 for s in songs):
            status, state, detail = "starting", "Queued", "Starting…"
        else:
            status, state = "waiting", "Queued"
            detail = f"{done} of {_songs_text(len(songs))} · waiting" if done else (
                "Trying someone else…" if any(s["source"] > 0 for s in songs) else "Waiting for their turn to send")
    elif status == "adding":
        state, percent, detail = "Completed, Succeeded", 100.0, "Adding to your library…"
    elif status == "done":
        state, percent, detail = "Completed, Succeeded", 100.0, "In your library"
    elif status == "partial":
        state, detail = "Completed, Succeeded", f"Got {done} of {_songs_text(len(songs))}"
    else:
        state, detail = "Completed, Errored", "Nobody could send it right now"
    return {
        "id": job["id"], "title": job["title"], "artist": job["artist"], "cover": job["cover"],
        "kind": job["kind"], "folder": job["artist"], "username": songs[0]["username"],
        "state": state, "status": status, "detail": detail, "done": done, "total": len(songs),
        "percent": round(percent, 1), "size": size, "bytes": have, "speed": speed,
    }


def slsk_downloads(account):
    now = time.time()
    with jobs_lock:
        for job in [j for j in jobs if j["state"] not in ACTIVE and now - j["ended"] > KEEP_FINISHED]:
            jobs.remove(job)
            job_tokens.pop(job["id"], None)
        known = {(s["username"], s["filename"]) for j in jobs for s in j["songs"]}
        rows = [_job_row(j) for j in jobs if j["account"] == account]
    rows.sort(key=lambda r: r["status"] in ("done", "partial", "failed"))
    # Downloads started on slskd's own page, one row per folder while they last.
    folders = {}
    for t in _all_transfers():
        state = str(t.get("state") or "")
        if "completed" in state.lower() or (t["username"], t.get("filename")) in known:
            continue
        folder, folder_name, _, _ = _file_parts(str(t.get("filename") or ""))
        folders.setdefault((t["username"], folder), (folder_name, []))[1].append(t)
    for (username, _), (folder_name, files) in folders.items():
        size = sum(int(t.get("size") or 0) for t in files)
        have = sum(int(t.get("bytesTransferred") or 0) for t in files)
        speed = sum(int(t.get("averageSpeed") or 0) for t in files)
        moving = any("inprogress" in str(t.get("state")).lower() for t in files)
        rows.append({
            "id": "", "title": folder_name, "artist": "", "cover": "", "kind": "album", "folder": folder_name,
            "username": username, "state": "InProgress" if moving else "Queued",
            "status": "downloading" if moving else "waiting",
            "detail": f"{_songs_text(len(files))} left" + (_speed_text(speed) if moving else " · waiting"),
            "done": 0, "total": len(files), "percent": round(100.0 * have / size, 1) if size else 0.0,
            "size": size, "bytes": have, "speed": speed,
        })
    return {"downloads": rows[:40]}


class TooBig(Exception):
    pass


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(data)
        except ConnectionError:  # the app closed or lost its connection
            self.close_connection = True

    def account(self, hub=False):
        account = account_for(self.headers.get("X-Plex-Token", ""))
        if account is None:
            self.reply(401, {"error": "Sign in to Plex in Sonic first."})
            return None
        if hub and ALLOWED_ACCOUNTS and account not in ALLOWED_ACCOUNTS:
            self.reply(403, {"error": "This Plex account isn't allowed to use the music hub."})
            return None
        return account

    def body(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length > MAX_BODY:
            raise TooBig()
        return json.loads(self.rfile.read(length) or b"{}")

    def do_GET(self):
        url = urlparse(self.path)
        query = parse_qs(url.query)

        if url.path == "/jam/ping":
            return self.reply(200, {"ok": True})

        if url.path == "/hub/ping":
            account = self.account(hub=True)
            if account is None:
                return
            return self.reply(200, {"ok": True, "slskd": slskd_ping()})

        if url.path == "/covers/search":
            account = self.account(hub=True)
            if account is None:
                return
            q = (query.get("q") or [""])[0]
            artist = (query.get("artist") or [""])[0]
            album = (query.get("album") or [""])[0]
            return self.reply(200, {"covers": search_covers(q, artist, album)})

        if url.path == "/slsk/search":
            account = self.account(hub=True)
            if account is None:
                return
            q = (query.get("q") or [""])[0]
            kind = (query.get("kind") or ["all"])[0]
            try:
                return self.reply(200, slsk_search(q, kind))
            except Exception as err:
                return self.reply(502, {"error": str(err)})

        if url.path == "/slsk/downloads":
            account = self.account(hub=True)
            if account is None:
                return
            try:
                return self.reply(200, slsk_downloads(account))
            except Exception as err:
                return self.reply(502, {"error": str(err)})

        if url.path != "/jam/state":
            return self.reply(404, {"error": "not found"})
        account = self.account()
        if account is None:
            return
        try:
            since = int((query.get("since") or ["0"])[0] or 0)
        except ValueError:
            return self.reply(400, {"error": "bad since"})
        client = (query.get("client") or [""])[0]
        deadline = time.time() + 25
        with lock:
            room = room_for(account)
            while True:
                if client in room["members"]:
                    room["members"][client]["seen"] = time.time()
                if prune(room):
                    lock.notify_all()
                if room["version"] > since or time.time() >= deadline:
                    break
                lock.wait(timeout=min(5, max(0.1, deadline - time.time())))
            result = snapshot(room)
        self.reply(200, result)

    def do_POST(self):
        url = urlparse(self.path)
        account = self.account(hub=url.path.startswith("/slsk/"))
        if account is None:
            return
        try:
            body = self.body()
        except TooBig:
            self.close_connection = True
            return self.reply(413, {"error": "The request is too big."})
        except Exception:
            self.close_connection = True
            return self.reply(400, {"error": "bad request"})
        if not isinstance(body, dict):
            return self.reply(400, {"error": "bad request"})

        if url.path == "/slsk/download":
            try:
                result = slsk_download(account, self.headers.get("X-Plex-Token", ""), body)
                return self.reply(200, result)
            except ValueError as err:
                return self.reply(400, {"error": str(err)})
            except Exception as err:
                return self.reply(502, {"error": str(err)})

        if url.path == "/slsk/job":
            try:
                return self.reply(200, job_action(
                    account, self.headers.get("X-Plex-Token", ""),
                    str(body.get("id") or ""), str(body.get("action") or "")))
            except ValueError as err:
                return self.reply(400, {"error": str(err)})

        client = str(body.get("client") or "")[:64]
        if not client:
            return self.reply(400, {"error": "missing client"})
        with lock:
            room = room_for(account)
            if url.path == "/jam/member":
                member = room["members"].get(client)
                avatar = str(body.get("avatar") or "")
                if len(avatar) > MAX_AVATAR:
                    avatar = ""
                name = str(body.get("name") or "Listener")[:40]
                if member is None:
                    room["members"][client] = {"name": name, "avatar": avatar, "seen": time.time(), "joined": time.time()}
                    room["version"] += 1
                else:
                    changed = member["name"] != name or member["avatar"] != avatar
                    member.update(name=name, avatar=avatar, seen=time.time())
                    if changed:
                        room["version"] += 1
            elif url.path == "/jam/leave":
                if room["members"].pop(client, None) is not None:
                    room["version"] += 1
                    if not room["members"]:
                        room["state"] = None
            elif url.path == "/jam/state":
                state = body.get("state")
                if not isinstance(state, dict):
                    return self.reply(400, {"error": "missing state"})
                state["by"] = client
                state["position_at"] = now_ms()
                room["state"] = state
                room["version"] += 1
                if client in room["members"]:
                    room["members"][client]["seen"] = time.time()
            else:
                return self.reply(404, {"error": "not found"})
            lock.notify_all()
            result = snapshot(room)
        self.reply(200, result)


class Server(ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        if not isinstance(sys.exc_info()[1], (ConnectionError, TimeoutError)):
            super().handle_error(request, client_address)


if __name__ == "__main__":
    load_jobs()
    server = Server(("0.0.0.0", PORT), Handler)
    server.daemon_threads = True
    print(f"Sonic jam & music hub relay on port {PORT}", flush=True)
    server.serve_forever()
