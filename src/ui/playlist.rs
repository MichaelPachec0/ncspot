use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use cursive::view::{View, ViewWrapper};
use cursive::{Cursive, Vec2};

use crate::command::{Command, ShiftMode, SortDirection, SortKey};
use crate::commands::CommandResult;
use crate::config::SortingOrder;
use crate::library::{Library, is_owned};
use crate::model::playable::Playable;
use crate::model::playlist::Playlist;
use crate::queue::Queue;

use crate::traits::ViewExt;
use crate::ui::listview::ListView;

const SORTED_NOTE: &str = "Sort is on: use 'sort custom' to reorder";
const NOT_OWNED_NOTE: &str = "Only your own or collaborative playlists can be reordered";

/// Whether the library's playlists revision moved on since the view last took the store copy.
fn needs_refresh(seen: u64, current: u64) -> bool {
    seen != current
}

/// The store's copy of playlist `id`, when it has its tracks loaded (a copy without them would
/// empty the view).
fn store_copy(library: &Library, id: &str) -> Option<Playlist> {
    library
        .playlists
        .read()
        .iter()
        .find(|p| p.id == id && p.tracks.is_some())
        .cloned()
}

/// The store's copy of playlist `id` while a write of it is queued or running, to open as is.
fn pending_copy(library: &Library, id: &str) -> Option<Playlist> {
    if library.writer.is_pending(id) {
        store_copy(library, id)
    } else {
        None
    }
}

/// Whether `a` and `b` show the same: name, revision, length and the (position, uri) of each
/// track.
fn same_playlist(a: &Playlist, b: &Playlist) -> bool {
    let key = |p: &Playlist| -> Vec<(usize, String)> {
        p.tracks
            .iter()
            .flatten()
            .map(|t| (t.list_index(), t.uri()))
            .collect()
    };
    a.name == b.name
        && a.snapshot_id == b.snapshot_id
        && a.num_tracks == b.num_tracks
        && key(a) == key(b)
}

/// Up (true) or down, and the row count, of `shift <mode> <amount>`: a negative amount flips
/// the direction, as in the queue.
pub fn shift_direction(mode: &ShiftMode, amount: i32) -> (bool, usize) {
    let up = matches!(mode, ShiftMode::Up) != amount.is_negative();
    (up, amount.unsigned_abs() as usize)
}

/// The user's own playlists and collaborative ones can be reordered (an unknown user owns
/// nothing).
fn may_reorder(playlist: &Playlist, user_id: Option<&str>) -> bool {
    playlist.collaborative || is_owned(&playlist.owner_id, user_id)
}

/// Save `key` and `direction` as the sort order of playlist `id`; `custom` removes the saved
/// order, so the rows are in server order again.
fn apply_sort(
    orders: &mut HashMap<String, SortingOrder>,
    id: &str,
    key: &SortKey,
    direction: &SortDirection,
) {
    match key {
        SortKey::Custom => {
            orders.remove(id);
        }
        _ => {
            orders.insert(
                id.to_string(),
                SortingOrder {
                    key: key.clone(),
                    direction: direction.clone(),
                },
            );
        }
    }
}

/// A playlist's tracks. `playlist` is the store's copy in server order (edits are queued on
/// the store and the view follows it); only the rows of `list` follow the saved sort order.
pub struct PlaylistView {
    playlist: Playlist,
    rows: Arc<RwLock<Vec<Playable>>>,
    list: ListView<Playable>,
    library: Arc<Library>,
    queue: Arc<Queue>,
    /// The `Library::playlists_rev` the view last took the store copy at.
    seen_rev: u64,
}

impl PlaylistView {
    pub fn new(queue: Arc<Queue>, library: Arc<Library>, playlist: &Playlist) -> Self {
        // Read first, as in a refresh: a write after it is seen on the next poll.
        let mut seen_rev = library.playlists_rev.load(Ordering::Relaxed);
        let playlist = match pending_copy(&library, &playlist.id) {
            // Queued writes: the store copy shows them (its cleared snapshot is theirs). A
            // reload would show the server copy without them and could not be stored anyway.
            Some(copy) => copy,
            None => {
                let mut playlist = playlist.clone();
                let cleared = playlist.tracks.is_some() && playlist.snapshot_id.is_empty();
                playlist.load_tracks(&queue.get_spotify());
                if cleared && !playlist.snapshot_id.is_empty() {
                    // Reloaded: store the current copy so the library matches the view,
                    // unless a sync stored a newer one meanwhile.
                    library.playlist_update_if_unchanged(&playlist, "");
                }
                seen_rev = library.playlists_rev.load(Ordering::Relaxed);
                playlist
            }
        };
        // An empty list until `show_tracks` builds the real one.
        let rows = Arc::new(RwLock::new(Vec::new()));
        let list = ListView::new(rows.clone(), queue.clone(), library.clone());
        let mut view = Self {
            playlist,
            rows,
            list,
            library,
            queue,
            seen_rev,
        };
        view.show_tracks();
        view
    }

