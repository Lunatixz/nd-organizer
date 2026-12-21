// Lidarr API client: album lookup, monitored check, and AlbumSearch trigger.
//
// Used by `lidarrForceSearchIncomplete`: only triggers a search when the artist
// AND album are both monitored in Lidarr and Lidarr lists more tracks than are
// present locally (i.e. the album is genuinely incomplete).

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LidarrAlbum {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub artist_id: i64,
    pub monitored: bool,
    pub artist_monitored: bool,
    /// Lidarr's expected track count for the album, if known.
    pub track_count: Option<i64>,
}

/// Extract an album from a Lidarr AlbumResource JSON object (pure, testable).
pub fn parse_album(val: &Value) -> Option<LidarrAlbum> {
    let id = val.get("id")?.as_i64()?;
    let title = val.get("title")?.as_str()?.to_string();
    let monitored = val
        .get("monitored")
        .and_then(|m| m.as_bool())
        .unwrap_or(false);
    let artist = val
        .get("artist")
        .and_then(|a| a.get("artistName"))
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let artist_id = val
        .get("artistId")
        .or_else(|| val.get("artist").and_then(|a| a.get("id")))
        .and_then(|i| i.as_i64())
        .unwrap_or(0);
    let artist_monitored = val
        .get("artist")
        .and_then(|a| a.get("monitored"))
        .and_then(|m| m.as_bool())
        .unwrap_or(false);
    let track_count = val
        .get("statistics")
        .and_then(|s| s.get("trackCount"))
        .and_then(|t| t.as_i64());
    Some(LidarrAlbum {
        id,
        title,
        artist,
        artist_id,
        monitored,
        artist_monitored,
        track_count,
    })
}

