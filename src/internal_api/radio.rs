//! The two radio calls: the seed call (a radio playlist for a track, album or artist) and the
//! station call (tracks for a playlist), each with a pure parser and a pure seed check.

use std::collections::HashSet;

use librespot_core::{Session, SpotifyUri};
use log::{debug, warn};
use serde_json::Value;

use super::error::{InternalError, classify};

/// Tracks asked of one station call.
const STATION_COUNT: usize = 50;

/// Whether `uri` is a seed the radio calls can send (librespot accepts the uri).
#[cfg_attr(not(test), allow(dead_code))]
pub fn seed_is_valid(uri: &str) -> bool {
    SpotifyUri::from_uri(uri).is_ok()
}

/// The part of `uri` after `prefix` when it is exactly a 22-character base62 id.
fn id_after<'a>(uri: &'a str, prefix: &str) -> Option<&'a str> {
    let id = uri.strip_prefix(prefix)?;
    (id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(id)
}

/// Read a body as a JSON object: empty or not JSON is transient, another top level is a
/// protocol change.
fn object(body: &[u8], what: &str) -> Result<serde_json::Map<String, Value>, InternalError> {
    if body.is_empty() {
        return Err(InternalError::Transient(format!("{what}: empty body")));
    }
    let value = serde_json::from_slice::<Value>(body)
        .map_err(|e| InternalError::Transient(format!("{what}: not JSON: {e}")))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(InternalError::ProtocolChanged(format!(
            "{what}: top level is not an object"
        ))),
    }
}

/// The id of the radio playlist the seed call's reply names, if any.
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse_seed_reply(body: &[u8]) -> Result<Option<String>, InternalError> {
    let map = object(body, "radio seed reply")?;
    let items = match map.get("mediaItems") {
        None => return Ok(None),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(InternalError::ProtocolChanged(
                "radio seed reply: mediaItems is not an array".into(),
            ));
        }
    };
    let uri_of = |item: &Value| item.get("uri").and_then(Value::as_str).map(str::to_owned);
    if let Some(id) = items
        .iter()
        .filter_map(|item| item.get("uri").and_then(Value::as_str))
        .find_map(|uri| id_after(uri, "spotify:playlist:"))
    {
        return Ok(Some(id.to_owned()));
    }
    if let Some(first) = items.first() {
        warn!(
            "radio seed reply names no playlist, first uri: {}",
            uri_of(first).unwrap_or_else(|| "(none)".into())
        );
    }
    Ok(None)
}

/// The track uris of a station reply, in order, duplicates dropped.
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse_station_reply(body: &[u8]) -> Result<Vec<String>, InternalError> {
    let map = object(body, "radio station reply")?;
    let tracks = match map.get("tracks") {
        None => return Ok(Vec::new()),
        Some(Value::Array(tracks)) => tracks,
        Some(_) => {
            return Err(InternalError::ProtocolChanged(
                "radio station reply: tracks is not an array".into(),
            ));
        }
    };
    let mut seen = HashSet::new();
    Ok(tracks
        .iter()
        .filter_map(|track| track.get("uri").and_then(Value::as_str))
        .filter(|uri| id_after(uri, "spotify:track:").is_some())
        .filter(|uri| seen.insert(*uri))
        .map(str::to_owned)
        .collect())
}

/// The radio playlist id for a seed uri, `None` when the reply names none. A seed that does
/// not parse does not exist.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn radio_playlist(
    session: Session,
    seed_uri: String,
) -> Result<Option<String>, InternalError> {
    debug!("radio seed call");
    let uri = SpotifyUri::from_uri(&seed_uri).map_err(|_| InternalError::NotFound)?;
    let bytes = session
        .spclient()
        .get_radio_for_track(&uri)
        .await
        .map_err(|e| classify(&e))?;
    parse_seed_reply(&bytes)
}

