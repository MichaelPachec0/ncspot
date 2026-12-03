use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::application::UserData;
use crate::command::{
    Command, GotoMode, JumpMode, MoveAmount, MoveMode, SeekDirection, ShiftMode, TargetMode, parse,
};
use crate::config::{Config, user_configuration_directory};
use crate::events::EventManager;
use crate::ext_traits::CursiveExt;
use crate::jukebox::ViewMode;
use crate::library::Library;
use crate::queue::{Queue, RepeatSetting};
use crate::spotify::{Spotify, VOLUME_PERCENT};
use crate::traits::{IntoBoxedViewExt, ListItem, ViewExt};
use crate::ui::contextmenu::{
    AddToPlaylistMenu, ContextMenu, SelectArtistActionMenu, SelectArtistMenu,
};
use crate::ui::help::HelpView;
use crate::ui::layout::Layout;
use crate::ui::modal::Modal;
use crate::ui::search_results::SearchResultsView;
use cursive::Cursive;
use cursive::event::{Event, Key};
use cursive::traits::View;
use cursive::views::Dialog;
use log::{debug, error, info};
use ncspot::CONFIGURATION_FILE_NAME;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The commands that only a view handles: the default handler refuses them as unsupported in
/// this view. The one list of them, matched by the default handler and by `unsupported_here`.
macro_rules! unsupported_commands {
    () => {
        Command::Queue
            | Command::PlayNext
            | Command::Play
            | Command::Save
            | Command::SaveQueue
            | Command::SaveView
            | Command::Add
            | Command::Delete
            | Command::Focus(_)
            | Command::Back
            | Command::Open(_)
            | Command::Menu(_)
            | Command::Goto(_)
            | Command::Move(_, _)
            | Command::Shift(_, _)
            | Command::Jump(_)
            | Command::Insert(_)
            | Command::ShowRecommendations(_)
            | Command::Sort(_, _)
            | Command::LyricsScrollUp
            | Command::LyricsScrollDown
            | Command::LyricsOffset(_)
            | Command::LyricsProviderCycle
            | Command::LyricsRefetch
            | Command::LyricsCopyLine
            | Command::LyricsCopyAll
            | Command::LyricsSeek
            | Command::JukeboxView(_)
            | Command::JukeboxBounce
            | Command::JukeboxSeekToBeat
            | Command::JukeboxSettings
            | Command::JukeboxGraphics
            | Command::JukeboxSongSettings
    };
}

/// Like [unsupported_commands], for the commands of the `share_clipboard` feature (match
/// arms using it carry that feature's `cfg`).
#[cfg(feature = "share_clipboard")]
macro_rules! unsupported_share_commands {
    () => {
        Command::Share(_) | Command::ShareView
    };
}

/// Upper bound for a count prefix, bounding the repeat loop.
const MAX_COUNT: usize = 9999;

/// Fold a digit into a count prefix, clamped to `max`. A leading `0` starts
/// no count (vim rule).
fn accumulate_count(current: usize, digit: u32, max: usize) -> usize {
    if digit == 0 && current == 0 {
        return 0;
    }
    current
        .saturating_mul(10)
        .saturating_add(digit as usize)
        .min(max)
}

pub enum CommandResult {
    Consumed(Option<String>),
    View(Box<dyn ViewExt>),
    Modal(Box<dyn View>),
    Ignored,
}

pub struct CommandManager {
    aliases: HashMap<String, String>,
    bindings: RefCell<HashMap<String, Vec<Command>>>,
    spotify: Spotify,
    queue: Arc<Queue>,
    library: Arc<Library>,
    config: Arc<Config>,
    events: EventManager,
    jukebox: Arc<crate::jukebox::Jukebox>,
    /// Pending vim-style repeat count (`0` means none), shared with the status
    /// bar so it can be shown while being typed.
    pending_count: Arc<AtomicUsize>,
    /// Set by the first quit that waits for playlist writes; a second quit goes straight through.
    quitting: Arc<AtomicBool>,
}