/// Read a cached find_album entry. The cache holds the RAW Lidarr payload
/// (nested artist object, artistId). Entries from older versions cached the
/// flat struct instead — those parse with artist_id=0 and are rejected so the
/// caller falls through to a live lookup. Null = cached "not found".
pub fn parse_cached_album(val: &Value) -> Option<LidarrAlbum> {
    if val.is_null() {
        return None;
    }
    let a = parse_album(val)?;
    if a.id > 0 && a.artist_id > 0 {
        Some(a)
    } else {
        None
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Lidarr's own single/EP entry for a track: canonical artist name, single
/// title, release year. Used to label the Singles bucket from Lidarr instead
/// of plucking a label from the parent album's tag meta.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LidarrSingle {
    pub title: String,
    pub artist: String,
    pub year: Option<u32>,
}

/// Pure match: an album resource is THE single for (artist, title) when the
/// title matches exactly, the artist matches, and the type is single/EP
/// (albumType absent is accepted - some payloads omit it). An album with the
/// same title is rejected: that is the plucked parent-album case.
pub fn parse_single(val: &Value, artist: &str, title: &str) -> Option<LidarrSingle> {
    let t = val.get("title")?.as_str()?;
    if !t.eq_ignore_ascii_case(title.trim()) {
        return None;
    }
    let album_type = val.get("albumType").and_then(|a| a.as_str()).unwrap_or("");
    if !(album_type.is_empty()
        || album_type.eq_ignore_ascii_case("single")
        || album_type.eq_ignore_ascii_case("ep"))
    {
        return None;
    }
    let a = val.pointer("/artist/artistName")?.as_str()?;
    if !a.eq_ignore_ascii_case(artist.trim()) {
        return None;
    }
    let year = val
        .get("releaseDate")
        .and_then(|d| d.as_str())
        .and_then(|d| d.get(..4))
        .and_then(|y| y.parse::<u32>().ok())
        .filter(|y| (1000..=2999).contains(y));
    Some(LidarrSingle {
        title: t.to_string(),
        artist: a.to_string(),
        year,
    })
}

/// Pure decision for the "add it to Lidarr" half of the incomplete-album
/// flow: Lidarr knows the album but doesn't monitor it, the artist is
/// monitored (pausing an artist is the user's call), and Lidarr's own track
/// count shows the local copy missing at least one track. One-time
/// activation — afterwards the monitored path (`incomplete_monitored`)
/// takes over.
pub fn should_monitor_incomplete(
    track_count: Option<i64>,
    local_tracks: usize,
    monitored: bool,
    artist_monitored: bool,
) -> bool {
    artist_monitored
        && !monitored
        && track_count.is_some_and(|tc| tc > local_tracks as i64)
}

#[cfg(target_arch = "wasm32")]
pub mod host_lidarr {
    use crate::config::Config;
    use std::collections::HashMap;

    use nd_pdk::host;

    use super::*;

    fn headers_with_key(cfg: &Config) -> HashMap<String, String> {
        let mut h = HashMap::new();
        h.insert("X-Api-Key".to_string(), cfg.lidarr_api_key.clone());
        h
    }

    fn base_url(cfg: &Config) -> String {
        crate::wasm::resolve_url_base(
            "lidarr",
            cfg.lidarr_url.trim_end_matches('/'),
            "/api/v1/system/status",
            &headers_with_key(cfg),
        )
    }

    /// Circuit-aware HTTP send. Distinguishes OFFLINE (transport failure / no
    /// response / 5xx) from a live API that just returned no data (4xx/404):
    /// only offline trips the circuit. 2xx clears it.
    fn lidarr_send(
        cfg: &Config,
        method: &str,
        url: String,
        body: Vec<u8>,
    ) -> Result<Option<host::http::HTTPResponse>, String> {
        if !crate::net::circuit_probe(
            "lidarr",
            &format!("{}/api/v1/system/status", base_url(cfg)),
            &headers_with_key(cfg),
            5_000,
        ) {
            return Err("Lidarr offline (cooldown)".into());
        }
        let mut headers = headers_with_key(cfg);
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        let req = host::http::HTTPRequest {
            method: method.into(),
            url,
            headers,
            no_follow_redirects: false,
            body,
            timeout_ms: 8_000,
        };
        match host::http::send(req) {
            Ok(Some(resp)) if (200..300).contains(&resp.status_code) => {
                crate::net::circuit_clear("lidarr");
                Ok(Some(resp))
            }
            Ok(Some(resp)) if resp.status_code >= 500 => {
                crate::net::circuit_mark_failed("lidarr");
                Ok(Some(resp))
            }
            Ok(other) => Ok(other), // 4xx / 404 / 401 -> live API, no data
            Err(e) => {
                crate::net::circuit_mark_failed("lidarr");
                Err(e.to_string())
            }
        }
    }

    /// Find a Lidarr album by title+artist. Cached for 24h (including "not
    /// found"). Fetches the album detail for the track count when the lookup
    /// does not include statistics.
    pub fn find_album(cfg: &Config, album: &str, artist: &str) -> Option<LidarrAlbum> {
        if cfg.lidarr_url.trim().is_empty() || cfg.lidarr_api_key.trim().is_empty() {
            return None;
        }
        let cache_key = format!(
            "lidarr-album:{}|{}",
            artist.to_lowercase(),
            album.to_lowercase()
        );
        if let Ok(Some(v)) = crate::store::kv().get(&cache_key) {
            if let Ok(val) = serde_json::from_slice::<Value>(&v) {
                if val.is_null() {
                    return None; // cached "not found"
                }
                if let Some(a) = parse_cached_album(&val) {
                    return Some(a);
                }
                // legacy flat-struct entry (artist_id=0): re-lookup below
            }
        }
        let base = base_url(cfg);
        let url = format!(
            "{base}/api/v1/album/lookup?term={}",
            url_encode(&format!("{artist} {album}"))
        );
        let mut found: Option<(LidarrAlbum, Value)> = match lidarr_send(cfg, "GET", url, vec![]) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                let body = String::from_utf8_lossy(&resp.body).into_owned();
                serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                    .and_then(|items| {
                        items.iter().find_map(|it| {
                            let a = parse_album(it)?;
                            if a.title.eq_ignore_ascii_case(album)
                                && a.artist.eq_ignore_ascii_case(artist)
                            {
                                Some((a, it.clone()))
                            } else {
                                None
                            }
                        })
                    })
            }
            _ => None,
        };
        // If the lookup lacks statistics, fetch the album detail for the count.
        if let Some((a, _)) = &found {
            if a.track_count.is_none() {
                let url = format!("{base}/api/v1/album/{}", a.id);
                if let Ok(Some(resp)) = lidarr_send(cfg, "GET", url, vec![]) {
                    if resp.status_code == 200 {
                        if let Ok(v) = serde_json::from_slice::<Value>(&resp.body) {
                            if let Some(mut a2) = parse_album(&v) {
                                a2.track_count = v
                                    .get("statistics")
                                    .and_then(|s| s.get("trackCount"))
                                    .and_then(|t| t.as_i64())
                                    .or(a.track_count);
                                // Cache the raw detail payload (full artist object).
                                found = Some((a2, v));
                            }
                        }
                    }
                }
            }
        }
        // Cache the RAW Lidarr payload — parse_album on the flat struct loses
        // artist/artist_id (nested fields), which used to send artistIds:[0].
        let cached = match &found {
            Some((_, raw)) => raw.clone(),
            None => Value::Null,
        };
        let _ = crate::store::kv().set_with_ttl(&cache_key, cached.to_string().into_bytes(), 86_400);
        found.map(|(a, _)| a)
    }

    /// Lidarr's single/EP for (artist, track title), when the artist is
    /// tracked there. Cached 24h including "not found". Used to label the
    /// Singles bucket with Lidarr's canonical entry instead of the parent
    /// album's tag meta.
    pub fn find_single(cfg: &Config, artist: &str, title: &str) -> Option<LidarrSingle> {
        if cfg.lidarr_url.trim().is_empty()
            || cfg.lidarr_api_key.trim().is_empty()
            || artist.trim().is_empty()
            || title.trim().is_empty()
            || !artist_tracked(cfg, artist)
        {
            return None;
        }
        crate::net::cached(
            &format!(
                "lidarr-single:{}|{}",
                artist.to_lowercase(),
                title.to_lowercase()
            ),
            86_400,
            || {
                let base = base_url(cfg);
                let url = format!(
                    "{base}/api/v1/album/lookup?term={}",
                    url_encode(&format!("{artist} {title}"))
                );
                let found = match lidarr_send(cfg, "GET", url, vec![]) {
                    Ok(Some(resp)) if resp.status_code == 200 => {
                        serde_json::from_str::<Value>(&String::from_utf8_lossy(&resp.body))
                            .ok()
                            .and_then(|v| v.as_array().cloned())
                            .and_then(|items| {
                                items.iter().find_map(|it| parse_single(it, artist, title))
                            })
                    }
                    _ => None,
                };
                Some(found)
            },
        )
        .flatten()
    }

    /// Look up a Lidarr album's user rating (0.0-5.0) for the track's parent
    /// album. Returns None when Lidarr isn't configured, the album isn't found,
    /// or it has no rating. Used to seed initial star ratings.
    pub fn album_rating(cfg: &Config, album: &str, artist: &str) -> Option<f64> {
        let album = find_album(cfg, album, artist)?;
        if album.id <= 0 {
            return None;
        }
        let base = base_url(cfg);
        let url = format!("{base}/api/v1/album/{}", album.id);
        match lidarr_send(cfg, "GET", url, vec![]) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                let Ok(v) = serde_json::from_slice::<Value>(&resp.body) else {
                    return None;
                };
                v.pointer("/ratings/value")
                    .and_then(|r| r.as_f64())
                    .filter(|r| *r > 0.0)
            }
            _ => None,
        }
    }

    /// Look up a Lidarr track's user rating (0.0-5.0). Returns None when Lidarr
    /// isn't configured or the track/rating isn't found.
    pub fn track_rating(cfg: &Config, album: &str, artist: &str, title: &str) -> Option<f64> {
        let album = find_album(cfg, album, artist)?;
        if album.id <= 0 {
            return None;
        }
        let base = base_url(cfg);
        let url = format!("{base}/api/v1/track?albumId={}", album.id);
        match lidarr_send(cfg, "GET", url, vec![]) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                let Ok(v) = serde_json::from_slice::<Value>(&resp.body) else {
                    return None;
                };
                v.as_array()
                    .and_then(|arr| {
                        arr.iter().find(|t| {
                            t.get("title")
                                .and_then(|t| t.as_str())
                                .map(|t| t.eq_ignore_ascii_case(title))
                                .unwrap_or(false)
                        })
                    })
                    .and_then(|t| t.pointer("/ratings/value").and_then(|r| r.as_f64()))
                    .filter(|r| *r > 0.0)
            }
            _ => None,
        }
    }

    /// True when the album is incomplete AND both the artist and album are
    /// monitored in Lidarr. Returns the Lidarr album id when a search should run.
    pub fn incomplete_monitored(
        cfg: &Config,
        local_track_count: usize,
        album: &str,
        artist: &str,
    ) -> Option<i64> {
        if artist.trim().is_empty() || album.trim().is_empty() {
            return None;
        }
        let a = find_album(cfg, album, artist)?;
        if !(a.monitored && a.artist_monitored) {
            crate::log::debug(&format!(
                "Lidarr: '{}' - '{}' not monitored (album={}, artist={})",
                artist, album, a.monitored, a.artist_monitored
            ));
            return None;
        }
        match a.track_count {
            Some(tc) if tc > local_track_count as i64 => {
                let missing = (tc - local_track_count as i64) as usize;
                let half = tc as usize / 2;
                if missing > half && local_track_count >= half {
                    crate::log::debug(&format!(
                        "Lidarr: '{}' - '{}' incomplete ({missing} missing of {tc}, have {local_track_count})",
                        artist, album
                    ));
                    Some(a.id)
                } else {
                    crate::log::debug(&format!(
                        "Lidarr: '{}' - '{}' incomplete ({missing} missing of {tc}) but below threshold",
                        artist, album
                    ));
                    None
                }
            }
            Some(tc) => {
                crate::log::debug(&format!(
                    "Lidarr: '{}' - '{}' complete ({tc} tracks)",
                    artist, album
                ));
                None
            }
            None => {
                crate::log::debug(&format!(
                    "Lidarr: '{}' - '{}' no track count from Lidarr",
                    artist, album
                ));
                None
            }
        }
    }

    /// Is this artist tracked in Lidarr? Cached 10 min so tag-write gating
    /// doesn't hammer Lidarr once per album.
    pub fn artist_tracked(cfg: &Config, artist: &str) -> bool {
        let artist = artist.trim();
        if artist.is_empty()
            || cfg.lidarr_url.trim().is_empty()
            || cfg.lidarr_api_key.trim().is_empty()
        {
            return false;
        }
        crate::net::cached(&format!("lidarr-artist:{}", artist.to_lowercase()), 600, || {
            let base = base_url(cfg);
            let url = format!("{base}/api/v1/artist/search?term={}", url_encode(artist));
            let found = match lidarr_send(cfg, "GET", url, vec![]) {
                Ok(Some(resp)) if resp.status_code == 200 => {
                    let body = String::from_utf8_lossy(&resp.body).into_owned();
                    serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v.as_array().cloned())
                        .map(|items| {
                            items.iter().any(|a| {
                                a.get("artistName")
                                    .and_then(|n| n.as_str())
                                    .map(|n| n.eq_ignore_ascii_case(artist))
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false)
                }
                _ => false,
            };
            Some(found)
        })
        .unwrap_or(false)
    }

    /// Trigger a Lidarr AlbumSearch for the given album id (searches only the
    /// missing tracks).
    pub fn force_search(cfg: &Config, album_id: i64) -> Result<(), String> {
        send_command(cfg, &format!("{{\"name\":\"AlbumSearch\",\"albumIds\":[{album_id}]}}"))
    }

    /// Case B of the incomplete-album flow (see `should_monitor_incomplete`):
    /// returns the Lidarr album id when an unmonitored-but-known album is
    /// missing tracks locally.
    pub fn unmonitored_incomplete(
        cfg: &Config,
        local_tracks: usize,
        album: &str,
        artist: &str,
    ) -> Option<i64> {
        let a = find_album(cfg, album, artist)?;
        if !should_monitor_incomplete(
            a.track_count,
            local_tracks,
            a.monitored,
            a.artist_monitored,
        ) {
            crate::log::debug(&format!(
                "Lidarr: '{artist}' - '{album}' not due for monitoring (album={}, artist={}, lidarr_tracks={:?}, local={local_tracks})",
                a.monitored, a.artist_monitored, a.track_count
            ));
            return None;
        }
        Some(a.id)
    }

    /// Turn monitoring on for an album Lidarr knows but doesn't monitor and
    /// run AlbumSearch — the "we add it to Lidarr to download" half of the
    /// cycle (download → import → /unsorted → nd-organizer processes it).
    /// GET→PUT the FULL resource (never partial — a partial PUT could clobber
    /// the record), cascade releases, and flip track monitoring too so the
    /// search has monitored missing tracks to find.
    pub fn monitor_and_search(cfg: &Config, album_id: i64) -> Result<(), String> {
        let base = base_url(cfg);
        let url = format!("{base}/api/v1/album/{album_id}");
        let mut v = match lidarr_send(cfg, "GET", url.clone(), vec![])? {
            Some(resp) if resp.status_code == 200 => {
                serde_json::from_slice::<Value>(&resp.body).map_err(|e| e.to_string())?
            }
            Some(resp) => return Err(format!("Lidarr GET album HTTP {}", resp.status_code)),
            None => return Err("Lidarr GET album: no response".into()),
        };
        v["monitored"] = Value::Bool(true);
        if let Some(rel) = v.get_mut("releases").and_then(|r| r.as_array_mut()) {
            for r in rel {
                r["monitored"] = Value::Bool(true);
            }
        }
        match lidarr_send(cfg, "PUT", url, v.to_string().into_bytes())? {
            Some(resp) if (200..300).contains(&resp.status_code) => {}
            Some(resp) => return Err(format!("Lidarr PUT album HTTP {}", resp.status_code)),
            None => return Err("Lidarr PUT album: no response".into()),
        }
        // AlbumSearch works off monitored tracks — flip the album's
        // unmonitored tracks via /api/v1/track/monitor (PUT /api/v1/track/{id}
        // returns HTTP 405 Allow: GET in Lidarr).
        let turl = format!("{base}/api/v1/track?albumId={album_id}");
        if let Some(resp) = lidarr_send(cfg, "GET", turl, vec![])? {
            if resp.status_code == 200 {
                if let Ok(tracks) = serde_json::from_slice::<Vec<Value>>(&resp.body) {
                    let tids: Vec<i64> = tracks
                        .iter()
                        .filter(|t| t.get("monitored").and_then(|m| m.as_bool()) == Some(false))
                        .filter_map(|t| t.get("id").and_then(|i| i.as_i64()))
                        .collect();
                    if !tids.is_empty() {
                        let body = serde_json::json!({"trackIds": tids, "monitored": true})
                            .to_string()
                            .into_bytes();
                        let _ = lidarr_send(cfg, "PUT", format!("{base}/api/v1/track/monitor"), body)?;
                    }
                }
            }
        }
        force_search(cfg, album_id)
    }

    /// Tell Lidarr to refresh an artist so its file paths stay in sync after the
    /// organizer moves files. Only meaningful for artists Lidarr tracks.
    pub fn refresh_artist(cfg: &Config, artist_id: i64) -> Result<(), String> {
        send_command(cfg, &format!("{{\"name\":\"RefreshArtist\",\"artistIds\":[{artist_id}]}}"))
    }

    /// POST a command body to Lidarr's /api/v1/command endpoint.
    fn send_command(cfg: &Config, body: &str) -> Result<(), String> {
        let base = base_url(cfg);
        match lidarr_send(cfg, "POST", format!("{base}/api/v1/command"), body.as_bytes().to_vec()) {
            Ok(Some(resp)) if resp.status_code < 300 => Ok(()),
            Ok(Some(resp)) => Err(format!("Lidarr command returned HTTP {}", resp.status_code)),
            Ok(None) => Err("no response".into()),
            Err(e) => Err(e),
        }
    }

    /// Write a user rating (0.0-5.0) to a Lidarr album. Requires the album
    /// id (from `find_album`). Best-effort — never fails the run.
    pub fn set_album_rating(cfg: &Config, album_id: i64, rating: f64) -> Result<(), String> {
        let base = base_url(cfg);
        let url = format!("{base}/api/v1/album/{album_id}");
        // Lidarr PUTs expect the FULL resource: fetch current, inject the
        // rating, PUT it back (partial {"ratings":...} bodies are rejected —
        // observed live as HTTP 405/409; they can also wipe sibling fields).
        let mut body = match lidarr_send(cfg, "GET", url.clone(), vec![]) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                serde_json::from_slice::<Value>(&resp.body)
                    .map_err(|e| format!("bad album body: {e}"))?
            }
            Ok(Some(resp)) => {
                return Err(format!(
                    "GET album before setRating returned HTTP {}",
                    resp.status_code
                ))
            }
            Ok(None) => return Err("no response".into()),
            Err(e) => return Err(e),
        };
        body["ratings"]["value"] = serde_json::json!((rating * 10.0).round() / 10.0);
        match lidarr_send(cfg, "PUT", url, body.to_string().into_bytes()) {
            Ok(Some(resp)) if resp.status_code < 300 => Ok(()),
            Ok(Some(resp)) => Err(format!("Lidarr setRating returned HTTP {}", resp.status_code)),
            Ok(None) => Err("no response".into()),
            Err(e) => Err(e),
        }
    }

    /// Write a user rating (0.0-5.0) to a Lidarr track. Looks up the track
    /// by album + title, then PUTs the rating. Best-effort — never fails the
    /// run. Returns the track id on success.
    pub fn set_track_rating(
        cfg: &Config,
        album: &str,
        artist: &str,
        title: &str,
        rating: f64,
    ) -> Result<Option<i64>, String> {
        let Some(a) = find_album(cfg, album, artist) else {
            return Ok(None);
        };
        if a.id <= 0 {
            return Ok(None);
        }
        let base = base_url(cfg);
        let url = format!("{base}/api/v1/track?albumId={}", a.id);
        let tracks = match lidarr_send(cfg, "GET", url, vec![]) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                serde_json::from_slice::<Value>(&resp.body)
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default()
            }
            _ => return Ok(None),
        };
        let track = tracks.iter().find(|t| {
            t.get("title")
                .and_then(|t| t.as_str())
                .map(|t| t.eq_ignore_ascii_case(title))
                .unwrap_or(false)
        });
        let track_id = match track.and_then(|t| t.get("id")).and_then(|id| id.as_i64()) {
            Some(id) => id,
            None => return Ok(None),
        };
        // Full resource (already in hand from the list GET above): PUT expects
        // the whole track — partial {"ratings":...} bodies are rejected
        // (observed live as HTTP 405/409).
        let mut body = track
            .cloned()
            .unwrap_or_else(|| serde_json::json!({ "id": track_id }));
        body["ratings"]["value"] = serde_json::json!((rating * 10.0).round() / 10.0);
        let put_url = format!("{base}/api/v1/track/{track_id}");
        match lidarr_send(cfg, "PUT", put_url, body.to_string().into_bytes()) {
            Ok(Some(resp)) if resp.status_code < 300 => Ok(Some(track_id)),
            // Lidarr /api/v1/track/{id} is read-only (Allow: GET -> HTTP 405).
            Ok(Some(resp)) if resp.status_code == 405 => Ok(None),
            Ok(Some(resp)) => Err(format!("Lidarr track setRating returned HTTP {}", resp.status_code)),
            Ok(None) => Err("no response".into()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn monitor_incomplete_decision_matrix() {
        // Artist monitored + album unmonitored + Lidarr has more tracks -> act.
        assert!(should_monitor_incomplete(Some(12), 9, false, true));
        // Any missing track counts for the one-time activation.
        assert!(should_monitor_incomplete(Some(12), 11, false, true));
        // Already monitored -> the incomplete_monitored path owns it.
        assert!(!should_monitor_incomplete(Some(12), 9, true, true));
        // Paused artist -> user's decision, don't touch.
        assert!(!should_monitor_incomplete(Some(12), 9, false, false));
        // Complete locally / unknown count -> nothing to download.
        assert!(!should_monitor_incomplete(Some(12), 12, false, true));
        assert!(!should_monitor_incomplete(None, 3, false, true));
    }

    #[test]
    fn parses_album_resource() {
        let v = json!({
            "id": 42,
            "title": "The Wall",
            "monitored": true,
            "artistId": 99,
            "artist": { "id": 99, "artistName": "Pink Floyd", "monitored": true },
            "statistics": { "trackCount": 26 }
        });
        let a = parse_album(&v).unwrap();
        assert_eq!(a.id, 42);
        assert_eq!(a.title, "The Wall");
        assert_eq!(a.artist, "Pink Floyd");
        assert_eq!(a.artist_id, 99);
        assert!(a.monitored && a.artist_monitored);
        assert_eq!(a.track_count, Some(26));
    }

    #[test]
    fn cached_raw_roundtrips_but_legacy_flat_struct_is_rejected() {
        let raw = json!({
            "id": 42,
            "title": "The Wall",
            "monitored": true,
            "artistId": 99,
            "artist": { "id": 99, "artistName": "Pink Floyd", "monitored": true },
            "statistics": { "trackCount": 26 }
        });
        let a = parse_cached_album(&raw).unwrap();
        assert_eq!(a.artist, "Pink Floyd");
        assert_eq!(a.artist_id, 99);

        // What the old cache write (serde of the flat struct) produced:
        let legacy = serde_json::to_value(LidarrAlbum {
            id: 42,
            title: "The Wall".into(),
            artist: "Pink Floyd".into(),
            artist_id: 99,
            monitored: true,
            artist_monitored: true,
            track_count: Some(26),
        })
        .unwrap();
        // Flat `artist_id` key + string `artist` → parse gives artist_id=0 →
        // rejected, so callers fall through to a live lookup instead of
        // sending artistIds:[0].
        assert!(parse_cached_album(&legacy).is_none());
        // Null = cached "not found".
        assert!(parse_cached_album(&Value::Null).is_none());
    }

    #[test]
    fn parses_unmonitored_and_missing_stats() {
        let v = json!({
            "id": 7,
            "title": "EP",
            "monitored": false,
            "artist": { "id": 12, "artistName": "Someone", "monitored": true }
        });
        let a = parse_album(&v).unwrap();
        assert!(!a.monitored);
        assert_eq!(a.track_count, None);
        // artistId falls back to artist.id.
        assert_eq!(a.artist_id, 12);
    }

    #[test]
    fn url_encodes_query() {
        assert_eq!(
            url_encode("Pink Floyd The Wall"),
            "Pink%20Floyd%20The%20Wall"
        );
        assert_eq!(url_encode("a&b=c"), "a%26b%3Dc");
    }

    #[test]
    fn parses_lidarr_single() {
        let v = json!({
            "title": "Crazy",
            "albumType": "single",
            "releaseDate": "1991-09-12",
            "artist": { "artistName": "Gnarls Barkley" }
        });
        let s = parse_single(&v, "Gnarls Barkley", "crazy").unwrap();
        assert_eq!(s.title, "Crazy");
        assert_eq!(s.artist, "Gnarls Barkley");
        assert_eq!(s.year, Some(1991));
    }

    #[test]
    fn single_match_rejects_album_wrong_title_and_wrong_artist() {
        let album = json!({
            "title": "Crazy",
            "albumType": "album",
            "artist": { "artistName": "Gnarls Barkley" }
        });
        assert!(parse_single(&album, "Gnarls Barkley", "Crazy").is_none());
        let wrong_title = json!({
            "title": "Crazy (Live)",
            "albumType": "single",
            "artist": { "artistName": "Gnarls Barkley" }
        });
        assert!(parse_single(&wrong_title, "Gnarls Barkley", "Crazy").is_none());
        let wrong_artist = json!({
            "title": "Crazy",
            "albumType": "single",
            "artist": { "artistName": "Someone Else" }
        });
        assert!(parse_single(&wrong_artist, "Gnarls Barkley", "Crazy").is_none());
        // Missing albumType/releaseDate: still a match, no year.
        let bare = json!({ "title": "Hurt", "artist": { "artistName": "Johnny Cash" } });
        let s = parse_single(&bare, "johnny cash", "Hurt").unwrap();
        assert_eq!(s.year, None);
    }
}

