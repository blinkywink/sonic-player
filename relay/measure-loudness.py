#!/usr/bin/env python3
"""Measures the loudness of songs Plex skipped (an album that arrived in pieces).

Plex measures an album once; songs added to it later can stay unmeasured and play
far too loud. Run by cron every few minutes; does nothing when nothing is missing.
"""
import fcntl, json, os, sqlite3, subprocess, sys, time

DB = ("/home/umbrel/umbrel/app-data/plex/data/config/Library/Application Support/Plex Media Server/"
      "Plug-in Support/Databases/com.plexapp.plugins.library.db")
HERE = os.path.dirname(os.path.abspath(__file__))
TRIES = os.path.join(HERE, "measure-tries.json")

lock = open(os.path.join(HERE, "measure.lock"), "w")
try:
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
except OSError:
    sys.exit()

db = sqlite3.connect(f"file:{DB}?mode=ro", uri=True, timeout=20)
missing = {}
for album, title, song in db.execute("""
        select al.id, al.title, t.id from metadata_items t join metadata_items al on al.id = t.parent_id
        join media_items m on m.metadata_item_id = t.id join media_parts p on p.media_item_id = m.id
        join media_streams s on s.media_part_id = p.id and s.stream_type_id = 2
        where t.metadata_type = 10 and t.added_at < ? and coalesce(s.extra_data, '') not like '%ld:gain%'""",
        (time.time() - 180,)):
    missing.setdefault(album, (title, []))[1].append(song)
db.close()
try:
    tries = json.load(open(TRIES))
except (OSError, ValueError):
    tries = {}
for album, (title, songs) in missing.items():
    key = f"{album}:{','.join(map(str, sorted(songs)))}"
    if tries.get(key, 0) >= 3:  # a broken file, say
        continue
    tries[key] = tries.get(key, 0) + 1
    json.dump(tries, open(TRIES, "w"))
    done = subprocess.run(
        ["docker", "exec", "-u", "abc", "-e", "LD_LIBRARY_PATH=/usr/lib/plexmediaserver/lib",
         "-e", "PLEX_MEDIA_SERVER_APPLICATION_SUPPORT_DIR=/config/Library/Application Support", "plex_server_1",
         "nice", "timeout", "900", "/usr/lib/plexmediaserver/Plex Media Scanner",
         "--analyze-loudness", "--force", "--item", str(album)], capture_output=True)
    print(time.strftime("%F %T"), f"measured {title}: {len(songs)} songs were missing, exit {done.returncode}", flush=True)
