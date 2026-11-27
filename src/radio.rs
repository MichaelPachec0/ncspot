//! The radio decision: whether a "similar" action is answered by the internal API (a radio
//! playlist for a track, album or artist; the station tracks for a playlist), fails for now,
//! or goes to the Web API.
//!
//! Each path is a straight walk down one table: step 1 checks that the areas are usable,
//! step 2 is the seed or station call, step 3 the playlist read or the track lookup. Every
//! call is sent once. The calls, the latch and the counts go through [RadioCalls], so the
//! tables are tested with a fake; [crate::spotify_api::WebApi] implements it for the app.

use log::debug;

use crate::internal_api::Area;
use crate::internal_api::error::InternalError;
use crate::internal_api::playlist::Head;
use crate::internal_api::radio::seed_is_valid;
use crate::model::playable::Playable;
use crate::model::playlist::Playlist;
use crate::model::track::Track;
use crate::playlist_items::is_placeholder;

/// The name of a radio playlist whose head carries none.
const FALLBACK_NAME: &str = "Radio";

/// What a radio fetch ended with.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug)]
pub enum Radio {
    /// The radio playlist, tracks loaded.
    Playlist(Playlist),
    /// The tracks of a playlist's station.
    Tracks(Vec<Track>),
    /// Rate limited or a network failure: nothing to show now.
    Failed,
    /// The internal path gave nothing usable for this call: ask the Web API.
    UseWebApi,
    /// The view was closed meanwhile; nothing further was sent.
    Dropped,
}

/// What the Web API recommendations of an item came to.
pub enum WebSimilar {
    /// The recommended tracks, with the title of the view that shows them.
    Tracks { title: String, tracks: Vec<Track> },
    /// No seeds, or an answer without tracks.
    Nothing,
    /// The call, or loading the seeds, failed.
    Failed,
}

/// The calls, latch and counts the radio decision uses: the [crate::spotify_api::WebApi] in
/// the app, a fake in tests. Every call is sent once (no retry, no rate-limit wait).
#[cfg_attr(not(test), allow(dead_code))]
pub trait RadioCalls {
    /// The area is on and not latched.
    fn usable(&self, area: Area) -> bool;
    /// The seed call: the radio playlist id for a track, album or artist uri.
    fn seed(&self, seed_uri: &str) -> Result<Option<String>, InternalError>;
    /// The station call: the track uris of a playlist's station.
    fn station(&self, playlist_uri: &str) -> Result<Vec<String>, InternalError>;
    /// The playlist read: head and items (placeholders for items without metadata).
    fn read(&self, playlist_id: &str) -> Result<(Head, Vec<Playable>), InternalError>;
    /// The track lookup under `metadata`: tracks in request order, unknown ones left out.
    fn lookup(&self, uris: &[String]) -> Result<Vec<Track>, InternalError>;
    /// Latch `area` to the Web API for the session.
    fn latch(&self, area: Area, err: &InternalError);
    /// Count `recommendations.internal_ok`.
    fn count_ok(&self);
    /// Count `recommendations.fallback`.
    fn count_fallback(&self);
}

/// The radio playlist path (track, album, artist). `wanted` is asked once, between the seed
/// call and the playlist read.
#[cfg_attr(not(test), allow(dead_code))]
pub fn radio_playlist(calls: &impl RadioCalls, seed_uri: &str, wanted: &dyn Fn() -> bool) -> Radio {
    if !seed_is_valid(seed_uri) {
        debug!("radio: the seed does not parse, Web API");
        return Radio::UseWebApi;
    }
    // Step 1.
    if !calls.usable(Area::Recommendations) || !calls.usable(Area::Playlists) {
        return Radio::UseWebApi;
    }
    // Step 2: the seed call.
    let id = match calls.seed(seed_uri) {
        Ok(Some(id)) => id,
        Ok(None) => {
            debug!("radio: the seed reply names no radio playlist, Web API");
            return fell_back(calls);
        }
        Err(err) => return failed_call(calls, Area::Recommendations, &err),
    };
    if !wanted() {
        return Radio::Dropped;
    }
    // Step 3: the playlist read.
    match calls.read(&id) {
        Ok((head, _)) if head.revision.is_empty() => {
            debug!("radio: the radio playlist head has no revision, Web API");
            fell_back(calls)
        }
        Ok((head, items)) if items.iter().any(|item| !is_placeholder(item)) => {
            calls.count_ok();
            Radio::Playlist(built_playlist(&id, &head, items))
        }
        Ok(_) => {
            debug!("radio: the radio playlist has no available item, Web API");
            fell_back(calls)
        }
        Err(err) => failed_call(calls, Area::Playlists, &err),
    }
}

