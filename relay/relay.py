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

def _itunes_search(term, entity="album", limit=12):
    params = urllib.parse.urlencode({"term": term, "media": "music", "entity": entity, "limit": str(limit)})
    req = urllib.request.Request(
        f"https://itunes.apple.com/search?{params}",
        headers={"User-Agent": "SonicPlayer/1.0", "Accept": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=6) as resp:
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
    results = _itunes_search(term, entity="album", limit=12)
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
            "size": 1200,
        })
    return covers


def _norm(text):
    return re.sub(r"[^a-z0-9]+", " ", (text or "").lower()).strip()


def _match_cover(art_pool, artist, title):
    target_artist = _norm(artist)
    target_title = _norm(title)
    best_score = 0
    best_url = ""
    for item in art_pool:
        ia = _norm(item["artist"])
        it = _norm(item["title"])
        score = 0
        if target_title and (target_title in it or it in target_title):
            score += 3
        if target_artist and (target_artist in ia or ia in target_artist):
            score += 2
        if score > best_score:
            best_score = score
            best_url = item["preview"] or item["url"]
    return best_url if best_score >= 2 else (art_pool[0]["preview"] if art_pool and len(art_pool) == 1 else "")


# ---- Soulseek quality ranking (320 kbps MP3 preferred, lossless converts to 320) ----

def _file_ext(filename):
    normalized = filename.replace("\\", "/")
    return posixpath.splitext(normalized)[1].lower()


def _file_parts(filename):
    normalized = filename.replace("\\", "/")
    folder = posixpath.dirname(normalized)
    base = posixpath.basename(normalized)
    folder_name = posixpath.basename(folder) if folder else ""
    parent_name = posixpath.basename(posixpath.dirname(folder)) if folder else ""
    return folder, folder_name, parent_name, base


def _quality_info(file_obj):
    ext = _file_ext(file_obj.get("filename") or "")
    bit_rate = int(file_obj.get("bitRate") or 0)
    bit_depth = int(file_obj.get("bitDepth") or 0)
    sample_rate = int(file_obj.get("sampleRate") or 0)
    is_vbr = bool(file_obj.get("isVariableBitRate"))
    if ext == ".mp3" and bit_rate >= 310 and not is_vbr:
        return 100, "MP3 320"
    if ext in LOSSLESS_EXTS:
        label = ext.lstrip(".").upper()
        if bit_depth and sample_rate:
            return 92, f"{label} → 320 MP3"
        return 90, f"{label} → 320 MP3"
    if ext == ".mp3" and bit_rate >= 256:
        return 70, f"MP3 {bit_rate}"
    if ext in CONVERT_EXTS:
        label = ext.lstrip(".").upper()
        if bit_rate >= 192 or bit_rate == 0:
            return 80, f"{label} → 320 MP3"
        return 35, f"{label} {bit_rate} → 320"
    if ext == ".mp3" and bit_rate >= 192:
        return 50, f"MP3 {bit_rate}"
    if ext == ".mp3" and bit_rate > 0:
        return 25, f"MP3 {bit_rate}"
    return 15, ext.lstrip(".").upper() or "Audio"


def _clean_title(text):
    name = posixpath.splitext(text)[0]
    name = re.sub(r"^\d{1,3}\s*[-._)\s]\s*", "", name).strip()
    return name or text


