pub mod analysis;
pub mod driver;
pub mod graph;
pub mod model;
pub mod pitch;
pub mod pitch_feed;
pub mod remixer;
#[cfg(feature = "jukebox-graphics")]
pub mod render;
pub mod settings;

use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::events::EventManager;
use crate::jukebox::analysis::{AnalysisManager, Lookup};
use crate::jukebox::driver::{Driver, DriverAction, SystemClock, XorShiftRandom};
use crate::jukebox::graph::{Edge, SongGraph};
use crate::jukebox::remixer::remix;
use crate::jukebox::settings::{JukeboxSettings, PartialJukeboxSettings, SettingsSource};
use crate::model::playable::Playable;
use crate::queue::Queue;
use crate::traits::ListItem;

const TICK_MS: u64 = 60;

/// Delay before the first new lookup of an analysis that failed (timeout, network); the
/// `n`th retry waits `n` times this long.
const ANALYSIS_RETRY_DELAY: Duration = Duration::from_secs(5);

/// New lookups of a failed analysis per track.
const MAX_ANALYSIS_RETRIES: u32 = 3;

/// When to look up the analysis of the current track again after a failed lookup.
#[derive(Debug)]
struct AnalysisRetry {
    attempts: u32,
    at: Option<Instant>,
    /// The delay before the first retry; `ANALYSIS_RETRY_DELAY` except in tests.
    delay: Duration,
}

impl Default for AnalysisRetry {
    fn default() -> Self {
        Self {
            attempts: 0,
            at: None,
            delay: ANALYSIS_RETRY_DELAY,
        }
    }
}

impl AnalysisRetry {
    /// Start over, for a new track. The delay is kept.
    fn reset(&mut self) {
        self.attempts = 0;
        self.at = None;
    }

    /// Record a failed lookup at `now` and schedule the next one. False once the retries are
    /// used up.
    fn failed(&mut self, now: Instant) -> bool {
        if self.attempts == MAX_ANALYSIS_RETRIES {
            self.at = None;
            return false;
        }
        self.attempts += 1;
        self.at = Some(now + self.delay * self.attempts);
        true
    }

    /// Whether the scheduled lookup is due at `now`; true once per scheduled lookup.
    fn due(&mut self, now: Instant) -> bool {
        if self.at.is_some_and(|at| at <= now) {
            self.at = None;
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ViewMode {
    Linear,
    Radial,
    Split,
    Pitch,
}

impl ViewMode {
    pub const ALL: [Self; 4] = [Self::Linear, Self::Radial, Self::Split, Self::Pitch];

    /// The name `:jukeboxview <name>` takes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Radial => "radial",
            Self::Split => "split",
            Self::Pitch => "pitch",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }

    pub fn next(self) -> Self {
        match self {
            Self::Linear => Self::Radial,
            Self::Radial => Self::Split,
            Self::Split => Self::Pitch,
            Self::Pitch => Self::Linear,
        }
    }
}

#[derive(Clone)]
pub struct SongState {
    pub track_title: String,
    pub graph: Arc<SongGraph>,
    pub current_beat: usize,
    pub beats_played: u64,
    pub jumps: u64,
    pub branch_chance: f64,
    pub listen_time_ms: u64,
    pub last_branch: Option<Edge>,
    pub bouncing: bool,
    pub no_analysis: bool,
    /// Effective settings for this song (read by the Split-panel dial read-out).
    pub effective: JukeboxSettings,
    /// Which precedence tier produced `effective`.
    pub source: SettingsSource,
    /// Per-song override in effect, if any.
    pub per_song: Option<PartialJukeboxSettings>,
}

struct JukeboxInner {
    enabled: AtomicBool,
    graphics: AtomicBool,
    bouncing: AtomicBool,
    rebuild: AtomicBool,
    view_mode: RwLock<ViewMode>,
    settings: RwLock<JukeboxSettings>,
    state: RwLock<Option<SongState>>,
    seek_request: Mutex<Option<usize>>,
    /// Set when the jukebox view draws, taken by the driver when it asks for a redraw: while
    /// the view is hidden nothing sets it again, so playback progress costs no redraws.
    view_drawn: AtomicBool,
    /// Where the driver thread waits while the jukebox is off, so that it costs no wakeups.
    /// The lock guards nothing: it only orders the wait against the wake-up.
    parked: Mutex<()>,
    turned_on: Condvar,
}

impl JukeboxInner {
    fn new(settings: JukeboxSettings, enabled: bool, graphics: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            graphics: AtomicBool::new(graphics),
            bouncing: AtomicBool::new(false),
            rebuild: AtomicBool::new(false),
            view_mode: RwLock::new(ViewMode::Linear),
            settings: RwLock::new(settings),
            state: RwLock::new(None),
            seek_request: Mutex::new(None),
            view_drawn: AtomicBool::new(false),
            parked: Mutex::new(()),
            turned_on: Condvar::new(),
        }
    }

    fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if on {
            // Under the lock, so the wake-up cannot fall between the driver's check of
            // `enabled` and its wait.
            let _parked = self.parked.lock();
            self.turned_on.notify_all();
        }
    }