/// The station path (playlist). `wanted` is asked once, between the station call and the
/// track lookup.
#[cfg_attr(not(test), allow(dead_code))]
pub fn radio_station(
    calls: &impl RadioCalls,
    playlist_uri: &str,
    wanted: &dyn Fn() -> bool,
) -> Radio {
    if !seed_is_valid(playlist_uri) {
        debug!("radio: the playlist uri does not parse, Web API");
        return Radio::UseWebApi;
    }
    // Step 1.
    if !calls.usable(Area::Recommendations) || !calls.usable(Area::Metadata) {
        return Radio::UseWebApi;
    }
    // Step 2: the station call.
    let uris = match calls.station(playlist_uri) {
        Ok(uris) if !uris.is_empty() => uris,
        Ok(_) => {
            debug!("radio: the station reply has no track, Web API");
            return fell_back(calls);
        }
        Err(err) => return failed_call(calls, Area::Recommendations, &err),
    };
    if !wanted() {
        return Radio::Dropped;
    }
    // Step 3: the track lookup.
    match calls.lookup(&uris) {
        Ok(tracks) if !tracks.is_empty() => {
            calls.count_ok();
            Radio::Tracks(tracks)
        }
        Ok(_) => {
            debug!("radio: the station lookup found no track, Web API");
            fell_back(calls)
        }
        Err(err) => failed_call(calls, Area::Metadata, &err),
    }
}

/// A row that ends in the Web API with a fallback counted.
fn fell_back(calls: &impl RadioCalls) -> Radio {
    calls.count_fallback();
    Radio::UseWebApi
}

/// The error rows of a step whose call ran in `area`. A protocol change latches `area`, unless
/// the area is no longer usable: the runner reports an area latched meanwhile the same way,
/// and that is neither counted nor latched again.
fn failed_call(calls: &impl RadioCalls, area: Area, err: &InternalError) -> Radio {
    debug!("radio: {} call failed ({})", area.name(), err.class());
    match err {
        InternalError::ProtocolChanged(_) => {
            if !calls.usable(area) {
                return Radio::UseWebApi;
            }
            calls.latch(area, err);
            fell_back(calls)
        }
        InternalError::NotFound | InternalError::Denied | InternalError::NoSession => {
            fell_back(calls)
        }
        InternalError::RateLimited | InternalError::Transient(_) => Radio::Failed,
    }
}

/// The playlist of a `Playlist` result, built from the read alone. Its snapshot is the
/// head's (non-empty), so a view makes no further read; it is never stored.
#[cfg_attr(not(test), allow(dead_code))]
pub fn built_playlist(id: &str, head: &Head, items: Vec<Playable>) -> Playlist {
    let name = match head.name.as_deref() {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => FALLBACK_NAME.to_string(),
    };
    Playlist {
        id: id.to_string(),
        name,
        owner_id: "spotify".to_string(),
        owner_name: None,
        snapshot_id: head.snapshot_id.clone(),
        num_tracks: items.len(),
        tracks: Some(items),
        collaborative: false,
        cover_url: None,
        tracks_unknown: false,
        web_loaded: false,
    }
}

