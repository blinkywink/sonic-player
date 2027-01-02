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
  GET  /slsk/search?q=...                     -> albums on Soulseek with their covers
  POST /slsk/download {username, files, title, artist, cover, kind}
                                              -> download an album or song in the background
  GET  /slsk/downloads                        -> this account's downloads, one row per album/song
  POST /slsk/job {id, action}                 -> cancel, retry or clear a download ("" = all finished)
  GET  /covers/search?q=...&artist=...&album=... -> high-res cover art candidates

Every jam reply carries "epoch", which changes when the relay restarts.
"""

import ipaddress
import json
import os
import posixpath
import re
import struct
import sys
import tempfile
import threading
import time
import unicodedata
import urllib.error
import urllib.parse
import urllib.request
import uuid
import zlib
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

def _get_json(url, tries=2):
    """A public web service's answer, or None. Busy services get a second chance."""
    req = urllib.request.Request(url, headers={"User-Agent": "SonicPlayer/1.0", "Accept": "application/json"})
    for left in reversed(range(tries)):
        try:
            with urllib.request.urlopen(req, timeout=7) as resp:
                return json.load(resp)
        except Exception:
            if left:
                time.sleep(0.7)
    return None


def _itunes_search(term, entity="album", limit=20, country="us"):
    params = urllib.parse.urlencode(
        {"term": term, "media": "music", "entity": entity, "limit": str(limit), "country": country})
    return (_get_json(f"https://itunes.apple.com/search?{params}") or {}).get("results") or []


def _deezer_albums(term, limit=40):
    """Albums in the shape of iTunes' answers, for when iTunes is busy or lacks a cover."""
    params = urllib.parse.urlencode({"q": term, "limit": str(limit)})
    reply = _get_json(f"https://api.deezer.com/search/album?{params}", tries=1) or {}
    return [{
        "collectionName": item.get("title"), "artistName": (item.get("artist") or {}).get("name"),
        "artworkUrl100": item.get("cover_big"), "trackCount": item.get("nb_tracks"),
        "collectionId": f"deezer:{item.get('id')}",
    } for item in reply.get("data") or [] if item.get("cover_big")]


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
    text = unicodedata.normalize("NFKD", text.replace("&", " and "))
    # Accents and apostrophes go (Beyoncé = Beyonce, Don't = Dont); Japanese and others stay, as words of their own.
    text = unicodedata.normalize("NFC", re.sub("[\u0300-\u036f'\u2019\u02bc`]", "", text)).lower()
    return " ".join(re.findall(r"[a-z0-9]+|[^\W_a-z0-9]+", text))


def _search_text(text):
    """Words the way Soulseek looks for them: "Don't" is "don t" in there."""
    return re.sub(r"[\W_]+", " ", text or "").strip().lower()


def _norm_words(text):
    return {w for w in _norm(text).split() if len(w) > 1 or w.isdigit() or not w.isascii()}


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
    # "Artist - Album - 05 - Song" and "Artist_Album_05_Song"
    name = re.sub(r"^.*?(?:\s-\s|_)(?:\d-)?\d{2}(?:\s-\s|_|\.\s)(?=\S)", "", name)
    name = re.sub(r"^(?:\d-\d{1,2}|\d{1,3}|0\d{3})\s*[-._)\s]\s*", "", name).strip()
    return name or text


_COPY = re.compile(r"(?:\s*\(\d\)|\s+-\s+copy(?:\s*\(\d+\))?)$", re.I)


def _drop_copies(files):
    """Leaves out "Song (1).flac" when the same folder has "Song.flac" too, just as long."""
    def split(f):
        folder, base = posixpath.split(str(f["filename"]).replace("\\", "/"))
        return folder, posixpath.splitext(base)[0].strip().casefold()

    lengths = {split(f): int(f.get("length") or 0) for f in files}
    kept = []
    for f in files:
        folder, name = split(f)
        original = lengths.get((folder, _COPY.sub("", name))) if _COPY.search(name) else None
        length = int(f.get("length") or 0)
        if original is None or (original and length and abs(original - length) > 2):
            kept.append(f)
    return kept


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


_search_start = threading.Lock()


def _slskd_collect(query):
    """Run one Soulseek search. slskd returns no responses at all until a search has completed."""
    search_id = str(uuid.uuid4())
    path = f"/api/v0/searches/{search_id}"
    ask = {
        "id": search_id,
        "searchText": query,
        "searchTimeout": 5000,  # ms without a new answer before it ends by itself
        "responseLimit": 250,
        "fileLimit": 20000,
    }
    # slskd takes new searches one at a time and refuses (429) while it starts another.
    with _search_start:
        for left in reversed(range(6)):
            try:
                slskd_request("POST", "/api/v0/searches", ask, timeout=10)
                break
            except Exception as err:
                if not left or "429" not in str(err):
                    raise
                time.sleep(0.4)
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


def _song_albums(songs, q_words):
    """The albums of the songs whose name was typed: [(album, song title), ...], best first."""
    out, seen = [], set()
    for song in songs:
        a_words = _norm_words(song["artist"])
        t_words = _norm_words(song["title"])
        named = q_words - a_words
        # Typed words that aren't the artist's have to be the song's name.
        if not (named or q_words <= t_words) or not q_words <= (a_words | t_words):
            continue
        key = (_norm(song["artist"]), _norm(song["album"]["clean_title"]))
        if key not in seen:
            seen.add(key)
            out.append((song["album"], song["title"]))
    return out


# Everyone else who shares a search result, so a download can move on when somebody refuses,
# goes offline or never starts sending.
_others_lock = threading.Lock()
_others = {}  # (username, first file) -> (time, [{"username", "files"}, ...], album id, files)
MAX_OTHERS = 5


def _source_key(username, files):
    return username, min((str(f.get("filename") or "") for f in files), default="")


def _remember(username, files, candidates, album_id=""):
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
        _others[_source_key(username, files)] = (time.time(), others, album_id, files)


def _folder_files(folder):
    return [
        {"filename": str(f.get("filename")), "size": int(f.get("size") or 0), "length": int(f.get("length") or 0)}
        for f, _ in sorted(folder["items"], key=lambda pair: pair[1].lower())
    ]


_searches_lock = threading.Lock()
_searches = {}  # query -> (time, reply)


def slsk_search(query):
    """Searches, or repeats the answer of the same search from the last few minutes."""
    key = _norm(query) or query.strip().lower()
    with _searches_lock:
        for old in [k for k, (at, _) in _searches.items() if time.time() - at > 300]:
            del _searches[old]
        if key in _searches:
            return _searches[key][1]
    reply = _slsk_search(query)
    if reply["results"]:
        with _searches_lock:
            while len(_searches) >= 30:
                del _searches[min(_searches, key=lambda k: _searches[k][0])]
            _searches[key] = (time.time(), reply)
    return reply


def _album_info(item):
    """An iTunes (or Deezer) album or song answer as an album."""
    raw = item.get("artworkUrl100") or item.get("artworkUrl60") or ""
    title = str(item.get("collectionName") or "").strip()
    artist = str(item.get("artistName") or "").strip()
    if not raw or not title:
        return None
    # A single is shown like any other album.
    title = re.sub(r"\s+-\s+Single$", "", title)
    return {
        "title": title,
        "clean_title": _strip_album_noise(re.sub(r"\s+-\s+EP$", "", title)) or title,
        "artist": artist,
        "preview": _preview_art(raw),
        "url": _hi_res_art(raw),
        "year": str(item.get("releaseDate") or "")[:4],
        "track_count": int(item.get("trackCount") or 0),
        "id": str(item.get("collectionId") or ""),
    }


