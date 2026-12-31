//! Wave: an endless stream of songs close to the current seed.
//!
//! Similar tracks come from Last.fm (cached for several days) and are matched against
//! catalog candidates; when the service is unavailable, local listening signals alone
//! rank what the catalog offers.

use std::collections::{HashMap, HashSet};

use nuvo_contracts::{
    MAX_TRACK_ID_LEN, RankReason, RankedItem, WaveArtist, WaveDescriptor, WavePlanResponse, WaveQuery, WaveRankRequest, WaveRankResponse,
};
use nuvo_store::{StoreError, new_id, tracks};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::canon;
use crate::features;
use crate::keys::{self, TrackKey};
use crate::pmi;
use crate::rank::{DEFAULT_LIMIT, MAX_CANDIDATES, MAX_LIMIT, suppressed};
use crate::rewards;
use crate::savepoint;
use crate::suppress::{HIDDEN_AT, Suppressions};

/// Similar tracks fetched from Last.fm stay fresh for this long.
pub const CACHE_TTL_MS: i64 = 5 * 86_400_000;
/// Empty or partial answers are retried sooner, in case the service had a bad moment.
pub const EMPTY_TTL_MS: i64 = 6 * 3_600_000;
const MAX_IDS: usize = 200;
const MAX_TRACK_QUERIES: usize = 10;
const MAX_ARTIST_QUERIES: usize = 4;
const ARTIST_WINDOW: usize = 4;
const ARTIST_CAP: usize = 2;
const RECENT_AVOID_MS: i64 = 6 * 3_600_000;
const SKIP_WINDOW_MS: i64 = 24 * 3_600_000;
const QUICK_SKIP_MS: i64 = 15_000;
const RECENT_ARTISTS: usize = 3;

fn check_seed(seed_id: &str) -> Result<(), StoreError> {
    if seed_id.is_empty() || seed_id.len() > MAX_TRACK_ID_LEN {
        return Err(StoreError::Invalid(format!("seed id must be 1-{MAX_TRACK_ID_LEN} characters")));
    }
    Ok(())
}

/// Similar tracks and artists fetched for one seed.
pub type WaveCacheEntry = (Vec<WaveDescriptor>, Vec<WaveArtist>);

