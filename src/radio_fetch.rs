//! One background fetch per key, joinable while it runs.
//!
//! A fetch is keyed by its seed uri. `open` either attaches a new view to the fetch for
//! that key that is in flight, or starts `run` on a thread named "radio". Every view
//! holds the fetch's shared slot and reads the outcome from it without taking it out.
//!
//! The registry maps a key to the slot of the fetch in flight. The thread holds its
//! slot strongly for as long as it runs, so a fetch whose views were all closed can
//! still be attached to while it is inside a call. `wanted()` (handed to `run`) is the
//! only place that decides "nobody is attached, so stop": it does that under the
//! registry lock and removes the fetch's own entry there and then, so a press either
//! attaches before that decision or finds no entry and starts a new fetch.
//!
//! Lock order: registry lock, then slot lock. No lock is held while `run` executes.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;

use crate::model::playlist::Playlist;
use crate::model::track::Track;

/// What a fetch ended with. Views read it with `Attached::outcome`.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug)]
pub enum Outcome {
    Playlist(Playlist),
    Tracks { title: String, tracks: Vec<Track> },
    Nothing,
    Failed,
}

/// The state one fetch shares with its views.
struct Slot {
    /// `None` while the fetch runs, and for good if the fetch was dropped.
    outcome: Option<Outcome>,
    /// Views attached to the fetch. Changed only through `open` (under the registry
    /// lock) and `Attached::drop`.
    attached: usize,
}

type SlotRef = Arc<Mutex<Slot>>;

/// The map from key to the slot of the fetch in flight. A cheap handle: clones share
/// one map.
#[derive(Clone)]
pub struct Registry {
    inner: Arc<Mutex<HashMap<String, SlotRef>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

/// A view's hold on a fetch. Dropping it detaches the view.
pub struct Attached {
    slot: SlotRef,
}

impl Attached {
    /// The outcome once the fetch has ended with one, else `None`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn outcome(&self) -> Option<Outcome> {
        self.slot.lock().outcome.clone()
    }
}

/// Attach to the fetch for `key` if one is in flight, else start `run` on a thread named
/// "radio". `key` None: never registered. `run` gets `wanted`; `None` from it means
/// dropped (no outcome). `run` should return `None` only after `wanted()` has returned
/// false: a `None` while views are still attached is turned into `Failed`.
///
/// `redraw` is called at most once per fetch and never on the caller's thread: normally
/// on the fetch thread after the outcome is written, or from that thread while it is
/// unwinding (the fetch panicked; a panic in `redraw` there is caught). If the thread
/// cannot be spawned, the outcome is `Failed` and `redraw` is not called at all: the
/// returned view reads `Failed` on its first draw.
#[cfg_attr(not(test), allow(dead_code))]
pub fn open(
    registry: &Registry,
    key: Option<String>,
    run: impl FnOnce(&dyn Fn() -> bool) -> Option<Outcome> + Send + 'static,
    redraw: impl Fn() + Send + 'static,
) -> Attached {
    open_with(registry, key, run, redraw, |thread| {
        std::thread::Builder::new()
            .name("radio".to_string())
            .spawn(thread)
            .map(|_| ())
    })
}

/// `open` with the thread start as a parameter, so a test can make it fail. `spawn` must
/// either start the closure on a new thread or drop it unrun and return an error (as
/// `std::thread::Builder::spawn` does).
fn open_with(
    registry: &Registry,
    key: Option<String>,
    run: impl FnOnce(&dyn Fn() -> bool) -> Option<Outcome> + Send + 'static,
    redraw: impl Fn() + Send + 'static,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) -> Attached {
    let slot = {
        let mut map = registry.inner.lock();
        if let Some(existing) = key.as_ref().and_then(|k| map.get(k)) {
            // Under the registry lock: `wanted()` of this fetch cannot decide "stop"
            // between this check and the count going up.
            existing.lock().attached += 1;
            return Attached {
                slot: existing.clone(),
            };
        }
        let slot: SlotRef = Arc::new(Mutex::new(Slot {
            outcome: None,
            attached: 1,
        }));
        if let Some(k) = &key {
            map.insert(k.clone(), slot.clone());
        }
        slot
    };

    let view = Attached { slot: slot.clone() };
    // Built before the spawn and moved into the thread: if the spawn fails, the closure is
    // dropped unrun and the guard ends the fetch as `Failed` (without a redraw, since
    // `started` is false), so no view stays in Loading.
    let end = End {
        registry: registry.clone(),
        key,
        slot,
        redraw,
        started: false,
        done: false,
    };
    let spawned = spawn(Box::new(move || {
        let mut end = end;
        end.started = true;
        let outcome = {
            let still = Cell::new(true);
            let wanted = || end.wanted(&still);
            run(&wanted)
        };
        end.finish(outcome);
    }));
    if let Err(e) = spawned {
        log::error!("radio: could not start the fetch thread: {e}");
    }
    view
}

