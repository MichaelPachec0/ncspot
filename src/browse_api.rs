//! Related artists, the Browse category list and Browse category pages from Spotify's
//! internal API: one Pathfinder call each, and the rules that decide when the Web API answers
//! instead, when the call failed, and when the internal path is given up for the session.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::internal_api::browse::{
    Page, Shelf, merge_pages, read_categories, read_page, read_related, valid_id,
};
use crate::internal_api::error::InternalError;
use crate::internal_api::hashes::{HashStore, Operation, Reply, RotateError, rotate_reply};
use crate::internal_api::pathfinder::{
    self, Outcome, browse_all_variables, browse_page_variables, related_variables,
};
use crate::internal_api::{Area, STRIKES_TO_GIVE_UP};
use crate::model::artist::Artist;
use crate::model::category::Category;
use crate::model::playlist::Playlist;
use crate::spotify_api::WebApi;
use crate::ui::pagination::ApiResult;

/// What the call logic needs from the outside, so tests can stand in for the session.
/// `WebApi` implements it with the real calls.
pub(crate) trait BrowseBackend {
    /// Whether `area` is on and not latched right now.
    fn usable(&self, area: Area) -> bool;
    /// Whether related artists were given up for the session.
    fn related_retired(&self) -> bool;
    fn hashes(&self) -> &HashStore;
    /// One request, sent once, not counted (run_internal_once_uncounted + pathfinder::query).
    fn send(
        &self,
        area: Area,
        op: Operation,
        hash: &str,
        variables: &Value,
    ) -> Result<Outcome, InternalError>;
    fn strike(&self, op: Operation, key: u64) -> usize;
    fn clear_strikes(&self, op: Operation);
    fn latch(&self, area: Area, err: &InternalError);
    fn give_up_related(&self);
    fn count_ok(&self, area: Area);
    fn count_fallback(&self, area: Area);
}

impl BrowseBackend for WebApi {
    fn usable(&self, area: Area) -> bool {
        self.internal_usable(area)
    }

    fn related_retired(&self) -> bool {
        Self::related_retired(self)
    }

    fn hashes(&self) -> &HashStore {
        self.search_hashes()
    }

    fn send(
        &self,
        area: Area,
        op: Operation,
        hash: &str,
        variables: &Value,
    ) -> Result<Outcome, InternalError> {
        self.run_internal_once_uncounted(area, |session| {
            pathfinder::query(
                session,
                op.name(),
                op.root(),
                hash.to_string(),
                variables.clone(),
            )
        })
    }

    fn strike(&self, op: Operation, key: u64) -> usize {
        Self::strike(self, op, key)
    }

    fn clear_strikes(&self, op: Operation) {
        Self::clear_strikes(self, op);
    }

    fn latch(&self, area: Area, err: &InternalError) {
        self.latch_area(area, err);
    }

    fn give_up_related(&self) {
        Self::give_up_related(self);
    }

    fn count_ok(&self, area: Area) {
        self.count_internal_ok(area);
    }

    fn count_fallback(&self, area: Area) {
        Self::count_fallback(self, area);
    }
}

/// The result of one internal call.
pub(crate) enum Internal<T> {
    /// The internal API answered with data.
    Data(T),
    /// The Web API is to answer instead.
    UseWeb,
    /// The call failed (no session, rate limited, transient); the Web API is not asked.
    Failed,
}

/// The side effects of one first-page answer.
enum Effect {
    None,
    Ok,
    Fallback,
    FallbackStrike,
    FallbackGiveUp,
}

/// The categories of the Browse tab: from the internal API, or the Web API's pages.
pub enum Categories {
    Internal(Vec<Category>),
    Web(ApiResult<Category>),
}

/// The content of one category: internal shelves, or the Web API's playlist pages.
pub enum CategoryContent {
    Shelves(Vec<Shelf>),
    Web(ApiResult<Playlist>),
}

