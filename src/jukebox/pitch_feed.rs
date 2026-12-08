//! The feed behind the jukebox Pitch view: a thread that looks up the analysis of the
//! current track, steps the bar levels every 33 ms and asks for a redraw only while the
//! view keeps drawing, so a hidden or idle view costs nothing.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};

use crate::config::Config;
use crate::events::EventManager;
use crate::jukebox::AnalysisRetry;
use crate::jukebox::analysis::{AnalysisManager, Lookup};
use crate::jukebox::model::AudioAnalysis;
use crate::jukebox::pitch::{PitchLevels, info_line, pitch_bars, pitch_track_id, section_at};
use crate::queue::Queue;
use crate::spotify::PlayerEvent;

/// Time between two ticks of the feed thread.
const TICK: Duration = Duration::from_millis(33);
/// Longest time without a redraw request while the bars of a playing track move.
const KEEP_ALIVE: Duration = Duration::from_millis(250);
/// Without a draw for this long the view is hidden or idle and the thread parks.
const PARK_AFTER: Duration = Duration::from_millis(500);
/// While a fetch waits for the sources, the thread checks them this often.
const SOURCES_POLL: Duration = Duration::from_secs(1);
/// A level change larger than this asks for a redraw.
const LEVEL_EPSILON: f32 = 1.0 / 1000.0;

/// What the Pitch view shows apart from the bars.
#[derive(Clone, Debug)]
pub enum PitchStatus {
    NotPlaying,
    NoAnalysis,
    Loading,
    Failed,
    Ready(Arc<AudioAnalysis>),
}

impl PartialEq for PitchStatus {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ready(a), Self::Ready(b)) => Arc::ptr_eq(a, b),
            (Self::NotPlaying, Self::NotPlaying)
            | (Self::NoAnalysis, Self::NoAnalysis)
            | (Self::Loading, Self::Loading)
            | (Self::Failed, Self::Failed) => true,
            _ => false,
        }
    }
}

/// A snapshot of the feed for the view.
#[derive(Clone, Debug, PartialEq)]
pub struct PitchState {
    pub status: PitchStatus,
    pub levels: [f32; 12],
    pub info: Option<String>,
    pub refreshing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Play {
    Playing,
    Paused,
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    /// No current playable.
    Nothing,
    /// An episode or a local file: no analysis exists.
    Other,
    /// A Spotify track, by id.
    Track(String),
}

/// What is playing, as read once per tick.
#[derive(Clone, Debug)]
struct Now {
    item: Item,
    play: Play,
    position_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Fetch,
    Refresh,
}

/// The result of a lookup started by a [Tick].
#[derive(Clone, Debug)]
struct Done {
    kind: Kind,
    seq: u64,
    id: String,
    result: Lookup,
}

/// What the thread does after a tick.
#[derive(Debug)]
struct Tick {
    trigger: bool,
    start: Option<(Kind, u64, String)>,
}

/// The lookups of one kind: the latest `seq` started and whether it still runs.
#[derive(Default)]
struct Slot {
    seq: u64,
    running: bool,
}

/// The state machine of the feed. It never reads a clock, the queue or the network: the
/// thread passes in the time, what is playing and the lookup results.
struct FeedCore {
    /// The item of the last tick; `None` before the first.
    item: Option<Item>,
    play: Play,
    position_s: f64,
    /// The status of the lookup for the current item.
    status: PitchStatus,
    /// The current track needs a fetch, started once a slot and the sources are free.
    want_fetch: bool,
    /// The current track needs a refresh of its section details.
    want_refresh: bool,
    refreshing: bool,
    /// Tracks refreshed this session (found, or failed with no retry left); never
    /// refreshed again.
    refreshed: HashSet<String>,
    retry: AnalysisRetry,
    /// The retries of a failed refresh, on the same schedule as a failed fetch.
    refresh_retry: AnalysisRetry,
    fetch: Slot,
    refresh: Slot,
    levels: PitchLevels,
    info: Option<String>,
    width: usize,
    last_tick: Option<Instant>,
    /// Set by a draw, taken by a trigger.
    drawn: bool,
    /// The last draw; `None` before the first, which counts as long ago.
    last_drawn: Option<Instant>,
    last_trigger: Option<Instant>,
    /// Something shown changed since the last trigger.
    dirty: bool,
    /// The state at the last change check, to spot the next change.
    seen: PitchState,
    /// The levels at the last trigger.
    triggered_levels: [f32; 12],
}

impl FeedCore {
    /// A parked core: a Pitch view that was never opened costs nothing. The drawn flag is
    /// set, so the first tick after the first draw shows its state.
    fn new() -> Self {
        let mut core = Self {
            item: None,
            play: Play::Stopped,
            position_s: 0.0,
            status: PitchStatus::NoAnalysis,
            want_fetch: false,
            want_refresh: false,
            refreshing: false,
            refreshed: HashSet::new(),
            retry: AnalysisRetry::default(),
            refresh_retry: AnalysisRetry::default(),
            fetch: Slot::default(),
            refresh: Slot::default(),
            levels: PitchLevels::default(),
            info: None,
            width: 0,
            last_tick: None,
            drawn: true,
            last_drawn: None,
            last_trigger: None,
            dirty: true,
            seen: PitchState {
                status: PitchStatus::NotPlaying,
                levels: [0.0; 12],
                info: None,
                refreshing: false,
            },
            triggered_levels: [0.0; 12],
        };
        core.seen = core.state();
        core
    }

    fn current_id(&self) -> Option<&str> {
        match &self.item {
            Some(Item::Track(id)) => Some(id),
            _ => None,
        }
    }

    fn slot(&mut self, kind: Kind) -> &mut Slot {
        match kind {
            Kind::Fetch => &mut self.fetch,
            Kind::Refresh => &mut self.refresh,
        }
    }

    /// Set `dirty` when what [Self::state] returns changed since the last check.
    fn check_changes(&mut self) {
        let now = self.state();
        if now.status != self.seen.status
            || now.info != self.seen.info
            || now.refreshing != self.seen.refreshing
            || now
                .levels
                .iter()
                .zip(&self.triggered_levels)
                .any(|(a, b)| (a - b).abs() > LEVEL_EPSILON)
        {
            self.dirty = true;
        }
        self.seen = now;
    }

