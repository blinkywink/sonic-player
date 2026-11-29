//! Listen along ("jam"): apps signed in to the same Plex account share one queue
//! and play state through a tiny relay (relay/relay.py, on the Plex server's
//! machine). Each app streams the music from Plex itself; only the queue, the
//! current song, play/pause and the position travel through the relay.

use crate::plex::Entry;
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// The shared playback: what everyone in the jam plays.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Playback {
    pub queue: Vec<Entry>,
    pub current: usize,
    pub playing: bool,
    /// Seconds into the current song when the state was set...
    pub position: f32,
    /// ...and when that was (relay clock, ms), so everyone can work out "now".
    #[serde(default)]
    pub position_at: u64,
    /// Which app set it.
    #[serde(default)]
    pub by: String,
}

impl Playback {
    /// Song keys, to tell whether the queue changed.
    pub fn keys(&self) -> Vec<String> {
        self.queue.iter().map(|track| track.rating_key.clone()).collect()
    }
}

#[derive(Clone, Deserialize)]
pub struct Member {
    pub client: String,
    pub name: String,
    /// A small JPEG, base64.
    #[serde(default)]
    pub avatar: String,
}

#[derive(Clone, Deserialize)]
pub struct Snapshot {
    /// Changes when the relay restarts (its versions then start over).
    #[serde(default)]
    pub epoch: String,
    pub version: u64,
    pub server_now: u64,
    pub state: Option<Playback>,
    #[serde(default)]
    pub members: Vec<Member>,
}

impl Snapshot {
    /// Where the shared song is right now, in seconds, given when this snapshot
    /// arrived.
    pub fn position_now(&self, received: Instant) -> f32 {
        let Some(state) = &self.state else { return 0.0 };
        if !state.playing {
            return state.position;
        }
        let since_set = self.server_now.saturating_sub(state.position_at) as f32 / 1000.0;
        state.position + since_set + received.elapsed().as_secs_f32()
    }
}

pub enum Message {
    /// The jam changed (or this is the first look at it).
    Snapshot(Snapshot, Instant),
    /// Connection news for the jam bar ("" when all is well).
    Status(String),
}

/// What's waiting to go to the relay. Only the newest of each kind matters, so a
/// burst of changes sends just the last one, in order, from a single thread.
#[derive(Default)]
struct Outbox {
    leave: bool,
    member: bool,
    state: Option<Playback>,
}

impl Outbox {
    fn is_empty(&self) -> bool {
        !self.leave && !self.member && self.state.is_none()
    }
}

struct Inner {
    http: reqwest::blocking::Client,
    candidates: Vec<String>,
    base: Mutex<Option<String>>,
    token: String,
    client: String,
    me: Mutex<(String, String)>,
    joined: AtomicBool,
    stopped: AtomicBool,
    /// The newest snapshot delivered: (relay epoch, version).
    seen: Mutex<(String, u64)>,
    version: AtomicU64,
    outbox: Mutex<Outbox>,
    outbox_ready: Condvar,
    /// A status message is showing, to clear once things work again.
    status_shown: AtomicBool,
    send: Box<dyn Fn(Message) + Send + Sync>,
}

/// A connection to the jam. Watching starts right away (so the app can show who's
/// listening); `join` makes you part of it.
#[derive(Clone)]
pub struct Jam(Arc<Inner>);