def _slsk_search(query):
    """Albums only. Typing a song finds the album it's on (a single is an album of one)."""
    query = query.strip()
    if not query:
        return {"results": [], "covers": []}
    q_words = _norm_words(query) or set(_norm(query).split())

    # Real albums with their covers, and the albums of songs with this name.
    albums, songs = [], []

    def fetch_albums():
        found = _itunes_search(query, entity="album", limit=50) or _deezer_albums(query)
        seen = set()
        for info in filter(None, map(_album_info, found)):
            key = (_norm(info["artist"]), _norm(info["clean_title"]), info["track_count"] == 1)
            if key not in seen:
                seen.add(key)
                albums.append(info)

    def fetch_songs():
        for item in _itunes_search(query, entity="song", limit=50):
            info = _album_info(item)
            if info and item.get("trackName") and not item.get("collectionArtistName"):
                songs.append({"title": str(item["trackName"]).strip(), "artist": info["artist"], "album": info})

    responses = []

    def ask_soulseek(text):
        try:
            responses.append(_slskd_collect(text))
        except Exception:
            if text == query:
                raise

    failed = []

    def ask_query():
        try:
            ask_soulseek(query)
        except Exception as err:
            failed.append(err)

    main = threading.Thread(target=ask_query, daemon=True)
    lookups = [threading.Thread(target=fetch, daemon=True) for fetch in (fetch_albums, fetch_songs)]
    for thread in [main, *lookups]:
        thread.start()
    for thread in lookups:
        thread.join(timeout=16)
    art_pool, song_list = list(albums), list(songs)

    # People's answers only hold files with the typed words in their name, so a song's album
    # needs a search of its own.
    from_songs = _song_albums(song_list, q_words)
    extra = []
    for info, _ in from_songs:
        text = _search_text(f"{info['artist']} {info['clean_title']}")
        if info["track_count"] > 1 and text not in extra and _norm_words(text) != _norm_words(query):
            extra.append(text)
    extra_threads = [threading.Thread(target=ask_soulseek, args=(text,), daemon=True) for text in extra[:3]]
    for thread in extra_threads:
        thread.start()
    for thread in [main, *extra_threads]:
        thread.join(timeout=45)
    if failed and not any(responses):
        raise failed[0]

    # Everything one person shares, from all the searches together.
    peers = {}
    for peer in [p for answer in list(responses) for p in answer]:
        if not isinstance(peer, dict) or not peer.get("username"):
            continue
        known = peers.setdefault(str(peer["username"]), {**peer, "files": {}})
        for f in peer.get("files") or []:
            # Only files anyone may download (never locked ones).
            if (isinstance(f, dict) and not f.get("isLocked")
                    and _file_ext(str(f.get("filename") or "")) in AUDIO_EXTS):
                known["files"][str(f["filename"])] = f

    bad_peers = _bad_peers()
    folder_candidates = []  # every shared folder with music in it
    for username, peer in peers.items():
        by_folder = {}
        for fname, f in peer["files"].items():
            folder, folder_name, parent_name, base = _file_parts(fname)
            by_folder.setdefault(folder, (folder_name, parent_name, []))[2].append((f, base))
        for folder_name, parent_name, items in by_folder.values():
            # The same song twice in a folder: keep the better file.
            seen_base = {}
            for f, base in items:
                bk = _norm(posixpath.splitext(base)[0])
                if bk not in seen_base or _quality_info(f)[0] > _quality_info(seen_base[bk][0])[0]:
                    seen_base[bk] = (f, base)
            items = [(f, _file_parts(f["filename"])[3]) for f in _drop_copies([f for f, _ in seen_base.values()])]
            album_clean = _strip_album_noise(folder_name) or folder_name
            artist_clean = _strip_album_noise(parent_name)
            if _norm(artist_clean) in _GENERIC_DIRS:
                artist_clean = ""
            # Handle folders named "Artist - Album" when parent isn't the artist.
            if " - " in album_clean and not artist_clean:
                left, right = album_clean.split(" - ", 1)
                artist_clean, album_clean = left.strip(), right.strip()
            folder_candidates.append({
                "username": username,
                "free_slot": bool(peer.get("hasFreeUploadSlot")),
                "queue_len": int(peer.get("queueLength") or 0),
                "upload_speed": int(peer.get("uploadSpeed") or 0),
                "is_bad": username in bad_peers,
                "items": items,
                "album_clean": album_clean,
                "artist_clean": artist_clean,
                "path_words": _norm_words(f"{artist_clean} {album_clean} {folder_name} {parent_name}"),
            })

    def rank_of(fc, items, expected):
        avg_q = sum(_quality_info(f)[0] for f, _ in items) / len(items)
        return _album_folder_rank(avg_q, fc["free_slot"], fc["queue_len"], fc["upload_speed"],
                                  fc["is_bad"], len(items), expected)

    def entry(title, artist, cover, fitting, album_id=""):
        """A result from the best of the fitting [(rank, folder, items), ...]."""
        fitting.sort(key=lambda fit: fit[0], reverse=True)
        _, best, items = fitting[0]
        files = _folder_files({"items": items})
        _remember(best["username"], files, [
            {"username": fc["username"], "files": _folder_files({"items": its})} for _, fc, its in fitting[:12]
        ], album_id)
        return {
            "kind": "album", "title": title, "artist": artist, "album": title,
            "quality": _best_quality_label(items),
            "quality_score": round(sum(_quality_info(f)[0] for f, _ in items) / len(items)),
            "username": best["username"], "track_count": len(items),
            "size": sum(int(f.get("size") or 0) for f, _ in items),
            "cover": cover, "files": files,
        }

    def year(info):
        return f"{info['artist']} ({info['year']})" if info["year"] else info["artist"]

    # Real albums: right names, and always a cover.
    results, used_folders = [], set()
    place = {(_norm(info["artist"]), _norm(info["clean_title"])): at for at, (info, _) in enumerate(from_songs)}
    listed = {}
    for at, info in enumerate(art_pool):
        listed.setdefault((_norm(info["artist"]), _norm(info["clean_title"])), at)
    single_songs = {}
    for info, song in from_songs:
        if info["track_count"] == 1:
            single_songs[(_norm(info["artist"]), _norm(info["clean_title"]))] = song
    found_albums = set()
    for info in art_pool + [info for info, _ in from_songs]:
        key = (_norm(info["artist"]), _norm(info["clean_title"]))
        single = info["track_count"] == 1
        at_words, aa_words = _norm_words(info["clean_title"]), _norm_words(info["artist"])
        expected = info["track_count"]
        if not at_words or (key, single) in found_albums:
            continue
        fitting = []
        if single:
            whole_artist = set(_norm(info["artist"]).split())
            want = _song_words(single_songs.get(key, info["title"]), whole_artist)
            for fc in folder_candidates:
                for f, base in fc["items"]:
                    if (whole_artist <= set(_norm(str(f["filename"])).split())
                            and _song_words(_clean_title(base), whole_artist) == want):
                        fitting.append((rank_of(fc, [(f, base)], 1), fc, [(f, base)]))
        else:
            for fc in folder_candidates:
                title_hit = len(at_words & fc["path_words"]) / len(at_words)
                artist_hit = len(aa_words & fc["path_words"]) / len(aa_words) if aa_words else 1.0
                if title_hit < 0.7 or artist_hit < 0.6:
                    continue
                # Not a few loose songs of it, and not someone's whole collection.
                n_tracks = len(fc["items"])
                least = max(2, int(expected * 0.55)) if expected >= 4 else max(2, expected)
                if n_tracks < least or n_tracks > (expected + 12 if expected else 60):
                    continue
                fitting.append(((round(title_hit + artist_hit, 2), *rank_of(fc, fc["items"], expected)), fc, fc["items"]))
        if not fitting:
            continue
        found_albums.add((key, single))
        item = entry(info["title"], year(info), info["preview"] or info["url"], fitting, info["id"])
        if not single:
            used_folders.update((_norm(fc["artist_clean"]), _norm(fc["album_clean"])) for _, fc, _ in fitting)
        named = len(q_words & (at_words | aa_words))
        # What fits the typed words best, in the order iTunes finds most fitting (which knows
        # the original from its covers). Singles nobody asked for by name come last.
        asked = key in place
        spots = [place[key]] if asked else []
        if key in listed:
            spots.append(listed[key] + (3 if single else 0))
        results.append(((
            named if not asked else len(q_words),
            0 if single and not (q_words - aa_words) else 1,
            0 if q_words <= aa_words else -min(spots),
            fitting[0][0][1:5] if not single else fitting[0][0][:4],
        ), item, key, single))
    # A single whose song is on an album that's listed anyway isn't needed twice.
    on_albums = set()
    for song in song_list:
        key = (_norm(song["artist"]), _norm(song["album"]["clean_title"]))
        if song["album"]["track_count"] > 3 and (key, False) in found_albums:
            on_albums.add((key[0], _norm(song["title"])))
    results = [r for r in results if not (r[3] and r[2] in on_albums)]
    results.sort(key=lambda r: r[0], reverse=True)

    # Albums iTunes doesn't know (soundtracks, demos, bootlegs).
    extras = {}
    for fc in folder_candidates:
        name = _norm(fc["album_clean"])
        if not name or not 2 <= len(fc["items"]) <= 60 or (_norm(fc["artist_clean"]), name) in used_folders:
            continue
        hits = len(q_words & fc["path_words"])
        if hits < (len(q_words) if len(q_words) <= 2 else max(2, int(len(q_words) * 0.6))):
            continue
        extras.setdefault(name, []).append(((hits, *rank_of(fc, fc["items"], 0)), fc, fc["items"]))
    unknown = []
    for fitting in extras.values():
        fitting.sort(key=lambda fit: fit[0], reverse=True)
        best = fitting[0][1]
        # Only the same album by the same artist may stand in for it.
        same = [fit for fit in fitting if best["artist_clean"] and _norm(fit[1]["artist_clean"]) == _norm(best["artist_clean"])]
        unknown.append((fitting[0][0], entry(best["album_clean"], best["artist_clean"], _match_cover(
            art_pool, best["artist_clean"], best["album_clean"]), same or fitting[:1])))
    unknown.sort(key=lambda pair: pair[0], reverse=True)
    unknown = [item for _, item in unknown[:12]]

    # Nothing but loose songs: each is shown as an album of one.
    if not results and not unknown:
        loose = {}
        for fc in folder_candidates:
            for f, base in fc["items"]:
                title = _clean_title(base)
                if q_words <= set(_norm(str(f["filename"])).split()) and q_words & _norm_words(title):
                    loose.setdefault(_norm(title), []).append((rank_of(fc, [(f, base)], 1), fc, [(f, base)], title))
        for fits in sorted(loose.values(), key=len, reverse=True)[:12]:
            best = max(fits, key=lambda fit: fit[0])
            unknown.append(entry(best[3], best[1]["artist_clean"], _match_cover(
                art_pool, best[1]["artist_clean"], best[3]), [best[:3]]))

    _find_covers([item for item in unknown if not item["cover"]][:8])

    # Ones without any cover show only when nothing else was found.
    pictured = [item for item in unknown if item["cover"]]
    out, seen_titles, seen_covers = [], set(), set()
    for item in [r[1] for r in results] + (pictured if results or pictured else unknown):
        title_key = (_norm(_strip_album_noise(item["title"])), _norm(re.sub(r"\s*\(\d{4}\)$", "", item["artist"])))
        if title_key in seen_titles or (item["cover"] and item["cover"] in seen_covers):
            continue
        seen_titles.add(title_key)
        seen_covers.add(item["cover"])
        out.append(item)
    return {"results": out[:30], "covers": art_pool[:8]}


