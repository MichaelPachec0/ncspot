//! Turns tapped audio into spectrum bars and decides when the view needs a redraw.

use std::num::{NonZeroU32, NonZeroUsize};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cavacore::{Cava, CavaBuilder, Channels, SampleRate};
use parking_lot::{Condvar, Mutex, RwLock};

use crate::events::EventManager;
use crate::spectrum::SpectrumTap;
use crate::spotify::{PlayerEvent, Spotify};

/// Most interleaved samples handed to cavacore in one call: its input buffer size.
const MAX_CHUNK: usize = 16_384;
/// Most bars per channel cavacore can make at 44100 Hz.
const MAX_PER_CHANNEL: usize = 513;
/// Longest time without a redraw request while playing.
const KEEP_ALIVE: Duration = Duration::from_millis(250);
/// Without a draw for this long the view is hidden or idle and the feed may park.
const PARK_AFTER: Duration = Duration::from_millis(500);
/// A bar change larger than this asks for a redraw.
const BAR_EPSILON: f32 = 1.0 / 1000.0;

/// Silence fed in place of an empty input: one tick of stereo zeros, taken from the front of
/// this slice (room for the longest accepted tick, 100 ms). cavacore treats an empty slice as
/// a skipped frame and keeps analysing its old buffer, so the bars would not fall.
static SILENCE: [f64; 2 * 4410] = [0.0; 2 * 4410];
/// While playing, ticks without audio for longer than this feed silence.
const AUDIO_GAP: Duration = Duration::from_millis(150);
/// librespot plays samples in -1..=1; cavacore expects the 16-bit range.
const INPUT_SCALE: f64 = 32_768.0;

const SAMPLE_RATE: u32 = 44_100;
const NOISE_REDUCTION: f64 = 0.77;
const LOW_HZ: u32 = 50;
const HIGH_HZ: u32 = 10_000;

/// Interleaved stereo samples in one `tick`, at most the length of [SILENCE].
fn silence_len(tick: Duration) -> usize {
    let frames = tick.as_micros() * u128::from(SAMPLE_RATE) / 1_000_000;
    (2 * frames as usize).clamp(2, SILENCE.len())
}

fn build_cava(per_channel: usize) -> Cava {
    let hz = |v| NonZeroU32::new(v).expect("non-zero frequency");
    CavaBuilder::default()
        .bars_per_channel(NonZeroUsize::new(per_channel).expect("at least one bar"))
        .sample_rate(SampleRate::new(SAMPLE_RATE).expect("sample rate in range"))
        .audio_channels(Channels::Stereo)
        .enable_autosens(true)
        .noise_reduction(NOISE_REDUCTION)
        .frequency_range(hz(LOW_HZ)..hz(HIGH_HZ))
        .build()
        .expect("fixed cavacore settings are valid")
}

/// cavacore with stereo input, giving mirrored display bars: the left channel reversed on
/// the left half, the right channel on the right half, so the lows meet in the centre.
pub struct Analyzer {
    cava: Cava,
    per_channel: usize,
    out: Box<[f64]>,
    /// Scaled copy of the current input piece.
    scaled: Vec<f64>,
    warned: bool,
    /// Interleaved zeros fed for one silent tick.
    silence: usize,
    /// Interleaved samples the last analysis fed to cavacore, for tests.
    #[cfg(test)]
    last_fed: usize,
    /// Tests set this to make the next analysis panic.
    #[cfg(test)]
    fail_next: bool,
}

impl Analyzer {
    /// An analyzer for `per_channel` bars per channel, clamped to 1..=MAX_PER_CHANNEL, fed
    /// once per `tick`.
    pub fn new(per_channel: usize, tick: Duration) -> Self {
        let per_channel = per_channel.clamp(1, MAX_PER_CHANNEL);
        let cava = build_cava(per_channel);
        let out = cava.make_output();
        Self {
            cava,
            per_channel,
            out,
            scaled: Vec::new(),
            warned: false,
            silence: silence_len(tick),
            #[cfg(test)]
            last_fed: 0,
            #[cfg(test)]
            fail_next: false,
        }
    }

    pub fn per_channel(&self) -> usize {
        self.per_channel
    }

    /// The loudest bar of the last tick before the clamp to 0..=1.
    #[cfg(test)]
    fn raw_max(&self) -> f64 {
        self.out.iter().copied().fold(0.0, f64::max)
    }

    /// Analyse interleaved L,R samples at 44100 Hz and return `2 * per_channel` display
    /// bars in 0..=1. An empty slice counts as one tick of silence.
    pub fn feed(&mut self, samples: &[f64]) -> Vec<f32> {
        // Whole frames only, so the channels stay in step inside cavacore.
        let usable = &samples[..samples.len() & !1];
        if usable.is_empty() {
            self.analyse(&SILENCE[..self.silence])
        } else {
            self.analyse(usable)
        }
    }

    /// Run a tick with no new audio: cavacore analyses its buffer again and the bars keep
    /// their motion, as C cava does when a frame has no input.
    pub fn hold(&mut self) -> Vec<f32> {
        self.analyse(&[])
    }

