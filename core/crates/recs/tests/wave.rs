mod common;

use common::{play, skip, snapshot, track, DAY, NOW};
use nuvo_contracts::{WaveArtist, WaveDescriptor, WaveRankRequest, WaveRankResponse};
use nuvo_recs::{suppress, wave};
use serde_json::{json, Value};

fn seed() -> Value {
    snapshot("seed", "Seed Song", "Seed Artist")
}

fn request(candidates: Vec<Value>) -> WaveRankRequest {
    WaveRankRequest {
        seed: seed(),
        recent: Vec::new(),
        candidates,
        session_id: None,
        limit: None,
        tz_offset_min: None,
    }
}

fn ids(response: &WaveRankResponse) -> Vec<String> {
    response
        .items
        .iter()
        .map(|i| i.track["id"].as_str().unwrap().to_string())
        .collect()
}

fn artists(response: &WaveRankResponse) -> Vec<String> {
    response
        .items
        .iter()
        .map(|i| i.track["artists"][0]["name"].as_str().unwrap().to_string())
        .collect()
}

fn descriptor(title: &str, artist: &str, score: f64) -> WaveDescriptor {
    WaveDescriptor {
        title: title.into(),
        artist: artist.into(),
        score,
        mbid: None,
    }
}

#[test]
fn plan_offers_track_and_artist_queries_and_skips_blanks() {
    let mut tracks: Vec<WaveDescriptor> = (0..12)
        .map(|n| {
            descriptor(
                &format!("Song {n}"),
                &format!("Artist {n}"),
                0.9 - n as f64 * 0.05,
            )
        })
        .collect();
    tracks.insert(0, descriptor("   ", "Blank Title", 0.9));
    tracks.insert(1, descriptor("Blank Artist", "  ", 0.9));
    let artists: Vec<WaveArtist> = (0..6)
        .map(|n| WaveArtist {
            name: format!("Similar {n}"),
            score: 0.8 - n as f64 * 0.05,
        })
        .collect();

    let plan = wave::plan("seed", &tracks, &artists, true, "lastfm");
    assert_eq!(plan.seed_id, "seed");
    assert_eq!((plan.source.as_str(), plan.cached), ("lastfm", true));
    assert_eq!(plan.similar_artists.len(), 6);
    assert_eq!(
        plan.queries.len(),
        14,
        "ten track lookups and four artist lookups at most"
    );
    assert!(plan.queries[..10]
        .iter()
        .all(|q| q.kind == "track" && !q.title.is_empty() && !q.artist.is_empty()));
    assert_eq!(plan.queries[0].query, "Artist 0 Song 0");
    assert!(plan.queries[10..]
        .iter()
        .all(|q| q.kind == "artist" && q.title.is_empty() && q.artist.starts_with("Similar")));
}

#[test]
fn cache_keeps_answers_for_days_and_retries_empty_ones_sooner() {
    let (_dir, conn) = common::open();
    assert!(wave::cached(&conn, "seed", NOW).unwrap().is_none());
    wave::store(
        &conn,
        "seed",
        &[descriptor("Song", "Artist", 0.8)],
        &[WaveArtist {
            name: "Artist".into(),
            score: 0.7,
        }],
        NOW,
    )
    .unwrap();
    let before = wave::cached(&conn, "seed", NOW + wave::CACHE_TTL_MS - 1)
        .unwrap()
        .expect("fresh within the window");
    assert_eq!(before.0.len(), 1);
    assert_eq!(before.1.len(), 1);
    assert!(
        wave::cached(&conn, "seed", NOW + wave::CACHE_TTL_MS)
            .unwrap()
            .is_none(),
        "stale after the window"
    );
    const {
        assert!(
            wave::CACHE_TTL_MS >= 3 * DAY,
            "cached similarities live for days"
        )
    };

    wave::store(&conn, "empty", &[], &[], NOW).unwrap();
    assert!(wave::cached(&conn, "empty", NOW + wave::EMPTY_TTL_MS - 1)
        .unwrap()
        .is_some());
    assert!(
        wave::cached(&conn, "empty", NOW + wave::EMPTY_TTL_MS)
            .unwrap()
            .is_none(),
        "an empty answer is retried sooner"
    );

    wave::store(
        &conn,
        "seed",
        &[descriptor("Other", "Other Artist", 0.2)],
        &[],
        NOW + DAY,
    )
    .unwrap();
    let refreshed = wave::cached(&conn, "seed", NOW + DAY + 1000)
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.0[0].title, "Other");
    assert!(refreshed.1.is_empty(), "storing replaces the old answer");
}