    /// Build the list from the playlist's tracks in the saved sort order. The one place the
    /// list is built, so every list knows its container.
    fn show_tracks(&mut self) {
        self.rows = Arc::new(RwLock::new(sorted_rows(&self.library, &self.playlist)));
        self.list = ListView::new(self.rows.clone(), self.queue.clone(), self.library.clone());
        self.set_container();
    }

    /// Give the list a copy of the shown playlist, without its tracks, as its container, for
    /// the save and share entries of its context menu (they read the id, name, owner and
    /// snapshot). Called wherever the list or the playlist is replaced, so the menu never
    /// names a stale copy.
    fn set_container(&mut self) {
        let p = &self.playlist;
        self.list.set_container(Some(Playlist {
            id: p.id.clone(),
            name: p.name.clone(),
            owner_id: p.owner_id.clone(),
            owner_name: p.owner_name.clone(),
            snapshot_id: p.snapshot_id.clone(),
            num_tracks: p.num_tracks,
            tracks: None,
            collaborative: p.collaborative,
            cover_url: p.cover_url.clone(),
            tracks_unknown: p.tracks_unknown,
            web_loaded: p.web_loaded,
        }));
    }

    /// The playlist's name in the store: a rename (here or in the Playlists tab) or a sync
    /// updates the store, not this copy.
    fn stored_name(&self) -> Option<String> {
        self.library
            .playlists
            .read()
            .iter()
            .find(|p| p.id == self.playlist.id)
            .map(|p| p.name.clone())
    }

    /// Take the store's copy (queued edits are already applied to it) and show it, keeping the
    /// selected index.
    fn refresh_from_store(&mut self) {
        // Read first: an edit bumping the revision after this read is seen on the next poll.
        self.seen_rev = self.library.playlists_rev.load(Ordering::Relaxed);
        let Some(copy) = store_copy(&self.library, &self.playlist.id) else {
            // A store copy without tracks still has the current name (a rename), for the menu.
            if let Some(name) = self
                .stored_name()
                .filter(|name| *name != self.playlist.name)
            {
                self.playlist.name = name;
                self.set_container();
            }
            return;
        };
        if same_playlist(&self.playlist, &copy) {
            return;
        }
        self.playlist = copy;
        self.set_container();
        // In place: the list keeps its scroll position, selection and search.
        *self.rows.write() = sorted_rows(&self.library, &self.playlist);
        self.list.content_replaced();
    }

    /// Move the selected track `amount` rows (`shift up|down [amount]`); the note to show, if
    /// any. Refused in a sorted view or a playlist the user may not reorder. The move is
    /// queued and shown at once; the focus follows the track.
    fn shift(&mut self, mode: &ShiftMode, amount: i32) -> Option<String> {
        if self
            .library
            .cfg
            .state()
            .playlist_orders
            .contains_key(&self.playlist.id)
        {
            return Some(SORTED_NOTE.to_string());
        }
        if !may_reorder(&self.playlist, self.library.user_id.as_deref()) {
            return Some(NOT_OWNED_NOTE.to_string());
        }
        let (up, n) = shift_direction(mode, amount);
        let pos = self.list.get_selected_index();
        let row = self.rows.read().get(pos).cloned()?;
        if let Some(at) = self.library.queue_move(&self.playlist.id, &row, n, up) {
            self.refresh_from_store();
            self.list.move_focus_to(at);
        }
        None
    }

    /// `save view`: follow the shown playlist through the write queue, unless a check refuses.
    fn save_view(&self) -> Result<CommandResult, String> {
        let check = save_view_check(&self.library, &self.playlist);
        if let Some(note) = check.refusal() {
            return Err(note.to_string());
        }
        // As a row save of a playlist: queued, no note; the worker posts a failure.
        self.library.queue_follow(self.playlist.clone());
        Ok(CommandResult::Consumed(None))
    }

