use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use http::Method;
use librespot_core::error::ErrorKind;
use librespot_core::{Session, SpotifyId, SpotifyUri};
use librespot_metadata::Metadata;

use crate::application::ASYNC_RUNTIME;
use crate::jukebox::model::AudioAnalysis;
use crate::spotify::Spotify;

/// On-disk + in-memory cache of immutable analyses, keyed by track id. Mirrors LyricsCache.
pub struct AnalysisCache {
    dir: PathBuf,
    mem: RwLock<HashMap<String, AudioAnalysis>>,
}

impl AnalysisCache {
    pub fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            mem: RwLock::new(HashMap::new()),
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    pub fn get(&self, key: &str) -> Option<AudioAnalysis> {
        if let Some(hit) = self.mem.read().get(key).cloned() {
            return Some(hit);
        }
        let bytes = std::fs::read(self.path(key)).ok()?;
        let a: AudioAnalysis = serde_json::from_slice(&bytes).ok()?;
        self.mem.write().insert(key.to_string(), a.clone());
        Some(a)
    }

    pub fn put(&self, key: &str, analysis: &AudioAnalysis) {
        self.mem.write().insert(key.to_string(), analysis.clone());
        if let Ok(json) = serde_json::to_vec(analysis) {
            let _ = std::fs::write(self.path(key), json);
        }
    }
}

pub trait AnalysisSource: Send + Sync {
    fn id(&self) -> &str;
    fn enabled(&self) -> bool;
    fn fetch(&self, track_id: &str) -> anyhow::Result<Option<AudioAnalysis>>;
}

/// Primary source: Spotify's internal spclient endpoint, reached with the official-client
/// token via librespot. Same credential path as SpClient::get_lyrics.
pub struct SpclientSource {
    pub spotify: Arc<Spotify>,
}

impl AnalysisSource for SpclientSource {
    fn id(&self) -> &str {
        "spclient"
    }

    fn enabled(&self) -> bool {
        self.spotify.session().is_some()
    }

    fn fetch(&self, track_id: &str) -> anyhow::Result<Option<AudioAnalysis>> {
        let Some(session) = self.spotify.session() else {
            return Ok(None);
        };
        // Validate the id; the endpoint takes the base62 track id directly.
        SpotifyId::from_base62(track_id).map_err(|e| anyhow!("invalid track id: {e:?}"))?;

        let Some(bytes) = fetch_relinked(
            track_id,
            |id| request_analysis(&session, id),
            || alternatives(&session, track_id),
        )?
        else {
            return Ok(None);
        };
        let analysis: AudioAnalysis = serde_json::from_slice(&bytes)?;
        if analysis.beats.is_empty() {
            return Ok(None);
        }
        Ok(Some(analysis))
    }
}

/// Run `fut` on the async runtime, failing after 10 seconds.
fn block_on_timeout<T>(
    what: &str,
    fut: impl std::future::Future<Output = Result<T, librespot_core::Error>>,
) -> anyhow::Result<Result<T, librespot_core::Error>> {
    ASYNC_RUNTIME
        .get()
        .unwrap()
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), fut).await })
        .map_err(|_| anyhow!("spclient {what} timed out"))
}

/// The analysis of the track with base62 id `id`, or `None` if Spotify has none under it.
fn request_analysis(session: &Session, id: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let endpoint = format!("/audio-attributes/v1/audio-analysis/{id}?format=json");
    match block_on_timeout(
        "audio-analysis",
        session
            .spclient()
            .request_as_json(&Method::GET, &endpoint, None, None),
    )? {
        Ok(bytes) => Ok(Some(bytes.to_vec())),
        Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow!("spclient audio-analysis failed: {e}")),
    }
}

/// Base62 ids of the alternatives of track `track_id`, the tracks playback is relinked to when
/// the track itself is not available in the user's market.
fn alternatives(session: &Session, track_id: &str) -> anyhow::Result<Vec<String>> {
    let uri = SpotifyUri::from_uri(&format!("spotify:track:{track_id}"))
        .map_err(|e| anyhow!("invalid track id: {e:?}"))?;
    let track = block_on_timeout(
        "track metadata",
        librespot_metadata::Track::get(session, &uri),
    )?
    .map_err(|e| anyhow!("track metadata failed: {e}"))?;
    Ok(track.alternatives.iter().map(SpotifyUri::to_id).collect())
}