/// The strike key of a failed request. Distinct requests count once each: the key is the hash
/// of the variables' text. `BrowseAll` always sends the same variables, so each of its failed
/// loads is a strike of its own: the key is a fresh number every time.
fn strike_key(op: Operation, variables: &Value) -> u64 {
    static NEXT_LOAD: AtomicU64 = AtomicU64::new(0);
    if op == Operation::BrowseAll {
        return NEXT_LOAD.fetch_add(1, Ordering::Relaxed);
    }
    let mut hasher = DefaultHasher::new();
    variables.to_string().hash(&mut hasher);
    hasher.finish()
}

/// Give `op` up for the session: related artists are retired (never a latch of
/// `Area::Metadata`); the browse operations latch `Area::Browse`.
fn give_up(b: &impl BrowseBackend, op: Operation) {
    if op == Operation::ArtistRelated {
        b.give_up_related();
    } else {
        b.latch(
            Area::Browse,
            &InternalError::ProtocolChanged("browse hashes retired".into()),
        );
    }
}

/// One internal call by the table "When the Web API is used". `area` is `Area::Metadata` for
/// `ArtistRelated` and `Area::Browse` otherwise. `first`: false for a category's second page
/// (no counters, no strikes, no give-up).
pub(crate) fn internal_call<T>(
    b: &impl BrowseBackend,
    area: Area,
    op: Operation,
    variables: &Value,
    first: bool,
    read: impl Fn(&Value) -> Reply<T>,
) -> Internal<T> {
    if !b.usable(area) || (op == Operation::ArtistRelated && b.related_retired()) {
        return Internal::UseWeb;
    }
    let result = rotate_reply(
        b.hashes(),
        op,
        |hash| b.send(area, op, hash, variables),
        |answer| read(answer),
    );
    let (internal, effect) = match result {
        Ok(Reply::Data(value)) => (Internal::Data(value), Effect::Ok),
        Ok(Reply::Missing) => (Internal::UseWeb, Effect::Fallback),
        // `rotate_reply` never returns `NoResult` (it reads a refusal as unreadable).
        Ok(Reply::Unreadable) | Err(RotateError::NoResult) => {
            (Internal::UseWeb, Effect::FallbackStrike)
        }
        Err(RotateError::Retired) => (Internal::UseWeb, Effect::FallbackGiveUp),
        Err(RotateError::Rejected(_)) => (Internal::UseWeb, Effect::FallbackStrike),
        Err(RotateError::Failed(InternalError::ProtocolChanged(_))) => {
            // Switched off by another call meanwhile (M6): that call reported it.
            if b.usable(area) {
                (Internal::UseWeb, Effect::FallbackGiveUp)
            } else {
                (Internal::UseWeb, Effect::None)
            }
        }
        // Denied: the Web API answers this once, as search and radio do; no strike.
        Err(RotateError::Failed(InternalError::Denied)) => (Internal::UseWeb, Effect::Fallback),
        Err(RotateError::Failed(InternalError::NotFound)) => {
            (Internal::UseWeb, Effect::FallbackStrike)
        }
        Err(RotateError::Failed(
            InternalError::NoSession | InternalError::RateLimited | InternalError::Transient(_),
        )) => (Internal::Failed, Effect::None),
    };
    if first {
        match effect {
            Effect::None => {}
            Effect::Ok => {
                b.clear_strikes(op);
                b.count_ok(area);
            }
            Effect::Fallback => b.count_fallback(area),
            Effect::FallbackStrike => {
                b.count_fallback(area);
                if b.strike(op, strike_key(op, variables)) >= STRIKES_TO_GIVE_UP {
                    give_up(b, op);
                }
            }
            Effect::FallbackGiveUp => {
                b.count_fallback(area);
                give_up(b, op);
            }
        }
    }
    internal
}

/// The related artists of `artist_id` from the internal API.
pub(crate) fn related_with(b: &impl BrowseBackend, artist_id: &str) -> Internal<Vec<Artist>> {
    if !valid_id(artist_id) {
        return Internal::UseWeb;
    }
    internal_call(
        b,
        Area::Metadata,
        Operation::ArtistRelated,
        &related_variables(artist_id),
        true,
        read_related,
    )
}

