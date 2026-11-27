use std::fmt;
use std::sync::Arc;

use crate::config;
use crate::utils::ms_to_hms;
use chrono::{DateTime, Utc};
use rspotify::model::Id;
use rspotify::model::album::FullAlbum;
use rspotify::model::track::{FullTrack, SavedTrack, SimplifiedTrack};

use crate::library::Library;
use crate::model::album::Album;
use crate::model::artist::Artist;
use crate::model::playable::Playable;
use crate::queue::Queue;
use crate::radio::{self, Seed, WebRequest, WebSimilar};
use crate::spotify::Spotify;
use crate::traits::{IntoBoxedViewExt, ListItem, ViewExt};
use crate::ui::radio::RadioView;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Track {
    pub id: Option<String>,
    pub uri: String,
    pub title: String,
    pub track_number: u32,
    pub disc_number: i32,
    pub duration: u32,
    pub artists: Vec<String>,
    pub artist_ids: Vec<String>,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub album_artists: Vec<String>,
    pub cover_url: Option<String>,
    pub url: String,
    pub added_at: Option<DateTime<Utc>>,
    pub list_index: usize,
    pub is_local: bool,
    pub is_playable: Option<bool>,
}

impl Track {
    pub fn from_simplified_track(track: &SimplifiedTrack, album: &FullAlbum) -> Self {
        let artists = track
            .artists
            .iter()
            .map(|artist| artist.name.clone())
            .collect::<Vec<String>>();
        let artist_ids = track
            .artists
            .iter()
            .filter_map(|a| a.id.as_ref().map(|id| id.id().to_string()))
            .collect::<Vec<String>>();
        let album_artists = album
            .artists
            .iter()
            .map(|artist| artist.name.clone())
            .collect::<Vec<String>>();

        Self {
            id: track.id.as_ref().map(|id| id.id().to_string()),
            uri: track.id.as_ref().map(|id| id.uri()).unwrap_or_default(),
            title: track.name.clone(),
            track_number: track.track_number,
            disc_number: track.disc_number,
            duration: track.duration.num_milliseconds() as u32,
            artists,
            artist_ids,
            album: Some(album.name.clone()),
            album_id: Some(album.id.id().to_string()),
            album_artists,
            cover_url: album.images.first().map(|img| img.url.clone()),
            url: track.id.as_ref().map(|id| id.url()).unwrap_or_default(),
            added_at: None,
            list_index: 0,
            is_local: track.is_local,
            is_playable: track.is_playable,
        }
    }

    pub fn duration_str(&self) -> String {
        ms_to_hms(self.duration)
    }

    /// What "similar" starts from: the track's radio playlist; nothing without an id.
    pub(crate) fn radio_seed(&self) -> Option<Seed> {
        self.id.as_ref()?;
        Some(Seed::RadioPlaylist(self.uri.clone()))
    }

    /// The Web API recommendations seeded by this track, as data.
    pub(crate) fn web_similar(
        &mut self,
        spotify: &Spotify,
        request: &WebRequest<'_>,
    ) -> WebSimilar {
        let Some(id) = &self.id else {
            return WebSimilar::Nothing;
        };
        let Some(answer) = request.send(|| spotify.api.recommendations(None, None, Some(vec![id])))
        else {
            return WebSimilar::Dropped;
        };
        match answer {
            Err(_) => WebSimilar::Failed,
            Ok(r) if r.tracks.is_empty() => WebSimilar::Nothing,
            Ok(r) => WebSimilar::Tracks {
                title: format!(
                    "Similar to \"{} - {}\"",
                    self.artists.join(", "),
                    self.title
                ),
                tracks: r.tracks.iter().map(Self::from).collect(),
            },
        }
    }
}