def _find_covers(items):
    """Looks up the covers of albums that still have none, all at once."""
    def look(item):
        pool = [info for info in map(_album_info, _deezer_albums(f"{item['artist']} {item['title']}".strip(), 5)) if info]
        item["cover"] = _match_cover(pool, item["artist"], item["title"])
    threads = [threading.Thread(target=look, args=(item,), daemon=True) for item in items]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=8)


# ---- Downloads: one job per album or song ----
#
# A job asks one person for its songs, watches slskd, and when a song fails or nothing moves
# for a while it asks the next person who shares the same album for what's still missing.
# When nobody's left it searches Soulseek again every so often, until it has every song.

jobs_lock = threading.RLock()
jobs = []  # newest first
job_tokens = {}  # job id -> Plex token, in memory only, for asking Plex to look for new files

TICK = float(os.environ.get("HUB_TICK", "2"))
WAIT_LIMIT = float(os.environ.get("HUB_WAIT_LIMIT", "120"))  # seconds without movement before trying someone else
KEEP_FINISHED = 24 * 3600
# Seconds until each new search for missing songs; the last one repeats.
LOOK_WAITS = [float(n) for n in os.environ.get("HUB_LOOK_WAITS", "5,600,1800,3600,7200,14400").split(",")]
LOOK_FOR = float(os.environ.get("HUB_LOOK_FOR", str(14 * 86400)))  # then it gives up
ACTIVE = ("active", "adding")


_save_lock = threading.Lock()  # several downloads may want to save at the same moment


def _save_jobs():
    with _save_lock:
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
        for job in jobs:
            # Ended without every song (older versions stopped there): keep looking.
            for s in job["songs"]:
                s["name"] = _song_id(s["filename"] or s.get("title", "") + ".x", job["artist"])
            if job["state"] in ("partial", "failed") and time.time() - job["created"] < LOOK_FOR:
                job.update(state="active", ended=0, added=sum(s["state"] == "done" for s in job["songs"]))
        unfinished = [j for j in jobs if j["state"] in ACTIVE]
    for job in unfinished:
        threading.Thread(target=run_job, args=(job,), daemon=True).start()
    threading.Thread(target=_check_finished, daemon=True).start()


def _song_id(filename, artist):
    base = posixpath.basename(filename.replace("\\", "/"))
    return " ".join(sorted(_song_words(_clean_title(base), set(_norm(artist).split()))))


# ---- What belongs to an album ----
#
# People often share only some of an album's songs. Every album download is compared with the
# real album (iTunes or Deezer: song names, order and lengths), and the songs that are missing
# are looked for like those that failed.