    /// Feed `input` to cavacore, an empty slice as one call without new samples.
    fn analyse(&mut self, input: &[f64]) -> Vec<f32> {
        #[cfg(test)]
        {
            self.last_fed = input.len();
        }
        let cava = &mut self.cava;
        let out = &mut self.out;
        let scaled = &mut self.scaled;
        #[cfg(test)]
        let fail = std::mem::take(&mut self.fail_next);
        let ran = catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            if fail {
                panic!("a panic forced by a test");
            }
            if input.is_empty() {
                cava.execute(&[], out);
            }
            for piece in input.chunks(MAX_CHUNK) {
                scaled.clear();
                // A non-finite sample would stick in cavacore's memory for good, and a huge
                // one would crush its sensitivity for minutes: keep to the 16-bit range.
                scaled.extend(piece.iter().map(|v| {
                    if v.is_finite() {
                        (v * INPUT_SCALE).clamp(-INPUT_SCALE, INPUT_SCALE)
                    } else {
                        0.0
                    }
                }));
                cava.execute(scaled, out);
            }
        }));
        if ran.is_err() {
            if !self.warned {
                log::warn!("the spectrum analyzer panicked; starting it again");
                self.warned = true;
            }
            self.cava = build_cava(self.per_channel);
            self.out = self.cava.make_output();
            return vec![0.0; 2 * self.per_channel];
        }
        // cavacore gives the left channel in its first half, the right in its second.
        let (left, right) = self.out.split_at(self.per_channel);
        left.iter()
            .rev()
            .chain(right)
            .map(|v| v.clamp(0.0, 1.0) as f32)
            .collect()
    }
}

/// What the view reports about its draws: shared with the UI thread, so it holds only cheap
/// state. Every method takes the time from its caller.
pub(crate) struct Draws {
    /// Bars per channel the last draw asked for.
    wanted: usize,
    /// Set by a draw, taken by a trigger.
    drawn: bool,
    /// The last draw; `None` before the first, which counts as long ago.
    last_drawn: Option<Instant>,
}

impl Draws {
    /// Never drawn; the first draw sets the bar count.
    pub(crate) fn new() -> Self {
        Self {
            wanted: 1,
            drawn: false,
            last_drawn: None,
        }
    }

    /// The view drew `display_bars` columns of bars at `at`.
    pub(crate) fn drawn(&mut self, display_bars: usize, at: Instant) {
        self.drawn = true;
        self.last_drawn = Some(at);
        self.wanted = (display_bars / 2).clamp(1, MAX_PER_CHANNEL);
    }

    /// Whether the feed may stop ticking: never drawn, or no draw for `PARK_AFTER`.
    pub(crate) fn should_park(&self, at: Instant) -> bool {
        self.last_drawn
            .is_none_or(|drawn| at.saturating_duration_since(drawn) >= PARK_AFTER)
    }

    /// Bars per channel the view wants.
    pub(crate) fn wanted(&self) -> usize {
        self.wanted
    }
}

/// The clock-free part of the spectrum feed, owned by its thread: the analyzer, the bars and
/// the redraw rules. Every method takes the time from its caller.
pub(crate) struct SpectrumCore {
    analyzer: Analyzer,
    tick: Duration,
    /// A park asked for a fresh analyzer on the next tick.
    reset: bool,
    bars: Vec<f32>,
    /// The bars at the last trigger.
    triggered: Vec<f32>,
    /// The last tick that brought samples.
    last_audio: Option<Instant>,
    last_trigger: Option<Instant>,
}

impl SpectrumCore {
    /// A core whose analyzer is fed once per `tick`.
    pub(crate) fn new(tick: Duration) -> Self {
        let analyzer = Analyzer::new(1, tick);
        let bars = vec![0.0; 2 * analyzer.per_channel()];
        Self {
            analyzer,
            tick,
            reset: false,
            bars,
            triggered: Vec::new(),
            last_audio: None,
            last_trigger: None,
        }
    }

    /// Show flat bars and drop the analyzer state before the next tick. Cheap: the new
    /// analyzer is built by [Self::analyse].
    pub(crate) fn park(&mut self) {
        self.reset = true;
        self.bars = vec![0.0; 2 * self.analyzer.per_channel()];
    }

    /// Feed `samples` for `wanted` bars per channel. The heavy part of a tick.
    pub(crate) fn analyse(&mut self, playing: bool, samples: &[f64], at: Instant, wanted: usize) {
        if self.reset || wanted != self.analyzer.per_channel() {
            self.analyzer = Analyzer::new(wanted, self.tick);
            self.reset = false;
        }
        if !samples.is_empty() {
            self.last_audio = Some(at);
        }
        // While playing, a tick with nothing due sits between two bursts of the audio
        // backend: hold, so no silence is spliced into the music. Silence only while paused or
        // once the audio stopped coming.
        let flowing = self
            .last_audio
            .is_some_and(|last| at.saturating_duration_since(last) <= AUDIO_GAP);
        self.bars = if samples.is_empty() && playing && flowing {
            self.analyzer.hold()
        } else {
            self.analyzer.feed(samples)
        };
    }