/// The fetch thread's own handle on its entry and slot. Its `Drop` is the panic guard:
/// unless `finish` ran, it writes `Failed`, removes the entry and, if the thread had
/// started, asks for a redraw.
struct End<R: Fn()> {
    registry: Registry,
    key: Option<String>,
    slot: SlotRef,
    redraw: R,
    /// Set first thing on the fetch thread. False in the guard means the spawn failed and
    /// the guard runs on the caller's thread, where `redraw` must not be called.
    started: bool,
    done: bool,
}

impl<R: Fn()> End<R> {
    /// Is any view attached? At zero, removes this fetch's own entry under the registry
    /// lock and answers false from then on (`still` remembers that).
    fn wanted(&self, still: &Cell<bool>) -> bool {
        if !still.get() {
            return false;
        }
        let mut map = self.registry.inner.lock();
        let attached = self.slot.lock().attached;
        if attached == 0 {
            self.remove_own_entry(&mut map);
            still.set(false);
            return false;
        }
        true
    }

    /// Removes the entry for the key only if it still is this fetch's slot.
    fn remove_own_entry(&self, map: &mut HashMap<String, SlotRef>) {
        if let Some(k) = &self.key
            && map.get(k).is_some_and(|s| Arc::ptr_eq(s, &self.slot))
        {
            map.remove(k);
        }
    }

    /// Normal end: outcome, then own entry removed, then redraw. Outcome and removal
    /// happen under one registry lock, so no view can attach between the check of a
    /// `None` and the removal. A `None` while views are attached becomes `Failed`.
    fn finish(mut self, outcome: Option<Outcome>) {
        let mut stranded = false;
        {
            let mut map = self.registry.inner.lock();
            {
                let mut slot = self.slot.lock();
                match outcome {
                    Some(outcome) => slot.outcome = Some(outcome),
                    None if slot.attached > 0 => {
                        slot.outcome = Some(Outcome::Failed);
                        stranded = true;
                    }
                    None => {}
                }
            }
            self.remove_own_entry(&mut map);
        }
        if stranded {
            log::warn!("radio: a fetch ended without an outcome while a view waited for it");
        }
        // Set before the redraw: a panic in `redraw` must not overwrite the outcome.
        self.done = true;
        (self.redraw)();
    }
}

impl<R: Fn()> Drop for End<R> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        // No unwrap here: parking_lot locks do not poison and cannot fail.
        self.slot.lock().outcome = Some(Outcome::Failed);
        self.remove_own_entry(&mut self.registry.inner.lock());
        if !self.started {
            return;
        }
        if std::thread::panicking() {
            // A panic escaping a drop during unwind aborts the process: contain it.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.redraw)()));
        } else {
            (self.redraw)();
        }
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut slot = self.slot.lock();
        slot.attached = slot.attached.saturating_sub(1);
    }
}

