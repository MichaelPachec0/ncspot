//! A view that loads on first show: its first `layout` starts a background fetch and
//! shows `Loading...`; once the fetch ends it shows the view built from the result, or
//! a text when there is nothing to show or the fetch failed.
//!
//! Each fetch has its own result slot, shared with its thread only; the view takes the
//! result out of it in `layout`. No lock is held while `fetch`, `build` or `redraw` runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cursive::direction::Direction;
use cursive::event::{AnyCb, Event, EventResult};
use cursive::view::{CannotFocus, Selector, View, ViewNotFound};
use cursive::{Cursive, Printer, Rect, Vec2};
use parking_lot::Mutex;

use crate::command::Command;
use crate::commands::CommandResult;
use crate::rate_limit::NoWaits;
use crate::traits::ViewExt;

const LOADING: &str = "Loading...";

/// The texts a [LazyView] shows when it has no list.
#[derive(Clone, Copy, Debug)]
pub struct Texts {
    /// The fetch gave a result with nothing to show.
    pub empty: &'static str,
    /// The fetch failed.
    pub failed: &'static str,
}

type Fetch<T> = dyn Fn(&dyn Fn() -> bool) -> Option<T> + Send + Sync;
type Build<T> = dyn Fn(T) -> Option<Box<dyn ViewExt>> + Send + Sync;
type Redraw = dyn Fn() + Send + Sync;
type Thread = Box<dyn FnOnce() + Send>;
/// Starts the fetch thread, or drops the closure unrun and returns an error.
type Spawn = dyn Fn(Thread) -> std::io::Result<()> + Send + Sync;

/// One fetch's result: `None` while the fetch runs, then `Some(None)` for a failed fetch
/// or `Some(Some(data))`.
type Slot<T> = Arc<Mutex<Option<Option<T>>>>;

enum Shown {
    /// Never laid out: no fetch started yet.
    NotStarted,
    /// The first fetch, or a reload while no list was shown, runs.
    Loading,
    List(Box<dyn ViewExt>),
    Empty,
    Failed,
}

/// See the module docs.
pub struct LazyView<T: Send + 'static> {
    title: String,
    #[cfg_attr(not(feature = "harness"), allow(dead_code))]
    view_name: &'static str,
    texts: Texts,
    fetch: Arc<Fetch<T>>,
    build: Box<Build<T>>,
    redraw: Arc<Redraw>,
    spawn: Box<Spawn>,
    /// Read by the fetch through `open()`; false once the view was dropped.
    open: Arc<AtomicBool>,
    /// The slot of the fetch that runs, until `layout` took its result.
    running: Option<Slot<T>>,
    shown: Shown,
}