/// The Browse category list from the internal API.
pub(crate) fn categories_with(b: &impl BrowseBackend) -> Internal<Vec<Category>> {
    internal_call(
        b,
        Area::Browse,
        Operation::BrowseAll,
        &browse_all_variables(),
        true,
        read_categories,
    )
}

/// The shelves of the category page `page_id`: the first page, and the second one when the
/// first names it and `open()` is still true. A second page that is not data is dropped and
/// the first page is kept (M1); a third page is never asked.
/// None: `open()` was false before the second page.
pub(crate) fn category_with(
    b: &impl BrowseBackend,
    page_id: &str,
    open: &dyn Fn() -> bool,
) -> Option<Internal<Vec<Shelf>>> {
    if !valid_id(page_id) {
        return Some(Internal::UseWeb);
    }
    let first: Page = match internal_call(
        b,
        Area::Browse,
        Operation::BrowsePage,
        &browse_page_variables(page_id, 0),
        true,
        |answer| read_page(answer, 0),
    ) {
        Internal::Data(page) => page,
        Internal::UseWeb => return Some(Internal::UseWeb),
        Internal::Failed => return Some(Internal::Failed),
    };
    let next = first.next_offset;
    let mut pages = vec![first];
    if let Some(offset) = next {
        if !open() {
            return None;
        }
        if let Internal::Data(second) = internal_call(
            b,
            Area::Browse,
            Operation::BrowsePage,
            &browse_page_variables(page_id, offset),
            false,
            |answer| read_page(answer, offset),
        ) {
            pages.push(second);
        }
    }
    Some(Internal::Data(merge_pages(pages)))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use parking_lot::Mutex;
    use serde_json::json;

    use super::*;
    use crate::internal_api::hashes::Overrides;

    type Script = dyn Fn(Operation, &str, &Value) -> Result<Outcome, InternalError> + Send + Sync;

    struct Fake {
        store: HashStore,
        script: Box<Script>,
        /// Areas switched off or latched.
        off: Mutex<HashSet<Area>>,
        /// An area that a send switches off before it answers (another call latched it).
        off_on_send: Option<Area>,
        retired: Mutex<bool>,
        give_ups: Mutex<usize>,
        strikes: Mutex<HashMap<Operation, HashSet<u64>>>,
        strike_calls: Mutex<usize>,
        clears: Mutex<Vec<Operation>>,
        sends: Mutex<Vec<(Area, Operation, String, Value)>>,
        latched: Mutex<Vec<(Area, InternalError)>>,
        oks: Mutex<Vec<Area>>,
        fallbacks: Mutex<Vec<Area>>,
    }

    impl Fake {
        fn new(
            script: impl Fn(Operation, &str, &Value) -> Result<Outcome, InternalError>
            + Send
            + Sync
            + 'static,
        ) -> Self {
            Self {
                store: HashStore::default(),
                script: Box::new(script),
                off: Mutex::new(HashSet::new()),
                off_on_send: None,
                retired: Mutex::new(false),
                give_ups: Mutex::new(0),
                strikes: Mutex::new(HashMap::new()),
                strike_calls: Mutex::new(0),
                clears: Mutex::new(Vec::new()),
                sends: Mutex::new(Vec::new()),
                latched: Mutex::new(Vec::new()),
                oks: Mutex::new(Vec::new()),
                fallbacks: Mutex::new(Vec::new()),
            }
        }

        /// Every operation gets the override hash [OVERRIDE] before its built-in one.
        fn with_two_candidates(mut self) -> Self {
            let overrides: Overrides = Operation::ALL
                .into_iter()
                .map(|op| (op, vec![OVERRIDE.to_string()]))
                .collect();
            self.store = HashStore::new(overrides, &HashMap::new(), Arc::new(|_, _| {}));
            self
        }

        fn sends(&self) -> usize {
            self.sends.lock().len()
        }

        fn counts(&self) -> (usize, usize) {
            (self.oks.lock().len(), self.fallbacks.lock().len())
        }

        fn given_up(&self, op: Operation) -> bool {
            if op == Operation::ArtistRelated {
                *self.retired.lock()
            } else {
                self.latched
                    .lock()
                    .iter()
                    .any(|(area, _)| *area == Area::Browse)
            }
        }
    }

    impl BrowseBackend for Fake {
        fn usable(&self, area: Area) -> bool {
            !self.off.lock().contains(&area)
        }

        fn related_retired(&self) -> bool {
            *self.retired.lock()
        }

        fn hashes(&self) -> &HashStore {
            &self.store
        }

        fn send(
            &self,
            area: Area,
            op: Operation,
            hash: &str,
            variables: &Value,
        ) -> Result<Outcome, InternalError> {
            self.sends
                .lock()
                .push((area, op, hash.to_string(), variables.clone()));
            if let Some(off) = self.off_on_send {
                self.off.lock().insert(off);
            }
            (self.script)(op, hash, variables)
        }

        fn strike(&self, op: Operation, key: u64) -> usize {
            *self.strike_calls.lock() += 1;
            let mut strikes = self.strikes.lock();
            let keys = strikes.entry(op).or_default();
            keys.insert(key);
            keys.len()
        }

        fn clear_strikes(&self, op: Operation) {
            self.clears.lock().push(op);
            self.strikes.lock().remove(&op);
        }

        fn latch(&self, area: Area, err: &InternalError) {
            self.latched.lock().push((area, err.clone()));
            self.off.lock().insert(area);
        }

        fn give_up_related(&self) {
            *self.give_ups.lock() += 1;
            *self.retired.lock() = true;
        }

        fn count_ok(&self, area: Area) {
            self.oks.lock().push(area);
        }

        fn count_fallback(&self, area: Area) {
            self.fallbacks.lock().push(area);
        }
    }

    const OPS: [Operation; 3] = [
        Operation::ArtistRelated,
        Operation::BrowseAll,
        Operation::BrowsePage,
    ];

    const OVERRIDE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn id(tag: char) -> String {
        tag.to_string().repeat(22)
    }

    fn area_of(op: Operation) -> Area {
        if op == Operation::ArtistRelated {
            Area::Metadata
        } else {
            Area::Browse
        }
    }

    fn related_answer() -> Value {
        let a = id('a');
        json!({
            "__typename": "Artist",
            "relatedContent": {"relatedArtists": {"items": [
                {"uri": format!("spotify:artist:{a}"), "profile": {"name": "Artist 1"}}
            ]}}
        })
    }

    fn categories_answer() -> Value {
        let c = id('c');
        json!({
            "__typename": "BrowseSectionContainer",
            "sections": {"items": [{
                "data": {"__typename": "BrowseGridSectionData"},
                "sectionItems": {"items": [{
                    "uri": format!("spotify:page:{c}"),
                    "content": {"data": {"data": {"cardRepresentation": {
                        "title": {"transformedLabel": "Category 1"}
                    }}}}
                }]}
            }]}
        })
    }

    /// A category page with one shelf holding the playlist `playlist`.
    fn page_answer(shelf: &str, playlist: &str, next: Option<u64>) -> Value {
        let mut answer = json!({
            "__typename": "BrowseSectionContainer",
            "sections": {"items": [{
                "data": {"__typename": "BrowseGridSectionData", "title": {"transformedLabel": shelf}},
                "sectionItems": {"items": [{
                    "uri": format!("spotify:playlist:{playlist}"),
                    "content": {"data": {
                        "__typename": "Playlist",
                        "uri": format!("spotify:playlist:{playlist}"),
                        "name": "Playlist 1"
                    }}
                }]}
            }]}
        });
        if let Some(next) = next {
            answer["sections"]["pagingInfo"] = json!({"nextOffset": next});
        }
        answer
    }

    fn data_answer(op: Operation) -> Outcome {
        Outcome::Answer(match op {
            Operation::ArtistRelated => related_answer(),
            Operation::BrowseAll => categories_answer(),
            _ => page_answer("Shelf A", &id('p'), None),
        })
    }

    fn missing() -> Outcome {
        Outcome::Answer(json!({"__typename": "NotFound"}))
    }

    fn unreadable() -> Outcome {
        Outcome::Answer(json!({"__typename": "Something else"}))
    }

    fn rows<T>(reply: Reply<T>, len: impl Fn(&T) -> usize) -> Reply<usize> {
        match reply {
            Reply::Data(value) => Reply::Data(len(&value)),
            Reply::Missing => Reply::Missing,
            Reply::Unreadable => Reply::Unreadable,
        }
    }

    /// One `internal_call` of `op` with the request named `key`; data is the row count.
    fn call(b: &Fake, op: Operation, key: &str, first: bool) -> Internal<usize> {
        internal_call(
            b,
            area_of(op),
            op,
            &json!({ "key": key }),
            first,
            |v| match op {
                Operation::ArtistRelated => rows(read_related(v), Vec::len),
                Operation::BrowseAll => rows(read_categories(v), Vec::len),
                _ => rows(read_page(v, 0), |page| page.shelves.len()),
            },
        )
    }

    fn is_web<T>(result: &Internal<T>) -> bool {
        matches!(result, Internal::UseWeb)
    }

    /// No counter, strike, clear, latch or give-up ran.
    fn no_side_effects(b: &Fake) {
        assert_eq!(b.counts(), (0, 0));
        assert_eq!(*b.strike_calls.lock(), 0);
        assert!(b.clears.lock().is_empty());
        assert!(b.latched.lock().is_empty());
        assert_eq!(*b.give_ups.lock(), 0);
    }

    fn browse_give_up() -> (Area, InternalError) {
        (
            Area::Browse,
            InternalError::ProtocolChanged("browse hashes retired".into()),
        )
    }

    /// Asserts `op` was given up in its own way: related never latches.
    fn assert_given_up(b: &Fake, op: Operation) {
        if op == Operation::ArtistRelated {
            assert_eq!(*b.give_ups.lock(), 1);
            assert!(b.latched.lock().is_empty());
        } else {
            assert_eq!(*b.give_ups.lock(), 0);
            assert_eq!(*b.latched.lock(), vec![browse_give_up()]);
        }
    }

    #[test]
    fn area_off_uses_the_web_without_a_send() {
        for op in OPS {
            let b = Fake::new(move |op, _, _| Ok(data_answer(op)));
            b.off.lock().insert(area_of(op));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(b.sends(), 0);
            no_side_effects(&b);
        }
    }

    #[test]
    fn related_retired_uses_the_web_without_a_send() {
        let b = Fake::new(|op, _, _| Ok(data_answer(op)));
        *b.retired.lock() = true;
        assert!(is_web(&call(&b, Operation::ArtistRelated, "k", true)));
        assert_eq!(b.sends(), 0);
        assert_eq!(b.counts(), (0, 0));
        // Browse is not affected by related being given up.
        assert!(matches!(
            call(&b, Operation::BrowseAll, "k", true),
            Internal::Data(1)
        ));
    }

    #[test]
    fn data_counts_ok_and_clears_strikes() {
        for op in OPS {
            let b = Fake::new(|op, _, _| Ok(data_answer(op)));
            assert!(matches!(call(&b, op, "k", true), Internal::Data(1)));
            assert_eq!(b.sends(), 1);
            assert_eq!(*b.oks.lock(), vec![area_of(op)]);
            assert!(b.fallbacks.lock().is_empty());
            assert_eq!(*b.clears.lock(), vec![op]);
            assert_eq!(*b.strike_calls.lock(), 0);
        }
    }

    #[test]
    fn missing_counts_a_fallback_without_a_strike() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Ok(missing()));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(*b.fallbacks.lock(), vec![area_of(op)]);
            assert!(b.oks.lock().is_empty());
            assert_eq!(*b.strike_calls.lock(), 0);
            assert!(!b.given_up(op));
        }
    }

    #[test]
    fn unreadable_counts_a_fallback_and_strikes() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Ok(unreadable()));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(*b.fallbacks.lock(), vec![area_of(op)]);
            assert_eq!(*b.strike_calls.lock(), 1);
            assert!(!b.given_up(op));
        }
    }

    #[test]
    fn retired_hashes_give_up_without_a_send() {
        for op in OPS {
            let b = Fake::new(|op, _, _| Ok(data_answer(op)));
            for hash in op.builtin() {
                b.store.mark_bad(op, hash);
            }
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(b.sends(), 0);
            assert_eq!(*b.fallbacks.lock(), vec![area_of(op)]);
            assert_given_up(&b, op);
        }
    }

    #[test]
    fn last_hash_drawing_412_gives_up() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Ok(Outcome::BadHash));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(b.sends(), 1);
            assert_given_up(&b, op);
        }
    }

    #[test]
    fn rejected_counts_a_fallback_and_strikes() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Ok(Outcome::BadRequest));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(*b.fallbacks.lock(), vec![area_of(op)]);
            assert_eq!(*b.strike_calls.lock(), 1);
            assert!(!b.given_up(op));
        }
    }

    #[test]
    fn protocol_changed_gives_up() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Err(InternalError::ProtocolChanged("x".into())));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(*b.fallbacks.lock(), vec![area_of(op)]);
            assert_given_up(&b, op);
        }
    }

    #[test]
    fn protocol_changed_after_the_area_was_switched_off_does_nothing() {
        for op in OPS {
            let mut b = Fake::new(|_, _, _| Err(InternalError::ProtocolChanged("x".into())));
            b.off_on_send = Some(area_of(op));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(b.sends(), 1);
            no_side_effects(&b);
        }
    }

    #[test]
    fn not_found_counts_a_fallback_and_strikes() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Err(InternalError::NotFound));
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(*b.fallbacks.lock(), vec![area_of(op)]);
            assert_eq!(*b.strike_calls.lock(), 1);
            assert!(!b.given_up(op));
        }
    }

    #[test]
    fn denied_uses_the_web_without_a_strike_or_give_up() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Err(InternalError::Denied));
            for key in ["1", "2", "3"] {
                assert!(is_web(&call(&b, op, key, true)));
            }
            assert_eq!(b.sends(), 3);
            assert_eq!(*b.fallbacks.lock(), vec![area_of(op); 3]);
            assert_eq!(*b.strike_calls.lock(), 0);
            assert!(!*b.retired.lock());
            assert!(b.latched.lock().is_empty());
        }
    }

    #[test]
    fn transient_rate_limited_and_no_session_fail_after_one_send() {
        for op in OPS {
            for err in [
                InternalError::Transient("t".into()),
                InternalError::RateLimited,
                InternalError::NoSession,
            ] {
                let b = Fake::new(move |_, _, _| Err(err.clone())).with_two_candidates();
                assert!(matches!(call(&b, op, "k", true), Internal::Failed));
                assert_eq!(b.sends(), 1);
                no_side_effects(&b);
            }
        }
    }

    #[test]
    fn three_distinct_failing_requests_give_up() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Ok(unreadable()));
            call(&b, op, "1", true);
            call(&b, op, "2", true);
            assert!(!b.given_up(op));
            call(&b, op, "3", true);
            assert_given_up(&b, op);
        }
    }

    #[test]
    fn the_same_failing_request_three_times_does_not_give_up() {
        for op in [Operation::ArtistRelated, Operation::BrowsePage] {
            let b = Fake::new(|_, _, _| Ok(unreadable()));
            for _ in 0..3 {
                call(&b, op, "same", true);
            }
            assert_eq!(b.sends(), 3);
            assert!(!b.given_up(op));
        }
    }

    #[test]
    fn three_unreadable_category_lists_latch_browse() {
        let b = Fake::new(|_, _, _| Ok(unreadable()));
        assert!(is_web(&categories_with(&b)));
        assert!(is_web(&categories_with(&b)));
        assert!(b.latched.lock().is_empty());
        assert!(is_web(&categories_with(&b)));
        assert_eq!(*b.latched.lock(), vec![browse_give_up()]);
    }

    #[test]
    fn a_data_answer_between_clears_the_strikes() {
        for op in OPS {
            let b = Fake::new(|op, _, vars: &Value| {
                if vars["key"] == "good" {
                    Ok(data_answer(op))
                } else {
                    Ok(unreadable())
                }
            });
            call(&b, op, "1", true);
            call(&b, op, "2", true);
            call(&b, op, "good", true);
            call(&b, op, "3", true);
            call(&b, op, "4", true);
            assert!(!b.given_up(op));
            call(&b, op, "5", true);
            assert_given_up(&b, op);
        }
    }

    #[test]
    fn after_give_up_nothing_is_sent() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Err(InternalError::ProtocolChanged("x".into())));
            call(&b, op, "1", true);
            assert_eq!(b.sends(), 1);
            assert!(is_web(&call(&b, op, "2", true)));
            assert_eq!(b.sends(), 1);
            assert_eq!(b.fallbacks.lock().len(), 1);
        }
    }

    #[test]
    fn unreadable_answers_mark_no_hash_bad() {
        for op in OPS {
            let b = Fake::new(|_, _, _| Ok(unreadable())).with_two_candidates();
            assert!(is_web(&call(&b, op, "k", true)));
            assert_eq!(b.sends(), 2);
            for hash in b.store.candidates(op) {
                assert!(!b.store.is_bad(op, &hash));
            }
            assert!(!b.store.is_bad(op, OVERRIDE));
        }
    }

    #[test]
    fn a_412_on_the_first_candidate_moves_to_the_second() {
        for op in OPS {
            let b = Fake::new(|op, hash, _| {
                if hash == OVERRIDE {
                    Ok(Outcome::BadHash)
                } else {
                    Ok(data_answer(op))
                }
            })
            .with_two_candidates();
            assert!(matches!(call(&b, op, "k", true), Internal::Data(1)));
            assert_eq!(b.sends(), 2);
            assert!(b.store.is_bad(op, OVERRIDE));
            assert!(!b.given_up(op));
            assert_eq!(b.counts(), (1, 0));
        }
    }

    #[test]
    fn not_first_has_the_same_result_and_no_side_effect() {
        let answers: Vec<fn() -> Result<Outcome, InternalError>> = vec![
            || Ok(data_answer(Operation::BrowsePage)),
            || Ok(missing()),
            || Ok(unreadable()),
            || Ok(Outcome::BadHash),
            || Ok(Outcome::BadRequest),
            || Err(InternalError::ProtocolChanged("x".into())),
            || Err(InternalError::Denied),
            || Err(InternalError::NotFound),
            || Err(InternalError::Transient("t".into())),
        ];
        for answer in answers {
            let b = Fake::new(move |_, _, _| answer());
            let first = Fake::new(move |_, _, _| answer());
            let got = call(&b, Operation::BrowsePage, "k", false);
            let want = call(&first, Operation::BrowsePage, "k", true);
            assert_eq!(std::mem::discriminant(&got), std::mem::discriminant(&want));
            no_side_effects(&b);
        }
    }

    #[test]
    fn related_with_an_invalid_id_sends_nothing() {
        let b = Fake::new(|op, _, _| Ok(data_answer(op)));
        assert!(is_web(&related_with(&b, "not an id")));
        assert_eq!(b.sends(), 0);
        no_side_effects(&b);
    }

    #[test]
    fn related_with_sends_the_artist_uri_in_metadata() {
        let b = Fake::new(|op, _, _| Ok(data_answer(op)));
        let artist = id('r');
        let Internal::Data(artists) = related_with(&b, &artist) else {
            panic!("expected data");
        };
        assert_eq!(artists.len(), 1);
        let sends = b.sends.lock();
        assert_eq!(sends[0].0, Area::Metadata);
        assert_eq!(sends[0].1, Operation::ArtistRelated);
        assert_eq!(sends[0].3, related_variables(&artist));
        assert_eq!(*b.oks.lock(), vec![Area::Metadata]);
    }

    #[test]
    fn categories_with_reads_the_category_list() {
        let b = Fake::new(|op, _, _| Ok(data_answer(op)));
        let Internal::Data(categories) = categories_with(&b) else {
            panic!("expected data");
        };
        assert_eq!(categories.len(), 1);
        assert_eq!(categories[0].id, id('c'));
        let sends = b.sends.lock();
        assert_eq!(sends[0].0, Area::Browse);
        assert_eq!(sends[0].1, Operation::BrowseAll);
    }

    fn shelf_titles(result: Option<Internal<Vec<Shelf>>>) -> Vec<String> {
        match result {
            Some(Internal::Data(shelves)) => shelves.into_iter().map(|s| s.title).collect(),
            _ => panic!("expected data"),
        }
    }

    fn offsets(b: &Fake) -> Vec<u64> {
        b.sends
            .lock()
            .iter()
            .map(|(_, _, _, vars)| vars["pagePagination"]["offset"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn category_with_one_page_sends_once() {
        let b = Fake::new(|_, _, _| Ok(Outcome::Answer(page_answer("Shelf A", &id('p'), None))));
        let titles = shelf_titles(category_with(&b, &id('g'), &|| panic!("not asked")));
        assert_eq!(titles, vec!["Shelf A"]);
        assert_eq!(offsets(&b), vec![0]);
        assert_eq!(b.counts(), (1, 0));
    }

    /// First page names `next`; the second page answers with `second`.
    fn two_pages(
        second: impl Fn() -> Result<Outcome, InternalError> + Send + Sync + 'static,
    ) -> Fake {
        Fake::new(move |_, _, vars: &Value| {
            if vars["pagePagination"]["offset"] == 0 {
                Ok(Outcome::Answer(page_answer("Shelf A", &id('p'), Some(10))))
            } else {
                second()
            }
        })
    }

    #[test]
    fn category_with_two_pages_sends_twice_and_merges() {
        let b = two_pages(|| Ok(Outcome::Answer(page_answer("Shelf B", &id('q'), None))));
        let titles = shelf_titles(category_with(&b, &id('g'), &|| true));
        assert_eq!(titles, vec!["Shelf A", "Shelf B"]);
        assert_eq!(offsets(&b), vec![0, 10]);
        assert_eq!(b.counts(), (1, 0));
    }

    #[test]
    fn category_with_never_asks_a_third_page() {
        let b = two_pages(|| Ok(Outcome::Answer(page_answer("Shelf B", &id('q'), Some(20)))));
        let titles = shelf_titles(category_with(&b, &id('g'), &|| true));
        assert_eq!(titles, vec!["Shelf A", "Shelf B"]);
        assert_eq!(offsets(&b), vec![0, 10]);
    }

    #[test]
    fn category_with_closed_view_stops_before_the_second_page() {
        let b = two_pages(|| panic!("second page sent"));
        assert!(category_with(&b, &id('g'), &|| false).is_none());
        assert_eq!(b.sends(), 1);
    }

    #[test]
    fn category_with_a_failing_second_page_keeps_the_first() {
        let answers: Vec<fn() -> Result<Outcome, InternalError>> =
            vec![|| Ok(unreadable()), || Ok(missing()), || {
                Err(InternalError::Transient("t".into()))
            }];
        for answer in answers {
            let b = two_pages(answer);
            let titles = shelf_titles(category_with(&b, &id('g'), &|| true));
            assert_eq!(titles, vec!["Shelf A"]);
            assert_eq!(b.sends(), 2);
            assert_eq!(b.counts(), (1, 0));
            assert_eq!(*b.strike_calls.lock(), 0);
            assert!(b.latched.lock().is_empty());
        }
    }

    #[test]
    fn category_with_an_invalid_id_sends_nothing() {
        let b = Fake::new(|op, _, _| Ok(data_answer(op)));
        assert!(matches!(
            category_with(&b, "spotify:page:x", &|| true),
            Some(Internal::UseWeb)
        ));
        assert_eq!(b.sends(), 0);
        no_side_effects(&b);
    }

    #[test]
    fn category_with_a_failing_first_page() {
        let b = Fake::new(|_, _, _| Err(InternalError::RateLimited));
        assert!(matches!(
            category_with(&b, &id('g'), &|| true),
            Some(Internal::Failed)
        ));
        let b = Fake::new(|_, _, _| Ok(missing()));
        assert!(matches!(
            category_with(&b, &id('g'), &|| true),
            Some(Internal::UseWeb)
        ));
        assert_eq!(b.sends(), 1);
    }
}
