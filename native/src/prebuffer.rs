//! Decodes a song on its own thread, about a second and a half ahead of what's
//! playing, so the audio device's callback only copies finished samples.
//!
//! Without this, decoding, disk reads and waits on the network download all
//! happened inside the audio callback. Whenever that took longer than the
//! device's few-millisecond deadline (another program busy on the same core, a
//! slow read), the device ran dry and the song popped or stuttered, even with
//! plenty of CPU left overall.

use rodio::{Source, source::SeekError};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
    time::Duration,
};

/// Each chunk holds this much audio...
const CHUNKS_PER_SECOND: usize = 50;
/// ...and this many chunks can wait decoded: 1.5 seconds.
const QUEUE: usize = 75;
/// How quickly sound fades back in after the decoder fell behind (or a seek).
const RAMP: f32 = 0.005;

struct Chunk {
    generation: u64,
    channels: u16,
    rate: u32,
    /// Empty marks the end of the song.
    samples: Vec<f32>,
}

#[derive(Default)]
struct Control {
    /// A seek for the decoding thread: the new generation and where to go.
    seek: Mutex<Option<(u64, Duration)>>,
    /// The player is gone; the decoding thread should stop.
    dropped: AtomicBool,
}

pub struct Prebuffer {
    chunks: Receiver<Chunk>,
    control: Arc<Control>,
    /// Chunks from before the latest seek are thrown away.
    generation: u64,
    current: Vec<f32>,
    position: usize,
    channels: u16,
    rate: u32,
    total: Option<Duration>,
    ramp: f32,
    finished: bool,
}

impl Prebuffer {
    pub fn new<S: Source + Send + 'static>(source: S) -> Self {
        let channels = source.channels().max(1);
        let rate = source.sample_rate().max(1);
        let total = source.total_duration();
        let (sender, chunks) = mpsc::sync_channel(QUEUE);
        let control = Arc::new(Control::default());
        let worker = control.clone();
        thread::Builder::new()
            .name("sonic-decode".into())
            .spawn(move || decode(source, &sender, &worker))
            .expect("starting the decoding thread");
        let mut buffer = Self {
            chunks,
            control,
            generation: 0,
            current: Vec::new(),
            position: 0,
            channels,
            rate,
            total,
            ramp: 1.0,
            finished: false,
        };
        // Usually ready in a moment; never wait long (this may be the UI thread).
        match buffer.chunks.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => buffer.load(chunk),
            Err(_) => buffer.silence(),
        }
        buffer
    }

    fn load(&mut self, chunk: Chunk) {
        if chunk.samples.is_empty() {
            self.finished = true;
            self.current.clear();
        } else {
            self.channels = chunk.channels;
            self.rate = chunk.rate;
            self.current = chunk.samples;
        }
        self.position = 0;
    }

    /// One frame of silence, for when the decoder hasn't caught up yet.
    fn silence(&mut self) {
        self.current.clear();
        self.current.resize(usize::from(self.channels), 0.0);
        self.position = 0;
        self.ramp = 0.0;
    }

    /// Moves on to the next chunk, never waiting: the audio device can't.
    fn refill(&mut self) {
        loop {
            match self.chunks.try_recv() {
                Ok(chunk) if chunk.generation != self.generation => {}
                Ok(chunk) => return self.load(chunk),
                Err(TryRecvError::Empty) => return self.silence(),
                Err(TryRecvError::Disconnected) => {
                    self.finished = true;
                    self.current.clear();
                    self.position = 0;
                    return;
                }
            }
        }
    }
}

impl Iterator for Prebuffer {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.finished {
            return None;
        }
        let mut sample = *self.current.get(self.position)?;
        self.position += 1;
        if self.ramp < 1.0 {
            sample *= self.ramp;
            if self.position.is_multiple_of(usize::from(self.channels)) {
                self.ramp = (self.ramp + RAMP).min(1.0);
            }
        }
        if self.position >= self.current.len() {
            self.refill();
        }
        Some(sample)
    }
}