    /// The url `share view` copies: the shown playlist's, as sharing its row gives.
    #[cfg(feature = "share_clipboard")]
    fn view_share_url(&self) -> Option<String> {
        crate::traits::ListItem::share_url(&self.playlist)
    }
}

const SYNCING_NOTE: &str = "Library is still syncing, try again";
const OWN_NOTE: &str = "This is your own playlist";
const PENDING_NOTE: &str = "A change to this playlist is still pending";
const SAVED_NOTE: &str = "Already in your library";

/// What `save view` does with the playlist of the open view.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SaveView {
    /// The library has not finished loading, or a sync runs.
    Syncing,
    /// The user owns the playlist.
    Own,
    /// A write for the playlist is queued or running.
    Pending,
    /// The playlist is in the library already.
    AlreadySaved,
    /// None of the above: follow it.
    Follow,
}

impl SaveView {
    /// The note a refusal shows; `None` for [SaveView::Follow].
    fn refusal(&self) -> Option<&'static str> {
        match self {
            Self::Syncing => Some(SYNCING_NOTE),
            Self::Own => Some(OWN_NOTE),
            Self::Pending => Some(PENDING_NOTE),
            Self::AlreadySaved => Some(SAVED_NOTE),
            Self::Follow => None,
        }
    }
}

/// Whether `save view` may follow `playlist`: the checks in this order, first match wins.
/// Only reads; it queues nothing.
pub(crate) fn save_view_check(library: &Library, playlist: &Playlist) -> SaveView {
    if !*library.is_done.read() {
        SaveView::Syncing
    } else if is_owned(&playlist.owner_id, library.user_id.as_deref()) {
        SaveView::Own
    } else if library.writer.is_pending(&playlist.id) {
        SaveView::Pending
    } else if library.is_saved_playlist(playlist) {
        SaveView::AlreadySaved
    } else {
        SaveView::Follow
    }
}

/// The tracks of `playlist` in its saved sort order (server order when none is saved).
fn sorted_rows(library: &Library, playlist: &Playlist) -> Vec<Playable> {
    let order = library
        .cfg
        .state()
        .playlist_orders
        .get(&playlist.id)
        .cloned();
    let mut sorted = playlist.clone();
    if let Some(order) = order {
        sorted.sort(&order.key, &order.direction);
    }
    sorted.tracks.unwrap_or_default()
}

impl ViewWrapper for PlaylistView {
    wrap_impl!(self.list: ListView<Playable>);

    /// Follow the store after every event or redraw trigger (cursive lays the view out on each
    /// refresh), so a worker settle shows without a key press.
    fn wrap_layout(&mut self, size: Vec2) {
        let current = self.library.playlists_rev.load(Ordering::Relaxed);
        if needs_refresh(self.seen_rev, current) {
            self.refresh_from_store();
        }
        self.list.layout(size);
    }
}

impl ViewExt for PlaylistView {
    #[cfg(feature = "harness")]
    fn harness_state(&self) -> Option<crate::harness::HarnessState> {
        let mut state = self.list.harness_state()?;
        state.view = "playlist".into();
        Some(state)
    }

    fn title(&self) -> String {
        self.stored_name()
            .unwrap_or_else(|| self.playlist.name.clone())
    }

    fn playlist_id(&self) -> Option<String> {
        Some(self.playlist.id.clone())
    }

    fn title_sub(&self) -> String {
        if let Some(tracks) = self.playlist.tracks.as_ref() {
            let duration_secs = tracks.iter().map(|p| p.duration() as u64 / 1000).sum();
            let duration = std::time::Duration::from_secs(duration_secs);
            format!(
                "{} tracks, {}",
                tracks.len(),
                crate::utils::format_duration(&duration)
            )
        } else {
            "".to_string()
        }
    }

