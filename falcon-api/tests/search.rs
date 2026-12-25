//! `GET /api/search` (adr/0081): what is searched for, among which cameras,
//! and what is refused.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use falcon_api::{EventMatch, EventQuery, EventSearcher};
use falcon_core::{CameraId, PortError, ReviewItemId, StillId, StillKind, StillRow};
use falcon_db::Role;
use jiff::Timestamp;
use serde_json::{Value, json};
use support::{Harness, Options, VIEWER};

/// Answers every search with one thumbnail and keeps what it was asked.
#[derive(Default)]
struct OneMatch {
    asked: Mutex<Vec<EventQuery>>,
    fails: bool,
}

const ITEM: &str = "0198c8a0-0000-7000-8000-000000000001";

#[async_trait]
impl EventSearcher for OneMatch {
    async fn search(&self, query: &EventQuery) -> Result<Vec<EventMatch>, PortError> {
        self.asked.lock().unwrap().push(query.clone());
        if self.fails {
            return Err(PortError::new(std::io::Error::other("secret detail")));
        }
        let (id, camera_id) = (StillId::new(), CameraId::new());
        let at = Timestamp::from_second(1_800_000_000).unwrap();
        Ok(vec![EventMatch {
            score: 0.25,
            still: StillRow {
                id,
                camera_id,
                kind: StillKind::Thumbnail,
                review_item_id: Some(ReviewItemId::from_uuid(ITEM.parse().unwrap())),
                label: Some("person".into()),
                started_at: at,
                ended_at: at,
                width: 320,
                height: 180,
                tiles: None,
                storage_key: StillRow::key(camera_id, id),
                size_bytes: 9,
            },
        }])
    }
}

async fn harness(searcher: &Arc<OneMatch>) -> Harness {
    Harness::with(Options {
        event_search: Some(searcher.clone()),
        ..Options::default()
    })
    .await
}

async fn search(h: &Harness, token: &str, query: &str) -> Value {
    let path = format!("/api/search?{query}");
    let res = h.client.get(&path).bearer(token).send().await;
    res.assert_status(200);
    res.json::<Value>()
}

#[tokio::test]
async fn a_search_answers_scored_thumbnails() {
    let searcher = Arc::new(OneMatch::default());
    let h = harness(&searcher).await;
    let camera = h.camera("porch").await;
    let found = search(
        &h,
        VIEWER,
        &format!(
            "query=%20a%20red%20car%20&camera_id={camera}&since=2027-01-15T08:00:00Z\
             &until=2027-01-15T09:00:00Z&limit=9999"
        ),
    )
    .await;
    assert_eq!(found[0]["score"], json!(0.25));
    assert_eq!(found[0]["still"]["review_item_id"], json!(ITEM));
    assert_eq!(found[0]["still"]["label"], json!("person"));

    search(&h, VIEWER, "query=dog").await;
    let asked = searcher.asked.lock().unwrap();
    assert_eq!(
        asked[0],
        EventQuery {
            text: "a red car".into(),
            cameras: Some(vec![camera]),
            since: Some("2027-01-15T08:00:00Z".parse().unwrap()),
            until: Some("2027-01-15T09:00:00Z".parse().unwrap()),
            limit: 500,
        }
    );
    assert_eq!((&asked[1].cameras, asked[1].limit), (&None, 50));
}

/// A caller searches only the cameras granted to it, whichever it names.
#[tokio::test]
async fn a_search_stays_within_the_callers_cameras() {
    let searcher = Arc::new(OneMatch::default());
    let h = harness(&searcher).await;
    let (mine, other) = (h.camera("porch").await, h.camera("safe").await);
    let (guest, token) = h.account("guest", Role::Viewer).await;
    h.grant(guest, &[mine]).await;
    search(&h, &token, "query=dog").await;
    search(&h, &token, &format!("query=dog&camera_id={mine}")).await;
    search(&h, &token, &format!("query=dog&camera_id={other}")).await;
    let no_group = StillId::new();
    search(&h, &token, &format!("query=dog&group_id={no_group}")).await;
    let asked = searcher.asked.lock().unwrap();
    let cameras: Vec<_> = asked.iter().map(|q| q.cameras.clone().unwrap()).collect();
    assert_eq!(cameras, [vec![mine], vec![mine], vec![], vec![]]);
}

#[tokio::test]
async fn a_search_needs_words_a_caller_and_the_models() {
    let searcher = Arc::new(OneMatch::default());
    let h = harness(&searcher).await;
    for query in [
        "query=".to_owned(),
        "query=%20".into(),
        format!("query={}", "a".repeat(1001)),
    ] {
        let path = format!("/api/search?{query}");
        let res = h.client.get(&path).bearer(VIEWER).send().await;
        res.assert_status(400);
    }
    h.client
        .get("/api/search?query=dog")
        .send()
        .await
        .assert_status(401);
    assert!(searcher.asked.lock().unwrap().is_empty());

    let off = Harness::new().await;
    let res = off
        .client
        .get("/api/search?query=dog")
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(503);
    let detail = res.json::<Value>()["detail"].to_string();
    assert!(detail.contains("search.enabled"), "{detail}");
}

/// Why a search failed is for the log.
#[tokio::test]
async fn a_failed_search_says_nothing_of_the_cause() {
    let h = harness(&Arc::new(OneMatch {
        fails: true,
        ..OneMatch::default()
    }))
    .await;
    let res = h
        .client
        .get("/api/search?query=dog")
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(500);
    assert!(!res.json::<Value>().to_string().contains("secret"));
}
