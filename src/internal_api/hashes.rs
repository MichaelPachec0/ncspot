//! The persisted-query hashes of Spotify's Pathfinder endpoint. Spotify retires hashes
//! without notice, so every operation has a list of candidates: the last one that worked, the
//! user's overrides from `pathfinder_hashes.json`, then the built-in ones. A hash that Spotify
//! refuses is left out for the rest of the session.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use log::warn;
use parking_lot::Mutex;

use super::error::InternalError;
use super::pathfinder::Outcome;

/// One Pathfinder operation: the six searches, related artists and the two Browse queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    Desktop,
    Tracks,
    Artists,
    Albums,
    Playlists,
    Podcasts,
    ArtistRelated,
    BrowseAll,
    BrowsePage,
}

impl Operation {
    pub const ALL: [Self; 9] = [
        Self::Desktop,
        Self::Tracks,
        Self::Artists,
        Self::Albums,
        Self::Playlists,
        Self::Podcasts,
        Self::ArtistRelated,
        Self::BrowseAll,
        Self::BrowsePage,
    ];

    /// The operation name Spotify uses, also the key in the override file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Desktop => "searchDesktop",
            Self::Tracks => "searchTracks",
            Self::Artists => "searchArtists",
            Self::Albums => "searchAlbums",
            Self::Playlists => "searchPlaylists",
            Self::Podcasts => "searchPodcasts",
            Self::ArtistRelated => "queryArtistRelated",
            Self::BrowseAll => "browseAll",
            Self::BrowsePage => "browsePage",
        }
    }

    /// JSON pointer of the reply object the operation answers with.
    pub fn root(self) -> &'static str {
        match self {
            Self::ArtistRelated => "/data/artistUnion",
            Self::BrowseAll => "/data/browseStart",
            Self::BrowsePage => "/data/browse",
            Self::Desktop
            | Self::Tracks
            | Self::Artists
            | Self::Albums
            | Self::Playlists
            | Self::Podcasts => "/data/searchV2",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.name() == name)
    }

    /// Built-in hashes, newest first.
    pub fn builtin(self) -> &'static [&'static str] {
        match self {
            Self::Desktop => &[
                "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03",
                "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c",
                "3c9d3f60dac5dea3876b6db3f534192b1c1d90032c4233c1bbaba526db41eb31",
                "4801118d4a100f756e833d33984436a3899cff359c532f8fd3aaf174b60b3b49",
            ],
            Self::Tracks => &["b02683192a98dde7966b5e6655a79eeb62713eab703eda9902c932818dd52751"],
            Self::Artists => &["7bf95d754fdbe32c8b161fbbe54d1ae50974900df4dce4c8f1afcbcad153224d"],
            Self::Albums => &["202cb3305e31e5a0767ba7925f28bd728cf8f8b0217e6da43909056071cd70e9"],
            Self::Playlists => {
                &["d520014e748f9ea44f7707d8df1819867ac1205e8b7f3e28f22fe5fc858921b1"]
            }
            Self::Podcasts => &["0195d9f61b43606d490bca64c3456e3593528cea6cc05c7e822c7c42beed0f4e"],
            Self::ArtistRelated => {
                &["3d031d6cb22a2aa7c8d203d49b49df731f58b1e2799cc38d9876d58771aa66f3"]
            }
            Self::BrowseAll => {
                &["dbd8b55e09a58afc52eab438bc228ba28fd72ac2f2148c6c26354980e4579001"]
            }
            Self::BrowsePage => {
                &["f5c4e6d668f5716464a231c1cc8b22c1cbf6ad68b09929fd7de813a30581298b"]
            }
        }
    }
}

/// Most override hashes kept per operation.
pub const MAX_OVERRIDES: usize = 8;
/// Name of the override file in the configuration folder. ncspot only reads it.
pub const OVERRIDE_FILE: &str = "pathfinder_hashes.json";
pub type Overrides = HashMap<Operation, Vec<String>>;
/// Called with (operation name, hash) when the last working hash changes.
pub type Persist = Arc<dyn Fn(&str, &str) + Send + Sync>;

fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The usable overrides in `text` and the warnings to log (no file contents in them beyond a
/// key name or a count).
pub fn parse_overrides(text: &str) -> (Overrides, Vec<String>) {
    let mut overrides = Overrides::new();
    let mut warnings = Vec::new();
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => {
            warnings.push(format!("{OVERRIDE_FILE} is not valid JSON, ignored"));
            return (overrides, warnings);
        }
    };
    let Some(object) = value.as_object() else {
        warnings.push(format!("{OVERRIDE_FILE} is not a JSON object, ignored"));
        return (overrides, warnings);
    };
    for (key, value) in object {
        let Some(op) = Operation::from_name(key) else {
            warnings.push(format!("{OVERRIDE_FILE}: unknown key \"{key}\" ignored"));
            continue;
        };
        let Some(entries) = value.as_array() else {
            warnings.push(format!("{OVERRIDE_FILE}: {key}: 1 entry skipped"));
            continue;
        };
        let mut valid: Vec<String> = Vec::new();
        for hash in entries
            .iter()
            .filter_map(|entry| entry.as_str().filter(|s| is_hash(s)))
        {
            if !valid.iter().any(|seen| seen == hash) {
                valid.push(hash.to_string());
            }
        }
        let skipped = entries.len() - valid.len();
        if skipped > 0 {
            warnings.push(format!("{OVERRIDE_FILE}: {key}: {skipped} entries skipped"));
        }
        if valid.len() > MAX_OVERRIDES {
            warnings.push(format!(
                "{OVERRIDE_FILE}: {key}: only the first {MAX_OVERRIDES} hashes are used"
            ));
            valid.truncate(MAX_OVERRIDES);
        }
        if !valid.is_empty() {
            overrides.insert(op, valid);
        }
    }
    (overrides, warnings)
}