#[test]
fn similar_tracks_and_artists_lead_the_batch() {
    let (_dir, conn) = common::open();
    track(&conn, "seed", "Seed Song", "Seed Artist");
    let descriptors = [
        descriptor("Close Song", "Close Artist", 0.95),
        descriptor("Other Song", "Close Artist", 0.6),
    ];
    let artists = [WaveArtist {
        name: "Neighbour".into(),
        score: 0.9,
    }];
    wave::store(&conn, "seed", &descriptors, &artists, NOW - DAY).unwrap();

    let candidates = vec![
        snapshot("unrelated", "Unrelated", "Nobody"),
        snapshot("neighbour", "Neighbour Song", "Neighbour"),
        snapshot("same-artist", "Deep Cut", "Close Artist"),
        snapshot("close", "Close Song", "Close Artist"),
    ];
    let res = wave::rank(&conn, &request(candidates), NOW, 1).unwrap();
    assert_eq!(res.source, "lastfm");
    assert_eq!(res.items.len(), 4);
    assert_eq!(res.batch_id.len(), 36);
    assert_eq!(
        ids(&res),
        ["close", "neighbour", "same-artist", "unrelated"]
    );
    assert_eq!(res.items[0].reason.kind, "similar");
    assert_eq!(res.items[0].reason.name.as_deref(), Some("Seed Song"));
}

#[test]
fn local_fallback_ranks_by_listening_history() {
    let (_dir, conn) = common::open();
    for n in 0..4 {
        play(
            &conn,
            &format!("liked-{n}"),
            "Favourite",
            "history",
            NOW - (n + 1) * 1000,
            json!({}),
        );
    }
    for n in 0..4 {
        play(
            &conn,
            &format!("meh-{n}"),
            "Passing",
            "history",
            NOW - (n + 1) * 1000,
            skip(1000),
        );
    }
    let candidates = vec![
        snapshot("passing-song", "Passing Song", "Passing"),
        snapshot("favourite-song", "Favourite Song", "Favourite"),
        snapshot("unheard-song", "Unheard Song", "Unheard"),
    ];
    let res = wave::rank(&conn, &request(candidates), NOW, 1).unwrap();
    assert_eq!(res.source, "local", "no cache means local signals");
    let order = ids(&res);
    assert_eq!(order[0], "favourite-song");
    assert!(
        order.iter().position(|id| id == "passing-song").unwrap()
            > order.iter().position(|id| id == "unheard-song").unwrap()
    );
}

#[test]
fn seed_and_recent_tracks_are_kept_out() {
    let (_dir, conn) = common::open();
    let candidates = vec![
        snapshot("seed", "Seed Song", "Seed Artist"),
        snapshot("seed-copy", "Seed Song", "Seed Artist"),
        snapshot("recent-1", "Recent One", "Artist A"),
        snapshot("fresh", "Fresh One", "Artist B"),
    ];
    let mut req = request(candidates);
    req.recent = vec!["recent-1".into()];
    let res = wave::rank(&conn, &req, NOW, 1).unwrap();
    assert_eq!(
        ids(&res),
        ["fresh"],
        "the seed, its other uploads and recent songs are skipped"
    );
}