    /// Follow a change of the current item.
    fn change_item(&mut self, item: &Item) {
        self.item = Some(item.clone());
        self.retry.reset();
        self.refresh_retry.reset();
        self.want_refresh = false;
        self.refreshing = false;
        match item {
            Item::Track(_) => {
                self.status = PitchStatus::Loading;
                self.want_fetch = true;
            }
            Item::Nothing | Item::Other => {
                self.status = PitchStatus::NoAnalysis;
                self.want_fetch = false;
            }
        }
    }

    /// Start a lookup of `kind` for the current track.
    fn start(&mut self, kind: Kind) -> Option<(Kind, u64, String)> {
        let id = self.current_id()?.to_string();
        let slot = self.slot(kind);
        slot.seq += 1;
        slot.running = true;
        let seq = slot.seq;
        match kind {
            Kind::Fetch => self.want_fetch = false,
            Kind::Refresh => self.want_refresh = false,
        }
        Some((kind, seq, id))
    }

    fn tick(&mut self, now: &Now, at: Instant, ready: bool) -> Tick {
        if self.item.as_ref() != Some(&now.item) {
            self.change_item(&now.item);
        }
        self.play = now.play;
        self.position_s = now.position_s;

        if self.retry.due(at) {
            self.want_fetch = true;
        }
        if self.refresh_retry.due(at) {
            self.want_refresh = true;
        }
        if self
            .current_id()
            .is_some_and(|id| self.refreshed.contains(id))
        {
            // Refreshed once already this session: never again.
            self.want_refresh = false;
            self.refreshing = false;
        }
        let mut start = None;
        if ready && self.current_id().is_some() {
            if self.want_fetch && !self.fetch.running {
                start = self.start(Kind::Fetch);
            } else if self.want_refresh && !self.refresh.running {
                start = self.start(Kind::Refresh);
            }
        }

        let dt = self
            .last_tick
            .map(|last| at.saturating_duration_since(last))
            .unwrap_or_default();
        self.last_tick = Some(at);
        let analysis = match &self.status {
            PitchStatus::Ready(a) => Some(a.clone()),
            _ => None,
        };
        let target = match (&analysis, self.play) {
            (Some(a), Play::Playing | Play::Paused) => pitch_bars(a, self.position_s),
            _ => [0.0; 12],
        };
        self.levels.step(target, dt);
        self.info = analysis
            .as_ref()
            .and_then(|a| section_at(a, self.position_s))
            .and_then(|s| info_line(s, self.width));
        self.check_changes();

        let keep_alive = self.play == Play::Playing
            && analysis.is_some()
            && self
                .last_trigger
                .is_none_or(|last| at.saturating_duration_since(last) >= KEEP_ALIVE);
        let trigger = self.drawn && (self.dirty || keep_alive);
        if trigger {
            self.drawn = false;
            self.dirty = false;
            self.last_trigger = Some(at);
            self.triggered_levels = self.levels.levels;
        }
        Tick { trigger, start }
    }

    fn on_done(&mut self, done: Done, at: Instant) {
        let slot = self.slot(done.kind);
        if done.seq != slot.seq {
            return;
        }
        slot.running = false;
        if self.current_id() != Some(done.id.as_str()) {
            return;
        }
        match (done.kind, done.result) {
            (Kind::Fetch, Lookup::Found(a)) => {
                if !a.sections_checked && !self.refreshed.contains(&done.id) {
                    self.want_refresh = true;
                    self.refreshing = true;
                }
                self.status = PitchStatus::Ready(Arc::new(a));
            }
            (Kind::Fetch, Lookup::Missing) => self.status = PitchStatus::NoAnalysis,
            (Kind::Fetch, Lookup::Failed) => {
                self.status = if self.retry.failed(at) {
                    PitchStatus::Failed
                } else {
                    PitchStatus::NoAnalysis
                };
            }
            (Kind::Refresh, result) => {
                // A fetch after a return to this track may have asked for one more refresh;
                // this result answers it.
                self.want_refresh = false;
                match result {
                    Lookup::Found(a) => {
                        self.refresh_retry.reset();
                        self.refreshed.insert(done.id);
                        self.refreshing = false;
                        self.status = PitchStatus::Ready(Arc::new(a));
                    }
                    // `refreshing` stays set while a retry is scheduled.
                    Lookup::Missing | Lookup::Failed => {
                        if !self.refresh_retry.failed(at) {
                            self.refreshed.insert(done.id);
                            self.refreshing = false;
                        }
                    }
                }
            }
        }
        self.check_changes();
    }

    fn drawn(&mut self, width: usize, at: Instant) {
        self.drawn = true;
        self.width = width;
        self.last_drawn = Some(at);
    }

    /// Whether the thread may stop ticking at `at`: no draw for 500 ms, no fetch waiting to
    /// start (for a free slot or for the sources) and no fetch or refresh retry due.
    fn should_park(&self, at: Instant) -> bool {
        self.last_drawn
            .is_none_or(|drawn| at.saturating_duration_since(drawn) >= PARK_AFTER)
            && !self.want_fetch
            && self.wake_at().is_none_or(|wake| wake > at)
    }

    /// Whether a fetch for the current track waits to start; while the sources are not
    /// ready the thread checks them every [SOURCES_POLL] instead of every tick.
    fn fetch_wanted(&self) -> bool {
        self.want_fetch && self.current_id().is_some()
    }