/// The registry used by the app. Tests use their own `Registry::new()`.
#[allow(dead_code)]
pub fn registry() -> Registry {
    static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);
    REGISTRY.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;

    /// Upper bound for every wait, so a broken fetch fails the test instead of hanging it.
    const WAIT: Duration = Duration::from_secs(5);

    type Run = Box<dyn FnOnce(&dyn Fn() -> bool) -> Option<Outcome> + Send + 'static>;

    fn tracks(title: &str) -> Outcome {
        Outcome::Tracks {
            title: title.to_string(),
            tracks: Vec::new(),
        }
    }

    fn playlist(id: &str) -> Outcome {
        Outcome::Playlist(Playlist {
            id: id.to_string(),
            name: "Radio".to_string(),
            owner_id: "spotify".to_string(),
            owner_name: None,
            snapshot_id: String::new(),
            num_tracks: 0,
            tracks: None,
            collaborative: false,
            cover_url: None,
            tracks_unknown: false,
            web_loaded: false,
        })
    }

    /// A comparable text for an outcome (the model types have no `PartialEq`).
    fn describe(outcome: Option<Outcome>) -> String {
        match outcome {
            None => "none".to_string(),
            Some(Outcome::Playlist(p)) => format!("playlist:{}", p.id),
            Some(Outcome::Tracks { title, tracks }) => format!("tracks:{title}:{}", tracks.len()),
            Some(Outcome::Nothing) => "nothing".to_string(),
            Some(Outcome::Failed) => "failed".to_string(),
        }
    }

    /// A redraw callback that reports each call on a channel.
    fn redraw_signal() -> (impl Fn() + Send + 'static, Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        (
            move || {
                let _ = tx.send(());
            },
            rx,
        )
    }

    fn gate() -> (Sender<()>, Receiver<()>) {
        mpsc::channel()
    }

    /// True if the `run` that owns this gate's receiver was dropped without being started.
    /// A started `run` keeps the receiver alive until it returns, and it cannot return
    /// before the gate opens.
    fn never_started(gate: &Sender<()>) -> bool {
        gate.send(()).is_err()
    }

    /// Like a real fetch: counts the start, waits inside "the call" until the gate opens,
    /// then ends as dropped if nobody wants it, else with `outcome`.
    fn fetch(runs: &Arc<AtomicUsize>, gate: Receiver<()>, outcome: Outcome) -> Run {
        let runs = runs.clone();
        Box::new(move |wanted: &dyn Fn() -> bool| {
            runs.fetch_add(1, Ordering::SeqCst);
            gate.recv_timeout(WAIT).expect("gate never opened");
            if !wanted() {
                return None;
            }
            Some(outcome)
        })
    }

    /// A fetch whose views are gone after the first call: counts the start, waits on
    /// `first`, reports `wanted()` on `report`, waits on `second`, then ends with
    /// `end` (None: panic).
    fn two_step(
        runs: &Arc<AtomicUsize>,
        first: Receiver<()>,
        report: Sender<bool>,
        second: Receiver<()>,
        end: Option<Option<Outcome>>,
    ) -> Run {
        let runs = runs.clone();
        Box::new(move |wanted: &dyn Fn() -> bool| {
            runs.fetch_add(1, Ordering::SeqCst);
            first.recv_timeout(WAIT).expect("first gate never opened");
            let _ = report.send(wanted());
            second.recv_timeout(WAIT).expect("second gate never opened");
            match end {
                Some(outcome) => outcome,
                None => panic!("test panic in the fetch"),
            }
        })
    }

    /// A fetch that panics once the gate opens.
    fn panicking_fetch(gate: Receiver<()>) -> Run {
        Box::new(move |_wanted: &dyn Fn() -> bool| {
            gate.recv_timeout(WAIT).expect("gate never opened");
            panic!("test panic in the fetch");
        })
    }

    fn has_entry(registry: &Registry, key: &str) -> bool {
        registry.inner.lock().contains_key(key)
    }

    fn entry_is(registry: &Registry, key: &str, view: &Attached) -> bool {
        registry
            .inner
            .lock()
            .get(key)
            .is_some_and(|slot| Arc::ptr_eq(slot, &view.slot))
    }

    fn key() -> Option<String> {
        Some("spotify:track:seed".to_string())
    }

    const KEY: &str = "spotify:track:seed";

    #[test]
    fn a_second_open_of_the_same_key_starts_no_second_fetch() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let (gate_b, gate_b_rx) = gate();
        let (redraw, redrawn) = redraw_signal();
        let (redraw_b, _redrawn_b) = redraw_signal();

        let a = open(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, playlist("p1")),
            redraw,
        );
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, playlist("p2")),
            redraw_b,
        );
        assert!(never_started(&gate_b));

        gate_a.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(describe(a.outcome()), "playlist:p1");
        assert_eq!(describe(b.outcome()), "playlist:p1");
    }

    #[test]
    fn closing_the_only_view_makes_wanted_false() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (first, first_rx) = gate();
        let (second, second_rx) = gate();
        let (report, reported) = mpsc::channel();
        let (redraw, redrawn) = redraw_signal();

        let a = open(
            &registry,
            key(),
            two_step(&runs, first_rx, report, second_rx, Some(None)),
            redraw,
        );
        drop(a);
        first.send(()).unwrap();
        assert!(!reported.recv_timeout(WAIT).unwrap());
        assert!(!has_entry(&registry, KEY));

        second.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
    }

    #[test]
    fn closing_one_of_two_views_keeps_wanted_true() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (first, first_rx) = gate();
        let (second, second_rx) = gate();
        let (report, reported) = mpsc::channel();
        let (redraw, redrawn) = redraw_signal();
        let (redraw_b, _redrawn_b) = redraw_signal();
        let (gate_b, gate_b_rx) = gate();

        let a = open(
            &registry,
            key(),
            two_step(
                &runs,
                first_rx,
                report,
                second_rx,
                Some(Some(Outcome::Nothing)),
            ),
            redraw,
        );
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );
        assert!(never_started(&gate_b));
        drop(a);

        first.send(()).unwrap();
        assert!(reported.recv_timeout(WAIT).unwrap());
        assert!(entry_is(&registry, KEY, &b));

        second.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert_eq!(describe(b.outcome()), "nothing");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_entry_is_gone_after_the_fetch_ends() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let (redraw, redrawn) = redraw_signal();

        let a = open(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
        );
        assert!(entry_is(&registry, KEY, &a));

        gate_a.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert!(!has_entry(&registry, KEY));
        assert_eq!(describe(a.outcome()), "tracks:a:0");
    }

    #[test]
    fn a_reopen_during_the_call_attaches_to_the_same_fetch() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let (gate_b, gate_b_rx) = gate();
        let (redraw, redrawn) = redraw_signal();
        let (redraw_b, _redrawn_b) = redraw_signal();

        let a = open(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
        );
        drop(a);
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );
        assert!(never_started(&gate_b));

        gate_a.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(describe(b.outcome()), "tracks:a:0");
    }

    #[test]
    fn an_open_after_the_fetch_ended_starts_a_new_one() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let (gate_b, gate_b_rx) = gate();
        let (redraw, redrawn) = redraw_signal();
        let (redraw_b, redrawn_b) = redraw_signal();

        let a = open(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
        );
        gate_a.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();

        // The earlier view is still open; the new press starts a new fetch all the same.
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );
        gate_b.send(()).unwrap();
        redrawn_b.recv_timeout(WAIT).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(describe(a.outcome()), "tracks:a:0");
        assert_eq!(describe(b.outcome()), "tracks:b:0");
    }

    #[test]
    fn a_fetch_without_a_key_is_not_registered() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let (gate_b, gate_b_rx) = gate();
        let (redraw, redrawn) = redraw_signal();
        let (redraw_b, redrawn_b) = redraw_signal();

        let a = open(
            &registry,
            None,
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
        );
        let b = open(
            &registry,
            None,
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );
        assert!(registry.inner.lock().is_empty());

        gate_a.send(()).unwrap();
        gate_b.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        redrawn_b.recv_timeout(WAIT).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(describe(a.outcome()), "tracks:a:0");
        assert_eq!(describe(b.outcome()), "tracks:b:0");
    }

    #[test]
    fn a_dropped_fetch_leaves_no_outcome_and_no_entry() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let (redraw, redrawn) = redraw_signal();

        let a = open(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
        );
        let slot = a.slot.clone();
        drop(a);

        gate_a.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert!(slot.lock().outcome.is_none());
        assert!(!has_entry(&registry, KEY));
    }

    #[test]
    fn a_none_while_a_view_is_attached_becomes_failed() {
        let registry = Registry::new();
        let (gate_a, gate_a_rx) = gate();
        let holder: Arc<Mutex<Option<Attached>>> = Arc::new(Mutex::new(None));
        let (seen_tx, seen) = mpsc::channel();

        let redraw = {
            let holder = holder.clone();
            let registry = registry.clone();
            move || {
                let outcome = holder.lock().as_ref().and_then(Attached::outcome);
                let _ = seen_tx.send((describe(outcome), has_entry(&registry, KEY)));
            }
        };
        // Returns None without ever asking `wanted`.
        let run = move |_wanted: &dyn Fn() -> bool| -> Option<Outcome> {
            gate_a_rx.recv_timeout(WAIT).expect("gate never opened");
            None
        };
        let a = open(&registry, key(), run, redraw);
        *holder.lock() = Some(a);

        gate_a.send(()).unwrap();
        let (outcome, entry) = seen.recv_timeout(WAIT).unwrap();
        assert_eq!(outcome, "failed");
        assert!(!entry);
    }

    #[test]
    fn a_view_attached_after_the_last_wanted_gets_failed_on_a_none() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (first, first_rx) = gate();
        let (second, second_rx) = gate();
        let (report, reported) = mpsc::channel();
        let (redraw, redrawn) = redraw_signal();
        let (gate_b, gate_b_rx) = gate();
        let (redraw_b, _redrawn_b) = redraw_signal();

        let a = open(
            &registry,
            key(),
            two_step(&runs, first_rx, report, second_rx, Some(None)),
            redraw,
        );
        first.send(()).unwrap();
        assert!(reported.recv_timeout(WAIT).unwrap());

        // After the last `wanted() == true`, before `run` returns None.
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );
        assert!(never_started(&gate_b));
        drop(a);

        second.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert_eq!(describe(b.outcome()), "failed");
        assert!(!has_entry(&registry, KEY));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_fetch_whose_thread_cannot_start_fails_without_a_redraw() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (_gate_a, gate_a_rx) = gate();
        let (redraw, redrawn) = redraw_signal();

        // Behaves like a failed `Builder::spawn`: the closure is dropped unrun.
        let a = open_with(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
            |thread| {
                drop(thread);
                Err(std::io::Error::other("no thread"))
            },
        );
        assert_eq!(describe(a.outcome()), "failed");
        assert!(!has_entry(&registry, KEY));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        // The redraw closure is already gone, and it was never called.
        assert!(matches!(
            redrawn.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn a_press_after_wanted_was_false_starts_a_new_fetch_and_gets_an_outcome() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (first, first_rx) = gate();
        let (second, second_rx) = gate();
        let (report, reported) = mpsc::channel();
        let (redraw, redrawn) = redraw_signal();
        let (gate_b, gate_b_rx) = gate();
        let (redraw_b, redrawn_b) = redraw_signal();

        let a = open(
            &registry,
            key(),
            two_step(&runs, first_rx, report, second_rx, Some(None)),
            redraw,
        );
        drop(a);
        first.send(()).unwrap();
        assert!(!reported.recv_timeout(WAIT).unwrap());

        // The old fetch is still inside its second call.
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );
        assert!(entry_is(&registry, KEY, &b));
        gate_b.send(()).unwrap();
        redrawn_b.recv_timeout(WAIT).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(describe(b.outcome()), "tracks:b:0");

        second.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
    }

    #[test]
    fn an_old_fetch_ending_keeps_a_newer_entry() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (first, first_rx) = gate();
        let (second, second_rx) = gate();
        let (report, reported) = mpsc::channel();
        let (redraw, redrawn) = redraw_signal();
        let (gate_b, gate_b_rx) = gate();
        let (redraw_b, redrawn_b) = redraw_signal();
        let (gate_c, gate_c_rx) = gate();
        let (redraw_c, _redrawn_c) = redraw_signal();

        let a = open(
            &registry,
            key(),
            two_step(&runs, first_rx, report, second_rx, Some(None)),
            redraw,
        );
        drop(a);
        first.send(()).unwrap();
        assert!(!reported.recv_timeout(WAIT).unwrap());
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );

        // The old fetch ends while the new one is in flight.
        second.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert!(entry_is(&registry, KEY, &b));

        let c = open(
            &registry,
            key(),
            fetch(&runs, gate_c_rx, tracks("c")),
            redraw_c,
        );
        assert!(never_started(&gate_c));
        gate_b.send(()).unwrap();
        redrawn_b.recv_timeout(WAIT).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(describe(b.outcome()), "tracks:b:0");
        assert_eq!(describe(c.outcome()), "tracks:b:0");
    }

    #[test]
    fn a_panic_while_another_fetch_holds_the_key_keeps_that_entry() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (first, first_rx) = gate();
        let (second, second_rx) = gate();
        let (report, reported) = mpsc::channel();
        let (redraw, redrawn) = redraw_signal();
        let (gate_b, gate_b_rx) = gate();
        let (redraw_b, redrawn_b) = redraw_signal();
        let (gate_c, gate_c_rx) = gate();
        let (redraw_c, _redrawn_c) = redraw_signal();

        let a = open(
            &registry,
            key(),
            two_step(&runs, first_rx, report, second_rx, None),
            redraw,
        );
        let slot_a = a.slot.clone();
        drop(a);
        first.send(()).unwrap();
        assert!(!reported.recv_timeout(WAIT).unwrap());
        let b = open(
            &registry,
            key(),
            fetch(&runs, gate_b_rx, tracks("b")),
            redraw_b,
        );

        // The old fetch panics while the new one is in flight.
        second.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert_eq!(describe(slot_a.lock().outcome.clone()), "failed");
        assert!(entry_is(&registry, KEY, &b));

        let c = open(
            &registry,
            key(),
            fetch(&runs, gate_c_rx, tracks("c")),
            redraw_c,
        );
        assert!(never_started(&gate_c));
        gate_b.send(()).unwrap();
        redrawn_b.recv_timeout(WAIT).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(describe(c.outcome()), "tracks:b:0");
    }

    #[test]
    fn a_panic_in_the_fetch_leaves_failed_and_no_entry() {
        let registry = Registry::new();
        let (gate_a, gate_a_rx) = gate();
        let holder: Arc<Mutex<Option<Attached>>> = Arc::new(Mutex::new(None));
        let (seen_tx, seen) = mpsc::channel();

        // Read from inside the redraw, so a redraw before the write would be caught.
        let redraw = {
            let holder = holder.clone();
            let registry = registry.clone();
            move || {
                let outcome = holder.lock().as_ref().and_then(Attached::outcome);
                let _ = seen_tx.send((describe(outcome), has_entry(&registry, KEY)));
            }
        };
        let a = open(&registry, key(), panicking_fetch(gate_a_rx), redraw);
        *holder.lock() = Some(a);

        gate_a.send(()).unwrap();
        let (outcome, entry) = seen.recv_timeout(WAIT).unwrap();
        assert_eq!(outcome, "failed");
        assert!(!entry);
    }

    #[test]
    fn a_redraw_that_panics_in_the_guard_does_not_abort() {
        let registry = Registry::new();
        let (gate_a, gate_a_rx) = gate();
        let (called_tx, called) = mpsc::channel();
        let (dropped_tx, dropped) = mpsc::channel();

        /// Reports its drop: the guard's fields are dropped only after its `drop` returned.
        struct OnDrop(Sender<()>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let on_drop = OnDrop(dropped_tx);
        let redraw = move || {
            let _keep = &on_drop;
            let _ = called_tx.send(());
            panic!("test panic in the redraw");
        };
        let a = open(&registry, key(), panicking_fetch(gate_a_rx), redraw);

        gate_a.send(()).unwrap();
        called.recv_timeout(WAIT).unwrap();
        // The guard returned from the panicking redraw and the thread went on unwinding.
        dropped.recv_timeout(WAIT).unwrap();
        assert_eq!(describe(a.outcome()), "failed");
        assert!(!has_entry(&registry, KEY));
    }

    #[test]
    fn redraw_runs_after_the_outcome_is_readable() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let holder: Arc<Mutex<Option<Attached>>> = Arc::new(Mutex::new(None));
        let (seen_tx, seen) = mpsc::channel();

        let redraw = {
            let holder = holder.clone();
            let registry = registry.clone();
            move || {
                let outcome = holder.lock().as_ref().and_then(Attached::outcome);
                let _ = seen_tx.send((describe(outcome), has_entry(&registry, KEY)));
            }
        };
        let a = open(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
        );
        *holder.lock() = Some(a);

        gate_a.send(()).unwrap();
        let (outcome, entry) = seen.recv_timeout(WAIT).unwrap();
        assert_eq!(outcome, "tracks:a:0");
        assert!(!entry);
    }

    #[test]
    fn open_returns_before_the_fetch_finishes() {
        let registry = Registry::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let (gate_a, gate_a_rx) = gate();
        let (redraw, redrawn) = redraw_signal();

        let a = open(
            &registry,
            key(),
            fetch(&runs, gate_a_rx, tracks("a")),
            redraw,
        );
        assert_eq!(describe(a.outcome()), "none");

        gate_a.send(()).unwrap();
        redrawn.recv_timeout(WAIT).unwrap();
        assert_eq!(describe(a.outcome()), "tracks:a:0");
    }
}