    /// Whether the view should redraw after [Self::analyse]; a redraw takes the drawn flag.
    pub(crate) fn decide(&mut self, playing: bool, draws: &mut Draws, at: Instant) -> bool {
        let moved = self.bars.len() != self.triggered.len()
            || self
                .bars
                .iter()
                .zip(&self.triggered)
                .any(|(a, b)| (a - b).abs() > BAR_EPSILON);
        let keep_alive = playing
            && self
                .last_trigger
                .is_none_or(|last| at.saturating_duration_since(last) >= KEEP_ALIVE);
        let trigger = draws.drawn && (moved || keep_alive);
        if trigger {
            draws.drawn = false;
            self.last_trigger = Some(at);
            self.triggered.clone_from(&self.bars);
        }
        trigger
    }

    pub(crate) fn bars(&self) -> Vec<f32> {
        self.bars.clone()
    }
}

/// The state the UI thread touches; the feed thread never analyses while holding it.
struct Shared {
    draws: Draws,
    closed: bool,
}

struct Inner {
    shared: Mutex<Shared>,
    wake: Condvar,
    published: RwLock<Vec<f32>>,
    /// Calls of [SpectrumFeed::note_drawn], for tests.
    #[cfg(test)]
    draws_noted: std::sync::atomic::AtomicUsize,
    /// Times the feed thread parked and went to wait for a draw, for tests.
    #[cfg(test)]
    idled: std::sync::atomic::AtomicUsize,
}

/// The spectrum feed: a thread that takes the tapped audio once it is `delay` old, turns it
/// into bars every `tick` and asks for a redraw only while the view keeps drawing. Without
/// draws it parks and switches the tap off, so a hidden view costs nothing.
pub struct SpectrumFeed {
    inner: Arc<Inner>,
}

impl Drop for SpectrumFeed {
    fn drop(&mut self) {
        self.inner.shared.lock().closed = true;
        self.inner.wake.notify_all();
    }
}

impl SpectrumFeed {
    pub fn new(
        tap: Arc<SpectrumTap>,
        spotify: Spotify,
        events: EventManager,
        delay: Duration,
        tick: Duration,
    ) -> Arc<Self> {
        let playing = move || matches!(spotify.get_current_status(), PlayerEvent::Playing(_));
        Self::spawn(
            tap,
            Box::new(playing),
            delay,
            tick,
            Box::new(move || events.trigger()),
        )
    }

    fn spawn(
        tap: Arc<SpectrumTap>,
        playing: Box<dyn Fn() -> bool + Send>,
        delay: Duration,
        tick: Duration,
        trigger: Box<dyn Fn() + Send>,
    ) -> Arc<Self> {
        let inner = Arc::new(Inner {
            shared: Mutex::new(Shared {
                draws: Draws::new(),
                closed: false,
            }),
            wake: Condvar::new(),
            // Flat bars for the one bar per channel a new core starts with.
            published: RwLock::new(vec![0.0; 2]),
            #[cfg(test)]
            draws_noted: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            idled: std::sync::atomic::AtomicUsize::new(0),
        });
        let feed = Arc::new(Self {
            inner: inner.clone(),
        });
        let spawned = std::thread::Builder::new()
            .name("spectrum-feed".into())
            .spawn(move || run(&inner, &tap, &*playing, delay, tick, &*trigger));
        if let Err(e) = spawned {
            log::error!("could not start the spectrum feed thread: {e}");
        }
        feed
    }

    /// The view drew `display_bars` columns of bars.
    pub fn note_drawn(&self, display_bars: usize) {
        #[cfg(test)]
        self.inner
            .draws_noted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner
            .shared
            .lock()
            .draws
            .drawn(display_bars, Instant::now());
        self.inner.wake.notify_all();
    }

