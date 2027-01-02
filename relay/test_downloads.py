"""Runs the relay against a pretend slskd and Plex. No Soulseek, no real files.

python relay/test_downloads.py
"""
import json
import os
import tempfile
import threading
import time
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote

transfers = {}  # id -> transfer
behaviour = {}  # person -> "good" | "refuses" | "offline" | "silent" | "errors-once" | "slow"
asked = []  # (person, filename)
scans = []
hits = {"search": 0}
shares = {}  # person -> [filenames]


class Fake(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send(self, body, status=200):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/library/sections":
            return self.send({"MediaContainer": {"Directory": [{"key": "4", "type": "artist"}, {"key": "1", "type": "movie"}]}})
        if self.path.startswith("/library/sections/"):
            scans.append((self.path, self.headers["X-Plex-Token"]))
            return self.send({})
        if self.path.endswith("/responses"):
            return self.send([
                {"username": u, "hasFreeUploadSlot": True, "queueLength": 0, "uploadSpeed": 9000000 - i * 1000000,
                 "files": [{"filename": f, "size": 1000, "bitRate": 320} for f in files]}
                for i, (u, files) in enumerate(shares.items())])
        if "/searches/" in self.path:
            return self.send({"isComplete": True, "responseCount": len(shares)})
        if self.path.endswith("/transfers/downloads"):
            people = {}
            for t in transfers.values():
                how = behaviour.get(t["username"], "good")
                if "Completed" not in t["state"]:
                    t["looks"] += 1
                    if how == "refuses":
                        t["state"] = "Completed, Rejected"
                    elif how == "errors-once" and sum(a == (t["username"], t["filename"]) for a in asked) == 1:
                        t["state"] = "Completed, Errored"
                    elif how == "slow":
                        t.update(state="InProgress", bytesTransferred=400, averageSpeed=2097152)
                    elif how in ("good", "errors-once"):
                        if t["looks"] > 1:
                            t.update(state="Completed, Succeeded", bytesTransferred=t["size"])
                        else:
                            t.update(state="InProgress", bytesTransferred=500)
                people.setdefault(t["username"], []).append(t)
            return self.send([{"username": u, "directories": [{"files": f}]} for u, f in people.items()])
        self.send({})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path.endswith("/searches"):
            hits["search"] += 1
            return self.send({})
        person = unquote(self.path.rsplit("/", 1)[1])
        if behaviour.get(person) == "offline":
            return self.send("User is offline", 500)
        for f in body:
            asked.append((person, f["filename"]))
            key = str(len(asked))
            transfers[key] = {"id": key, "username": person, "filename": f["filename"], "size": f["size"], "looks": 0,
                              "state": "Queued, Remotely", "bytesTransferred": 0, "requestedAt": f"{len(asked):09}"}
        self.send({}, 201)

    def do_DELETE(self):
        if "/transfers/" in self.path:
            transfers[self.path.rsplit("/", 1)[1]]["state"] = "Completed, Cancelled"
        self.send({})


def files_of(person):
    return [{"filename": f, "size": 1000} for f in files(person)]


fake = ThreadingHTTPServer(("127.0.0.1", 0), Fake)
threading.Thread(target=fake.serve_forever, daemon=True).start()
base = f"http://127.0.0.1:{fake.server_port}"
os.environ.update(SLSKD_URL=base, PLEX_URL=base, JAM_TEST="1", HUB_CARE="0", HUB_TICK="0.02", HUB_WAIT_LIMIT="0.3", HUB_LOOK_WAITS="0.1,0.5",
                  HUB_JOBS=os.path.join(tempfile.mkdtemp(), "jobs.json"))
import relay  # noqa: E402

relay._itunes_search = lambda *args, **kwargs: []
relay._get_json = lambda *args, **kwargs: None  # no internet
server = relay.Server(("127.0.0.1", 0), relay.Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()


def call(path, body=None, account="me"):
    req = urllib.request.Request(f"http://127.0.0.1:{server.server_port}{path}",
                                 data=None if body is None else json.dumps(body).encode(),
                                 headers={"X-Plex-Token": account})
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.load(resp)


def files(person, count=3):
    return [f"{person}\\Example Band\\First Light\\0{n} - Song {word}.mp3"
            for n, word in zip(range(1, count + 1), ("Alpha", "Beta", "Gamma"))]


class Downloads(unittest.TestCase):
    def setUp(self):
        for store in (transfers, behaviour, asked, scans, shares, relay._others, relay._searches):
            store.clear()
        relay._bad_peers_cache = (0.0, set())
        with relay.jobs_lock:
            for job in relay.jobs:
                job["state"] = "ended"  # its thread stops
            relay.jobs.clear()

    def get(self, people):
        behaviour.update(people)
        for person in people:
            shares.setdefault(person, files(person))
        result = call("/slsk/search?q=example+band+first+light&kind=album")["results"][0]
        self.assertEqual(result["username"], next(iter(people)))
        call("/slsk/download", result)
        return result

    def wait(self, *statuses):
        for _ in range(400):
            rows = call("/slsk/downloads")["downloads"]
            if rows and rows[0]["status"] in statuses:
                return rows[0]
            time.sleep(0.02)
        self.fail(f"never {statuses}: {rows}")

    def test_album_arrives_and_plex_looks(self):
        self.get({"ann": "good"})
        row = self.wait("done")
        self.assertEqual((row["done"], row["total"], row["percent"], row["detail"]), (3, 3, 100.0, "In your library"))
        self.assertEqual(scans, [("/library/sections/4/refresh", "me")])
        self.assertIn("succeeded", row["state"].lower())

    def test_moves_on_when_refused_offline_or_silent(self):
        self.get({"ann": "refuses", "bob": "offline", "cat": "silent", "dan": "good"})
        self.assertEqual(self.wait("done", "failed", "partial")["status"], "done")
        self.assertEqual({f for p, f in asked if p == "dan"}, set(files("dan")))
        self.assertTrue(all("Completed" in t["state"] for t in transfers.values()))

    def test_only_missing_songs_come_from_someone_else(self):
        shares["ann"] = files("ann")
        self.get({"ann": "good", "bob": "good"})
        # Ann's second song breaks off twice.
        real = Fake.do_GET

        def broken(handler):
            for t in transfers.values():
                if t["username"] == "ann" and "Beta" in t["filename"]:
                    t["state"] = "Completed, Errored"
            real(handler)
        Fake.do_GET = broken
        try:
            self.wait("done")
        finally:
            Fake.do_GET = real
        self.assertEqual([f for p, f in asked if p == "bob"], [files("bob")[1]])

    def test_same_person_gets_a_second_chance(self):
        self.get({"ann": "errors-once"})
        self.wait("done")
        self.assertEqual(len(asked), 6)

    def test_keeps_looking_until_someone_has_it(self):
        self.get({"ann": "refuses"})
        for _ in range(100):
            row = self.wait("waiting")
            if "still looking" in row["detail"]:
                break
            time.sleep(0.02)
        self.assertEqual(row["detail"], "Nobody can send it yet · still looking")
        self.assertEqual(scans, [])
        behaviour["zed"], shares["zed"] = "good", files("zed")
        self.wait("done")
        self.assertEqual({f for p, f in asked if p == "zed"}, set(files("zed")))

    def test_missing_songs_come_later(self):
        shares["ann"] = files("ann")
        behaviour["bob"] = "refuses"
        # Bob refuses the third song, which Ann doesn't have at all.
        self.get({"ann": "good"})
        self.wait("done")
        with relay.jobs_lock:
            job = relay.jobs[0]
            job["songs"][2].update(state="failed", username="bob", filename=files("bob")[2], bytes=0)
            job.update(state="partial", ended=time.time(), sources=[{"username": "bob", "files": files_of("bob")}])
        del shares["ann"]
        scans.clear()
        relay._save_jobs()
        relay.load_jobs()
        row = self.wait("partial")
        self.assertEqual((row["detail"], row["looking"]), ("2 of 3 songs · still looking for the rest", True))
        call("/slsk/job", {"action": "clear"})  # stays: it isn't finished
        behaviour["zed"], shares["zed"] = "good", files("zed") + ["zed\\Other Band\\First Light\\03 - Song Gamma.mp3"]
        self.assertEqual(self.wait("done")["done"], 3)
        self.assertEqual([f for p, f in asked if p == "zed"], [files("zed")[2]])
        self.assertEqual(len(scans), 1)

    def test_gives_up_in_the_end_then_retry(self):
        before, relay.LOOK_FOR = relay.LOOK_FOR, 0.6
        try:
            self.get({"ann": "refuses"})
            row = self.wait("failed")
        finally:
            relay.LOOK_FOR = before
        behaviour["ann"] = "good"
        call("/slsk/job", {"id": row["id"], "action": "retry"})
        self.wait("done")

    def test_waits_when_there_is_nobody_else(self):
        self.get({"ann": "silent"})
        time.sleep(0.6)
        self.assertEqual(self.wait("waiting")["detail"], "Waiting for their turn to send")
        self.assertEqual(len(asked), 3)

    def test_cancel(self):
        self.get({"ann": "slow"})
        row = self.wait("downloading")
        self.assertEqual(row["detail"], "0 of 3 songs · 6.0 MB/s")
        call("/slsk/job", {"id": row["id"], "action": "cancel"})
        time.sleep(0.2)
        self.assertEqual(call("/slsk/downloads")["downloads"], [])
        self.assertTrue(all(t["state"] == "Completed, Cancelled" for t in transfers.values()))

    def test_twice_is_one_and_others_cannot_see_it(self):
        result = self.get({"ann": "slow"})
        call("/slsk/download", result)
        self.assertEqual(len(call("/slsk/downloads")["downloads"]), 1)
        self.assertEqual(call("/slsk/downloads", account="stranger")["downloads"], [])

    def test_old_finished_files_are_not_shown_or_mistaken(self):
        name = files("ann")[0]
        transfers["old"] = {"id": "old", "username": "ann", "filename": name, "size": 1000, "looks": 9,
                            "state": "Completed, Succeeded", "bytesTransferred": 1000, "requestedAt": "0"}
        self.assertEqual(call("/slsk/downloads")["downloads"], [])
        self.get({"ann": "slow"})
        time.sleep(0.2)
        self.assertEqual(self.wait("downloading")["done"], 0)

    def test_old_apps_send_only_files(self):
        behaviour["ann"] = "good"
        call("/slsk/download", {"username": "ann", "files": [{"filename": f, "size": 1000} for f in files("ann")]})
        self.assertEqual(self.wait("done")["title"], "First Light")

    def test_clear_and_restart(self):
        self.get({"ann": "good"})
        self.wait("done")
        time.sleep(0.1)
        relay.jobs.clear()
        relay.load_jobs()
        self.assertEqual(len(relay.jobs), 1)
        self.assertNotIn("token", open(relay.JOBS_FILE).read())
        call("/slsk/job", {"id": "", "action": "clear"})
        self.assertEqual(call("/slsk/downloads")["downloads"], [])

    def test_same_search_is_answered_from_memory(self):
        shares["ann"] = files("ann")
        before = hits["search"]
        for _ in range(3):
            call("/slsk/search?q=example+band+first+light&kind=album")
        self.assertEqual(hits["search"] - before, 1)

    def knows(self, *titles):
        """The music database knows the album with these songs."""
        album = {"id": "1", "title": "First Light", "artist": "Example Band", "cover": "https://x/art.jpg", "songs": [
            {"title": t, "track": n, "disc": 1, "length": 200} for n, t in enumerate(titles, 1)]}
        old = relay._find_album
        relay._find_album = lambda *args: {**album, "exact": True}
        self.addCleanup(setattr, relay, "_find_album", old)

    def test_missing_songs_are_known_and_found(self):
        self.knows("Song Alpha", "Song Beta", "Song Gamma", "Don't Go", "桜のダンス")
        self.get({"ann": "good"})
        row = self.wait("partial")
        self.assertEqual((row["done"], row["total"], row["looking"]), (3, 5, True))
        shares["bob"] = ["bob\\Example Band - First Light\\Example Band - First Light - 04 - Dont Go.mp3",
                         "bob\\Example Band - First Light\\05 桜のダンス.mp3", "bob\\Example Band - First Light\\05 透明少女.mp3"]
        row = self.wait("done")
        self.assertEqual((row["done"], row["total"]), (5, 5))
        self.assertEqual(sum(who == "bob" for who, _ in asked), 2)
        about = relay.album_for("bob", shares["bob"][1])
        self.assertEqual((about["track"], about["title"], len(about["have"])), (5, "First Light", 4))

    def test_complete_album_stays_as_it_is(self):
        self.knows("Song Alpha", "Song Beta", "Song Gamma (Remastered)")
        self.get({"ann": "good"})
        self.assertEqual(self.wait("done")["total"], 3)


class Editions(unittest.TestCase):
    def test_extra_songs_mean_the_deluxe(self):
        names = ["Alpha", "Beta", "Gamma", "Delta", "Extra One", "Extra Two"]
        song = lambda at, name: {"title": name, "track": at, "disc": 1, "length": 100 + 20 * at}
        albums = {"deezer:1": {"id": "deezer:1", "title": "Farewell", "artist": "The Band", "cover": "",
                               "songs": [song(i + 1, n) for i, n in enumerate(names[:4])]},
                  "deezer:2": {"id": "deezer:2", "title": "Farewell (Deluxe)", "artist": "The Band", "cover": "",
                               "songs": [song(i + 1, n) for i, n in enumerate(names)]}}
        for name, new in (("_deezer_albums", lambda *a, **k: [
                {"collectionName": a["title"], "collectionId": a["id"]} for a in albums.values()]),
                          ("_album_songs", lambda album_id, country="us": dict(albums[album_id])), ("_save_jobs", lambda: None)):
            self.addCleanup(setattr, relay, name, getattr(relay, name))
            setattr(relay, name, new)
        row = lambda i, n: {"filename": f"flac\\THE BAND - Album - 2023 - Farewell\\010{i + 1} - {n}.flac", "state": "failed",
                            "length": 0, "name": ""}
        whole = [row(i, n) for i, n in enumerate(names)]
        self.assertEqual(relay._find_album("The Band", "Farewell", whole)["id"], "deezer:2")
        self.assertEqual(relay._find_album("The Band", "Farewell", whole[:4])["id"], "deezer:1")
        # Taken for the normal album before: it becomes the deluxe, under its real name.
        job = {"id": "x", "account": "1", "kind": "album", "artist": "THE BAND", "title": "THE BAND - Album - 2023 - Farewell",
               "cover": "", "state": "active", "album_id": "deezer:1", "songs": whole}
        relay._plan(job)
        self.assertEqual((job["album_id"], job["title"], len(job["songs"])), ("deezer:2", "Farewell (Deluxe)", 6))
        self.assertEqual([s["track"] for s in job["songs"]], [1, 2, 3, 4, 5, 6])


class Care(unittest.TestCase):
    def test_split_albums_become_one(self):
        album = lambda key, title, count, artist="9": {"ratingKey": key, "title": title, "leafCount": count, "parentRatingKey": artist}
        folders = {"1": "/m/a", "2": "/m/a", "3": "/m/other", "4": "/m/a", "5": "/m/b", "6": "/m/f", "7": "/m/f"}
        puts = []

        def plex(token, path, method="GET", **_):
            if method == "PUT":
                return puts.append(path)
            if path.endswith("/children"):
                key = path.split("/")[3]
                return {"Metadata": [{"Media": [{"Part": [{"file": folders[key] + "/1.mp3"}]}]}]}
            if path == "/library/sections":
                return {"Directory": [{"key": "4", "type": "artist"}]}
            return {"Metadata": [album("1", "Sex", 2), album("2", "Sex", 9), album("3", "Sex", 9), album("4", "SEX", 1),
                                 album("5", "Other", 1), album("6", "Fun", 16), album("7", "Fun (Deluxe)", 7)]}

        old, relay._plex = relay._plex, plex
        self.addCleanup(setattr, relay, "_plex", old)
        self.assertEqual(relay._merge_split_albums("t"), 2)
        self.assertEqual(puts, ["/library/metadata/2/merge?ids=1,4", "/library/metadata/6/merge?ids=7",
                                "/library/metadata/6/refresh?force=1"])

    def test_a_grown_album_gets_the_new_order(self):
        songs = [{"filename": f"x\\{name}.flac", "track": track} for name, track in (("01 - A", 1), ("02 - C", 3), ("02 - B", 2))]
        job = {"id": "n", "state": "done", "album_id": "deezer:2", "title": "Fun (Deluxe)", "songs": songs}
        listed = [{"ratingKey": str(i), "parentRatingKey": "6", "parentTitle": "Fun (Deluxe)", "index": index,
                   "Media": [{"Part": [{"file": f"/m/f/{name}.mp3"}]}]}
                  for i, (name, index) in enumerate((("01 - A", 1), ("02 - C", 2), ("02 - B", 2)))]
        puts = []

        def plex(token, path, method="GET", **_):
            if method == "PUT":
                return puts.append(path)
            return {"Directory": [{"key": "4", "type": "artist"}]} if path == "/library/sections" else {"Metadata": listed}

        old = relay._plex, relay.jobs, relay._save_jobs
        relay._plex, relay.jobs, relay._save_jobs = plex, [job], lambda: None
        self.addCleanup(lambda: (setattr(relay, "_plex", old[0]), setattr(relay, "jobs", old[1]), setattr(relay, "_save_jobs", old[2])))
        relay._number_songs("t")
        relay._number_songs("t")
        self.assertEqual(puts, ["/library/sections/4/all?type=10&id=1&index.value=3"])

    def test_songs_still_arriving_are_joined_once(self):
        asked = []
        old, relay._merge_now = relay._merge_now, asked.append
        self.addCleanup(setattr, relay, "_merge_now", old)
        relay._join_soon(None, 0)
        for _ in range(5):  # five songs at once need one look
            relay._join_soon("t", 0.05)
        time.sleep(0.3)
        self.assertEqual(asked, ["t"])
        relay._join_soon("t", 0.01)  # and the next song another
        time.sleep(0.2)
        self.assertEqual(asked, ["t", "t"])

    def test_names_in_files(self):
        for name, title in (("03 - Song.mp3", "Song"), ("Band - Album - 03 - Song.mp3", "Song"), ("0103 - Song.flac", "Song"),
                            ("Band_Album_03_Song.mp3", "Song"), ("1-03 Song.mp3", "Song"), ("1979.mp3", "1979"),
                            ("Song - Live.mp3", "Song - Live")):
            self.assertEqual(relay._clean_title(name), title, name)

    def test_extra_copies_of_a_song_are_left_out(self):
        files = [{"filename": "A\\B\\" + name, "length": length} for name, length in (
            ("05 - Song.flac", 245), ("05 - Song (1).flac", 245), ("06 - Two (2).flac", 100),
            ("07 - Live.flac", 200), ("07 - Live (1).flac", 320), ("08 - X.flac", 9), ("08 - X - Copy.flac", 9))]
        files.append({"filename": "A\\C\\07 - Live (1).flac", "length": 200})
        kept = [f["filename"][4:] for f in relay._clean_files(files)]
        self.assertEqual(kept, ["05 - Song.flac", "06 - Two (2).flac", "07 - Live.flac", "07 - Live (1).flac",
                                "08 - X.flac", "07 - Live (1).flac"])

    def test_picture_sizes(self):
        png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" + (640).to_bytes(4, "big") + (480).to_bytes(4, "big")
        jpg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xc0\0\x11\x08" + (500).to_bytes(2, "big") + (700).to_bytes(2, "big") + b"\0" * 9
        self.assertEqual(relay._picture_size(png), (640, 480))
        self.assertEqual(relay._picture_size(jpg), (700, 500))
        self.assertEqual(relay._picture_size(b"nothing"), (0, 0))


if __name__ == "__main__":
    unittest.main()
