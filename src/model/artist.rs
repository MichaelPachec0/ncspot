use parking_lot::RwLock;
use std::fmt;
use std::sync::Arc;

use rspotify::model::Id;
use rspotify::model::artist::{FullArtist, SimplifiedArtist};

use crate::library::Library;
use crate::model::playable::Playable;
use crate::model::track::Track;
use crate::queue::Queue;
use crate::radio::WebSimilar;
use crate::spotify::Spotify;
use crate::traits::{IntoBoxedViewExt, ListItem, ViewExt};
use crate::ui::{artist::ArtistView, listview::ListView};

#[derive(Clone, Deserialize, Serialize)]
pub struct Artist {
    pub id: Option<String>,
    pub name: String,
    pub url: Option<String>,
    pub tracks: Option<Vec<Track>>,
    pub is_followed: bool,
}

impl Artist {
    pub fn new(id: String, name: String) -> Self {
        Self {
            id: Some(id),
            name,
            url: None,
            tracks: None,
            is_followed: false,
        }
    }

    fn load_top_tracks(&mut self, spotify: Spotify) {
        if let Some(artist_id) = &self.id
            && self.tracks.is_none()
        {
            self.tracks = spotify.api.artist_top_tracks(artist_id).ok();
        }
    }

    /// The Web API recommendations seeded by this artist, as data.
    pub(crate) fn web_similar(&mut self, spotify: &Spotify) -> WebSimilar {
        let Some(id) = self.id.as_ref().map(|id| id.to_string()) else {
            return WebSimilar::Nothing;
        };
        match spotify.api.recommendations(Some(vec![&id]), None, None) {
            Err(_) => WebSimilar::Failed,
            Ok(r) if r.tracks.is_empty() => WebSimilar::Nothing,
            Ok(r) => WebSimilar::Tracks {
                title: format!("Similar to Artist \"{}\"", self.name),
                tracks: r.tracks.iter().map(Track::from).collect(),
            },
        }
    }
}

impl From<&SimplifiedArtist> for Artist {
    fn from(sa: &SimplifiedArtist) -> Self {
        Self {
            id: sa.id.as_ref().map(|id| id.id().to_string()),
            name: sa.name.clone(),
            url: sa.id.as_ref().map(|id| id.url()),
            tracks: None,
            is_followed: false,
        }
    }
}

impl From<&FullArtist> for Artist {
    fn from(fa: &FullArtist) -> Self {
        Self {
            id: Some(fa.id.id().to_string()),
            name: fa.name.clone(),
            url: Some(fa.id.url()),
            tracks: None,
            is_followed: false,
        }
    }
}

impl fmt::Display for Artist {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl fmt::Debug for Artist {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} ({:?})", self.name, self.id)
    }
}

impl ListItem for Artist {
    fn merge_loaded(&mut self, loaded: Self) {
        if self.tracks.is_none() {
            self.tracks = loaded.tracks;
        }
    }

    fn is_playing(&self, queue: &Queue) -> bool {
        if let Some(tracks) = &self.tracks {
            let playing: Vec<String> = queue.list().read().iter().filter_map(|t| t.id()).collect();
            let ids: Vec<String> = tracks.iter().filter_map(|t| t.id.clone()).collect();
            !ids.is_empty() && playing == ids
        } else {
            false
        }
    }

    fn display_left(&self, _library: &Library) -> String {
        format!("{self}")
    }

    fn display_right(&self, library: &Library) -> String {
        let followed = if library.is_followed_artist(self) {
            if library.cfg.values().use_nerdfont.unwrap_or(false) {
                "\u{f012c} "
            } else {
                "✓ "
            }
        } else {
            ""
        };

        let tracks = if let Some(tracks) = self.tracks.as_ref() {
            format!("{:>3} saved tracks", tracks.len())
        } else {
            "".into()
        };

        format!("{followed}{tracks}")
    }

    fn play(&mut self, queue: &Queue) {
        self.load_top_tracks(queue.get_spotify());

        if let Some(tracks) = self.tracks.as_ref() {
            let tracks: Vec<Playable> = tracks
                .iter()
                .map(|track| Playable::Track(track.clone()))
                .collect();
            let index = queue.append_next(&tracks);
            queue.play(index, true, true);
        }
    }

    fn play_next(&mut self, queue: &Queue) {
        self.load_top_tracks(queue.get_spotify());

        if let Some(tracks) = self.tracks.as_ref() {
            for t in tracks.iter().rev() {
                queue.insert_after_current(Playable::Track(t.clone()));
            }
        }
    }

    fn queue(&mut self, queue: &Queue) {
        self.load_top_tracks(queue.get_spotify());

        if let Some(tracks) = &self.tracks {
            for t in tracks {
                queue.append(Playable::Track(t.clone()));
            }
        }
    }

    fn toggle_saved(&mut self, library: &Library) {
        if library.is_followed_artist(self) {
            library.unfollow_artist(self);
        } else {
            library.follow_artist(self);
        }
    }

    fn save(&mut self, library: &Library) {
        library.follow_artist(self);
    }

    fn unsave(&mut self, library: &Library) {
        library.unfollow_artist(self);
    }

    fn open(&self, queue: Arc<Queue>, library: Arc<Library>) -> Option<Box<dyn ViewExt>> {
        Some(ArtistView::new(queue, library, self).into_boxed_view_ext())
    }

    fn open_recommendations(
        &mut self,
        queue: Arc<Queue>,
        library: Arc<Library>,
    ) -> Option<Box<dyn ViewExt>> {
        match self.web_similar(&queue.get_spotify()) {
            WebSimilar::Tracks { title, tracks } => Some(
                ListView::new(
                    Arc::new(RwLock::new(tracks)),
                    queue.clone(),
                    library.clone(),
                )
                .with_title(&title)
                .into_boxed_view_ext(),
            ),
            _ => None,
        }
    }

    fn share_url(&self) -> Option<String> {
        self.id
            .clone()
            .map(|id| format!("https://open.spotify.com/artist/{id}"))
    }

    #[inline]
    fn is_saved(&self, library: &Library) -> Option<bool> {
        Some(library.is_followed_artist(self))
    }

    #[inline]
    fn is_playable(&self) -> bool {
        true
    }

    fn id(&self) -> Option<String> {
        self.id.clone()
    }

    fn as_listitem(&self) -> Box<dyn ListItem> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::events::EventManager;
    use crate::radio::WebSimilar;
    use crate::spotify::Spotify;

    // Spotify::new_for_test has no token, so any Web call made here fails before it is sent
    // (nothing reaches the network); a test relies on that only where it says so.
    fn spotify() -> Spotify {
        let cfg = Config::new_for_test();
        Spotify::new_for_test(cfg, EventManager::new_for_test())
    }

    #[test]
    fn artist_web_similar_is_nothing_without_an_id() {
        let mut a = Artist::new("x".into(), "A".into());
        a.id = None;
        assert!(matches!(a.web_similar(&spotify()), WebSimilar::Nothing));
    }

    #[test]
    fn artist_web_similar_is_failed_when_the_call_fails() {
        let mut a = Artist::new("4Z8W4fKeB5YxbusRsdQVPb".into(), "A".into());
        // No token in the test Spotify: the Web call fails before it is sent.
        assert!(matches!(a.web_similar(&spotify()), WebSimilar::Failed));
    }
}