impl Jam {
    /// `candidates` are relay addresses to try, best first (e.g. the Plex machine
    /// on the home network, then a public address).
    pub fn start(
        candidates: Vec<String>,
        token: String,
        client: String,
        name: String,
        avatar: String,
        send: impl Fn(Message) + Send + Sync + 'static,
    ) -> Self {
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(40))
            .build()
            .unwrap_or_default();
        let jam = Self(Arc::new(Inner {
            http,
            candidates,
            base: Mutex::new(None),
            token,
            client,
            me: Mutex::new((name, avatar)),
            joined: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            seen: Mutex::new((String::new(), 0)),
            version: AtomicU64::new(0),
            outbox: Mutex::new(Outbox::default()),
            outbox_ready: Condvar::new(),
            status_shown: AtomicBool::new(false),
            send: Box::new(send),
        }));
        let watcher = jam.clone();
        thread::spawn(move || watcher.watch());
        let sender = jam.clone();
        thread::spawn(move || sender.send_loop());
        jam
    }

    /// Back from the background or after the network changed: check in and get
    /// the current jam right away instead of waiting on a stale connection.
    pub fn refresh(&self) {
        if self.joined() {
            self.check_in_later();
        }
        let jam = self.clone();
        thread::spawn(move || {
            let Some(base) = jam.base() else { return };
            if let Ok(snapshot) = jam.get_state(&base, 0, Duration::from_secs(10)) {
                jam.status("");
                // Delivered even if nothing changed, so the app can catch up, but
                // never if something newer arrived meanwhile (it would undo it).
                let older = jam.0.seen.lock().is_ok_and(|seen| {
                    !snapshot.epoch.is_empty() && snapshot.epoch == seen.0 && snapshot.version < seen.1
                });
                jam.remember(&snapshot);
                if !older && !jam.0.stopped.load(Ordering::Relaxed) {
                    (jam.0.send)(Message::Snapshot(snapshot, Instant::now()));
                }
            }
        });
    }

    /// Queues a check-in, if still joined. Checked under the outbox lock, so a
    /// check-in racing with Leave can't sign you back in.
    fn check_in_later(&self) {
        self.queue(|outbox| {
            if self.joined() {
                outbox.member = true;
            }
        });
    }

    fn queue(&self, change: impl FnOnce(&mut Outbox)) {
        if let Ok(mut outbox) = self.0.outbox.lock() {
            change(&mut outbox);
        }
        self.0.outbox_ready.notify_all();
    }

    /// Sends what's in the outbox, oldest kind first; anything that fails stays
    /// (unless something newer replaced it) and is retried.
    fn send_loop(&self) {
        loop {
            let work = {
                let Ok(mut outbox) = self.0.outbox.lock() else { return };
                while outbox.is_empty() {
                    if self.0.stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    outbox = match self.0.outbox_ready.wait_timeout(outbox, Duration::from_secs(1)) {
                        Ok((outbox, _)) => outbox,
                        Err(_) => return,
                    };
                }
                std::mem::take(&mut *outbox)
            };
            let stopping = self.0.stopped.load(Ordering::Relaxed);
            let leave_ok = !work.leave || self.post("/jam/leave", &serde_json::json!({ "client": self.0.client }));
            let member_ok = !work.member || {
                let (name, avatar) = self.0.me.lock().map(|me| me.clone()).unwrap_or_default();
                self.post(
                    "/jam/member",
                    &serde_json::json!({ "client": self.0.client, "name": name, "avatar": avatar }),
                )
            };
            let state_ok = match &work.state {
                Some(state) if self.joined() => {
                    self.post("/jam/state", &serde_json::json!({ "client": self.0.client, "state": state }))
                }
                _ => true,
            };
            if stopping || (leave_ok && member_ok && state_ok) {
                continue;
            }
            // Put back what failed, unless something newer is already waiting,
            // and try again in a couple of seconds (sooner for a new change).
            if let Ok(mut outbox) = self.0.outbox.lock() {
                outbox.leave |= !leave_ok && !outbox.member;
                outbox.member |= !member_ok && !outbox.leave && self.joined();
                if !state_ok && outbox.state.is_none() {
                    outbox.state = work.state;
                }
                let _ = self.0.outbox_ready.wait_timeout(outbox, Duration::from_secs(2));
            }
        }
    }

    /// Leaves right now, waiting (briefly) for the relay: for quitting the app,
    /// when there's no time for the background sender.
    pub fn leave_now(&self) {
        self.0.joined.store(false, Ordering::Relaxed);
        self.queue(|outbox| *outbox = Outbox::default());
        let Some(base) = self.0.base.lock().ok().and_then(|base| base.clone()) else { return };
        let _ = self
            .0
            .http
            .post(format!("{base}/jam/leave"))
            .header("X-Plex-Token", &self.0.token)
            .timeout(Duration::from_millis(800))
            .json(&serde_json::json!({ "client": self.0.client }))
            .send();
    }

    pub fn joined(&self) -> bool {
        self.0.joined.load(Ordering::Relaxed)
    }

    pub fn client(&self) -> &str {
        &self.0.client
    }

    pub fn join(&self) {
        self.0.joined.store(true, Ordering::Relaxed);
        self.queue(|outbox| {
            outbox.leave = false;
            outbox.member = true;
        });
    }

    pub fn leave(&self) {
        self.0.joined.store(false, Ordering::Relaxed);
        self.queue(|outbox| {
            outbox.member = false;
            outbox.state = None;
            outbox.leave = true;
        });
    }

    /// Your name or picture changed.
    pub fn set_me(&self, name: String, avatar: String) {
        if let Ok(mut me) = self.0.me.lock() {
            *me = (name, avatar);
        }
        if self.joined() {
            self.check_in_later();
        }
    }

    /// Shares your playback with the jam.
    pub fn push(&self, playback: Playback) {
        if !self.joined() {
            return;
        }
        self.queue(|outbox| outbox.state = Some(playback));
    }

    /// Stops watching (leaving first, if joined). Nothing more is delivered.
    pub fn stop(&self) {
        if self.joined() {
            self.leave();
        }
        self.0.stopped.store(true, Ordering::Relaxed);
        self.0.outbox_ready.notify_all();
    }

    /// Shows connection news, or clears it ("") if any is showing.
    fn status(&self, text: &str) {
        if self.0.stopped.load(Ordering::Relaxed) {
            return;
        }
        if text.is_empty() {
            if self.0.status_shown.swap(false, Ordering::AcqRel) {
                (self.0.send)(Message::Status(String::new()));
            }
        } else {
            self.0.status_shown.store(true, Ordering::Release);
            (self.0.send)(Message::Status(text.to_owned()));
        }
    }

    fn post(&self, path: &str, body: &serde_json::Value) -> bool {
        let Some(base) = self.base() else { return false };
        let result = self
            .0
            .http
            .post(format!("{base}{path}"))
            .header("X-Plex-Token", &self.0.token)
            .timeout(Duration::from_secs(10))
            .json(body)
            .send();
        let result = match result {
            Ok(response) if response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE => {
                self.status("The queue is too big to share with the jam.");
                // Retrying won't help.
                return true;
            }
            Ok(response) => response.error_for_status().and_then(|response| response.json::<Snapshot>()),
            Err(error) => Err(error),
        };
        match result {
            Ok(snapshot) => {
                self.status("");
                self.deliver(snapshot);
                true
            }
            Err(_) => {
                self.status("Can't reach the jam server right now.");
                false
            }
        }
    }

    fn get_state(&self, base: &str, since: u64, timeout: Duration) -> reqwest::Result<Snapshot> {
        self.0
            .http
            .get(format!("{base}/jam/state"))
            .query(&[("since", since.to_string()), ("client", self.0.client.clone())])
            .header("X-Plex-Token", &self.0.token)
            .timeout(timeout)
            .send()
            .and_then(|response| response.error_for_status())
            .and_then(|response| response.json::<Snapshot>())
    }

    /// Records a snapshot as seen; returns whether it's newer than what was seen.
    fn remember(&self, snapshot: &Snapshot) -> bool {
        let Ok(mut seen) = self.0.seen.lock() else { return false };
        // A restarted relay (new epoch) starts its versions over. Older relays
        // send no epoch; then any different version counts, as before.
        let newer = if snapshot.epoch.is_empty() {
            snapshot.version != seen.1
        } else {
            snapshot.epoch != seen.0 || snapshot.version > seen.1
        };
        if newer {
            *seen = (snapshot.epoch.clone(), snapshot.version);
            self.0.version.store(snapshot.version, Ordering::Release);
        }
        newer
    }

    fn deliver(&self, snapshot: Snapshot) {
        // An older answer arriving late (a slow poll after your own change) is
        // ignored, so it can't undo something newer.
        if self.remember(&snapshot) && !self.0.stopped.load(Ordering::Relaxed) {
            (self.0.send)(Message::Snapshot(snapshot, Instant::now()));
        }
    }

    /// The relay address that answers, found by trying the candidates in order.
    fn base(&self) -> Option<String> {
        if let Some(base) = self.0.base.lock().ok().and_then(|base| base.clone()) {
            return Some(base);
        }
        let found = self.0.candidates.iter().find(|candidate| {
            self.0
                .http
                .get(format!("{candidate}/jam/ping"))
                .timeout(Duration::from_secs(3))
                .send()
                .is_ok_and(|response| response.status().is_success())
        })?;
        if let Ok(mut base) = self.0.base.lock() {
            *base = Some(found.clone());
        }
        Some(found.clone())
    }

    /// Long-polls the jam, delivering each change; checks in every 20 seconds
    /// while joined; finds the relay again after the network changes.
    fn watch(&self) {
        let mut last_check_in = Instant::now() - Duration::from_secs(60);
        let mut failures = 0u32;
        while !self.0.stopped.load(Ordering::Relaxed) {
            if self.joined() && last_check_in.elapsed() > Duration::from_secs(20) {
                last_check_in = Instant::now();
                self.check_in_later();
            }
            let Some(base) = self.base() else {
                failures += 1;
                self.status("No jam server found. Check the jam server address in Settings.");
                thread::sleep(Duration::from_secs(10));
                continue;
            };
            let since = self.0.version.load(Ordering::Acquire);
            // The relay answers within 25 s; a little longer covers slow networks.
            match self.get_state(&base, since, Duration::from_secs(35)) {
                Ok(snapshot) => {
                    failures = 0;
                    self.status("");
                    self.deliver(snapshot);
                }
                Err(_) => {
                    failures += 1;
                    if failures >= 2 {
                        // Maybe the network changed: look for the relay again.
                        if let Ok(mut base) = self.0.base.lock() {
                            *base = None;
                        }
                        self.status("Reconnecting to the jam…");
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
    }
}

/// The address inside a `*.plex.direct` name: `192-168-1-5.abc123.plex.direct`
/// is 192.168.1.5 (IPv4 only).
fn plex_direct_ip(host: &str) -> Option<String> {
    let label = host.strip_suffix(".plex.direct")?.split('.').next()?;
    let ip: std::net::Ipv4Addr = label.replace('-', ".").parse().ok()?;
    Some(ip.to_string())
}

/// A home-network or loopback IPv4 address.
fn private_host(ip: &str) -> bool {
    ip.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|ip| ip.is_private() || ip.is_loopback() || ip.is_link_local())
}

/// Relay addresses to try: the Plex machine directly (fast on the home network),
/// then the address from Settings (works from anywhere).
pub fn candidates(plex_server: Option<url::Url>, configured: &str) -> Vec<String> {
    let mut list = Vec::new();
    if let Some(host) = plex_server.as_ref().and_then(|url| url.host_str().map(str::to_owned)) {
        // Plex's secure names hide the machine's address; use it when it's on the
        // home network (a public one would send the token over plain http).
        match plex_direct_ip(&host) {
            Some(ip) if private_host(&ip) => list.push(format!("http://{ip}:8790")),
            Some(_) => {}
            None if !host.ends_with(".plex.direct") => list.push(format!("http://{host}:8790")),
            None => {}
        }
    }
    let configured = configured.trim().trim_end_matches('/');
    if !configured.is_empty() {
        list.push(if configured.contains("://") { configured.to_owned() } else { format!("https://{configured}") });
    }
    list
}

/// A random id for this install of the app.
pub fn new_client_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Turns a picture into a small square JPEG (96 px) for the jam, base64.
pub fn avatar_from_image(bytes: &[u8]) -> Option<String> {
    let image = image::load_from_memory(bytes).ok()?;
    let small = image.resize_to_fill(96, 96, image::imageops::FilterType::Triangle).into_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 82)
        .encode_image(&small)
        .ok()?;
    Some(base64_encode(&jpeg))
}

/// A member's picture as pixels, if they set one.
pub fn avatar_pixels(avatar: &str) -> Option<image::RgbaImage> {
    let bytes = base64_decode(avatar)?;
    Some(image::load_from_memory(&bytes).ok()?.into_rgba8())
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in text.bytes().filter(|b| !b.is_ascii_whitespace() && *b != b'=') {
        let value = ALPHABET.iter().position(|&c| c == byte)? as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips() {
        for data in [&b""[..], b"a", b"ab", b"abc", b"hello jam!", &[0, 255, 128, 7]] {
            assert_eq!(base64_decode(&base64_encode(data)).as_deref(), Some(data));
        }
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn the_shared_position_moves_while_playing() {
        let snapshot = Snapshot {
            epoch: String::new(),
            version: 2,
            server_now: 10_000,
            state: Some(Playback { playing: true, position: 30.0, position_at: 8_000, ..Default::default() }),
            members: Vec::new(),
        };
        let at = snapshot.position_now(Instant::now());
        assert!((at - 32.0).abs() < 0.2, "{at}");
    }

    #[test]
    fn plex_direct_names_give_the_home_address() {
        let server = url::Url::parse("https://192-168-1-5.abc123.plex.direct:32400").unwrap();
        assert_eq!(candidates(Some(server), ""), ["http://192.168.1.5:8790"]);
        // A public address isn't sent the token over plain http.
        let public = url::Url::parse("https://8-8-8-8.abc.plex.direct:32400").unwrap();
        assert_eq!(candidates(Some(public), "jam.example.com"), ["https://jam.example.com"]);
    }

    fn jam() -> Jam {
        Jam::start(Vec::new(), String::new(), "me".into(), String::new(), String::new(), |_| {})
    }

    fn snapshot(epoch: &str, version: u64) -> Snapshot {
        Snapshot { epoch: epoch.into(), version, server_now: 0, state: None, members: Vec::new() }
    }

    #[test]
    fn late_older_answers_are_ignored_but_a_restarted_relay_is_not() {
        let jam = jam();
        assert!(jam.remember(&snapshot("a", 10)));
        assert!(!jam.remember(&snapshot("a", 9)));
        assert!(!jam.remember(&snapshot("a", 10)));
        assert!(jam.remember(&snapshot("b", 2)));
        jam.stop();
    }

    /// Two apps in one jam through a real relay. Run the relay in test mode
    /// (`JAM_TEST=1 python relay/relay.py`), then
    /// `JAM_RELAY=http://127.0.0.1:8790 cargo test -- --ignored two_apps`.
    #[test]
    #[ignore]
    fn two_apps_share_a_jam_through_the_relay() {
        use std::sync::mpsc;
        let Ok(relay) = std::env::var("JAM_RELAY") else { return };
        let account = format!("test-{}", new_client_id());
        let connect = |name: &str| {
            let (tx, rx) = mpsc::channel();
            let jam = Jam::start(
                vec![relay.clone()],
                account.clone(),
                new_client_id(),
                name.into(),
                String::new(),
                move |message| {
                    let _ = tx.send(message);
                },
            );
            (jam, rx)
        };
        // Waits for a snapshot that passes `check`, skipping others.
        let wait = |rx: &mpsc::Receiver<Message>, check: &dyn Fn(&Snapshot) -> bool| -> Snapshot {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left).expect("no snapshot in time") {
                    Message::Snapshot(snapshot, _) if check(&snapshot) => return snapshot,
                    _ => {}
                }
            }
        };
        let (a, a_rx) = connect("A");
        let (b, b_rx) = connect("B");
        a.join();
        b.join();
        wait(&a_rx, &|s| s.members.len() == 2);
        let song = |key: &str| Entry { rating_key: key.into(), ..Entry::default() };
        a.push(Playback {
            queue: vec![song("1"), song("2")],
            current: 1,
            playing: true,
            position: 12.0,
            ..Default::default()
        });
        let seen = wait(&b_rx, &|s| s.state.as_ref().is_some_and(|state| state.current == 1));
        assert!(seen.position_now(Instant::now()) >= 12.0);
        let state = seen.state.unwrap();
        assert_eq!(state.keys(), ["1", "2"]);
        assert_eq!(state.by, a.client());
        // A quick burst sends only the newest.
        for current in [0, 1, 0] {
            b.push(Playback { queue: vec![song("1"), song("2")], current, ..Default::default() });
        }
        wait(&a_rx, &|s| s.state.as_ref().is_some_and(|state| state.current == 0 && state.by == b.client()));
        b.leave();
        wait(&a_rx, &|s| s.members.len() == 1);
        a.stop();
        b.stop();
    }

    #[test]
    fn leaving_cancels_a_pending_join_and_the_other_way_round() {
        let jam = jam();
        jam.join();
        jam.leave();
        {
            let outbox = jam.0.outbox.lock().unwrap();
            // The sender thread may already have taken it; if not, it's a leave.
            assert!(!outbox.member);
        }
        jam.stop();
    }
}
