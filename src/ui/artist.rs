use parking_lot::RwLock;
use std::sync::Arc;
use std::thread;

use cursive::Cursive;
use cursive::view::ViewWrapper;
use rspotify::model::AlbumType;

use crate::command::Command;
use crate::commands::CommandResult;
use crate::library::Library;
use crate::model::album::Album;
use crate::model::artist::Artist;
use crate::model::track::Track;
use crate::queue::Queue;
use crate::traits::ViewExt;
use crate::ui::lazy::{LazyView, Texts};
use crate::ui::listview::ListView;
use crate::ui::tabbedview::TabbedView;

pub struct ArtistView {
    artist: Artist,
    tabs: TabbedView,
}

impl ArtistView {
    pub fn new(queue: Arc<Queue>, library: Arc<Library>, artist: &Artist) -> Self {
        let spotify = queue.get_spotify();

        let albums_view =
            Self::albums_view(artist, AlbumType::Album, queue.clone(), library.clone());
        let singles_view =
            Self::albums_view(artist, AlbumType::Single, queue.clone(), library.clone());

        let top_tracks: Arc<RwLock<Vec<Track>>> = Arc::new(RwLock::new(Vec::new()));
        {
            let top_tracks = top_tracks.clone();
            let spotify = spotify.clone();
            let id = artist.id.clone();
            let library = library.clone();
            thread::spawn(move || {
                if let Some(id) = id
                    && let Ok(tracks) = spotify.api.artist_top_tracks(&id)
                {
                    top_tracks.write().extend(tracks);
                    library.trigger_redraw();
                }
            });
        }

        let related = {
            let id = artist.id.clone();
            let spotify = spotify.clone();
            let (list_queue, list_library, redraw_library) =
                (queue.clone(), library.clone(), library.clone());
            LazyView::new(
                "Related Artists",
                Texts {
                    empty: "No related artists",
                    failed: "Related artists are not available right now",
                },
                move |_open| match &id {
                    None => Some(Vec::new()),
                    Some(id) => spotify.api.related_artists(id),
                },
                move |artists| related_list(artists, list_queue.clone(), list_library.clone()),
                move || redraw_library.trigger_redraw(),
            )
        };

        let mut tabs = TabbedView::new();

        if let Some(tracks) = artist.tracks.as_ref() {
            let tracks = tracks.clone();

            tabs.add_tab(
                "Saved Tracks",
                ListView::new(
                    Arc::new(RwLock::new(tracks)),
                    queue.clone(),
                    library.clone(),
                ),
            );
        }
        tabs.add_tab(
            "Top 10",
            ListView::new(top_tracks, queue.clone(), library.clone()),
        );
        tabs.add_tab("Albums", albums_view);
        tabs.add_tab("Singles", singles_view);
        tabs.add_tab("Related Artists", related);

        Self {
            artist: artist.clone(),
            tabs,
        }
    }

    fn albums_view(
        artist: &Artist,
        album_type: AlbumType,
        queue: Arc<Queue>,
        library: Arc<Library>,
    ) -> ListView<Album> {
        if let Some(artist_id) = &artist.id {
            let spotify = queue.get_spotify();
            let albums_page = spotify.api.artist_albums(artist_id, Some(album_type));
            let view = ListView::new(albums_page.items.clone(), queue, library);
            albums_page.apply_pagination(view.get_pagination());

            view
        } else {
            ListView::new(Arc::new(RwLock::new(Vec::new())), queue, library)
        }
    }
}

/// The list of related artists, or `None` when there are none.
fn related_list(
    artists: Vec<Artist>,
    queue: Arc<Queue>,
    library: Arc<Library>,
) -> Option<Box<dyn ViewExt>> {
    if artists.is_empty() {
        return None;
    }
    Some(Box::new(ListView::new(
        Arc::new(RwLock::new(artists)),
        queue,
        library,
    )))
}

impl ViewWrapper for ArtistView {
    wrap_impl!(self.tabs: TabbedView);
}

impl ViewExt for ArtistView {
    #[cfg(feature = "harness")]
    fn harness_state(&self) -> Option<crate::harness::HarnessState> {
        let mut state = self.tabs.harness_state()?;
        state.view = "artist".into();
        Some(state)
    }

    fn title(&self) -> String {
        self.artist.name.clone()
    }

    fn on_command(&mut self, s: &mut Cursive, cmd: &Command) -> Result<CommandResult, String> {
        self.tabs.on_command(s, cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::events::EventManager;
    use crate::spotify::Spotify;

    fn parts() -> (Arc<Queue>, Arc<Library>) {
        let cfg = Config::new_for_test();
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        let queue = Arc::new(Queue::new(spotify, cfg, library.clone()));
        (queue, library)
    }

    #[test]
    fn related_list_of_nothing_is_none() {
        let (queue, library) = parts();
        assert!(related_list(Vec::new(), queue, library).is_none());
    }

    #[test]
    fn related_list_of_artists_is_a_list() {
        let (queue, library) = parts();
        let artists = vec![Artist::new("a".into(), "A".into())];
        assert!(related_list(artists, queue, library).is_some());
    }

    #[cfg(feature = "harness")]
    #[test]
    fn related_tab_loads_on_first_show_and_says_when_empty() {
        use cursive::buffer::PrintBuffer;
        use cursive::theme::Theme;
        use cursive::{Printer, Vec2, View};

        let (queue, library) = parts();
        let artist = Artist {
            id: None,
            name: "Nobody".into(),
            url: None,
            tracks: None,
            is_followed: false,
        };
        let mut view = ArtistView::new(queue, library, &artist);
        let related = |view: &ArtistView| {
            view.harness_state()
                .unwrap()
                .tabs
                .into_iter()
                .find(|tab| tab.name == "Related Artists")
                .unwrap()
        };
        let tab = related(&view);
        assert!(tab.state.is_none());
        assert!(!tab.busy);

        let index = view.tabs.len() - 1;
        view.tabs.set_selected(index);
        let size = Vec2::new(60, 6);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            view.layout(size);
            if related(&view).state.as_deref() == Some("empty") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "fetch never ended");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let theme = Theme::default();
        let mut buffer = PrintBuffer::new();
        buffer.resize(size);
        let buffer = parking_lot::RwLock::new(buffer);
        view.draw(&Printer::new(size, &theme, &buffer));
        let buffer = buffer.read();
        let text: String = (0..size.y)
            .map(|y| {
                (0..size.x)
                    .map(|x| buffer.cell_text(Vec2::new(x, y)).unwrap_or(" ").to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("No related artists"), "{text}");
    }
}