    /// How many draws the view has reported so far.
    #[cfg(test)]
    pub(crate) fn draws_noted(&self) -> usize {
        self.inner
            .draws_noted
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many times the feed thread has parked to wait for a draw.
    #[cfg(test)]
    pub(crate) fn idled(&self) -> usize {
        self.inner.idled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The latest bars, left half then right half, each 0..=1.
    pub fn bars(&self) -> Vec<f32> {
        self.inner.published.read().clone()
    }
}

fn run(
    inner: &Inner,
    tap: &SpectrumTap,
    playing: &dyn Fn() -> bool,
    delay: Duration,
    tick: Duration,
    trigger: &dyn Fn(),
) {
    let mut core = SpectrumCore::new(tick);
    // Whether the park work (tap off, flat bars) was done since the last draw.
    let mut parked = false;
    loop {
        let wanted = {
            let mut shared = inner.shared.lock();
            loop {
                if shared.closed {
                    tap.set_active(false);
                    return;
                }
                if !shared.draws.should_park(Instant::now()) {
                    break;
                }
                if !parked {
                    tap.set_active(false);
                    core.park();
                    *inner.published.write() = core.bars();
                    parked = true;
                }
                #[cfg(test)]
                inner
                    .idled
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                inner.wake.wait(&mut shared);
            }
            shared.draws.wanted()
        };
        parked = false;
        tap.set_active(true);
        let at = Instant::now();
        let samples = tap.take_due(at.checked_sub(delay).unwrap_or(at));
        let is_playing = playing();
        // The analysis runs without the shared lock, so a draw never waits for it.
        core.analyse(is_playing, &samples, at, wanted);
        *inner.published.write() = core.bars();
        let redraw = core.decide(is_playing, &mut inner.shared.lock().draws, at);
        if redraw {
            trigger();
        }
        std::thread::sleep(tick);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// An analyzer fed once per 33 ms tick.
    fn analyzer(per_channel: usize) -> Analyzer {
        Analyzer::new(per_channel, ms(33))
    }

    #[test]
    fn silence_lasts_one_tick() {
        for (tick, frames) in [(16, 705), (33, 1455), (100, 4410)] {
            let mut a = Analyzer::new(8, ms(tick));
            a.feed(&tone(true, true, 1470));
            a.feed(&[]);
            assert_eq!(a.last_fed, 2 * frames, "{tick} ms");
        }
    }

    /// Pins the absolute input scale. cavacore expects 16-bit sample values, so a full-scale
    /// +-1.0 square must reach it as +-32768. Autosens and the output clamp hide a wrong
    /// scale from every relative test, so this records the raw (pre-clamp) loudest bar of
    /// the first tick from a fresh analyzer. A narrower input clamp (x0.5) or a different scale
    /// changes the recorded value; a wider one (x2) leaves it unchanged and is caught only by
    /// the 4x comparison.
    #[test]
    fn full_scale_square_has_the_recorded_first_tick_output() {
        let square: Vec<f64> = (0..1470)
            .flat_map(|frame| {
                let v = if (frame / 50) % 2 == 0 { 1.0 } else { -1.0 };
                [v, v]
            })
            .collect();
        let mut a = Analyzer::new(8, ms(33));
        a.feed(&square);
        let raw = a.raw_max();
        assert!((raw - 0.122_600_551_762_352_23).abs() < 1e-9, "{raw:?}");
        // Four times full scale must be cut back to full scale, not passed on at 4x.
        let loud: Vec<f64> = square.iter().map(|v| v * 4.0).collect();
        let mut b = Analyzer::new(8, ms(33));
        b.feed(&loud);
        let loud_raw = b.raw_max();
        assert!((loud_raw - raw).abs() < 1e-9, "{loud_raw:?} {raw:?}");
    }

    /// The core and the draw state, ticked as the feed thread ticks them.
    struct Ticker {
        core: SpectrumCore,
        draws: Draws,
    }

    impl Ticker {
        fn new() -> Self {
            Self {
                core: SpectrumCore::new(ms(33)),
                draws: Draws::new(),
            }
        }

        fn drawn(&mut self, display_bars: usize, at: Instant) {
            self.draws.drawn(display_bars, at);
        }

        fn tick(&mut self, playing: bool, samples: &[f64], at: Instant) -> bool {
            self.core.analyse(playing, samples, at, self.draws.wanted());
            self.core.decide(playing, &mut self.draws, at)
        }

        fn bars(&self) -> Vec<f32> {
            self.core.bars()
        }
    }

    /// `frames` of a sine at `freq` Hz, interleaved L,R at 44100 Hz, on the chosen channels.
    fn sine(freq: f64, amp: f64, left: bool, right: bool, frames: usize) -> Vec<f64> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = amp * (2.0 * std::f64::consts::PI * freq * i as f64 / 44_100.0).sin();
            out.push(if left { v } else { 0.0 });
            out.push(if right { v } else { 0.0 });
        }
        out
    }

    /// A 1 kHz sine at 0.5 amplitude, interleaved L,R at 44100 Hz.
    fn tone(left: bool, right: bool, frames: usize) -> Vec<f64> {
        sine(1000.0, 0.5, left, right, frames)
    }

    fn max(s: &[f32]) -> f32 {
        s.iter().cloned().fold(0.0, f32::max)
    }

    #[test]
    fn left_tone_lights_the_left_half() {
        let mut a = analyzer(8);
        let mut bars = Vec::new();
        for _ in 0..30 {
            bars = a.feed(&tone(true, false, 1470));
        }
        assert_eq!(bars.len(), 16);
        let (l, r) = bars.split_at(8);
        assert!(max(l) > 0.1 && max(l) > 4.0 * max(r), "{bars:?}");
    }

    #[test]
    fn lows_meet_in_the_centre() {
        let mut a = analyzer(8);
        let mut bars = Vec::new();
        for _ in 0..30 {
            bars = a.feed(&sine(60.0, 0.5, true, true, 1470));
        }
        let (l, r) = bars.split_at(8);
        assert_eq!(l[7], max(l), "{bars:?}");
        assert_eq!(r[0], max(r), "{bars:?}");
        assert!(l[7] > 0.0 && r[0] > 0.0, "{bars:?}");
    }

    #[test]
    fn lows_sit_nearer_the_centre_than_highs() {
        // Distance from the centre of the loudest bar in each half.
        let peaks = |freq: f64| {
            let mut a = analyzer(16);
            let mut bars = Vec::new();
            for _ in 0..30 {
                bars = a.feed(&sine(freq, 0.5, true, true, 1470));
            }
            let (l, r) = bars.split_at(16);
            let at = |s: &[f32]| s.iter().position(|b| *b == max(s)).unwrap();
            (15 - at(l), at(r))
        };
        let (low_l, low_r) = peaks(60.0);
        let (high_l, high_r) = peaks(2000.0);
        assert!(low_l < high_l, "left: 60 Hz at {low_l}, 2 kHz at {high_l}");
        assert!(low_r < high_r, "right: 60 Hz at {low_r}, 2 kHz at {high_r}");
    }

    #[test]
    fn a_tone_leaves_no_skirt_below_its_peak() {
        let mut a = analyzer(16);
        let mut bars = Vec::new();
        // One continuous sine fed in ticks, so no chunk edge breaks its phase.
        for piece in tone(true, true, 30 * 1470).chunks(2 * 1470) {
            bars = a.feed(piece);
        }
        let (l, r) = bars.split_at(16);
        for (name, half) in [
            ("left", l.iter().rev().copied().collect::<Vec<_>>()),
            ("right", r.to_vec()),
        ] {
            let peak = half.iter().position(|b| *b == max(&half)).unwrap();
            assert!(peak >= 2, "{name}: peak at {peak}: {bars:?}");
            for (i, b) in half[..peak - 1].iter().enumerate() {
                assert!(
                    *b < 0.02,
                    "{name}: band {i} at {b}, peak at {peak}: {bars:?}"
                );
            }
        }
    }

    #[test]
    fn bars_are_clamped() {
        let mut a = analyzer(8);
        let square: Vec<f64> = sine(440.0, 1.0, true, true, 1470)
            .into_iter()
            .map(|v| if v >= 0.0 { 1.0 } else { -1.0 })
            .collect();
        for _ in 0..30 {
            let bars = a.feed(&square);
            assert!(bars.iter().all(|b| (0.0..=1.0).contains(b)), "{bars:?}");
        }
    }

    #[test]
    fn a_panic_shows_flat_bars_then_recovers() {
        let mut a = analyzer(8);
        for _ in 0..30 {
            a.feed(&tone(true, true, 1470));
        }
        a.fail_next = true;
        assert_eq!(a.feed(&tone(true, true, 1470)), vec![0.0; 16]);
        let mut bars = Vec::new();
        for _ in 0..30 {
            bars = a.feed(&tone(true, true, 1470));
        }
        assert_eq!(bars.len(), 16);
        assert!(max(&bars) > 0.1, "{bars:?}");
    }

    #[test]
    fn a_non_finite_sample_counts_as_zero() {
        // Output of a tone with `bad` put in a left and a right sample, after a warm-up.
        let with = |bad: f64| {
            let mut a = analyzer(8);
            for _ in 0..30 {
                a.feed(&tone(true, true, 1470));
            }
            let mut t = tone(true, true, 1470);
            for i in [100, 101, 400, 401] {
                t[i] = bad;
            }
            a.feed(&t);
            let mut bars = Vec::new();
            for _ in 0..10 {
                bars = a.feed(&tone(true, true, 1470));
            }
            (bars, a.out.to_vec())
        };
        let (zero_bars, zero_raw) = with(0.0);
        assert!(max(&zero_bars) > 0.1, "{zero_bars:?}");
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let (bars, raw) = with(bad);
            assert!(bars.iter().all(|b| b.is_finite()), "{bad}: {bars:?}");
            assert_eq!(raw, zero_raw, "{bad}: raw output differs from a 0.0 sample");
            assert_eq!(bars, zero_bars, "{bad}");
        }
    }