/// Read `path`; a missing file is silent, every warning is logged at `warn`.
pub fn load_overrides(path: &Path) -> Overrides {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Overrides::new(),
        Err(err) => {
            warn!("could not read {OVERRIDE_FILE}: {}", err.kind());
            return Overrides::new();
        }
    };
    let (overrides, warnings) = parse_overrides(&text);
    for warning in warnings {
        warn!("{warning}");
    }
    overrides
}

#[derive(Default)]
struct State {
    bad: HashSet<String>,
    working: Option<String>,
    /// How often each hash answered in this session.
    answers: HashMap<String, u64>,
    /// Per hash under suspicion after an HTTP 400: the requests it refused that another
    /// operation answered.
    witnessed: HashMap<String, Vec<u64>>,
}

/// A hash that drew an HTTP 400, with its answer count from just before it was sent. The
/// count shows whether the hash answered some other request since.
#[derive(Debug, Clone, PartialEq)]
pub struct Suspect {
    pub hash: String,
    answered: u64,
}

/// Distinct requests another operation must answer before a hash that refused them is
/// marked bad: one request may be something only that operation refuses.
const WITNESSES: usize = 2;

struct Shared {
    overrides: Overrides,
    state: Mutex<HashMap<Operation, State>>,
    persist: Persist,
}

/// The hashes of every operation. Clones share all state.
#[derive(Clone)]
pub struct HashStore {
    shared: Arc<Shared>,
}

impl Default for HashStore {
    /// No overrides, no saved hashes, nothing persisted.
    fn default() -> Self {
        Self::new(Overrides::new(), &HashMap::new(), Arc::new(|_, _| {}))
    }
}

impl HashStore {
    pub fn new(overrides: Overrides, saved: &HashMap<String, String>, persist: Persist) -> Self {
        let mut state = HashMap::new();
        for op in Operation::ALL {
            let working = saved.get(op.name()).cloned();
            state.insert(
                op,
                State {
                    working,
                    ..State::default()
                },
            );
        }
        let this = Self {
            shared: Arc::new(Shared {
                overrides,
                state: Mutex::new(state),
                persist,
            }),
        };
        // A saved hash that is in no list is never a candidate.
        {
            let mut state = this.shared.state.lock();
            for op in Operation::ALL {
                let known = this.listed(op);
                let entry = state.entry(op).or_default();
                if entry.working.as_ref().is_some_and(|w| !known.contains(w)) {
                    entry.working = None;
                }
            }
        }
        this
    }

    /// Overrides then built-in hashes, each once.
    fn listed(&self, op: Operation) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let own = self
            .shared
            .overrides
            .get(&op)
            .into_iter()
            .flatten()
            .cloned();
        for hash in own.chain(op.builtin().iter().map(|h| h.to_string())) {
            if !out.contains(&hash) {
                out.push(hash);
            }
        }
        out
    }

    /// Hashes to try, in order, without the ones marked bad.
    pub fn candidates(&self, op: Operation) -> Vec<String> {
        let mut list = self.listed(op);
        let state = self.shared.state.lock();
        let Some(entry) = state.get(&op) else {
            return list;
        };
        if let Some(working) = &entry.working
            && let Some(at) = list.iter().position(|h| h == working)
        {
            let hash = list.remove(at);
            list.insert(0, hash);
        }
        list.retain(|h| !entry.bad.contains(h));
        list
    }

    pub fn mark_bad(&self, op: Operation, hash: &str) {
        let mut state = self.shared.state.lock();
        let entry = state.entry(op).or_default();
        entry.bad.insert(hash.to_string());
        entry.witnessed.remove(hash);
        if entry.working.as_deref() == Some(hash) {
            entry.working = None;
        }
    }

    /// How often `hash` answered in this session.
    fn answered(&self, op: Operation, hash: &str) -> u64 {
        let state = self.shared.state.lock();
        state
            .get(&op)
            .and_then(|entry| entry.answers.get(hash).copied())
            .unwrap_or(0)
    }

    /// Mark the suspect bad unless it answered since its HTTP 400. True when it was marked.
    fn mark_suspect_bad(&self, op: Operation, suspect: &Suspect) -> bool {
        let mut state = self.shared.state.lock();
        let entry = state.entry(op).or_default();
        if entry.answers.get(&suspect.hash).copied().unwrap_or(0) != suspect.answered {
            return false;
        }
        entry.bad.insert(suspect.hash.clone());
        entry.witnessed.remove(&suspect.hash);
        if entry.working.as_deref() == Some(suspect.hash.as_str()) {
            entry.working = None;
        }
        true
    }

    /// Record that another operation answered `request`, which the suspect refused. The
    /// suspect is marked bad once that holds for [WITNESSES] distinct requests, and never
    /// when it answered since its HTTP 400. True when it was marked.
    fn witness_suspect(&self, op: Operation, suspect: &Suspect, request: u64) -> bool {
        let mut state = self.shared.state.lock();
        let entry = state.entry(op).or_default();
        // Already marked (an HTTP 412 on another thread): nothing to count.
        if entry.bad.contains(&suspect.hash) {
            return false;
        }
        if entry.answers.get(&suspect.hash).copied().unwrap_or(0) != suspect.answered {
            return false;
        }
        let seen = entry.witnessed.entry(suspect.hash.clone()).or_default();
        if !seen.contains(&request) {
            seen.push(request);
        }
        if seen.len() < WITNESSES {
            return false;
        }
        entry.bad.insert(suspect.hash.clone());
        entry.witnessed.remove(&suspect.hash);
        if entry.working.as_deref() == Some(suspect.hash.as_str()) {
            entry.working = None;
        }
        true
    }

    /// Remember `hash` as working; calls `persist` only when it differs from the last one.
    pub fn mark_working(&self, op: Operation, hash: &str) {
        let changed = {
            let mut state = self.shared.state.lock();
            let entry = state.entry(op).or_default();
            // An answer outranks an earlier bad mark (another thread's HTTP 400 for the same
            // hash while this answer was on its way).
            entry.bad.remove(hash);
            // It also ends any suspicion from an HTTP 400.
            entry.witnessed.remove(hash);
            *entry.answers.entry(hash.to_string()).or_default() += 1;
            if entry.working.as_deref() == Some(hash) {
                false
            } else {
                entry.working = Some(hash.to_string());
                true
            }
        };
        // Outside the lock: persist takes the configuration's state lock.
        if changed {
            (self.shared.persist)(op.name(), hash);
        }
    }

    pub fn is_bad(&self, op: Operation, hash: &str) -> bool {
        let state = self.shared.state.lock();
        state.get(&op).is_some_and(|entry| entry.bad.contains(hash))
    }

    /// True once every candidate of `op` was marked bad.
    pub fn is_retired(&self, op: Operation) -> bool {
        self.candidates(op).is_empty()
    }
}