impl Source for Prebuffer {
    fn current_span_len(&self) -> Option<usize> {
        Some(self.current.len() - self.position)
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        self.total
    }
    /// Hands the seek to the decoding thread and returns at once; playback is
    /// silent until the new position is decoded, then fades in.
    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.generation += 1;
        *self.control.seek.lock().unwrap() = Some((self.generation, position));
        self.finished = false;
        self.refill();
        Ok(())
    }
}

impl Drop for Prebuffer {
    fn drop(&mut self) {
        self.control.dropped.store(true, Ordering::Relaxed);
    }
}

fn decode<S: Source>(mut source: S, sender: &SyncSender<Chunk>, control: &Control) {
    raise_priority();
    let mut generation = 0;
    let mut ended = false;
    loop {
        if control.dropped.load(Ordering::Relaxed) {
            return;
        }
        if let Some((next, position)) = control.seek.lock().unwrap().take() {
            generation = next;
            ended = false;
            let _ = source.try_seek(position);
        }
        if ended {
            // Stay around in case of a seek back from the end.
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        let channels = source.channels().max(1);
        let rate = source.sample_rate().max(1);
        let frames = (rate as usize / CHUNKS_PER_SECOND).max(1);
        let mut wanted = frames * usize::from(channels);
        // Stop at a span boundary, where the format may change.
        if let Some(span) = source.current_span_len()
            && span > 0
        {
            wanted = wanted.min(span);
        }
        let mut samples = Vec::with_capacity(wanted);
        samples.extend(source.by_ref().take(wanted));
        if samples.is_empty() {
            ended = true;
        }
        let chunk = Chunk { generation, channels, rate, samples };
        if sender.send(chunk).is_err() {
            return;
        }
    }
}

/// Decoding gets ahead of other programs, so a busy computer doesn't starve it.
fn raise_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    /// Reads everything, skipping the silent frames from before decoding caught up.
    fn drain(buffer: &mut Prebuffer) -> Vec<f32> {
        let mut out = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while let Some(sample) = buffer.next() {
            if buffer.ramp >= 1.0 || sample != 0.0 {
                out.push(sample);
            }
            assert!(std::time::Instant::now() < deadline);
        }
        out
    }

    #[test]
    fn plays_every_sample_in_order() {
        let signal: Vec<f32> = (1..=10_000).map(|i| i as f32 / 10_000.0).collect();
        let mut buffer = Prebuffer::new(SamplesBuffer::new(2, 48_000, signal.clone()));
        // Reading far faster than real time could catch the decoder behind (and
        // fade back in); give it a head start, as the audio device's pace would.
        thread::sleep(Duration::from_millis(200));
        assert_eq!(buffer.channels(), 2);
        assert_eq!(buffer.sample_rate(), 48_000);
        assert_eq!(drain(&mut buffer), signal);
    }

    #[test]
    fn spans_are_whole_frames() {
        let mut buffer = Prebuffer::new(SamplesBuffer::new(2, 48_000, vec![0.5; 9_600]));
        // Every chunk (decoded or silent) starts on a frame and holds whole frames.
        while buffer.next().is_some() {
            if buffer.position == 0 {
                assert_eq!(buffer.current_span_len().unwrap() % 2, 0);
            }
        }
    }

    #[test]
    fn seeking_plays_from_the_new_position() {
        // One second of mono at 1 kHz: sample n has value n.
        let signal: Vec<f32> = (0..1_000).map(|i| i as f32).collect();
        let mut buffer = Prebuffer::new(SamplesBuffer::new(1, 1_000, signal));
        buffer.try_seek(Duration::from_millis(500)).unwrap();
        thread::sleep(Duration::from_millis(200));
        let rest: Vec<f32> = drain(&mut buffer).into_iter().filter(|s| *s != 0.0).collect();
        // Fades in from the new position, then plays straight through to the end.
        assert!(rest.first().is_some_and(|first| *first >= 500.0 * RAMP));
        assert_eq!(*rest.last().unwrap(), 999.0);
        assert!(rest.len() > 400 && rest.len() <= 500);
    }
}