    /// Feed a steady tone, put `bad` in one sample, and check the raw bars return to their
    /// old height within 30 ticks and stay there (raw: before the clamp to 1, so a dropped
    /// sensitivity shows).
    fn recovers_from_a_sample_of(bad: f64) {
        let mut a = analyzer(8);
        let mut baseline = 0.0f64;
        for _ in 0..60 {
            a.feed(&tone(true, true, 1470));
            baseline = a.raw_max();
        }
        let mut spiked = tone(true, true, 1470);
        spiked[100] = bad;
        a.feed(&spiked);
        for i in 0..300 {
            a.feed(&tone(true, true, 1470));
            let raw = a.raw_max();
            if i >= 30 {
                assert!(
                    raw > baseline / 2.0 && raw < baseline * 2.0,
                    "tick {i}: {raw}, baseline {baseline}"
                );
            }
        }
    }

    #[test]
    fn a_huge_sample_does_not_flatten_the_bars_for_long() {
        recovers_from_a_sample_of(f64::from(f32::MAX));
    }

    #[test]
    fn a_huge_negative_sample_does_not_flatten_the_bars_for_long() {
        recovers_from_a_sample_of(-f64::from(f32::MAX));
    }

    /// The loudest raw bar after one tick of a 1 kHz sine of `amp`, from a fresh analyzer.
    /// With the sensitivity still at its start, the bars follow the scaled input linearly.
    fn first_tick_raw(amp: f64) -> f64 {
        let mut a = analyzer(8);
        a.feed(&sine(1000.0, amp, true, true, 1470));
        a.raw_max()
    }

    #[test]
    fn loud_normal_audio_is_not_clamped() {
        // A full-scale sine is twice a half-scale one: the clamp leaves it alone.
        let ratio = first_tick_raw(1.0) / first_tick_raw(0.5);
        assert!((1.99..2.01).contains(&ratio), "ratio {ratio}");
    }

