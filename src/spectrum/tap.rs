//! Copies the samples librespot plays into a bounded buffer, so a spectrum view can analyse
//! them later without touching playback.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use librespot_playback::audio_backend::{Sink, SinkResult};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use parking_lot::Mutex;

/// Samples the tap holds: 2.5 s of interleaved stereo at 44100 Hz.
pub const TAP_CAPACITY: usize = 220_500;
/// Interleaved samples played per second: stereo at 44100 Hz.
const SAMPLES_PER_SEC: u64 = 88_200;
/// How far a paced stamp may run ahead of its write time: above the 93 to 125 ms bursts
/// in which ALSA and PipeWire take audio, so their pacing survives. Depending on clock
/// drift the lead walks between 0 and 150 ms of offset, so drift is bounded at 150 ms and
/// cannot accumulate. With a backend buffer over 150 ms the bars lead the sound by between
/// the buffer and the buffer minus 150 ms, which `spectrum_delay_ms` compensates. Known
/// limitation: a backend burst over about 300 ms (none is known in librespot db65eb1)
/// would leave ticks with nothing due, so they feed zeros (AUDIO_GAP).
const MAX_LEAD: Duration = Duration::from_millis(150);

#[derive(Default)]
struct Buffer {
    chunks: VecDeque<(Instant, Vec<f64>)>,
    samples: usize,
}

impl Buffer {
    fn clear(&mut self) {
        self.chunks.clear();
        self.samples = 0;
    }
}

/// How long `samples` interleaved stereo samples play.
fn play_time(samples: usize) -> Duration {
    Duration::from_nanos(samples as u64 * 1_000_000_000 / SAMPLES_PER_SEC)
}

/// A bounded buffer of played samples, filled from the audio thread while active.
pub struct SpectrumTap {
    active: AtomicBool,
    buffer: Mutex<Buffer>,
    /// The time pacing counts from.
    epoch: Instant,
    /// When the last chunk pushed ends at the playback rate, as nanoseconds after `epoch`
    /// plus one; 0 before the first chunk. Kept outside the buffer, so a chunk skipped while
    /// the buffer is busy still moves it on.
    played_until: AtomicU64,
    /// Tests set this to switch the tap off inside the next push, just before it locks.
    #[cfg(test)]
    off_before_lock: AtomicBool,
}

