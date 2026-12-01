//! Reading Pathfinder answers for related artists, the Browse category list and a Browse
//! category page into model rows. Every reader returns a [Reply]: data (possibly empty),
//! missing (`NotFound`, `GenericError`) or unreadable (any other unexpected shape).

use std::collections::HashSet;

use serde_json::Value;

pub use super::hashes::Reply;
use crate::model::album::Album;
use crate::model::artist::Artist;
use crate::model::category::Category;
use crate::model::playlist::Playlist;

/// The Made For You category page, listed first when present.
pub const MADE_FOR_YOU: &str = "0JQ5DAt0tbjZptfcdMSKl3";
/// The DJ playlist, which librespot cannot play; dropped from category pages.
pub const DJ_PLAYLIST: &str = "37i9dQZF1EYkqdzj48dyYq";
/// The label of a section without a title.
pub const OTHER_LABEL: &str = "Other";

/// 22 characters, each ASCII alphanumeric.
pub fn valid_id(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// One row of a shelf.
#[derive(Clone)]
pub enum ShelfItem {
    Playlist(Playlist),
    Album(Album),
}

/// One section of a category page.
#[derive(Clone)]
pub struct Shelf {
    pub title: String,
    pub items: Vec<ShelfItem>,
}

/// One page of a category.
pub struct Page {
    pub shelves: Vec<Shelf>,
    pub next_offset: Option<usize>,
}

/// What the root object's `__typename` says.
enum Head {
    Expected,
    Missing,
    Other,
}

/// `Other` also when the root is not an object or has no typename.
fn head(root: &Value, expected: &str) -> Head {
    match root.get("__typename").and_then(Value::as_str) {
        Some(typename) if typename == expected => Head::Expected,
        Some("NotFound" | "GenericError") => Head::Missing,
        _ => Head::Other,
    }
}

/// The array at `pointer`: `Some(&[])` for an explicit `null`, `None` when absent or of
/// another type.
fn list_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a [Value]> {
    match value.pointer(pointer)? {
        Value::Array(items) => Some(items),
        Value::Null => Some(&[]),
        _ => None,
    }
}

/// The part of `uri` after `prefix` when it is a valid id.
fn id_after<'a>(uri: &'a str, prefix: &str) -> Option<&'a str> {
    uri.strip_prefix(prefix).filter(|id| valid_id(id))
}

/// A non-empty string at `pointer`.
fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The id and name of an artist entry (`uri`, `profile.name`); `None` to skip it.
fn artist_entry(item: &Value) -> Option<(String, String)> {
    let id = id_after(text_at(item, "/uri")?, "spotify:artist:")?;
    let name = text_at(item, "/profile/name")?;
    Some((id.to_string(), name.to_string()))
}

/// Related artists from `/data/artistUnion`.
pub fn read_related(root: &Value) -> Reply<Vec<Artist>> {
    match head(root, "Artist") {
        Head::Expected => {}
        Head::Missing => return Reply::Missing,
        Head::Other => return Reply::Unreadable,
    }
    let Some(items) = list_at(root, "/relatedContent/relatedArtists/items") else {
        return Reply::Unreadable;
    };
    let artists: Vec<Artist> = items
        .iter()
        .filter_map(artist_entry)
        .map(|(id, name)| {
            let mut artist = Artist::new(id.clone(), name);
            artist.url = Some(format!("https://open.spotify.com/artist/{id}"));
            artist
        })
        .collect();
    if artists.is_empty() && !items.is_empty() {
        return Reply::Unreadable;
    }
    Reply::Data(artists)
}

/// The sections of a `BrowseSectionContainer` with their item lists, in order. A section
/// whose `sectionItems/items` is absent or of a wrong type is left out. `None` when
/// `sections/items` is absent or of a wrong type, or when every section was left out.
fn read_sections(root: &Value) -> Option<Vec<(&Value, &[Value])>> {
    let sections = list_at(root, "/sections/items")?;
    let read: Vec<_> = sections
        .iter()
        .filter_map(|section| Some((section, list_at(section, "/sectionItems/items")?)))
        .collect();
    if read.is_empty() && !sections.is_empty() {
        return None;
    }
    Some(read)
}

/// A category card: uri `spotify:page:<id>` and a non-empty title.
fn category_row(item: &Value) -> Option<Category> {
    let id = id_after(text_at(item, "/uri")?, "spotify:page:")?;
    let name = text_at(
        item,
        "/content/data/data/cardRepresentation/title/transformedLabel",
    )?;
    Some(Category {
        id: id.to_string(),
        name: name.to_string(),
    })
}