    /// Block until the jukebox is on.
    fn wait_until_enabled(&self) {
        let mut parked = self.parked.lock();
        while !self.enabled.load(Ordering::Relaxed) {
            self.turned_on.wait(&mut parked);
        }
    }
}

pub struct Jukebox {
    inner: Arc<JukeboxInner>,
}

impl Jukebox {
    pub fn new(
        queue: Arc<Queue>,
        analysis: Arc<AnalysisManager>,
        events: EventManager,
        cfg: Arc<Config>,
    ) -> Arc<Self> {
        let jb_cfg = cfg.values().jukebox.clone().unwrap_or_default();
        // Persisted (modal) tuning settings win over the config file once present; the
        // modal's Reset clears them. The enabled/graphics toggles are intentionally NOT
        // persisted, so the jukebox always starts disabled.
        let settings = cfg
            .state()
            .jukebox
            .clone()
            .unwrap_or_else(|| JukeboxSettings::from_config(&jb_cfg));
        let enabled = jb_cfg.enabled.unwrap_or(false);
        let graphics = jb_cfg.graphics.unwrap_or(true);
        let inner = Arc::new(JukeboxInner::new(settings, enabled, graphics));

        let loop_inner = inner.clone();
        std::thread::Builder::new()
            .name("jukebox-driver".into())
            .spawn(move || run_driver_loop(loop_inner, queue, analysis, events, cfg))
            .expect("failed to spawn jukebox driver thread");

        Arc::new(Self { inner })
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Relaxed)
    }
    pub fn set_enabled(&self, on: bool) {
        self.inner.set_enabled(on);
    }
    pub fn toggle(&self) -> bool {
        let new = !self.is_enabled();
        self.set_enabled(new);
        new
    }
    pub fn toggle_bounce(&self) {
        let new = !self.inner.bouncing.load(Ordering::Relaxed);
        self.inner.bouncing.store(new, Ordering::Relaxed);
    }
    pub fn request_seek_to_beat(&self, beat: usize) {
        *self.inner.seek_request.lock() = Some(beat);
    }
    pub fn view_mode(&self) -> ViewMode {
        *self.inner.view_mode.read()
    }
    pub fn cycle_view_mode(&self) -> ViewMode {
        let mut g = self.inner.view_mode.write();
        *g = g.next();
        *g
    }
    pub fn set_view_mode(&self, mode: ViewMode) {
        *self.inner.view_mode.write() = mode;
    }
    /// Tell the driver the jukebox view is on screen and wants redraws as the song advances.
    pub fn mark_view_drawn(&self) {
        self.inner.view_drawn.store(true, Ordering::Relaxed);
    }
    pub fn graphics_enabled(&self) -> bool {
        self.inner.graphics.load(Ordering::Relaxed)
    }
    pub fn toggle_graphics(&self) -> bool {
        let new = !self.graphics_enabled();
        self.inner.graphics.store(new, Ordering::Relaxed);
        new
    }
    pub fn state(&self) -> Option<SongState> {
        self.inner.state.read().clone()
    }
    pub fn settings(&self) -> JukeboxSettings {
        self.inner.settings.read().clone()
    }
    pub fn apply_settings(&self, settings: JukeboxSettings) {
        *self.inner.settings.write() = settings;
        self.request_rebuild();
    }
    /// Force the driver to rebuild the current track on its next tick.
    pub fn request_rebuild(&self) {
        self.inner.rebuild.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn test_instance() -> Self {
        Self {
            inner: Arc::new(JukeboxInner::new(JukeboxSettings::default(), false, false)),
        }
    }
}

