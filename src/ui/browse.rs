use std::sync::Arc;
use std::time::{Duration, Instant};

use cursive::view::{View, ViewWrapper};
use cursive::{Cursive, Vec2};

use crate::browse_api::Categories;
use crate::command::Command;
use crate::commands::CommandResult;
use crate::library::Library;
use crate::model::category::Category;
use crate::queue::Queue;
use crate::traits::ViewExt;
use crate::ui::lazy::{LazyView, Texts};
use crate::ui::listview::ListView;

const TITLE: &str = "Browse";

const TEXTS: Texts = Texts {
    empty: "No categories",
    failed: "Browse is not available right now",
};

/// A reload asked for sooner than this after the last fetch start is dropped.
const RELOAD_FLOOR: Duration = Duration::from_secs(30);

type Clock = dyn Fn() -> Instant + Send + Sync;

/// The Browse tab: the category list, fetched on first show. A reload request from
/// [Library::request_browse_reload] starts a new fetch on the next layout, unless one runs
/// or the last one started less than 30 s ago; such a request is dropped, not kept.
pub struct BrowseView {
    lazy: LazyView<Categories>,
    library: Arc<Library>,
    /// The library's reload counter as this view last saw it.
    reloads_seen: u64,
    /// When the last fetch started; None before the first layout.
    last_start: Option<Instant>,
    clock: Box<Clock>,
}

impl BrowseView {
    pub fn new(queue: Arc<Queue>, library: Arc<Library>) -> Self {
        let spotify = queue.get_spotify();
        Self::with_fetch(
            queue,
            library,
            move |_| spotify.api.browse_categories(),
            Instant::now,
        )
    }

    /// The view over `fetch` (None: failed), with `clock` for the reload floor.
    pub fn with_fetch(
        queue: Arc<Queue>,
        library: Arc<Library>,
        fetch: impl Fn(&dyn Fn() -> bool) -> Option<Categories> + Send + Sync + 'static,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        let build = {
            let library = library.clone();
            move |categories| {
                category_list(categories, queue.clone(), library.clone())
                    .map(|list| Box::new(list) as Box<dyn ViewExt>)
            }
        };
        let redraw = {
            let library = library.clone();
            move || library.trigger_redraw()
        };
        let reloads_seen = library.browse_reloads();
        Self {
            lazy: LazyView::new(TITLE, TEXTS, fetch, build, redraw),
            library,
            reloads_seen,
            last_start: None,
            clock: Box::new(clock),
        }
    }

    /// Replace the fetch thread start of the inner view.
    #[cfg(test)]
    fn with_spawn(
        mut self,
        spawn: impl Fn(Box<dyn FnOnce() + Send>) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.lazy = self.lazy.with_spawn(spawn);
        self
    }

    /// Act on a new reload request: reload if the floor has passed and no fetch runs.
    /// A request not acted on is dropped.
    fn take_reload_request(&mut self) {
        let reloads = self.library.browse_reloads();
        if reloads == self.reloads_seen {
            return;
        }
        self.reloads_seen = reloads;
        let Some(last_start) = self.last_start else {
            return;
        };
        let now = (self.clock)();
        if now.saturating_duration_since(last_start) < RELOAD_FLOOR {
            return;
        }
        if self.lazy.reload() {
            self.last_start = Some(now);
        }
    }
}

/// The list the Browse tab shows for `categories`; None when there are none.
fn category_list(
    categories: Categories,
    queue: Arc<Queue>,
    library: Arc<Library>,
) -> Option<ListView<Category>> {
    match categories {
        Categories::Internal(list) => {
            if list.is_empty() {
                return None;
            }
            let content = Arc::new(parking_lot::RwLock::new(list));
            Some(ListView::new(content, queue, library).with_title(TITLE))
        }
        Categories::Web(result) => {
            if result.items.read().is_empty() {
                return None;
            }
            let view = ListView::new(result.items.clone(), queue, library).with_title(TITLE);
            result.apply_pagination(view.get_pagination());
            Some(view)
        }
    }
}

impl ViewWrapper for BrowseView {
    wrap_impl!(self.lazy: LazyView<Categories>);