    /// When a parked thread must tick again without a draw: the earliest scheduled retry
    /// of a fetch or a refresh.
    fn wake_at(&self) -> Option<Instant> {
        match (self.retry.at, self.refresh_retry.at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn state(&self) -> PitchState {
        let not_playing = match &self.item {
            None | Some(Item::Nothing) => true,
            Some(_) => self.play == Play::Stopped && self.levels.settled(&[0.0; 12]),
        };
        PitchState {
            status: if not_playing {
                PitchStatus::NotPlaying
            } else {
                self.status.clone()
            },
            levels: self.levels.levels,
            info: self.info.clone(),
            refreshing: self.refreshing,
        }
    }
}

struct Shared {
    core: FeedCore,
    /// Lookup results not yet handed to the core.
    inbox: Vec<Done>,
    /// The [PitchFeed] is gone; the thread ends.
    closed: bool,
    /// A draw since the thread last looked; it ticks at once.
    poked: bool,
}

struct Inner {
    shared: Mutex<Shared>,
    wake: Condvar,
    published: RwLock<PitchState>,
}

impl Inner {
    fn push(&self, done: Done) {
        self.shared.lock().inbox.push(done);
        self.wake.notify_all();
    }
}

/// The handle of the feed thread. Dropping the last one ends the thread.
pub struct PitchFeed {
    inner: Arc<Inner>,
}

impl Drop for PitchFeed {
    fn drop(&mut self) {
        self.inner.shared.lock().closed = true;
        self.inner.wake.notify_all();
    }
}

impl PitchFeed {
    pub fn new(
        analysis: Arc<AnalysisManager>,
        queue: Arc<Queue>,
        events: EventManager,
        cfg: Arc<Config>,
    ) -> Arc<Self> {
        let now = move || {
            let item = match queue.get_current() {
                None => Item::Nothing,
                Some(p) => pitch_track_id(&p).map_or(Item::Other, Item::Track),
            };
            let spotify = queue.get_spotify();
            let play = match spotify.get_current_status() {
                PlayerEvent::Playing(_) => Play::Playing,
                PlayerEvent::Paused(_) => Play::Paused,
                PlayerEvent::Stopped | PlayerEvent::FinishedTrack => Play::Stopped,
            };
            Now {
                item,
                play,
                position_s: spotify.get_current_progress().as_secs_f64(),
            }
        };
        // Read on every use, as the jukebox driver does, so a config reload applies.
        let order = move || {
            cfg.values()
                .jukebox
                .clone()
                .unwrap_or_default()
                .analysis_source_order()
        };
        Self::spawn(
            Box::new(now),
            analysis,
            Box::new(order),
            Box::new(move || events.trigger()),
        )
    }

    fn spawn(
        now: Box<dyn Fn() -> Now + Send>,
        analysis: Arc<AnalysisManager>,
        order: Box<dyn Fn() -> Vec<String> + Send + Sync>,
        trigger: Box<dyn Fn() + Send>,
    ) -> Arc<Self> {
        Self::spawn_core(FeedCore::new(), now, analysis, order, trigger)
    }

    /// [Self::spawn] running `core`, which tests prepare (a short retry delay).
    fn spawn_core(
        core: FeedCore,
        now: Box<dyn Fn() -> Now + Send>,
        analysis: Arc<AnalysisManager>,
        order: Box<dyn Fn() -> Vec<String> + Send + Sync>,
        trigger: Box<dyn Fn() + Send>,
    ) -> Arc<Self> {
        let state = core.state();
        let inner = Arc::new(Inner {
            shared: Mutex::new(Shared {
                core,
                inbox: Vec::new(),
                closed: false,
                poked: false,
            }),
            wake: Condvar::new(),
            published: RwLock::new(state),
        });
        let feed = Arc::new(Self {
            inner: inner.clone(),
        });
        let order: Order = Arc::from(order);
        let spawned = std::thread::Builder::new()
            .name("pitch-feed".into())
            .spawn(move || run(&inner, &*now, &analysis, &order, &*trigger));
        if let Err(e) = spawned {
            log::error!("could not start the pitch feed thread: {e}");
        }
        feed
    }

    /// The view drew the feed at `width` columns.
    pub fn note_drawn(&self, width: usize) {
        {
            let mut shared = self.inner.shared.lock();
            shared.core.drawn(width, Instant::now());
            shared.poked = true;
        }
        self.inner.wake.notify_all();
    }

    pub fn state(&self) -> PitchState {
        self.inner.published.read().clone()
    }
}

/// The source order, read on every use.
type Order = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// The loop of the feed thread, until the [PitchFeed] is dropped.
fn run(
    inner: &Arc<Inner>,
    now: &dyn Fn() -> Now,
    analysis: &Arc<AnalysisManager>,
    order: &Order,
    trigger: &dyn Fn(),
) {
    // Whether the sources were ready at the last tick; true before the first.
    let mut ready = true;
    loop {
        let inbox = {
            let mut shared = inner.shared.lock();
            // A fetch waiting for the sources checks them slowly, not every tick.
            let slow_until =
                (!ready && shared.core.fetch_wanted()).then(|| Instant::now() + SOURCES_POLL);
            loop {
                if shared.closed {
                    return;
                }
                if !shared.inbox.is_empty() || std::mem::take(&mut shared.poked) {
                    break;
                }
                let at = Instant::now();
                let until = if shared.core.should_park(at) {
                    shared.core.wake_at()
                } else {
                    match slow_until {
                        Some(until) if until > at => Some(until),
                        _ => break,
                    }
                };
                match until {
                    Some(until) => {
                        inner.wake.wait_until(&mut shared, until);
                    }
                    None => inner.wake.wait(&mut shared),
                }
            }
            std::mem::take(&mut shared.inbox)
        };
        let playing = now();
        ready = analysis.sources_ready(&order());
        let tick = {
            let mut shared = inner.shared.lock();
            let at = Instant::now();
            for done in inbox {
                shared.core.on_done(done, at);
            }
            let tick = shared.core.tick(&playing, at, ready);
            *inner.published.write() = shared.core.state();
            tick
        };
        if let Some((kind, seq, id)) = tick.start {
            start_lookup(inner, analysis, order, kind, seq, id);
        }
        if tick.trigger {
            trigger();
        }
        std::thread::sleep(TICK);
    }
}

/// Run one lookup on a helper thread and post its result. A panic in the lookup is a
/// failed lookup.
fn start_lookup(
    inner: &Arc<Inner>,
    analysis: &Arc<AnalysisManager>,
    order: &Order,
    kind: Kind,
    seq: u64,
    id: String,
) {
    let target = Arc::downgrade(inner);
    let analysis = analysis.clone();
    let order = order.clone();
    let lookup_id = id.clone();
    let spawned = std::thread::Builder::new()
        .name("pitch-lookup".into())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let order = order();
                match kind {
                    Kind::Fetch => analysis.fetch(&order, &lookup_id),
                    Kind::Refresh => analysis.refresh(&order, &lookup_id),
                }
            }))
            .unwrap_or(Lookup::Failed);
            post(
                &target,
                Done {
                    kind,
                    seq,
                    id: lookup_id,
                    result,
                },
            );
        });
    if let Err(e) = spawned {
        log::error!("could not start a pitch analysis lookup: {e}");
        inner.push(Done {
            kind,
            seq,
            id,
            result: Lookup::Failed,
        });
    }
}

