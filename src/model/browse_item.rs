#![allow(dead_code)] // Used by the category view in a later task.

use std::sync::Arc;

use crate::internal_api::browse::{Shelf, ShelfItem};
use crate::library::Library;
use crate::model::album::Album;
use crate::model::artist::Artist;
use crate::model::playlist::Playlist;
use crate::model::track::Track;
use crate::queue::Queue;
use crate::traits::{ListItem, ViewExt};

/// A row of the Browse category view.
#[derive(Clone)]
pub enum BrowseItem {
    /// The header row of a shelf: a rule line with the shelf title.
    Header(String),
    Playlist(Playlist),
    Album(Album),
}

/// Header row per shelf, then its items, in order.
pub fn rows(shelves: Vec<Shelf>) -> Vec<BrowseItem> {
    let mut out = Vec::new();
    for shelf in shelves {
        out.push(BrowseItem::Header(shelf.title));
        out.extend(shelf.items.into_iter().map(|item| match item {
            ShelfItem::Playlist(p) => BrowseItem::Playlist(p),
            ShelfItem::Album(a) => BrowseItem::Album(a),
        }));
    }
    out
}

impl BrowseItem {
    fn inner(&self) -> Option<&dyn ListItem> {
        match self {
            Self::Header(_) => None,
            Self::Playlist(i) => Some(i),
            Self::Album(i) => Some(i),
        }
    }

    fn inner_mut(&mut self) -> Option<&mut dyn ListItem> {
        match self {
            Self::Header(_) => None,
            Self::Playlist(i) => Some(i),
            Self::Album(i) => Some(i),
        }
    }
}

impl ListItem for BrowseItem {
    fn is_playing(&self, queue: &Queue) -> bool {
        self.inner().is_some_and(|i| i.is_playing(queue))
    }

    fn display_left(&self, library: &Library) -> String {
        self.inner()
            .map(|i| i.display_left(library))
            .unwrap_or_default()
    }

    fn display_right(&self, library: &Library) -> String {
        self.inner()
            .map(|i| i.display_right(library))
            .unwrap_or_default()
    }

    fn play(&mut self, queue: &Queue) {
        if let Some(i) = self.inner_mut() {
            i.play(queue);
        }
    }

    fn play_next(&mut self, queue: &Queue) {
        if let Some(i) = self.inner_mut() {
            i.play_next(queue);
        }
    }

    fn queue(&mut self, queue: &Queue) {
        if let Some(i) = self.inner_mut() {
            i.queue(queue);
        }
    }

    fn toggle_saved(&mut self, library: &Library) {
        if let Some(i) = self.inner_mut() {
            i.toggle_saved(library);
        }
    }

    fn save(&mut self, library: &Library) {
        if let Some(i) = self.inner_mut() {
            i.save(library);
        }
    }

    fn unsave(&mut self, library: &Library) {
        if let Some(i) = self.inner_mut() {
            i.unsave(library);
        }
    }

    fn open(&self, queue: Arc<Queue>, library: Arc<Library>) -> Option<Box<dyn ViewExt>> {
        self.inner()?.open(queue, library)
    }

    fn open_recommendations(
        &mut self,
        queue: Arc<Queue>,
        library: Arc<Library>,
    ) -> Option<Box<dyn ViewExt>> {
        self.inner_mut()?.open_recommendations(queue, library)
    }

    fn share_url(&self) -> Option<String> {
        self.inner()?.share_url()
    }

    fn album(&self, queue: &Queue) -> Option<Album> {
        self.inner()?.album(queue)
    }

    fn artists(&self) -> Option<Vec<Artist>> {
        self.inner()?.artists()
    }

    fn track(&self) -> Option<Track> {
        self.inner()?.track()
    }

    fn playlist_id(&self) -> Option<String> {
        self.inner()?.playlist_id()
    }

    fn rule_label(&self) -> Option<String> {
        match self {
            Self::Header(title) => Some(title.clone()),
            _ => None,
        }
    }

    fn is_saved(&self, library: &Library) -> Option<bool> {
        self.inner()?.is_saved(library)
    }

    fn is_playable(&self) -> bool {
        self.inner().is_some_and(|i| i.is_playable())
    }

    fn id(&self) -> Option<String> {
        self.inner()?.id()
    }

    fn merge_loaded(&mut self, loaded: Self) {
        match (self, loaded) {
            (Self::Playlist(a), Self::Playlist(b)) => a.merge_loaded(b),
            (Self::Album(a), Self::Album(b)) => a.merge_loaded(b),
            _ => {}
        }
    }

    fn prepare_open(&mut self, queue: &Queue) {
        if let Some(i) = self.inner_mut() {
            i.prepare_open(queue);
        }
    }

    fn as_listitem(&self) -> Box<dyn ListItem> {
        match self.inner() {
            Some(i) => i.as_listitem(),
            None => Box::new(self.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::events::EventManager;
    use crate::save_log::test_items::{album, playlist};
    use crate::spotify::Spotify;

    fn setup() -> (Arc<Queue>, Arc<Library>) {
        let cfg = Config::new_for_test();
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        let queue = Arc::new(Queue::new(spotify, cfg, library.clone()));
        (queue, library)
    }

    fn shelves() -> Vec<Shelf> {
        vec![
            Shelf {
                title: "One".to_string(),
                items: vec![
                    ShelfItem::Playlist(playlist("p1")),
                    ShelfItem::Album(album("a1")),
                ],
            },
            Shelf {
                title: "Two".to_string(),
                items: vec![ShelfItem::Album(album("a2"))],
            },
        ]
    }

    #[test]
    fn rows_put_a_header_before_each_shelf() {
        let r = rows(shelves());
        let labels: Vec<_> = r.iter().map(|i| i.rule_label()).collect();
        assert_eq!(
            labels,
            vec![
                Some("One".to_string()),
                None,
                None,
                Some("Two".to_string()),
                None
            ]
        );
        let ids: Vec<_> = r.iter().map(|i| i.id()).collect();
        assert_eq!(
            ids,
            vec![
                None,
                Some("p1".to_string()),
                Some("a1".to_string()),
                None,
                Some("a2".to_string())
            ]
        );
    }

    #[test]
    fn header_is_not_playable_and_opens_nothing() {
        let (queue, library) = setup();
        let mut h = BrowseItem::Header("One".to_string());
        assert_eq!(h.rule_label(), Some("One".to_string()));
        assert!(!h.is_playable());
        assert_eq!(h.id(), None);
        assert_eq!(h.share_url(), None);
        assert_eq!(h.playlist_id(), None);
        assert!(h.open(queue.clone(), library.clone()).is_none());
        assert!(h.open_recommendations(queue, library.clone()).is_none());
        assert_eq!(h.display_left(&library), "");
    }

    #[test]
    fn playlist_row_delegates() {
        let (_queue, library) = setup();
        let p = playlist("p1");
        let row = BrowseItem::Playlist(p.clone());
        assert_eq!(row.rule_label(), None);
        assert_eq!(row.id(), p.id());
        assert_eq!(row.share_url(), p.share_url());
        assert_eq!(row.display_left(&library), p.display_left(&library));
        assert_eq!(row.playlist_id(), p.playlist_id());
        assert_eq!(row.is_playable(), p.is_playable());
    }

    #[test]
    fn album_row_delegates() {
        let a = album("a1");
        let row = BrowseItem::Album(a.clone());
        assert_eq!(row.rule_label(), None);
        assert_eq!(row.id(), a.id());
        assert_eq!(row.share_url(), a.share_url());
        assert_eq!(row.is_playable(), a.is_playable());
    }
}
