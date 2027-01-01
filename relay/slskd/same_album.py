"""Keeps the songs of one download together as one album.

Sonic's hub may get an album's songs from several people, whose folders and tags differ a
little ("mgk" / "MGK", other MusicBrainz ids), and Plex shows each variant as its own album.
slskd runs this (after the MP3 converter) for every finished file: the first song of a
download decides the folder, album and album artist; the others get the same.
"""
import fcntl
import json
import os
from pathlib import Path
import re
import sys
import time
import urllib.parse
import urllib.request

sys.path.insert(0, str(Path(__file__).parent / "lib"))
from mutagen.id3 import ID3, ID3NoHeaderError, TALB, TCMP, TDRC, TPE2, TPOS, TRCK  # noqa: E402

HUB = os.environ.get("SONIC_HUB", "http://172.17.0.1:8790")
STATE = Path(os.environ.get("SONIC_ALBUMS", "/app/data/sonic-albums.json"))
ROOT = Path("/downloads")
# Ids of one particular release; a song from another release has other ones.
RELEASE_IDS = re.compile(r"musicbrainz[ _]?(album|release)|^barcode$|^catalog|^discogs", re.I)


def words(text):
    return set(re.findall(r"\w+", text.lower()))


def tags_of(path):
    try:
        return ID3(path)
    except ID3NoHeaderError:
        return ID3()


def text(tags, frame):
    return str(tags[frame].text[0]).strip() if frame in tags and tags[frame].text else ""


def album_of(tags, title="", artist=""):
    """What every song of the download should say, going by its first song."""
    album = text(tags, "TALB")
    if not album or (title and not words(album) & words(title)):
        album = title or album
    return {"album": album, "artist": text(tags, "TPE2") or artist or text(tags, "TPE1"),
            "date": text(tags, "TDRC"), "compilation": text(tags, "TCMP")}


def apply(path, tags, album, track=0, disc_number=0):
    """Writes the album's tags to a file. True when something had to change."""
    before = (text(tags, "TALB"), text(tags, "TPE2"), text(tags, "TDRC"), text(tags, "TCMP"), text(tags, "TPOS"))
    ids = [key for key in tags if key.startswith("TXXX:") and RELEASE_IDS.search(key[5:])]
    disc = str(disc_number or before[4] or "1")
    number = text(tags, "TRCK")
    if track and number.split("/")[0].lstrip("0") != str(track):
        number = str(track)  # it came from another album
    if number == text(tags, "TRCK") and before == (album["album"], album["artist"], album["date"], album["compilation"], disc) and not ids:
        return False
    for key in ids:
        del tags[key]
    for frame, kind, value in (("TALB", TALB, album["album"]), ("TPE2", TPE2, album["artist"]),
                               ("TDRC", TDRC, album["date"]), ("TCMP", TCMP, album["compilation"]), ("TPOS", TPOS, disc),
                               ("TRCK", TRCK, number)):
        tags.delall(frame)
        if value:
            tags.add(kind(encoding=3, text=[value]))
    times = path.stat()
    # To a copy first, so a crash can't leave half a file.
    copy = path.with_name(f".{path.name}.tags")
    copy.write_bytes(path.read_bytes())
    tags.save(copy, v2_version=4)
    copy.chmod(times.st_mode & 0o777)
    os.replace(copy, path)
    return True


def ask_hub(username, filename):
    query = urllib.parse.urlencode({"user": username, "file": filename})
    with urllib.request.urlopen(f"{HUB}/slsk/album?{query}", timeout=8) as reply:
        return json.load(reply)


def tidy(filename, username, remote, root=ROOT, ask=ask_hub):
    path = Path(filename)
    if path.suffix.lower() != ".mp3":
        path = path.with_suffix(".mp3")  # what the converter made of it
    if path.is_symlink() or not path.is_file() or not path.resolve().is_relative_to(root.resolve()):
        return
    job = ask(username, remote)
    if not job.get("id") or job.get("kind") == "track":
        return
    with open(STATE.with_suffix(".lock"), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            albums = json.loads(STATE.read_text())
        except (OSError, ValueError):
            albums = {}
        tags = tags_of(path)
        album = albums.get(job["id"])
        if album is None:
            # Songs of it that arrived earlier (before this script, say) show how it goes.
            first, first_tags = path, tags
            for folder, name in job.get("have") or []:
                old = path.parent.parent / Path(folder).name / Path(name).with_suffix(".mp3").name
                if old.is_file():
                    first, first_tags = old, tags_of(old)
                    break
            album = {**album_of(first_tags, job["title"], job["artist"]), "folder": str(first.parent), "time": time.time()}
            albums[job["id"]] = album
            albums = dict(sorted(albums.items(), key=lambda kv: kv[1]["time"])[-500:])
            STATE.with_suffix(".new").write_text(json.dumps(albums))
            os.replace(STATE.with_suffix(".new"), STATE)
        changed = apply(path, tags, album, job.get("track") or 0, job.get("disc") or 0)
        folder = Path(album["folder"])
        if path.parent != folder:
            folder.mkdir(exist_ok=True)
            target = folder / path.name
            if not target.exists():
                os.rename(path, target)
                changed = True
                try:
                    path.parent.rmdir()  # only when nothing is left in it
                except OSError:
                    pass
        if changed:
            print(f"Put with its album: {path.name}", flush=True)


def tidy_folder(folder):
    """Makes the songs already in a folder one album, the way most of them say."""
    files = sorted(Path(folder).glob("*.mp3"))
    found = [album_of(tags_of(f)) for f in files]
    if not found:
        return 0
    most = {key: max((a[key] for a in found), key=[a[key] for a in found].count) for key in found[0]}
    return sum(apply(f, tags_of(f), most) for f in files)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--folder"]:
        for name in sys.argv[2:]:
            print(f"{tidy_folder(name)} changed in {name}")
    else:
        event = {k.lower(): v for k, v in json.loads(os.environ["SLSKD_SCRIPT_DATA"]).items()}
        transfer = {k.lower(): v for k, v in (event.get("transfer") or {}).items()}
        tidy(event["localfilename"], str(transfer.get("username") or ""),
             str(event.get("remotefilename") or transfer.get("filename") or ""))