/// Fetch the analysis of `track_id` with `request`, and when there is none under that id, of
/// each of its `alternatives` in order. A track relinked in the user's market (no audio files
/// of its own, played through an alternative) has its analysis only under the alternative's
/// id. An error stops the lookup.
fn fetch_relinked(
    track_id: &str,
    request: impl Fn(&str) -> anyhow::Result<Option<Vec<u8>>>,
    alternatives: impl FnOnce() -> anyhow::Result<Vec<String>>,
) -> anyhow::Result<Option<Vec<u8>>> {
    if let Some(body) = request(track_id)? {
        return Ok(Some(body));
    }
    for alt in alternatives()? {
        if let Some(body) = request(&alt)? {
            log::debug!("audio analysis of {track_id} found under its alternative {alt}");
            return Ok(Some(body));
        }
    }
    Ok(None)
}

/// Eternalbox wraps the Spotify analysis under an `analysis` key. The inner object's field
/// names match `AudioAnalysis`, so it deserializes directly.
#[derive(serde::Deserialize)]
struct EternalboxResponse {
    analysis: AudioAnalysis,
}

/// How long an eternalbox instance that could not be reached is skipped.
const ETERNALBOX_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Longest wait for a connection to the eternalbox instance.
const ETERNALBOX_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Fallback source: a public eternalbox instance (configurable). Serves only already-cached
/// analyses (non-200 for un-analyzed tracks -> treated as "no analysis"). When the instance
/// cannot be reached it is skipped for [ETERNALBOX_COOLDOWN], so a dead instance does not
/// cost a timeout on every track.
pub struct EternalboxSource {
    base_url: String,
    down_until: Mutex<Option<Instant>>,
}

impl EternalboxSource {
    pub fn new(base_url: String) -> Self {
        Self {
            base_url,
            down_until: Mutex::new(None),
        }
    }
}

impl AnalysisSource for EternalboxSource {
    fn id(&self) -> &str {
        "eternalbox"
    }

    fn enabled(&self) -> bool {
        self.down_until
            .lock()
            .is_none_or(|until| until <= Instant::now())
    }

    fn fetch(&self, track_id: &str) -> anyhow::Result<Option<AudioAnalysis>> {
        let url = format!(
            "{}/api/analysis/analyse/{track_id}",
            self.base_url.trim_end_matches('/')
        );
        let sent = reqwest::blocking::Client::builder()
            .connect_timeout(ETERNALBOX_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(10))
            .build()?
            .get(&url)
            .send();
        let resp = match sent {
            Ok(resp) => resp,
            Err(e) => {
                *self.down_until.lock() = Some(Instant::now() + ETERNALBOX_COOLDOWN);
                return Err(anyhow!(
                    "{} unreachable, skipped for {}s: {e}",
                    self.base_url,
                    ETERNALBOX_COOLDOWN.as_secs()
                ));
            }
        };
        if !resp.status().is_success() {
            return Ok(None);
        }
        let parsed: EternalboxResponse = resp.json()?;
        if parsed.analysis.beats.is_empty() {
            return Ok(None);
        }
        Ok(Some(parsed.analysis))
    }
}

/// Outcome of looking up the analysis of a track across the sources.
#[derive(Debug, Clone)]
pub enum Lookup {
    Found(AudioAnalysis),
    /// Every source answered and none has an analysis of the track.
    Missing,
    /// No analysis found and at least one source failed (timeout, network), so a later
    /// lookup may succeed.
    Failed,
}

/// One lookup in progress. Threads that ask for the same track meanwhile wait on `cv` until
/// the leading thread publishes the outcome in `done`.
#[derive(Default)]
struct Flight {
    done: Mutex<Option<Lookup>>,
    cv: Condvar,
}

/// Held by the thread that leads a [Flight]. Publishing hands the outcome to the waiters and
/// ends the flight; dropping it unpublished (the lookup panicked) publishes `Failed`, so no
/// waiter hangs.
struct Leader<'a> {
    in_flight: &'a Mutex<HashMap<String, Arc<Flight>>>,
    key: String,
    flight: Arc<Flight>,
    published: bool,
}

impl Leader<'_> {
    fn publish(mut self, outcome: Lookup) -> Lookup {
        self.finish(outcome.clone());
        outcome
    }

    fn finish(&mut self, outcome: Lookup) {
        self.published = true;
        *self.flight.done.lock() = Some(outcome);
        self.in_flight.lock().remove(&self.key);
        self.flight.cv.notify_all();
    }
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        if !self.published {
            self.finish(Lookup::Failed);
        }
    }
}

/// Whether any section of `a` carries the tempo, key and time signature details.
fn has_section_details(a: &AudioAnalysis) -> bool {
    a.sections.iter().any(|s| s.tempo.is_some())
}

pub struct AnalysisManager {
    sources: Vec<Box<dyn AnalysisSource>>,
    cache: AnalysisCache,
    /// Lookups in progress, by cache key, so one track is looked up once at a time.
    in_flight: Mutex<HashMap<String, Arc<Flight>>>,
}