#[test]
fn skips_exclude_the_work_and_lower_the_artist() {
    let (_dir, conn) = common::open();
    for n in 0..3 {
        play(
            &conn,
            &format!("fine-{n}"),
            "Skipped Artist",
            "history",
            NOW - (n + 1) * 1000,
            json!({}),
        );
    }
    // Quick skips inside Wave: the skipped song is out, the artist's other songs drop below an equal artist.
    play(
        &conn,
        "wave-skip",
        "Skipped Artist",
        "wave-session",
        NOW - 2 * 3_600_000,
        json!({"completed": false, "endReason": "skip", "playedDurationMs": 1000, "context": {"type": "wave", "id": "w"}, "trackSnapshot": snapshot("wave-skip", "Skipped Song", "Skipped Artist")}),
    );
    play(
        &conn,
        "wave-next",
        "Other Artist",
        "wave-session",
        NOW - 3 * 3_600_000,
        json!({"completed": false, "endReason": "next", "playedDurationMs": 1000, "context": {"type": "wave", "id": "w"}, "trackSnapshot": snapshot("wave-next", "Next Song", "Other Artist")}),
    );

    let candidates = vec![
        snapshot("neutral-song", "Neutral Song", "Neutral Artist"),
        snapshot("skip-work", "Skipped Song", "Skipped Artist"),
        snapshot("skip-copy", "Skipped Song", "Skipped Artist"),
        snapshot("skip-artist-other", "Another Song", "Skipped Artist"),
        snapshot("next-artist-other", "Next Song", "Other Artist"),
    ];
    let res = wave::rank(&conn, &request(candidates), NOW, 1).unwrap();
    let order = ids(&res);
    assert!(
        !order.iter().any(|id| id == "skip-copy"),
        "a quickly skipped work stays out: {order:?}"
    );
    if let Some(pos) = order.iter().position(|id| id == "skip-artist-other") {
        let neutral = order.iter().position(|id| id == "neutral-song").unwrap();
        assert!(pos > neutral, "the skipped artist loses weight: {order:?}");
    }
    if let Some(pos) = order.iter().position(|id| id == "next-artist-other") {
        let neutral = order.iter().position(|id| id == "neutral-song").unwrap();
        assert!(
            pos > neutral,
            "so does the artist of a skipped wave track: {order:?}"
        );
    }
}

#[test]
fn dislikes_remove_the_track_from_the_wave() {
    let (_dir, conn) = common::open();
    track(&conn, "hated", "Hated Song", "Hated Artist");
    track(&conn, "blocked-artist", "Blocked Song", "Blocked Artist");
    suppress::not_interested(&conn, "hated", "work", NOW - DAY).unwrap();
    suppress::not_interested(&conn, "blocked-artist", "artist_forever", NOW - DAY).unwrap();
    let candidates = vec![
        snapshot("hated", "Hated Song", "Hated Artist"),
        snapshot("hated-copy", "Hated Song (Radio Edit)", "Hated Artist"),
        snapshot("blocked-artist", "Blocked Song", "Blocked Artist"),
        snapshot("fine", "Fine Song", "Fine Artist"),
    ];
    let res = wave::rank(&conn, &request(candidates), NOW, 1).unwrap();
    assert_eq!(ids(&res), ["fine"], "disliked tracks and artists stay out");
}

#[test]
fn a_single_artist_never_fills_the_batch() {
    let (_dir, conn) = common::open();
    let mut descriptors = Vec::new();
    for n in 0..5 {
        descriptors.push(descriptor(&format!("Hit {n}"), "Popular", 0.9));
        descriptors.push(descriptor(&format!("Track {n}"), "Other", 0.8));
    }
    wave::store(&conn, "seed", &descriptors, &[], NOW).unwrap();
    let candidates: Vec<Value> = (0..5)
        .flat_map(|n| {
            [
                snapshot(&format!("popular-{n}"), &format!("Hit {n}"), "Popular"),
                snapshot(&format!("other-{n}"), &format!("Track {n}"), "Other"),
            ]
        })
        .collect();
    let mut req = request(candidates);
    req.limit = Some(6);
    let res = wave::rank(&conn, &req, NOW, 1).unwrap();
    let order = ids(&res);
    assert_eq!(order.len(), 6);
    let names = artists(&res);
    for window in names.windows(3) {
        assert!(
            !(window[0] == window[1] && window[1] == window[2]),
            "three songs by one artist in a row: {names:?}"
        );
    }
    for window in names.windows(4) {
        let popular = window.iter().filter(|a| a.as_str() == "Popular").count();
        assert!(
            popular <= 2,
            "no more than two songs by one artist in four: {names:?}"
        );
    }
}