/// Resolve the effective settings for `track_id`: the global `base` wins when the override
/// toggle is on or no per-song entry exists; otherwise the per-song override is overlaid.
pub fn resolve_effective(
    base: &JukeboxSettings,
    override_per_song: bool,
    overrides: &HashMap<String, PartialJukeboxSettings>,
    track_id: &str,
) -> (
    JukeboxSettings,
    SettingsSource,
    Option<PartialJukeboxSettings>,
) {
    if override_per_song {
        return (base.clone(), SettingsSource::Global, None);
    }
    match overrides.get(track_id) {
        Some(p) => (p.resolve(base), SettingsSource::PerSong, Some(p.clone())),
        None => (base.clone(), SettingsSource::Global, None),
    }
}

fn publish_no_analysis(inner: &JukeboxInner, events: &EventManager, playable: &Playable) {
    let title = playable.track().map(|t| t.title).unwrap_or_default();
    *inner.state.write() = Some(SongState {
        track_title: title,
        graph: Arc::new(SongGraph::default()),
        current_beat: 0,
        beats_played: 0,
        jumps: 0,
        branch_chance: 0.0,
        listen_time_ms: 0,
        last_branch: None,
        bouncing: false,
        no_analysis: true,
        effective: JukeboxSettings::default(),
        source: SettingsSource::Global,
        per_song: None,
    });
    events.trigger();
}

/// Why no driver could be built for a track.
#[derive(Debug, PartialEq, Eq)]
enum NoDriver {
    /// No analysis exists, or it has no beats.
    Missing,
    /// The lookup failed; a later one may succeed.
    Failed,
}

/// Build a driver for `track_id` from cached/fetched analysis. Returns the driver and the
/// shared graph.
fn build_driver(
    analysis: &AnalysisManager,
    cfg: &Config,
    settings: &JukeboxSettings,
    track_id: &str,
    seed: u64,
) -> Result<(Driver, Arc<SongGraph>), NoDriver> {
    let order = cfg
        .values()
        .jukebox
        .clone()
        .unwrap_or_default()
        .analysis_source_order();
    let a = match analysis.fetch(&order, track_id) {
        Lookup::Found(a) => a,
        Lookup::Missing => return Err(NoDriver::Missing),
        Lookup::Failed => return Err(NoDriver::Failed),
    };
    let remixed = remix(&a);
    if remixed.beats.is_empty() {
        return Err(NoDriver::Missing);
    }
    let g = graph::generate(settings, &remixed);
    let shared = Arc::new(g.clone());
    let driver = Driver::new(
        g,
        settings.clone(),
        Box::new(XorShiftRandom::new(seed | 1)),
        Box::new(SystemClock),
    );
    Ok((driver, shared))
}

