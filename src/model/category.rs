use std::sync::Arc;

use crate::{
    browse_api::CategoryContent,
    library::Library,
    model::browse_item::{self, BrowseItem},
    queue::Queue,
    traits::{IntoBoxedViewExt, ListItem, ViewExt},
    ui::{
        lazy::{LazyView, Texts},
        listview::ListView,
    },
};

const TEXTS: Texts = Texts {
    empty: "No playlists in this category",
    failed: "Browse is not available right now",
};

/// The lazy view of category `name`: `fetch` runs in the background on first show.
fn category_view(
    name: &str,
    queue: Arc<Queue>,
    library: Arc<Library>,
    fetch: impl Fn(&dyn Fn() -> bool) -> Option<CategoryContent> + Send + Sync + 'static,
) -> LazyView<CategoryContent> {
    let build = {
        let name = name.to_string();
        let library = library.clone();
        move |content| category_list(content, &name, queue.clone(), library.clone())
    };
    let redraw = move || library.trigger_redraw();
    LazyView::new(name, TEXTS, fetch, build, redraw).with_view_name("category")
}

/// The list a category shows for `content`; None when it has no rows.
fn category_list(
    content: CategoryContent,
    name: &str,
    queue: Arc<Queue>,
    library: Arc<Library>,
) -> Option<Box<dyn ViewExt>> {
    match content {
        CategoryContent::Shelves(shelves) => {
            if shelves.is_empty() {
                return None;
            }
            let rows = Arc::new(parking_lot::RwLock::new(browse_item::rows(shelves)));
            let view: ListView<BrowseItem> = ListView::new(rows, queue, library).with_title(name);
            Some(view.into_boxed_view_ext())
        }
        CategoryContent::Web(result) => {
            if result.items.read().is_empty() {
                return None;
            }
            let view = ListView::new(result.items.clone(), queue, library).with_title(name);
            result.apply_pagination(view.get_pagination());
            Some(view.into_boxed_view_ext())
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Category {
    pub id: String,
    pub name: String,
}

impl From<&rspotify::model::Category> for Category {
    fn from(c: &rspotify::model::Category) -> Self {
        Self {
            id: c.id.clone(),
            name: c.name.clone(),
        }
    }
}

impl ListItem for Category {
    fn is_playing(&self, _queue: &Queue) -> bool {
        false
    }

    fn display_left(&self, _library: &Library) -> String {
        self.name.clone()
    }

    fn display_right(&self, _library: &Library) -> String {
        "".to_string()
    }

    fn play(&mut self, _queue: &Queue) {}

    fn play_next(&mut self, _queue: &Queue) {}

    fn queue(&mut self, _queue: &Queue) {}

    fn toggle_saved(&mut self, _library: &Library) {}

    fn save(&mut self, _library: &Library) {}

    fn unsave(&mut self, _library: &Library) {}

    fn open(
        &self,
        queue: Arc<crate::queue::Queue>,
        library: Arc<crate::library::Library>,
    ) -> Option<Box<dyn crate::traits::ViewExt>> {
        let spotify = queue.get_spotify();
        let id = self.id.clone();
        let view = category_view(&self.name, queue, library, move |open| {
            spotify.api.category_content(&id, open)
        });
        Some(view.into_boxed_view_ext())
    }

    fn share_url(&self) -> Option<String> {
        Some(format!("https://open.spotify.com/genre/{}", self.id))
    }

    fn id(&self) -> Option<String> {
        Some(self.id.clone())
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
    use crate::internal_api::browse::{Shelf, ShelfItem};
    use crate::save_log::test_items::playlist;
    use crate::spotify::Spotify;
    use crate::ui::pagination::{ApiPage, ApiResult, FetchPageFn};

    fn parts() -> (Arc<Queue>, Arc<Library>) {
        let cfg = Config::new_for_test();
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        let queue = Arc::new(Queue::new(spotify, cfg, library.clone()));
        (queue, library)
    }

    fn shelves() -> Vec<Shelf> {
        vec![Shelf {
            title: "Shelf A".to_string(),
            items: vec![
                ShelfItem::Playlist(playlist("p1")),
                ShelfItem::Playlist(playlist("p2")),
            ],
        }]
    }

    fn web(count: usize, total: u32) -> CategoryContent {
        let fetch: Arc<FetchPageFn<crate::model::playlist::Playlist>> = Arc::new(move |offset| {
            Some(ApiPage {
                offset,
                total,
                items: (0..count).map(|n| playlist(&format!("p{n}"))).collect(),
            })
        });
        CategoryContent::Web(ApiResult::new(count.max(1) as u32, fetch))
    }

    #[test]
    fn no_shelves_give_no_list() {
        let (queue, library) = parts();
        let content = CategoryContent::Shelves(Vec::new());
        assert!(category_list(content, "Pop", queue, library).is_none());
    }

    #[test]
    fn shelves_give_a_list_with_the_name_as_title() {
        let (queue, library) = parts();
        let content = CategoryContent::Shelves(shelves());
        let view = category_list(content, "Pop", queue, library).expect("a list");
        assert_eq!(view.title(), "Pop");
    }

    #[test]
    fn a_web_result_without_items_gives_no_list() {
        let (queue, library) = parts();
        assert!(category_list(web(0, 0), "Pop", queue, library).is_none());
    }

    #[test]
    fn a_web_result_gives_a_list_with_the_name_as_title() {
        let (queue, library) = parts();
        let view = category_list(web(2, 5), "Pop", queue, library).expect("a list");
        assert_eq!(view.title(), "Pop");
    }

    #[cfg(feature = "harness")]
    mod harness_tests {
        use cursive::Vec2;
        use cursive::view::View;

        use super::*;

        #[test]
        fn a_loaded_category_reports_its_two_items_not_its_header() {
            let (queue, library) = parts();
            let mut view = category_view("Pop", queue, library, |_| {
                Some(CategoryContent::Shelves(shelves()))
            })
            .with_spawn(|thread| {
                thread();
                Ok(())
            });
            view.layout(Vec2::new(40, 5));
            view.layout(Vec2::new(40, 5));
            let state = view.harness_state().expect("a harness state");
            assert_eq!(state.view, "category");
            assert_eq!(state.state.as_deref(), Some("list"));
            assert_eq!(state.tabs[0].rows, 2);
        }

        #[test]
        fn open_starts_no_fetch() {
            let (queue, library) = parts();
            let category = Category {
                id: "pop".to_string(),
                name: "Pop".to_string(),
            };
            let view = category.open(queue, library).expect("a view");
            let state = view.harness_state().expect("a harness state");
            assert_eq!(state.view, "category");
            assert_eq!(state.state, None);
        }
    }
}
