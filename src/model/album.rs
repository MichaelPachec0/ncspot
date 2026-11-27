use rand::{rng, seq::IteratorRandom};
use rspotify::model::Id;
use std::fmt;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use log::debug;
use rspotify::model::album::{FullAlbum, SavedAlbum, SimplifiedAlbum};

use crate::library::Library;
use crate::model::artist::Artist;
use crate::model::playable::Playable;
use crate::model::track::Track;
use crate::queue::Queue;
use crate::radio::{self, Seed, WebRequest, WebSimilar};
use crate::spotify::Spotify;
use crate::traits::{IntoBoxedViewExt, ListItem, ViewExt};
use crate::ui::album::AlbumView;
use crate::ui::radio::RadioView;

#[derive(Clone, Deserialize, Serialize)]
pub struct Album {
    pub id: Option<String>,
    pub title: String,
    pub artists: Vec<String>,
    pub artist_ids: Vec<String>,
    pub year: String,
    pub cover_url: Option<String>,
    pub url: Option<String>,
    pub tracks: Option<Vec<Track>>,
    pub added_at: Option<DateTime<Utc>>,
    pub(crate) total_tracks: Option<usize>,
}

impl Album {
    #[cfg(test)]
    pub fn default_for_test(title: &str) -> Self {
        Self {
            id: None,
            title: title.into(),
            artists: vec!["X".into()],
            artist_ids: Vec::new(),
            year: String::new(),
            cover_url: None,
            url: None,
            tracks: None,
            added_at: None,
            total_tracks: None,
        }
    }

    pub fn load_all_tracks(&mut self, spotify: Spotify) {
        if self.tracks.is_some() && self.tracks.as_ref().map(|t| t.len()) == self.total_tracks {
            return;
        }

        if let Some(ref album_id) = self.id {
            let mut collected_tracks = Vec::new();
            let mut complete = false;
            if let Ok(full_album) = spotify.api.album(album_id) {
                complete = true;
                let mut tracks_result = Some(full_album.tracks.clone());
                while let Some(ref tracks) = tracks_result {
                    for t in &tracks.items {
                        collected_tracks.push(Track::from_simplified_track(t, &full_album));
                    }

                    debug!("got {} tracks", tracks.items.len());

                    // load next batch if necessary
                    tracks_result = match tracks.next {
                        Some(_) => {
                            debug!("requesting tracks again..");
                            let next = spotify
                                .api
                                .album_tracks(
                                    album_id,
                                    50,
                                    tracks.offset + tracks.items.len() as u32,
                                )
                                .ok();
                            complete = next.is_some();
                            next
                        }
                        None => None,
                    }
                }
            }

            // Keep the previous state on failure, so a later call retries instead of
            // taking a partial or empty track list for the whole album.
            if complete {
                self.total_tracks = Some(collected_tracks.len());
                self.tracks = Some(collected_tracks);
            }
        }
    }

    /// What "similar" starts from: the album's radio playlist; without an id, the Web
    /// function alone (it can still seed from loaded tracks).
    pub(crate) fn radio_seed(&self) -> Option<Seed> {
        Some(match &self.id {
            Some(id) => Seed::RadioPlaylist(format!("spotify:album:{id}")),
            None => Seed::WebOnly,
        })
    }

    /// The Web API recommendations seeded by this album, as data. Loads all tracks first.
    pub(crate) fn web_similar(
        &mut self,
        spotify: &Spotify,
        request: &WebRequest<'_>,
    ) -> WebSimilar {
        self.load_all_tracks(spotify.clone());
        const MAX_SEEDS: usize = 5;
        let Some(tracks) = self.tracks.as_ref() else {
            return WebSimilar::Failed;
        };
        let track_ids: Vec<&str> = tracks
            .iter()
            .filter_map(|t| t.id.as_deref())
            // spotify allows at max 5 seed items, so choose 4 random tracks...
            .sample(&mut rng(), MAX_SEEDS - 1);

        let artist_id: Option<String> = self
            .artist_ids
            .iter()
            .cloned()
            // ...and one artist
            .choose(&mut rng());

        if track_ids.is_empty() && artist_id.is_some() {
            return WebSimilar::Nothing;
        }

        let Some(answer) = request.send(|| {
            spotify.api.recommendations(
                artist_id.as_ref().map(|aid| vec![aid.as_str()]),
                None,
                Some(track_ids),
            )
        }) else {
            return WebSimilar::Dropped;
        };
        match answer {
            Err(_) => WebSimilar::Failed,
            Ok(r) if r.tracks.is_empty() => WebSimilar::Nothing,
            Ok(r) => WebSimilar::Tracks {
                title: format!("Similar to Album \"{}\"", self.title),
                tracks: r.tracks.iter().map(Track::from).collect(),
            },
        }
    }
}

impl From<&SimplifiedAlbum> for Album {
    fn from(sa: &SimplifiedAlbum) -> Self {
        Self {
            id: sa.id.as_ref().map(|id| id.id().to_string()),
            title: sa.name.clone(),
            artists: sa.artists.iter().map(|sa| sa.name.clone()).collect(),
            artist_ids: sa
                .artists
                .iter()
                .filter_map(|a| a.id.as_ref().map(|id| id.id().to_string()))
                .collect(),
            year: sa
                .release_date
                .clone()
                .unwrap_or_default()
                .split('-')
                .next()
                .unwrap()
                .into(),
            cover_url: sa.images.first().map(|i| i.url.clone()),
            url: sa.id.as_ref().map(|id| id.url()),
            tracks: None,
            added_at: None,
            total_tracks: None,
        }
    }
}