fn run_driver_loop(
    inner: Arc<JukeboxInner>,
    queue: Arc<Queue>,
    analysis: Arc<AnalysisManager>,
    events: EventManager,
    cfg: Arc<Config>,
) {
    let mut driver: Option<Driver> = None;
    let mut current_track_id: Option<String> = None;
    let mut current_graph: Arc<SongGraph> = Arc::new(SongGraph::default());
    let mut current_title = String::new();
    let mut current_effective = JukeboxSettings::default();
    let mut current_source = SettingsSource::Global;
    let mut current_partial: Option<PartialJukeboxSettings> = None;
    let mut started = Instant::now();
    let mut seek_cooldown: u32 = 0;
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut retry = AnalysisRetry::default();
    // What the view showed at the last redraw request; `None` forces the next one.
    let mut shown: Option<Shown> = None;

    loop {
        if !inner.enabled.load(Ordering::Relaxed) {
            if driver.is_some() {
                driver = None;
                current_track_id = None;
                *inner.state.write() = None;
                events.trigger();
            }
            // Off: sleep until it is turned on instead of ticking.
            inner.wait_until_enabled();
            continue;
        }

        std::thread::sleep(Duration::from_millis(TICK_MS));

        let spotify = queue.get_spotify();
        let Some(playable) = queue.get_current() else {
            continue;
        };
        let track_id = playable.id();

        let mut lookup = false;
        if current_track_id != track_id {
            current_track_id = track_id.clone();
            driver = None;
            retry.reset();

            if track_id.is_none() {
                publish_no_analysis(&inner, &events, &playable);
                continue;
            }
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            lookup = true;
        }

        if driver.is_none()
            && (lookup || retry.due(Instant::now()))
            && let Some(id) = current_track_id.clone()
        {
            let (eff, src, partial) = {
                let base = inner.settings.read().clone();
                let st = cfg.state();
                resolve_effective(
                    &base,
                    st.jukebox_override_per_song,
                    &st.jukebox_overrides,
                    &id,
                )
            };
            match build_driver(&analysis, &cfg, &eff, &id, seed) {
                Ok((d, g)) => {
                    driver = Some(d);
                    shown = None;
                    current_graph = g;
                    current_title = playable.track().map(|t| t.title).unwrap_or_default();
                    current_effective = eff;
                    current_source = src;
                    current_partial = partial;
                    started = Instant::now();
                }
                Err(why) => {
                    if why == NoDriver::Failed && retry.failed(Instant::now()) {
                        log::debug!("jukebox analysis of {id} failed, retrying");
                    }
                    publish_no_analysis(&inner, &events, &playable);
                    continue;
                }
            }
        }

        if inner.rebuild.swap(false, Ordering::Relaxed)
            && let Some(id) = current_track_id.clone()
        {
            let (eff, src, partial) = {
                let base = inner.settings.read().clone();
                let st = cfg.state();
                resolve_effective(
                    &base,
                    st.jukebox_override_per_song,
                    &st.jukebox_overrides,
                    &id,
                )
            };
            if let Ok((d, g)) = build_driver(&analysis, &cfg, &eff, &id, seed | 2) {
                driver = Some(d);
                shown = None;
                current_graph = g;
                current_effective = eff;
                current_source = src;
                current_partial = partial;
                started = Instant::now();
            }
        }

        let Some(d) = driver.as_mut() else {
            continue;
        };
        d.set_bouncing(inner.bouncing.load(Ordering::Relaxed));

        if let Some(beat) = inner.seek_request.lock().take()
            && let Some(b) = d.graph().beats.get(beat)
        {
            spotify.seek(b.start_ms.max(0.0) as u32);
            seek_cooldown = 3;
        }

        if seek_cooldown > 0 {
            seek_cooldown -= 1;
        } else {
            let progress = spotify.get_current_progress().as_millis() as f64;
            if let DriverAction::Jump { seek_ms } = d.process(progress) {
                spotify.seek(seek_ms.max(0.0) as u32);
                seek_cooldown = 2;
            }
        }

        let listen_time_ms = started.elapsed().as_millis() as u64;
        let bouncing = inner.bouncing.load(Ordering::Relaxed);
        let now = Shown {
            current_beat: d.current_beat().unwrap_or(0),
            beats_played: d.beats_played(),
            jumps: d.jumps(),
            branch_chance: d.branch_chance().to_bits(),
            listen_secs: listen_time_ms / 1000,
            last_branch: d.last_branch().map(|e| (e.source, e.destination)),
            bouncing,
        };
        // The tick is much faster than anything the view shows changes: publish and redraw
        // only on a visible change, and redraw only while the view is on screen.
        if shown == Some(now) {
            continue;
        }
        shown = Some(now);

        *inner.state.write() = Some(SongState {
            track_title: current_title.clone(),
            graph: current_graph.clone(),
            current_beat: now.current_beat,
            beats_played: now.beats_played,
            jumps: now.jumps,
            branch_chance: d.branch_chance(),
            listen_time_ms,
            last_branch: d.last_branch(),
            bouncing,
            no_analysis: false,
            effective: current_effective.clone(),
            source: current_source,
            per_song: current_partial.clone(),
        });
        if inner.view_drawn.swap(false, Ordering::Relaxed) {
            events.trigger();
        }
    }
}