impl From<&SimplifiedTrack> for Track {
    fn from(track: &SimplifiedTrack) -> Self {
        let artists = track
            .artists
            .iter()
            .map(|artist| artist.name.clone())
            .collect::<Vec<String>>();
        let artist_ids = track
            .artists
            .iter()
            .filter_map(|a| a.id.as_ref().map(|a| a.id().to_string()))
            .collect::<Vec<String>>();

        Self {
            id: track.id.as_ref().map(|id| id.id().to_string()),
            uri: track.id.as_ref().map(|id| id.uri()).unwrap_or_default(),
            title: track.name.clone(),
            track_number: track.track_number,
            disc_number: track.disc_number,
            duration: track.duration.num_milliseconds() as u32,
            artists,
            artist_ids,
            album: None,
            album_id: None,
            album_artists: Vec::new(),
            cover_url: None,
            url: track.id.as_ref().map(|id| id.url()).unwrap_or_default(),
            added_at: None,
            list_index: 0,
            is_local: track.is_local,
            is_playable: track.is_playable,
        }
    }
}

impl From<&FullTrack> for Track {
    fn from(track: &FullTrack) -> Self {
        let artists = track
            .artists
            .iter()
            .map(|artist| artist.name.clone())
            .collect::<Vec<String>>();
        let artist_ids = track
            .artists
            .iter()
            .filter_map(|a| a.id.as_ref().map(|a| a.id().to_string()))
            .collect::<Vec<String>>();
        let album_artists = track
            .album
            .artists
            .iter()
            .map(|artist| artist.name.clone())
            .collect::<Vec<String>>();

        Self {
            id: track.id.as_ref().map(|id| id.id().to_string()),
            uri: track.id.as_ref().map(|id| id.uri()).unwrap_or_default(),
            title: track.name.clone(),
            track_number: track.track_number,
            disc_number: track.disc_number,
            duration: track.duration.num_milliseconds() as u32,
            artists,
            artist_ids,
            album: Some(track.album.name.clone()),
            album_id: track.album.id.as_ref().map(|a| a.id().to_string()),
            album_artists,
            cover_url: track.album.images.first().map(|img| img.url.clone()),
            url: track.id.as_ref().map(|id| id.url()).unwrap_or_default(),
            added_at: None,
            list_index: 0,
            is_local: track.is_local,
            is_playable: track.is_playable,
        }
    }
}

impl From<&SavedTrack> for Track {
    fn from(st: &SavedTrack) -> Self {
        let mut track: Self = (&st.track).into();
        track.added_at = Some(st.added_at);
        track
    }
}

impl fmt::Display for Track {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} - {}", self.artists.join(", "), self.title)
    }
}

impl ListItem for Track {
    fn is_playing(&self, queue: &Queue) -> bool {
        let current = queue.get_current();
        current.map(|t| t.id() == self.id).unwrap_or(false)
    }

    fn display_left(&self, library: &Library) -> String {
        let formatting = library
            .cfg
            .values()
            .track_format
            .clone()
            .unwrap_or_default();
        let default = config::TrackFormat::default().left.unwrap();
        let left = formatting.left.unwrap_or_else(|| default.clone());
        if left != default {
            Playable::format(&Playable::Track(self.clone()), &left, library)
        } else {
            format!("{self}")
        }
    }

    fn display_center(&self, library: &Library) -> String {
        let formatting = library
            .cfg
            .values()
            .track_format
            .clone()
            .unwrap_or_default();
        let default = config::TrackFormat::default().center.unwrap();
        let center = formatting.center.unwrap_or_else(|| default.clone());
        if center != default {
            Playable::format(&Playable::Track(self.clone()), &center, library)
        } else {
            self.album.clone().unwrap_or_default()
        }
    }

    fn display_right(&self, library: &Library) -> String {
        let formatting = library
            .cfg
            .values()
            .track_format
            .clone()
            .unwrap_or_default();
        let default = config::TrackFormat::default().right.unwrap();
        let right = formatting.right.unwrap_or_else(|| default.clone());
        if right != default {
            Playable::format(&Playable::Track(self.clone()), &right, library)
        } else {
            let saved = if library.is_saved_track(&Playable::Track(self.clone())) {
                if library.cfg.values().use_nerdfont.unwrap_or(false) {
                    "\u{f012c}"
                } else {
                    "✓"
                }
            } else {
                ""
            };
            format!("{} {}", saved, self.duration_str())
        }
    }

    fn play(&mut self, queue: &Queue) {
        let index = queue.append_next(&[Playable::Track(self.clone())]);
        queue.play(index, true, false);
    }

