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
  POST /slsk/download {username, files}       -> queue files on slskd
  GET  /slsk/downloads                        -> active/recent slskd downloads
  GET  /covers/search?q=...&artist=...&album=... -> high-res cover art candidates

Every jam reply carries "epoch", which changes when the relay restarts.
"""

import json
import os
import posixpath
import re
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
        best = max(found, key=lambda c: c["_rank"])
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


def slsk_search(query, kind="all"):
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
                if best_rank is None or rank > best_rank:
                    best_rank = rank
                    best = fc
            if best is not None:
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
                    "files": [
                        {"filename": str(f.get("filename")), "size": int(f.get("size") or 0)}
                        for f, _ in sorted(best["items"], key=lambda pair: pair[1].lower())
                    ],
                })

        # Pass 2: Also include Soulseek albums not on iTunes (OSTs, demos, bootlegs, etc.).
        extra_albums = {}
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
                    "files": [
                        {"filename": str(f.get("filename")), "size": int(f.get("size") or 0)}
                        for f, _ in sorted(fc["items"], key=lambda pair: pair[1].lower())
                    ],
                }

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


def slsk_download(username, files):
    username = str(username or "").strip()
    if not username or not isinstance(files, list) or not files:
        raise ValueError("Missing username or files")
    payload = []
    for f in files[:100]:
        if isinstance(f, dict) and f.get("filename"):
            payload.append({
                "filename": str(f["filename"]),
                "size": int(f.get("size") or 0),
            })
    if not payload:
        raise ValueError("No valid files to download")
    encoded_user = urllib.parse.quote(username, safe="")
    slskd_request("POST", f"/api/v0/transfers/downloads/{encoded_user}", payload, timeout=15)
    return {"ok": True, "queued": len(payload)}


def slsk_downloads():
    data = slskd_request("GET", "/api/v0/transfers/downloads", timeout=8) or []
    items = []
    for user_entry in data:
        if not isinstance(user_entry, dict):
            continue
        username = str(user_entry.get("username") or "")
        for directory in user_entry.get("directories") or []:
            if not isinstance(directory, dict):
                continue
            for f in directory.get("files") or []:
                if not isinstance(f, dict):
                    continue
                fname = str(f.get("filename") or "")
                _, folder_name, _, base = _file_parts(fname)
                state = str(f.get("state") or "")
                size = int(f.get("size") or 0)
                done = int(f.get("bytesTransferred") or 0)
                pct = float(f.get("percentComplete") or (100.0 * done / size if size else 0.0))
                items.append({
                    "title": _clean_title(base),
                    "folder": folder_name,
                    "username": username,
                    "state": state,
                    "percent": round(pct, 1),
                    "size": size,
                    "bytes": done,
                    "speed": int(f.get("averageSpeed") or 0),
                })
    # Show active downloads first, then completed/errored (capped to keep payload small).
    def sort_key(item):
        st = item["state"].lower()
        if "inprogress" in st or "initializing" in st:
            return 0
        if "queued" in st or "requested" in st:
            return 1
        if "completed, succeeded" in st or "succeeded" in st:
            return 2
        return 3
    items.sort(key=sort_key)
    return {"downloads": items[:60]}


class TooBig(Exception):
    pass


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(data)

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
                return self.reply(200, slsk_downloads())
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
        account = self.account(hub=(url.path == "/slsk/download"))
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
                result = slsk_download(body.get("username"), body.get("files"))
                return self.reply(200, result)
            except ValueError as err:
                return self.reply(400, {"error": str(err)})
            except Exception as err:
                return self.reply(502, {"error": str(err)})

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


if __name__ == "__main__":
    server = ThreadingHTTPServer(("0.0.0.0", PORT), Handler)
    server.daemon_threads = True
    print(f"Sonic jam & music hub relay on port {PORT}", flush=True)
    server.serve_forever()