#[test]
fn one_work_appears_once_even_with_several_uploads() {
    let (_dir, conn) = common::open();
    let descriptors = [descriptor("Famous Song", "Band", 0.9)];
    wave::store(&conn, "seed", &descriptors, &[], NOW).unwrap();
    let candidates = vec![
        snapshot("yt-1", "Famous Song", "Band"),
        snapshot("yt-2", "Famous Song", "Band"),
        snapshot("sc-1", "Famous Song", "Band - Topic"),
        snapshot("other", "Another Song", "Band"),
    ];
    let res = wave::rank(&conn, &request(candidates), NOW, 1).unwrap();
    let order = ids(&res);
    let famous = order.iter().filter(|id| *id != "other").count();
    assert_eq!(
        famous, 1,
        "duplicate uploads collapse into one slot: {order:?}"
    );
}

#[test]
fn recently_played_songs_drop_unless_liked() {
    let (_dir, conn) = common::open();
    let candidates = vec![
        snapshot("old-favourite", "Old Favourite", "Artist A"),
        snapshot("new-song", "New Song", "Artist B"),
    ];
    track(&conn, "old-favourite", "Old Favourite", "Artist A");
    conn.execute(
        "INSERT INTO liked_tracks (track_id, liked_at) VALUES ('old-favourite', ?1)",
        [NOW - 10 * DAY],
    )
    .unwrap();
    play(
        &conn,
        "old-favourite",
        "Artist A",
        "today",
        NOW - 3_600_000,
        json!({}),
    );
    let res = wave::rank(&conn, &request(candidates), NOW, 1).unwrap();
    assert_eq!(
        ids(&res)[0],
        "old-favourite",
        "a liked song is not hidden by a recent play"
    );
}

#[test]
fn limit_and_size_are_validated() {
    let (_dir, conn) = common::open();
    let many: Vec<Value> = (0..501)
        .map(|n| {
            snapshot(
                &format!("s-{n}"),
                &format!("Song {n}"),
                &format!("Artist {n}"),
            )
        })
        .collect();
    let err = wave::rank(&conn, &request(many), NOW, 1).unwrap_err();
    assert!(matches!(err, nuvo_store::StoreError::Invalid(_)));

    let candidates = vec![
        snapshot("a", "A", "Artist"),
        snapshot("b", "B", "Artist 2"),
        snapshot("c", "C", "Artist 3"),
    ];
    let mut req = request(candidates);
    req.limit = Some(0);
    let res = wave::rank(&conn, &req, NOW, 1).unwrap();
    assert_eq!(res.items.len(), 1, "a zero limit becomes one");
    req.limit = Some(500);
    let res = wave::rank(&conn, &req, NOW, 1).unwrap();
    assert_eq!(res.items.len(), 3);
    req.limit = None;
    req.recent = (0..201).map(|n| format!("r-{n}")).collect();
    assert!(matches!(
        wave::rank(&conn, &req, NOW, 1).unwrap_err(),
        nuvo_store::StoreError::Invalid(_)
    ));
}

#[test]
fn batch_is_stable_for_the_same_inputs() {
    let (_dir, conn) = common::open();
    let candidates: Vec<Value> = (0..8)
        .map(|n| {
            snapshot(
                &format!("t-{n}"),
                &format!("Song {n}"),
                &format!("Artist {n}"),
            )
        })
        .collect();
    let first = wave::rank(&conn, &request(candidates.clone()), NOW, 1).unwrap();
    let second = wave::rank(&conn, &request(candidates), NOW, 2).unwrap();
    assert_eq!(ids(&first), ids(&second));
}