#[derive(Debug, PartialEq)]
pub enum RotateError {
    /// Every candidate is bad; nothing was or will be sent for this operation.
    Retired,
    /// The request was refused (`Outcome::NoResult`, or an unreadable `Outcome::Partial`);
    /// no hash was marked for it.
    NoResult,
    /// The rotation ran out and these hashes drew an HTTP 400 without another hash of the
    /// operation answering the request: the hashes or the request may be at fault. None of
    /// them was marked; a caller that gets the same request answered by another operation
    /// passes them to [witness].
    Rejected(Vec<Suspect>),
    Failed(InternalError),
}

/// Try the candidates of `op` in order. `send(hash)` sends one query; `read(answer)` returns
/// `None` when the answer's required sections are missing or unreadable.
pub fn rotate<T>(
    store: &HashStore,
    op: Operation,
    mut send: impl FnMut(&str) -> Result<Outcome, InternalError>,
    mut read: impl FnMut(&serde_json::Value) -> Option<T>,
) -> Result<T, RotateError> {
    if store.is_retired(op) {
        return Err(RotateError::Retired);
    }
    // Hashes that drew an HTTP 400 in this rotation. A 400 can be the hash's fault or the
    // request's, so they are marked bad only once another hash answers the same request.
    let mut rejected: Vec<Suspect> = Vec::new();
    for hash in store.candidates(op) {
        // The list is a snapshot: another thread may have marked this hash since.
        if store.is_bad(op, &hash) {
            continue;
        }
        let answered = store.answered(op, &hash);
        match send(&hash) {
            Ok(Outcome::Answer(answer)) => {
                if let Some(value) = read(&answer) {
                    store.mark_working(op, &hash);
                    // Same operation, same request: one answer is enough. A suspect that
                    // answered on another thread meanwhile is left alone.
                    for suspect in &rejected {
                        if store.mark_suspect_bad(op, suspect) {
                            log_marked(op, &suspect.hash);
                        }
                    }
                    return Ok(value);
                }
            }
            // A partial answer is a server-side failure: read what came back, never blame
            // the hash. The cost: an answer whose shape changed and that also carries errors
            // fails the search instead of moving on to the next hash, so it is logged.
            Ok(Outcome::Partial(answer)) => {
                return match read(&answer) {
                    Some(value) => {
                        store.mark_working(op, &hash);
                        Ok(value)
                    }
                    None => {
                        warn!(
                            "{}: an answer with errors could not be read, hash {} kept; if \
                             this repeats, the answer shape may have changed",
                            op.name(),
                            short(&hash)
                        );
                        Err(RotateError::NoResult)
                    }
                };
            }
            Ok(Outcome::BadHash) => {}
            Ok(Outcome::BadRequest) => {
                rejected.push(Suspect { hash, answered });
                continue;
            }
            Ok(Outcome::NoResult) => return Err(RotateError::NoResult),
            Err(err) => return Err(RotateError::Failed(err)),
        }
        retire(store, op, &hash);
    }
    if !rejected.is_empty() {
        // No hash answered this request, so the request may be the cause.
        warn!(
            "{}: request rejected (http 400) with {} hashes, none marked",
            op.name(),
            rejected.len()
        );
        return Err(RotateError::Rejected(rejected));
    }
    warn!("{}: every known hash is retired", op.name());
    Err(RotateError::Retired)
}

/// What a reader made of one answer of a browse operation.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, PartialEq)]
pub enum Reply<T> {
    /// The answer holds what was asked for (possibly an empty list).
    Data(T),
    /// Spotify says there is nothing under that id (`NotFound`, `GenericError`).
    Missing,
    /// The answer has an unexpected shape.
    Unreadable,
}