impl From<&FullAlbum> for Album {
    fn from(fa: &FullAlbum) -> Self {
        let tracks = Some(
            fa.tracks
                .items
                .iter()
                .map(|st| Track::from_simplified_track(st, fa))
                .collect(),
        );

        Self {
            id: Some(fa.id.id().to_string()),
            title: fa.name.clone(),
            artists: fa.artists.iter().map(|sa| sa.name.clone()).collect(),
            artist_ids: fa
                .artists
                .iter()
                .filter_map(|a| a.id.as_ref().map(|id| id.id().to_string()))
                .collect(),
            year: fa.release_date.split('-').next().unwrap().into(),
            cover_url: fa.images.first().map(|i| i.url.clone()),
            url: Some(fa.id.uri()),
            tracks,
            added_at: None,
            total_tracks: Some(fa.tracks.total as usize),
        }
    }
}

impl From<&SavedAlbum> for Album {
    fn from(sa: &SavedAlbum) -> Self {
        let mut album: Self = (&sa.album).into();
        album.added_at = Some(sa.added_at);
        album
    }
}

impl fmt::Display for Album {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} - {}", self.artists.join(", "), self.title)
    }
}

impl fmt::Debug for Album {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "({} - {} ({:?}))",
            self.artists.join(", "),
            self.title,
            self.id
        )
    }
}

impl ListItem for Album {
    fn merge_loaded(&mut self, loaded: Self) {
        let have = self.tracks.as_ref().map_or(0, Vec::len);
        if loaded.tracks.as_ref().is_some_and(|t| t.len() > have) {
            self.total_tracks = loaded.total_tracks;
            self.tracks = loaded.tracks;
        }
    }

    fn is_playing(&self, queue: &Queue) -> bool {
        if let Some(tracks) = self.tracks.as_ref() {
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
        let saved = if library.is_saved_album(self) {
            if library.cfg.values().use_nerdfont.unwrap_or(false) {
                "\u{f012c} "
            } else {
                "✓ "
            }
        } else {
            ""
        };
        format!("{}{}", saved, self.year)
    }

    fn play(&mut self, queue: &Queue) {
        self.load_all_tracks(queue.get_spotify());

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
        self.load_all_tracks(queue.get_spotify());

        if let Some(tracks) = self.tracks.as_ref() {
            for t in tracks.iter().rev() {
                queue.insert_after_current(Playable::Track(t.clone()));
            }
        }
    }

    fn queue(&mut self, queue: &Queue) {
        self.load_all_tracks(queue.get_spotify());

        if let Some(tracks) = self.tracks.as_ref() {
            for t in tracks {
                queue.append(Playable::Track(t.clone()));
            }
        }
    }

    fn toggle_saved(&mut self, library: &Library) {
        if library.is_saved_album(self) {
            library.unsave_album(self);
        } else {
            library.save_album(self);
        }
    }

    fn save(&mut self, library: &Library) {
        library.save_album(self);
    }

    fn unsave(&mut self, library: &Library) {
        library.unsave_album(self);
    }

    fn open(&self, queue: Arc<Queue>, library: Arc<Library>) -> Option<Box<dyn ViewExt>> {
        Some(AlbumView::new(queue, library, self).into_boxed_view_ext())
    }

    fn open_recommendations(
        &mut self,
        queue: Arc<Queue>,
        library: Arc<Library>,
    ) -> Option<Box<dyn ViewExt>> {
        let seed = self.radio_seed()?;
        let mut item = self.clone();
        let spotify = queue.get_spotify();
        let attached = radio::fetch(&queue, &library, seed, move |request| {
            item.web_similar(&spotify, request)
        });
        Some(RadioView::new(queue, library, attached).into_boxed_view_ext())
    }

    fn share_url(&self) -> Option<String> {
        self.id
            .clone()
            .map(|id| format!("https://open.spotify.com/album/{id}"))
    }

    fn artists(&self) -> Option<Vec<Artist>> {
        Some(
            self.artist_ids
                .iter()
                .zip(self.artists.iter())
                .map(|(id, name)| Artist::new(id.clone(), name.clone()))
                .collect(),
        )
    }

    #[inline]
    fn is_saved(&self, library: &Library) -> Option<bool> {
        Some(library.is_saved_album(self))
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
    fn album_web_similar_is_failed_when_tracks_cannot_load() {
        let mut a = Album::default_for_test("Al");
        a.id = Some("4aawyAB9vmqN3uQ7FjRGTy".into());
        // No token in the test Spotify: the album load fails and leaves tracks unloaded.
        assert!(a.tracks.is_none());
        assert!(matches!(
            a.web_similar(&spotify(), &crate::radio::always_wanted()),
            WebSimilar::Failed
        ));
    }

    #[test]
    fn album_web_similar_is_nothing_for_the_unchanged_seed_check() {
        // No tracks with ids and an artist id: the check moved unchanged from the old code.
        let mut a = Album::default_for_test("Al");
        a.artist_ids = vec!["4Z8W4fKeB5YxbusRsdQVPb".into()];
        a.tracks = Some(Vec::new());
        assert!(matches!(
            a.web_similar(&spotify(), &crate::radio::always_wanted()),
            WebSimilar::Nothing
        ));
    }

    #[test]
    fn each_item_kind_gives_its_seed() {
        use crate::radio::Seed;
        let mut a = Album::default_for_test("Al");
        assert_eq!(a.radio_seed(), Some(Seed::WebOnly));
        a.id = Some("4aawyAB9vmqN3uQ7FjRGTy".into());
        assert_eq!(
            a.radio_seed(),
            Some(Seed::RadioPlaylist(
                "spotify:album:4aawyAB9vmqN3uQ7FjRGTy".into()
            ))
        );
    }
}