    #[test]
    fn input_is_clamped_at_the_16_bit_range() {
        // Past full scale the tone clips, so doubling it adds well under double.
        let ratio = first_tick_raw(2.0) / first_tick_raw(1.0);
        assert!(ratio < 1.4, "2.0 over 1.0: {ratio}");
        let ratio = first_tick_raw(4.0) / first_tick_raw(2.0);
        assert!(ratio < 1.1, "4.0 over 2.0: {ratio}");
    }

    /// The loudest raw bar after one tick of a 1 kHz square wave of `amp` (negative `amp`
    /// flips the sign), from a fresh analyzer.
    fn first_tick_square(amp: f64) -> f64 {
        let mut a = analyzer(8);
        let mut input = sine(1000.0, 1.0, true, true, 1470);
        for v in &mut input {
            *v = if *v >= 0.0 { amp } else { -amp };
        }
        a.feed(&input);
        a.raw_max()
    }

    #[test]
    fn the_input_clamp_is_exactly_full_scale_and_symmetric() {
        for sign in [1.0, -1.0] {
            let full = first_tick_square(sign);
            // Above full scale the samples clip to full scale: bit-equal bars.
            assert_eq!(first_tick_square(1.5 * sign), full, "sign {sign}");
            // At and below full scale nothing is clipped. The pipeline is bit-linear for
            // power-of-two scaling, so full scale is exactly twice half scale.
            assert_eq!(
                full,
                2.0 * first_tick_square(0.5 * sign),
                "sign {sign}: not exactly linear"
            );
        }
        // Negative samples are kept, not rectified to zero: a 0 / -1 signal is only
        // non-zero if the -1 half survives the clamp.
        let mut a = analyzer(8);
        let mut input = sine(1000.0, 1.0, true, true, 1470);
        for v in &mut input {
            *v = if *v >= 0.0 { 0.0 } else { -1.0 };
        }
        a.feed(&input);
        assert!(a.raw_max() > 0.0);
    }

    #[test]
    fn feeds_oversized_input_in_chunks() {
        let mut a = analyzer(8);
        let bars = a.feed(&tone(true, true, 40_000));
        assert_eq!(bars.len(), 16);
    }

    #[test]
    fn silence_falls_to_zero() {
        let mut a = analyzer(8);
        for _ in 0..30 {
            a.feed(&tone(true, true, 1470));
        }
        let mut bars = Vec::new();
        for _ in 0..200 {
            bars = a.feed(&[]);
        }
        assert!(bars.iter().all(|b| *b < 0.01), "{bars:?}");
    }

    #[test]
    fn silence_does_not_raise_the_sensitivity() {
        // Raw bars, before the clamp to 1, so a raised sensitivity shows.
        let mut a = analyzer(8);
        let mut before = 0.0f64;
        for i in 0..90 {
            a.feed(&tone(true, true, 1470));
            if i >= 60 {
                before = before.max(a.raw_max());
            }
        }
        // About 5 s of silence fed as empty ticks, no rebuild.
        for _ in 0..150 {
            a.feed(&[]);
        }
        let mut after = 0.0f64;
        for _ in 0..30 {
            a.feed(&tone(true, true, 1470));
            after = after.max(a.raw_max());
        }
        assert!(after <= before * 1.1, "{after} > {before} * 1.1");
    }

    #[test]
    fn quiet_input_fills_the_height() {
        let mut a = analyzer(8);
        let mut peak = 0.0f32;
        for _ in 0..300 {
            peak = peak.max(max(&a.feed(&sine(1000.0, 0.005, true, true, 1470))));
        }
        assert!(peak > 0.5, "{peak}");
    }

    #[test]
    fn bar_count_follows_the_draw() {
        let mut core = Ticker::new();
        let t0 = Instant::now();
        core.drawn(20, t0);
        core.tick(true, &[], t0);
        assert_eq!(core.bars().len(), 20);
        let t1 = t0 + ms(33);
        core.drawn(13, t1);
        core.tick(true, &[], t1);
        assert_eq!(core.bars().len(), 12);
        let t2 = t1 + ms(33);
        core.drawn(5000, t2);
        core.tick(true, &[], t2);
        assert_eq!(core.bars().len(), 2 * MAX_PER_CHANNEL);
    }

    #[test]
    fn trigger_needs_a_draw_and_a_change() {
        let mut core = Ticker::new();
        let t0 = Instant::now();
        assert!(!core.tick(true, &tone(true, true, 1470), t0));
        let t1 = t0 + ms(33);
        core.drawn(16, t1);
        assert!(core.tick(true, &tone(true, true, 1470), t1));
        let t2 = t1 + ms(33);
        assert!(!core.tick(true, &tone(true, true, 1470), t2));
    }

    #[test]
    fn keep_alive_while_playing_even_when_flat() {
        for playing in [true, false] {
            let mut core = Ticker::new();
            let t0 = Instant::now();
            core.drawn(16, t0);
            // The first tick after a draw shows the new bar count.
            assert!(core.tick(playing, &[], t0));
            assert!(core.bars().iter().all(|b| *b == 0.0));
            core.drawn(16, t0 + ms(10));
            assert!(!core.tick(playing, &[], t0 + ms(249)));
            assert_eq!(core.tick(playing, &[], t0 + ms(250)), playing);
        }
    }