/// Like [rotate], for the browse operations. Their readers never blame the hash: a
/// `Reply::Unreadable` answer moves on to the next candidate and marks nothing, and only an
/// HTTP 412 marks a hash bad. An HTTP 400 marks nothing and makes no suspect that [witness]
/// can later condemn.
#[cfg_attr(not(test), allow(dead_code))]
pub fn rotate_reply<T>(
    store: &HashStore,
    op: Operation,
    mut send: impl FnMut(&str) -> Result<Outcome, InternalError>,
    mut read: impl FnMut(&serde_json::Value) -> Reply<T>,
) -> Result<Reply<T>, RotateError> {
    if store.is_retired(op) {
        return Err(RotateError::Retired);
    }
    let mut rejected: Vec<Suspect> = Vec::new();
    let mut unreadable = false;
    for hash in store.candidates(op) {
        if store.is_bad(op, &hash) {
            continue;
        }
        let answered = store.answered(op, &hash);
        match send(&hash) {
            Ok(Outcome::Answer(answer) | Outcome::Partial(answer)) => match read(&answer) {
                Reply::Data(value) => {
                    store.mark_working(op, &hash);
                    return Ok(Reply::Data(value));
                }
                Reply::Missing => return Ok(Reply::Missing),
                Reply::Unreadable => unreadable = true,
            },
            Ok(Outcome::NoResult) => unreadable = true,
            Ok(Outcome::BadHash) => retire(store, op, &hash),
            Ok(Outcome::BadRequest) => rejected.push(Suspect { hash, answered }),
            Err(err) => return Err(RotateError::Failed(err)),
        }
    }
    if unreadable {
        warn!("{}: no answer could be read, no hash marked", op.name());
        return Ok(Reply::Unreadable);
    }
    if !rejected.is_empty() {
        warn!(
            "{}: request rejected (http 400) with {} hashes, none marked",
            op.name(),
            rejected.len()
        );
        return Err(RotateError::Rejected(rejected));
    }
    warn!("{}: every known hash is retired", op.name());
    Err(RotateError::Retired)
}

/// The first characters of a hash, for the log.
fn short(hash: &str) -> &str {
    hash.get(..8).unwrap_or(hash)
}

fn log_marked(op: Operation, hash: &str) {
    warn!(
        "{}: hash {} was not accepted, marked bad for this session",
        op.name(),
        short(hash)
    );
}

/// Mark `hash` bad for the rest of the session and log it.
fn retire(store: &HashStore, op: Operation, hash: &str) {
    log_marked(op, hash);
    store.mark_bad(op, hash);
}