fn post(target: &Weak<Inner>, done: Done) {
    if let Some(inner) = target.upgrade() {
        inner.push(done);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jukebox::analysis::test_support::{self, Answer, Gate, WAIT};
    use crate::jukebox::model::{Section, Segment};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TICK: Duration = Duration::from_millis(33);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn seg(start: f64, loudness: f64, pitch0: f64) -> Segment {
        let mut pitches = vec![0.0; 12];
        pitches[0] = pitch0;
        Segment {
            start,
            duration: 10.0,
            confidence: 1.0,
            loudness_start: loudness,
            loudness_max: loudness,
            loudness_max_time: 0.0,
            loudness_end: loudness,
            pitches,
            timbre: Vec::new(),
        }
    }

    /// Segment 0 at 0.0 s with pitch 0 at full height and 0 dB, one section with a tempo.
    fn loud() -> AudioAnalysis {
        AudioAnalysis {
            segments: vec![seg(0.0, 0.0, 1.0)],
            sections: vec![Section {
                start: 0.0,
                duration: 10.0,
                tempo: Some(120.0),
                ..Default::default()
            }],
            sections_checked: true,
            ..Default::default()
        }
    }

    fn silent() -> AudioAnalysis {
        AudioAnalysis {
            segments: vec![seg(0.0, -60.0, 1.0)],
            sections_checked: true,
            ..Default::default()
        }
    }

    fn track(id: &str, play: Play, position_s: f64) -> Now {
        Now {
            item: Item::Track(id.into()),
            play,
            position_s,
        }
    }

    fn done(kind: Kind, seq: u64, id: &str, result: Lookup) -> Done {
        Done {
            kind,
            seq,
            id: id.into(),
            result,
        }
    }

    fn is_ready(s: &PitchStatus) -> bool {
        matches!(s, PitchStatus::Ready(_))
    }

    /// A core that has seen "t1" and accepted `a` for it, ticked once at `t0`.
    fn ready_core(a: AudioAnalysis, now: &Now) -> (FeedCore, Instant) {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let tick = core.tick(now, t0, true);
        let (_, seq, _) = tick.start.expect("a fetch starts");
        core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Found(a)), t0);
        (core, t0)
    }

    #[test]
    fn feed_starts_lookup_on_new_track() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let tick = core.tick(&track("t1", Play::Playing, 0.0), t0, true);
        let (kind, _, id) = tick.start.expect("a fetch starts");
        assert_eq!(kind, Kind::Fetch);
        assert_eq!(id, "t1");
        assert_eq!(core.state().status, PitchStatus::Loading);
        assert!(tick.trigger);
    }

    #[test]
    fn feed_ready_moves_bars_on_first_tick() {
        let now = track("t1", Play::Playing, 0.5);
        let (mut core, t0) = ready_core(loud(), &now);
        core.drawn(80, t0);
        let mut at = t0;
        let mut raised = false;
        for _ in 0..10 {
            at += TICK;
            if core.tick(&now, at, true).trigger {
                core.drawn(80, at);
            }
            if core.state().levels[0] > 0.9 {
                raised = true;
                break;
            }
        }
        assert!(raised, "level 0 is {}", core.state().levels[0]);
        assert!(is_ready(&core.state().status));
    }

    #[test]
    fn feed_status_change_triggers() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let now = track("t1", Play::Playing, 0.0);
        let tick = core.tick(&now, t0, true);
        assert!(tick.trigger);
        core.drawn(80, t0);
        let (_, seq, _) = tick.start.unwrap();
        assert!(!core.tick(&now, t0 + TICK, true).trigger);
        core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Missing), t0 + TICK);
        assert_eq!(core.state().status, PitchStatus::NoAnalysis);
        let tick = core.tick(&now, t0 + TICK * 2, true);
        assert!(tick.trigger);
        assert!(tick.start.is_none());
        assert_eq!(core.state().levels, [0.0; 12]);
    }

    #[test]
    fn feed_keeps_triggering_during_silence() {
        let now = track("t1", Play::Playing, 0.5);
        let (mut core, t0) = ready_core(silent(), &now);
        core.drawn(80, t0);
        let mut last = t0;
        let mut at = t0;
        while at < t0 + Duration::from_secs(2) {
            at += TICK;
            if core.tick(&now, at, true).trigger {
                core.drawn(80, at);
                last = at;
            }
            // The keep-alive fires on the first tick at or past 250 ms.
            assert!(
                at - last <= ms(250) + TICK,
                "no trigger for {:?}",
                at - last
            );
            assert!(!core.should_park(at));
        }
        assert_eq!(core.state().levels, [0.0; 12]);
    }

    #[test]
    fn feed_parks_when_hidden() {
        let now = track("t1", Play::Playing, 0.5);
        let (mut core, t0) = ready_core(loud(), &now);
        core.drawn(80, t0);
        let mut at = t0;
        let mut triggers = 0;
        while at < t0 + Duration::from_secs(2) {
            at += TICK;
            if core.tick(&now, at, true).trigger {
                triggers += 1;
            }
        }
        assert!(triggers <= 1, "{triggers} triggers without a draw");
        assert!(!core.should_park(t0 + ms(499)));
        assert!(core.should_park(t0 + ms(500)));
    }

    #[test]
    fn feed_parks_when_paused_and_settled() {
        let now = track("t1", Play::Paused, 0.5);
        let (mut core, t0) = ready_core(loud(), &now);
        core.drawn(80, t0);
        let mut at = t0;
        let mut last_draw = t0;
        // Draw while the bars rise to the held position, then nothing changes.
        for _ in 0..30 {
            at += TICK;
            if core.tick(&now, at, true).trigger {
                core.drawn(80, at);
                last_draw = at;
            }
        }
        let mut triggers = 0;
        for _ in 0..30 {
            at += TICK;
            if core.tick(&now, at, true).trigger {
                triggers += 1;
            }
        }
        assert_eq!(triggers, 0, "a paused, settled feed keeps triggering");
        assert!(core.should_park(last_draw + ms(500)));
        assert!(core.should_park(at));
    }

    #[test]
    fn feed_draw_stops_parking() {
        let paused = track("t1", Play::Paused, 0.5);
        let (mut core, t0) = ready_core(loud(), &paused);
        core.drawn(80, t0);
        let mut at = t0;
        for _ in 0..30 {
            at += TICK;
            if core.tick(&paused, at, true).trigger {
                core.drawn(80, at);
            }
        }
        at += Duration::from_secs(1);
        assert!(core.should_park(at));
        core.drawn(80, at);
        assert!(!core.should_park(at + ms(10)));
        let playing = track("t1", Play::Playing, 0.5);
        assert!(core.tick(&playing, at + TICK, true).trigger);
    }

    #[test]
    fn feed_episode_and_local_file_send_no_lookup() {
        let now = track("t1", Play::Playing, 0.5);
        let (mut core, t0) = ready_core(loud(), &now);
        let mut at = t0;
        for _ in 0..10 {
            at += TICK;
            core.tick(&now, at, true);
        }
        let high = core.state().levels[0];
        assert!(high > 0.9);
        let other = Now {
            item: Item::Other,
            play: Play::Playing,
            position_s: 0.5,
        };
        let mut previous = high;
        for _ in 0..200 {
            at += TICK;
            let tick = core.tick(&other, at, true);
            assert!(tick.start.is_none());
            assert_eq!(core.state().status, PitchStatus::NoAnalysis);
            assert!(core.state().levels[0] <= previous);
            previous = core.state().levels[0];
        }
        assert_eq!(core.state().levels, [0.0; 12]);
    }

    #[test]
    fn feed_waits_for_sources_ready() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let now = track("t1", Play::Playing, 0.0);
        let tick = core.tick(&now, t0, false);
        assert!(tick.start.is_none());
        assert_eq!(core.state().status, PitchStatus::Loading);
        let tick = core.tick(&now, t0 + TICK, true);
        let (kind, _, id) = tick.start.expect("the fetch starts once ready");
        assert_eq!((kind, id.as_str()), (Kind::Fetch, "t1"));
    }

    #[test]
    fn feed_retries_failed_lookups() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let now = track("t1", Play::Playing, 0.0);
        let (_, mut seq, _) = core.tick(&now, t0, true).start.unwrap();
        let mut failed_at = t0 + ms(100);
        for attempt in 1..=3u32 {
            core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Failed), failed_at);
            assert_eq!(core.state().status, PitchStatus::Failed);
            let delay = Duration::from_secs(5) * attempt;
            let early = core.tick(&now, failed_at + delay - ms(1), true);
            assert!(early.start.is_none(), "retry {attempt} started early");
            let tick = core.tick(&now, failed_at + delay, true);
            let (kind, next, id) = tick.start.expect("the retry starts");
            assert_eq!((kind, id.as_str()), (Kind::Fetch, "t1"));
            assert!(next > seq);
            seq = next;
            failed_at += delay + ms(100);
        }
        core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Failed), failed_at);
        assert_eq!(core.state().status, PitchStatus::NoAnalysis);
        let mut at = failed_at;
        while at < failed_at + Duration::from_secs(60) {
            at += ms(500);
            assert!(core.tick(&now, at, true).start.is_none());
        }
    }

    #[test]
    fn feed_one_fetch_at_a_time() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let (_, seq, id) = core
            .tick(&track("t1", Play::Playing, 0.0), t0, true)
            .start
            .unwrap();
        assert_eq!(id, "t1");
        assert!(
            core.tick(&track("t2", Play::Playing, 0.0), t0 + TICK, true)
                .start
                .is_none()
        );
        let t3 = track("t3", Play::Playing, 0.0);
        assert!(core.tick(&t3, t0 + TICK * 2, true).start.is_none());
        core.on_done(
            done(Kind::Fetch, seq, "t1", Lookup::Found(loud())),
            t0 + TICK * 3,
        );
        assert_eq!(core.state().status, PitchStatus::Loading);
        let (kind, _, id) = core.tick(&t3, t0 + TICK * 4, true).start.unwrap();
        assert_eq!((kind, id.as_str()), (Kind::Fetch, "t3"));
        assert!(core.tick(&t3, t0 + TICK * 5, true).start.is_none());
    }

    #[test]
    fn feed_drops_stale_results() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let t1 = track("t1", Play::Playing, 0.0);
        let t2 = track("t2", Play::Playing, 0.0);
        let mut at = t0;
        let (_, seq1, _) = core.tick(&t1, at, true).start.unwrap();
        at += TICK;
        assert!(core.tick(&t2, at, true).start.is_none());
        let first = done(Kind::Fetch, seq1, "t1", Lookup::Found(loud()));
        core.on_done(first.clone(), at);
        assert_eq!(core.state().status, PitchStatus::Loading);
        at += TICK;
        let (_, seq2, id) = core.tick(&t2, at, true).start.unwrap();
        assert_eq!(id, "t2");
        at += TICK;
        assert!(core.tick(&t1, at, true).start.is_none());
        core.on_done(done(Kind::Fetch, seq2, "t2", Lookup::Missing), at);
        at += TICK;
        let (_, seq3, id) = core.tick(&t1, at, true).start.unwrap();
        assert_eq!(id, "t1");
        assert!(seq3 > seq1);
        // The first t1 result, delivered late, carries an old seq.
        core.on_done(first, at);
        assert_eq!(core.state().status, PitchStatus::Loading);
        core.on_done(done(Kind::Fetch, seq3, "t1", Lookup::Missing), at);
        assert_eq!(core.state().status, PitchStatus::NoAnalysis);
    }

    #[test]
    fn feed_refreshes_unchecked_once() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let t1 = track("t1", Play::Playing, 0.5);
        let t2 = track("t2", Play::Playing, 0.5);
        let unchecked = AudioAnalysis {
            sections_checked: false,
            ..loud()
        };
        let mut at = t0;
        let (_, seq, _) = core.tick(&t1, at, true).start.unwrap();
        core.on_done(
            done(Kind::Fetch, seq, "t1", Lookup::Found(unchecked.clone())),
            at,
        );
        assert!(core.state().refreshing);
        let PitchStatus::Ready(before) = core.state().status else {
            panic!("not ready");
        };
        at += TICK;
        let (kind, rseq, id) = core.tick(&t1, at, true).start.expect("a refresh");
        assert_eq!((kind, id.as_str()), (Kind::Refresh, "t1"));
        core.on_done(done(Kind::Refresh, rseq, "t1", Lookup::Found(loud())), at);
        let state = core.state();
        assert!(!state.refreshing);
        let PitchStatus::Ready(after) = state.status else {
            panic!("not ready");
        };
        assert!(!Arc::ptr_eq(&before, &after));
        assert!(after.sections_checked);

        at += TICK;
        let (_, seq, _) = core.tick(&t2, at, true).start.unwrap();
        core.on_done(done(Kind::Fetch, seq, "t2", Lookup::Found(loud())), at);
        at += TICK;
        let (_, seq, id) = core.tick(&t1, at, true).start.unwrap();
        assert_eq!(id, "t1");
        core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Found(unchecked)), at);
        assert!(!core.state().refreshing);
        for _ in 0..10 {
            at += TICK;
            assert!(core.tick(&t1, at, true).start.is_none());
        }
    }

    #[test]
    fn feed_no_second_refresh_after_return() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let t1 = track("t1", Play::Playing, 0.5);
        let t2 = track("t2", Play::Playing, 0.5);
        let unchecked = AudioAnalysis {
            sections_checked: false,
            ..loud()
        };
        let mut at = t0;
        let (_, seq, _) = core.tick(&t1, at, true).start.unwrap();
        core.on_done(
            done(Kind::Fetch, seq, "t1", Lookup::Found(unchecked.clone())),
            at,
        );
        at += TICK;
        let (kind, rseq, _) = core.tick(&t1, at, true).start.expect("a refresh");
        assert_eq!(kind, Kind::Refresh);
        // t1 -> t2 -> t1 while the refresh of t1 still runs.
        at += TICK;
        let (_, seq, _) = core.tick(&t2, at, true).start.unwrap();
        core.on_done(done(Kind::Fetch, seq, "t2", Lookup::Found(loud())), at);
        at += TICK;
        let (kind, seq, _) = core.tick(&t1, at, true).start.unwrap();
        assert_eq!(kind, Kind::Fetch);
        core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Found(unchecked)), at);
        assert!(core.state().refreshing);
        at += TICK;
        assert!(core.tick(&t1, at, true).start.is_none(), "the slot is busy");
        // The first refresh ends and is accepted for the current t1.
        core.on_done(done(Kind::Refresh, rseq, "t1", Lookup::Found(loud())), at);
        assert!(!core.state().refreshing);
        for _ in 0..10 {
            at += TICK;
            assert!(core.tick(&t1, at, true).start.is_none(), "a second refresh");
        }
    }

    /// A core on "t1" whose fetch found an unchecked analysis and whose refresh started,
    /// with its refresh seq.
    fn refreshing_core(t1: &Now) -> (FeedCore, Instant, u64) {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let unchecked = AudioAnalysis {
            sections_checked: false,
            ..loud()
        };
        let (_, seq, _) = core.tick(t1, t0, true).start.unwrap();
        core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Found(unchecked)), t0);
        let (kind, rseq, _) = core.tick(t1, t0, true).start.expect("a refresh");
        assert_eq!(kind, Kind::Refresh);
        (core, t0, rseq)
    }

    #[test]
    fn feed_retries_failed_refresh() {
        let t1 = track("t1", Play::Playing, 0.5);
        let (mut core, t0, mut seq) = refreshing_core(&t1);
        let mut failed_at = t0 + ms(100);
        for attempt in 1..=3u32 {
            core.on_done(done(Kind::Refresh, seq, "t1", Lookup::Failed), failed_at);
            assert!(
                core.state().refreshing,
                "refreshing cleared after {attempt}"
            );
            assert!(is_ready(&core.state().status));
            let delay = Duration::from_secs(5) * attempt;
            let early = core.tick(&t1, failed_at + delay - ms(1), true);
            assert!(
                early.start.is_none(),
                "refresh retry {attempt} started early"
            );
            let tick = core.tick(&t1, failed_at + delay, true);
            let (kind, next, id) = tick.start.expect("the refresh retry starts");
            assert_eq!((kind, id.as_str()), (Kind::Refresh, "t1"));
            assert!(next > seq);
            seq = next;
            failed_at += delay + ms(100);
        }
        core.on_done(done(Kind::Refresh, seq, "t1", Lookup::Failed), failed_at);
        assert!(!core.state().refreshing);
        assert!(is_ready(&core.state().status));
        assert_eq!(core.wake_at(), None);
        let mut at = failed_at;
        while at < failed_at + Duration::from_secs(60) {
            at += ms(500);
            assert!(core.tick(&t1, at, true).start.is_none());
        }
    }

    #[test]
    fn feed_refresh_retry_wakes_parked_feed() {
        let t1 = track("t1", Play::Paused, 0.5);
        let (mut core, t0, seq) = refreshing_core(&t1);
        assert_eq!(core.wake_at(), None);
        let failed_at = t0 + ms(100);
        core.on_done(done(Kind::Refresh, seq, "t1", Lookup::Failed), failed_at);
        let retry_at = failed_at + Duration::from_secs(5);
        assert_eq!(core.wake_at(), Some(retry_at));
        // Never drawn: parked before the retry time, awake from it on.
        assert!(core.should_park(retry_at - ms(1)));
        assert!(!core.should_park(retry_at));
        let (kind, _, _) = core.tick(&t1, retry_at, true).start.expect("the retry");
        assert_eq!(kind, Kind::Refresh);
        assert_eq!(core.wake_at(), None);
    }

    #[test]
    fn feed_replay_keeps_analysis() {
        let playing = track("t1", Play::Playing, 0.5);
        let (mut core, t0) = ready_core(loud(), &playing);
        let mut at = t0;
        for _ in 0..10 {
            at += TICK;
            core.tick(&playing, at, true);
        }
        assert!(is_ready(&core.state().status));
        let stopped = track("t1", Play::Stopped, 0.0);
        let mut ticks = 0;
        while core.state().status != PitchStatus::NotPlaying {
            at += TICK;
            assert!(core.tick(&stopped, at, true).start.is_none());
            ticks += 1;
            assert!(ticks < 1000, "never reached NotPlaying");
        }
        at += TICK;
        assert!(core.tick(&playing, at, true).start.is_none());
        assert!(is_ready(&core.state().status));
    }

    #[test]
    fn feed_does_not_park_while_fetch_wanted() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        core.drawn(80, t0);
        let now = track("t1", Play::Paused, 0.0);
        let mut at = t0;
        while at < t0 + ms(600) {
            at += TICK;
            assert!(core.tick(&now, at, false).start.is_none());
        }
        assert_eq!(core.state().status, PitchStatus::Loading);
        assert!(
            !core.should_park(at),
            "parked while the fetch waits for the sources"
        );
        // A fetch slot in use with a newer track pending also keeps the feed awake.
        let (_, _, id) = core.tick(&now, at, true).start.unwrap();
        assert_eq!(id, "t1");
        assert!(
            core.should_park(at),
            "a running fetch alone does not keep it awake"
        );
        let t2 = track("t2", Play::Paused, 0.0);
        assert!(core.tick(&t2, at + TICK, true).start.is_none());
        assert!(!core.should_park(at + TICK));
    }

    #[test]
    fn feed_wake_at_follows_retry() {
        let t0 = Instant::now();
        let mut core = FeedCore::new();
        let now = track("t1", Play::Paused, 0.0);
        assert_eq!(core.wake_at(), None);
        let (_, seq, _) = core.tick(&now, t0, true).start.unwrap();
        let failed_at = t0 + ms(100);
        core.on_done(done(Kind::Fetch, seq, "t1", Lookup::Failed), failed_at);
        let retry_at = failed_at + Duration::from_secs(5);
        assert_eq!(core.wake_at(), Some(retry_at));
        // Parked before the retry time, awake from it on.
        assert!(core.should_park(retry_at - ms(1)));
        assert!(!core.should_park(retry_at));
        assert!(core.tick(&now, retry_at, true).start.is_some());
        assert_eq!(core.wake_at(), None);
    }

    #[test]
    fn feed_starts_parked() {
        let t0 = Instant::now();
        let core = FeedCore::new();
        // Parked from the start: the thread does not tick, so no track is seen and no
        // lookup is wanted until a draw.
        assert!(core.should_park(t0));
        assert_eq!(core.wake_at(), None);
        assert!(!core.want_fetch);
        assert_eq!(core.state().status, PitchStatus::NotPlaying);
        // The first draw wakes it, and its first tick starts the lookup and triggers.
        let mut core = core;
        core.drawn(80, t0);
        assert!(!core.should_park(t0));
        let tick = core.tick(&track("t1", Play::Playing, 0.0), t0, true);
        assert!(tick.start.is_some());
        assert!(tick.trigger);
    }

    // Thread tests.

    struct Rig {
        now: Arc<Mutex<Now>>,
        triggers: Arc<AtomicUsize>,
        /// Calls of the feed's `now`, one per tick.
        ticks: Arc<AtomicUsize>,
        feed: Arc<PitchFeed>,
    }

    fn rig(mgr: AnalysisManager, start: Now) -> Rig {
        rig_with(mgr, start, &["gate"], FeedCore::new())
    }

    /// A feed over `mgr` with the source order `order`, running `core`, drawn once as the
    /// view does when it opens.
    fn rig_with(mgr: AnalysisManager, start: Now, order: &[&str], core: FeedCore) -> Rig {
        let rig = hidden_rig(mgr, start, order, core);
        rig.feed.note_drawn(80);
        rig
    }

    /// [rig_with] without the first draw: the Pitch view was never opened.
    fn hidden_rig(mgr: AnalysisManager, start: Now, order: &[&str], core: FeedCore) -> Rig {
        let now = Arc::new(Mutex::new(start));
        let triggers = Arc::new(AtomicUsize::new(0));
        let ticks = Arc::new(AtomicUsize::new(0));
        let order: Vec<String> = order.iter().map(|s| s.to_string()).collect();
        let feed = {
            let now = now.clone();
            let triggers = triggers.clone();
            let ticks = ticks.clone();
            PitchFeed::spawn_core(
                core,
                Box::new(move || {
                    ticks.fetch_add(1, Ordering::SeqCst);
                    now.lock().clone()
                }),
                Arc::new(mgr),
                Box::new(move || order.clone()),
                Box::new(move || {
                    triggers.fetch_add(1, Ordering::SeqCst);
                }),
            )
        };
        Rig {
            now,
            triggers,
            ticks,
            feed,
        }
    }

    impl Rig {
        fn count(&self) -> usize {
            self.triggers.load(Ordering::SeqCst)
        }

        /// Act as the UI for up to `limit`: draw once after each trigger past `seen`, a
        /// trigger count the caller read before its last draw, so a trigger that the draw
        /// caused before this call is still answered. True as soon as `done` holds.
        fn draw_until(
            &self,
            mut seen: usize,
            limit: Duration,
            mut done: impl FnMut(&Self) -> bool,
        ) -> bool {
            let deadline = Instant::now() + limit;
            while Instant::now() < deadline {
                if done(self) {
                    return true;
                }
                let count = self.count();
                if count > seen {
                    seen = count;
                    self.feed.note_drawn(80);
                }
                std::thread::sleep(ms(5));
            }
            done(self)
        }
    }

    #[test]
    fn thread_wakes_for_parked_result() {
        let (gate, handles) = Gate::gated("gate", Answer::Analysis(loud()));
        let mgr = test_support::manager_over("pitch-feed-wake", vec![Box::new(gate)]);
        let rig = rig(mgr, track("t1", Play::Paused, 0.5));
        handles
            .entered
            .recv_timeout(WAIT)
            .expect("the fetch reaches the source");
        // The first trigger shows `Loading`; the UI draws it once.
        assert!(rig.draw_until(0, WAIT, |r| r.count() >= 1));
        rig.feed.note_drawn(80);
        std::thread::sleep(ms(700));
        let parked = rig.count();
        handles.release.send(()).unwrap();
        let woke = rig.draw_until(parked, Duration::from_secs(2), |r| {
            r.count() > parked && is_ready(&r.feed.state().status)
        });
        assert!(woke, "status {:?}", rig.feed.state().status);
    }

    #[test]
    fn thread_resumes_after_pause() {
        // Pitch 0 sounds from 1.0 s on; paused at 0.0 s the bars are empty.
        let a = AudioAnalysis {
            segments: vec![seg(1.0, 0.0, 1.0)],
            sections_checked: true,
            ..Default::default()
        };
        let gate = Gate::new("gate", Answer::None);
        let mgr = test_support::manager_over("pitch-feed-resume", vec![Box::new(gate)]);
        test_support::seed(&mgr, "t1", &a);
        let rig = rig(mgr, track("t1", Play::Paused, 0.0));
        assert!(rig.draw_until(0, WAIT, |r| is_ready(&r.feed.state().status)));
        // Stop drawing so the feed parks.
        std::thread::sleep(ms(700));
        assert_eq!(rig.feed.state().levels[0], 0.0);
        let before = rig.count();
        *rig.now.lock() = track("t1", Play::Playing, 1.5);
        rig.feed.note_drawn(80);
        let resumed = rig.draw_until(before, Duration::from_secs(1), |r| {
            r.count() >= before + 2 && r.feed.state().levels[0] > 0.5
        });
        assert!(
            resumed,
            "triggers {} -> {}, level 0 {}",
            before,
            rig.count(),
            rig.feed.state().levels[0]
        );
    }

    #[test]
    fn thread_retries_while_parked_and_paused() {
        // "a" always fails and holds each call until released; "b" answers once it is
        // switched on, which the test does while the retry is held at "a".
        let (failing, a_calls) = Gate::gated("a", Answer::Error);
        let calls = failing.calls.clone();
        let late = Gate::new("b", Answer::Analysis(loud()));
        let late_on = late.enabled.clone();
        late_on.store(false, Ordering::SeqCst);
        let mgr =
            test_support::manager_over("pitch-feed-retry", vec![Box::new(failing), Box::new(late)]);
        let mut core = FeedCore::new();
        core.retry.delay = ms(1500);
        let rig = rig_with(mgr, track("t1", Play::Paused, 0.5), &["a", "b"], core);
        a_calls.entered.recv_timeout(WAIT).expect("the first fetch");
        a_calls.release.send(()).unwrap();
        assert!(rig.draw_until(0, WAIT, |r| r.feed.state().status == PitchStatus::Failed));
        // No more draws: paused on `Failed` nothing triggers, so the feed parks about
        // 500 ms after the last draw, well before the retry is due, and the retry wakes it.
        a_calls.entered.recv_timeout(WAIT).expect("the retry");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        late_on.store(true, Ordering::SeqCst);
        a_calls.release.send(()).unwrap();
        let before = rig.count();
        let retried = rig.draw_until(before, WAIT, |r| is_ready(&r.feed.state().status));
        assert!(retried, "status {:?}", rig.feed.state().status);
    }

    #[test]
    fn thread_hidden_feed_makes_no_lookup() {
        let gate = Gate::new("gate", Answer::Analysis(loud()));
        let calls = gate.calls.clone();
        let mgr = test_support::manager_over("pitch-feed-hidden", vec![Box::new(gate)]);
        let rig = hidden_rig(
            mgr,
            track("t1", Play::Playing, 0.5),
            &["gate"],
            FeedCore::new(),
        );
        std::thread::sleep(ms(300));
        assert_eq!(rig.ticks.load(Ordering::SeqCst), 0, "a hidden feed ticked");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "a hidden feed looked up");
        assert_eq!(rig.count(), 0);
        rig.feed.note_drawn(80);
        assert!(rig.draw_until(0, WAIT, |r| is_ready(&r.feed.state().status)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn feed_waits_slowly_while_sources_not_ready() {
        let gate = Gate::new("gate", Answer::Analysis(loud()));
        let on = gate.enabled.clone();
        on.store(false, Ordering::SeqCst);
        let mgr = test_support::manager_over("pitch-feed-slow", vec![Box::new(gate)]);
        let rig = rig(mgr, track("t1", Play::Paused, 0.5));
        // Let the first tick see the track and the sources not ready, then stop drawing.
        std::thread::sleep(ms(100));
        assert_eq!(rig.feed.state().status, PitchStatus::Loading);
        let before = rig.ticks.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_secs(2));
        let ticks = rig.ticks.load(Ordering::SeqCst) - before;
        assert!(
            ticks <= 4,
            "{ticks} ticks in 2 s while the sources are not ready"
        );
        assert!(ticks >= 1, "no check of the sources in 2 s");
        // A draw still wakes it at once, and it fetches once the sources are ready.
        on.store(true, Ordering::SeqCst);
        let seen = rig.count();
        rig.feed.note_drawn(80);
        assert!(rig.draw_until(seen, WAIT, |r| is_ready(&r.feed.state().status)));
    }
}
