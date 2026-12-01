//! The view a "similar" action opens: at once, as `Loading...`, filled in when the
//! background fetch ends. Ready, it hands everything to the view built from the outcome.

use std::sync::Arc;

use cursive::direction::Direction;
use cursive::event::{AnyCb, Event, EventResult};
use cursive::view::{CannotFocus, Selector, View, ViewNotFound};
use cursive::{Cursive, Printer, Rect, Vec2};
use parking_lot::RwLock;

use crate::command::Command;
use crate::commands::CommandResult;
use crate::library::Library;
use crate::queue::Queue;
use crate::radio_fetch::{Attached, Outcome};
use crate::traits::{IntoBoxedViewExt, ViewExt};
use crate::ui::listview::ListView;
use crate::ui::playlist::PlaylistView;

const TITLE: &str = "Radio";
const LOADING: &str = "Loading...";
const NOTHING: &str = "No radio for this item";
const FAILED: &str = "Radio is not available right now";

enum State {
    Loading,
    /// The playlist view of a radio playlist.
    Playlist(Box<dyn ViewExt>),
    /// The list of station or Web tracks.
    Tracks(Box<dyn ViewExt>),
    /// The fetch gave nothing to show: the message why.
    Empty(&'static str),
}

/// A "similar" view: its hold on the fetch, and what it shows so far.
pub struct RadioView {
    attached: Attached,
    queue: Arc<Queue>,
    library: Arc<Library>,
    state: State,
}

impl RadioView {
    pub fn new(queue: Arc<Queue>, library: Arc<Library>, attached: Attached) -> Self {
        Self {
            attached,
            queue,
            library,
            state: State::Loading,
        }
    }

    /// While Loading, take the outcome if the fetch has ended with one and build what it
    /// shows. Runs on the UI thread, from `layout`.
    fn fill_in(&mut self) {
        if !matches!(self.state, State::Loading) {
            return;
        }
        let Some(outcome) = self.attached.outcome() else {
            return;
        };
        let (queue, library) = (self.queue.clone(), self.library.clone());
        self.state = match outcome {
            Outcome::Playlist(playlist) => {
                State::Playlist(PlaylistView::new(queue, library, &playlist).into_boxed_view_ext())
            }
            Outcome::Tracks { title, tracks } => State::Tracks(
                ListView::new(Arc::new(RwLock::new(tracks)), queue, library)
                    .with_title(&title)
                    .into_boxed_view_ext(),
            ),
            Outcome::Nothing => State::Empty(NOTHING),
            Outcome::Failed => State::Empty(FAILED),
        };
    }

    fn inner(&self) -> Option<&dyn ViewExt> {
        match &self.state {
            State::Playlist(inner) | State::Tracks(inner) => Some(inner.as_ref()),
            _ => None,
        }
    }

    fn inner_mut(&mut self) -> Option<&mut Box<dyn ViewExt>> {
        match &mut self.state {
            State::Playlist(inner) | State::Tracks(inner) => Some(inner),
            _ => None,
        }
    }

    /// The one line shown while Loading or Empty.
    fn message(&self) -> &'static str {
        match self.state {
            State::Empty(message) => message,
            _ => LOADING,
        }
    }
}