impl CommandManager {
    pub fn new(
        spotify: Spotify,
        queue: Arc<Queue>,
        library: Arc<Library>,
        config: Arc<Config>,
        events: EventManager,
        jukebox: Arc<crate::jukebox::Jukebox>,
    ) -> Self {
        let bindings = RefCell::new(Self::get_bindings(&config));
        Self {
            aliases: HashMap::new(),
            bindings,
            spotify,
            queue,
            library,
            config,
            events,
            jukebox,
            pending_count: Arc::new(AtomicUsize::new(0)),
            quitting: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shared read-only handle to the pending count, for the status bar.
    pub fn pending_count(&self) -> Arc<AtomicUsize> {
        self.pending_count.clone()
    }

    /// Append a digit to the pending count prefix.
    fn push_count_digit(&self, digit: u32) {
        let current = self.pending_count.load(Ordering::Relaxed);
        self.pending_count.store(
            accumulate_count(current, digit, MAX_COUNT),
            Ordering::Relaxed,
        );
    }

    /// Take and reset the pending count, defaulting to 1 when none was typed.
    fn take_count(&self) -> usize {
        match self.pending_count.swap(0, Ordering::Relaxed) {
            0 => 1,
            n => n,
        }
    }

    pub fn get_bindings(config: &Config) -> HashMap<String, Vec<Command>> {
        let config = config.values();
        let mut kb = if config.default_keybindings.unwrap_or(true) {
            Self::default_keybindings()
        } else {
            HashMap::new()
        };
        let custom_bindings: Option<HashMap<String, String>> = config.keybindings.clone();
        Self::merge_custom_bindings(&mut kb, custom_bindings.unwrap_or_default());
        kb
    }

    /// Put the custom bindings over the defaults in `kb`. A custom key replaces every default
    /// that parses to the same key event, whatever its text: a custom `V` replaces the
    /// default `Shift+v`, so the key does not run both. A custom binding whose commands do
    /// not parse is left out and replaces nothing.
    fn merge_custom_bindings(
        kb: &mut HashMap<String, Vec<Command>>,
        custom: HashMap<String, String>,
    ) {
        let mut parsed = Vec::new();
        for (key, commands) in custom {
            match parse(&commands) {
                Ok(cmds) => {
                    info!("Custom keybinding: {key} -> {cmds:?}");
                    parsed.push((key, cmds));
                }
                Err(err) => {
                    error!("Invalid command(s) for key {key}-\"{commands}\": {err}");
                }
            }
        }
        let custom_events: Vec<Event> = parsed
            .iter()
            .filter_map(|(key, _)| Self::parse_keybinding(key))
            .collect();
        kb.retain(|key, _| {
            Self::parse_keybinding(key).is_none_or(|event| !custom_events.contains(&event))
        });
        kb.extend(parsed);
    }

    pub fn register_aliases<S: Into<String>>(&mut self, name: S, aliases: Vec<S>) {
        let name = name.into();
        for a in aliases {
            self.aliases.insert(a.into(), name.clone());
        }
    }

    pub fn register_all(&mut self) {
        self.register_aliases("quit", vec!["q", "x"]);
        self.register_aliases("playpause", vec!["pause", "toggleplay", "toggleplayback"]);
        self.register_aliases("repeat", vec!["loop"]);
    }

    fn handle_default_commands(
        &self,
        s: &mut Cursive,
        cmd: &Command,
    ) -> Result<Option<String>, String> {
        match cmd {
            Command::Noop => Ok(None),
            Command::JukeboxToggle => {
                let on = self.jukebox.toggle();
                info!("Jukebox {}", if on { "enabled" } else { "disabled" });
                Ok(None)
            }
            Command::Quit => {
                // First q with writes pending: let the write in flight finish (at most
                // QUIT_GRACE), then quit through this same arm with `quitting` set.
                if self.library.writer.pending() > 0 && !self.quitting.swap(true, Ordering::Relaxed)
                {
                    self.library.writer.stop();
                    let sink = s.cb_sink().clone();
                    self.library.finish_writes_then(move || {
                        let _ = sink.send(Box::new(|s: &mut Cursive| {
                            if let Some(data) = s.user_data::<UserData>().cloned() {
                                data.cmd.handle(s, Command::Quit);
                            }
                        }));
                    });
                    return Ok(Some("Finishing changes...".into()));
                }
                self.library.reset_pending_writes();
                self.library.finish_playlist_save();
                let snap = self.queue.snapshot();
                let progress = self.spotify.get_current_progress();
                self.config.with_state_mut(|s| {
                    debug!(
                        "saving state, {} items, current track: {:?}",
                        snap.queue.len(),
                        snap.current_track
                    );
                    s.queuestate.queue.clone_from(&snap.queue);
                    s.queuestate.random_order.clone_from(&snap.random_order);
                    s.queuestate.current_track = snap.current_track;
                    s.queuestate.track_progress = progress;
                });
                self.config.save_state();
                s.quit();
                Ok(None)
            }
            Command::Redraw => {
                info!("Redrawing screen");
                s.clear();
                Ok(None)
            }
            Command::Stop => {
                self.queue.stop();
                Ok(None)
            }
            Command::Previous => {
                if self.spotify.get_current_progress() < Duration::from_secs(5) {
                    self.queue.previous();
                } else {
                    self.spotify.seek(0);
                }
                Ok(None)
            }
            Command::Next => {
                self.queue.next(true);
                Ok(None)
            }
            Command::Clear => {
                let queue = self.queue.clone();
                let confirmation = Dialog::text("Clear queue?")
                    .button("Yes", move |s| {
                        s.pop_layer();
                        queue.clear()
                    })
                    .dismiss_button("No");
                s.add_layer(Modal::new(confirmation));
                Ok(None)
            }
            Command::UpdateLibrary => {
                self.library.update_library(true);
                Ok(None)
            }
            // The Playlists tab and the playlist view handle these while on screen.
            Command::Pin | Command::Unpin => Ok(Some(crate::ui::playlists::PIN_HINT.to_string())),
            // The library view handles it while on screen.
            Command::UpdateTab => Ok(Some(crate::ui::library::UPDATE_TAB_HINT.to_string())),
            Command::TogglePlay => {
                self.queue.toggleplayback();
                Ok(None)
            }
            Command::Shuffle(mode) => {
                let mode = mode.unwrap_or_else(|| !self.queue.get_shuffle());
                self.queue.set_shuffle(mode);
                Ok(None)
            }
            Command::Repeat(mode) => {
                let mode = mode.unwrap_or_else(|| match self.queue.get_repeat() {
                    RepeatSetting::None => RepeatSetting::RepeatPlaylist,
                    RepeatSetting::RepeatPlaylist => RepeatSetting::RepeatTrack,
                    RepeatSetting::RepeatTrack => RepeatSetting::None,
                });

                self.queue.set_repeat(mode);
                Ok(None)
            }
            Command::Seek(direction) => {
                match *direction {
                    SeekDirection::Relative(rel) => self.spotify.seek_relative(rel),
                    SeekDirection::Absolute(abs) => self.spotify.seek(abs),
                }
                Ok(None)
            }
            Command::VolumeUp(amount) => {
                let volume = self
                    .spotify
                    .volume()
                    .saturating_add(VOLUME_PERCENT.saturating_mul(*amount));
                self.spotify.set_volume(volume, true);
                Ok(None)
            }
            Command::VolumeDown(amount) => {
                let volume = self
                    .spotify
                    .volume()
                    .saturating_sub(VOLUME_PERCENT.saturating_mul(*amount));
                debug!("vol {volume}");
                self.spotify.set_volume(volume, true);
                Ok(None)
            }
            Command::Help => {
                let view = Box::new(HelpView::new(self.bindings.borrow().clone()));
                s.call_on_name("main", move |v: &mut Layout| v.push_view(view));
                Ok(None)
            }
            Command::ReloadConfig => {
                self.config.reload().map_err(|_| {
                    format!(
                        "Failed to reload configuration. Fix errors in {} and try again.",
                        user_configuration_directory()
                            .map(|ref mut path| {
                                path.push(CONFIGURATION_FILE_NAME);
                                path.to_string_lossy().to_string()
                            })
                            .expect("configuration directory expected but not found")
                    )
                })?;

                // update theme
                let theme = self.config.build_theme();
                s.set_theme(theme);

                // update bindings
                self.unregister_keybindings(s);
                self.bindings.replace(Self::get_bindings(&self.config));
                self.register_keybindings(s);
                Ok(None)
            }
            Command::NewPlaylist(name) => {
                // The worker posts the failure note, if any.
                self.library.queue_create(name);
                Ok(None)
            }
            Command::Search(term) => {
                let view = if !term.is_empty() {
                    Some(SearchResultsView::new(
                        term.clone(),
                        self.events.clone(),
                        self.queue.clone(),
                        self.library.clone(),
                    ))
                } else {
                    None
                };
                s.call_on_name("main", |v: &mut Layout| {
                    v.set_screen("search");
                    if let Some(results) = view {
                        v.push_view(results.into_boxed_view_ext())
                    }
                });
                Ok(None)
            }
            Command::Logout => {
                self.spotify.shutdown();

                let mut credentials_path = crate::config::cache_path("librespot");
                credentials_path.push("credentials.json");
                std::fs::remove_file(credentials_path).unwrap();

                s.quit();
                Ok(None)
            }
            Command::Execute(cmd) => {
                log::info!("Executing command: {cmd}");
                let cmd = std::ffi::CString::new(cmd.clone()).unwrap();
                let result = unsafe { libc::system(cmd.as_ptr()) };
                log::info!("Exit code: {result}");
                Ok(None)
            }
            Command::Reconnect => {
                self.spotify.reconnect();
                Ok(None)
            }
            Command::AddCurrent => {
                if let Some(track) = self.queue.get_current()
                    && let Some(track) = track.track()
                {
                    let dialog = ContextMenu::add_track_dialog(self.library.clone(), track);
                    s.add_layer(dialog);
                }
                Ok(None)
            }
            Command::SaveCurrent => {
                if let Some(mut track) = self.queue.get_current() {
                    track.save(&self.library);
                }
                Ok(None)
            }

            Command::Rename(_) => Err(crate::library::RENAME_HINT.to_string()),
            Command::Sort(crate::command::SortKey::Custom, _) => {
                Err("sort custom works in a playlist".to_string())
            }

            unsupported_commands!() => Err(unsupported_text(cmd)),
            #[cfg(feature = "share_clipboard")]
            unsupported_share_commands!() => Err(unsupported_text(cmd)),
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::Dump(path)) => {
                // Read before this command's own result replaces the last error.
                let (title, state, error) = s
                    .call_on_name("main", |v: &mut Layout| v.harness_view())
                    .unwrap_or_default();
                let dump = crate::harness::build_dump(
                    title,
                    state,
                    error,
                    &self.spotify,
                    *self.library.is_done.read(),
                    crate::harness::PlaylistCounts {
                        stored: self.library.playlists.read().len(),
                        layout: self
                            .library
                            .playlist_layout
                            .read()
                            .iter()
                            .filter(|e| {
                                matches!(e, crate::playlist_layout::LayoutEntry::Playlist(_))
                            })
                            .count(),
                        last_test_len: crate::harness::last_test_len(&self.library),
                        last_test_order: crate::harness::last_test_order(&self.library),
                        last_test_renamed: crate::harness::last_test_renamed(&self.library),
                        sync_ms: self.library.last_playlist_sync_ms(),
                        library_sync_ms: self.library.last_library_sync_ms(),
                    },
                    self.library.writer.pending(),
                );
                let mut dump = dump;
                dump.queue = crate::harness::queue_dump(&self.queue);
                if crate::harness::take_test_playlists_request() {
                    dump.test_playlists =
                        crate::harness::test_playlist_names(&self.library, &self.spotify)?;
                }
                crate::harness::write_dump(std::path::Path::new(path), &dump).map_err(|e| {
                    error!("harness dump to {path} failed: {e}");
                    format!("harness dump failed: {e}")
                })?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::OpenLibrary(tab)) => {
                let tab = tab
                    .as_ref()
                    .map(|tab| {
                        serde_json::from_value::<crate::config::LibraryTab>(
                            serde_json::Value::String(tab.clone()),
                        )
                        .map_err(|_| format!("harness open library: unknown tab {tab}"))
                    })
                    .transpose()?;
                s.call_on_name("main", |v: &mut Layout| v.set_screen("library"));
                if let Some(tab) = tab {
                    s.call_on_name("library", |v: &mut crate::ui::library::LibraryView| {
                        v.select_tab(&tab)
                    });
                }
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::NewPlaylistTest) => {
                crate::harness::new_playlist_test(&self.library)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::TestPlaylists) => {
                crate::harness::request_test_playlists();
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::PlaylistAddTest(n)) => {
                crate::harness::playlist_add_test(&self.library, *n)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::PlaylistRemoveTest(index)) => {
                crate::harness::playlist_remove_test(&self.library, *index)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::PlaylistOverwriteTest(n)) => {
                crate::harness::playlist_overwrite_test(&self.library, *n)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::PlaylistMoveTest(index, n)) => {
                crate::harness::playlist_move_test(&self.library, *index, *n)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::PlaylistRenameTest) => {
                crate::harness::playlist_rename_test(&self.library)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::UnfollowRecorded(n)) => {
                crate::harness::unfollow_recorded(&self.library, &self.spotify, *n)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::DropSession) => {
                self.spotify.drop_session();
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::QueueLiked(n)) => {
                crate::harness::queue_liked(&self.queue, &self.library, *n)?;
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::QueuePlay(index)) => {
                self.queue.play(*index, true, false);
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::QueueRemove(index)) => {
                self.queue.remove(*index);
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::QueueMove(from, to)) => {
                self.queue.shift(*from, *to);
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::Save(target)) => {
                crate::harness::start_item_write(
                    self.queue.clone(),
                    self.library.clone(),
                    target.clone(),
                    false,
                );
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::Unsave(target)) => {
                crate::harness::start_item_write(
                    self.queue.clone(),
                    self.library.clone(),
                    target.clone(),
                    true,
                );
                Ok(None)
            }
            #[cfg(feature = "harness")]
            Command::Harness(crate::command::HarnessCommand::Open(target)) => {
                let view =
                    crate::harness::open_view(self.queue.clone(), self.library.clone(), target)?;
                s.call_on_name("main", move |v: &mut Layout| v.push_view(view));
                Ok(None)
            }
        }
    }

    fn handle_callbacks(&self, s: &mut Cursive, cmd: &Command) -> Result<Option<String>, String> {
        let local = if let Some(mut contextmenu) = s.find_name::<ContextMenu>("contextmenu") {
            contextmenu.on_command(s, cmd)?
        } else if let Some(mut add_track_menu) = s.find_name::<AddToPlaylistMenu>("addtrackmenu") {
            add_track_menu.on_command(s, cmd)?
        } else if let Some(mut select_artist) = s.find_name::<SelectArtistMenu>("selectartist") {
            select_artist.on_command(s, cmd)?
        } else if let Some(mut select_artist_action) =
            s.find_name::<SelectArtistActionMenu>("selectartistaction")
        {
            select_artist_action.on_command(s, cmd)?
        } else {
            s.on_layout(|siv, mut l| l.on_command(siv, cmd))?
        };

        if let CommandResult::Consumed(output) = local {
            Ok(output)
        } else if let CommandResult::Modal(modal) = local {
            s.add_layer(modal);
            Ok(None)
        } else if let CommandResult::View(view) = local {
            s.call_on_name("main", move |v: &mut Layout| {
                v.push_view(view);
            });

            Ok(None)
        } else {
            self.handle_default_commands(s, cmd)
        }
    }

    pub fn handle(&self, s: &mut Cursive, cmd: Command) {
        let result = self.handle_callbacks(s, &cmd);

        s.call_on_name("main", |v: &mut Layout| {
            v.set_result(result);
        });

        s.on_event(Event::Refresh);
    }

    pub fn register_keybinding<E: Into<cursive::event::Event>>(
        &self,
        cursive: &mut Cursive,
        event: E,
        commands: Vec<Command>,
    ) {
        cursive.add_global_callback(event, move |s| {
            if let Some(data) = s.user_data::<UserData>().cloned() {
                // Eligible bindings run `count` times; others run once and drop it.
                let count = data.cmd.take_count();
                let eligible = commands.iter().all(Command::accepts_count);

                // Collapse a repeated single-command binding into one operation
                // where looping would multiply a side effect: re-seeking the
                // async player position, spamming volume updates, or loading a
                // track per skip. Everything else just repeats the loop below.
                if eligible
                    && count > 1
                    && let [command] = commands.as_slice()
                {
                    if let Some(scaled) = command.scaled(count) {
                        data.cmd.handle(s, scaled);
                        return;
                    }
                    match command {
                        Command::Next => {
                            data.cmd.queue.skip(count as isize);
                            return;
                        }
                        Command::Previous => {
                            data.cmd.queue.skip(-(count as isize));
                            return;
                        }
                        _ => {}
                    }
                }

                let repeats = if eligible { count } else { 1 };
                for _ in 0..repeats {
                    for command in commands.iter().cloned() {
                        data.cmd.handle(s, command);
                    }
                }
            }
        });
    }

    pub fn unregister_keybindings(&self, cursive: &mut Cursive) {
        let kb = self.bindings.borrow();

        for k in kb.keys() {
            if let Some(binding) = Self::parse_keybinding(k) {
                cursive.clear_global_callbacks(binding);
            }
        }
    }

    pub fn register_keybindings(&self, cursive: &mut Cursive) {
        let kb = self.bindings.borrow();

        for (k, v) in kb.iter() {
            if let Some(binding) = Self::parse_keybinding(k) {
                self.register_keybinding(cursive, binding, v.clone());
            } else {
                error!("Could not parse keybinding: \"{k}\"");
            }
        }

        // Register a vim-style count accumulator for each digit the user
        // hasn't bound to something else.
        for digit in 0..=9u32 {
            if kb.contains_key(&digit.to_string()) {
                continue;
            }
            let key = char::from_digit(digit, 10).expect("0..=9 is a valid digit");
            // Clear first so `:reload` can't stack duplicate accumulators.
            cursive.clear_global_callbacks(Event::Char(key));
            cursive.add_global_callback(Event::Char(key), move |s| {
                if let Some(data) = s.user_data::<UserData>().cloned() {
                    data.cmd.push_count_digit(digit);
                    // Repaint the count indicator.
                    s.on_event(Event::Refresh);
                }
            });
        }
    }

    fn default_keybindings() -> HashMap<String, Vec<Command>> {
        let mut kb = HashMap::new();

        kb.insert("q".into(), vec![Command::Quit]);
        kb.insert("Ctrl+l".into(), vec![Command::Redraw]);
        kb.insert("Shift+p".into(), vec![Command::TogglePlay]);
        kb.insert("u".into(), vec![Command::UpdateTab]);
        kb.insert("Shift+u".into(), vec![Command::UpdateLibrary]);
        kb.insert("Shift+s".into(), vec![Command::Stop]);
        kb.insert("<".into(), vec![Command::Previous]);
        kb.insert(">".into(), vec![Command::Next]);
        kb.insert("c".into(), vec![Command::Clear]);
        kb.insert(
            "Space".into(),
            vec![
                Command::Queue,
                Command::Move(MoveMode::Down, Default::default()),
            ],
        );
        kb.insert(
            ".".into(),
            vec![
                Command::PlayNext,
                Command::Move(MoveMode::Down, Default::default()),
            ],
        );
        kb.insert("Enter".into(), vec![Command::Play]);
        kb.insert("n".into(), vec![Command::Jump(JumpMode::Next)]);
        kb.insert("Shift+n".into(), vec![Command::Jump(JumpMode::Previous)]);
        kb.insert("s".into(), vec![Command::Save]);
        kb.insert("Ctrl+s".into(), vec![Command::SaveQueue]);
        kb.insert("Shift+v".into(), vec![Command::SaveView]);
        kb.insert("d".into(), vec![Command::Delete]);
        kb.insert(
            "f".into(),
            vec![Command::Seek(SeekDirection::Relative(1000))],
        );
        kb.insert(
            "b".into(),
            vec![Command::Seek(SeekDirection::Relative(-1000))],
        );
        kb.insert(
            "Shift+f".into(),
            vec![Command::Seek(SeekDirection::Relative(10000))],
        );
        kb.insert(
            "Shift+b".into(),
            vec![Command::Seek(SeekDirection::Relative(-10000))],
        );
        kb.insert("+".into(), vec![Command::VolumeUp(1)]);
        kb.insert("]".into(), vec![Command::VolumeUp(5)]);
        kb.insert("-".into(), vec![Command::VolumeDown(1)]);
        kb.insert("[".into(), vec![Command::VolumeDown(5)]);

        kb.insert("r".into(), vec![Command::Repeat(None)]);
        kb.insert("z".into(), vec![Command::Shuffle(None)]);

        #[cfg(feature = "share_clipboard")]
        {
            kb.insert("x".into(), vec![Command::Share(TargetMode::Selected)]);
            kb.insert("Shift+x".into(), vec![Command::Share(TargetMode::Current)]);
            kb.insert("Alt+v".into(), vec![Command::ShareView]);
        }

        kb.insert("F1".into(), vec![Command::Focus("queue".into())]);
        kb.insert("F2".into(), vec![Command::Focus("search".into())]);
        kb.insert("F3".into(), vec![Command::Focus("library".into())]);
        #[cfg(feature = "cover")]
        kb.insert("F7".into(), vec![Command::Focus("cover".into())]);
        kb.insert(
            "F8".into(),
            vec![
                Command::Focus("jukebox".into()),
                Command::JukeboxView(Some(ViewMode::Pitch)),
            ],
        );
        kb.insert("F9".into(), vec![Command::Focus("lyrics".into())]);
        kb.insert("F10".into(), vec![Command::Focus("jukebox".into())]);
        kb.insert("?".into(), vec![Command::Help]);
        kb.insert("Esc".into(), vec![Command::Back]);
        kb.insert("Backspace".into(), vec![Command::Back]);

        kb.insert("o".into(), vec![Command::Open(TargetMode::Selected)]);
        kb.insert("Shift+o".into(), vec![Command::Menu(TargetMode::Selected)]);
        kb.insert("Alt+o".into(), vec![Command::Menu(TargetMode::Current)]);
        kb.insert("a".into(), vec![Command::Goto(GotoMode::Album)]);
        kb.insert("Shift+a".into(), vec![Command::Goto(GotoMode::Artist)]);

        kb.insert(
            "m".into(),
            vec![Command::ShowRecommendations(TargetMode::Selected)],
        );
        kb.insert(
            "Shift+m".into(),
            vec![Command::ShowRecommendations(TargetMode::Current)],
        );

        kb.insert(
            "Up".into(),
            vec![Command::Move(MoveMode::Up, Default::default())],
        );
        kb.insert(
            "p".into(),
            vec![Command::Move(MoveMode::Playing, Default::default())],
        );
        kb.insert(
            "Down".into(),
            vec![Command::Move(MoveMode::Down, Default::default())],
        );
        kb.insert(
            "Left".into(),
            vec![Command::Move(MoveMode::Left, Default::default())],
        );
        kb.insert(
            "Right".into(),
            vec![Command::Move(MoveMode::Right, Default::default())],
        );
        kb.insert(
            "PageUp".into(),
            vec![Command::Move(MoveMode::Up, MoveAmount::Integer(5))],
        );
        kb.insert(
            "PageDown".into(),
            vec![Command::Move(MoveMode::Down, MoveAmount::Integer(5))],
        );
        kb.insert(
            "Home".into(),
            vec![Command::Move(MoveMode::Up, MoveAmount::Extreme)],
        );
        kb.insert(
            "End".into(),
            vec![Command::Move(MoveMode::Down, MoveAmount::Extreme)],
        );
        kb.insert(
            "k".into(),
            vec![Command::Move(MoveMode::Up, Default::default())],
        );
        kb.insert(
            "j".into(),
            vec![Command::Move(MoveMode::Down, Default::default())],
        );
        kb.insert(
            "h".into(),
            vec![Command::Move(MoveMode::Left, Default::default())],
        );
        kb.insert(
            "l".into(),
            vec![Command::Move(MoveMode::Right, Default::default())],
        );

        kb.insert(
            "Ctrl+p".into(),
            vec![Command::Move(MoveMode::Up, Default::default())],
        );
        kb.insert(
            "Ctrl+n".into(),
            vec![Command::Move(MoveMode::Down, Default::default())],
        );
        kb.insert(
            "Ctrl+a".into(),
            vec![Command::Move(MoveMode::Left, Default::default())],
        );
        kb.insert(
            "Ctrl+e".into(),
            vec![Command::Move(MoveMode::Right, Default::default())],
        );

        kb.insert("Shift+Up".into(), vec![Command::Shift(ShiftMode::Up, None)]);
        kb.insert(
            "Shift+Down".into(),
            vec![Command::Shift(ShiftMode::Down, None)],
        );

        kb.insert(
            "g".into(),
            vec![Command::Move(MoveMode::Up, MoveAmount::Extreme)],
        );
        kb.insert(
            "Shift+g".into(),
            vec![Command::Move(MoveMode::Down, MoveAmount::Extreme)],
        );

        #[cfg(feature = "share_clipboard")]
        kb.insert(
            "Ctrl+v".into(),
            vec![Command::Insert(crate::command::InsertSource::Clipboard)],
        );

        kb
    }

    fn parse_key(key: &str) -> Event {
        match key {
            "Enter" => Event::Key(Key::Enter),
            "Space" => Event::Char(" ".chars().next().unwrap()),
            "Tab" => Event::Key(Key::Tab),
            "Backspace" => Event::Key(Key::Backspace),
            "Esc" => Event::Key(Key::Esc),
            "Left" => Event::Key(Key::Left),
            "Right" => Event::Key(Key::Right),
            "Up" => Event::Key(Key::Up),
            "Down" => Event::Key(Key::Down),
            "Ins" => Event::Key(Key::Ins),
            "Del" => Event::Key(Key::Del),
            "Home" => Event::Key(Key::Home),
            "End" => Event::Key(Key::End),
            "PageUp" => Event::Key(Key::PageUp),
            "PageDown" => Event::Key(Key::PageDown),
            "PauseBreak" => Event::Key(Key::PauseBreak),
            "NumpadCenter" => Event::Key(Key::NumpadCenter),
            "F0" => Event::Key(Key::F0),
            "F1" => Event::Key(Key::F1),
            "F2" => Event::Key(Key::F2),
            "F3" => Event::Key(Key::F3),
            "F4" => Event::Key(Key::F4),
            "F5" => Event::Key(Key::F5),
            "F6" => Event::Key(Key::F6),
            "F7" => Event::Key(Key::F7),
            "F8" => Event::Key(Key::F8),
            "F9" => Event::Key(Key::F9),
            "F10" => Event::Key(Key::F10),
            "F11" => Event::Key(Key::F11),
            "F12" => Event::Key(Key::F12),
            s => Event::Char(s.chars().next().unwrap()),
        }
    }

    fn parse_keybinding(kb: &str) -> Option<cursive::event::Event> {
        let mut split = kb.split('+');
        if kb != "+" && split.clone().count() == 2 {
            let modifier = split.next().unwrap();
            let key = split.next().unwrap();
            let parsed = Self::parse_key(key);
            if let Event::Key(parsed) = parsed {
                match modifier {
                    "Shift" => Some(Event::Shift(parsed)),
                    "Alt" => Some(Event::Alt(parsed)),
                    "Ctrl" => Some(Event::Ctrl(parsed)),
                    _ => None,
                }
            } else if let Event::Char(parsed) = parsed {
                match modifier {
                    "Shift" => Some(Event::Char(parsed.to_uppercase().next().unwrap())),
                    "Alt" => Some(Event::AltChar(parsed)),
                    "Ctrl" => Some(Event::CtrlChar(parsed)),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            Some(Self::parse_key(kb))
        }
    }
}

/// The error text for a command no view handles, or `None` for a command that
/// is handled elsewhere. For the tests: it matches on the same lists as the default handler,
/// so they pin those lists.
#[cfg(test)]
pub(crate) fn unsupported_here(cmd: &Command) -> Option<String> {
    match cmd {
        unsupported_commands!() => Some(unsupported_text(cmd)),
        #[cfg(feature = "share_clipboard")]
        unsupported_share_commands!() => Some(unsupported_text(cmd)),
        _ => None,
    }
}

/// The error the default handler gives a command no view handled.
fn unsupported_text(cmd: &Command) -> String {
    format!(
        "The command \"{}\" is unsupported in this view",
        cmd.basename()
    )
}

#[cfg(test)]
mod tests {
    use super::{CommandManager, MAX_COUNT, accumulate_count, unsupported_here};
    use crate::command::Command;

    #[test]
    fn f8_opens_the_jukebox_in_the_pitch_view() {
        use crate::jukebox::ViewMode;
        let kb = CommandManager::default_keybindings();
        assert!(!kb.contains_key("F11"));
        #[cfg(feature = "cover")]
        assert!(matches!(
            kb.get("F7").map(Vec::as_slice),
            Some([Command::Focus(screen)]) if screen == "cover"
        ));
        assert!(matches!(
            kb.get("F8").map(Vec::as_slice),
            Some([Command::Focus(screen), Command::JukeboxView(Some(ViewMode::Pitch))])
                if screen == "jukebox"
        ));
    }

    #[test]
    fn shift_v_and_alt_v_are_bound_by_default() {
        let kb = CommandManager::default_keybindings();
        assert!(matches!(
            kb.get("Shift+v").map(Vec::as_slice),
            Some([Command::SaveView])
        ));
        assert_eq!(
            CommandManager::parse_keybinding("Shift+v"),
            Some(cursive::event::Event::Char('V'))
        );
        #[cfg(feature = "share_clipboard")]
        {
            assert!(matches!(
                kb.get("Alt+v").map(Vec::as_slice),
                Some([Command::ShareView])
            ));
            assert_eq!(
                CommandManager::parse_keybinding("Alt+v"),
                Some(cursive::event::Event::AltChar('v'))
            );
        }
    }

    #[test]
    fn menu_keys_and_open_keys_are_bound_by_default() {
        use crate::command::TargetMode;
        let kb = CommandManager::default_keybindings();
        assert!(matches!(
            kb.get("Shift+o").map(Vec::as_slice),
            Some([Command::Menu(TargetMode::Selected)])
        ));
        assert!(matches!(
            kb.get("Alt+o").map(Vec::as_slice),
            Some([Command::Menu(TargetMode::Current)])
        ));
        assert!(matches!(
            kb.get("o").map(Vec::as_slice),
            Some([Command::Open(TargetMode::Selected)])
        ));
        assert!(
            !kb.values()
                .flatten()
                .any(|c| matches!(c, Command::Open(TargetMode::Current))),
            "no default key maps to open current"
        );
        assert_eq!(
            CommandManager::parse_keybinding("Alt+o"),
            Some(cursive::event::Event::AltChar('o'))
        );
    }

    fn merged(custom: &[(&str, &str)]) -> std::collections::HashMap<String, Vec<Command>> {
        let mut kb = CommandManager::default_keybindings();
        let custom = custom
            .iter()
            .map(|(key, cmd)| (key.to_string(), cmd.to_string()))
            .collect();
        CommandManager::merge_custom_bindings(&mut kb, custom);
        kb
    }

    #[test]
    fn a_custom_capital_letter_replaces_the_default_shift_letter() {
        let kb = merged(&[("V", "noop")]);
        assert!(!kb.contains_key("Shift+v"), "the default Shift+v is gone");
        assert!(matches!(
            kb.get("V").map(Vec::as_slice),
            Some([Command::Noop])
        ));
    }

    #[test]
    fn every_default_shift_letter_gives_way_to_its_capital() {
        let defaults = CommandManager::default_keybindings();
        let shifted: Vec<String> = defaults
            .keys()
            .filter(|key| {
                key.strip_prefix("Shift+")
                    .is_some_and(|rest| rest.len() == 1 && rest.chars().all(char::is_alphabetic))
            })
            .cloned()
            .collect();
        assert!(shifted.len() > 5, "{shifted:?}");
        for key in shifted {
            let capital = key["Shift+".len()..].to_uppercase();
            let kb = merged(&[(capital.as_str(), "noop")]);
            assert!(
                !kb.contains_key(&key),
                "{key} stays next to a custom {capital}"
            );
            assert_eq!(kb.len(), defaults.len(), "{key}: only the default left");
        }
    }

    #[test]
    fn a_custom_shift_letter_still_replaces_its_default() {
        let kb = merged(&[("Shift+v", "noop")]);
        assert!(matches!(
            kb.get("Shift+v").map(Vec::as_slice),
            Some([Command::Noop])
        ));
        assert_eq!(kb.len(), CommandManager::default_keybindings().len());
    }

    #[test]
    fn a_custom_key_with_a_bad_command_replaces_nothing() {
        let kb = merged(&[("V", "not a command at all")]);
        assert!(!kb.contains_key("V"));
        assert!(matches!(
            kb.get("Shift+v").map(Vec::as_slice),
            Some([Command::SaveView])
        ));
    }

    #[test]
    fn an_unrelated_custom_key_removes_nothing() {
        let defaults = CommandManager::default_keybindings();
        let kb = merged(&[("F12", "noop")]);
        assert_eq!(kb.len(), defaults.len() + 1);
        assert!(defaults.keys().all(|key| kb.contains_key(key)));
    }

    #[cfg(not(feature = "share_clipboard"))]
    #[test]
    fn there_is_no_alt_v_binding_without_share() {
        assert!(!CommandManager::default_keybindings().contains_key("Alt+v"));
    }

    #[test]
    fn a_view_without_support_says_unsupported() {
        assert_eq!(
            unsupported_here(&Command::SaveView),
            Some("The command \"save view\" is unsupported in this view".into())
        );
        assert_eq!(
            unsupported_here(&Command::Save),
            Some("The command \"save\" is unsupported in this view".into())
        );
        #[cfg(feature = "share_clipboard")]
        assert_eq!(
            unsupported_here(&Command::ShareView),
            Some("The command \"share view\" is unsupported in this view".into())
        );
        assert_eq!(unsupported_here(&Command::Noop), None);
    }

    /// Every command the default handler answers with the unsupported error, one value per
    /// variant of `unsupported_commands!` and `unsupported_share_commands!` (a variant's
    /// arguments do not change the answer): each gets the text.
    #[test]
    fn every_command_the_default_handler_refuses_has_a_text() {
        use crate::command::{
            GotoMode, InsertSource, JumpMode, MoveAmount, MoveMode, ShiftMode, SortDirection,
            SortKey, TargetMode,
        };
        use crate::spotify::UriType;
        use crate::spotify_url::SpotifyUrl;
        let refused = vec![
            Command::Queue,
            Command::PlayNext,
            Command::Play,
            Command::Save,
            Command::SaveQueue,
            Command::SaveView,
            Command::Add,
            Command::Delete,
            Command::Focus("library".into()),
            Command::Back,
            Command::Open(TargetMode::Selected),
            Command::Menu(TargetMode::Selected),
            Command::Goto(GotoMode::Album),
            Command::Move(MoveMode::Down, MoveAmount::Integer(1)),
            Command::Shift(ShiftMode::Up, None),
            Command::Jump(JumpMode::Next),
            Command::Insert(InsertSource::Input(SpotifyUrl::new("x", UriType::Track))),
            Command::ShowRecommendations(TargetMode::Selected),
            Command::Sort(SortKey::Title, SortDirection::Ascending),
            Command::LyricsScrollUp,
            Command::LyricsScrollDown,
            Command::LyricsOffset(1),
            Command::LyricsProviderCycle,
            Command::LyricsRefetch,
            Command::LyricsCopyLine,
            Command::LyricsCopyAll,
            Command::LyricsSeek,
            Command::JukeboxView(None),
            Command::JukeboxBounce,
            Command::JukeboxSeekToBeat,
            Command::JukeboxSettings,
            Command::JukeboxGraphics,
            Command::JukeboxSongSettings,
        ];
        #[cfg(feature = "share_clipboard")]
        let refused = {
            let mut refused = refused;
            refused.extend([Command::Share(TargetMode::Selected), Command::ShareView]);
            refused
        };
        for cmd in &refused {
            assert_eq!(
                unsupported_here(cmd),
                Some(format!(
                    "The command \"{}\" is unsupported in this view",
                    cmd.basename()
                )),
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn u_updates_the_tab_and_shift_u_the_whole_library() {
        let kb = CommandManager::default_keybindings();
        assert!(matches!(
            kb.get("u").map(Vec::as_slice),
            Some([Command::UpdateTab])
        ));
        assert!(matches!(
            kb.get("Shift+u").map(Vec::as_slice),
            Some([Command::UpdateLibrary])
        ));
    }

    #[test]
    fn accumulates_digits() {
        assert_eq!(accumulate_count(0, 1, MAX_COUNT), 1);
        assert_eq!(accumulate_count(1, 0, MAX_COUNT), 10);
        assert_eq!(accumulate_count(10, 5, MAX_COUNT), 105);
    }

    #[test]
    fn leading_zero_is_ignored_but_trailing_zero_is_kept() {
        assert_eq!(accumulate_count(0, 0, MAX_COUNT), 0);
        assert_eq!(accumulate_count(2, 0, MAX_COUNT), 20);
    }

    #[test]
    fn clamps_to_max() {
        assert_eq!(accumulate_count(MAX_COUNT, 9, MAX_COUNT), MAX_COUNT);
        assert_eq!(accumulate_count(usize::MAX, 9, MAX_COUNT), MAX_COUNT);
    }
}