/// The category list from `/data/browseStart`. Made For You comes first when present, then
/// the reply order; a category in more than one section is kept once, where it first appears.
/// No category at all is unreadable.
pub fn read_categories(root: &Value) -> Reply<Vec<Category>> {
    match head(root, "BrowseSectionContainer") {
        Head::Expected => {}
        Head::Missing => return Reply::Missing,
        Head::Other => return Reply::Unreadable,
    }
    let Some(sections) = read_sections(root) else {
        return Reply::Unreadable;
    };
    let mut taken = HashSet::new();
    let mut categories: Vec<Category> = sections
        .iter()
        .flat_map(|(_, items)| items.iter())
        .filter_map(category_row)
        .filter(|category| taken.insert(category.id.clone()))
        .collect();
    if categories.is_empty() {
        return Reply::Unreadable;
    }
    if let Some(at) = categories.iter().position(|c| c.id == MADE_FOR_YOU) {
        let made_for_you = categories.remove(at);
        categories.insert(0, made_for_you);
    } else {
        // Logged so that a changed Made For You id is noticed.
        log::debug!("browse: no Made For You category ({MADE_FOR_YOU}) in the category list");
    }
    Reply::Data(categories)
}

/// A playlist row from an item's `content.data`; `None` to skip it.
fn playlist_row(data: &Value) -> Option<Playlist> {
    let id = id_after(text_at(data, "/uri")?, "spotify:playlist:")?;
    let name = text_at(data, "/name")?;
    Some(Playlist {
        id: id.to_string(),
        name: name.to_string(),
        owner_id: String::new(),
        owner_name: text_at(data, "/ownerV2/data/name").map(String::from),
        snapshot_id: String::new(),
        num_tracks: 0,
        tracks: None,
        collaborative: false,
        cover_url: data
            .pointer("/images/items/0/sources/0/url")
            .and_then(Value::as_str)
            .map(String::from),
        tracks_unknown: true,
        web_loaded: false,
    })
}

/// An album row from an item's `content.data`; `None` to skip it. An artist entry that
/// cannot be read is left out whole, so `artists` and `artist_ids` stay the same length.
fn album_row(data: &Value) -> Option<Album> {
    let id = id_after(text_at(data, "/uri")?, "spotify:album:")?;
    let name = text_at(data, "/name")?;
    let (artist_ids, artists) = list_at(data, "/artists/items")
        .unwrap_or_default()
        .iter()
        .filter_map(artist_entry)
        .unzip();
    Some(Album {
        id: Some(id.to_string()),
        title: name.to_string(),
        artists,
        artist_ids,
        year: String::new(),
        cover_url: data
            .pointer("/coverArt/sources/0/url")
            .and_then(Value::as_str)
            .map(String::from),
        url: Some(format!("https://open.spotify.com/album/{id}")),
        tracks: None,
        added_at: None,
        total_tracks: None,
    })
}

/// What became of one item of a category page.
enum Read {
    /// A playlist or album row.
    Kept(Box<ShelfItem>),
    /// Another kind (show, episode, audiobook, sub-page card, xlink, `NotFound`, ...):
    /// left out quietly.
    Dropped,
    /// A playlist or album whose row cannot be built, or an item without a readable kind.
    Skipped,
}

fn shelf_item(item: &Value) -> Read {
    let Some(data) = item.pointer("/content/data") else {
        return Read::Skipped;
    };
    let row = match data.get("__typename").and_then(Value::as_str) {
        Some("Playlist") => playlist_row(data).map(ShelfItem::Playlist),
        Some("Album") => album_row(data).map(ShelfItem::Album),
        Some(_) => return Read::Dropped,
        None => None,
    };
    row.map_or(Read::Skipped, |row| Read::Kept(Box::new(row)))
}

/// One category page from `/data/browse`. `offset` is the page offset asked; `next_offset` is
/// Some only for a number above it. Sections without a playlist or album row are left out.
pub fn read_page(root: &Value, offset: usize) -> Reply<Page> {
    match head(root, "BrowseSectionContainer") {
        Head::Expected => {}
        Head::Missing => return Reply::Missing,
        Head::Other => return Reply::Unreadable,
    }
    let Some(sections) = read_sections(root) else {
        return Reply::Unreadable;
    };
    let mut skipped = false;
    let mut shelves = Vec::with_capacity(sections.len());
    for (section, items) in sections {
        let mut rows = Vec::new();
        for item in items {
            match shelf_item(item) {
                Read::Kept(row) => rows.push(*row),
                Read::Dropped => {}
                Read::Skipped => skipped = true,
            }
        }
        if rows.is_empty() {
            continue;
        }
        let title = text_at(section, "/data/title/transformedLabel").unwrap_or(OTHER_LABEL);
        shelves.push(Shelf {
            title: title.to_string(),
            items: rows,
        });
    }
    // Only playlists and albums that cannot be built (or items of no readable kind) make
    // the page unreadable; a page of other kinds alone is empty data.
    if skipped && shelves.is_empty() {
        return Reply::Unreadable;
    }
    let next_offset = root
        .pointer("/sections/pagingInfo/nextOffset")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > offset);
    Reply::Data(Page {
        shelves,
        next_offset,
    })
}