    fn play_next(&mut self, queue: &Queue) {
        queue.insert_after_current(Playable::Track(self.clone()));
    }

    fn queue(&mut self, queue: &Queue) {
        queue.append(Playable::Track(self.clone()));
    }

    fn toggle_saved(&mut self, library: &Library) {
        if library.is_saved_track(&Playable::Track(self.clone())) {
            library.unsave_tracks(&[self]);
        } else {
            library.save_tracks(&[self]);
        }
    }

    fn save(&mut self, library: &Library) {
        library.save_tracks(&[self]);
    }

    fn unsave(&mut self, library: &Library) {
        library.unsave_tracks(&[self]);
    }

    fn open(&self, _queue: Arc<Queue>, _library: Arc<Library>) -> Option<Box<dyn ViewExt>> {
        None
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
            .map(|id| format!("https://open.spotify.com/track/{id}"))
    }

    fn album(&self, queue: &Queue) -> Option<Album> {
        let spotify = queue.get_spotify();

        match self.album_id {
            Some(ref album_id) => spotify.api.album(album_id).map(|ref fa| fa.into()).ok(),
            None => None,
        }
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

    fn track(&self) -> Option<Track> {
        Some(self.clone())
    }

    #[inline]
    fn is_saved(&self, library: &Library) -> Option<bool> {
        Some(library.is_saved_track(&Playable::Track(self.clone())))
    }

    #[inline]
    fn is_playable(&self) -> bool {
        self.is_playable == Some(true)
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
    fn track_web_similar_is_nothing_without_an_id() {
        let mut t = Track {
            id: None,
            uri: String::new(),
            title: "T".into(),
            track_number: 1,
            disc_number: 1,
            duration: 0,
            artists: vec![],
            artist_ids: vec![],
            album: None,
            album_id: None,
            album_artists: vec![],
            cover_url: None,
            url: String::new(),
            added_at: None,
            list_index: 0,
            is_local: true,
            is_playable: Some(true),
        };
        assert!(matches!(
            t.web_similar(&spotify(), &crate::radio::always_wanted()),
            WebSimilar::Nothing
        ));
    }

    #[test]
    fn track_web_similar_is_failed_when_the_call_fails() {
        let mut t = Track {
            id: Some("4uLU6hMCjMI75M1A2tKUQC".into()),
            uri: String::new(),
            title: "T".into(),
            track_number: 1,
            disc_number: 1,
            duration: 0,
            artists: vec![],
            artist_ids: vec![],
            album: None,
            album_id: None,
            album_artists: vec![],
            cover_url: None,
            url: String::new(),
            added_at: None,
            list_index: 0,
            is_local: false,
            is_playable: Some(true),
        };
        // No token in the test Spotify: the Web call fails before it is sent.
        assert!(matches!(
            t.web_similar(&spotify(), &crate::radio::always_wanted()),
            WebSimilar::Failed
        ));
    }

    #[test]
    fn track_web_similar_not_wanted_any_more_sends_no_request() {
        let mut t = Track {
            id: Some("4uLU6hMCjMI75M1A2tKUQC".into()),
            uri: String::new(),
            title: "T".into(),
            track_number: 1,
            disc_number: 1,
            duration: 0,
            artists: vec![],
            artist_ids: vec![],
            album: None,
            album_id: None,
            album_artists: vec![],
            cover_url: None,
            url: String::new(),
            added_at: None,
            list_index: 0,
            is_local: false,
            is_playable: Some(true),
        };
        // A sent call would fail (no token) and give `Failed`.
        assert!(matches!(
            t.web_similar(&spotify(), &crate::radio::never_wanted()),
            WebSimilar::Dropped
        ));
    }

    #[test]
    fn each_item_kind_gives_its_seed() {
        use crate::radio::Seed;
        let with_id = crate::save_log::test_items::track("4uLU6hMCjMI75M1A2tKUQC", &[]);
        assert_eq!(
            with_id.radio_seed(),
            Some(Seed::RadioPlaylist(
                "spotify:track:4uLU6hMCjMI75M1A2tKUQC".into()
            ))
        );
        let without_id = Track {
            id: None,
            ..with_id
        };
        assert_eq!(without_id.radio_seed(), None);
    }
}