/// Stored similar tracks and artists for a seed while they are still fresh.
pub fn cached(conn: &Connection, seed_id: &str, now: i64) -> Result<Option<WaveCacheEntry>, StoreError> {
    let row: Option<(String, String, i64)> = conn
        .query_row("SELECT tracks_json, artists_json, fetched_at FROM wave_cache WHERE seed_id = ?1", [seed_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((tracks_json, artists_json, fetched_at)) = row else { return Ok(None) };
    let tracks: Vec<WaveDescriptor> = serde_json::from_str(&tracks_json).unwrap_or_default();
    let artists: Vec<WaveArtist> = serde_json::from_str(&artists_json).unwrap_or_default();
    let ttl = if tracks.is_empty() && artists.is_empty() { EMPTY_TTL_MS } else { CACHE_TTL_MS };
    if now.saturating_sub(fetched_at) >= ttl {
        return Ok(None);
    }
    Ok(Some((tracks, artists)))
}

pub fn store(conn: &Connection, seed_id: &str, tracks: &[WaveDescriptor], artists: &[WaveArtist], now: i64) -> Result<(), StoreError> {
    check_seed(seed_id)?;
    conn.execute(
        "INSERT INTO wave_cache (seed_id, tracks_json, artists_json, fetched_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(seed_id) DO UPDATE SET tracks_json = excluded.tracks_json, artists_json = excluded.artists_json, fetched_at = excluded.fetched_at",
        params![seed_id, serde_json::to_string(tracks)?, serde_json::to_string(artists)?, now],
    )?;
    Ok(())
}

/// Turns stored similar tracks and artists into catalog lookups for the renderer.
pub fn plan(seed_id: &str, tracks: &[WaveDescriptor], artists: &[WaveArtist], cached_hit: bool, source: &str) -> WavePlanResponse {
    let mut queries = Vec::new();
    for item in tracks.iter().filter(|d| !d.artist.trim().is_empty() && !d.title.trim().is_empty()).take(MAX_TRACK_QUERIES) {
        let (artist, title) = (item.artist.trim(), item.title.trim());
        queries.push(WaveQuery {
            query: format!("{artist} {title}"),
            title: title.to_string(),
            artist: artist.to_string(),
            score: item.score,
            kind: "track",
        });
    }
    for artist in artists.iter().filter(|a| !a.name.trim().is_empty()).take(MAX_ARTIST_QUERIES) {
        let name = artist.name.trim();
        queries.push(WaveQuery { query: name.to_string(), title: String::new(), artist: name.to_string(), score: artist.score, kind: "artist" });
    }
    WavePlanResponse { seed_id: seed_id.to_string(), source: source.to_string(), cached: cached_hit, queries, similar_artists: artists.to_vec() }
}

fn validate(req: &WaveRankRequest) -> Result<usize, StoreError> {
    if req.candidates.len() > MAX_CANDIDATES {
        return Err(StoreError::Invalid(format!("at most {MAX_CANDIDATES} candidates")));
    }
    if req.recent.len() > MAX_IDS {
        return Err(StoreError::Invalid(format!("at most {MAX_IDS} recent ids")));
    }
    Ok(req.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT))
}

struct Candidate {
    id: String,
    snapshot: Value,
    key: TrackKey,
    score: f64,
    work_group: usize,
}

fn artist_has_room(chosen_artists: &[String], artist: &str) -> bool {
    if artist.is_empty() {
        return true;
    }
    let window = &chosen_artists[chosen_artists.len().saturating_sub(ARTIST_WINDOW - 1)..];
    window.iter().filter(|a| a.as_str() == artist).count() < ARTIST_CAP
}

fn ids_query(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(args, |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Ranks `candidates` for a Wave seeded by `req.seed`, using cached Last.fm similarities,
/// listening history, likes and skips, and falling back to local features and co-play.
pub fn rank(conn: &Connection, req: &WaveRankRequest, now: i64, _seed: u64) -> Result<WaveRankResponse, StoreError> {
    let limit = validate(req)?;
    savepoint(conn, "wave", || rank_with(conn, req, limit, now))
}

fn rank_with(conn: &Connection, req: &WaveRankRequest, limit: usize, now: i64) -> Result<WaveRankResponse, StoreError> {
    let seed_fields = tracks::upsert(conn, &req.seed, now)?;
    let seed_id = seed_fields.id.clone();
    let mut incoming: Vec<(String, Value)> = Vec::new();
    let mut seen = HashSet::new();
    for snapshot in &req.candidates {
        if let Ok(fields) = tracks::upsert(conn, snapshot, now)
            && seen.insert(fields.id.clone())
        {
            incoming.push((fields.id, snapshot.clone()));
        }
    }
    keys::refresh(conn)?;

    let ids: Vec<String> = incoming.iter().map(|(id, _)| id.clone()).chain(std::iter::once(seed_id.clone())).chain(req.recent.iter().cloned()).collect();
    let key_map = keys::load(conn, &ids)?;
    let Some(seed_key) = key_map.get(&seed_id) else {
        return Ok(WaveRankResponse { batch_id: new_id(), items: Vec::new(), source: "local".into() });
    };

    let stored = cached(conn, &seed_id, now)?;
    let (descriptors, artists, source) = match stored {
        Some((t, a)) if !t.is_empty() || !a.is_empty() => (t, a, "lastfm"),
        _ => (Vec::new(), Vec::new(), "local"),
    };
    let descriptor_keys: Vec<(String, String, f64)> = descriptors
        .iter()
        .map(|d| {
            let c = canon::canon(&d.title, &d.artist);
            (c.work_key, c.artist_key, d.score.clamp(0.0, 1.0))
        })
        .collect();
    let artist_keys: Vec<(String, f64)> = artists
        .iter()
        .map(|a| (canon::artist_key(&a.name), a.score.clamp(0.0, 1.0)))
        .filter(|(name, _)| !name.is_empty())
        .collect();

    let affinity = rewards::affinity(conn, now)?;
    let liked: HashSet<String> = ids_query(conn, "SELECT track_id FROM liked_tracks", [])?.into_iter().collect();
    let liked_artists: HashSet<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT k.artist_key FROM liked_tracks l JOIN track_keys k ON k.track_id = l.track_id WHERE k.artist_key != ''")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let suppressions = Suppressions::load(conn, now)?;
    let blocked: HashSet<&String> = req.recent.iter().chain(std::iter::once(&seed_id)).collect();
    let recent_played: HashSet<String> =
        ids_query(conn, "SELECT DISTINCT track_id FROM play_events WHERE started_at >= ?1 AND started_at <= ?2", params![now - RECENT_AVOID_MS, now])?
            .into_iter()
            .collect();

    // Skips in the last day: the skipped works are excluded and their artists lose weight.
    let mut skipped_rows = conn.prepare(
        "SELECT e.track_id, coalesce(k.artist_key, ''), coalesce(e.context, ''), e.played_ms FROM play_events e
         LEFT JOIN track_keys k ON k.track_id = e.track_id
         WHERE e.started_at >= ?1 AND e.started_at <= ?2 AND e.end_reason IN ('skip', 'next')",
    )?;
    let skipped: Vec<(String, String, String, i64)> = skipped_rows
        .query_map(params![now - SKIP_WINDOW_MS, now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let skipped_ids: Vec<String> = skipped.iter().map(|(id, ..)| id.clone()).collect();
    let skipped_keys = keys::load(conn, &skipped_ids)?;
    let mut skipped_works: HashSet<String> = HashSet::new();
    let mut artist_penalty: HashMap<String, f64> = HashMap::new();
    for (id, artist, context, played_ms) in &skipped {
        let weight = if context == "wave" { 0.35 } else { 0.55 };
        if !artist.is_empty() {
            let entry = artist_penalty.entry(artist.clone()).or_insert(1.0);
            *entry *= weight;
        }
        if *played_ms < QUICK_SKIP_MS
            && let Some(key) = skipped_keys.get(id)
        {
            skipped_works.insert(format!("{}|{}", key.work, key.artist));
        }
    }

    let candidate_ids: Vec<String> = incoming.iter().map(|(id, _)| id.clone()).collect();
    let pmi_map = pmi::compute(conn, std::slice::from_ref(&seed_id), &candidate_ids)?;
    let mut vector_ids = candidate_ids.clone();
    vector_ids.push(seed_id.clone());
    let vectors = features::load(conn, &vector_ids)?;
    let seed_vector = vectors.get(&seed_id);
    let seed_work = format!("{}|{}", seed_key.work, seed_key.artist);

    let total = incoming.len().max(1) as f64;
    let mut candidates: Vec<Candidate> = Vec::new();
    for (index, (id, snapshot)) in incoming.into_iter().enumerate() {
        if blocked.contains(&id) {
            continue;
        }
        let Some(key) = key_map.get(&id).cloned() else { continue };
        let work_id = format!("{}|{}", key.work, key.artist);
        if work_id == seed_work || skipped_works.contains(&work_id) {
            continue;
        }
        let Some(penalty) = suppressions.penalty(&id, &key) else { continue };
        if penalty >= HIDDEN_AT {
            continue;
        }

        let mut external: f64 = 0.0;
        for (work, artist, score) in &descriptor_keys {
            let value = if *work == key.work && *artist == key.artist {
                *score
            } else if *work == key.work {
                0.7 * score
            } else if *artist == key.artist {
                0.3 * score
            } else {
                0.0
            };
            external = external.max(value);
        }
        for (artist, score) in &artist_keys {
            if *artist == key.artist {
                external = external.max(0.45 * score);
            }
        }

        let audio = features::similarity(seed_vector, vectors.get(&id));
        let co_play = pmi_map.get(&seed_id, &id);
        let liked_track = liked.contains(&id);
        let liked_artist = !key.artist.is_empty() && liked_artists.contains(&key.artist);

        let mut score = 1.8 * external
            + 0.45 * co_play
            + 0.35 * audio
            + 0.35 * affinity.track(&id)
            + 0.2 * affinity.artist(&key.artist)
            + 0.12 * (1.0 - index as f64 / total);
        if liked_track {
            score += 0.3;
        }
        if liked_artist {
            score += 0.15;
        }
        // Recently played songs are avoided unless they are liked; the radio order keeps a small say.
        if recent_played.contains(&id) && !liked_track {
            score *= 0.5;
        }
        if let Some(penalty) = artist_penalty.get(&key.artist) {
            score *= penalty;
        }
        score = suppressed(score, penalty);
        if score <= 0.0 {
            continue;
        }
        candidates.push(Candidate { id, snapshot, key, score, work_group: 0 });
    }

    // Group different uploads and versions of one work so a batch never repeats a song.
    let mut group_keys: Vec<String> = Vec::new();
    for c in &mut candidates {
        let work = format!("{}|{}", c.key.work, c.key.artist);
        let group = match group_keys.iter().position(|g| *g == work) {
            Some(i) => i + 1,
            None => {
                group_keys.push(work);
                group_keys.len()
            }
        };
        c.work_group = group;
    }

    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| candidates[b].score.total_cmp(&candidates[a].score).then_with(|| candidates[a].id.cmp(&candidates[b].id)));

    let mut recent_artists: Vec<String> = req
        .recent
        .iter()
        .rev()
        .filter_map(|id| key_map.get(id))
        .map(|k| k.artist.clone())
        .filter(|a| !a.is_empty())
        .take(RECENT_ARTISTS)
        .collect();
    recent_artists.reverse();

    let mut chosen: Vec<usize> = Vec::new();
    let mut chosen_artists: Vec<String> = recent_artists;
    let mut used = vec![false; candidates.len()];
    for relaxed in [false, true] {
        for &i in &order {
            if chosen.len() >= limit {
                break;
            }
            if used[i] {
                continue;
            }
            let c = &candidates[i];
            if chosen.iter().any(|j| candidates[*j].work_group == c.work_group) {
                continue;
            }
            if !relaxed && !artist_has_room(&chosen_artists, &c.key.artist) {
                continue;
            }
            if relaxed && chosen.last().is_some_and(|j| candidates[*j].key.artist == c.key.artist) {
                // As a last resort the same artist may follow itself, but never three in a row.
                if chosen.len() >= 2 && candidates[chosen[chosen.len() - 2]].key.artist == c.key.artist {
                    continue;
                }
            }
            used[i] = true;
            chosen.push(i);
            chosen_artists.push(c.key.artist.clone());
        }
        if chosen.len() >= limit {
            break;
        }
    }

    let seed_title = seed_fields.title.clone();
    let items: Vec<RankedItem> = chosen
        .into_iter()
        .map(|i| {
            let c = &candidates[i];
            let reason = RankReason { kind: "similar", name: Some(seed_title.clone()) };
            RankedItem { track: c.snapshot.clone(), reason }
        })
        .collect();
    Ok(WaveRankResponse { batch_id: new_id(), items, source: source.into() })
}