/// The uri a shelf row stands for.
fn item_uri(item: &ShelfItem) -> String {
    match item {
        ShelfItem::Playlist(playlist) => format!("spotify:playlist:{}", playlist.id),
        ShelfItem::Album(album) => {
            format!("spotify:album:{}", album.id.as_deref().unwrap_or_default())
        }
    }
}

/// Shelves of all pages in order: DJ playlist dropped, an item whose uri was taken earlier
/// (by an earlier shelf or earlier in the same shelf) dropped, a shelf left empty dropped.
pub fn merge_pages(pages: Vec<Page>) -> Vec<Shelf> {
    let dj = format!("spotify:playlist:{DJ_PLAYLIST}");
    let mut taken = HashSet::new();
    let mut merged = Vec::new();
    for mut shelf in pages.into_iter().flat_map(|page| page.shelves) {
        shelf.items.retain(|item| {
            let uri = item_uri(item);
            uri != dj && taken.insert(uri)
        });
        if !shelf.items.is_empty() {
            merged.push(shelf);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// A 22 character id made of one repeated letter.
    fn id(tag: char) -> String {
        tag.to_string().repeat(22)
    }

    fn artist_item(id: &str, name: &str) -> Value {
        json!({
            "id": id,
            "uri": format!("spotify:artist:{id}"),
            "profile": {"name": name},
            "visuals": {"avatarImage": {"sources": [{"url": "https://i.example/a", "width": 640}]}}
        })
    }

    fn related(items: Value) -> Value {
        json!({
            "__typename": "Artist",
            "relatedContent": {"relatedArtists": {"totalCount": 2, "items": items}}
        })
    }

    fn card(id: &str, label: &str) -> Value {
        json!({
            "uri": format!("spotify:page:{id}"),
            "content": {
                "__typename": "BrowseSectionContainerWrapper",
                "data": {
                    "__typename": "BrowseSectionContainer",
                    "data": {
                        "cardRepresentation": {
                            "title": {"transformedLabel": label},
                            "artwork": {"sources": [{"url": "https://i.example/c"}]},
                            "backgroundColor": {"hex": "#000000"}
                        }
                    }
                }
            }
        })
    }

    fn xlink(id: &str) -> Value {
        json!({
            "uri": format!("spotify:xlink:{id}"),
            "content": {
                "__typename": "BrowseXlinkResponseWrapper",
                "data": {"__typename": "BrowseClientFeature", "featureUri": "spotify:x"}
            }
        })
    }

    fn section(typename: &str, title: Option<&str>, items: Value) -> Value {
        let mut data = json!({"__typename": typename});
        if let Some(title) = title {
            data["title"] = json!({"transformedLabel": title});
        }
        json!({
            "uri": "spotify:section:0000000000000000000000",
            "data": data,
            "sectionItems": {"items": items, "totalCount": 99}
        })
    }

    fn browse_start(items: Value) -> Value {
        json!({
            "__typename": "BrowseSectionContainer",
            "sections": {"items": [section("BrowseGridSectionData", Some("Shelf A"), items)]}
        })
    }

    fn playlist_item(id: &str, name: &str) -> Value {
        json!({
            "uri": format!("spotify:playlist:{id}"),
            "content": {
                "__typename": "PlaylistResponseWrapper",
                "data": {
                    "__typename": "Playlist",
                    "uri": format!("spotify:playlist:{id}"),
                    "name": name,
                    "description": "Description 1",
                    "format": "",
                    "attributes": [],
                    "images": {"items": [{"sources": [{"url": "https://i.example/p"}]}]},
                    "ownerV2": {"data": {"__typename": "User", "name": "Owner 1"}}
                }
            }
        })
    }

    fn album_item(id: &str, name: &str, artists: Value) -> Value {
        json!({
            "uri": format!("spotify:album:{id}"),
            "content": {
                "__typename": "AlbumResponseWrapper",
                "data": {
                    "__typename": "Album",
                    "uri": format!("spotify:album:{id}"),
                    "name": name,
                    "artists": {"items": artists},
                    "coverArt": {"sources": [{"url": "https://i.example/b", "width": 300}]}
                }
            }
        })
    }

    fn not_found_album(id: &str) -> Value {
        json!({
            "uri": format!("spotify:album:{id}"),
            "content": {"__typename": "AlbumResponseWrapper", "data": {"__typename": "NotFound"}}
        })
    }

    fn show_item(id: &str) -> Value {
        json!({
            "uri": format!("spotify:show:{id}"),
            "content": {
                "__typename": "PodcastResponseWrapper",
                "data": {"__typename": "Podcast", "uri": format!("spotify:show:{id}"), "name": "Show 1"}
            }
        })
    }

    fn browse(sections: Value, next: Value) -> Value {
        json!({
            "__typename": "BrowseSectionContainer",
            "header": {"title": {"transformedLabel": "Page 1"}},
            "sections": {"items": sections, "totalCount": 12, "pagingInfo": {"nextOffset": next}}
        })
    }

    fn page_of(root: &Value, offset: usize) -> Page {
        match read_page(root, offset) {
            Reply::Data(page) => page,
            Reply::Missing => panic!("missing"),
            Reply::Unreadable => panic!("unreadable"),
        }
    }

    fn item_id(item: &ShelfItem) -> String {
        match item {
            ShelfItem::Playlist(p) => p.id.clone(),
            ShelfItem::Album(a) => a.id.clone().unwrap_or_default(),
        }
    }

    fn shelf(title: &str, items: Vec<ShelfItem>) -> Shelf {
        Shelf {
            title: title.to_string(),
            items,
        }
    }

    fn playlist_shelf_item(id: &str) -> ShelfItem {
        let root = browse(
            json!([section(
                "S",
                Some("Shelf A"),
                json!([playlist_item(id, "Playlist 1")])
            )]),
            Value::Null,
        );
        page_of(&root, 0).shelves.remove(0).items.remove(0)
    }

    // ---- valid_id

    #[test]
    fn valid_id_takes_22_alphanumerics_only() {
        assert!(valid_id(&id('a')));
        assert!(valid_id("0JQ5DAt0tbjZptfcdMSKl3"));
        assert!(!valid_id(&"a".repeat(21)));
        assert!(!valid_id(&"a".repeat(23)));
        assert!(!valid_id(&format!("{}-", "a".repeat(21))));
        assert!(!valid_id(""));
    }

    // ---- related artists

    #[test]
    fn related_reads_artists_with_url() {
        let root = related(json!([
            artist_item(&id('a'), "Artist 1"),
            artist_item(&id('b'), "Artist 2")
        ]));
        let Reply::Data(artists) = read_related(&root) else {
            panic!("not data");
        };
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].id.as_deref(), Some(id('a').as_str()));
        assert_eq!(artists[0].name, "Artist 1");
        assert_eq!(
            artists[0].url.as_deref(),
            Some(format!("https://open.spotify.com/artist/{}", id('a')).as_str())
        );
        assert_eq!(artists[1].name, "Artist 2");
    }

    #[test]
    fn related_null_or_empty_list_is_empty_data() {
        let mut root = related(Value::Null);
        assert!(matches!(read_related(&root), Reply::Data(v) if v.is_empty()));
        root = related(json!([]));
        assert!(matches!(read_related(&root), Reply::Data(v) if v.is_empty()));
    }

    #[test]
    fn related_not_found_or_generic_error_is_missing() {
        for typename in ["NotFound", "GenericError"] {
            let root = json!({"__typename": typename, "message": "x"});
            assert!(matches!(read_related(&root), Reply::Missing), "{typename}");
        }
    }

    #[test]
    fn related_unexpected_shapes_are_unreadable() {
        let absent = json!({"__typename": "Artist", "relatedContent": {"relatedArtists": {}}});
        let no_content = json!({"__typename": "Artist"});
        let wrong_type = related(json!({"a": 1}));
        let other_typename = json!({
            "__typename": "Album",
            "relatedContent": {"relatedArtists": {"items": [artist_item(&id('a'), "Artist 1")]}}
        });
        let no_typename = json!({
            "relatedContent": {"relatedArtists": {"items": [artist_item(&id('a'), "Artist 1")]}}
        });
        for root in [
            absent,
            no_content,
            wrong_type,
            other_typename,
            no_typename,
            Value::Null,
            json!([]),
            json!("Artist"),
        ] {
            assert!(matches!(read_related(&root), Reply::Unreadable), "{root}");
        }
    }

    #[test]
    fn related_skips_item_without_name_or_with_short_id() {
        let short = "a".repeat(21);
        let root = related(json!([
            {"uri": format!("spotify:artist:{}", id('a'))},
            artist_item(&short, "Artist 2"),
            {"profile": {"name": "Artist 3"}},
            artist_item(&id('d'), "Artist 4")
        ]));
        let Reply::Data(artists) = read_related(&root) else {
            panic!("not data");
        };
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Artist 4");
    }

    #[test]
    fn related_all_items_skipped_is_unreadable() {
        let root = related(json!([
            {"uri": format!("spotify:artist:{}", id('a'))},
            artist_item(&"a".repeat(21), "Artist 2")
        ]));
        assert!(matches!(read_related(&root), Reply::Unreadable));
    }

    // ---- category list

    #[test]
    fn categories_are_read_in_reply_order() {
        let root = browse_start(json!([
            card(&id('a'), "Category 1"),
            card(&id('b'), "Category 2")
        ]));
        let Reply::Data(cats) = read_categories(&root) else {
            panic!("not data");
        };
        let ids: Vec<_> = cats.iter().map(|c| c.id.clone()).collect();
        assert_eq!(ids, [id('a'), id('b')]);
        assert_eq!(cats[0].name, "Category 1");
    }

    #[test]
    fn categories_skip_xlinks_and_untitled_cards() {
        let mut untitled = card(&id('c'), "x");
        untitled["content"]["data"]["data"]["cardRepresentation"]["title"] = json!({});
        let root = browse_start(json!([
            xlink(&id('x')),
            card(&id('a'), "Category 1"),
            untitled,
            card(&id('d'), ""),
            card(&"a".repeat(21), "Category 5")
        ]));
        let Reply::Data(cats) = read_categories(&root) else {
            panic!("not data");
        };
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].id, id('a'));
    }

    #[test]
    fn categories_put_made_for_you_first() {
        let root = browse_start(json!([
            card(&id('a'), "Category 1"),
            card(&id('b'), "Category 2"),
            card(MADE_FOR_YOU, "Category 3"),
            card(&id('d'), "Category 4")
        ]));
        let Reply::Data(cats) = read_categories(&root) else {
            panic!("not data");
        };
        let ids: Vec<_> = cats.iter().map(|c| c.id.clone()).collect();
        assert_eq!(ids, [MADE_FOR_YOU.to_string(), id('a'), id('b'), id('d')]);
    }

    #[test]
    fn categories_show_made_for_you_once_when_two_sections_hold_it() {
        let root = json!({
            "__typename": "BrowseSectionContainer",
            "sections": {"items": [
                section("BrowseGridSectionData", Some("Shelf A"), json!([
                    card(&id('a'), "Category 1"),
                    card(MADE_FOR_YOU, "Category 2")
                ])),
                section("BrowseGridSectionData", Some("Shelf B"), json!([
                    card(MADE_FOR_YOU, "Category 2"),
                    card(&id('b'), "Category 3")
                ]))
            ]}
        });
        let Reply::Data(cats) = read_categories(&root) else {
            panic!("not data");
        };
        let ids: Vec<_> = cats.iter().map(|c| c.id.clone()).collect();
        assert_eq!(ids, [MADE_FOR_YOU.to_string(), id('a'), id('b')]);
    }

    #[test]
    fn categories_keep_reply_order_without_made_for_you() {
        let root = browse_start(json!([
            card(&id('d'), "Category 1"),
            card(&id('a'), "Category 2"),
            card(&id('c'), "Category 3")
        ]));
        let Reply::Data(cats) = read_categories(&root) else {
            panic!("not data");
        };
        let ids: Vec<_> = cats.iter().map(|c| c.id.clone()).collect();
        assert_eq!(ids, [id('d'), id('a'), id('c')]);
    }

    #[test]
    fn categories_read_every_section() {
        let root = json!({
            "__typename": "BrowseSectionContainer",
            "sections": {"items": [
                section("BrowseGridSectionData", Some("Shelf A"), json!([card(&id('a'), "Category 1")])),
                section("BrowseGenericSectionData", None, json!([card(&id('b'), "Category 2")]))
            ]}
        });
        let Reply::Data(cats) = read_categories(&root) else {
            panic!("not data");
        };
        assert_eq!(cats.len(), 2);
    }

    #[test]
    fn categories_not_found_or_generic_error_is_missing() {
        for typename in ["NotFound", "GenericError"] {
            let root = json!({"__typename": typename});
            assert!(
                matches!(read_categories(&root), Reply::Missing),
                "{typename}"
            );
        }
    }

    #[test]
    fn categories_without_any_category_are_unreadable() {
        let null_sections =
            json!({"__typename": "BrowseSectionContainer", "sections": {"items": null}});
        let empty_sections =
            json!({"__typename": "BrowseSectionContainer", "sections": {"items": []}});
        for root in [
            null_sections,
            empty_sections,
            browse_start(Value::Null),
            browse_start(json!([])),
            browse_start(json!([xlink(&id('x'))])),
        ] {
            assert!(
                matches!(read_categories(&root), Reply::Unreadable),
                "{root}"
            );
        }
    }

    #[test]
    fn categories_unexpected_shapes_are_unreadable() {
        let absent = json!({"__typename": "BrowseSectionContainer"});
        let wrong_type =
            json!({"__typename": "BrowseSectionContainer", "sections": {"items": {"a": 1}}});
        let other_typename = json!({
            "__typename": "Artist",
            "sections": {"items": [section("S", None, json!([card(&id('a'), "Category 1")]))]}
        });
        let section_wrong = json!({
            "__typename": "BrowseSectionContainer",
            "sections": {"items": [{"data": {}, "sectionItems": {"items": "x"}}]}
        });
        for root in [absent, wrong_type, other_typename, section_wrong, json!(1)] {
            assert!(
                matches!(read_categories(&root), Reply::Unreadable),
                "{root}"
            );
        }
    }

    // ---- category page

    #[test]
    fn page_reads_playlist_and_album_rows() {
        let root = browse(
            json!([section(
                "BrowseGenericSectionData",
                Some("Shelf A"),
                json!([
                    playlist_item(&id('a'), "Playlist 1"),
                    album_item(
                        &id('b'),
                        "Album 1",
                        json!([{"uri": format!("spotify:artist:{}", id('c')), "profile": {"name": "Artist 1"}}])
                    )
                ])
            )]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        assert_eq!(page.shelves.len(), 1);
        assert_eq!(page.shelves[0].title, "Shelf A");
        let items = &page.shelves[0].items;
        assert_eq!(items.len(), 2);
        let ShelfItem::Playlist(p) = &items[0] else {
            panic!("not a playlist");
        };
        assert_eq!(p.id, id('a'));
        assert_eq!(p.name, "Playlist 1");
        assert_eq!(p.owner_id, "");
        assert_eq!(p.owner_name.as_deref(), Some("Owner 1"));
        assert_eq!(p.snapshot_id, "");
        assert_eq!(p.num_tracks, 0);
        assert!(p.tracks_unknown);
        assert!(p.tracks.is_none());
        assert_eq!(p.cover_url.as_deref(), Some("https://i.example/p"));
        let ShelfItem::Album(a) = &items[1] else {
            panic!("not an album");
        };
        assert_eq!(a.id.as_deref(), Some(id('b').as_str()));
        assert_eq!(a.title, "Album 1");
        assert_eq!(a.artists, ["Artist 1"]);
        assert_eq!(a.artist_ids, [id('c')]);
        assert_eq!(a.year, "");
        assert_eq!(a.cover_url.as_deref(), Some("https://i.example/b"));
        assert_eq!(
            a.url.as_deref(),
            Some(format!("https://open.spotify.com/album/{}", id('b')).as_str())
        );
    }

    #[test]
    fn page_playlist_without_cover_or_owner_is_kept() {
        let mut item = playlist_item(&id('a'), "Playlist 1");
        let data = item["content"]["data"].as_object_mut().unwrap();
        data.remove("images");
        data.remove("ownerV2");
        let root = browse(
            json!([section("S", Some("Shelf A"), json!([item]))]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        let ShelfItem::Playlist(p) = &page.shelves[0].items[0] else {
            panic!("not a playlist");
        };
        assert!(p.cover_url.is_none());
        assert!(p.owner_name.is_none());
    }

    #[test]
    fn page_album_artist_entry_without_name_is_skipped_whole() {
        let root = browse(
            json!([section(
                "S",
                Some("Shelf A"),
                json!([album_item(
                    &id('b'),
                    "Album 1",
                    json!([
                        {"uri": format!("spotify:artist:{}", id('c'))},
                        {"profile": {"name": "Artist 2"}},
                        {"uri": format!("spotify:artist:{}", "c".repeat(21)), "profile": {"name": "Artist 3"}},
                        {"uri": format!("spotify:artist:{}", id('d')), "profile": {"name": "Artist 4"}}
                    ])
                )])
            )]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        let ShelfItem::Album(a) = &page.shelves[0].items[0] else {
            panic!("not an album");
        };
        assert_eq!(a.artists.len(), a.artist_ids.len());
        assert_eq!(a.artists, ["Artist 4"]);
        assert_eq!(a.artist_ids, [id('d')]);
    }

    #[test]
    fn page_ignores_the_section_typename() {
        let root = browse(
            json!([section(
                "BrowseUnsupportedSectionData",
                Some("Shelf A"),
                json!([
                    playlist_item(&id('a'), "Playlist 1"),
                    {"uri": "spotify:watch-feed:x", "content": {"__typename": "UnknownType"}}
                ])
            )]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        assert_eq!(page.shelves[0].items.len(), 1);
        assert_eq!(item_id(&page.shelves[0].items[0]), id('a'));
    }

    #[test]
    fn page_drops_not_found_album_and_show_items() {
        let root = browse(
            json!([section(
                "S",
                Some("Shelf A"),
                json!([
                    not_found_album(&id('b')),
                    show_item(&id('c')),
                    playlist_item(&id('a'), "Playlist 1"),
                    {"uri": format!("spotify:playlist:{}", "a".repeat(21)),
                     "content": {"data": {"__typename": "Playlist",
                        "uri": format!("spotify:playlist:{}", "a".repeat(21)), "name": "Playlist 2"}}},
                    {"content": {"data": {"__typename": "Playlist", "uri": format!("spotify:playlist:{}", id('e'))}}}
                ])
            )]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        let ids: Vec<_> = page.shelves[0].items.iter().map(item_id).collect();
        assert_eq!(ids, [id('a')]);
    }

    #[test]
    fn page_untitled_section_is_labelled_other() {
        let root = browse(
            json!([
                section(
                    "BrowseRelatedSectionData",
                    None,
                    json!([playlist_item(&id('a'), "Playlist 1")])
                ),
                section(
                    "S",
                    Some(""),
                    json!([playlist_item(&id('b'), "Playlist 2")])
                )
            ]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        assert_eq!(page.shelves[0].title, OTHER_LABEL);
        assert_eq!(page.shelves[1].title, OTHER_LABEL);
    }

    #[test]
    fn page_skips_a_section_with_wrong_type_items() {
        let mut bad = section("S", Some("Shelf B"), json!([]));
        bad["sectionItems"]["items"] = json!({"a": 1});
        let mut absent = section("S", Some("Shelf C"), json!([]));
        absent["sectionItems"] = json!({});
        let root = browse(
            json!([
                bad,
                section(
                    "S",
                    Some("Shelf A"),
                    json!([playlist_item(&id('a'), "Playlist 1")])
                ),
                absent
            ]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        let titles: Vec<_> = page.shelves.iter().map(|s| s.title.clone()).collect();
        assert_eq!(titles, ["Shelf A"]);
    }

    #[test]
    fn page_all_sections_skipped_is_unreadable() {
        let mut bad = section("S", Some("Shelf B"), json!([]));
        bad["sectionItems"] = json!("x");
        let root = browse(json!([bad]), Value::Null);
        assert!(matches!(read_page(&root, 0), Reply::Unreadable));
    }

    #[test]
    fn page_section_of_only_other_kinds_is_not_unreadable_when_another_section_gave_an_item() {
        // A shelf of shows and episodes alone is a skipped item set; the page still reads
        // because another section gave an item.
        let root = browse(
            json!([
                section(
                    "S",
                    Some("Shelf A"),
                    json!([show_item(&id('c')), show_item(&id('d'))])
                ),
                section(
                    "S",
                    Some("Shelf B"),
                    json!([playlist_item(&id('a'), "Playlist 1")])
                )
            ]),
            Value::Null,
        );
        let page = page_of(&root, 0);
        let kept: usize = page.shelves.iter().map(|s| s.items.len()).sum();
        assert_eq!(kept, 1);
    }

    #[test]
    fn page_of_only_shows_and_not_found_items_is_empty_data() {
        let root = browse(
            json!([section(
                "S",
                Some("Shelf A"),
                json!([show_item(&id('c')), not_found_album(&id('b'))])
            )]),
            Value::Null,
        );
        assert!(page_of(&root, 0).shelves.is_empty());
    }

    #[test]
    fn page_of_only_shows_is_empty_data() {
        let root = browse(
            json!([
                section("S", Some("Shelf A"), json!([show_item(&id('c'))])),
                section("S", Some("Shelf B"), json!([show_item(&id('d'))]))
            ]),
            Value::Null,
        );
        assert!(page_of(&root, 0).shelves.is_empty());
    }

    #[test]
    fn page_of_only_sub_page_cards_is_empty_data() {
        let root = browse(
            json!([section(
                "BrowseGridSectionData",
                Some("Shelf A"),
                json!([
                    card(&id('a'), "Category 1"),
                    card(&id('b'), "Category 2"),
                    xlink(&id('x'))
                ])
            )]),
            Value::Null,
        );
        assert!(page_of(&root, 0).shelves.is_empty());
    }

    #[test]
    fn page_where_a_playlist_fails_to_build_and_the_rest_is_shows_is_unreadable() {
        let mut broken = playlist_item(&id('a'), "Playlist 1");
        broken["content"]["data"]
            .as_object_mut()
            .unwrap()
            .remove("uri");
        let root = browse(
            json!([section(
                "S",
                Some("Shelf A"),
                json!([broken, show_item(&id('c'))])
            )]),
            Value::Null,
        );
        assert!(matches!(read_page(&root, 0), Reply::Unreadable));
    }

    #[test]
    fn page_item_without_a_readable_kind_is_unreadable_when_nothing_was_kept() {
        let root = browse(
            json!([section(
                "S",
                Some("Shelf A"),
                json!([{"uri": "spotify:x:y"}, show_item(&id('c'))])
            )]),
            Value::Null,
        );
        assert!(matches!(read_page(&root, 0), Reply::Unreadable));
    }

    #[test]
    fn page_playlist_with_empty_owner_name_has_none() {
        let mut item = playlist_item(&id('a'), "Playlist 1");
        item["content"]["data"]["ownerV2"]["data"]["name"] = json!("");
        let root = browse(
            json!([section("S", Some("Shelf A"), json!([item]))]),
            Value::Null,
        );
        let ShelfItem::Playlist(p) = &page_of(&root, 0).shelves[0].items[0] else {
            panic!("not a playlist");
        };
        assert!(p.owner_name.is_none());
    }

    #[test]
    fn page_null_or_empty_sections_is_empty_data() {
        for items in [Value::Null, json!([])] {
            let root = browse(items, Value::Null);
            let page = page_of(&root, 0);
            assert!(page.shelves.is_empty());
            assert!(page.next_offset.is_none());
        }
    }

    #[test]
    fn page_not_found_or_generic_error_is_missing() {
        for typename in ["NotFound", "GenericError"] {
            let root = json!({"__typename": typename});
            assert!(matches!(read_page(&root, 0), Reply::Missing), "{typename}");
        }
    }

    #[test]
    fn page_unexpected_shapes_are_unreadable() {
        let absent = json!({"__typename": "BrowseSectionContainer"});
        let wrong_type =
            json!({"__typename": "BrowseSectionContainer", "sections": {"items": "x"}});
        let other_typename = json!({
            "__typename": "Artist",
            "sections": {"items": [section("S", None, json!([playlist_item(&id('a'), "Playlist 1")]))]}
        });
        for root in [absent, wrong_type, other_typename, json!(null), json!([1])] {
            assert!(matches!(read_page(&root, 0), Reply::Unreadable), "{root}");
        }
    }

    #[test]
    fn page_next_offset_only_above_the_offset_asked() {
        let sections = || {
            json!([section(
                "S",
                Some("Shelf A"),
                json!([playlist_item(&id('a'), "Playlist 1")])
            )])
        };
        assert_eq!(
            page_of(&browse(sections(), json!(10)), 0).next_offset,
            Some(10)
        );
        assert_eq!(
            page_of(&browse(sections(), Value::Null), 0).next_offset,
            None
        );
        assert_eq!(
            page_of(&browse(sections(), json!(10)), 10).next_offset,
            None
        );
        assert_eq!(page_of(&browse(sections(), json!(5)), 10).next_offset, None);
        assert_eq!(
            page_of(&browse(sections(), json!("20")), 10).next_offset,
            None
        );
        assert_eq!(
            page_of(&browse(sections(), json!(20)), 10).next_offset,
            Some(20)
        );
        let mut no_paging = browse(sections(), Value::Null);
        no_paging["sections"]
            .as_object_mut()
            .unwrap()
            .remove("pagingInfo");
        assert_eq!(page_of(&no_paging, 0).next_offset, None);
    }

    // ---- merge

    #[test]
    fn merge_drops_the_dj_playlist() {
        let pages = vec![Page {
            shelves: vec![shelf(
                "Shelf A",
                vec![
                    playlist_shelf_item(DJ_PLAYLIST),
                    playlist_shelf_item(&id('a')),
                ],
            )],
            next_offset: None,
        }];
        let merged = merge_pages(pages);
        let ids: Vec<_> = merged[0].items.iter().map(item_id).collect();
        assert_eq!(ids, [id('a')]);
    }

    #[test]
    fn merge_drops_duplicates_across_pages_and_empty_shelves_keeping_order() {
        let pages = vec![
            Page {
                shelves: vec![
                    shelf(
                        "Shelf A",
                        vec![playlist_shelf_item(&id('a')), playlist_shelf_item(&id('b'))],
                    ),
                    shelf("Shelf B", vec![playlist_shelf_item(&id('c'))]),
                ],
                next_offset: Some(10),
            },
            Page {
                shelves: vec![
                    shelf(
                        "Shelf C",
                        vec![playlist_shelf_item(&id('b')), playlist_shelf_item(&id('d'))],
                    ),
                    shelf(
                        "Shelf D",
                        vec![playlist_shelf_item(&id('a')), playlist_shelf_item(&id('c'))],
                    ),
                    shelf("Shelf E", vec![playlist_shelf_item(DJ_PLAYLIST)]),
                    shelf("Shelf F", vec![playlist_shelf_item(&id('e'))]),
                ],
                next_offset: None,
            },
        ];
        let merged = merge_pages(pages);
        let titles: Vec<_> = merged.iter().map(|s| s.title.clone()).collect();
        assert_eq!(titles, ["Shelf A", "Shelf B", "Shelf C", "Shelf F"]);
        let ids: Vec<Vec<_>> = merged
            .iter()
            .map(|s| s.items.iter().map(item_id).collect())
            .collect();
        assert_eq!(
            ids,
            [
                vec![id('a'), id('b')],
                vec![id('c')],
                vec![id('d')],
                vec![id('e')]
            ]
        );
    }

    #[test]
    fn merge_drops_a_repeat_inside_one_shelf() {
        let pages = vec![Page {
            shelves: vec![shelf(
                "Shelf A",
                vec![
                    playlist_shelf_item(&id('a')),
                    playlist_shelf_item(&id('b')),
                    playlist_shelf_item(&id('a')),
                ],
            )],
            next_offset: None,
        }];
        let merged = merge_pages(pages);
        let ids: Vec<_> = merged[0].items.iter().map(item_id).collect();
        assert_eq!(ids, [id('a'), id('b')]);
    }

    #[test]
    fn merge_keeps_an_album_and_a_playlist_with_the_same_id() {
        let album = ShelfItem::Album(Album {
            id: Some(id('a')),
            title: "Album 1".into(),
            artists: Vec::new(),
            artist_ids: Vec::new(),
            year: String::new(),
            cover_url: None,
            url: None,
            tracks: None,
            added_at: None,
            total_tracks: None,
        });
        let pages = vec![Page {
            shelves: vec![shelf("Shelf A", vec![playlist_shelf_item(&id('a')), album])],
            next_offset: None,
        }];
        assert_eq!(merge_pages(pages)[0].items.len(), 2);
    }
}