impl<T: Send + 'static> LazyView<T> {
    /// `fetch(open)` runs on a background thread holding NoWaits; `open()` is false
    /// once the view was dropped; None: failed. `build(data)` runs on the UI thread;
    /// None: empty. `redraw` is called once per fetch from the fetch thread.
    pub fn new(
        title: &str,
        texts: Texts,
        fetch: impl Fn(&dyn Fn() -> bool) -> Option<T> + Send + Sync + 'static,
        build: impl Fn(T) -> Option<Box<dyn ViewExt>> + Send + Sync + 'static,
        redraw: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            title: title.to_string(),
            view_name: "lazy",
            texts,
            fetch: Arc::new(fetch),
            build: Box::new(build),
            redraw: Arc::new(redraw),
            spawn: Box::new(spawn_thread),
            open: Arc::new(AtomicBool::new(true)),
            running: None,
            shown: Shown::NotStarted,
        }
    }

    /// Harness view name; default `lazy`.
    pub fn with_view_name(mut self, name: &'static str) -> Self {
        self.view_name = name;
        self
    }

    /// Replace the thread start, so a test can count or fail it.
    #[cfg(test)]
    pub(crate) fn with_spawn(
        mut self,
        spawn: impl Fn(Thread) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.spawn = Box::new(spawn);
        self
    }

    /// Start a new fetch. Returns false and does nothing before the first layout
    /// or while a fetch runs ("runs" lasts until layout took its result).
    /// While it runs the shown list stays; a failed result keeps a shown list
    /// (the failed text appears only when there was no list).
    pub fn reload(&mut self) -> bool {
        if matches!(self.shown, Shown::NotStarted) || self.running.is_some() {
            return false;
        }
        if !matches!(self.shown, Shown::List(_)) {
            self.shown = Shown::Loading;
        }
        self.start();
        true
    }

    /// `not_started`, `loading`, `list`, `empty` or `failed`.
    pub fn state_name(&self) -> &'static str {
        match self.shown {
            Shown::NotStarted => "not_started",
            Shown::Loading => "loading",
            Shown::List(_) => "list",
            Shown::Empty => "empty",
            Shown::Failed => "failed",
        }
    }

    /// Start a fetch with a new slot. A thread that cannot be spawned leaves `Failed` in
    /// the slot (from the guard, on this thread, without a redraw).
    fn start(&mut self) {
        let slot: Slot<T> = Arc::new(Mutex::new(None));
        self.running = Some(slot.clone());
        let end = End {
            slot,
            redraw: self.redraw.clone(),
            started: false,
            done: false,
        };
        let fetch = self.fetch.clone();
        let open = self.open.clone();
        let spawned = (self.spawn)(Box::new(move || {
            let _no_waits = NoWaits::enter();
            let mut end = end;
            end.started = true;
            let result = fetch(&|| open.load(Ordering::Acquire));
            end.finish(result);
        }));
        if let Err(e) = spawned {
            log::error!("lazy view: could not start the fetch thread: {e}");
        }
    }

    /// Take the result of the running fetch if it has ended, and show what it gives.
    /// Runs on the UI thread, from `layout`; a wrapper calls it before `reload` so that a
    /// result waiting in its slot does not count as a fetch that runs.
    pub fn take_result(&mut self) {
        let Some(slot) = &self.running else {
            return;
        };
        // The guard is dropped at the end of this statement: `build` runs unlocked.
        let taken = slot.lock().take();
        let Some(result) = taken else {
            return;
        };
        self.running = None;
        match result {
            Some(data) => {
                self.shown = match (self.build)(data) {
                    Some(inner) => Shown::List(inner),
                    None => Shown::Empty,
                };
            }
            None => {
                if !matches!(self.shown, Shown::List(_)) {
                    self.shown = Shown::Failed;
                }
            }
        }
    }

    /// Whether a fetch runs and has not stored its result yet. A result waiting for
    /// `layout` does not count: a tab left before its fetch ended is not laid out again
    /// until it is shown, and must not stay busy until then.
    #[cfg(feature = "harness")]
    fn fetching(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|slot| slot.lock().is_none())
    }

    /// The one tab the harness sees, named after the view's title.
    #[cfg(feature = "harness")]
    fn tab_state(&self) -> crate::harness::TabState {
        let bare = |busy: bool, state: Option<&str>| crate::harness::TabState {
            name: self.title.clone(),
            rows: 0,
            playable: 0,
            max: None,
            busy,
            state: state.map(str::to_string),
        };
        match &self.shown {
            Shown::NotStarted => bare(false, None),
            Shown::Loading => bare(self.fetching(), Some("loading")),
            Shown::Empty => bare(false, Some("empty")),
            Shown::Failed => bare(false, Some("failed")),
            Shown::List(inner) => {
                let reloading = self.fetching();
                match inner
                    .harness_state()
                    .and_then(|state| state.tabs.into_iter().next())
                {
                    Some(tab) => crate::harness::TabState {
                        name: self.title.clone(),
                        busy: tab.busy || reloading,
                        state: Some("list".into()),
                        ..tab
                    },
                    None => bare(reloading, Some("list")),
                }
            }
        }
    }

    fn inner(&self) -> Option<&dyn ViewExt> {
        match &self.shown {
            Shown::List(inner) => Some(inner.as_ref()),
            _ => None,
        }
    }

    fn inner_mut(&mut self) -> Option<&mut Box<dyn ViewExt>> {
        match &mut self.shown {
            Shown::List(inner) => Some(inner),
            _ => None,
        }
    }

    /// The one line shown when there is no list.
    fn message(&self) -> &'static str {
        match self.shown {
            Shown::Empty => self.texts.empty,
            Shown::Failed => self.texts.failed,
            _ => LOADING,
        }
    }
}

/// The fetch thread's hold on its slot. Its `Drop` is the panic guard: unless `finish`
/// ran, it stores "failed" and, if the thread had started, calls `redraw`.
struct End<T> {
    slot: Slot<T>,
    redraw: Arc<Redraw>,
    /// Set first thing on the fetch thread. False in the guard means the spawn failed and
    /// the guard runs on the caller's thread, where `redraw` is not called.
    started: bool,
    done: bool,
}