impl AnalysisManager {
    pub fn new(sources: Vec<Box<dyn AnalysisSource>>, cache: AnalysisCache) -> Self {
        Self {
            sources,
            cache,
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    fn cache_key(track_id: &str) -> String {
        track_id.replace(['/', '\\'], "_")
    }

    /// Whether the first source in `order` that this manager knows is enabled. False when
    /// `order` names no known source.
    // Not used until the Pitch view is wired in.
    #[allow(dead_code)]
    pub fn sources_ready(&self, order: &[String]) -> bool {
        order
            .iter()
            .find_map(|id| self.sources.iter().find(|s| s.id() == id))
            .is_some_and(|s| s.enabled())
    }

    /// The enabled sources in `order`.
    fn enabled_sources<'a>(
        &'a self,
        order: &'a [String],
    ) -> impl Iterator<Item = &'a dyn AnalysisSource> + 'a {
        order
            .iter()
            .filter_map(|id| self.sources.iter().find(|s| s.id() == id))
            .filter(|s| s.enabled())
            .map(|s| s.as_ref())
    }

    /// Run `lead` as the only lookup of `key`, or when another thread is already looking it
    /// up, wait for that lookup and return its outcome. No lock is held while `lead` runs.
    fn single_flight(&self, key: &str, lead: impl FnOnce() -> Lookup) -> Lookup {
        let (flight, leading) = {
            let mut map = self.in_flight.lock();
            match map.get(key) {
                Some(flight) => (flight.clone(), false),
                None => {
                    let flight = Arc::new(Flight::default());
                    map.insert(key.to_string(), flight.clone());
                    (flight, true)
                }
            }
        };
        if !leading {
            let mut done = flight.done.lock();
            while done.is_none() {
                flight.cv.wait(&mut done);
            }
            return done
                .clone()
                .expect("the wait loop ends only once an outcome is published");
        }
        let leader = Leader {
            in_flight: &self.in_flight,
            key: key.to_string(),
            flight,
            published: false,
        };
        let outcome = lead();
        leader.publish(outcome)
    }

    /// Returns the first analysis produced by an enabled source in `order`, caching it.
    pub fn fetch(&self, order: &[String], track_id: &str) -> Lookup {
        let key = Self::cache_key(track_id);
        if let Some(hit) = self.cache.get(&key) {
            return Lookup::Found(hit);
        }
        self.fetch_uncached(order, track_id)
    }

    /// The part of [Self::fetch] after a cache miss: one lookup per track at a time, which
    /// first checks the cache again, since the lookup it waited behind may have filled it.
    fn fetch_uncached(&self, order: &[String], track_id: &str) -> Lookup {
        let key = Self::cache_key(track_id);
        self.single_flight(&key, || {
            if let Some(hit) = self.cache.get(&key) {
                return Lookup::Found(hit);
            }
            let mut failed = false;
            for src in self.enabled_sources(order) {
                match src.fetch(track_id) {
                    Ok(Some(mut a)) => {
                        log::debug!(
                            "analysis {track_id} from {}: sections with tempo: {}",
                            src.id(),
                            has_section_details(&a)
                        );
                        a.sections_checked = true;
                        self.cache.put(&key, &a);
                        return Lookup::Found(a);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("analysis source {} failed: {e}", src.id());
                        failed = true;
                    }
                }
            }
            if failed {
                Lookup::Failed
            } else {
                Lookup::Missing
            }
        })
    }

    /// Fill in the section details (tempo, key, time signature) of the cached analysis of
    /// `track_id`, cached before they were read. Takes the sections of the first enabled source
    /// in `order` whose analysis carries a tempo, keeping everything else. When no source has
    /// them, the cached analysis is marked checked as it is only if at least one source returned
    /// an analysis and none failed. Otherwise (a source failed, no source was enabled, or every
    /// source had no analysis) the result is `Failed` and the entry stays unchecked, so a later
    /// refresh asks again. Without a cached analysis nothing is requested and the result is
    /// `Failed`. An entry already checked is returned without a request.
    // Not used until the Pitch view is wired in.
    #[allow(dead_code)]
    pub fn refresh(&self, order: &[String], track_id: &str) -> Lookup {
        let key = Self::cache_key(track_id);
        if self.cache.get(&key).is_none() {
            return Lookup::Failed;
        }
        self.single_flight(&key, || {
            let Some(mut cached) = self.cache.get(&key) else {
                return Lookup::Failed;
            };
            if cached.sections_checked {
                return Lookup::Found(cached);
            }
            let mut failed = false;
            let mut answered = false;
            for src in self.enabled_sources(order) {
                match src.fetch(track_id) {
                    Ok(Some(a)) => {
                        answered = true;
                        let details = has_section_details(&a);
                        log::debug!(
                            "analysis {track_id} from {}: sections with tempo: {details}",
                            src.id()
                        );
                        if details {
                            cached.sections = a.sections;
                            cached.sections_checked = true;
                            self.cache.put(&key, &cached);
                            return Lookup::Found(cached);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("analysis source {} failed: {e}", src.id());
                        failed = true;
                    }
                }
            }
            // Without an analysis from a source, nothing shows that the details are absent:
            // the source may just be down (spclient without a session answers None).
            if failed || !answered {
                return Lookup::Failed;
            }
            cached.sections_checked = true;
            self.cache.put(&key, &cached);
            Lookup::Found(cached)
        })
    }
}

/// Test sources and helpers shared by the analysis tests and the pitch feed thread tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::jukebox::model::{Section, TimeInterval};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};

    /// How long a test waits on a channel before it fails instead of hanging.
    pub(crate) const WAIT: Duration = Duration::from_secs(5);

    /// What a [Gate] source answers.
    #[derive(Clone)]
    pub(crate) enum Answer {
        Analysis(AudioAnalysis),
        None,
        Error,
        Panic,
    }

    /// The test's ends of a gated source: `entered` receives one message per call that reached
    /// the gate, and each message sent on `release` lets one blocked call return.
    pub(crate) struct GateHandles {
        pub entered: Receiver<()>,
        pub release: Sender<()>,
    }

    /// A test source that counts its calls, can be switched off, and optionally blocks each
    /// call until the test releases it.
    pub(crate) struct Gate {
        id: &'static str,
        pub calls: Arc<AtomicUsize>,
        pub enabled: Arc<AtomicBool>,
        answer: Answer,
        gate: Option<(Sender<()>, Mutex<Receiver<()>>)>,
    }

    impl Gate {
        pub(crate) fn new(id: &'static str, answer: Answer) -> Self {
            Self {
                id,
                calls: Arc::new(AtomicUsize::new(0)),
                enabled: Arc::new(AtomicBool::new(true)),
                answer,
                gate: None,
            }
        }

        pub(crate) fn gated(id: &'static str, answer: Answer) -> (Self, GateHandles) {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let mut gate = Self::new(id, answer);
            gate.gate = Some((entered_tx, Mutex::new(release_rx)));
            (
                gate,
                GateHandles {
                    entered: entered_rx,
                    release: release_tx,
                },
            )
        }
    }

    impl AnalysisSource for Gate {
        fn id(&self) -> &str {
            self.id
        }

        fn enabled(&self) -> bool {
            self.enabled.load(Ordering::SeqCst)
        }

        fn fetch(&self, _track_id: &str) -> anyhow::Result<Option<AudioAnalysis>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, release)) = &self.gate {
                let _ = entered.send(());
                release
                    .lock()
                    .recv_timeout(WAIT)
                    .expect("gated source was never released");
            }
            match &self.answer {
                Answer::Analysis(a) => Ok(Some(a.clone())),
                Answer::None => Ok(None),
                Answer::Error => Err(anyhow!("gate source failed")),
                Answer::Panic => panic!("gate source panicked"),
            }
        }
    }

    /// An analysis with one beat per entry of `beats` and one section, with `tempo` when given.
    pub(crate) fn analysis(beats: &[f64], tempo: Option<f64>) -> AudioAnalysis {
        AudioAnalysis {
            beats: beats
                .iter()
                .map(|&start| TimeInterval {
                    start,
                    duration: 0.5,
                    confidence: 1.0,
                })
                .collect(),
            sections: vec![Section {
                start: 0.0,
                duration: 10.0,
                tempo,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// A manager over `sources` with a fresh cache directory named after `name`.
    pub(crate) fn manager_over(
        name: &str,
        sources: Vec<Box<dyn AnalysisSource>>,
    ) -> AnalysisManager {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ncspot-jb-support-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        AnalysisManager::new(sources, AnalysisCache::new(dir))
    }

    /// Put `a` into the manager's cache under `track_id`, as an earlier run would have.
    pub(crate) fn seed(mgr: &AnalysisManager, track_id: &str, a: &AudioAnalysis) {
        mgr.cache.put(&AnalysisManager::cache_key(track_id), a);
    }

    /// The manager's cached analysis of `track_id`.
    pub(crate) fn cached(mgr: &AnalysisManager, track_id: &str) -> Option<AudioAnalysis> {
        mgr.cache.get(&AnalysisManager::cache_key(track_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jukebox::model::{AudioAnalysis, TimeInterval};

    fn sample() -> AudioAnalysis {
        AudioAnalysis {
            bars: vec![],
            beats: vec![TimeInterval {
                start: 0.0,
                duration: 1.0,
                confidence: 1.0,
            }],
            tatums: vec![],
            sections: vec![],
            segments: vec![],
            ..Default::default()
        }
    }

    struct Mock {
        id: &'static str,
        result: Option<AudioAnalysis>,
    }
    impl AnalysisSource for Mock {
        fn id(&self) -> &str {
            self.id
        }
        fn enabled(&self) -> bool {
            true
        }
        fn fetch(&self, _t: &str) -> anyhow::Result<Option<AudioAnalysis>> {
            Ok(self.result.clone())
        }
    }

    #[test]
    fn cache_round_trips_from_disk() {
        let dir = std::env::temp_dir().join(format!("ncspot-jukebox-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let c = AnalysisCache::new(dir.clone());
            c.put("abc", &sample());
        }
        let c2 = AnalysisCache::new(dir.clone());
        assert_eq!(c2.get("abc").unwrap().beats.len(), 1);
        assert!(c2.get("missing").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eternalbox_wrapped_payload_parses() {
        let json = r#"{
            "analysis": {
                "beats": [{"start": 0.0, "duration": 0.5, "confidence": 0.9}],
                "segments": [{
                    "start": 0.0, "duration": 0.3, "confidence": 0.6,
                    "loudness_start": -20.0, "loudness_max": -5.0,
                    "loudness_max_time": 0.1, "loudness_end": 0.0,
                    "pitches": [0.1], "timbre": [1.0]
                }]
            }
        }"#;
        let parsed: EternalboxResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.analysis.beats.len(), 1);
        assert_eq!(parsed.analysis.segments[0].timbre, vec![1.0]);
    }

    #[test]
    fn manager_returns_first_source_in_order() {
        let dir = std::env::temp_dir().join(format!("ncspot-jb-mgr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mgr = AnalysisManager::new(
            vec![
                Box::new(Mock {
                    id: "spclient",
                    result: None,
                }),
                Box::new(Mock {
                    id: "eternalbox",
                    result: Some(sample()),
                }),
            ],
            AnalysisCache::new(dir.clone()),
        );
        let order = vec!["spclient".to_string(), "eternalbox".to_string()];
        assert!(matches!(mgr.fetch(&order, "trackid1"), Lookup::Found(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Failing;
    impl AnalysisSource for Failing {
        fn id(&self) -> &str {
            "failing"
        }
        fn enabled(&self) -> bool {
            true
        }
        fn fetch(&self, _t: &str) -> anyhow::Result<Option<AudioAnalysis>> {
            Err(anyhow!("timed out"))
        }
    }

    fn manager(name: &str, sources: Vec<Box<dyn AnalysisSource>>) -> (AnalysisManager, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ncspot-jb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (
            AnalysisManager::new(sources, AnalysisCache::new(dir.clone())),
            dir,
        )
    }

    #[test]
    fn manager_reports_missing_when_every_source_has_none() {
        let (mgr, dir) = manager(
            "missing",
            vec![Box::new(Mock {
                id: "spclient",
                result: None,
            })],
        );
        assert!(matches!(
            mgr.fetch(&["spclient".to_string()], "t"),
            Lookup::Missing
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manager_reports_failed_when_a_source_errored_and_none_found() {
        let (mgr, dir) = manager(
            "failed",
            vec![
                Box::new(Failing),
                Box::new(Mock {
                    id: "spclient",
                    result: None,
                }),
            ],
        );
        let order = vec!["failing".to_string(), "spclient".to_string()];
        assert!(matches!(mgr.fetch(&order, "t"), Lookup::Failed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manager_prefers_a_found_analysis_over_an_earlier_error() {
        let (mgr, dir) = manager(
            "found-after-error",
            vec![
                Box::new(Failing),
                Box::new(Mock {
                    id: "spclient",
                    result: Some(sample()),
                }),
            ],
        );
        let order = vec!["failing".to_string(), "spclient".to_string()];
        assert!(matches!(mgr.fetch(&order, "t"), Lookup::Found(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreachable_eternalbox_is_skipped_for_a_cooldown() {
        // Port 9 (discard) on localhost refuses the connection at once.
        let src = EternalboxSource::new("http://127.0.0.1:9".to_string());
        assert!(src.enabled());
        assert!(src.fetch("4cOdK2wGLETKBW3PvgPWqT").is_err());
        assert!(!src.enabled());
    }

    use std::cell::RefCell;

    #[test]
    fn relinked_lookup_uses_the_track_itself_when_it_has_an_analysis() {
        let body = fetch_relinked(
            "main",
            |id| Ok((id == "main").then(|| b"main".to_vec())),
            || panic!("alternatives must not be looked up"),
        )
        .unwrap();
        assert_eq!(body, Some(b"main".to_vec()));
    }

    #[test]
    fn relinked_lookup_tries_alternatives_in_order() {
        let asked = RefCell::new(Vec::new());
        let body = fetch_relinked(
            "main",
            |id| {
                asked.borrow_mut().push(id.to_string());
                Ok((id == "alt2").then(|| b"alt2".to_vec()))
            },
            || {
                Ok(vec![
                    "alt1".to_string(),
                    "alt2".to_string(),
                    "alt3".to_string(),
                ])
            },
        )
        .unwrap();
        assert_eq!(body, Some(b"alt2".to_vec()));
        assert_eq!(*asked.borrow(), vec!["main", "alt1", "alt2"]);
    }

    #[test]
    fn relinked_lookup_without_alternatives_is_missing() {
        let body = fetch_relinked("main", |_| Ok(None), || Ok(vec![])).unwrap();
        assert_eq!(body, None);
    }

    #[test]
    fn relinked_lookup_does_not_try_alternatives_after_an_error() {
        let result = fetch_relinked(
            "main",
            |_| Err(anyhow!("timed out")),
            || panic!("alternatives must not be looked up"),
        );
        assert!(result.is_err());
    }

    use super::test_support::{Answer, Gate, WAIT, analysis, cached, manager_over, seed};
    use std::sync::atomic::Ordering;

    fn order(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn fetch_marks_new_analyses_checked() {
        let mgr = manager_over(
            "marks",
            vec![Box::new(Gate::new(
                "s",
                Answer::Analysis(analysis(&[0.0], None)),
            ))],
        );
        match mgr.fetch(&order(&["s"]), "t") {
            Lookup::Found(a) => assert!(a.sections_checked),
            other => panic!("expected Found, got {other:?}"),
        }
        assert!(cached(&mgr, "t").unwrap().sections_checked);
    }

    #[test]
    fn refresh_merges_sections_only() {
        let fresh = analysis(&[0.0, 0.5], Some(100.0));
        let mgr = manager_over(
            "merge",
            vec![Box::new(Gate::new("s", Answer::Analysis(fresh.clone())))],
        );
        let old = analysis(&[0.0], None);
        seed(&mgr, "t", &old);
        assert!(matches!(mgr.refresh(&order(&["s"]), "t"), Lookup::Found(_)));
        let now = cached(&mgr, "t").unwrap();
        assert_eq!(now.beats, old.beats);
        assert_eq!(now.sections, fresh.sections);
        assert!(now.sections_checked);
    }

    #[test]
    fn refresh_takes_first_source_with_tempo() {
        let one = Gate::new("one", Answer::Analysis(analysis(&[0.0], None)));
        let two = Gate::new("two", Answer::Analysis(analysis(&[0.0], Some(90.0))));
        let (calls1, calls2) = (one.calls.clone(), two.calls.clone());
        let mgr = manager_over("first-tempo", vec![Box::new(one), Box::new(two)]);
        seed(&mgr, "t", &analysis(&[0.0], None));
        assert!(matches!(
            mgr.refresh(&order(&["one", "two"]), "t"),
            Lookup::Found(_)
        ));
        let now = cached(&mgr, "t").unwrap();
        assert_eq!(now.sections[0].tempo, Some(90.0));
        assert_eq!(calls1.load(Ordering::SeqCst), 1);
        assert_eq!(calls2.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn refresh_without_details_marks_checked() {
        let mut fresh = analysis(&[0.0], None);
        fresh.sections[0].duration = 99.0;
        let mgr = manager_over(
            "no-details",
            vec![Box::new(Gate::new("s", Answer::Analysis(fresh)))],
        );
        let old = analysis(&[0.0], None);
        seed(&mgr, "t", &old);
        assert!(matches!(mgr.refresh(&order(&["s"]), "t"), Lookup::Found(_)));
        let now = cached(&mgr, "t").unwrap();
        assert!(now.sections_checked);
        assert_eq!(now.sections, old.sections);
    }

    #[test]
    fn refresh_failure_leaves_unchecked() {
        let mgr = manager_over(
            "refresh-fail",
            vec![Box::new(Gate::new("s", Answer::Error))],
        );
        seed(&mgr, "t", &analysis(&[0.0], None));
        assert!(matches!(mgr.refresh(&order(&["s"]), "t"), Lookup::Failed));
        assert!(!cached(&mgr, "t").unwrap().sections_checked);
    }

    #[test]
    fn refresh_without_cache_entry_fails() {
        let src = Gate::new("s", Answer::Analysis(analysis(&[0.0], Some(90.0))));
        let calls = src.calls.clone();
        let mgr = manager_over("refresh-empty", vec![Box::new(src)]);
        assert!(matches!(mgr.refresh(&order(&["s"]), "t"), Lookup::Failed));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn refresh_with_no_enabled_source_fails() {
        let src = Gate::new("s", Answer::Analysis(analysis(&[0.0], Some(90.0))));
        src.enabled.store(false, Ordering::SeqCst);
        let mgr = manager_over("refresh-disabled", vec![Box::new(src)]);
        seed(&mgr, "t", &analysis(&[0.0], None));
        assert!(matches!(mgr.refresh(&order(&["s"]), "t"), Lookup::Failed));
        assert!(!cached(&mgr, "t").unwrap().sections_checked);
    }

    #[test]
    fn refresh_with_only_missing_answers_fails() {
        let mgr = manager_over(
            "refresh-missing",
            vec![
                Box::new(Gate::new("one", Answer::None)),
                Box::new(Gate::new("two", Answer::None)),
            ],
        );
        seed(&mgr, "t", &analysis(&[0.0], None));
        assert!(matches!(
            mgr.refresh(&order(&["one", "two"]), "t"),
            Lookup::Failed
        ));
        assert!(!cached(&mgr, "t").unwrap().sections_checked);
    }

    #[test]
    fn refresh_of_checked_entry_sends_no_request() {
        let src = Gate::new("s", Answer::Analysis(analysis(&[0.0], Some(90.0))));
        let calls = src.calls.clone();
        let mgr = manager_over("refresh-checked", vec![Box::new(src)]);
        let mut done = analysis(&[0.0], None);
        done.sections_checked = true;
        seed(&mgr, "t", &done);
        assert!(matches!(mgr.refresh(&order(&["s"]), "t"), Lookup::Found(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn refresh_error_then_no_tempo_fails() {
        let mgr = manager_over(
            "refresh-err-none",
            vec![
                Box::new(Gate::new("one", Answer::Error)),
                Box::new(Gate::new("two", Answer::Analysis(analysis(&[0.0], None)))),
            ],
        );
        seed(&mgr, "t", &analysis(&[0.0], None));
        assert!(matches!(
            mgr.refresh(&order(&["one", "two"]), "t"),
            Lookup::Failed
        ));
        assert!(!cached(&mgr, "t").unwrap().sections_checked);
    }

    #[test]
    fn refresh_error_then_tempo_finds() {
        let fresh = analysis(&[0.0, 0.5], Some(90.0));
        let mgr = manager_over(
            "refresh-err-tempo",
            vec![
                Box::new(Gate::new("one", Answer::Error)),
                Box::new(Gate::new("two", Answer::Analysis(fresh.clone()))),
            ],
        );
        seed(&mgr, "t", &analysis(&[0.0], None));
        assert!(matches!(
            mgr.refresh(&order(&["one", "two"]), "t"),
            Lookup::Found(_)
        ));
        let now = cached(&mgr, "t").unwrap();
        assert_eq!(now.sections, fresh.sections);
        assert!(now.sections_checked);
    }

    /// Thread one fetches through a gated source; once it is inside the source, thread two
    /// fetches too; then the source is released. Returns both outcomes and the call count.
    fn two_concurrent_fetches(name: &str, answer: Answer) -> (Lookup, Lookup, usize) {
        let (src, gate) = Gate::gated("s", answer);
        let calls = src.calls.clone();
        let mgr = Arc::new(manager_over(name, vec![Box::new(src)]));
        let m1 = mgr.clone();
        let one = std::thread::spawn(move || m1.fetch(&order(&["s"]), "t"));
        gate.entered.recv_timeout(WAIT).unwrap();
        let (two_started_tx, two_started_rx) = std::sync::mpsc::channel();
        let m2 = mgr.clone();
        let two = std::thread::spawn(move || {
            two_started_tx.send(()).unwrap();
            m2.fetch(&order(&["s"]), "t")
        });
        two_started_rx.recv_timeout(WAIT).unwrap();
        // Wait until thread two is parked on the flight before releasing the source.
        wait_for_waiter(&mgr, "t");
        gate.release.send(()).unwrap();
        let r1 = one.join().unwrap();
        let r2 = two.join().unwrap();
        (r1, r2, calls.load(Ordering::SeqCst))
    }

    /// Block until some thread waits on the in-flight lookup of `track_id`.
    fn wait_for_waiter(mgr: &AnalysisManager, track_id: &str) {
        let key = AnalysisManager::cache_key(track_id);
        let deadline = Instant::now() + WAIT;
        loop {
            let waiting = mgr
                .in_flight
                .lock()
                .get(&key)
                .is_some_and(|f| Arc::strong_count(f) > 2);
            if waiting {
                return;
            }
            assert!(Instant::now() < deadline, "no waiter joined the flight");
            std::thread::yield_now();
        }
    }

    #[test]
    fn concurrent_lookups_share_one_request() {
        let (r1, r2, calls) =
            two_concurrent_fetches("share", Answer::Analysis(analysis(&[0.0], None)));
        assert!(matches!(r1, Lookup::Found(_)));
        assert!(matches!(r2, Lookup::Found(_)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn concurrent_failure_is_shared() {
        let (r1, r2, calls) = two_concurrent_fetches("share-fail", Answer::Error);
        assert!(matches!(r1, Lookup::Failed));
        assert!(matches!(r2, Lookup::Failed));
        assert_eq!(calls, 1);
    }

    #[test]
    fn guard_rechecks_cache() {
        let src = Gate::new("s", Answer::Analysis(analysis(&[0.0], None)));
        let calls = src.calls.clone();
        let mgr = manager_over("recheck", vec![Box::new(src)]);
        seed(&mgr, "t", &analysis(&[0.0, 0.5], None));
        assert!(matches!(
            mgr.fetch_uncached(&order(&["s"]), "t"),
            Lookup::Found(_)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn panicking_source_does_not_hang_waiters() {
        let (src, gate) = Gate::gated("s", Answer::Panic);
        let mgr = Arc::new(manager_over("panic", vec![Box::new(src)]));
        let m1 = mgr.clone();
        let one = std::thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                m1.fetch(&order(&["s"]), "t")
            }))
            .is_err()
        });
        gate.entered.recv_timeout(WAIT).unwrap();
        let m2 = mgr.clone();
        let two = std::thread::spawn(move || m2.fetch(&order(&["s"]), "t"));
        wait_for_waiter(&mgr, "t");
        gate.release.send(()).unwrap();
        assert!(
            one.join().unwrap(),
            "thread one's lookup should have panicked"
        );
        assert!(matches!(two.join().unwrap(), Lookup::Failed));
    }

    #[test]
    fn other_keys_are_not_blocked() {
        let (src, gate) = Gate::gated("s", Answer::Analysis(analysis(&[0.0], None)));
        let mgr = Arc::new(manager_over("other-keys", vec![Box::new(src)]));
        seed(&mgr, "b", &analysis(&[0.0], None));
        let m1 = mgr.clone();
        let one = std::thread::spawn(move || m1.fetch(&order(&["s"]), "a"));
        gate.entered.recv_timeout(WAIT).unwrap();
        assert!(matches!(mgr.fetch(&order(&["s"]), "b"), Lookup::Found(_)));
        gate.release.send(()).unwrap();
        assert!(matches!(one.join().unwrap(), Lookup::Found(_)));
    }

    #[test]
    fn fetch_during_refresh_hits_cache() {
        let (src, gate) = Gate::gated("s", Answer::Analysis(analysis(&[0.0], Some(120.0))));
        let mgr = Arc::new(manager_over("during-refresh", vec![Box::new(src)]));
        let old = analysis(&[0.0], None);
        seed(&mgr, "t", &old);
        let m1 = mgr.clone();
        let refresher = std::thread::spawn(move || m1.refresh(&order(&["s"]), "t"));
        gate.entered.recv_timeout(WAIT).unwrap();
        match mgr.fetch(&order(&["s"]), "t") {
            Lookup::Found(a) => {
                assert_eq!(a.sections, old.sections);
                assert!(!a.sections_checked);
            }
            other => panic!("expected Found, got {other:?}"),
        }
        gate.release.send(()).unwrap();
        assert!(matches!(refresher.join().unwrap(), Lookup::Found(_)));
    }

    #[test]
    fn sources_ready_follows_first_source() {
        let a = Gate::new("a", Answer::None);
        let b = Gate::new("b", Answer::None);
        let (a_on, b_on) = (a.enabled.clone(), b.enabled.clone());
        a_on.store(false, Ordering::SeqCst);
        let mgr = manager_over("ready", vec![Box::new(a), Box::new(b)]);
        assert!(!mgr.sources_ready(&order(&["a", "b"])));
        a_on.store(true, Ordering::SeqCst);
        assert!(mgr.sources_ready(&order(&["a", "b"])));
        assert!(mgr.sources_ready(&order(&["x", "b"])));
        b_on.store(false, Ordering::SeqCst);
        assert!(!mgr.sources_ready(&order(&["x", "b"])));
        assert!(!mgr.sources_ready(&[]));
    }
}