/// Another operation answered `request` (a number that stands for the request's variables),
/// which every suspect of `op` refused with an HTTP 400. A suspect is marked bad once this
/// happened for [WITNESSES] distinct requests; one that answered since its 400 is left alone.
pub fn witness(store: &HashStore, op: Operation, suspects: &[Suspect], request: u64) {
    for suspect in suspects {
        if store.witness_suspect(op, suspect, request) {
            log_marked(op, &suspect.hash);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn h(n: u8) -> String {
        n.to_string().repeat(64)[..64].to_string()
    }

    #[allow(clippy::type_complexity)]
    fn store<'a>(
        overrides: impl IntoIterator<Item = (Operation, Vec<String>)>,
        saved: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (HashStore, Arc<Mutex<Vec<(String, String)>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let persist: Persist = Arc::new(move |op, hash| {
            sink.lock().push((op.to_string(), hash.to_string()));
        });
        let saved = saved
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        (
            HashStore::new(overrides.into_iter().collect(), &saved, persist),
            log,
        )
    }

    #[test]
    fn order_is_last_working_then_overrides_then_builtin() {
        let b = Operation::Desktop.builtin();
        let (s, _) = store(
            [(Operation::Desktop, vec![h(1), h(2)])],
            [("searchDesktop", b[1])],
        );
        let c = s.candidates(Operation::Desktop);
        assert_eq!(c[0], b[1]);
        assert_eq!(&c[1..3], &[h(1), h(2)]);
        assert_eq!(c.len(), 2 + b.len());
    }

    #[test]
    fn duplicate_hashes_are_one_candidate() {
        let b = Operation::Tracks.builtin();
        let (s, _) = store(
            [(Operation::Tracks, vec![h(1), h(1), b[0].to_string()])],
            [],
        );
        assert_eq!(
            s.candidates(Operation::Tracks),
            vec![h(1), b[0].to_string()]
        );
    }

    #[test]
    fn a_saved_hash_in_no_list_is_ignored() {
        let (s, _) = store([], [("searchTracks", h(9).as_str())]);
        assert_eq!(s.candidates(Operation::Tracks), Operation::Tracks.builtin());
    }

    #[test]
    fn rotation_skips_bad_hashes_and_saves_the_one_that_was_read() {
        let (s, saved) = store([], []);
        let b = Operation::Desktop.builtin();
        let mut sent = Vec::new();
        let got = rotate(
            &s,
            Operation::Desktop,
            |hash| {
                sent.push(hash.to_string());
                Ok(if sent.len() == 1 {
                    Outcome::BadHash
                } else {
                    Outcome::Answer(json!({}))
                })
            },
            |_| Some(7),
        );
        assert_eq!(got, Ok(7));
        assert_eq!(sent, vec![b[0], b[1]]);
        assert_eq!(
            *saved.lock(),
            vec![("searchDesktop".to_string(), b[1].to_string())]
        );
        // The bad hash is never sent again, and the working one goes first.
        assert_eq!(s.candidates(Operation::Desktop)[0], b[1]);
        assert!(!s.candidates(Operation::Desktop).contains(&b[0].to_string()));
    }

    #[test]
    fn an_unreadable_answer_is_a_bad_hash_and_is_not_saved() {
        let (s, saved) = store([], []);
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Tracks,
            |_| Ok(Outcome::Answer(json!({}))),
            |_| None,
        );
        assert_eq!(got, Err(RotateError::Retired));
        assert!(saved.lock().is_empty());
        assert!(s.is_retired(Operation::Tracks));
    }

    #[test]
    fn another_error_ends_the_rotation_and_marks_nothing() {
        let (s, _) = store([], []);
        let mut calls = 0;
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Desktop,
            |_| {
                calls += 1;
                Err(InternalError::RateLimited)
            },
            |_| Some(1),
        );
        assert_eq!(got, Err(RotateError::Failed(InternalError::RateLimited)));
        assert_eq!(calls, 1);
        assert_eq!(
            s.candidates(Operation::Desktop).len(),
            Operation::Desktop.builtin().len()
        );
    }

    #[test]
    fn a_refused_request_marks_nothing() {
        let (s, saved) = store([], []);
        let mut calls = 0;
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Desktop,
            |_| {
                calls += 1;
                Ok(Outcome::NoResult)
            },
            |_| Some(1),
        );
        assert_eq!((got, calls), (Err(RotateError::NoResult), 1));
        assert_eq!(
            s.candidates(Operation::Desktop).len(),
            Operation::Desktop.builtin().len()
        );
        assert!(saved.lock().is_empty() && !s.is_retired(Operation::Desktop));
    }

    #[test]
    fn a_readable_partial_answer_is_an_answer() {
        let (s, saved) = store([], []);
        let b = Operation::Desktop.builtin();
        let mut calls = 0;
        let got = rotate(
            &s,
            Operation::Desktop,
            |_| {
                calls += 1;
                Ok(Outcome::Partial(json!({})))
            },
            |_| Some(3),
        );
        assert_eq!((got, calls), (Ok(3), 1));
        assert_eq!(
            *saved.lock(),
            vec![("searchDesktop".to_string(), b[0].to_string())]
        );
    }

    #[test]
    fn an_unreadable_partial_answer_marks_nothing() {
        let (s, saved) = store([], []);
        let mut calls = 0;
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Desktop,
            |_| {
                calls += 1;
                Ok(Outcome::Partial(json!({})))
            },
            |_| None,
        );
        assert_eq!((got, calls), (Err(RotateError::NoResult), 1));
        assert_eq!(
            s.candidates(Operation::Desktop).len(),
            Operation::Desktop.builtin().len()
        );
        assert!(saved.lock().is_empty() && !s.is_retired(Operation::Desktop));
    }

    #[test]
    fn a_400_marks_the_hash_bad_once_another_hash_answers() {
        let (s, saved) = store([], []);
        let b = Operation::Desktop.builtin();
        // The first hash answered before: that does not protect it.
        s.mark_working(Operation::Desktop, b[0]);
        let mut sent = Vec::new();
        let got = rotate(
            &s,
            Operation::Desktop,
            |hash| {
                sent.push(hash.to_string());
                Ok(if sent.len() == 1 {
                    Outcome::BadRequest
                } else {
                    Outcome::Answer(json!({}))
                })
            },
            |_| Some(7),
        );
        assert_eq!(got, Ok(7));
        assert_eq!(sent, vec![b[0], b[1]]);
        assert!(s.is_bad(Operation::Desktop, b[0]));
        assert_eq!(s.candidates(Operation::Desktop)[0], b[1]);
        assert_eq!(saved.lock().len(), 2);
    }

    #[test]
    fn a_400_from_every_hash_fails_the_call_and_marks_nothing() {
        let (s, saved) = store([], []);
        let b = Operation::Desktop.builtin();
        let mut calls = 0;
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Desktop,
            |_| {
                calls += 1;
                Ok(Outcome::BadRequest)
            },
            |_| Some(1),
        );
        let all: Vec<Suspect> = b
            .iter()
            .map(|h| Suspect {
                hash: h.to_string(),
                answered: 0,
            })
            .collect();
        assert_eq!((got, calls), (Err(RotateError::Rejected(all)), b.len()));
        assert_eq!(s.candidates(Operation::Desktop).len(), b.len());
        assert!(saved.lock().is_empty() && !s.is_retired(Operation::Desktop));
    }

    #[test]
    fn a_400_is_not_marked_when_the_rotation_ends_on_another_failure() {
        let (s, _) = store([], []);
        let b = Operation::Desktop.builtin();
        let mut calls = 0;
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Desktop,
            |_| {
                calls += 1;
                Ok(match calls {
                    1 => Outcome::BadRequest,
                    2 => Outcome::BadHash,
                    _ => Outcome::NoResult,
                })
            },
            |_| Some(1),
        );
        assert_eq!((got, calls), (Err(RotateError::NoResult), 3));
        assert!(!s.is_bad(Operation::Desktop, b[0]));
        assert!(s.is_bad(Operation::Desktop, b[1]));
    }

    #[test]
    fn a_rotation_that_runs_out_on_400_and_412_reports_only_the_400_hashes() {
        let (s, _) = store([], []);
        let b = Operation::Desktop.builtin();
        let mut calls = 0;
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Desktop,
            |_| {
                calls += 1;
                Ok(if calls == 2 {
                    Outcome::BadRequest
                } else {
                    Outcome::BadHash
                })
            },
            |_| Some(1),
        );
        let Err(RotateError::Rejected(suspects)) = got else {
            panic!("expected Rejected, got {got:?}");
        };
        let hashes: Vec<&str> = suspects.iter().map(|s| s.hash.as_str()).collect();
        assert_eq!((hashes, calls), (vec![b[1]], b.len()));
        // The 412 hashes are bad, the 400 hash is still a candidate.
        assert_eq!(s.candidates(Operation::Desktop), vec![b[1].to_string()]);
    }

    fn suspect(s: &HashStore, op: Operation, hash: &str) -> Suspect {
        Suspect {
            hash: hash.to_string(),
            answered: s.answered(op, hash),
        }
    }

    #[test]
    fn a_suspect_is_marked_bad_after_two_distinct_witnessed_requests() {
        let (s, _) = store([], []);
        let op = Operation::Tracks;
        let b = op.builtin()[0];
        let first = [suspect(&s, op, b)];
        witness(&s, op, &first, 1);
        // The same request again is not a second witness.
        witness(&s, op, &first, 1);
        assert!(!s.is_bad(op, b));
        witness(&s, op, &[suspect(&s, op, b)], 2);
        assert!(s.is_bad(op, b) && s.is_retired(op));
    }

    #[test]
    fn a_suspect_that_is_already_bad_is_not_counted_or_marked_again() {
        let (s, _) = store([], []);
        let op = Operation::Tracks;
        let b = op.builtin()[0];
        let before = suspect(&s, op, b);
        s.mark_bad(op, b);
        assert!(!s.witness_suspect(op, &before, 1));
        assert!(!s.witness_suspect(op, &before, 2));
        // Nothing was counted: after an answer the hash needs two witnesses again.
        s.mark_working(op, b);
        assert!(!s.witness_suspect(op, &suspect(&s, op, b), 3));
        assert!(!s.is_bad(op, b));
    }

    #[test]
    fn a_suspect_that_answered_since_its_400_is_not_marked() {
        let (s, _) = store([], []);
        let op = Operation::Tracks;
        let b = op.builtin()[0];
        let before = [suspect(&s, op, b)];
        witness(&s, op, &before, 1);
        // Another thread gets an answer from the hash: the suspicion is gone, and the
        // suspect taken before that answer no longer counts.
        s.mark_working(op, b);
        witness(&s, op, &before, 2);
        assert!(!s.is_bad(op, b));
        // A new 400 starts over: one more witness is not enough.
        witness(&s, op, &[suspect(&s, op, b)], 3);
        assert!(!s.is_bad(op, b));
    }

    #[test]
    fn a_400_hash_that_answers_on_another_thread_is_not_marked_when_the_next_hash_answers() {
        let (s, _) = store([], []);
        let b = Operation::Desktop.builtin();
        let mut calls = 0;
        let got = rotate(
            &s,
            Operation::Desktop,
            |hash| {
                calls += 1;
                if calls == 1 {
                    return Ok(Outcome::BadRequest);
                }
                assert_eq!(hash, b[1]);
                // Stands for another thread's answer from the first hash, arriving while
                // this request is on its way.
                s.mark_working(Operation::Desktop, b[0]);
                Ok(Outcome::Answer(json!({})))
            },
            |_| Some(7),
        );
        assert_eq!(got, Ok(7));
        assert!(!s.is_bad(Operation::Desktop, b[0]));
    }

    #[test]
    fn an_answer_outranks_an_earlier_bad_mark() {
        let (s, _) = store([], []);
        let b = Operation::Tracks.builtin()[0];
        s.mark_bad(Operation::Tracks, b);
        assert!(s.is_retired(Operation::Tracks));
        s.mark_working(Operation::Tracks, b);
        assert_eq!(s.candidates(Operation::Tracks), vec![b.to_string()]);
    }

    #[test]
    fn a_hash_marked_bad_during_the_rotation_is_not_sent() {
        let (s, _) = store([], []);
        let b = Operation::Desktop.builtin();
        let mut sent = Vec::new();
        let got = rotate(
            &s,
            Operation::Desktop,
            |hash| {
                sent.push(hash.to_string());
                if sent.len() == 1 {
                    // As another thread would, while this rotation is under way.
                    s.mark_bad(Operation::Desktop, b[1]);
                    Ok(Outcome::BadHash)
                } else {
                    Ok(Outcome::Answer(json!({})))
                }
            },
            |_| Some(7),
        );
        assert_eq!(got, Ok(7));
        assert_eq!(sent, vec![b[0], b[2]]);
    }

    #[test]
    fn a_retired_operation_sends_nothing() {
        let (s, _) = store([], []);
        let _: Result<u8, _> = rotate(&s, Operation::Albums, |_| Ok(Outcome::BadHash), |_| Some(1));
        let mut calls = 0;
        let got: Result<u8, _> = rotate(
            &s,
            Operation::Albums,
            |_| {
                calls += 1;
                Ok(Outcome::BadHash)
            },
            |_| Some(1),
        );
        assert_eq!((got, calls), (Err(RotateError::Retired), 0));
    }

    #[test]
    fn working_hash_is_persisted_once() {
        let (s, saved) = store([], []);
        let b = Operation::Tracks.builtin()[0];
        s.mark_working(Operation::Tracks, b);
        s.mark_working(Operation::Tracks, b);
        assert_eq!(saved.lock().len(), 1);
    }

    #[test]
    fn override_file_rules() {
        let good = h(1);
        let text = format!(
            r#"{{"searchDesktop":["{good}","XYZ","{}"],"deleteAll":["{good}"],"searchTracks":"no"}}"#,
            good.to_uppercase()
        );
        let (o, warnings) = parse_overrides(&text);
        assert_eq!(o.get(&Operation::Desktop), Some(&vec![good.clone()]));
        assert!(!o.contains_key(&Operation::Tracks));
        assert_eq!(o.len(), 1);
        assert!(warnings.iter().any(|w| w.contains("deleteAll")));
        assert!(warnings.iter().all(|w| !w.contains("XYZ")));

        let many: Vec<String> = (0..12).map(|n| format!("\"{n:064x}\"")).collect();
        let (o, warnings) = parse_overrides(&format!(r#"{{"searchAlbums":[{}]}}"#, many.join(",")));
        assert_eq!(o[&Operation::Albums].len(), MAX_OVERRIDES);
        assert!(!warnings.is_empty());

        let (o, warnings) = parse_overrides("{ not json");
        assert!(o.is_empty());
        assert_eq!(warnings.len(), 1);
        let (o, _) = parse_overrides("[]");
        assert!(o.is_empty());
    }

    #[test]
    fn a_missing_override_file_is_silent_and_empty() {
        assert!(load_overrides(Path::new("/nonexistent/pathfinder_hashes.json")).is_empty());
    }

    const NEW_OPS: [Operation; 3] = [
        Operation::ArtistRelated,
        Operation::BrowseAll,
        Operation::BrowsePage,
    ];

    #[test]
    fn names_round_trip_for_all_nine() {
        assert_eq!(Operation::ALL.len(), 9);
        for op in Operation::ALL {
            assert_eq!(Operation::from_name(op.name()), Some(op));
        }
        assert_eq!(Operation::ArtistRelated.name(), "queryArtistRelated");
        assert_eq!(Operation::BrowseAll.name(), "browseAll");
        assert_eq!(Operation::BrowsePage.name(), "browsePage");
    }

    #[test]
    fn roots_of_every_operation() {
        assert_eq!(Operation::ArtistRelated.root(), "/data/artistUnion");
        assert_eq!(Operation::BrowseAll.root(), "/data/browseStart");
        assert_eq!(Operation::BrowsePage.root(), "/data/browse");
        for op in Operation::ALL
            .into_iter()
            .filter(|op| !NEW_OPS.contains(op))
        {
            assert_eq!(op.root(), "/data/searchV2");
        }
    }

    #[test]
    fn new_operations_have_their_builtin_hash_with_a_search_only_saved_map() {
        let (s, _) = store(
            [],
            [
                ("searchDesktop", Operation::Desktop.builtin()[0]),
                ("searchTracks", Operation::Tracks.builtin()[0]),
            ],
        );
        assert_eq!(
            s.candidates(Operation::ArtistRelated),
            vec!["3d031d6cb22a2aa7c8d203d49b49df731f58b1e2799cc38d9876d58771aa66f3"]
        );
        assert_eq!(
            s.candidates(Operation::BrowseAll),
            vec!["dbd8b55e09a58afc52eab438bc228ba28fd72ac2f2148c6c26354980e4579001"]
        );
        assert_eq!(
            s.candidates(Operation::BrowsePage),
            vec!["f5c4e6d668f5716464a231c1cc8b22c1cbf6ad68b09929fd7de813a30581298b"]
        );
    }

    #[test]
    fn marking_search_bad_leaves_browse_and_the_reverse() {
        let (s, _) = store([], []);
        let search = Operation::Tracks.builtin()[0];
        s.mark_bad(Operation::Tracks, search);
        for op in NEW_OPS {
            assert_eq!(s.candidates(op).len(), 1);
        }
        let hash = Operation::BrowseAll.builtin()[0];
        s.mark_bad(Operation::BrowseAll, hash);
        assert!(s.is_retired(Operation::BrowseAll));
        assert!(!s.is_bad(Operation::Tracks, hash));
        assert!(!s.is_retired(Operation::Albums));
        assert!(!s.is_retired(Operation::ArtistRelated));
    }

    #[test]
    fn the_override_file_accepts_the_three_new_keys() {
        let text = format!(
            r#"{{"queryArtistRelated":["{}"],"browseAll":["{}"],"browsePage":["{}"]}}"#,
            h(1),
            h(2),
            h(3)
        );
        let (o, warnings) = parse_overrides(&text);
        assert!(warnings.is_empty());
        assert_eq!(o[&Operation::ArtistRelated], vec![h(1)]);
        assert_eq!(o[&Operation::BrowseAll], vec![h(2)]);
        assert_eq!(o[&Operation::BrowsePage], vec![h(3)]);
    }

    /// A store with two candidates for `BrowseAll`: `h(1)` then the built-in one.
    #[allow(clippy::type_complexity)]
    fn two_candidates() -> (HashStore, Arc<Mutex<Vec<(String, String)>>>, [String; 2]) {
        let (s, saved) = store([(Operation::BrowseAll, vec![h(1)])], []);
        let c = s.candidates(Operation::BrowseAll);
        assert_eq!(c.len(), 2);
        let pair = [c[0].clone(), c[1].clone()];
        (s, saved, pair)
    }

    /// Run `rotate_reply` over scripted sends and reads; returns the result and send count.
    fn run_reply(
        s: &HashStore,
        sends: Vec<Result<Outcome, InternalError>>,
        reads: Vec<Reply<u8>>,
    ) -> (Result<Reply<u8>, RotateError>, usize) {
        let mut sends = sends.into_iter();
        let mut reads = reads.into_iter();
        let mut count = 0;
        let got = rotate_reply(
            s,
            Operation::BrowseAll,
            |_| {
                count += 1;
                sends.next().expect("more sends than scripted")
            },
            |_| reads.next().expect("more reads than scripted"),
        );
        (got, count)
    }

    #[test]
    fn reply_data_marks_working_and_returns() {
        for outcome in [Outcome::Answer(json!({})), Outcome::Partial(json!({}))] {
            let (s, saved, c) = two_candidates();
            let (got, n) = run_reply(&s, vec![Ok(outcome)], vec![Reply::Data(5)]);
            assert!(matches!(got, Ok(Reply::Data(5))));
            assert_eq!(n, 1);
            assert_eq!(*saved.lock(), vec![("browseAll".to_string(), c[0].clone())]);
        }
    }

    #[test]
    fn reply_missing_ends_without_marking() {
        let (s, saved, _) = two_candidates();
        let (got, n) = run_reply(
            &s,
            vec![Ok(Outcome::Answer(json!({})))],
            vec![Reply::Missing],
        );
        assert!(matches!(got, Ok(Reply::Missing)));
        assert_eq!(n, 1);
        assert!(saved.lock().is_empty());
        assert_eq!(s.candidates(Operation::BrowseAll).len(), 2);
    }

    #[test]
    fn reply_unreadable_then_data_marks_only_the_second_working() {
        let (s, saved, c) = two_candidates();
        let (got, n) = run_reply(
            &s,
            vec![
                Ok(Outcome::Answer(json!({}))),
                Ok(Outcome::Answer(json!({}))),
            ],
            vec![Reply::Unreadable, Reply::Data(9)],
        );
        assert!(matches!(got, Ok(Reply::Data(9))));
        assert_eq!(n, 2);
        assert!(!s.is_bad(Operation::BrowseAll, &c[0]));
        assert_eq!(*saved.lock(), vec![("browseAll".to_string(), c[1].clone())]);
    }

    #[test]
    fn reply_unreadable_on_both_marks_nothing() {
        let (s, saved, c) = two_candidates();
        let (got, n) = run_reply(
            &s,
            vec![Ok(Outcome::Answer(json!({}))), Ok(Outcome::NoResult)],
            vec![Reply::Unreadable],
        );
        assert!(matches!(got, Ok(Reply::Unreadable)));
        assert_eq!(n, 2);
        assert!(!s.is_bad(Operation::BrowseAll, &c[0]));
        assert!(!s.is_bad(Operation::BrowseAll, &c[1]));
        assert!(saved.lock().is_empty());
    }

    #[test]
    fn reply_400_then_data_marks_nothing_bad() {
        let (s, saved, c) = two_candidates();
        let (got, n) = run_reply(
            &s,
            vec![Ok(Outcome::BadRequest), Ok(Outcome::Answer(json!({})))],
            vec![Reply::Data(1)],
        );
        assert!(matches!(got, Ok(Reply::Data(1))));
        assert_eq!(n, 2);
        assert!(!s.is_bad(Operation::BrowseAll, &c[0]));
        assert_eq!(saved.lock().len(), 1);
    }

    #[test]
    fn reply_412_then_data_marks_the_first_bad() {
        let (s, _, c) = two_candidates();
        let (got, _) = run_reply(
            &s,
            vec![Ok(Outcome::BadHash), Ok(Outcome::Answer(json!({})))],
            vec![Reply::Data(1)],
        );
        assert!(matches!(got, Ok(Reply::Data(1))));
        assert!(s.is_bad(Operation::BrowseAll, &c[0]));
        assert!(!s.is_bad(Operation::BrowseAll, &c[1]));
    }

    #[test]
    fn reply_transient_ends_after_one_send() {
        let (s, _, _) = two_candidates();
        let (got, n) = run_reply(&s, vec![Err(InternalError::Transient("x".into()))], vec![]);
        assert!(matches!(
            got,
            Err(RotateError::Failed(InternalError::Transient(_)))
        ));
        assert_eq!(n, 1);
    }

    #[test]
    fn reply_all_400_is_rejected_and_all_412_is_retired() {
        let (s, _, c) = two_candidates();
        let (got, n) = run_reply(
            &s,
            vec![Ok(Outcome::BadRequest), Ok(Outcome::BadRequest)],
            vec![],
        );
        let Err(RotateError::Rejected(suspects)) = got else {
            panic!("expected Rejected")
        };
        assert_eq!(n, 2);
        assert_eq!(
            suspects.iter().map(|x| x.hash.clone()).collect::<Vec<_>>(),
            c.to_vec()
        );
        assert!(!s.is_bad(Operation::BrowseAll, &c[0]));

        let (got, _) = run_reply(&s, vec![Ok(Outcome::BadHash), Ok(Outcome::BadHash)], vec![]);
        assert!(matches!(got, Err(RotateError::Retired)));
        // Retired up front: nothing is sent.
        let (got, n) = run_reply(&s, vec![], vec![]);
        assert!(matches!(got, Err(RotateError::Retired)));
        assert_eq!(n, 0);
    }
}