impl View for RadioView {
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
        self.fill_in();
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

impl ViewExt for RadioView {
    fn title(&self) -> String {
        match self.inner() {
            Some(inner) => inner.title(),
            None => TITLE.to_string(),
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
        Some(match &self.state {
            State::Playlist(inner) => radio_state(inner.harness_state(), "playlist"),
            State::Tracks(inner) => radio_state(inner.harness_state(), "tracks"),
            State::Loading => radio_state(None, "loading"),
            State::Empty(_) => radio_state(None, "empty"),
        })
    }

    fn on_command(&mut self, s: &mut Cursive, cmd: &Command) -> Result<CommandResult, String> {
        match self.inner_mut() {
            Some(inner) => inner.on_command(s, cmd),
            None => Ok(CommandResult::Ignored),
        }
    }
}

/// What the radio view reports: view `radio` and its own `kind` as the state, with the tab
/// and rows of `inner` (the inner view's state), or none when there is no inner state.
#[cfg(feature = "harness")]
fn radio_state(
    inner: Option<crate::harness::HarnessState>,
    kind: &str,
) -> crate::harness::HarnessState {
    crate::harness::HarnessState {
        view: "radio".into(),
        state: Some(kind.into()),
        ..inner.unwrap_or_else(bare_state)
    }
}

/// The harness state of a view with no rows.
#[cfg(feature = "harness")]
fn bare_state() -> crate::harness::HarnessState {
    crate::harness::HarnessState {
        view: "radio".into(),
        state: None,
        tab: None,
        tabs: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;

    use cursive::Vec2;
    use cursive::buffer::PrintBuffer;
    use cursive::theme::Theme;
    use cursive::view::View;

    use super::*;
    use crate::command::{Command, MoveAmount, MoveMode};
    use crate::commands::CommandResult;
    use crate::config::{CACHE_VERSION, Config};
    use crate::events::EventManager;
    use crate::library::Library;
    use crate::model::playlist::Playlist;
    use crate::playlist_items::placeholder;
    use crate::queue::Queue;
    use crate::radio_fetch::{Outcome, Registry, open};
    use crate::save_log::test_items::track;
    use crate::spotify::Spotify;
    use crate::traits::ViewExt;

    /// Upper bound for every wait, so a broken fetch fails the test instead of hanging it.
    const WAIT: Duration = Duration::from_secs(5);

    /// A queue and a library with no worker running; nothing here reaches the network.
    fn env() -> (Arc<Queue>, Arc<Library>) {
        let cfg = Config::new_for_test();
        cfg.with_state_mut(|s| s.cache_version = CACHE_VERSION);
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        let queue = Arc::new(Queue::new(spotify, cfg, library.clone()));
        (queue, library)
    }

    /// A view on a fetch that ends with `outcome` once the gate opens; the receiver reports
    /// the end of the fetch.
    fn gated_view(outcome: Outcome) -> (RadioView, Sender<()>, Receiver<()>) {
        let (queue, library) = env();
        let (gate, gate_rx) = mpsc::channel::<()>();
        let (redrawn, redrawn_rx) = mpsc::channel();
        let attached = open(
            &Registry::new(),
            None,
            move |_wanted: &dyn Fn() -> bool| {
                // A test that never opens the gate drops it: end quietly then.
                let _ = gate_rx.recv_timeout(WAIT);
                Some(outcome)
            },
            move || {
                let _ = redrawn.send(());
            },
        );
        (RadioView::new(queue, library, attached), gate, redrawn_rx)
    }

    /// A view whose fetch has already ended with `outcome`.
    fn ready_view(outcome: Outcome) -> RadioView {
        let (mut view, gate, redrawn) = gated_view(outcome);
        gate.send(()).unwrap();
        redrawn.recv_timeout(WAIT).expect("the fetch never ended");
        draw(&mut view);
        view
    }

    /// Lay the view out and draw it; give its text, lines joined.
    fn draw(view: &mut RadioView) -> String {
        let size = Vec2::new(40, 4);
        view.layout(size);
        let theme = Theme::default();
        let mut buffer = PrintBuffer::new();
        buffer.resize(size);
        let buffer = parking_lot::RwLock::new(buffer);
        let printer = cursive::Printer::new(size, &theme, &buffer);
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

    fn tracks_outcome() -> Outcome {
        Outcome::Tracks {
            title: "Similar to Tracks in \"Mix\"".into(),
            tracks: vec![
                track("0000000000000000000001", &[]),
                track("0000000000000000000002", &[]),
            ],
        }
    }

    fn playlist_outcome() -> Outcome {
        let tracks = vec![
            placeholder("spotify:track:0000000000000000000001"),
            placeholder("spotify:track:0000000000000000000002"),
        ];
        Outcome::Playlist(Playlist {
            id: "37i9dQZF1E8NeHo7e0HSUA".into(),
            name: "Song Radio".into(),
            owner_id: "spotify".into(),
            owner_name: None,
            // Non-empty with tracks set: the playlist view makes no read.
            snapshot_id: "cmV2".into(),
            num_tracks: tracks.len(),
            tracks: Some(tracks),
            collaborative: false,
            cover_url: None,
            tracks_unknown: false,
            web_loaded: false,
        })
    }

    fn move_down() -> Command {
        Command::Move(MoveMode::Down, MoveAmount::Integer(1))
    }

    #[test]
    fn it_shows_loading_until_the_outcome_arrives() {
        let (mut view, gate, redrawn) = gated_view(tracks_outcome());
        assert!(draw(&mut view).contains("Loading..."));
        assert_eq!(view.title(), "Radio");
        assert_eq!(view.title_sub(), "");
        assert_eq!(view.playlist_id(), None);
        assert!(!view.follows_playback());

        gate.send(()).unwrap();
        redrawn.recv_timeout(WAIT).expect("the fetch never ended");
        assert!(!draw(&mut view).contains("Loading..."));
        assert_eq!(view.title(), "Similar to Tracks in \"Mix\"");
    }

    #[test]
    fn a_playlist_outcome_becomes_a_playlist_view() {
        let view = ready_view(playlist_outcome());
        assert_eq!(view.title(), "Song Radio");
        assert_eq!(view.playlist_id(), Some("37i9dQZF1E8NeHo7e0HSUA".into()));
        assert!(view.title_sub().starts_with("2 tracks"));
    }

    #[test]
    fn a_tracks_outcome_becomes_a_list_with_its_title() {
        let mut view = ready_view(tracks_outcome());
        assert_eq!(view.title(), "Similar to Tracks in \"Mix\"");
        assert_eq!(view.playlist_id(), None);
        assert!(draw(&mut view).contains("0000000000000000000001"));
    }

    #[test]
    fn nothing_shows_no_radio_for_this_item() {
        let mut view = ready_view(Outcome::Nothing);
        assert!(draw(&mut view).contains("No radio for this item"));
        assert_eq!(view.title(), "Radio");
        let mut siv = cursive::Cursive::new();
        let result = view.on_command(&mut siv, &move_down());
        assert!(matches!(result, Ok(CommandResult::Ignored)));
    }

    #[test]
    fn failed_shows_not_available_right_now() {
        let mut view = ready_view(Outcome::Failed);
        assert!(draw(&mut view).contains("Radio is not available right now"));
        assert_eq!(view.title(), "Radio");
    }

    #[cfg(feature = "harness")]
    #[test]
    fn a_ready_view_reports_radio_even_when_its_inner_view_reports_no_state() {
        use crate::harness::{HarnessState, TabState};

        for kind in ["playlist", "tracks"] {
            let state = radio_state(None, kind);
            assert_eq!(state.view, "radio");
            assert_eq!(state.state.as_deref(), Some(kind));
            assert_eq!(state.tab, None);
            assert!(state.tabs.is_empty());
        }

        // An inner view with a state keeps its tab and rows.
        let inner = HarnessState {
            view: "list".into(),
            state: None,
            tab: Some("Tracks".into()),
            tabs: vec![TabState {
                name: "Tracks".into(),
                rows: 2,
                playable: 2,
                max: None,
                busy: false,
                state: None,
            }],
        };
        let state = radio_state(Some(inner.clone()), "tracks");
        assert_eq!(state.view, "radio");
        assert_eq!(state.state.as_deref(), Some("tracks"));
        assert_eq!(state.tab, inner.tab);
        assert_eq!(state.tabs, inner.tabs);
    }

    #[cfg(feature = "harness")]
    #[test]
    fn the_harness_state_follows_the_view() {
        let state = |view: &RadioView| {
            let state = view.harness_state().expect("a harness state");
            (state.view, state.state)
        };
        let radio = |kind: &str| ("radio".to_string(), Some(kind.to_string()));

        let (mut view, gate, redrawn) = gated_view(playlist_outcome());
        draw(&mut view);
        assert_eq!(state(&view), radio("loading"));
        gate.send(()).unwrap();
        redrawn.recv_timeout(WAIT).expect("the fetch never ended");
        draw(&mut view);
        assert_eq!(state(&view), radio("playlist"));
        let full = view.harness_state().unwrap();
        assert_eq!(full.tabs.len(), 1);
        assert_eq!(full.tabs[0].rows, 2);

        let view = ready_view(tracks_outcome());
        assert_eq!(state(&view), radio("tracks"));

        let view = ready_view(Outcome::Nothing);
        assert_eq!(state(&view), radio("empty"));
        let view = ready_view(Outcome::Failed);
        assert_eq!(state(&view), radio("empty"));
    }

    #[test]
    fn a_command_while_loading_is_not_handled() {
        let (mut view, _gate, _redrawn) = gated_view(tracks_outcome());
        draw(&mut view);
        let mut siv = cursive::Cursive::new();
        let result = view.on_command(&mut siv, &move_down());
        assert!(matches!(result, Ok(CommandResult::Ignored)));
    }

    #[test]
    fn a_radio_view_passes_save_view_to_its_playlist() {
        let mut view = ready_view(playlist_outcome());
        // A loaded library with no worker running: the follow stays queued, never sent.
        *view.library.is_done.write() = true;
        let mut siv = cursive::Cursive::new();
        let result = view.on_command(&mut siv, &Command::SaveView);
        assert!(matches!(result, Ok(CommandResult::Consumed(None))));
        assert_eq!(view.library.writer.pending(), 1);
        assert!(view.library.writer.is_pending("37i9dQZF1E8NeHo7e0HSUA"));
        assert_eq!(
            crate::ui::playlist::drain_jobs(&view.library),
            [(Some("37i9dQZF1E8NeHo7e0HSUA".into()), true)],
            "the one job is a follow of that playlist"
        );
    }

    #[test]
    fn save_view_while_loading_is_not_handled() {
        let (mut view, _gate, _redrawn) = gated_view(playlist_outcome());
        draw(&mut view);
        *view.library.is_done.write() = true;
        let mut siv = cursive::Cursive::new();
        let result = view.on_command(&mut siv, &Command::SaveView);
        assert!(matches!(result, Ok(CommandResult::Ignored)));
        assert_eq!(view.library.writer.pending(), 0, "nothing queued");
    }

    #[test]
    fn commands_reach_the_inner_view_once_ready() {
        let mut view = ready_view(tracks_outcome());
        let mut siv = cursive::Cursive::new();
        let result = view.on_command(&mut siv, &move_down());
        assert!(matches!(result, Ok(CommandResult::Consumed(None))));
    }

    #[test]
    fn closing_the_view_detaches_from_the_fetch() {
        let (queue, library) = env();
        let (gate, gate_rx) = mpsc::channel::<()>();
        let (report, wanted_rx) = mpsc::channel();
        let attached = open(
            &Registry::new(),
            None,
            move |wanted: &dyn Fn() -> bool| {
                gate_rx.recv_timeout(WAIT).expect("gate never opened");
                let still = wanted();
                let _ = report.send(still);
                still.then_some(Outcome::Nothing)
            },
            || {},
        );
        let view = RadioView::new(queue, library, attached);
        drop(view);
        gate.send(()).unwrap();
        assert_eq!(wanted_rx.recv_timeout(WAIT), Ok(false));
    }
}