/// The parts of the published state that change while a song plays, as the view shows them.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shown {
    current_beat: usize,
    beats_played: u64,
    jumps: u64,
    branch_chance: u64,
    listen_secs: u64,
    last_branch: Option<(usize, usize)>,
    bouncing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analysis_retry_backs_off_and_gives_up() {
        let now = Instant::now();
        let mut retry = AnalysisRetry::default();
        assert!(!retry.due(now));
        for attempt in 1..=MAX_ANALYSIS_RETRIES {
            assert!(retry.failed(now));
            let delay = ANALYSIS_RETRY_DELAY * attempt;
            assert!(!retry.due(now + delay - Duration::from_millis(1)));
            assert!(retry.due(now + delay));
            assert!(!retry.due(now + delay), "a retry fires once");
        }
        assert!(!retry.failed(now));
        assert!(!retry.due(now + Duration::from_secs(3600)));
    }

    #[test]
    fn analysis_retry_reset_clears_attempts() {
        let now = Instant::now();
        let mut retry = AnalysisRetry::default();
        for _ in 0..MAX_ANALYSIS_RETRIES {
            retry.failed(now);
        }
        retry.reset();
        assert!(retry.failed(now));
        assert!(retry.due(now + ANALYSIS_RETRY_DELAY));
    }

    #[test]
    fn resolve_effective_precedence() {
        use crate::jukebox::settings::{PartialJukeboxSettings, SettingsSource};
        use std::collections::HashMap;

        let base = JukeboxSettings::default();
        let mut overrides = HashMap::new();
        overrides.insert(
            "trk".to_string(),
            PartialJukeboxSettings {
                max_branch_distance: Some(70),
                ..PartialJukeboxSettings::default()
            },
        );

        // Per-song present, toggle off -> per-song wins.
        let (eff, src, partial) = resolve_effective(&base, false, &overrides, "trk");
        assert_eq!(eff.max_branch_distance, 70);
        assert_eq!(src, SettingsSource::PerSong);
        assert!(partial.is_some());

        // Toggle on -> global wins, per-song ignored.
        let (eff, src, partial) = resolve_effective(&base, true, &overrides, "trk");
        assert_eq!(eff.max_branch_distance, base.max_branch_distance);
        assert_eq!(src, SettingsSource::Global);
        assert!(partial.is_none());

        // No entry for this track -> global.
        let (_, src, partial) = resolve_effective(&base, false, &overrides, "other");
        assert_eq!(src, SettingsSource::Global);
        assert!(partial.is_none());
    }

    #[test]
    fn the_driver_wait_ends_only_when_the_jukebox_is_turned_on() {
        let inner = Arc::new(JukeboxInner::new(JukeboxSettings::default(), false, false));
        let (done, woke) = crossbeam_channel::bounded(1);
        let waiter = {
            let inner = inner.clone();
            std::thread::spawn(move || {
                inner.wait_until_enabled();
                let _ = done.send(());
            })
        };
        assert!(
            woke.recv_timeout(Duration::from_millis(200)).is_err(),
            "the wait ended with the jukebox off"
        );
        // Turning it off again changes nothing for the waiter.
        inner.set_enabled(false);
        assert!(woke.recv_timeout(Duration::from_millis(100)).is_err());
        inner.set_enabled(true);
        assert!(woke.recv_timeout(Duration::from_secs(5)).is_ok());
        waiter.join().unwrap();
    }

    #[test]
    fn toggle_flips_enabled() {
        let j = Jukebox::test_instance();
        assert!(!j.is_enabled());
        assert!(j.toggle());
        assert!(j.is_enabled());
        assert!(!j.toggle());
    }

    #[test]
    fn view_mode_cycles_linear_radial_split_pitch() {
        let j = Jukebox::test_instance();
        assert_eq!(j.view_mode(), ViewMode::Linear);
        assert_eq!(j.cycle_view_mode(), ViewMode::Radial);
        assert_eq!(j.cycle_view_mode(), ViewMode::Split);
        assert_eq!(j.cycle_view_mode(), ViewMode::Pitch);
        assert_eq!(j.cycle_view_mode(), ViewMode::Linear);
    }

    #[test]
    fn seek_request_is_stored() {
        let j = Jukebox::test_instance();
        j.request_seek_to_beat(7);
        assert_eq!(*j.inner.seek_request.lock(), Some(7));
    }

    #[test]
    fn toggle_graphics_flips() {
        let j = Jukebox::test_instance();
        assert!(!j.graphics_enabled());
        assert!(j.toggle_graphics());
        assert!(j.graphics_enabled());
    }
}