def _album_songs(album_id, country="us"):
    """An album with its songs: {"id", "title", "artist", "cover", "songs": [...]}, or None."""
    songs, title, artist, art = [], "", "", ""
    if album_id.startswith("deezer:"):
        number = album_id[7:]
        album = _get_json(f"https://api.deezer.com/album/{number}") or {}
        title, artist, art = album.get("title"), (album.get("artist") or {}).get("name"), album.get("cover_big")
        for t in (_get_json(f"https://api.deezer.com/album/{number}/tracks?limit=300") or {}).get("data") or []:
            songs.append({"title": str(t.get("title") or ""), "track": int(t.get("track_position") or 0),
                          "disc": int(t.get("disk_number") or 1), "length": int(t.get("duration") or 0)})
    elif album_id.isdigit():
        reply = _get_json(f"https://itunes.apple.com/lookup?id={album_id}&entity=song&limit=200&country={country}") or {}
        for t in reply.get("results") or []:
            if t.get("wrapperType") == "collection":
                title, artist, art = t.get("collectionName"), t.get("artistName"), t.get("artworkUrl100")
            elif t.get("kind") == "song":
                title = t.get("collectionName") or title  # in the album's own language
                songs.append({"title": str(t.get("trackName") or ""), "track": int(t.get("trackNumber") or 0),
                              "disc": int(t.get("discNumber") or 1), "length": int(t.get("trackTimeMillis") or 0) // 1000})
    if not songs or not title:
        return None
    return {"id": album_id, "title": re.sub(r"\s+-\s+Single$", "", str(title)), "artist": str(artist or ""),
            "cover": _hi_res_art(str(art or "")), "songs": songs}


def _file_place(filename):
    """(disc or 0, track or 0) from a file's name."""
    _, folder, _, base = _file_parts(filename)
    disc = re.search(r"\b(?:cd|disc|disk)\s*(\d)\b", folder, re.I)
    both = re.match(r"\s*(\d)-(\d{1,2})\D", base)
    if both:
        return int(both[1]), int(both[2])
    four = re.match(r"\s*0(\d)(\d\d)\D", base)
    if four:
        return int(four[1]), int(four[2])
    number = re.match(r"\s*(\d{1,3})(?=[\s._)-])", base) or re.search(r"[_-]\s*(\d{1,2})\s*[_-]", base)
    return int(disc[1]) if disc else 0, int(number[1]) if number else 0


def _length_fits(one, two, slack=0):
    """Whether two lengths can be the same recording; unknown ones can."""
    return not one or not two or abs(one - two) <= (slack or max(12, 0.08 * two))


def _match_songs(files, songs, artist):
    """Which song of the album each file is: {file index: song index}."""
    artist_words = set(_norm(artist).split())
    names = [_song_words(_clean_title(_file_parts(f["filename"])[3]), artist_words) for f in files]
    places = [_file_place(f["filename"]) for f in files]
    wanted = [_song_words(song["title"], artist_words) for song in songs]
    fits = []
    for i, f in enumerate(files):
        for j, song in enumerate(songs):
            length = f.get("length") or 0
            number = places[i][1] == song["track"] and places[i][0] in (0, song["disc"])
            both = len(names[i] & wanted[j]) / max(1, len(names[i] | wanted[j]))
            close = bool(length and song["length"] and abs(length - song["length"]) <= 4)
            if (names[i] and names[i] == wanted[j] and _length_fits(length, song["length"], 30)) or (
                    both >= 0.5 and (number or close)) or (number and close):
                fits.append((both, number, close, -i, -j))
    found, used = {}, set()
    for _, _, _, i, j in sorted(fits, reverse=True):
        if -i not in found and -j not in used:
            found[-i] = -j
            used.add(-j)
    return found


def _find_album(artist, title, files):
    """The album some files are from, when the search didn't already know it."""
    artist, title = re.sub(r"\s*\([^)]*\)", "", artist).strip(), title.strip()
    if " - " in title:  # "Artist - Album - 2023 - Title"
        first, title = title.split(" - ", 1)[0], title.rsplit(" - ", 1)[1]
        artist = artist or first
    plain = _strip_album_noise(title) or title
    words = _norm_words(plain)
    best, looked = None, 0
    searches = [lambda: [(a, "us") for a in _itunes_search(f"{artist} {plain}".strip(), limit=8)],
                lambda: [(a, "us") for a in _deezer_albums(f"{artist} {plain}".strip(), limit=6)],
                lambda: [(a, "jp") for a in _itunes_search(f"{artist} {plain}".strip(), limit=5, country="jp")]]
    if not f"{artist}{title}".isascii():
        searches.insert(0, searches.pop())
    for search in searches:
        for item, country in search():
            name = str(item.get("collectionName") or "")
            alike = len(words & _norm_words(name)) >= 0.6 * max(1, len(words))
            if looked >= 8 or not (alike or country == "jp"):
                continue
            looked += 1
            album = _album_songs(str(item.get("collectionId") or ""), country)
            if not album:
                continue
            same = len(_match_songs(files, album["songs"], artist))
            exact = _norm(album["title"]) == _norm(title)
            alike = alike or _edition(album["title"]) == _edition(title)
            if same < (0.6 if alike else 0.9) * len(files) or same < (2 if alike else 4):
                continue
            album["exact"] = exact
            # All the files count most: a deluxe's extra songs are only on the deluxe.
            score = (same, exact, -len(album["songs"]))
            if best is None or score > best[0]:
                best = (score, album)
        if best and best[0][0] == len(files) and best[0][1]:
            break
    return best and best[1]


def _plan(job):
    """Compares an album download with the real album and adds the songs that are missing."""
    if job.get("planned") or job["kind"] == "track":
        return
    files = [s for s in job["songs"] if s["filename"]]
    album = None
    try:
        if job.get("album_id"):
            album = _album_songs(job["album_id"])
        if album:
            album["exact"] = True
            if len(_match_songs(files, album["songs"], job["artist"])) < 0.5 * min(len(files), len(album["songs"])):
                album = None
        known = len(_match_songs(files, album["songs"], job["artist"])) if album else 0
        if known < len(files):  # maybe these are from a bigger edition
            other = _find_album(job["artist"], job["title"], files)
            if other and len(_match_songs(files, other["songs"], job["artist"])) > known:
                album = other
    except Exception as err:
        print(f"Couldn't look an album up: {err}", flush=True)
    with jobs_lock:
        job["planned"] = True
        if not album:
            return
        twin = [j for j in jobs if j is not job and j["account"] == job["account"] and j.get("planned")
                and j.get("album_id") == album["id"] and j["state"] in ACTIVE]
        if twin and job["state"] == "active" and not any(s["state"] == "done" for s in job["songs"]):
            job["state"] = "cancelled"  # the same album twice, from two people
            jobs.remove(job)
            return
        songs, found = album["songs"], _match_songs(files, album["songs"], job["artist"])
        # "DC THE DON (US rapper)" finds nothing on Soulseek; "DC THE DON" does.
        ours, real = set(_norm(job["artist"]).split()), set(_norm(album["artist"]).split())
        if real and (real <= ours or not ours):
            job["artist"] = album["artist"]
        # "Artist - Album - 2023 - Title" is someone's folder name, which nobody else uses.
        if _edition(album["title"]) == _edition(job["title"]) or " - " in job["title"]:
            job["title"] = album["title"]
        job.update(album_id=album["id"], art=album["cover"], cover=job["cover"] or album["cover"])
        for i, f in enumerate(files):
            f["name"] = _song_id(f["filename"], job["artist"])
            if i in found:
                song = songs[found[i]]
                f.update(also=_song_id(song["title"] + ".x", job["artist"]), length=song["length"],
                         track=song["track"], disc=song["disc"])
        # A file with an odd name may still be one of the songs.
        odd = [_file_place(f["filename"])[1] for i, f in enumerate(files) if i not in found]
        last = max((songs[j]["track"] for j in found.values()), default=0)
        missing = [song for j, song in enumerate(songs) if j not in found.values() and song["track"] not in odd
                   and (album["exact"] or song["track"] < last)]
        if len(files) >= len(songs) or odd.count(0) >= len(missing):
            missing = []
        for song in missing:
            name = _song_id(song["title"] + ".x", job["artist"])
            if name:
                job["songs"].append({
                    "name": name, "title": song["title"], "length": song["length"], "track": song["track"],
                    "disc": song["disc"], "source": 0, "username": "", "filename": "", "size": 0, "state": "failed",
                    "bytes": 0, "speed": 0, "tries": 0, "old": []})
    if missing:
        print(f"An album is missing {len(missing)} of {len(songs)} songs, looking for them", flush=True)
    _save_jobs()


def _check_finished():
    """After an update: downloads that ended before albums were compared with the real ones."""
    for job in list(jobs):
        if job["state"] == "done" and not job.get("planned"):
            before = len(job["songs"])
            _plan(job)
            with jobs_lock:
                if len(job["songs"]) == before or job not in jobs:
                    continue
                job.update(state="active", ended=0, added=before, since=time.time(), looks=0, next_look=0)
            threading.Thread(target=run_job, args=(job,), daemon=True).start()


def _clean_files(files):
    out = []
    for f in files[:100] if isinstance(files, list) else []:
        if isinstance(f, dict) and f.get("filename"):
            out.append({"filename": str(f["filename"]), "size": int(f.get("size") or 0), "length": int(f.get("length") or 0)})
    return _drop_copies(out)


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
        _, others, album_id, known = _others.get(_source_key(username, files), (0, [], "", []))
    if len(known) == len(files):
        files = known  # with the songs' lengths, which the apps don't send back
    with jobs_lock:
        for job in jobs:
            first = job["sources"][0]
            if (job["account"] == account and job["state"] in ACTIVE
                    and (_source_key(first["username"], first["files"]) == _source_key(username, files)
                         or (kind == job["kind"] == "album" and (_norm(job["artist"]), _norm(job["title"]))
                             == (_norm(artist), _norm(title))))):
                return {"ok": True, "queued": len(files), "id": job["id"]}
        job = {
            "id": uuid.uuid4().hex,
            "account": account,
            "kind": kind,
            "title": title,
            "artist": artist,
            "cover": str(body.get("cover") or "")[:500],
            "album_id": album_id,
            "created": time.time(),
            "ended": 0,
            "state": "active",
            "sources": [{"username": username, "files": files}] + others,
            "songs": [
                {"name": _song_id(f["filename"], artist), "source": 0, "username": username,
                 "filename": f["filename"], "size": f["size"], "length": f.get("length", 0), "state": "new", "bytes": 0,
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
            name = _song_id(f["filename"], job["artist"])
            if job["kind"] == "track" or (name and name in (song["name"], song.get("also"))
                                          and _length_fits(f.get("length"), song.get("length"))):
                been = [u for u in song.get("been", []) if u != song["username"]] + [song["username"]]
                song.update(source=index, username=source["username"], filename=f["filename"], id=None,
                            size=f["size"], state="new", bytes=0, speed=0, tries=0, old=[], been=been[-60:])
                return True
    return False


_look_lock = threading.Lock()  # one background search at a time, so typing a search stays quick


def _look_again(job, moved):
    """Searches for people who have the songs a job can't get, and asks them."""
    if job["kind"] != "track" and not job.get("replanned") and any(
            s["filename"] and s["state"] == "failed" and not s.get("track") for s in job["songs"]):
        # Songs that aren't on the album it was taken for: look that up once more.
        job.update(planned=False, replanned=True)
        _plan(job)
    artist, title = _search_text(job["artist"]), _search_text(_strip_album_noise(job["title"]))
    with jobs_lock:
        stuck = [dict(s) for s in job["songs"] if s["state"] not in ("done", "new")]
    names = {}  # the ways to say a song -> (song number, length)
    for at, s in enumerate(stuck):
        for name in (s["name"], s.get("also")):
            if name:
                names.setdefault(name, (at, s.get("length") or 0))
    by, on = _norm_words(job["artist"]), _norm_words(_strip_album_noise(job["title"]))
    found = {}  # (username, folder) -> [rank, {song number: file}]

    def search(text):
        with _look_lock:
            if job["state"] != "active":
                return
            answers = _slskd_collect(text)
        bad = _bad_peers()
        for peer in answers:
            username = str((peer or {}).get("username") or "")
            for f in (peer or {}).get("files") or []:
                path = str(f.get("filename") or "")
                if not username or f.get("isLocked") or _file_ext(path) not in AUDIO_EXTS:
                    continue
                song, length = names.get(_song_id(path, job["artist"]), (None, 0))
                words = set(_norm(path).split())
                if song is None or not by <= words or not _length_fits(f.get("length"), length):
                    continue
                # From another album (a best-of, say) only when it's the same recording.
                if job["kind"] != "track" and not on <= words and not (
                        by and length and f.get("length") and abs(int(f["length"]) - length) <= 3):
                    continue
                rank = (on <= words, username not in bad, bool(peer.get("hasFreeUploadSlot")),
                        -int(peer.get("queueLength") or 0), int(peer.get("uploadSpeed") or 0))
                known = found.setdefault((username, _file_parts(path)[0]), [rank, {}])[1]
                if song not in known or _quality_info(f)[0] > _quality_info(known[song])[0]:
                    known[song] = f

    search(f"{artist} {title}".strip())
    if job["kind"] != "track":
        have = {song for _, songs in found.values() for song in songs}
        # Long answers get cut short, so ask for the songs nobody had by name, a few each time.
        rest = [s for at, s in enumerate(stuck) if at not in have]
        start = 6 * (job.get("looks", 1) - 1) % len(rest) if rest else 0
        for s in (rest[start:] + rest[:start])[:6]:
            name = s.get("title") or _clean_title(posixpath.basename(s["filename"].replace("\\", "/")))
            search(f"{artist} {_search_text(name)}".strip())

    fresh = [
        {"username": username, "files": [{"filename": str(f["filename"]), "size": int(f.get("size") or 0),
                                          "length": int(f.get("length") or 0)} for f in songs.values()]}
        for (username, _), (_, songs) in sorted(found.items(), key=lambda kv: (kv[1][0][0], len(kv[1][1]), kv[1][0]), reverse=True)
    ][:30]
    stop = []
    with jobs_lock:
        if job["state"] != "active":
            return
        first = job["sources"][0]
        keys = {_source_key(s["username"], s["files"]) for s in fresh + [first]}
        older = [s for s in job["sources"][1:] if _source_key(s["username"], s["files"]) not in keys][:20]
        # Everyone gets another chance, new people first.
        job["sources"] = [first] + fresh + older + [first]
        for song in job["songs"]:
            if song["state"] == "failed":
                song["source"] = 0
                _next_source(job, song) or song.update(source=-1) or _next_source(job, song)
            elif song["state"] in ("waiting", "downloading"):
                # Still in someone's line: only leave it for a person who wasn't asked before.
                before = (song["username"], song.get("id"))
                others = [i for i, s in enumerate(job["sources"][:1 + len(fresh)]) if i and s["username"] != before[0]
                          and s["username"] not in song.get("been", [])]
                song["source"] = len(job["sources"]) - 1
                if time.time() - moved.get(before[0], 0) > WAIT_LIMIT and others:
                    song["source"] = others[0] - 1
                    if _next_source(job, song) and before[1]:
                        stop.append(before)
    _stop_transfers(stop)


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

    now = time.time()
    with jobs_lock:
        open_songs = [s for s in job["songs"] if s["state"] != "done"]
        resting = bool(open_songs) and all(s["state"] == "failed" for s in open_songs)
        lost = any(s["state"] == "failed" or (
            s["state"] == "waiting" and now - moved.get(s["username"], now) > WAIT_LIMIT) for s in open_songs)
        over = now - job.get("since", job["created"]) > LOOK_FOR
        if resting and over:
            got = any(s["state"] == "done" for s in job["songs"])
            job.update(state="adding" if got else "failed", ended=0 if got else now)
            return
        if lost and not over and not job.get("next_look"):
            job["next_look"] = now + LOOK_WAITS[min(job.get("looks", 0), len(LOOK_WAITS) - 1)]
        look = lost and not over and now >= job["next_look"]
        if look:
            job.update(looks=job.get("looks", 0) + 1, next_look=0)
    if look:
        _look_again(job, moved)
        return
    if resting:
        return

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
        if all(s["state"] == "done" for s in job["songs"]):
            job["state"] = "adding"
    _stop_transfers(stop)


def _retry(job, song, refused=False):
    """A song failed: once more from the same person (not if they refused), then someone else."""
    if not refused and song["tries"] < 1:
        song.update(state="new", bytes=0, speed=0, tries=song["tries"] + 1)
    elif not _next_source(job, song):
        song.update(state="failed", bytes=0, speed=0)


# ---- Library care: albums that Plex split, and low-res covers ----
#
# Plex renames artists and albums after it looked them up, so songs that arrive later don't
# match and start a second album. And many covers are small. Both get fixed here with the Plex
# sign-in the apps send along (kept in memory only): shortly after they connect, and after
# every download.

COVERS_FILE = os.environ.get("HUB_COVERS", os.path.join(tempfile.gettempdir(), "sonic-covers.json"))
FIXES_FILE = os.environ.get("HUB_FIXES", os.path.join(tempfile.gettempdir(), "sonic-fixes.json"))
LOW_RES = 1000  # pixels; smaller covers are looked up online
COVER_RETRY = 14 * 86400  # until a cover that wasn't found is looked up again
CARE_EVERY = 6 * 3600
CARE_PAUSE = float(os.environ.get("HUB_CARE_PAUSE", "3.5"))  # iTunes allows about 20 searches a minute
_care_lock = threading.Lock()
_care_at = {}  # account -> when its library was last looked after


def _plex(token, path, method="GET", data=None, raw=False, timeout=20):
    """Asks the Plex server, on whichever address works."""
    failed = None
    for base in PLEX_URLS:
        req = urllib.request.Request(base + path, data=data, method=method, headers={
            "Accept": "application/json", "X-Plex-Token": token, "X-Plex-Client-Identifier": "sonic-jam-relay",
            "X-Plex-Container-Start": "0", "X-Plex-Container-Size": "20000",
            **({"Content-Type": "image/jpeg"} if data else {})})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                body = resp.read(20_000_000)
            return body if raw else json.loads(body or b"{}").get("MediaContainer", {})
        except urllib.error.HTTPError:
            raise
        except Exception as err:
            failed = err
    raise failed or OSError("No Plex address")


_merge_lock = threading.Lock()
_joining = set()  # tokens with a check on the way


def _plex_albums(token):
    for section in _plex(token, "/library/sections").get("Directory") or []:
        if section.get("type") == "artist":
            for album in _plex(token, f"/library/sections/{section['key']}/all?type=9", timeout=60).get("Metadata") or []:
                yield album


def _album_folders(token, key):
    return {posixpath.dirname(part.get("file") or "")
            for song in _plex(token, f"/library/metadata/{key}/children").get("Metadata") or []
            for media in song.get("Media") or [] for part in media.get("Part") or []}


def _merge_split_albums(token):
    """Joins albums with the same name (or another edition's), artist and folder."""
    with _merge_lock:
        return _merge_now(token)


def _join_soon(token, wait):
    """Joins what Plex split while an album's songs are still coming in."""
    if not token or token in _joining:
        return
    _joining.add(token)

    def join():
        time.sleep(wait)  # Plex needs a moment to list a new song
        _joining.discard(token)
        try:
            _merge_split_albums(token)
        except Exception as err:
            print(f"Joining albums failed: {getattr(err, 'code', type(err).__name__)}", flush=True)

    threading.Thread(target=join, daemon=True).start()


def _merge_now(token):
    same = {}
    for album in _plex_albums(token):
        title = str(album.get("title"))
        same.setdefault((album.get("parentRatingKey"), _edition(title) or title.casefold()), []).append(album)
    merged = 0
    for group in same.values():
        by_folder = {}
        for album in group if len(group) > 1 else []:
            folders = _album_folders(token, album["ratingKey"])
            if len(folders) == 1:
                by_folder.setdefault(folders.pop(), []).append(album)
        for folder, parts in by_folder.items():
            if folder and len(parts) > 1:
                # Everything goes into the biggest part.
                parts.sort(key=lambda a: int(a.get("leafCount") or 0), reverse=True)
                others = ",".join(str(a["ratingKey"]) for a in parts[1:])
                _plex(token, f"/library/metadata/{parts[0]['ratingKey']}/merge?ids={others}", "PUT", raw=True, timeout=60)
                print(f"Merged {len(parts)} parts of an album", flush=True)
                if len({str(a.get("title")).casefold() for a in parts}) > 1:
                    # "X" grew into "X (Deluxe)": the files know the new name and order.
                    _plex(token, f"/library/metadata/{parts[0]['ratingKey']}/refresh?force=1", "PUT", raw=True, timeout=60)
                merged += 1
    return merged


def _picture_size(data):
    """Width and height of a JPEG, PNG or WebP, or (0, 0)."""
    if data[:8] == b"\x89PNG\r\n\x1a\n":
        return struct.unpack(">II", data[16:24])
    if data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        if data[12:16] == b"VP8X":
            return 1 + int.from_bytes(data[24:27], "little"), 1 + int.from_bytes(data[27:30], "little")
        if data[12:16] == b"VP8 ":
            return tuple(n & 0x3FFF for n in struct.unpack("<HH", data[26:30]))
        if data[12:16] == b"VP8L":
            bits = int.from_bytes(data[21:25], "little")
            return (bits & 0x3FFF) + 1, (bits >> 14 & 0x3FFF) + 1
    at = 2
    while data[:2] == b"\xff\xd8" and at + 9 < len(data):
        if data[at] != 0xFF:
            at += 1
        elif data[at + 1] in (0xFF, 0x01) or 0xD0 <= data[at + 1] <= 0xD8:
            at += 1 if data[at + 1] == 0xFF else 2
        elif 0xC0 <= data[at + 1] <= 0xCF and data[at + 1] not in (0xC4, 0xC8, 0xCC):
            height, width = struct.unpack(">HH", data[at + 5:at + 9])
            return width, height
        else:
            at += 2 + int.from_bytes(data[at + 2:at + 4], "big")
    return 0, 0


def _tiny_pixels(data):
    """The colours of a small PNG as one flat list of reds, greens and blues, or None."""
    try:
        width, height, depth, kind, _, _, interlaced = struct.unpack(">IIBBBBB", data[16:29])
        channels = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[kind]
        if depth != 8 or interlaced or width * height > 4096:
            return None
        at, packed, palette = 8, b"", b""
        while at < len(data):
            size, name = int.from_bytes(data[at:at + 4], "big"), data[at + 4:at + 8]
            packed += data[at + 8:at + 8 + size] if name == b"IDAT" else b""
            palette = data[at + 8:at + 8 + size] if name == b"PLTE" else palette
            at += 12 + size
        flat, out, row = zlib.decompress(packed), [], bytearray(width * channels)
        for y in range(height):
            start = y * (width * channels + 1)
            how, line, above = flat[start], bytearray(flat[start + 1:start + 1 + len(row)]), row
            for i in range(len(line)):
                a = line[i - channels] if i >= channels else 0
                b, c = above[i], above[i - channels] if i >= channels else 0
                near = min((abs(b - c), 0, a), (abs(a - c), 1, b), (abs(a + b - 2 * c), 2, c))[2]
                line[i] = (line[i] + (0, a, b, (a + b) // 2, near)[how]) & 255
            row = line
            for x in range(0, len(line), channels):
                out += (palette[3 * line[x]:3 * line[x] + 3] if kind == 3 else
                        line[x:x + 3] if channels > 2 else [line[x]] * 3)
        return out
    except Exception:
        return None


def _difference(one, two):
    """How far two tiny pictures are apart: 0 is the same, unrelated covers are above 0.15."""
    if not one or not two or len(one) != len(two):
        return None
    return sum(abs(a - b) for a, b in zip(one, two)) / len(one) / 255


def _fetch_picture(url):
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "SonicPlayer/1.0"})
        with urllib.request.urlopen(req, timeout=15) as resp:
            return resp.read(20_000_000)
    except Exception:
        return b""


def _sized_art(url, size, kind):
    """An iTunes or Deezer cover's address in another size."""
    url, found = re.subn(r"/\d+x\d+bb\.\w+$", f"/{size}x{size}bb.{kind}", url)
    return url if found else re.sub(r"/\d+x\d+-([\d-]+)\.\w+$", rf"/{size}x{size}-\1.{kind}", url)


def _edition(title):
    """An album's name without "Deluxe Edition", "- Single" and the like."""
    return _norm(re.sub(r"\s+-\s+(single|ep)$", "", _strip_album_noise(title), flags=re.I))


def _better_cover(artist, title, tiny):
    """(picture, width) of this very album's cover online, None when there's no sure one.

    `tiny` is the present cover. An album of this name with the same picture is always right;
    another picture only counts when the full name and the artist match.
    """
    term = f"{artist} {_strip_album_noise(title)}".strip()
    reply = _get_json("https://itunes.apple.com/search?" + urllib.parse.urlencode(
        {"term": term, "media": "music", "entity": "album", "limit": "25"}))
    if reply is None:
        raise OSError("iTunes is busy")
    best = None
    for search in (lambda: reply.get("results") or [], lambda: _deezer_albums(term, limit=15),
                   lambda: _itunes_search(term, limit=10, country="jp")):
        fitting = []
        for item in search():
            name, by = str(item.get("collectionName") or ""), _norm(str(item.get("artistName") or ""))
            exact = _norm(name) == _norm(title)
            if item.get("artworkUrl100") and _norm(title) and (exact or _edition(name) == _edition(title)):
                fitting.append((str(item["artworkUrl100"]), exact and by == _norm(artist)))
        for art, sure in fitting[:8]:
            apart = _difference(tiny, _tiny_pixels(_fetch_picture(_sized_art(art, 16, "png"))))
            same = apart is not None and apart < 0.06
            if same or sure:
                score = (not same, apart if apart is not None else 1)
                if best is None or score < best[0]:
                    best = (score, art)
        if best:
            break
    if best is None:
        return None
    picture = _fetch_picture(_sized_art(best[1], 1400, "jpg")) or _fetch_picture(_sized_art(best[1], 1200, "jpg"))
    width, height = _picture_size(picture)
    return (picture, width) if width and abs(width - height) <= width * 0.1 else None


def _download_cover(artist, title):
    """The cover of an album that was downloaded just now and recognised by its songs."""
    with jobs_lock:
        arts = [j["art"] for j in jobs if j.get("art") and _edition(j["title"]) == _edition(title)
                and _norm(j["artist"]) == _norm(artist)]
    for art in arts[:1]:
        picture = _fetch_picture(art)
        width, height = _picture_size(picture)
        if width and abs(width - height) <= width * 0.1:
            return picture, width
    return None


def _number_songs(token):
    """Puts an album that grew (into its deluxe, say) in the new order: Plex keeps the old track numbers."""
    with jobs_lock:
        todo = [j for j in jobs if j["state"] == "done" and j.get("album_id") and not j.get("numbered")]
        wanted = [(j, _edition(j["title"]), {re.sub(r"\.\w+$", "", s["filename"].replace("\\", "/").rsplit("/", 1)[-1]).casefold():
                                             (s.get("disc") or 1, s["track"]) for s in j["songs"] if s.get("track")})
                  for j in todo]
    if not wanted:
        return
    for section in _plex(token, "/library/sections").get("Directory") or []:
        if section.get("type") != "artist":
            continue
        songs = _plex(token, f"/library/sections/{section['key']}/all?type=10", timeout=60).get("Metadata") or []
        for job, album, tracks in wanted:
            if len({disc for disc, _ in tracks.values()}) > 1:
                continue  # several discs start over at 1: left to Plex
            mine = []
            for song in songs:
                file = next((p.get("file") or "" for m in song.get("Media") or [] for p in m.get("Part") or []), "")
                name = re.sub(r"\.\w+$", "", posixpath.basename(file)).casefold()
                if name in tracks and _edition(song.get("parentTitle") or "") == album:
                    mine.append((song, tracks[name][1]))
            # Only one whole album, so a same-named other copy is never touched.
            if len({song.get("parentRatingKey") for song, _ in mine}) != 1 or len(mine) != len(tracks):
                continue
            changed = 0
            for song, track in mine:
                if song.get("index") != track:
                    _plex(token, f"/library/sections/{section['key']}/all?type=10&id={song['ratingKey']}&index.value={track}",
                          "PUT", raw=True)
                    changed += 1
            job["numbered"] = True
            if changed:
                print(f"Put {changed} songs of an album in order", flush=True)
    _save_jobs()


def _apply_fixes(token):
    """Names and covers set by hand: [{"key", "was", "title", "cover"}, ...], each done once."""
    try:
        with open(FIXES_FILE, encoding="utf-8") as saved:
            fixes = json.load(saved)
    except (OSError, ValueError):
        return
    for fix in [f for f in fixes if not f.get("done")]:
        now_album = (_plex(token, f"/library/metadata/{fix['key']}").get("Metadata") or [{}])[0]
        if now_album.get("title") == fix["was"]:
            picture = _fetch_picture(fix["cover"])
            if not _picture_size(picture)[0]:
                continue
            section = now_album["librarySectionID"]
            new = urllib.parse.urlencode({"title.value": fix["title"], "title.locked": 1}, quote_via=urllib.parse.quote)
            # Plex versions differ in which of these they take.
            for path in (f"/library/metadata/{fix['key']}?type=9&{new}",
                         f"/library/sections/{section}/all?type=9&id={fix['key']}&{new}"):
                try:
                    _plex(token, path, "PUT", raw=True)
                except urllib.error.HTTPError as err:
                    print(f"Plex didn't take a new name: {err.code} {err.read(300)!r}", flush=True)
                    continue
                renamed = (_plex(token, f"/library/metadata/{fix['key']}").get("Metadata") or [{}])[0].get("title")
                if renamed == fix["title"]:
                    break
            else:
                continue
            _plex(token, f"/library/metadata/{fix['key']}/posters", "POST", data=picture, raw=True, timeout=40)
            print("Set an album's name and cover", flush=True)
        fix["done"] = True
    with open(FIXES_FILE, "w", encoding="utf-8") as out:
        json.dump(fixes, out)


def _improve_covers(token):
    """Puts a sharper cover on Plex for albums with a small one, or none."""
    try:
        with open(COVERS_FILE, encoding="utf-8") as saved:
            known = json.load(saved)
    except (OSError, ValueError):
        known = {}
    improved = 0
    for album in list(_plex_albums(token)):
        key, thumb = str(album["ratingKey"]), str(album.get("thumb") or "")
        seen = known.get(key) or {}
        if seen.get("thumb") == thumb and time.time() < seen.get("again", 0):
            continue
        title, artist = str(album.get("title") or ""), str(album.get("parentTitle") or "")
        picture = b""
        if thumb:
            try:
                picture = _plex(token, thumb, raw=True)
            except urllib.error.HTTPError as err:
                if err.code != 404:
                    raise
        side = min(_picture_size(picture))
        entry = {"thumb": thumb, "side": side, "again": time.time() + COVER_RETRY, "title": title}
        if side < LOW_RES:
            time.sleep(CARE_PAUSE)
            tiny = None
            if picture:
                try:
                    query = urllib.parse.urlencode({"url": thumb, "width": 16, "height": 16, "minSize": 1,
                                                    "upscale": 1, "format": "png"})
                    tiny = _tiny_pixels(_plex(token, f"/photo/:/transcode?{query}", raw=True))
                except Exception:
                    pass
            try:
                found = _download_cover(artist, title) or _better_cover(artist, title, tiny)
            except OSError:
                found, entry["again"] = None, time.time() + 1800
            if found and found[1] >= max(600, side * 1.25):
                _plex(token, f"/library/metadata/{key}/posters", "POST", data=found[0], raw=True, timeout=40)
                now_album = (_plex(token, f"/library/metadata/{key}").get("Metadata") or [{}])[0]
                entry.update(thumb=str(now_album.get("thumb") or ""), was=side, side=found[1])
                improved += 1
        known[key] = entry
        try:
            with open(COVERS_FILE + ".new", "w", encoding="utf-8") as out:
                json.dump(known, out)
            os.replace(COVERS_FILE + ".new", COVERS_FILE)
        except OSError:
            pass
    if improved:
        print(f"Put {improved} sharper covers on Plex", flush=True)
    return improved


def _care(token, wait=0):
    time.sleep(wait)
    with _care_lock:
        for job in (_merge_split_albums, _number_songs, _apply_fixes, _improve_covers):
            try:
                job(token)
            except Exception as err:  # someone else's server, say
                print(f"Library care stopped in {job.__name__}: {getattr(err, 'code', type(err).__name__)}", flush=True)


def care_soon(account, token):
    """Called whenever an app talks to the hub."""
    if os.environ.get("HUB_CARE") == "0" or time.time() - _care_at.get(account, 0) < CARE_EVERY:
        return
    _care_at[account] = time.time()
    threading.Thread(target=_care, args=(token,), daemon=True).start()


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


def _add_to_library(job):
    """Lets Plex find the songs that just arrived."""
    if all(s["state"] != "done" for s in job["songs"]):
        return
    # Files that aren't MP3 are converted right after they arrive; Plex should find the result.
    converted = any(_file_ext(s["filename"]) != ".mp3" for s in job["songs"] if s["state"] == "done")
    time.sleep(TICK * (12 if converted else 3))
    token = job_tokens.get(job["id"])
    if token:
        _scan_plex(token)
        time.sleep(TICK * 4)
        if os.environ.get("HUB_CARE") != "0":
            # Plex needs a moment to list the new songs.
            threading.Thread(target=_care, args=(token, TICK * 20), daemon=True).start()


def run_job(job):
    moved = {}
    shown = None
    _plan(job)
    while job["state"] == "active":
        try:
            _step(job, moved)
        except Exception as err:  # slskd restarting, say: try again
            print(f"Download check failed: {err}", flush=True)
        states = [s["state"] for s in job["songs"]]
        if states != shown:
            if states.count("done") > (shown or []).count("done") and os.environ.get("HUB_CARE") != "0":
                _join_soon(job_tokens.get(job["id"]), TICK * 15)
            shown = states
            _save_jobs()
        # Some songs are here and the rest may take a while: put these in the library already.
        done = states.count("done")
        if job["state"] == "active" and done > job.get("added", 0) and done + states.count("failed") == len(states):
            _add_to_library(job)
            job["added"] = done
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
        _add_to_library(job)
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
            if job["state"] == "active":  # don't wait for the next search
                job.update(next_look=time.time(), since=time.time())
            elif job["state"] in ("failed", "partial"):
                for song in job["songs"]:
                    if song["state"] == "failed":
                        song["source"] = -1
                        if not _next_source(job, song) and song["filename"]:
                            song.update(source=0, state="new", tries=0)
                job.update(state="active", ended=0, since=time.time(), looks=0, next_look=0)
                job_tokens[job["id"]] = token
                threading.Thread(target=run_job, args=(job,), daemon=True).start()
        else:
            raise ValueError("Unknown action")
    _save_jobs()
    return {"ok": True}


def album_for(username, filename):
    """The download a finished file belongs to, for relay/slskd/same_album.py."""
    with jobs_lock:
        for job in jobs:
            for song in job["songs"]:
                if filename and song["username"] == username and song["filename"] == filename:
                    # Songs that are here already: their folder is the album's.
                    have = [list(_file_parts(s["filename"])[1::2]) for s in job["songs"]
                            if s["state"] == "done" and s is not song]
                    return {"id": job["id"], "kind": job["kind"], "title": job["title"], "artist": job["artist"],
                            "track": song.get("track", 0), "disc": song.get("disc", 0), "have": have}
    return {}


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
    percent = 100.0 * have / size if size and all(s["size"] for s in songs) else 100.0 * done / len(songs)
    album = len(songs) > 1
    status = job["state"]
    looking = False  # has what it could get, and keeps searching for the rest
    # `state` keeps slskd's words, which older app versions read.
    if status == "active":
        if any(s["state"] == "downloading" for s in songs):
            status, state = "downloading", "InProgress"
            detail = (f"{done} of {_songs_text(len(songs))}" if album else f"{percent:.0f}%") + _speed_text(speed)
        elif all(s["state"] == "new" and s["source"] == 0 for s in songs):
            status, state, detail = "starting", "Queued", "Starting…"
        elif done and job.get("added", 0) == done:
            status, looking, state = "partial", True, "Completed, Succeeded"
            detail = f"{done} of {_songs_text(len(songs))} · still looking for the rest"
        elif all(s["state"] == "failed" for s in songs):
            status, state, detail = "waiting", "Queued", "Nobody can send it yet · still looking"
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
        "state": state, "status": status, "detail": detail, "done": done, "total": len(songs), "looking": looking,
        "percent": round(percent, 1), "size": size, "bytes": have, "speed": speed,
    }


def slsk_downloads(account, token=None):
    now = time.time()
    with jobs_lock:
        for job in jobs:
            if token and job["account"] == account:
                job_tokens.setdefault(job["id"], token)  # forgotten when the relay restarts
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
        if not ALLOWED_ACCOUNTS or account in ALLOWED_ACCOUNTS:
            care_soon(account, self.headers.get("X-Plex-Token", ""))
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

        if url.path == "/slsk/album":  # slskd's script asks which album a file belongs to
            if not ipaddress.ip_address(self.client_address[0]).is_private or self.headers.get("X-Forwarded-For"):
                return self.reply(403, {"error": "Only from this computer"})
            return self.reply(200, album_for((query.get("user") or [""])[0], (query.get("file") or [""])[0]))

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
            try:
                return self.reply(200, slsk_search(q))
            except Exception as err:
                return self.reply(502, {"error": str(err)})

        if url.path == "/slsk/downloads":
            account = self.account(hub=True)
            if account is None:
                return
            try:
                return self.reply(200, slsk_downloads(account, self.headers.get("X-Plex-Token")))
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