    fn on_command(&mut self, s: &mut Cursive, cmd: &Command) -> Result<CommandResult, String> {
        if let Command::SaveView = cmd {
            return self.save_view();
        }

        #[cfg(feature = "share_clipboard")]
        if let Command::ShareView = cmd {
            // The clipboard path of a row share in the list view.
            if let Some(url) = self.view_share_url() {
                crate::sharing::write_share(url).ok();
            }
            return Ok(CommandResult::Consumed(None));
        }

        if let Command::Delete = cmd {
            let pos = self.list.get_selected_index();
            // The row itself: its server position and uri (the rows may be sorted, `playlist`
            // is not).
            let Some(row) = self.rows.read().get(pos).cloned() else {
                return Ok(CommandResult::Consumed(None));
            };

            return match self.library.queue_remove(&self.playlist.id, &row) {
                Ok(()) => {
                    // The later rows moved one server position up.
                    self.refresh_from_store();
                    self.list.move_focus_to(pos);
                    Ok(CommandResult::Consumed(None))
                }
                Err(note) => Err(note),
            };
        }

        if let Command::Shift(mode, amount) = cmd {
            return Ok(CommandResult::Consumed(
                self.shift(mode, amount.unwrap_or(1)),
            ));
        }

        if let Command::Rename(name) = cmd {
            let note = self.library.queue_rename(&self.playlist.id, name);
            return Ok(CommandResult::Consumed(note));
        }

        if let Command::Pin | Command::Unpin = cmd {
            // The worker posts the failure note, if any.
            self.library
                .queue_pin(&self.playlist.id, matches!(cmd, Command::Pin));
            return Ok(CommandResult::Consumed(None));
        }

        if let Command::Sort(key, direction) = cmd {
            self.library.cfg.with_state_mut(|state| {
                apply_sort(
                    &mut state.playlist_orders,
                    &self.playlist.id,
                    key,
                    direction,
                );
            });

            self.show_tracks();
            return Ok(CommandResult::Consumed(None));
        }

        self.list.on_command(s, cmd)
    }
}