/// The track uris of the station of a playlist.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn station(session: Session, playlist_uri: String) -> Result<Vec<String>, InternalError> {
    debug!("radio station call");
    let bytes = session
        .spclient()
        .get_apollo_station(
            "stations",
            &playlist_uri,
            Some(STATION_COUNT),
            Vec::new(),
            false,
        )
        .await
        .map_err(|e| classify(&e))?;
    parse_station_reply(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACK_SEED: &[u8] =
        br#"{"total":1,"mediaItems":[{"uri":"spotify:playlist:37i9dQZF1E8UJ1xRHXd2z2"}]}"#;
    const PLAYLIST_SEED: &[u8] = br#"{"total": 1,"mediaItems": [{"uri": "spotify:station:playlist:37i9dQZF1DXcBWIGoYBM5M"}]}"#;
    const ID: &str = "37i9dQZF1E8UJ1xRHXd2z2";

    fn t(body: &[u8]) -> Result<Option<String>, InternalError> {
        parse_seed_reply(body)
    }

    #[test]
    fn seed_track_body_gives_the_id() {
        assert_eq!(t(TRACK_SEED).unwrap(), Some(ID.into()));
    }

    #[test]
    fn seed_station_uri_body_gives_none() {
        assert_eq!(t(PLAYLIST_SEED).unwrap(), None);
    }

    #[test]
    fn seed_object_without_media_items_gives_none() {
        assert_eq!(t(b"{}").unwrap(), None);
    }

    #[test]
    fn seed_empty_list_gives_none() {
        assert_eq!(t(br#"{"total":0,"mediaItems":[]}"#).unwrap(), None);
    }

    #[test]
    fn seed_empty_body_is_transient() {
        assert!(matches!(t(b""), Err(InternalError::Transient(_))));
    }

    #[test]
    fn seed_not_json_is_transient() {
        assert!(matches!(t(b"<html>"), Err(InternalError::Transient(_))));
    }

    #[test]
    fn seed_array_top_level_is_protocol_changed() {
        assert!(matches!(t(b"[]"), Err(InternalError::ProtocolChanged(_))));
    }

    #[test]
    fn seed_media_items_of_wrong_type_is_protocol_changed() {
        assert!(matches!(
            t(br#"{"mediaItems":3}"#),
            Err(InternalError::ProtocolChanged(_))
        ));
    }

    #[test]
    fn seed_total_zero_with_a_playlist_item_is_used() {
        let body =
            br#"{"total":0,"mediaItems":[{"uri":"spotify:playlist:37i9dQZF1E8UJ1xRHXd2z2"}]}"#;
        assert_eq!(t(body).unwrap(), Some(ID.into()));
    }

    #[test]
    fn seed_playlist_as_second_item_is_taken() {
        let body = br#"{"mediaItems":[{"uri":"spotify:station:playlist:37i9dQZF1DXcBWIGoYBM5M"},{"uri":"spotify:playlist:37i9dQZF1E8UJ1xRHXd2z2"}]}"#;
        assert_eq!(t(body).unwrap(), Some(ID.into()));
    }

    #[test]
    fn seed_user_playlist_form_is_not_taken() {
        let body = br#"{"mediaItems":[{"uri":"spotify:user:u:playlist:37i9dQZF1E8UJ1xRHXd2z2"}]}"#;
        assert_eq!(t(body).unwrap(), None);
    }

    #[test]
    fn seed_id_of_21_characters_is_not_taken() {
        let body = br#"{"mediaItems":[{"uri":"spotify:playlist:37i9dQZF1E8UJ1xRHXd2z"}]}"#;
        assert_eq!(t(body).unwrap(), None);
    }

    #[test]
    fn seed_id_of_23_characters_or_with_bad_characters_is_not_taken() {
        let long = br#"{"mediaItems":[{"uri":"spotify:playlist:37i9dQZF1E8UJ1xRHXd2z2x"}]}"#;
        assert_eq!(t(long).unwrap(), None);
        let bad = br#"{"mediaItems":[{"uri":"spotify:playlist:37i9dQZF1E8UJ1xRHXd2-2"}]}"#;
        assert_eq!(t(bad).unwrap(), None);
    }

    #[test]
    fn seed_items_without_a_uri_are_skipped() {
        let body = br#"{"mediaItems":[3,{"x":1},{"uri":5},{"uri":"spotify:playlist:37i9dQZF1E8UJ1xRHXd2z2"}]}"#;
        assert_eq!(t(body).unwrap(), Some(ID.into()));
    }

    const STATION: &[u8] = br#"{"title":"Some Playlist","uri":"spotify:station:playlist:37i9dQZF1DXcBWIGoYBM5M","seeds":[],"next_page_url":"hm://radio-router/v3/tracks/x","tracks":[
        {"uri":"spotify:track:4uLU6hMCjMI75M1A2tKUQC","name":"a","metadata":{}},
        {"uri":"spotify:track:4uLU6hMCjMI75M1A2tKUQC","name":"a again"},
        {"uri":"spotify:episode:2rKMiQw2A58GL5ZHH8jfHo","name":"ep"},
        {"uri":"spotify:track:0OdUWJ0sBjDrqHygGUXeCF","name":"b"}]}"#;

    #[test]
    fn station_keeps_order_drops_duplicates_and_non_tracks() {
        assert_eq!(
            parse_station_reply(STATION).unwrap(),
            vec![
                "spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_string(),
                "spotify:track:0OdUWJ0sBjDrqHygGUXeCF".to_string(),
            ]
        );
    }

    #[test]
    fn station_skips_bad_ids_and_odd_entries() {
        let body = br#"{"tracks":[7,{"name":"x"},{"uri":3},{"uri":"spotify:track:short"},{"uri":"spotify:track:4uLU6hMCjMI75M1A2tKUQC"}]}"#;
        assert_eq!(
            parse_station_reply(body).unwrap(),
            vec!["spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_string()]
        );
    }

    #[test]
    fn station_without_tracks_key_is_empty() {
        assert!(parse_station_reply(b"{}").unwrap().is_empty());
    }

    #[test]
    fn station_tracks_of_wrong_type_is_protocol_changed() {
        assert!(matches!(
            parse_station_reply(br#"{"tracks":3}"#),
            Err(InternalError::ProtocolChanged(_))
        ));
    }

    #[test]
    fn station_top_level_array_is_protocol_changed() {
        assert!(matches!(
            parse_station_reply(b"[]"),
            Err(InternalError::ProtocolChanged(_))
        ));
    }

    #[test]
    fn station_empty_and_non_json_are_transient() {
        assert!(matches!(
            parse_station_reply(b""),
            Err(InternalError::Transient(_))
        ));
        assert!(matches!(
            parse_station_reply(b"<html>"),
            Err(InternalError::Transient(_))
        ));
    }

    #[test]
    fn seed_check_accepts_each_item_kind() {
        for uri in [
            "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
            "spotify:album:4uLU6hMCjMI75M1A2tKUQC",
            "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF",
            "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
        ] {
            assert!(seed_is_valid(uri), "{uri}");
        }
    }

    #[test]
    fn seed_check_refuses_what_does_not_parse() {
        for uri in ["", "nonsense", "spotify:track:", "spotify:track:short"] {
            assert!(!seed_is_valid(uri), "{uri}");
        }
    }
}