impl SpectrumTap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(false),
            buffer: Mutex::new(Buffer::default()),
            epoch: Instant::now(),
            played_until: AtomicU64::new(0),
            #[cfg(test)]
            off_before_lock: AtomicBool::new(false),
        })
    }

    /// Turn the capture on or off. Off also clears the buffer. Going on after being off
    /// forgets the pacing, which a push that raced the deactivation may have set after the
    /// reset; calling it while already on changes nothing.
    pub fn set_active(&self, on: bool) {
        let was_on = self.active.swap(on, Ordering::Relaxed);
        if !on {
            let mut buffer = self.buffer.lock();
            buffer.clear();
            self.played_until.store(0, Ordering::Relaxed);
        } else if !was_on {
            self.played_until.store(0, Ordering::Relaxed);
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// The stamp of a chunk of `len` samples written at `at`, moving the pacing on past it.
    fn pace(&self, at: Instant, len: usize) -> Instant {
        let at = match self.played_until.load(Ordering::Relaxed) {
            0 => at,
            n => (self.epoch + Duration::from_nanos(n - 1)).clamp(at, at + MAX_LEAD),
        };
        let end = (at + play_time(len)).saturating_duration_since(self.epoch);
        let end = u64::try_from(end.as_nanos()).unwrap_or(u64::MAX - 1);
        self.played_until.store(end + 1, Ordering::Relaxed);
        at
    }

    /// Store `samples` as written at `at`. Audio backends write in bursts, so a chunk is
    /// stamped no earlier than the end of the one before it, which releases the audio at the
    /// rate it plays, but never more than [MAX_LEAD] after `at`. Does nothing unless active,
    /// and skips the chunk when the buffer is busy, though its play time still counts: the
    /// audio thread never waits. The oldest samples go first when the buffer is full.
    pub fn push(&self, samples: &[f64], at: Instant) {
        if !self.is_active() || samples.is_empty() {
            return;
        }
        #[cfg(test)]
        if self.off_before_lock.swap(false, Ordering::Relaxed) {
            self.set_active(false);
        }
        let at = self.pace(at, samples.len());
        let Some(mut buffer) = self.buffer.try_lock() else {
            return;
        };
        // A deactivation that raced the check above must not leave samples behind.
        if !self.is_active() {
            return;
        }
        let kept = if samples.len() > TAP_CAPACITY {
            &samples[samples.len() - TAP_CAPACITY..]
        } else {
            samples
        };
        buffer.chunks.push_back((at, kept.to_vec()));
        buffer.samples += kept.len();
        while buffer.samples > TAP_CAPACITY {
            let over = buffer.samples - TAP_CAPACITY;
            let Some((_, front)) = buffer.chunks.front_mut() else {
                break;
            };
            if front.len() <= over {
                let len = front.len();
                buffer.chunks.pop_front();
                buffer.samples -= len;
            } else {
                front.drain(..over);
                buffer.samples -= over;
            }
        }
    }

    /// The interleaved samples held right now, for tests.
    #[cfg(test)]
    pub(crate) fn buffered(&self) -> usize {
        self.buffer.lock().samples
    }

    /// Remove and return, in order, every chunk written at or before `due`.
    pub fn take_due(&self, due: Instant) -> Vec<f64> {
        let mut buffer = self.buffer.lock();
        let mut out = Vec::new();
        while buffer.chunks.front().is_some_and(|(at, _)| *at <= due) {
            if let Some((_, chunk)) = buffer.chunks.pop_front() {
                buffer.samples -= chunk.len();
                out.extend(chunk);
            }
        }
        out
    }
}

/// A sink that copies played samples into a [SpectrumTap] and forwards every packet.
pub struct TapSink {
    inner: Box<dyn Sink>,
    tap: Arc<SpectrumTap>,
}

impl TapSink {
    pub fn new(inner: Box<dyn Sink>, tap: Arc<SpectrumTap>) -> Self {
        Self { inner, tap }
    }
}

impl Sink for TapSink {
    fn start(&mut self) -> SinkResult<()> {
        self.inner.start()
    }

    fn stop(&mut self) -> SinkResult<()> {
        self.inner.stop()
    }

    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        if let AudioPacket::Samples(samples) = &packet
            && self.tap.is_active()
        {
            self.tap.push(samples, Instant::now());
        }
        self.inner.write(packet, converter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn inactive_tap_keeps_nothing() {
        let tap = SpectrumTap::new();
        tap.push(&[0.5, -0.5], Instant::now());
        assert!(tap.take_due(Instant::now()).is_empty());
    }

    #[test]
    fn take_due_returns_only_chunks_old_enough() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        tap.push(&[1.0, 2.0], t0);
        tap.push(&[3.0, 4.0], t0 + Duration::from_millis(100));
        assert_eq!(tap.take_due(t0 + Duration::from_millis(50)), vec![1.0, 2.0]);
        assert_eq!(
            tap.take_due(t0 + Duration::from_millis(100)),
            vec![3.0, 4.0]
        );
    }

    #[test]
    fn chunks_written_together_are_released_at_the_playback_rate() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        // 4410 interleaved samples are 50 ms of stereo at 44100 Hz.
        tap.push(&[1.0; 4410], t0);
        tap.push(&[2.0; 4410], t0);
        assert_eq!(tap.take_due(t0), vec![1.0; 4410]);
        assert!(tap.take_due(t0 + Duration::from_millis(49)).is_empty());
        assert_eq!(
            tap.take_due(t0 + Duration::from_millis(50)),
            vec![2.0; 4410]
        );
    }

    #[test]
    fn a_125_ms_burst_keeps_its_exact_pacing() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        // Five 25 ms chunks (2205 interleaved samples each) written at one instant.
        for i in 0..5 {
            tap.push(&[f64::from(i); 2205], t0);
        }
        for i in 0..5u64 {
            let due = t0 + Duration::from_millis(25 * i);
            if i > 0 {
                assert!(
                    tap.take_due(due - Duration::from_millis(1)).is_empty(),
                    "chunk {i} came early"
                );
            }
            assert_eq!(tap.take_due(due), vec![i as f64; 2205], "chunk {i}");
        }
    }

    #[test]
    fn paced_stamps_run_at_most_150_ms_ahead() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        // Ten 50 ms chunks written at one instant: paced offsets 0, 50, ... 450 ms.
        for i in 0..10 {
            tap.push(&[f64::from(i); 4410], t0);
        }
        assert_eq!(tap.take_due(t0), vec![0.0; 4410]);
        assert_eq!(
            tap.take_due(t0 + Duration::from_millis(50)),
            vec![1.0; 4410]
        );
        assert_eq!(
            tap.take_due(t0 + Duration::from_millis(100)),
            vec![2.0; 4410]
        );
        // Nothing past the 150 ms cap is due before 150 ms.
        assert!(tap.take_due(t0 + Duration::from_millis(149)).is_empty());
        // Chunk 3 is paced to 150 ms and chunks 4 to 9 are capped to it.
        let got = tap.take_due(t0 + Duration::from_millis(150));
        assert_eq!(got.len(), 7 * 4410);
        assert_eq!(got[0], 3.0);
        assert_eq!(got[6 * 4410], 9.0);
    }

    #[test]
    fn a_chunk_skipped_while_busy_still_advances_the_pacing() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        tap.push(&[1.0; 4410], t0);
        {
            // The feed thread holds the buffer, so this chunk is skipped.
            let _busy = tap.buffer.lock();
            tap.push(&[2.0; 4410], t0);
        }
        tap.push(&[3.0; 4410], t0);
        assert_eq!(tap.take_due(t0), vec![1.0; 4410]);
        // The third chunk plays after the skipped one, 100 ms in.
        assert!(tap.take_due(t0 + Duration::from_millis(99)).is_empty());
        assert_eq!(
            tap.take_due(t0 + Duration::from_millis(100)),
            vec![3.0; 4410]
        );
    }

    #[test]
    fn pacing_restarts_after_a_gap_or_a_clear() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        tap.push(&[1.0; 4410], t0);
        // A chunk written after the previous one ran out keeps its own time.
        let t1 = t0 + Duration::from_millis(80);
        tap.push(&[2.0; 4410], t1);
        assert_eq!(tap.take_due(t0), vec![1.0; 4410]);
        assert_eq!(tap.take_due(t1), vec![2.0; 4410]);
        // Switching the tap off forgets the pacing.
        tap.push(&[3.0; 4410], t1);
        tap.set_active(false);
        tap.set_active(true);
        tap.push(&[4.0; 2], t1);
        assert_eq!(tap.take_due(t1), vec![4.0; 2]);
    }

    #[test]
    fn full_tap_drops_the_oldest() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        tap.push(&vec![1.0; TAP_CAPACITY], t0);
        tap.push(&[2.0, 2.0], t0);
        // The second chunk is stamped after the first, but MAX_LEAD caps its lead at 150 ms
        // past the write time; by 3 s both are due.
        let got = tap.take_due(t0 + Duration::from_secs(3));
        assert_eq!(got.len(), TAP_CAPACITY);
        assert_eq!(got[0], 1.0);
        assert_eq!(&got[got.len() - 2..], &[2.0, 2.0]);
    }

    #[test]
    fn a_chunk_larger_than_the_tap_keeps_its_newest_samples() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        let chunk: Vec<f64> = (0..TAP_CAPACITY + 10).map(|i| i as f64).collect();
        tap.push(&chunk, t0);
        assert_eq!(tap.take_due(t0), chunk[10..]);
    }

    #[test]
    fn a_deactivation_racing_a_push_leaves_nothing_behind() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        // The tap is switched off after push saw it on, before push takes the buffer.
        tap.off_before_lock.store(true, Ordering::Relaxed);
        tap.push(&[1.0, 1.0], Instant::now());
        assert!(!tap.is_active());
        assert!(tap.take_due(Instant::now()).is_empty());
    }

    #[test]
    fn reactivating_after_a_racing_push_stamps_at_the_write_time() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        // The push passes its active check, the tap goes off, then the push paces itself.
        tap.off_before_lock.store(true, Ordering::Relaxed);
        tap.push(&[1.0; 4410], t0);
        // Off to on: this reactivates the tap and resets the pacing.
        tap.set_active(true);
        tap.push(&[2.0; 4410], t0);
        // Calling set_active(true) again while on must not reset the pacing.
        tap.set_active(true);
        tap.push(&[3.0; 4410], t0);
        assert_eq!(tap.take_due(t0), vec![2.0; 4410]);
        assert!(tap.take_due(t0 + Duration::from_millis(49)).is_empty());
        assert_eq!(
            tap.take_due(t0 + Duration::from_millis(50)),
            vec![3.0; 4410]
        );
    }

    #[test]
    fn deactivating_clears_the_buffer() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        tap.push(&[1.0, 1.0], Instant::now());
        tap.set_active(false);
        tap.set_active(true);
        assert!(tap.take_due(Instant::now()).is_empty());
    }

    struct FakeSink(Arc<Mutex<Vec<AudioPacket>>>);

    impl Sink for FakeSink {
        fn write(&mut self, packet: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            self.0.lock().push(packet);
            Ok(())
        }
    }

    #[test]
    fn tap_sink_forwards_every_packet_and_copies_samples_when_active() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tap = SpectrumTap::new();
        let mut sink = TapSink::new(Box::new(FakeSink(seen.clone())), tap.clone());
        let mut converter = Converter::new(None);

        sink.write(AudioPacket::Samples(vec![0.1, 0.2]), &mut converter)
            .unwrap();
        assert!(tap.take_due(Instant::now()).is_empty());

        tap.set_active(true);
        sink.write(AudioPacket::Samples(vec![0.1, 0.2]), &mut converter)
            .unwrap();
        sink.write(AudioPacket::Raw(vec![1, 2]), &mut converter)
            .unwrap();

        let got = seen.lock();
        assert_eq!(got.len(), 3);
        assert!(matches!(&got[0], AudioPacket::Samples(s) if *s == [0.1, 0.2]));
        assert!(matches!(&got[1], AudioPacket::Samples(s) if *s == [0.1, 0.2]));
        assert!(matches!(&got[2], AudioPacket::Raw(r) if *r == [1, 2]));
        assert_eq!(tap.take_due(Instant::now()), vec![0.1, 0.2]);
    }
}