impl<T> End<T> {
    /// Normal end: store the result, then redraw.
    fn finish(mut self, result: Option<T>) {
        *self.slot.lock() = Some(result);
        // Set before the redraw: a panic in `redraw` must not overwrite the result.
        self.done = true;
        (self.redraw)();
    }
}

impl<T> Drop for End<T> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        *self.slot.lock() = Some(None);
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

/// The thread start of the app: a thread named "lazy".
fn spawn_thread(thread: Thread) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("lazy".to_string())
        .spawn(thread)
        .map(|_| ())
}

impl<T: Send + 'static> Drop for LazyView<T> {
    fn drop(&mut self) {
        self.open.store(false, Ordering::Release);
    }
}

impl<T: Send + 'static> View for LazyView<T> {
    fn draw(&self, printer: &Printer) {
        match self.inner() {
            Some(inner) => inner.draw(printer),
            None => {
                let message = self.message();
                let x = printer.size.x.saturating_sub(message.len()) / 2;
                printer.print((x, 0), message);
            }
        }
    }

    fn layout(&mut self, size: Vec2) {
        if matches!(self.shown, Shown::NotStarted) {
            self.shown = Shown::Loading;
            self.start();
        }
        self.take_result();
        if let Some(inner) = self.inner_mut() {
            inner.layout(size);
        }
    }

    fn needs_relayout(&self) -> bool {
        self.inner().is_none_or(|inner| inner.needs_relayout())
    }

    fn required_size(&mut self, constraint: Vec2) -> Vec2 {
        let message = self.message();
        match self.inner_mut() {
            Some(inner) => inner.required_size(constraint),
            None => Vec2::new(message.len(), 1),
        }
    }

    fn on_event(&mut self, event: Event) -> EventResult {
        match self.inner_mut() {
            Some(inner) => inner.on_event(event),
            None => EventResult::Ignored,
        }
    }

    fn call_on_any(&mut self, selector: &Selector, callback: AnyCb) {
        if let Some(inner) = self.inner_mut() {
            inner.call_on_any(selector, callback);
        }
    }

    fn focus_view(&mut self, selector: &Selector) -> Result<EventResult, ViewNotFound> {
        match self.inner_mut() {
            Some(inner) => inner.focus_view(selector),
            None => Err(ViewNotFound),
        }
    }

    fn take_focus(&mut self, source: Direction) -> Result<EventResult, CannotFocus> {
        match self.inner_mut() {
            Some(inner) => inner.take_focus(source),
            None => Ok(EventResult::Consumed(None)),
        }
    }

    fn important_area(&self, view_size: Vec2) -> Rect {
        match self.inner() {
            Some(inner) => inner.important_area(view_size),
            None => Rect::from_size((0, 0), view_size),
        }
    }
}

