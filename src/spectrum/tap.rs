//! Copies the samples librespot plays into a bounded buffer, so a spectrum view can analyse
//! them later without touching playback.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use librespot_playback::audio_backend::{Sink, SinkResult};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use parking_lot::Mutex;

/// Samples the tap holds: 2.5 s of interleaved stereo at 44100 Hz.
pub const TAP_CAPACITY: usize = 220_500;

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

/// A bounded buffer of played samples, filled from the audio thread while active.
pub struct SpectrumTap {
    active: AtomicBool,
    buffer: Mutex<Buffer>,
}

impl SpectrumTap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(false),
            buffer: Mutex::new(Buffer::default()),
        })
    }

    /// Turn the capture on or off. Off also clears the buffer.
    pub fn set_active(&self, on: bool) {
        self.active.store(on, Ordering::Relaxed);
        if !on {
            self.buffer.lock().clear();
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Store `samples` as written at `at`. Does nothing unless active, and skips the chunk
    /// when the buffer is busy: the audio thread never waits. The oldest samples go first
    /// when the buffer is full.
    pub fn push(&self, samples: &[f64], at: Instant) {
        if !self.is_active() || samples.is_empty() {
            return;
        }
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
    fn full_tap_drops_the_oldest() {
        let tap = SpectrumTap::new();
        tap.set_active(true);
        let t0 = Instant::now();
        tap.push(&vec![1.0; TAP_CAPACITY], t0);
        tap.push(&[2.0, 2.0], t0);
        let got = tap.take_due(t0);
        assert!(got.len() <= TAP_CAPACITY);
        assert_eq!(&got[got.len() - 2..], &[2.0, 2.0]);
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