def slsk_search(query, kind="all"):
    query = query.strip()
    if not query:
        return {"results": [], "covers": []}

    # Look up cover art in parallel while slskd searches.
    art_pool = []
    def fetch_art():
        nonlocal art_pool
        items = _itunes_search(query, entity="album", limit=10)
        for item in items:
            raw = item.get("artworkUrl100") or item.get("artworkUrl60") or ""
            if raw:
                art_pool.append({
                    "title": str(item.get("collectionName") or ""),
                    "artist": str(item.get("artistName") or ""),
                    "preview": _preview_art(raw),
                    "url": _hi_res_art(raw),
                    "year": str(item.get("releaseDate") or "")[:4],
                })
    art_thread = threading.Thread(target=fetch_art, daemon=True)
    art_thread.start()

    search_id = str(uuid.uuid4())
    slskd_request("POST", "/api/v0/searches", {"id": search_id, "searchText": query}, timeout=10)
    responses = []
    deadline = time.time() + 6.5
    try:
        while time.time() < deadline:
            time.sleep(0.8)
            try:
                state = slskd_request("GET", f"/api/v0/searches/{search_id}", timeout=6)
                if isinstance(state, dict) and state.get("isComplete"):
                    break
                if isinstance(state, dict) and int(state.get("responseCount") or 0) >= 20:
                    time.sleep(0.5)
                    break
            except Exception:
                break
        responses = slskd_request("GET", f"/api/v0/searches/{search_id}/responses", timeout=10) or []
    finally:
        # Clean up completed search in the background.
        def cleanup():
            try:
                slskd_request("PUT", f"/api/v0/searches/{search_id}", None, timeout=4)
            except Exception:
                pass
            try:
                slskd_request("DELETE", f"/api/v0/searches/{search_id}", None, timeout=4)
            except Exception:
                pass
        threading.Thread(target=cleanup, daemon=True).start()

    art_thread.join(timeout=4)

    q_norm = _norm(query)
    q_words = [w for w in q_norm.split() if len(w) > 1]

    albums = {}  # dedup key -> best album result
    tracks = {}  # dedup key -> best track result

    for peer in responses:
        if not isinstance(peer, dict):
            continue
        if peer.get("hasFreeUploadSlot") is False and int(peer.get("queueLength") or 0) > 10:
            pass  # still keep if it's the only option; scored lower below
        username = str(peer.get("username") or "")
        if not username:
            continue
        upload_speed = int(peer.get("uploadSpeed") or 0)
        free_slot = 1 if peer.get("hasFreeUploadSlot") else 0
        queue_len = int(peer.get("queueLength") or 0)
        peer_files = [
            f for f in (peer.get("files") or [])
            if isinstance(f, dict) and _file_ext(str(f.get("filename") or "")) in AUDIO_EXTS
        ]
        if not peer_files:
            continue

        # Group files by folder for album candidates.
        by_folder = {}
        for f in peer_files:
            fname = str(f.get("filename") or "")
            folder, folder_name, parent_name, base = _file_parts(fname)
            by_folder.setdefault(folder, (folder_name, parent_name, []))[2].append((f, base))

        if kind in ("all", "album"):
            for folder, (folder_name, parent_name, items) in by_folder.items():
                if len(items) < 2:
                    continue
                scores = [_quality_info(f)[0] for f, _ in items]
                avg_q = sum(scores) / len(scores)
                best_ext_label = _quality_info(items[0][0])[1]
                # Prefer 320 MP3 and lossless, free upload slot, faster upload speed, more tracks.
                album_title = re.sub(r"\s*[\[(][^)\]]*(flac|mp3|320|24.?bit|web|cd|vinyl|lossless)[^)\]]*[\])]", "", folder_name, flags=re.I).strip() or folder_name
                artist = re.sub(r"\s*[\[(][^)\]]*[\])]", "", parent_name).strip()
                match_text = _norm(f"{artist} {album_title}")
                hits = sum(1 for w in q_words if w in match_text)
                rank = (avg_q, free_slot, hits, min(len(items), 30), upload_speed // 100_000, -queue_len)
                dedup = _norm(album_title)
                if not dedup:
                    continue
                total_size = sum(int(f.get("size") or 0) for f, _ in items)
                existing = albums.get(dedup)
                if existing is None or rank > existing["_rank"]:
                    albums[dedup] = {
                        "_rank": rank,
                        "kind": "album",
                        "title": album_title,
                        "artist": artist,
                        "quality": best_ext_label,
                        "quality_score": round(avg_q),
                        "username": username,
                        "track_count": len(items),
                        "size": total_size,
                        "cover": _match_cover(art_pool, artist, album_title),
                        "files": [
                            {"filename": str(f.get("filename")), "size": int(f.get("size") or 0)}
                            for f, _ in sorted(items, key=lambda pair: pair[1].lower())
                        ],
                    }

        if kind in ("all", "track"):
            for f in peer_files:
                fname = str(f.get("filename") or "")
                folder, folder_name, parent_name, base = _file_parts(fname)
                q_score, q_label = _quality_info(f)
                title = _clean_title(base)
                artist = re.sub(r"\s*[\[(][^)\]]*[\])]", "", parent_name).strip()
                album_name = re.sub(r"\s*[\[(][^)\]]*(flac|mp3|320|24.?bit|web|cd|vinyl|lossless)[^)\]]*[\])]", "", folder_name, flags=re.I).strip() or folder_name
                match_text = _norm(f"{artist} {album_name} {title}")
                hits = sum(1 for w in q_words if w in match_text)
                if q_words and hits == 0:
                    continue
                rank = (q_score, free_slot, hits, upload_speed // 100_000, -queue_len)
                dedup = _norm(title)
                if not dedup:
                    continue
                existing = tracks.get(dedup)
                if existing is None or rank > existing["_rank"]:
                    tracks[dedup] = {
                        "_rank": rank,
                        "kind": "track",
                        "title": title,
                        "artist": artist,
                        "album": album_name,
                        "quality": q_label,
                        "quality_score": q_score,
                        "username": username,
                        "track_count": 1,
                        "size": int(f.get("size") or 0),
                        "cover": _match_cover(art_pool, artist, album_name or title),
                        "files": [{"filename": fname, "size": int(f.get("size") or 0)}],
                    }

    # Drop internal sort keys and sort best quality / best match first.
    def finalize(items, limit):
        out = sorted(items.values(), key=lambda x: x["_rank"], reverse=True)[:limit]
        for item in out:
            item.pop("_rank", None)
        return out

    results = []
    if kind in ("all", "album"):
        results.extend(finalize(albums, 15))
    if kind in ("all", "track"):
        results.extend(finalize(tracks, 25))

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