    #[test]
    fn resume_after_pause_is_no_louder_than_before() {
        let mut core = Ticker::new();
        let mut at = Instant::now();
        core.drawn(16, at);
        let mut before = 0.0f64;
        for i in 0..90 {
            core.tick(true, &tone(true, true, 1470), at);
            if i >= 60 {
                before = before.max(core.core.analyzer.raw_max());
            }
            at += ms(33);
        }
        for _ in 0..300 {
            core.tick(false, &[], at);
            at += ms(33);
        }
        let mut resumed = Vec::new();
        for _ in 0..10 {
            core.tick(true, &tone(true, true, 1470), at);
            resumed.push(core.core.analyzer.raw_max());
            at += ms(33);
        }
        // The pause leaves the sensitivity alone: no louder than before, and the bars climb
        // back from the flat pause instead of calibrating from scratch.
        assert!(
            resumed.iter().all(|r| *r <= before),
            "before {before}, resumed {resumed:?}"
        );
        assert!(
            resumed[9] >= 0.75 * before,
            "before {before}, resumed {resumed:?}"
        );
    }

    /// The two halves of `bars`, each from the lows outwards.
    fn halves(bars: &[f32]) -> [Vec<f32>; 2] {
        let (l, r) = bars.split_at(bars.len() / 2);
        [l.iter().rev().copied().collect(), r.to_vec()]
    }

    #[test]
    fn a_tone_in_bursts_leaves_no_skirt_below_its_peak() {
        let mut core = Ticker::new();
        let mut at = Instant::now();
        core.drawn(32, at);
        // 100 ms bursts of one continuous sine, each followed by two ticks with nothing due,
        // as an audio backend that writes in bursts delivers them.
        for burst in tone(true, true, 30 * 4410).chunks(2 * 4410) {
            for samples in [burst, &[], &[]] {
                core.tick(true, samples, at);
                at += ms(33);
            }
        }
        let bars = core.bars();
        for (name, half) in ["left", "right"].into_iter().zip(halves(&bars)) {
            let peak = half.iter().position(|b| *b == max(&half)).unwrap();
            assert!(peak >= 2, "{name}: peak at {peak}: {bars:?}");
            for (i, b) in half[..peak - 1].iter().enumerate() {
                assert!(
                    *b < 0.02,
                    "{name}: band {i} at {b}, peak at {peak}: {bars:?}"
                );
            }
        }
    }

    #[test]
    fn bars_fall_when_paused_or_when_audio_stops_coming() {
        for playing in [false, true] {
            let mut core = Ticker::new();
            let mut at = Instant::now();
            core.drawn(16, at);
            for _ in 0..30 {
                core.tick(true, &tone(true, true, 1470), at);
                at += ms(33);
            }
            assert!(max(&core.bars()) > 0.1, "{:?}", core.bars());
            for _ in 0..200 {
                core.tick(playing, &[], at);
                at += ms(33);
            }
            let bars = core.bars();
            assert!(
                bars.iter().all(|b| *b < 0.01),
                "playing {playing}: {bars:?}"
            );
        }
    }

    /// A ticker that played a tone for 30 ticks of 33 ms, and the time of the last of them.
    fn after_a_tone() -> (Ticker, Instant) {
        let mut core = Ticker::new();
        let mut at = Instant::now();
        core.drawn(16, at);
        for _ in 0..30 {
            at += ms(33);
            core.tick(true, &tone(true, true, 1470), at);
        }
        (core, at)
    }

    /// Interleaved zeros the core feeds for one silent 33 ms tick.
    const TICK_SILENCE: usize = 2 * 1455;

    #[test]
    fn a_stall_while_playing_feeds_silence_after_the_gap() {
        let (mut core, last) = after_a_tone();
        let before = max(&core.bars());
        assert!(before > 0.1, "{before}");
        // Up to the gap the ticks hold; the gap boundary itself still holds.
        for at in [33, 66, 99, 132, 150] {
            core.tick(true, &[], last + ms(at));
            assert_eq!(core.core.analyzer.last_fed, 0, "{at} ms");
        }
        // Past it the stalled audio counts as silence and the bars fall.
        for at in (183..=396).step_by(33) {
            core.tick(true, &[], last + ms(at));
            assert_eq!(core.core.analyzer.last_fed, TICK_SILENCE, "{at} ms");
        }
        let after = max(&core.bars());
        assert!(after < 0.95 * before, "before {before}, after {after}");
    }

    #[test]
    fn the_first_empty_tick_while_paused_feeds_silence() {
        let (mut core, last) = after_a_tone();
        core.tick(false, &[], last + ms(33));
        assert_eq!(core.core.analyzer.last_fed, TICK_SILENCE);
    }

    #[test]
    fn the_first_tick_after_a_park_starts_from_a_fresh_analyzer() {
        let (mut core, last) = after_a_tone();
        assert!(max(&core.bars()) > 0.1, "{:?}", core.bars());
        core.core.park();
        // Same bar count, so only the park can ask for the fresh analyzer: silence into a
        // fresh one gives flat bars, into the old one the bars would still be falling.
        core.tick(false, &[], last + ms(33));
        assert_eq!(core.bars(), vec![0.0; 16]);
    }