    fn wrap_layout(&mut self, size: Vec2) {
        // A finished fetch is taken first: its result waiting in the slot is not a fetch that
        // runs, so a reload request is not dropped because of it.
        self.lazy.take_result();
        self.take_reload_request();
        let first = self.lazy.state_name() == "not_started";
        self.lazy.layout(size);
        if first {
            self.last_start = Some((self.clock)());
        }
    }
}

impl ViewExt for BrowseView {
    fn title(&self) -> String {
        self.lazy.title()
    }

    fn title_sub(&self) -> String {
        self.lazy.title_sub()
    }

    fn playlist_id(&self) -> Option<String> {
        self.lazy.playlist_id()
    }

    fn on_leave(&self) {
        self.lazy.on_leave();
    }

    fn follows_playback(&self) -> bool {
        self.lazy.follows_playback()
    }

    #[cfg(feature = "harness")]
    fn harness_state(&self) -> Option<crate::harness::HarnessState> {
        self.lazy.harness_state()
    }

    fn on_command(&mut self, s: &mut Cursive, cmd: &Command) -> Result<CommandResult, String> {
        self.lazy.on_command(s, cmd)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use cursive::Vec2;
    use cursive::view::View;
    use parking_lot::Mutex;

    use super::*;
    use crate::config::Config;
    use crate::events::EventManager;
    use crate::spotify::Spotify;
    use crate::ui::pagination::{ApiPage, ApiResult, FetchPageFn};

    type Thread = Box<dyn FnOnce() + Send>;

    fn category(n: usize) -> Category {
        Category {
            id: format!("category{n}"),
            name: format!("Category {n}"),
        }
    }

    fn internal(count: usize) -> Categories {
        Categories::Internal((0..count).map(category).collect())
    }

    /// A Web result with `count` categories on its first page of `total`.
    fn web(count: usize, total: u32) -> Categories {
        let fetch: Arc<FetchPageFn<Category>> = Arc::new(move |offset| {
            Some(ApiPage {
                offset,
                total,
                items: (0..count).map(category).collect(),
            })
        });
        Categories::Web(ApiResult::new(count.max(1) as u32, fetch))
    }

    fn parts() -> (Arc<Queue>, Arc<Library>) {
        let cfg = Config::new_for_test();
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        let queue = Arc::new(Queue::new(spotify, cfg, library.clone()));
        (queue, library)
    }

    #[test]
    fn build_gives_nothing_for_an_empty_internal_list() {
        let (queue, library) = parts();
        assert!(category_list(internal(0), queue, library).is_none());
    }

    #[test]
    fn build_gives_a_list_for_internal_categories() {
        let (queue, library) = parts();
        let list = category_list(internal(3), queue, library).expect("a list");
        assert_eq!(list.title(), "Browse");
    }

    #[test]
    fn build_gives_nothing_for_a_web_result_without_items() {
        let (queue, library) = parts();
        assert!(category_list(web(0, 0), queue, library).is_none());
    }

    #[test]
    fn build_gives_a_paged_list_for_web_categories() {
        let (queue, library) = parts();
        let list = category_list(web(2, 5), queue, library).expect("a list");
        assert_eq!(list.get_pagination().loaded_content(), 2);
        assert_eq!(list.get_pagination().max_content(), Some(5));
    }

    /// The test's ends of one Browse view: fetches only run when the test says so.
    struct Rig {
        library: Arc<Library>,
        /// Fetch calls so far.
        fetches: Arc<AtomicUsize>,
        /// What the next fetches give; an empty queue gives one category.
        results: Arc<Mutex<VecDeque<Option<Categories>>>>,
        /// Started fetch threads, not run yet.
        pending: Arc<Mutex<Vec<Thread>>>,
        start: Instant,
        now: Arc<Mutex<Instant>>,
    }

    impl Rig {
        fn fetches(&self) -> usize {
            self.fetches.load(Ordering::SeqCst)
        }

        fn starts(&self) -> usize {
            self.fetches() + self.pending.lock().len()
        }

        /// Run every started fetch to its end.
        fn run(&self) {
            let threads: Vec<_> = self.pending.lock().drain(..).collect();
            for thread in threads {
                thread();
            }
        }

        fn at(&self, secs: u64) {
            *self.now.lock() = self.start + Duration::from_secs(secs);
        }

        fn bump(&self) {
            self.library.request_browse_reload();
        }
    }

    fn browse() -> (BrowseView, Rig) {
        let (queue, library) = parts();
        let fetches = Arc::new(AtomicUsize::new(0));
        let results: Arc<Mutex<VecDeque<Option<Categories>>>> = Arc::default();
        let pending: Arc<Mutex<Vec<Thread>>> = Arc::default();
        let start = Instant::now();
        let now = Arc::new(Mutex::new(start));
        let fetch = {
            let fetches = fetches.clone();
            let results = results.clone();
            move |_open: &dyn Fn() -> bool| {
                fetches.fetch_add(1, Ordering::SeqCst);
                results
                    .lock()
                    .pop_front()
                    .unwrap_or_else(|| Some(internal(1)))
            }
        };
        let clock = {
            let now = now.clone();
            move || *now.lock()
        };
        let spawn = {
            let pending = pending.clone();
            move |thread: Thread| {
                pending.lock().push(thread);
                Ok(())
            }
        };
        let view = BrowseView::with_fetch(queue, library.clone(), fetch, clock).with_spawn(spawn);
        let rig = Rig {
            library,
            fetches,
            results,
            pending,
            start,
            now,
        };
        (view, rig)
    }

    fn layout(view: &mut BrowseView) {
        view.layout(Vec2::new(40, 5));
    }

    #[test]
    fn nothing_is_fetched_before_the_first_layout() {
        let (_view, rig) = browse();
        rig.bump();
        assert_eq!(rig.starts(), 0);
    }

    #[test]
    fn the_first_layout_starts_one_fetch() {
        let (mut view, rig) = browse();
        layout(&mut view);
        layout(&mut view);
        assert_eq!(rig.starts(), 1);
        rig.run();
        layout(&mut view);
        assert_eq!(view.lazy.state_name(), "list");
        assert_eq!(rig.fetches(), 1);
    }

    #[test]
    fn a_reload_within_30_seconds_of_the_last_start_is_ignored() {
        let (mut view, rig) = browse();
        layout(&mut view);
        rig.run();
        layout(&mut view);
        rig.at(10);
        rig.bump();
        layout(&mut view);
        assert_eq!(rig.starts(), 1);
        // The press was dropped, not kept for later.
        rig.at(40);
        layout(&mut view);
        assert_eq!(rig.starts(), 1);
    }

    #[test]
    fn a_reload_31_seconds_after_the_last_start_fetches_once() {
        let (mut view, rig) = browse();
        layout(&mut view);
        rig.run();
        layout(&mut view);
        rig.at(31);
        rig.bump();
        layout(&mut view);
        layout(&mut view);
        assert_eq!(rig.starts(), 2);
    }

    #[test]
    fn presses_while_loading_are_dropped_not_queued() {
        let (mut view, rig) = browse();
        layout(&mut view);
        rig.at(31);
        rig.bump();
        layout(&mut view);
        rig.bump();
        layout(&mut view);
        assert_eq!(rig.starts(), 1);
        rig.run();
        layout(&mut view);
        rig.at(32);
        layout(&mut view);
        layout(&mut view);
        assert_eq!(rig.starts(), 1);
        assert_eq!(view.lazy.state_name(), "list");
    }

    #[test]
    fn a_reload_while_a_finished_result_waits_shows_it_and_reloads_once() {
        let (mut view, rig) = browse();
        layout(&mut view);
        // The first fetch ends while the tab is hidden: its result waits, no layout takes it.
        rig.run();
        rig.at(31);
        rig.bump();
        layout(&mut view);
        assert_eq!(view.lazy.state_name(), "list");
        assert_eq!(rig.starts(), 2);
        layout(&mut view);
        assert_eq!(rig.starts(), 2);
    }

    #[test]
    fn a_failing_reload_keeps_the_list() {
        let (mut view, rig) = browse();
        layout(&mut view);
        rig.run();
        layout(&mut view);
        assert_eq!(view.lazy.state_name(), "list");
        rig.results.lock().push_back(None);
        rig.at(31);
        rig.bump();
        layout(&mut view);
        assert_eq!(rig.starts(), 2);
        rig.run();
        layout(&mut view);
        assert_eq!(view.lazy.state_name(), "list");
    }
}