/// A scripted [RadioCalls] for tests. `Send`, so a fetch thread can own it.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use parking_lot::Mutex;

    use super::RadioCalls;
    use crate::internal_api::Area;
    use crate::internal_api::error::InternalError;
    use crate::internal_api::playlist::Head;
    use crate::model::playable::Playable;
    use crate::model::track::Track;

    pub(crate) type ReadResult = Result<(Head, Vec<Playable>), InternalError>;

    /// Each call takes the next scripted result of its kind and panics when none is left, so
    /// an unscripted call fails the test. `usable` answers from its per-area queue, `true`
    /// once that queue is empty.
    #[derive(Default)]
    pub(crate) struct FakeCalls {
        pub usable: Mutex<HashMap<Area, VecDeque<bool>>>,
        pub seeds: Mutex<VecDeque<Result<Option<String>, InternalError>>>,
        pub stations: Mutex<VecDeque<Result<Vec<String>, InternalError>>>,
        pub reads: Mutex<VecDeque<ReadResult>>,
        pub lookups: Mutex<VecDeque<Result<Vec<Track>, InternalError>>>,
        /// Every area `usable` was asked for, in order.
        pub asked: Mutex<Vec<Area>>,
        /// Every call sent, in order: `seed <uri>`, `station <uri>`, `read <id>`,
        /// `lookup <uri> <uri> ...`.
        pub calls: Mutex<Vec<String>>,
        /// Every latch, in order: the area and the class of the error it was given.
        pub latched: Mutex<Vec<(Area, &'static str)>>,
        pub ok: AtomicUsize,
        pub fallback: AtomicUsize,
    }

    impl FakeCalls {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Script the answers of `usable(area)`, in order.
        pub(crate) fn usable_answers(self, area: Area, answers: &[bool]) -> Self {
            self.usable
                .lock()
                .insert(area, answers.iter().copied().collect());
            self
        }

        pub(crate) fn seed_answer(self, answer: Result<Option<String>, InternalError>) -> Self {
            self.seeds.lock().push_back(answer);
            self
        }

        pub(crate) fn station_answer(self, answer: Result<Vec<String>, InternalError>) -> Self {
            self.stations.lock().push_back(answer);
            self
        }

        pub(crate) fn read_answer(self, answer: ReadResult) -> Self {
            self.reads.lock().push_back(answer);
            self
        }

        pub(crate) fn lookup_answer(self, answer: Result<Vec<Track>, InternalError>) -> Self {
            self.lookups.lock().push_back(answer);
            self
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().clone()
        }

        pub(crate) fn asked(&self) -> Vec<Area> {
            self.asked.lock().clone()
        }

        pub(crate) fn latched(&self) -> Vec<Area> {
            self.latched.lock().iter().map(|(area, _)| *area).collect()
        }

        /// Every latch with the class of its error (the status bar reason).
        pub(crate) fn latches(&self) -> Vec<(Area, &'static str)> {
            self.latched.lock().clone()
        }

        pub(crate) fn ok(&self) -> usize {
            self.ok.load(Ordering::SeqCst)
        }

        pub(crate) fn fallback(&self) -> usize {
            self.fallback.load(Ordering::SeqCst)
        }
    }

    // A fetch thread owns the fake (Task 7), so it must stay `Send`.
    const _: fn() = || {
        fn is_send<T: Send>() {}
        is_send::<FakeCalls>();
    };

    impl RadioCalls for FakeCalls {
        fn usable(&self, area: Area) -> bool {
            self.asked.lock().push(area);
            self.usable
                .lock()
                .get_mut(&area)
                .and_then(VecDeque::pop_front)
                .unwrap_or(true)
        }

        fn seed(&self, seed_uri: &str) -> Result<Option<String>, InternalError> {
            self.calls.lock().push(format!("seed {seed_uri}"));
            self.seeds
                .lock()
                .pop_front()
                .expect("a scripted seed answer")
        }

        fn station(&self, playlist_uri: &str) -> Result<Vec<String>, InternalError> {
            self.calls.lock().push(format!("station {playlist_uri}"));
            self.stations
                .lock()
                .pop_front()
                .expect("a scripted station answer")
        }

        fn read(&self, playlist_id: &str) -> ReadResult {
            self.calls.lock().push(format!("read {playlist_id}"));
            self.reads
                .lock()
                .pop_front()
                .expect("a scripted read answer")
        }

        fn lookup(&self, uris: &[String]) -> Result<Vec<Track>, InternalError> {
            self.calls.lock().push(format!("lookup {}", uris.join(" ")));
            self.lookups
                .lock()
                .pop_front()
                .expect("a scripted lookup answer")
        }

        fn latch(&self, area: Area, err: &InternalError) {
            self.latched.lock().push((area, err.class()));
        }

        fn count_ok(&self) {
            self.ok.fetch_add(1, Ordering::SeqCst);
        }

        fn count_fallback(&self) {
            self.fallback.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;

    use librespot_protocol::playlist4_external::ListChanges;

    use super::fake::FakeCalls;
    use super::*;
    use crate::internal_api::playlist::{RootHead, Rootlist};
    use crate::playlist_edit::{PlaylistServer, reload_cleared};
    use crate::playlist_items::placeholder;

    const SEED: &str = "spotify:track:4uLU6hMCjMI75M1A2tKUQC";
    const PLAYLIST_URI: &str = "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M";
    const RADIO_ID: &str = "37i9dQZF1E8NeHo7e0HSUA";
    const T1: &str = "spotify:track:0000000000000000000001";
    const T2: &str = "spotify:track:0000000000000000000002";
    const T3: &str = "spotify:track:0000000000000000000003";

    fn yes() -> bool {
        true
    }

    fn protocol() -> InternalError {
        InternalError::ProtocolChanged("test".into())
    }

    fn transient() -> InternalError {
        InternalError::Transient("test".into())
    }

    fn track(uri: &str) -> Track {
        Track {
            id: uri.rsplit(':').next().map(str::to_string),
            uri: uri.to_string(),
            title: format!("title of {uri}"),
            track_number: 1,
            disc_number: 1,
            duration: 1000,
            artists: vec!["artist".into()],
            artist_ids: Vec::new(),
            album: Some("album".into()),
            album_id: None,
            album_artists: Vec::new(),
            cover_url: None,
            url: String::new(),
            added_at: None,
            list_index: 0,
            is_local: false,
            is_playable: Some(true),
        }
    }

    fn head(revision: &[u8], snapshot: &str, name: Option<&str>) -> Head {
        Head {
            revision: revision.to_vec(),
            snapshot_id: snapshot.to_string(),
            length: Some(2),
            name: name.map(str::to_string),
        }
    }

    fn good_head() -> Head {
        head(b"rev", "cmV2", Some("Song Radio"))
    }

    fn good_items() -> Vec<Playable> {
        vec![Playable::Track(track(T1)), placeholder(T2)]
    }

    /// A short text for a result (the model types have no `PartialEq`).
    fn describe(radio: &Radio) -> String {
        match radio {
            Radio::Playlist(p) => format!("playlist {}", p.id),
            Radio::Tracks(tracks) => {
                let uris: Vec<&str> = tracks.iter().map(|t| t.uri.as_str()).collect();
                format!("tracks {}", uris.join(" "))
            }
            Radio::Failed => "failed".into(),
            Radio::UseWebApi => "web".into(),
            Radio::Dropped => "dropped".into(),
        }
    }

    /// Result, latched areas, ok count, fallback count and calls sent, in one comparable value.
    fn outcome(radio: &Radio, fake: &FakeCalls) -> (String, Vec<Area>, usize, usize, Vec<String>) {
        (
            describe(radio),
            fake.latched(),
            fake.ok(),
            fake.fallback(),
            fake.calls(),
        )
    }

    fn owned(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|t| t.to_string()).collect()
    }

    fn seed_call() -> String {
        format!("seed {SEED}")
    }

    fn read_call() -> String {
        format!("read {RADIO_ID}")
    }

    fn station_call() -> String {
        format!("station {PLAYLIST_URI}")
    }

    fn lookup_call(uris: &[&str]) -> String {
        format!("lookup {}", uris.join(" "))
    }

    fn playlist_path(fake: &FakeCalls) -> Radio {
        radio_playlist(fake, SEED, &yes)
    }

    fn station_path(fake: &FakeCalls) -> Radio {
        radio_station(fake, PLAYLIST_URI, &yes)
    }

    /// Run `path` with a `wanted` that answers yes; also give how often it was asked.
    fn counting_wanted(path: impl FnOnce(&dyn Fn() -> bool) -> Radio) -> (Radio, usize) {
        let asked = Cell::new(0);
        let wanted = || {
            asked.set(asked.get() + 1);
            true
        };
        let radio = path(&wanted);
        (radio, asked.get())
    }

    fn counted_playlist_path(fake: &FakeCalls) -> (Radio, usize) {
        counting_wanted(|wanted| radio_playlist(fake, SEED, wanted))
    }

    fn counted_station_path(fake: &FakeCalls) -> (Radio, usize) {
        counting_wanted(|wanted| radio_station(fake, PLAYLIST_URI, wanted))
    }

    /// A fake whose seed call names the radio playlist, for the step 3 rows.
    fn seeded() -> FakeCalls {
        FakeCalls::new().seed_answer(Ok(Some(RADIO_ID.to_string())))
    }

    /// A fake whose station call gives two track uris, for the step 3 rows.
    fn stationed() -> FakeCalls {
        FakeCalls::new().station_answer(Ok(owned(&[T1, T2])))
    }

    // ---- Radio playlist path, step 1 ----

    #[test]
    fn playlist_step1_recommendations_unusable_goes_to_the_web_api() {
        let fake = FakeCalls::new().usable_answers(Area::Recommendations, &[false]);
        let (radio, wanted) = counted_playlist_path(&fake);
        assert_eq!(outcome(&radio, &fake), ("web".into(), vec![], 0, 0, vec![]));
        assert_eq!(wanted, 0, "wanted asked");
    }

    #[test]
    fn playlist_step1_playlists_unusable_goes_to_the_web_api() {
        let fake = FakeCalls::new().usable_answers(Area::Playlists, &[false]);
        let (radio, wanted) = counted_playlist_path(&fake);
        assert_eq!(outcome(&radio, &fake), ("web".into(), vec![], 0, 0, vec![]));
        assert_eq!(wanted, 0, "wanted asked");
    }

    // ---- Radio playlist path, step 2 (seed) ----

    #[test]
    fn playlist_step2_seed_names_a_playlist_goes_on_to_the_read() {
        let fake = seeded().read_answer(Ok((good_head(), good_items())));
        let (radio, wanted) = counted_playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                format!("playlist {RADIO_ID}"),
                vec![],
                1,
                0,
                vec![seed_call(), read_call()]
            )
        );
        assert_eq!(wanted, 1, "wanted asked");
    }

    #[test]
    fn playlist_step2_seed_names_none_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().seed_answer(Ok(None));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call()])
        );
    }

    #[test]
    fn playlist_step2_protocol_changed_latches_recommendations() {
        let fake = FakeCalls::new().seed_answer(Err(protocol()));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![Area::Recommendations],
                0,
                1,
                vec![seed_call()]
            )
        );
        assert_eq!(
            fake.latches(),
            vec![(Area::Recommendations, "protocol changed")]
        );
    }

    #[test]
    fn playlist_step2_not_found_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().seed_answer(Err(InternalError::NotFound));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call()])
        );
    }

    #[test]
    fn playlist_step2_denied_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().seed_answer(Err(InternalError::Denied));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call()])
        );
    }

    #[test]
    fn playlist_step2_no_session_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().seed_answer(Err(InternalError::NoSession));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call()])
        );
    }

    #[test]
    fn playlist_step2_rate_limited_fails_uncounted() {
        let fake = FakeCalls::new().seed_answer(Err(InternalError::RateLimited));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("failed".into(), vec![], 0, 0, vec![seed_call()])
        );
    }

    #[test]
    fn playlist_step2_transient_fails_uncounted() {
        let fake = FakeCalls::new().seed_answer(Err(transient()));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("failed".into(), vec![], 0, 0, vec![seed_call()])
        );
    }

    // ---- Radio playlist path, step 3 (read) ----

    #[test]
    fn a_head_without_a_revision_goes_to_the_web_api() {
        let fake = seeded().read_answer(Ok((head(b"", "", Some("Radio")), good_items())));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call(), read_call()])
        );
    }

    #[test]
    fn playlist_step3_a_real_item_gives_the_playlist() {
        let fake = seeded().read_answer(Ok((good_head(), good_items())));
        let (radio, wanted) = counted_playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                format!("playlist {RADIO_ID}"),
                vec![],
                1,
                0,
                vec![seed_call(), read_call()]
            )
        );
        let Radio::Playlist(playlist) = radio else {
            unreachable!()
        };
        assert_eq!(playlist.num_tracks, 2);
        assert_eq!(playlist.snapshot_id, "cmV2");
        assert_eq!(wanted, 1, "wanted asked");
    }

    #[test]
    fn a_read_of_only_placeholders_goes_to_the_web_api() {
        let fake = seeded().read_answer(Ok((good_head(), vec![placeholder(T1), placeholder(T2)])));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call(), read_call()])
        );
    }

    #[test]
    fn playlist_step3_an_empty_read_goes_to_the_web_api() {
        let fake = seeded().read_answer(Ok((good_head(), Vec::new())));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call(), read_call()])
        );
    }

    #[test]
    fn playlist_step3_protocol_changed_latches_playlists() {
        let fake = seeded().read_answer(Err(protocol()));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![Area::Playlists],
                0,
                1,
                vec![seed_call(), read_call()]
            )
        );
        assert_eq!(fake.latches(), vec![(Area::Playlists, "protocol changed")]);
    }

    #[test]
    fn playlist_step3_not_found_goes_to_the_web_api_counted() {
        let fake = seeded().read_answer(Err(InternalError::NotFound));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call(), read_call()])
        );
    }

    #[test]
    fn playlist_step3_denied_goes_to_the_web_api_counted() {
        let fake = seeded().read_answer(Err(InternalError::Denied));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call(), read_call()])
        );
    }

    #[test]
    fn playlist_step3_no_session_goes_to_the_web_api_counted() {
        let fake = seeded().read_answer(Err(InternalError::NoSession));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![seed_call(), read_call()])
        );
    }

    #[test]
    fn playlist_step3_rate_limited_fails_uncounted() {
        let fake = seeded().read_answer(Err(InternalError::RateLimited));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "failed".into(),
                vec![],
                0,
                0,
                vec![seed_call(), read_call()]
            )
        );
    }

    #[test]
    fn playlist_step3_transient_fails_uncounted() {
        let fake = seeded().read_answer(Err(transient()));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "failed".into(),
                vec![],
                0,
                0,
                vec![seed_call(), read_call()]
            )
        );
    }

    // ---- Station path, step 1 ----

    #[test]
    fn station_step1_recommendations_unusable_goes_to_the_web_api() {
        let fake = FakeCalls::new().usable_answers(Area::Recommendations, &[false]);
        let (radio, wanted) = counted_station_path(&fake);
        assert_eq!(outcome(&radio, &fake), ("web".into(), vec![], 0, 0, vec![]));
        assert_eq!(wanted, 0, "wanted asked");
    }

    #[test]
    fn station_step1_metadata_unusable_goes_to_the_web_api() {
        let fake = FakeCalls::new().usable_answers(Area::Metadata, &[false]);
        let (radio, wanted) = counted_station_path(&fake);
        assert_eq!(outcome(&radio, &fake), ("web".into(), vec![], 0, 0, vec![]));
        assert_eq!(wanted, 0, "wanted asked");
    }

    // ---- Station path, step 2 (station) ----

    #[test]
    fn station_step2_track_uris_go_on_to_the_lookup() {
        let fake = stationed().lookup_answer(Ok(vec![track(T1), track(T2)]));
        let (radio, wanted) = counted_station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                format!("tracks {T1} {T2}"),
                vec![],
                1,
                0,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
        assert_eq!(wanted, 1, "wanted asked");
    }

    #[test]
    fn station_step2_no_track_uri_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().station_answer(Ok(Vec::new()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![station_call()])
        );
    }

    #[test]
    fn station_step2_protocol_changed_latches_recommendations() {
        let fake = FakeCalls::new().station_answer(Err(protocol()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![Area::Recommendations],
                0,
                1,
                vec![station_call()]
            )
        );
        assert_eq!(
            fake.latches(),
            vec![(Area::Recommendations, "protocol changed")]
        );
    }

    #[test]
    fn station_step2_not_found_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().station_answer(Err(InternalError::NotFound));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![station_call()])
        );
    }

    #[test]
    fn station_step2_denied_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().station_answer(Err(InternalError::Denied));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![station_call()])
        );
    }

    #[test]
    fn station_step2_no_session_goes_to_the_web_api_counted() {
        let fake = FakeCalls::new().station_answer(Err(InternalError::NoSession));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 1, vec![station_call()])
        );
    }

    #[test]
    fn station_step2_rate_limited_fails_uncounted() {
        let fake = FakeCalls::new().station_answer(Err(InternalError::RateLimited));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("failed".into(), vec![], 0, 0, vec![station_call()])
        );
    }

    #[test]
    fn station_step2_transient_fails_uncounted() {
        let fake = FakeCalls::new().station_answer(Err(transient()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("failed".into(), vec![], 0, 0, vec![station_call()])
        );
    }

    // ---- Station path, step 3 (lookup) ----

    #[test]
    fn station_step3_a_track_gives_the_tracks() {
        let fake = stationed().lookup_answer(Ok(vec![track(T2)]));
        let (radio, wanted) = counted_station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                format!("tracks {T2}"),
                vec![],
                1,
                0,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
        assert_eq!(wanted, 1, "wanted asked");
    }

    #[test]
    fn station_step3_no_track_goes_to_the_web_api_counted() {
        let fake = stationed().lookup_answer(Ok(Vec::new()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![],
                0,
                1,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
    }

    #[test]
    fn station_step3_protocol_changed_latches_metadata() {
        let fake = stationed().lookup_answer(Err(protocol()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![Area::Metadata],
                0,
                1,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
        assert_eq!(fake.latches(), vec![(Area::Metadata, "protocol changed")]);
    }

    #[test]
    fn station_step3_not_found_goes_to_the_web_api_counted() {
        let fake = stationed().lookup_answer(Err(InternalError::NotFound));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![],
                0,
                1,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
    }

    #[test]
    fn station_step3_denied_goes_to_the_web_api_counted() {
        let fake = stationed().lookup_answer(Err(InternalError::Denied));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![],
                0,
                1,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
    }

    #[test]
    fn station_step3_no_session_goes_to_the_web_api_counted() {
        let fake = stationed().lookup_answer(Err(InternalError::NoSession));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![],
                0,
                1,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
    }

    #[test]
    fn station_step3_rate_limited_fails_uncounted() {
        let fake = stationed().lookup_answer(Err(InternalError::RateLimited));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "failed".into(),
                vec![],
                0,
                0,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
    }

    #[test]
    fn station_step3_transient_fails_uncounted() {
        let fake = stationed().lookup_answer(Err(transient()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "failed".into(),
                vec![],
                0,
                0,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
    }

    // ---- Rules for both tables ----

    #[test]
    fn an_area_latched_meanwhile_counts_and_latches_nothing() {
        // The seed call: recommendations usable at step 1, latched by the recheck.
        let fake = FakeCalls::new()
            .usable_answers(Area::Recommendations, &[true, false])
            .seed_answer(Err(protocol()));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 0, vec![seed_call()])
        );
        assert_eq!(
            fake.asked(),
            vec![
                Area::Recommendations,
                Area::Playlists,
                Area::Recommendations
            ]
        );

        // The station call: the same for the station path.
        let fake = FakeCalls::new()
            .usable_answers(Area::Recommendations, &[true, false])
            .station_answer(Err(protocol()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 0, vec![station_call()])
        );
        assert_eq!(
            fake.asked(),
            vec![Area::Recommendations, Area::Metadata, Area::Recommendations]
        );

        // The read: playlists latched meanwhile.
        let fake = seeded()
            .usable_answers(Area::Playlists, &[true, false])
            .read_answer(Err(protocol()));
        let radio = playlist_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            ("web".into(), vec![], 0, 0, vec![seed_call(), read_call()])
        );
        assert_eq!(
            fake.asked(),
            vec![Area::Recommendations, Area::Playlists, Area::Playlists]
        );

        // The lookup: metadata latched meanwhile.
        let fake = stationed()
            .usable_answers(Area::Metadata, &[true, false])
            .lookup_answer(Err(protocol()));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                "web".into(),
                vec![],
                0,
                0,
                vec![station_call(), lookup_call(&[T1, T2])]
            )
        );
        assert_eq!(
            fake.asked(),
            vec![Area::Recommendations, Area::Metadata, Area::Metadata]
        );
    }

    #[test]
    fn not_wanted_after_the_seed_call_ends_as_dropped() {
        let asked = Cell::new(0);
        let unwanted = || {
            asked.set(asked.get() + 1);
            false
        };

        let fake = seeded();
        let radio = radio_playlist(&fake, SEED, &unwanted);
        assert_eq!(
            outcome(&radio, &fake),
            ("dropped".into(), vec![], 0, 0, vec![seed_call()])
        );
        assert_eq!(asked.get(), 1);

        // The station path likewise: no lookup after the station call.
        let fake = stationed();
        let radio = radio_station(&fake, PLAYLIST_URI, &unwanted);
        assert_eq!(
            outcome(&radio, &fake),
            ("dropped".into(), vec![], 0, 0, vec![station_call()])
        );
        assert_eq!(asked.get(), 2);
    }

    #[test]
    fn wanted_is_not_asked_when_step_two_ends_the_fetch() {
        let asked = Cell::new(false);
        let wanted = || {
            asked.set(true);
            true
        };
        let fake = FakeCalls::new().seed_answer(Ok(None));
        radio_playlist(&fake, SEED, &wanted);
        let fake = FakeCalls::new().station_answer(Err(transient()));
        radio_station(&fake, PLAYLIST_URI, &wanted);
        assert!(!asked.get());
    }

    #[test]
    fn step_one_makes_no_call_when_an_area_is_unusable() {
        for area in [Area::Recommendations, Area::Playlists] {
            let fake = FakeCalls::new().usable_answers(area, &[false]);
            let (radio, wanted) = counted_playlist_path(&fake);
            assert_eq!(
                outcome(&radio, &fake),
                ("web".into(), vec![], 0, 0, vec![]),
                "playlist path, {area:?} unusable"
            );
            assert_eq!(wanted, 0, "playlist path, {area:?} unusable");
        }
        for area in [Area::Recommendations, Area::Metadata] {
            let fake = FakeCalls::new().usable_answers(area, &[false]);
            let (radio, wanted) = counted_station_path(&fake);
            assert_eq!(
                outcome(&radio, &fake),
                ("web".into(), vec![], 0, 0, vec![]),
                "station path, {area:?} unusable"
            );
            assert_eq!(wanted, 0, "station path, {area:?} unusable");
        }
    }

    #[test]
    fn an_unparsable_seed_goes_to_the_web_api_uncounted() {
        let fake = FakeCalls::new();
        let (radio, wanted) =
            counting_wanted(|wanted| radio_playlist(&fake, "spotify:track:short", wanted));
        assert_eq!(outcome(&radio, &fake), ("web".into(), vec![], 0, 0, vec![]));
        assert!(fake.asked().is_empty());
        assert_eq!(wanted, 0);

        let fake = FakeCalls::new();
        let (radio, wanted) = counting_wanted(|wanted| radio_station(&fake, "nonsense", wanted));
        assert_eq!(outcome(&radio, &fake), ("web".into(), vec![], 0, 0, vec![]));
        assert!(fake.asked().is_empty());
        assert_eq!(wanted, 0);
    }

    // Only proves the decision passes the lookup's list through; the order and omission
    // guarantee itself lives in the batch lookup (`tracks_once`).
    #[test]
    fn the_station_lookup_keeps_order_and_leaves_unknown_tracks_out() {
        // The station gives three uris; the lookup knows the first and the third.
        let fake = FakeCalls::new()
            .station_answer(Ok(owned(&[T3, T1, T2])))
            .lookup_answer(Ok(vec![track(T3), track(T2)]));
        let radio = station_path(&fake);
        assert_eq!(
            outcome(&radio, &fake),
            (
                format!("tracks {T3} {T2}"),
                vec![],
                1,
                0,
                vec![station_call(), lookup_call(&[T3, T1, T2])]
            )
        );
    }

    // ---- The built playlist ----

    #[test]
    fn the_built_playlist_takes_name_snapshot_and_count_from_the_read() {
        let playlist = built_playlist(RADIO_ID, &good_head(), good_items());
        assert_eq!(playlist.id, RADIO_ID);
        assert_eq!(playlist.name, "Song Radio");
        assert_eq!(playlist.owner_id, "spotify");
        assert_eq!(playlist.owner_name, None);
        assert_eq!(playlist.snapshot_id, "cmV2");
        assert_eq!(playlist.num_tracks, 2);
        let uris: Vec<String> = playlist
            .tracks
            .as_ref()
            .expect("tracks set")
            .iter()
            .map(Playable::uri)
            .collect();
        assert_eq!(uris, owned(&[T1, T2]));
        assert!(!playlist.collaborative);
        assert!(!playlist.tracks_unknown);
        assert!(!playlist.web_loaded);
        assert_eq!(playlist.cover_url, None);
    }

    #[test]
    fn the_built_playlist_is_called_radio_without_a_name() {
        for name in [None, Some("")] {
            let playlist = built_playlist(RADIO_ID, &head(b"rev", "cmV2", name), good_items());
            assert_eq!(playlist.name, "Radio", "head name {name:?}");
        }
    }

    // ---- A built playlist is never read again ----

    /// A [PlaylistServer] on which every read or write panics.
    struct NoReads;

    impl PlaylistServer for NoReads {
        fn playlist_head(&self, _id: &str) -> Result<Head, InternalError> {
            panic!("no head read expected")
        }

        fn playlist_playables_at(
            &self,
            _id: &str,
            _known: &HashMap<String, Playable>,
        ) -> Result<(Head, Vec<Playable>), InternalError> {
            panic!("no contents read expected")
        }

        fn playlist_range(
            &self,
            _id: &str,
            _from: usize,
            _length: usize,
        ) -> Result<(Head, Vec<String>), InternalError> {
            panic!("no range read expected")
        }

        fn playlist_changes(&self, _id: &str, _body: ListChanges) -> Result<(), InternalError> {
            panic!("no write expected")
        }

        fn playlist_rootlist(&self) -> Result<Rootlist, InternalError> {
            panic!("no rootlist read expected")
        }

        fn rootlist_head(&self) -> Result<RootHead, InternalError> {
            panic!("no rootlist head read expected")
        }

        fn rootlist_changes(&self, _body: ListChanges) -> Result<(), InternalError> {
            panic!("no rootlist write expected")
        }

        fn internal_usable(&self, _area: Area) -> bool {
            true
        }

        fn latch_area(&self, _area: Area, _err: &InternalError) {
            panic!("no latch expected")
        }
    }

    #[test]
    fn a_built_playlist_is_not_reloaded() {
        let mut playlist = built_playlist(RADIO_ID, &good_head(), good_items());
        assert!(!reload_cleared(&NoReads, &mut playlist));
        assert_eq!(playlist.snapshot_id, "cmV2");
        assert_eq!(playlist.num_tracks, 2);
    }
}