    #[test]
    fn parks_without_draws() {
        let mut core = Ticker::new();
        let t0 = Instant::now();
        assert!(core.draws.should_park(t0));
        core.drawn(16, t0);
        assert!(!core.draws.should_park(t0 + ms(499)));
        assert!(core.draws.should_park(t0 + ms(500)));
    }

    #[test]
    fn park_zeroes_the_bars() {
        let mut core = Ticker::new();
        let t0 = Instant::now();
        core.drawn(16, t0);
        for i in 0..10 {
            core.tick(true, &tone(true, true, 1470), t0 + ms(33 * i));
        }
        assert!(max(&core.bars()) > 0.0);
        core.core.park();
        assert_eq!(core.bars(), vec![0.0; 16]);
    }

    /// Poll `cond` every 10 ms until it holds or `limit` passes.
    fn wait_for(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if cond() {
                return true;
            }
            std::thread::sleep(ms(10));
        }
        cond()
    }

    fn spawn_feed(
        delay: Duration,
    ) -> (
        Arc<SpectrumFeed>,
        Arc<SpectrumTap>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let tap = SpectrumTap::new();
        let triggered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = triggered.clone();
        let feed = SpectrumFeed::spawn(
            tap.clone(),
            Box::new(|| true),
            delay,
            ms(33),
            Box::new(move || flag.store(true, std::sync::atomic::Ordering::SeqCst)),
        );
        (feed, tap, triggered)
    }

    #[test]
    fn a_new_feed_publishes_the_bars_of_a_new_core() {
        let (feed, _, _) = spawn_feed(ms(100));
        assert_eq!(feed.bars(), SpectrumCore::new(ms(33)).bars());
    }

    #[test]
    fn feed_activates_the_tap_only_while_drawn() {
        // A delay past PARK_AFTER keeps the pushed chunk buffered until the feed parks.
        let (feed, tap, _) = spawn_feed(ms(2000));
        // Wait until the feed has looked at its never-drawn state and parked, so the check
        // below is about a feed that ran. The feed thread parks on its first pass, without
        // any timer, so this only needs the thread to be scheduled once: a timeout means it
        // did not run for 3 s, which is a real failure and not a slow machine.
        assert!(wait_for(ms(3000), || feed.idled() >= 1));
        assert!(!tap.is_active());
        assert!(wait_for(ms(3000), || {
            feed.note_drawn(16);
            tap.is_active()
        }));
        // Push while the feed is drawn and so holds the tap on, until a chunk is really
        // buffered: a push that lost the buffer to the feed thread keeps nothing.
        assert!(wait_for(ms(3000), || {
            feed.note_drawn(16);
            tap.push(&tone(true, true, 1470), Instant::now());
            tap.buffered() > 0
        }));
        // No more draws: the feed parks and must drop what was buffered.
        // set_active(false) swaps the flag before it clears the buffer, so wait for both.
        assert!(wait_for(ms(3000), || !tap.is_active() && tap.buffered() == 0));
        assert!(tap.take_due(Instant::now()).is_empty());
    }

    #[test]
    fn feed_publishes_bars_from_due_samples() {
        let (feed, tap, triggered) = spawn_feed(Duration::ZERO);
        let ok = wait_for(ms(2000), || {
            feed.note_drawn(16);
            tap.push(&tone(true, true, 1470), Instant::now());
            let bars = feed.bars();
            bars.len() == 16 && max(&bars) > 0.1
        });
        assert!(ok, "{:?}", feed.bars());
        assert!(triggered.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_parked_feed_publishes_flat_bars() {
        let (feed, tap, _) = spawn_feed(Duration::ZERO);
        let loud = wait_for(ms(2000), || {
            feed.note_drawn(16);
            tap.push(&tone(true, true, 1470), Instant::now());
            max(&feed.bars()) > 0.1
        });
        assert!(loud, "{:?}", feed.bars());
        // No more draws: the bars stay up while audio comes, until the feed parks.
        let parked = wait_for(ms(2000), || {
            tap.push(&tone(true, true, 1470), Instant::now());
            !tap.is_active()
        });
        assert!(parked);
        assert!(
            wait_for(ms(500), || feed.bars() == vec![0.0; 16]),
            "{:?}",
            feed.bars()
        );
    }

    #[test]
    fn feed_holds_samples_until_the_delay() {
        let (feed, tap, _) = spawn_feed(ms(300));
        // Redraw while waiting: a single draw goes stale after PARK_AFTER if the feed
        // thread is scheduled late.
        assert!(wait_for(ms(3000), || {
            feed.note_drawn(16);
            tap.is_active()
        }));
        let start = Instant::now();
        tap.push(&tone(true, true, 4410), start);
        while start.elapsed() < ms(200) {
            feed.note_drawn(16);
            let bars = feed.bars();
            // Judge the bars only if the delay had still not passed after reading them: a
            // stalled test thread can overshoot it, and then the feed may rightly have
            // published.
            if start.elapsed() >= ms(300) {
                break;
            }
            assert!(max(&bars) == 0.0, "{bars:?}");
            std::thread::sleep(ms(30));
        }
    }
}