#[cfg(test)]
/// Take every queued job off the writer, without sending anything (the run closure is
/// the test's own): its playlist id and whether it is a follow.
pub(crate) fn drain_jobs(library: &Library) -> Vec<(Option<String>, bool)> {
    let mut jobs = Vec::new();
    while library
        .writer
        .step(|job, _| {
            jobs.push((
                job.playlist_id.clone(),
                matches!(job.kind, crate::playlist_writer::JobKind::Follow { .. }),
            ));
            true
        })
        .is_some()
    {}
    jobs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CACHE_VERSION, Config};
    use crate::events::EventManager;
    use crate::spotify::Spotify;
    use crate::ui::contextmenu::ContextMenu;

    /// A view of playlist "p" (owned by the user) holding the placeholder tracks `uris`, over
    /// a library with no worker running.
    fn test_view(uris: &[&str]) -> (PlaylistView, Arc<Library>) {
        let cfg = Config::new_for_test();
        cfg.with_state_mut(|s| s.cache_version = CACHE_VERSION);
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let mut library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        Arc::get_mut(&mut library).unwrap().user_id = Some("me".into());
        let tracks: Vec<Playable> = uris
            .iter()
            .enumerate()
            .map(|(i, uri)| {
                let mut playable = crate::playlist_items::placeholder(uri);
                playable.set_list_index(i);
                playable
            })
            .collect();
        let mut playlist = owned_by("me", false);
        playlist.snapshot_id = "s0".into();
        playlist.num_tracks = tracks.len();
        playlist.tracks = Some(tracks);
        *library.playlists.write() = vec![playlist.clone()];
        let queue = Arc::new(Queue::new(spotify, cfg, library.clone()));
        (
            PlaylistView::new(queue, library.clone(), &playlist),
            library,
        )
    }

    #[test]
    fn a_view_opened_on_pending_writes_shows_them() {
        let (mut view, library) = test_view(&["a", "b", "c"]);
        let before = view.playlist.clone();
        assert_eq!(view.shift(&ShiftMode::Down, 1), None);
        library.queue_rename("p", "renamed");
        // Opened from a copy taken before the writes (the Playlists tab's row).
        let queue = view.queue.clone();
        let reopened = PlaylistView::new(queue, library.clone(), &before);
        assert_eq!(view_uris(&reopened), ["b", "a", "c"]);
        assert_eq!(reopened.playlist.name, "renamed");
        assert!(
            reopened.playlist.snapshot_id.is_empty(),
            "the optimistic copy"
        );
        assert!(pending_copy(&library, "p").is_some(), "opened as is");
        assert!(!needs_refresh(
            reopened.seen_rev,
            library.playlists_rev.load(Ordering::Relaxed)
        ));
    }

    #[test]
    fn a_playlist_without_pending_writes_is_not_opened_as_is() {
        let (_view, library) = test_view(&["a"]);
        assert!(pending_copy(&library, "p").is_none());
    }

    fn view_uris(view: &PlaylistView) -> Vec<String> {
        view.rows.read().iter().map(Playable::uri).collect()
    }

    #[test]
    fn shift_queues_and_moves_the_focus_without_waiting() {
        let (mut view, library) = test_view(&["a", "b", "c"]);
        assert_eq!(view.shift(&ShiftMode::Down, 1), None);
        assert_eq!(view.list.get_selected_index(), 1);
        assert_eq!(view_uris(&view), ["b", "a", "c"]);
        let stored: Vec<String> = library.playlists.read()[0]
            .tracks
            .as_ref()
            .unwrap()
            .iter()
            .map(Playable::uri)
            .collect();
        assert_eq!(stored, ["b", "a", "c"], "the store holds the shown order");
    }

    #[test]
    fn the_view_takes_the_store_copy_when_the_revision_changes() {
        let (mut view, library) = test_view(&["a", "b", "c"]);
        let row = view.rows.read()[2].clone();
        library.queue_remove("p", &row).unwrap();
        assert_eq!(view_uris(&view), ["a", "b", "c"], "not yet polled");
        assert!(needs_refresh(
            view.seen_rev,
            library.playlists_rev.load(Ordering::Relaxed)
        ));
        view.refresh_from_store();
        assert_eq!(view_uris(&view), ["a", "b"]);
        assert!(!needs_refresh(
            view.seen_rev,
            library.playlists_rev.load(Ordering::Relaxed)
        ));
    }

    #[test]
    fn a_refresh_keeps_the_selected_index() {
        let (mut view, library) = test_view(&["a", "b", "c"]);
        view.list.move_focus_to(1);
        library.queue_rename("p", "new");
        view.refresh_from_store();
        assert_eq!(view.list.get_selected_index(), 1);
        view.list.move_focus_to(2);
        let row = view.rows.read()[2].clone();
        library.queue_remove("p", &row).unwrap();
        view.refresh_from_store();
        assert_eq!(view.list.get_selected_index(), 1, "clamped");
    }

    #[test]
    fn an_unrelated_rev_bump_leaves_the_list_untouched() {
        let (mut view, library) = test_view(&["a", "b", "c"]);
        view.list.move_focus_to(2);
        let rows = view.rows.clone();
        let before = view.seen_rev;
        library.playlists_rev.fetch_add(1, Ordering::Relaxed);
        view.refresh_from_store();
        assert_ne!(view.seen_rev, before, "the revision is taken");
        assert_eq!(view.list.get_selected_index(), 2);
        assert!(Arc::ptr_eq(&rows, &view.rows));
        // Mark the rows: an unchanged copy must not rewrite them.
        view.rows.write().truncate(1);
        view.refresh_from_store();
        assert_eq!(view_uris(&view), ["a"], "unchanged copy: no rebuild");
    }

    #[test]
    fn a_refresh_in_place_keeps_the_search_and_follows_the_rows() {
        let (mut view, library) = test_view(&["a", "b", "c"]);
        view.list.set_search_for_test("zzz", vec![2]);
        let row = view.rows.read()[0].clone();
        library.queue_remove("p", &row).unwrap();
        view.refresh_from_store();
        assert_eq!(view_uris(&view), ["b", "c"]);
        let (query, indexes) = view.list.search_for_test();
        assert_eq!(query, "zzz", "the search survives");
        assert_eq!(
            indexes,
            view.list.get_indexes_of("zzz"),
            "redone, not stale"
        );
        assert!(indexes.is_empty());
    }

    #[test]
    fn a_store_copy_without_tracks_is_not_taken() {
        let (_view, library) = test_view(&["a"]);
        assert!(store_copy(&library, "p").is_some());
        library.playlists.write()[0].tracks = None;
        assert!(store_copy(&library, "p").is_none());
        assert!(store_copy(&library, "other").is_none());
    }

    #[test]
    fn the_revision_check_is_a_change_check() {
        assert!(!needs_refresh(3, 3));
        assert!(needs_refresh(3, 4));
    }

    #[test]
    fn a_negative_amount_flips_the_direction() {
        assert_eq!(shift_direction(&ShiftMode::Up, 1), (true, 1));
        assert_eq!(shift_direction(&ShiftMode::Down, 3), (false, 3));
        assert_eq!(shift_direction(&ShiftMode::Down, -2), (true, 2));
        assert_eq!(shift_direction(&ShiftMode::Up, -1), (false, 1));
        assert_eq!(shift_direction(&ShiftMode::Up, 0), (true, 0));
    }

    fn owned_by(owner: &str, collaborative: bool) -> Playlist {
        Playlist {
            id: "p".into(),
            name: String::new(),
            owner_id: owner.into(),
            owner_name: None,
            snapshot_id: String::new(),
            num_tracks: 0,
            tracks: None,
            collaborative,
            cover_url: None,
            tracks_unknown: false,
            web_loaded: false,
        }
    }

    #[test]
    fn only_own_or_collaborative_playlists_reorder() {
        assert!(may_reorder(&owned_by("me", false), Some("me")));
        assert!(may_reorder(&owned_by("other", true), Some("me")));
        assert!(!may_reorder(&owned_by("other", false), Some("me")));
        assert!(!may_reorder(&owned_by("me", false), None), "unknown user");
        // Regression check: an empty owner id is nobody's.
        assert!(!may_reorder(&owned_by("", false), Some("me")));
        assert!(!may_reorder(&owned_by("", false), Some("")));
    }

    /// A view of playlist "p" owned by `owner`, over a library of user "me" that finished
    /// loading and has no worker running: a queued write stays queued and is never sent.
    /// The store is empty, so "p" is not in the library.
    fn save_view_env(owner: &str) -> (PlaylistView, Arc<Library>) {
        let (base, library) = test_view(&[]);
        library.playlists.write().clear();
        *library.is_done.write() = true;
        let mut playlist = owned_by(owner, false);
        playlist.name = "Mix".into();
        playlist.snapshot_id = "s0".into();
        playlist.tracks = Some(Vec::new());
        let queue = base.queue.clone();
        (
            PlaylistView::new(queue, library.clone(), &playlist),
            library,
        )
    }

    fn press(view: &mut PlaylistView, cmd: &Command) -> Result<CommandResult, String> {
        let mut siv = Cursive::new();
        view.on_command(&mut siv, cmd)
    }

    #[test]
    fn save_view_refuses_while_the_library_syncs() {
        // Own and stored too: the sync check comes first.
        let (mut view, library) = save_view_env("me");
        *library.playlists.write() = vec![view.playlist.clone()];
        *library.is_done.write() = false;
        assert_eq!(save_view_check(&library, &view.playlist), SaveView::Syncing);
        let result = press(&mut view, &Command::SaveView);
        assert_eq!(result.err().as_deref(), Some(SYNCING_NOTE));
        assert_eq!(SYNCING_NOTE, "Library is still syncing, try again");
        assert_eq!(library.writer.pending(), 0, "nothing queued");
    }

    #[test]
    fn save_view_refuses_an_own_playlist() {
        // Pending and stored too: the owner check comes before both.
        let (mut view, library) = save_view_env("me");
        *library.playlists.write() = vec![view.playlist.clone()];
        library.queue_pin("p", true);
        assert_eq!(save_view_check(&library, &view.playlist), SaveView::Own);
        let result = press(&mut view, &Command::SaveView);
        assert_eq!(result.err().as_deref(), Some(OWN_NOTE));
        assert_eq!(OWN_NOTE, "This is your own playlist");
        assert_eq!(
            drain_jobs(&library),
            [(Some("p".into()), false)],
            "only the pin"
        );
    }

    #[test]
    fn save_view_refuses_while_a_write_is_pending() {
        // Stored too: the pending check comes before the saved one.
        let (mut view, library) = save_view_env("other");
        *library.playlists.write() = vec![view.playlist.clone()];
        library.queue_pin("p", true);
        assert_eq!(save_view_check(&library, &view.playlist), SaveView::Pending);
        let result = press(&mut view, &Command::SaveView);
        assert_eq!(result.err().as_deref(), Some(PENDING_NOTE));
        assert_eq!(PENDING_NOTE, "A change to this playlist is still pending");
        assert_eq!(
            drain_jobs(&library),
            [(Some("p".into()), false)],
            "only the pin"
        );
    }

    #[test]
    fn an_own_playlist_with_an_unknown_user_is_already_saved() {
        // No known user: "me" is not recognized as the owner, so the stored copy answers.
        let cfg = Config::new_for_test();
        cfg.with_state_mut(|s| s.cache_version = CACHE_VERSION);
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        assert!(library.user_id.is_none());
        *library.is_done.write() = true;
        let mut playlist = owned_by("me", false);
        playlist.name = "Mix".into();
        playlist.snapshot_id = "s0".into();
        playlist.tracks = Some(Vec::new());
        *library.playlists.write() = vec![playlist.clone()];
        let queue = Arc::new(Queue::new(spotify, cfg, library.clone()));
        let mut view = PlaylistView::new(queue, library.clone(), &playlist);
        assert_eq!(
            save_view_check(&library, &view.playlist),
            SaveView::AlreadySaved
        );
        let result = press(&mut view, &Command::SaveView);
        assert_eq!(result.err().as_deref(), Some(SAVED_NOTE));
        assert!(drain_jobs(&library).is_empty(), "nothing queued");
    }

    #[test]
    fn save_view_says_already_in_your_library() {
        let (mut view, library) = save_view_env("other");
        *library.playlists.write() = vec![view.playlist.clone()];
        assert_eq!(
            save_view_check(&library, &view.playlist),
            SaveView::AlreadySaved
        );
        let result = press(&mut view, &Command::SaveView);
        assert_eq!(result.err().as_deref(), Some(SAVED_NOTE));
        assert_eq!(SAVED_NOTE, "Already in your library");
        assert_eq!(library.writer.pending(), 0, "nothing queued");
    }

    #[test]
    fn save_view_queues_one_follow() {
        let (mut view, library) = save_view_env("other");
        assert_eq!(save_view_check(&library, &view.playlist), SaveView::Follow);
        assert_eq!(library.writer.pending(), 0, "the check queues nothing");
        let result = press(&mut view, &Command::SaveView);
        assert!(matches!(result, Ok(CommandResult::Consumed(None))));
        assert_eq!(drain_jobs(&library), [(Some("p".into()), true)]);
    }

    #[test]
    fn two_quick_presses_queue_one_follow() {
        let (mut view, library) = save_view_env("other");
        let first = press(&mut view, &Command::SaveView);
        assert!(matches!(first, Ok(CommandResult::Consumed(None))));
        let second = press(&mut view, &Command::SaveView);
        assert_eq!(second.err().as_deref(), Some(PENDING_NOTE));
        assert_eq!(drain_jobs(&library), [(Some("p".into()), true)]);
    }

    #[cfg(feature = "share_clipboard")]
    #[test]
    fn share_view_shares_the_playlist_url() {
        use crate::traits::ListItem;
        let (view, _library) = save_view_env("other");
        assert_eq!(view.view_share_url(), view.playlist.share_url());
        assert_eq!(
            view.view_share_url().as_deref(),
            Some("https://open.spotify.com/user/other/playlist/p")
        );
    }

    /// The context menu of a track row, with `container` as the playlist it sits in.
    fn row_menu(
        view: &PlaylistView,
        container: Option<&Playlist>,
    ) -> cursive::views::NamedView<ContextMenu> {
        let row = crate::playlist_items::placeholder("spotify:track:4uLU6hMCjMI75M1A2tKUQC");
        ContextMenu::new(&row, view.queue.clone(), view.library.clone(), container)
    }

    fn labels(view: &PlaylistView, container: Option<&Playlist>) -> Vec<String> {
        row_menu(view, container).get_mut().labels_for_test()
    }

    const SAVE_MIX: &str = "Save playlist \"Mix\"";
    #[cfg(feature = "share_clipboard")]
    const SHARE_MIX: &str = "Share playlist \"Mix\"";

    /// The share entry of playlist "Mix": there only with the `share_clipboard` feature.
    fn share_mix() -> Vec<String> {
        #[cfg(feature = "share_clipboard")]
        return vec![SHARE_MIX.to_string()];
        #[cfg(not(feature = "share_clipboard"))]
        Vec::new()
    }

    #[test]
    fn the_menu_offers_save_and_share_of_the_container() {
        let (view, _library) = save_view_env("other");
        let own = labels(&view, None);
        assert!(!own.is_empty(), "the row has entries of its own");
        let mut expected = own.clone();
        expected.push(SAVE_MIX.to_string());
        expected.extend(share_mix());
        assert_eq!(labels(&view, Some(&view.playlist)), expected);
    }

    /// Puts the library in the state of one refusing check.
    type Setup = fn(&PlaylistView, &Library);

    #[test]
    fn save_is_left_out_when_the_check_refuses() {
        let cases: [(&str, Setup, SaveView); 4] = [
            (
                "other",
                |_, l| *l.is_done.write() = false,
                SaveView::Syncing,
            ),
            ("me", |_, _| {}, SaveView::Own),
            ("other", |_, l| l.queue_pin("p", true), SaveView::Pending),
            (
                "other",
                |v, l| *l.playlists.write() = vec![v.playlist.clone()],
                SaveView::AlreadySaved,
            ),
        ];
        for (owner, setup, refusal) in cases {
            let (view, library) = save_view_env(owner);
            setup(&view, &library);
            assert_eq!(save_view_check(&library, &view.playlist), refusal);
            let mut expected = labels(&view, None);
            expected.extend(share_mix());
            assert_eq!(labels(&view, Some(&view.playlist)), expected, "{refusal:?}");
            assert!(
                drain_jobs(&library).iter().all(|(_, follow)| !follow),
                "{refusal:?}: no follow queued"
            );
        }
    }

    #[test]
    fn there_are_no_container_entries_without_a_container() {
        let (view, _library) = save_view_env("other");
        let labels = labels(&view, None);
        assert!(
            !labels.iter().any(|l| l.contains("playlist \"")),
            "{labels:?}"
        );
        // A plain list (search results, the queue) has none.
        let plain = ListView::new(
            Arc::new(RwLock::new(Vec::<Playable>::new())),
            view.queue.clone(),
            view.library.clone(),
        );
        assert!(plain.container_for_test().is_none());
    }

    #[test]
    fn the_container_survives_a_sort() {
        let (mut view, _library) = test_view(&["a", "b"]);
        assert_eq!(
            view.list.container_for_test().map(|p| &p.id),
            Some(&"p".into())
        );
        let rows = view.rows.clone();
        let result = press(
            &mut view,
            &Command::Sort(SortKey::Title, SortDirection::Descending),
        );
        assert!(matches!(result, Ok(CommandResult::Consumed(None))));
        assert!(!Arc::ptr_eq(&rows, &view.rows), "a new list was built");
        assert_eq!(
            view.list.container_for_test().map(|p| &p.id),
            Some(&"p".into())
        );
    }

    #[test]
    fn the_container_follows_a_rename_of_a_store_copy_without_tracks() {
        let (mut view, library) = test_view(&["a"]);
        library.playlists.write()[0].tracks = None;
        assert_eq!(library.queue_rename("p", "renamed"), None);
        view.refresh_from_store();
        let container = view.list.container_for_test().cloned();
        assert_eq!(container.as_ref().map(|p| p.name.as_str()), Some("renamed"));
        #[cfg(feature = "share_clipboard")]
        assert!(
            labels(&view, container.as_ref()).contains(&"Share playlist \"renamed\"".to_string())
        );
        assert_eq!(view_uris(&view), ["a"], "the rows stay");
    }

    #[test]
    fn the_container_is_a_copy_without_the_tracks() {
        let (view, _library) = test_view(&["a", "b"]);
        assert!(view.playlist.tracks.is_some());
        let container = view.list.container_for_test().expect("a container");
        assert!(container.tracks.is_none());
        assert_eq!(
            (
                container.id.as_str(),
                container.owner_id.as_str(),
                container.snapshot_id.as_str()
            ),
            ("p", "me", "s0")
        );
    }

    #[test]
    fn the_container_follows_a_rename_in_the_store() {
        let (mut view, library) = test_view(&["a"]);
        library.queue_rename("p", "renamed");
        view.refresh_from_store();
        assert_eq!(
            view.list.container_for_test().map(|p| p.name.as_str()),
            Some("renamed")
        );
    }

    #[test]
    fn the_save_entry_carries_the_save_view_command() {
        let (view, library) = save_view_env("other");
        let mut menu = row_menu(&view, Some(&view.playlist));
        assert!(matches!(
            menu.get_mut().command_for_test(SAVE_MIX),
            Some(Command::SaveView)
        ));
        #[cfg(feature = "share_clipboard")]
        assert!(matches!(
            menu.get_mut().command_for_test(SHARE_MIX),
            Some(Command::ShareView)
        ));
        assert_eq!(
            library.writer.pending(),
            0,
            "building the menu queues nothing"
        );
    }

    #[test]
    fn sort_custom_removes_the_saved_order() {
        let mut orders = HashMap::new();
        apply_sort(
            &mut orders,
            "p",
            &SortKey::Title,
            &SortDirection::Descending,
        );
        assert!(orders.contains_key("p"));
        apply_sort(
            &mut orders,
            "p",
            &SortKey::Custom,
            &SortDirection::Ascending,
        );
        assert!(!orders.contains_key("p"));
    }
}