impl<T: Send + 'static> ViewExt for LazyView<T> {
    fn title(&self) -> String {
        match self.inner() {
            Some(inner) => inner.title(),
            None => self.title.clone(),
        }
    }

    fn title_sub(&self) -> String {
        self.inner()
            .map(|inner| inner.title_sub())
            .unwrap_or_default()
    }

    fn playlist_id(&self) -> Option<String> {
        self.inner().and_then(|inner| inner.playlist_id())
    }

    fn on_leave(&self) {
        if let Some(inner) = self.inner() {
            inner.on_leave();
        }
    }

    fn follows_playback(&self) -> bool {
        self.inner().is_some_and(|inner| inner.follows_playback())
    }

    #[cfg(feature = "harness")]
    fn harness_state(&self) -> Option<crate::harness::HarnessState> {
        let state = (!matches!(self.shown, Shown::NotStarted)).then(|| self.state_name().into());
        Some(crate::harness::HarnessState {
            view: self.view_name.into(),
            state,
            tab: None,
            tabs: vec![self.tab_state()],
        })
    }

    fn on_command(&mut self, s: &mut Cursive, cmd: &Command) -> Result<CommandResult, String> {
        match self.inner_mut() {
            Some(inner) => inner.on_command(s, cmd),
            None => Ok(CommandResult::Ignored),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use cursive::buffer::PrintBuffer;
    use cursive::theme::Theme;

    use super::*;
    use crate::command::{MoveAmount, MoveMode};
    use crate::rate_limit::may_wait;

    /// Upper bound for every wait, so a broken fetch fails the test instead of hanging it.
    const WAIT: Duration = Duration::from_secs(5);

    const TEXTS: Texts = Texts {
        empty: "No rows here",
        failed: "Rows are not available right now",
    };

    /// What the test fetch does once the test lets it go on.
    enum Step {
        Give(Option<Vec<String>>),
        Panic,
    }

    /// An inner view: one line per row.
    struct Rows(Vec<String>);

    impl View for Rows {
        fn draw(&self, printer: &Printer) {
            for (y, row) in self.0.iter().enumerate() {
                printer.print((0, y), row);
            }
        }
    }

    impl ViewExt for Rows {
        fn title(&self) -> String {
            "Inner".into()
        }

        #[cfg(feature = "harness")]
        fn harness_state(&self) -> Option<crate::harness::HarnessState> {
            Some(crate::harness::HarnessState {
                view: "list".into(),
                state: None,
                tab: None,
                tabs: vec![crate::harness::TabState {
                    name: "Inner".into(),
                    rows: self.0.len(),
                    playable: self.0.len(),
                    max: None,
                    busy: false,
                    state: None,
                }],
            })
        }
    }

    /// The test's ends of one view's fetch.
    struct Rig {
        /// Lets the fetch that waits go on.
        steps: Sender<Step>,
        /// `may_wait()` on the fetch thread, sent as each fetch starts.
        started: Receiver<bool>,
        /// `open()` as each fetch ends.
        opened: Receiver<bool>,
        redrawn: Receiver<()>,
        /// Thread starts so far, counted when they happen.
        spawns: Arc<AtomicUsize>,
        /// `build` calls so far.
        built: Arc<AtomicUsize>,
        threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl Rig {
        fn spawns(&self) -> usize {
            self.spawns.load(Ordering::SeqCst)
        }

        fn built(&self) -> usize {
            self.built.load(Ordering::SeqCst)
        }

        /// Let the running fetch end with `step` and wait for its thread to end.
        fn end(&self, step: Step) {
            self.steps.send(step).unwrap();
            self.join();
        }

        /// Wait for every fetch thread started so far to end.
        fn join(&self) {
            let threads: Vec<_> = self.threads.lock().drain(..).collect();
            for thread in threads {
                let _ = thread.join();
            }
        }
    }

    fn rows(names: &[&str]) -> Option<Vec<String>> {
        Some(names.iter().map(|name| name.to_string()).collect())
    }

    /// A view whose fetches each wait for a step from the test; its threads are joinable
    /// through the rig. `redraw_panics` makes the redraw panic after reporting.
    fn rigged(redraw_panics: bool) -> (LazyView<Vec<String>>, Rig) {
        let (steps, steps_rx) = mpsc::channel::<Step>();
        let steps_rx = Mutex::new(steps_rx);
        let (started_tx, started) = mpsc::channel();
        let (opened_tx, opened) = mpsc::channel();
        let (redrawn_tx, redrawn) = mpsc::channel();
        let spawns = Arc::new(AtomicUsize::new(0));
        let built = Arc::new(AtomicUsize::new(0));
        let threads = Arc::new(Mutex::new(Vec::new()));

        let fetch = move |open: &dyn Fn() -> bool| {
            let _ = started_tx.send(may_wait());
            // A test that never sends a step drops the sender: fail quietly then.
            let step = steps_rx.lock().recv_timeout(WAIT);
            let _ = opened_tx.send(open());
            match step {
                Ok(Step::Give(result)) => result,
                Ok(Step::Panic) => panic!("test panic in the fetch"),
                Err(_) => None,
            }
        };
        let build = {
            let built = built.clone();
            move |rows: Vec<String>| {
                built.fetch_add(1, Ordering::SeqCst);
                (!rows.is_empty()).then(|| Box::new(Rows(rows)) as Box<dyn ViewExt>)
            }
        };
        let redraw = move || {
            let _ = redrawn_tx.send(());
            if redraw_panics {
                panic!("test panic in the redraw");
            }
        };
        let spawn = {
            let spawns = spawns.clone();
            let threads = threads.clone();
            move |thread: Thread| {
                spawns.fetch_add(1, Ordering::SeqCst);
                threads.lock().push(std::thread::spawn(thread));
                Ok(())
            }
        };
        let view = LazyView::new("Things", TEXTS, fetch, build, redraw).with_spawn(spawn);
        let rig = Rig {
            steps,
            started,
            opened,
            redrawn,
            spawns,
            built,
            threads,
        };
        (view, rig)
    }

    fn view() -> (LazyView<Vec<String>>, Rig) {
        rigged(false)
    }

    /// Lay the view out and draw it; give its text, lines joined.
    fn draw<T: Send + 'static>(view: &mut LazyView<T>) -> String {
        let size = Vec2::new(40, 4);
        view.layout(size);
        let theme = Theme::default();
        let mut buffer = PrintBuffer::new();
        buffer.resize(size);
        let buffer = parking_lot::RwLock::new(buffer);
        let printer = Printer::new(size, &theme, &buffer);
        view.draw(&printer);
        let buffer = buffer.read();
        (0..size.y)
            .map(|y| {
                (0..size.x)
                    .map(|x| buffer.cell_text(Vec2::new(x, y)).unwrap_or(" ").to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn layout<T: Send + 'static>(view: &mut LazyView<T>) {
        view.layout(Vec2::new(40, 4));
    }

    /// A view showing the list `alpha`, `beta`.
    fn listed() -> (LazyView<Vec<String>>, Rig) {
        let (mut view, rig) = view();
        layout(&mut view);
        rig.end(Step::Give(rows(&["alpha", "beta"])));
        layout(&mut view);
        assert_eq!(view.state_name(), "list");
        (view, rig)
    }

    #[test]
    fn nothing_is_fetched_before_the_first_layout() {
        let (mut view, rig) = view();
        assert_eq!(view.state_name(), "not_started");
        assert_eq!(view.title(), "Things");
        assert!(!view.reload());
        assert_eq!(rig.spawns(), 0);
    }

    #[test]
    fn ten_layouts_start_one_fetch() {
        let (mut view, rig) = view();
        for _ in 0..10 {
            layout(&mut view);
        }
        assert_eq!(rig.spawns(), 1);
        rig.end(Step::Give(rows(&["a"])));
        for _ in 0..10 {
            layout(&mut view);
        }
        assert_eq!(rig.spawns(), 1);
        assert_eq!(rig.built(), 1);
    }

    #[test]
    fn it_shows_loading_then_the_list() {
        let (mut view, rig) = view();
        assert!(draw(&mut view).contains("Loading..."));
        assert_eq!(view.state_name(), "loading");
        assert_eq!(view.title(), "Things");

        rig.end(Step::Give(rows(&["first row", "second row"])));
        rig.redrawn.recv_timeout(WAIT).expect("no redraw");
        let text = draw(&mut view);
        assert!(!text.contains("Loading..."), "{text}");
        assert!(
            text.contains("first row") && text.contains("second row"),
            "{text}"
        );
        assert_eq!(view.state_name(), "list");
        assert_eq!(view.title(), "Inner");
        let mut siv = Cursive::new();
        let down = Command::Move(MoveMode::Down, MoveAmount::Integer(1));
        assert!(matches!(
            view.on_command(&mut siv, &down),
            Ok(CommandResult::Ignored)
        ));
    }

    #[test]
    fn a_build_with_nothing_shows_the_empty_text() {
        let (mut view, rig) = view();
        layout(&mut view);
        rig.end(Step::Give(Some(Vec::new())));
        assert!(draw(&mut view).contains("No rows here"));
        assert_eq!(view.state_name(), "empty");
        assert_eq!(view.title(), "Things");
    }

    #[test]
    fn a_failed_fetch_shows_the_failed_text() {
        let (mut view, rig) = view();
        layout(&mut view);
        rig.end(Step::Give(None));
        assert!(draw(&mut view).contains("Rows are not available right now"));
        assert_eq!(view.state_name(), "failed");
        assert_eq!(rig.built(), 0);
    }

    #[test]
    fn a_panicking_fetch_shows_the_failed_text_after_one_redraw() {
        let (mut view, rig) = view();
        layout(&mut view);
        rig.end(Step::Panic);
        assert!(rig.redrawn.try_recv().is_ok(), "one redraw");
        assert!(rig.redrawn.try_recv().is_err(), "only one redraw");
        assert!(draw(&mut view).contains("Rows are not available right now"));
        assert_eq!(view.state_name(), "failed");
    }

    #[test]
    fn a_panicking_redraw_in_the_guard_is_contained() {
        let (mut view, rig) = rigged(true);
        layout(&mut view);
        rig.end(Step::Panic);
        assert!(rig.redrawn.try_recv().is_ok(), "the redraw ran");
        assert!(draw(&mut view).contains("Rows are not available right now"));
    }

    #[test]
    fn a_thread_that_cannot_start_shows_the_failed_text_without_a_redraw() {
        let (redrawn_tx, redrawn) = mpsc::channel();
        let mut view = LazyView::new(
            "Things",
            TEXTS,
            |_open: &dyn Fn() -> bool| rows(&["a"]),
            |rows: Vec<String>| Some(Box::new(Rows(rows)) as Box<dyn ViewExt>),
            move || {
                let _ = redrawn_tx.send(());
            },
        )
        .with_spawn(|thread| {
            drop(thread);
            Err(std::io::Error::other("no thread"))
        });
        assert!(draw(&mut view).contains("Rows are not available right now"));
        assert_eq!(view.state_name(), "failed");
        assert!(redrawn.try_recv().is_err());
        // The fetch is over, so a reload may start another.
        assert!(view.reload());
    }

    #[test]
    fn the_fetch_thread_may_not_wait() {
        let (mut view, rig) = view();
        layout(&mut view);
        assert_eq!(rig.started.recv_timeout(WAIT), Ok(false));
        rig.end(Step::Give(None));
    }

    #[test]
    fn reload_starts_nothing_before_layout_or_while_a_fetch_runs() {
        let (mut view, rig) = view();
        assert!(!view.reload(), "before the first layout");
        assert_eq!(rig.spawns(), 0);
        layout(&mut view);
        assert!(!view.reload(), "while loading");
        assert_eq!(rig.spawns(), 1);
        rig.end(Step::Give(rows(&["a"])));
        assert!(!view.reload(), "ended, but layout has not taken the result");
        assert_eq!(rig.spawns(), 1);
        layout(&mut view);
        assert!(view.reload(), "after the result");
        assert_eq!(rig.spawns(), 2);
        assert!(!view.reload(), "while the reload runs");
        assert_eq!(rig.spawns(), 2);
        rig.end(Step::Give(rows(&["a"])));
    }

    #[test]
    fn a_failed_reload_keeps_the_list() {
        let (mut view, rig) = listed();
        assert!(view.reload());
        let text = draw(&mut view);
        assert!(
            text.contains("alpha") && !text.contains("Loading..."),
            "{text}"
        );
        assert_eq!(view.state_name(), "list");
        rig.end(Step::Give(None));
        let text = draw(&mut view);
        assert!(text.contains("alpha") && text.contains("beta"), "{text}");
        assert!(!text.contains("not available"), "{text}");
        assert_eq!(view.state_name(), "list");
        assert!(view.reload(), "the failed reload is over");
        rig.end(Step::Give(None));
    }

    #[test]
    fn a_reload_from_the_failed_text_shows_loading() {
        let (mut view, rig) = view();
        layout(&mut view);
        rig.end(Step::Give(None));
        layout(&mut view);
        assert!(view.reload());
        assert!(draw(&mut view).contains("Loading..."));
        assert_eq!(view.state_name(), "loading");
        rig.end(Step::Give(rows(&["back"])));
        assert!(draw(&mut view).contains("back"));
    }

    #[test]
    fn only_the_result_of_the_latest_fetch_is_shown() {
        let (mut view, rig) = listed();
        assert_eq!(rig.built(), 1);
        assert!(view.reload());
        for _ in 0..3 {
            let text = draw(&mut view);
            assert!(text.contains("alpha"), "{text}");
            assert!(
                !text.contains("Loading...") && !text.contains("new"),
                "{text}"
            );
        }
        assert_eq!(rig.built(), 1, "the old result is not built again");
        rig.end(Step::Give(rows(&["new"])));
        let text = draw(&mut view);
        assert!(text.contains("new") && !text.contains("alpha"), "{text}");
        assert_eq!(rig.built(), 2);
    }

    #[test]
    fn a_dropped_view_closes_its_fetch_and_never_builds_its_result() {
        let (mut view, rig) = view();
        layout(&mut view);
        drop(view);
        rig.end(Step::Give(rows(&["late"])));
        assert_eq!(rig.opened.recv_timeout(WAIT), Ok(false));
        assert_eq!(rig.built(), 0);
    }

    #[test]
    fn an_open_view_reports_open_to_its_fetch() {
        let (mut view, rig) = view();
        layout(&mut view);
        rig.end(Step::Give(None));
        assert_eq!(rig.opened.recv_timeout(WAIT), Ok(true));
        drop(view);
    }

    #[cfg(feature = "harness")]
    mod harness {
        use super::*;
        use crate::harness::{HarnessState, TabState};

        fn state<T: Send + 'static>(view: &LazyView<T>) -> HarnessState {
            view.harness_state().expect("a harness state")
        }

        fn tab(rows: usize, busy: bool, state: Option<&str>) -> TabState {
            TabState {
                name: "Things".into(),
                rows,
                playable: rows,
                max: None,
                busy,
                state: state.map(str::to_string),
            }
        }

        #[test]
        fn each_state_reports_its_rows_busy_and_name() {
            let (mut view, rig) = view();
            let not_started = state(&view);
            assert_eq!(not_started.view, "lazy");
            assert_eq!(not_started.state, None);
            assert_eq!(not_started.tabs, vec![tab(0, false, None)]);

            layout(&mut view);
            let loading = state(&view);
            assert_eq!(loading.state.as_deref(), Some("loading"));
            assert_eq!(loading.tabs, vec![tab(0, true, Some("loading"))]);

            rig.end(Step::Give(rows(&["a", "b"])));
            layout(&mut view);
            let list = state(&view);
            assert_eq!(list.state.as_deref(), Some("list"));
            assert_eq!(list.tabs, vec![tab(2, false, Some("list"))]);

            assert!(view.reload());
            let reloading = state(&view);
            assert_eq!(reloading.state.as_deref(), Some("list"));
            assert_eq!(reloading.tabs, vec![tab(2, true, Some("list"))]);
            rig.end(Step::Give(Some(Vec::new())));
            layout(&mut view);
            let empty = state(&view);
            assert_eq!(empty.state.as_deref(), Some("empty"));
            assert_eq!(empty.tabs, vec![tab(0, false, Some("empty"))]);

            assert!(view.reload());
            rig.end(Step::Give(None));
            layout(&mut view);
            let failed = state(&view);
            assert_eq!(failed.state.as_deref(), Some("failed"));
            assert_eq!(failed.tabs, vec![tab(0, false, Some("failed"))]);
        }

        #[test]
        fn a_tab_left_while_loading_is_not_busy_once_its_fetch_ended() {
            let (mut view, rig) = view();
            layout(&mut view);
            assert_eq!(state(&view).tabs, vec![tab(0, true, Some("loading"))]);
            // Not laid out again: the result stays in its slot.
            rig.end(Step::Give(rows(&["a"])));
            let left = state(&view);
            assert_eq!(left.state.as_deref(), Some("loading"));
            assert_eq!(left.tabs, vec![tab(0, false, Some("loading"))]);
        }

        #[test]
        fn a_list_left_while_reloading_is_not_busy_once_the_reload_ended() {
            let (mut view, rig) = listed();
            assert!(view.reload());
            assert_eq!(state(&view).tabs, vec![tab(2, true, Some("list"))]);
            rig.end(Step::Give(None));
            let left = state(&view);
            assert_eq!(left.state.as_deref(), Some("list"));
            assert_eq!(left.tabs, vec![tab(2, false, Some("list"))]);
        }

        #[test]
        fn the_view_name_can_be_set() {
            let (view, _rig) = view();
            let view = view.with_view_name("category");
            assert_eq!(state(&view).view, "category");
        }

        #[test]
        fn a_tabbed_view_passes_the_tab_state_through_under_the_tab_name() {
            let (view, rig) = view();
            let mut tabs = crate::ui::tabbedview::TabbedView::new();
            tabs.add_tab("Related", view);
            let never_shown = tabs.harness_state().unwrap();
            assert_eq!(never_shown.tabs.len(), 1);
            assert_eq!(never_shown.tabs[0].name, "Related");
            assert_eq!(never_shown.tabs[0].state, None);
            assert!(!never_shown.tabs[0].busy);

            tabs.layout(Vec2::new(40, 5));
            let loading = tabs.harness_state().unwrap();
            assert_eq!(loading.tabs[0].name, "Related");
            assert_eq!(loading.tabs[0].state.as_deref(), Some("loading"));
            assert!(loading.tabs[0].busy);
            rig.end(Step::Give(None));
        }
    }
}
