#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::{FaceIdentityId, FaceLabel, FaceSightingRow, RecordingId};
use jiff::SignedDuration;
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::TestRunner;

use super::*;
use crate::pool::{Pool, on_pool};
use crate::repositories::face::{FaceRepo, SqlxFaceRepo};
use crate::repositories::face_sighting::{FaceSightingRepo, SqlxFaceSightingRepo};
use crate::repositories::user::{SqlxUserRepo, UserRepo, tests::user};
use crate::row::DbRow;
use crate::testing::contract_tests;
use crate::time::SqlTimestamp;
use crate::types::{FaceIdentity, FaceMatchRow};
use falcon_core::ReviewSeverity;
use std::collections::BTreeMap;

contract_tests!(
    upsert_inserts_then_updates_what_analysis_owns,
    an_upsert_never_clears_a_mark,
    migrating_links_items_stored_before_search,
    close_open_ends_leftover_items_at_their_last_detection,
    marks_set_and_clear_independently,
    list_filters_and_orders_newest_first,
    search_and_summary_match_an_in_memory_model,
    a_summary_day_is_the_callers,
    a_reviewed_mark_is_one_users_own,
    overlaps_sees_open_and_closed_items_but_not_false_positives,
);

fn item(camera: CameraId, started_at: Timestamp, severity: ReviewSeverity) -> ReviewItemRow {
    ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id: camera,
        severity,
        started_at,
        ended_at: None,
        labels: vec!["person".into()],
        label_scores: BTreeMap::new(),
        zones: Vec::new(),
        recording_id: Some(RecordingId::new()),
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    }
}

/// Timestamps the database stores at its own precision.
fn now() -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second()).unwrap()
}

/// Retention's event check (adr/0066): a closed item overlaps the
/// ranges it touches, an open one every range after its start, and an
/// item marked false positive none.
async fn overlaps_sees_open_and_closed_items_but_not_false_positives(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool);
    let cam = CameraId::new();
    let t0 = now() - SignedDuration::from_hours(2);
    let min = |m: i64| t0 + SignedDuration::from_mins(m);
    let closed = ReviewItemRow {
        ended_at: Some(min(10)),
        ..item(cam, min(5), ReviewSeverity::Alert)
    };
    repo.upsert(&closed).await.unwrap();
    assert!(
        repo.overlaps(cam, min(0), min(5)).await.unwrap(),
        "touching its start"
    );
    assert!(
        repo.overlaps(cam, min(7), min(8)).await.unwrap(),
        "inside it"
    );
    assert!(
        repo.overlaps(cam, min(10), min(12)).await.unwrap(),
        "touching its end"
    );
    assert!(!repo.overlaps(cam, min(11), min(12)).await.unwrap());
    assert!(!repo.overlaps(cam, min(0), min(4)).await.unwrap());
    assert!(
        !repo
            .overlaps(CameraId::new(), min(0), min(60))
            .await
            .unwrap()
    );

    let open = item(cam, min(30), ReviewSeverity::Detection);
    repo.upsert(&open).await.unwrap();
    assert!(
        repo.overlaps(cam, min(90), min(91)).await.unwrap(),
        "an open item reaches now"
    );

    repo.set_mark(open.id, ReviewMark::FalsePositive, Some(now()))
        .await
        .unwrap();
    assert!(
        !repo.overlaps(cam, min(90), min(91)).await.unwrap(),
        "false positives keep nothing"
    );
}

async fn upsert_inserts_then_updates_what_analysis_owns(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool);
    let mut row = item(CameraId::new(), now(), ReviewSeverity::Detection);
    repo.upsert(&row).await.unwrap();
    assert_eq!(repo.get(row.id).await.unwrap(), Some(row.clone()));

    row.severity = ReviewSeverity::Alert;
    row.labels = vec!["car".into(), "person".into()];
    row.label_scores = BTreeMap::from([("person".into(), 0.9)]);
    row.zones = vec!["porch".into()];
    row.ended_at = Some(row.started_at + SignedDuration::from_secs(40));
    repo.upsert(&row).await.unwrap();
    assert_eq!(repo.get(row.id).await.unwrap(), Some(row.clone()));
    // Twice, so replacing the label and zone rows leaves no other's.
    row.label_scores.insert("car".into(), 0.7);
    repo.upsert(&row).await.unwrap();
    assert_eq!(
        repo.list(&ReviewFilter::default(), 10, 0).await.unwrap(),
        vec![row]
    );
}

/// Migration 0025 fills what search reads for rows stored before it: a
/// label's best reported detection, each zone, and the item a face
/// match's camera had open at the time. A closed item ends at its last
/// sighting but stayed open for the review gap after it.
async fn migrating_links_items_stored_before_search(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool.clone());
    let cam = CameraId::new();
    let start = now() - SignedDuration::from_hours(1);
    let sec = |s: i64| start + SignedDuration::from_secs(s);
    let first = ReviewItemRow {
        ended_at: Some(sec(20)),
        labels: vec!["car".into(), "person".into()],
        zones: vec!["porch".into(), "yard".into()],
        ..item(cam, start, ReviewSeverity::Alert)
    };
    // Its last sighting is as close to the next second as is stored.
    let nanosecond = SignedDuration::from_nanos(1);
    let last_seen = sec(90) - nanosecond;
    let second = ReviewItemRow {
        ended_at: Some(last_seen),
        ..item(cam, sec(60), ReviewSeverity::Detection)
    };
    let open = item(cam, sec(100), ReviewSeverity::Detection);
    for row in [&first, &second, &open] {
        repo.upsert(row).await.unwrap();
    }
    let face = |camera: CameraId, at: Timestamp| (falcon_core::EventId::new(), camera, at);
    let faces = [
        (face(cam, sec(10)), Some(first.id)),
        (face(cam, sec(20) + nanosecond), Some(first.id)),
        (face(cam, sec(50) - nanosecond), Some(first.id)),
        (face(cam, sec(50)), None),
        (face(cam, last_seen + nanosecond), Some(second.id)),
        // Within the gap after the second item, but the next had opened.
        (face(cam, sec(110)), Some(open.id)),
        (face(cam, sec(130)), Some(open.id)),
        (face(CameraId::new(), sec(10)), None),
    ];
    let migration = match pool.backend() {
        crate::Backend::Sqlite => {
            include_str!("../../../migrations/sqlite/0025_review_search.sql")
        }
        crate::Backend::Postgres => {
            include_str!("../../../migrations/postgres/0025_review_search.sql")
        }
    };
    let linked = on_pool!(pool, |p| {
        for confidence in [0.5_f32, 0.75] {
            sqlx::query(
                "INSERT INTO detection_events
                 (id, camera_id, occurred_at, label, confidence,
                  bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, review_item_id)
                 VALUES ($1, $2, $3, 'person', $4, 0, 0, 1, 1, $5)",
            )
            .bind(falcon_core::EventId::new().to_string())
            .bind(cam.to_string())
            .bind(SqlTimestamp(start))
            .bind(confidence)
            .bind(first.id.to_string())
            .execute(p)
            .await
            .unwrap();
        }
        sqlx::raw_sql(
            "DROP TABLE review_item_labels;
             DROP TABLE review_item_zones;
             DROP TABLE user_reviews;
             DROP INDEX idx_face_matches_review_item;
             ALTER TABLE face_matches DROP COLUMN review_item_id;
             INSERT INTO face_identities VALUES ('who', 'Who', NULL, '', '');",
        )
        .execute(p)
        .await
        .unwrap();
        for ((id, camera, at), _) in &faces {
            sqlx::query(
                "INSERT INTO face_matches
                 (id, camera_id, identity_id, enrollment_id, occurred_at, similarity,
                  bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax)
                 VALUES ($1, $2, 'who', '', $3, 0.9, 0, 0, 1, 1)",
            )
            .bind(id.to_string())
            .bind(camera.to_string())
            .bind(SqlTimestamp(*at))
            .execute(p)
            .await
            .unwrap();
        }
        sqlx::raw_sql(migration).execute(p).await.unwrap();
        let mut linked = Vec::new();
        for ((id, ..), _) in &faces {
            linked.push(
                sqlx::query("SELECT review_item_id FROM face_matches WHERE id = $1")
                    .bind(id.to_string())
                    .fetch_one(p)
                    .await
                    .unwrap()
                    .column::<Option<String>>("review_item_id")
                    .unwrap(),
            );
        }
        let zones = sqlx::query(
            "SELECT zone FROM review_item_zones WHERE review_item_id = $1 ORDER BY zone",
        )
        .bind(first.id.to_string())
        .fetch_all(p)
        .await
        .unwrap()
        .iter()
        .map(|r| r.column::<String>("zone").unwrap())
        .collect::<Vec<_>>();
        assert_eq!(zones, first.zones);
        linked
    });
    assert_eq!(linked, faces.map(|(_, item)| item.map(|id| id.to_string())));
    let got = repo.get(first.id).await.unwrap().unwrap();
    assert_eq!(
        got.label_scores,
        BTreeMap::from([("person".into(), 0.75)]),
        "no car was reported, so it has no score"
    );
}

/// A reviewer's mark survives a later analysis upsert of the same item.
async fn an_upsert_never_clears_a_mark(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool);
    let row = item(CameraId::new(), now(), ReviewSeverity::Alert);
    repo.upsert(&row).await.unwrap();
    let at = now();
    repo.set_mark(row.id, ReviewMark::Acknowledged, Some(at))
        .await
        .unwrap();
    repo.set_mark(row.id, ReviewMark::Bookmarked, Some(at))
        .await
        .unwrap();
    repo.set_mark(row.id, ReviewMark::FalsePositive, Some(at))
        .await
        .unwrap();
    repo.upsert(&ReviewItemRow {
        ended_at: Some(at),
        ..row.clone()
    })
    .await
    .unwrap();
    let got = repo.get(row.id).await.unwrap().unwrap();
    assert_eq!(got.acknowledged_at, Some(at));
    assert_eq!(got.bookmarked_at, Some(at));
    assert_eq!(got.false_positive_at, Some(at));
    assert_eq!(got.ended_at, Some(at));
}

/// An item whose closing write was lost is closed at its last reported
/// detection, or at its start without one; a closed item, the kept
/// item and another camera's items are left alone.
async fn close_open_ends_leftover_items_at_their_last_detection(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool);
    let (cam, other) = (CameraId::new(), CameraId::new());
    let base = now();
    let with_detection = item(cam, base, ReviewSeverity::Alert);
    let bare = item(cam, base, ReviewSeverity::Detection);
    let kept = item(cam, base, ReviewSeverity::Alert);
    let closed = ReviewItemRow {
        ended_at: Some(base + SignedDuration::from_secs(5)),
        ..item(cam, base, ReviewSeverity::Alert)
    };
    let elsewhere = item(other, base, ReviewSeverity::Alert);
    for row in [&with_detection, &bare, &kept, &closed, &elsewhere] {
        repo.upsert(row).await.unwrap();
    }
    let last_seen = base + SignedDuration::from_secs(12);
    for at in [base + SignedDuration::from_secs(3), last_seen] {
        on_pool!(repo.pool, |p| sqlx::query(
            "INSERT INTO detection_events
             (id, camera_id, occurred_at, label, confidence,
              bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, review_item_id)
             VALUES ($1, $2, $3, 'person', 0.9, 0, 0, 1, 1, $4)",
        )
        .bind(falcon_core::EventId::new().to_string())
        .bind(cam.to_string())
        .bind(SqlTimestamp(at))
        .bind(with_detection.id.to_string())
        .execute(p)
        .await
        .unwrap()
        .rows_affected());
    }

    let n = repo.close_open(Some(cam), Some(kept.id)).await.unwrap();
    assert_eq!(n, 2);
    let ended = |id| {
        let repo = repo.clone();
        async move { repo.get(id).await.unwrap().unwrap().ended_at }
    };
    assert_eq!(ended(with_detection.id).await, Some(last_seen));
    assert_eq!(ended(bare.id).await, Some(base));
    assert_eq!(ended(kept.id).await, None);
    assert_eq!(ended(closed.id).await, closed.ended_at);
    assert_eq!(ended(elsewhere.id).await, None);

    // At boot every camera's leftovers close.
    assert_eq!(repo.close_open(None, None).await.unwrap(), 2);
    assert_eq!(ended(kept.id).await, Some(base));
    assert_eq!(ended(elsewhere.id).await, Some(base));
}

async fn marks_set_and_clear_independently(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool);
    let row = item(CameraId::new(), now(), ReviewSeverity::Alert);
    repo.upsert(&row).await.unwrap();
    let at = now();
    repo.set_mark(row.id, ReviewMark::Bookmarked, Some(at))
        .await
        .unwrap();
    let got = repo.get(row.id).await.unwrap().unwrap();
    assert_eq!(
        (
            got.acknowledged_at,
            got.bookmarked_at,
            got.false_positive_at
        ),
        (None, Some(at), None)
    );
    repo.set_mark(row.id, ReviewMark::Bookmarked, None)
        .await
        .unwrap();
    assert_eq!(repo.get(row.id).await.unwrap().unwrap().bookmarked_at, None);
    assert!(matches!(
        repo.set_mark(ReviewItemId::new(), ReviewMark::Acknowledged, Some(at))
            .await
            .unwrap_err(),
        DbError::NotFound { .. }
    ));
}

async fn list_filters_and_orders_newest_first(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool);
    let (a, b) = (CameraId::new(), CameraId::new());
    let base = now();
    let old = item(
        a,
        base - SignedDuration::from_hours(2),
        ReviewSeverity::Alert,
    );
    let mid = item(
        b,
        base - SignedDuration::from_hours(1),
        ReviewSeverity::Detection,
    );
    let new = item(a, base, ReviewSeverity::Detection);
    for row in [&old, &mid, &new] {
        repo.upsert(row).await.unwrap();
    }
    repo.set_mark(mid.id, ReviewMark::Acknowledged, Some(base))
        .await
        .unwrap();
    repo.set_mark(new.id, ReviewMark::FalsePositive, Some(base))
        .await
        .unwrap();

    let ids = |rows: Vec<ReviewItemRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    let all = repo.list(&ReviewFilter::default(), 10, 0).await.unwrap();
    assert_eq!(ids(all), vec![new.id, mid.id, old.id]);
    let list = |filter: ReviewFilter| {
        let repo = repo.clone();
        async move { ids(repo.list(&filter, 10, 0).await.unwrap()) }
    };
    assert_eq!(
        list(ReviewFilter {
            camera_id: Some(a),
            ..Default::default()
        })
        .await,
        vec![new.id, old.id]
    );
    assert_eq!(
        list(ReviewFilter {
            cameras: Some(vec![a]),
            ..Default::default()
        })
        .await,
        vec![new.id, old.id]
    );
    assert_eq!(
        list(ReviewFilter {
            cameras: Some(vec![]),
            ..Default::default()
        })
        .await,
        Vec::<ReviewItemId>::new()
    );
    assert_eq!(
        list(ReviewFilter {
            severity: Some(ReviewSeverity::Alert),
            ..Default::default()
        })
        .await,
        vec![old.id]
    );
    assert_eq!(
        list(ReviewFilter {
            acknowledged: Some(false),
            false_positive: Some(false),
            ..Default::default()
        })
        .await,
        vec![old.id]
    );
    assert_eq!(
        list(ReviewFilter {
            acknowledged: Some(true),
            ..Default::default()
        })
        .await,
        vec![mid.id]
    );
    assert_eq!(
        list(ReviewFilter {
            since: Some(base - SignedDuration::from_mins(90)),
            until: Some(base),
            ..Default::default()
        })
        .await,
        vec![mid.id]
    );
    assert_eq!(
        ids(repo.list(&ReviewFilter::default(), 1, 1).await.unwrap()),
        vec![mid.id]
    );
}

/// The small vocabularies the model draws from, so that filters and
/// items meet often. The last of each is on no item.
const LABELS: [&str; 4] = ["car", "dog", "person", "O'Brien, 100%"];
const ZONES: [&str; 3] = ["porch", "yard", "nowhere"];
const SCORES: [f32; 4] = [0.3, 0.55, 0.7, 0.9];
const SEEN: [FaceLabel; 3] = [FaceLabel::Unknown, FaceLabel::CantTell, FaceLabel::Known];
const CAMERAS: usize = 3;
const PEOPLE: usize = 3;
const USERS: usize = 2;

/// One stored item, in indices into the vocabularies.
#[derive(Debug, Clone)]
struct Drawn {
    camera: usize,
    /// Hours after the first day begins, coarse so that items tie.
    half_hours: i64,
    alert: bool,
    labels: BTreeMap<usize, Option<usize>>,
    zones: [bool; 2],
    faces: [bool; 2],
    /// Of `SEEN`: known is on no item.
    seen: [bool; 2],
    marks: [bool; 3],
    reviewed: [bool; USERS],
}

#[derive(Debug, Clone)]
struct Asked {
    cameras: Option<Vec<usize>>,
    since: Option<i64>,
    until: Option<i64>,
    labels: Vec<usize>,
    min_score: Option<usize>,
    zones: Vec<usize>,
    people: Vec<usize>,
    seen: Vec<usize>,
    severity: Option<bool>,
    marks: [Option<bool>; 3],
    reviewed: Option<bool>,
    /// `USERS` is a caller without an account.
    viewer: usize,
    page: u32,
    offset: i32,
}

fn drawn() -> impl Strategy<Value = Drawn> {
    (
        0..CAMERAS,
        0..240_i64,
        any::<bool>(),
        proptest::collection::btree_map(0..3_usize, option::of(0..SCORES.len()), 1..4),
        any::<([bool; 2], [bool; 2], [bool; 3], [bool; USERS], [bool; 2])>(),
    )
        .prop_map(|(camera, half_hours, alert, labels, rest)| Drawn {
            camera,
            half_hours,
            alert,
            labels,
            zones: rest.0,
            faces: rest.1,
            marks: rest.2,
            reviewed: rest.3,
            seen: rest.4,
        })
}

fn asked() -> impl Strategy<Value = Asked> {
    // Each filter is usually absent, or a conjunction of them all would
    // pass almost nothing.
    let some = 0.3;
    (
        option::weighted(some, vec(0..CAMERAS, 0..3)),
        option::weighted(some, 0..240_i64),
        option::weighted(some, 0..240_i64),
        prop_oneof![2 => Just(Vec::new()), 1 => vec(0..LABELS.len(), 1..3)],
        option::weighted(some, 0..SCORES.len()),
        prop_oneof![2 => Just(Vec::new()), 1 => vec(0..ZONES.len(), 1..3)],
        prop_oneof![2 => Just(Vec::new()), 1 => vec(0..PEOPLE, 1..3)],
        option::weighted(some, any::<bool>()),
        proptest::array::uniform3(option::weighted(0.2, any::<bool>())),
        option::weighted(some, any::<bool>()),
        (
            0..=USERS,
            1..8_u32,
            -840..=840_i32,
            prop_oneof![2 => Just(Vec::new()), 1 => vec(0..SEEN.len(), 1..3)],
        ),
    )
        .prop_map(|q| Asked {
            cameras: q.0,
            since: q.1,
            until: q.2,
            labels: q.3,
            min_score: q.4,
            zones: q.5,
            people: q.6,
            severity: q.7,
            marks: q.8,
            reviewed: q.9,
            viewer: q.10.0,
            page: q.10.1,
            offset: q.10.2,
            seen: q.10.3,
        })
}

impl Asked {
    /// What the filter means, over the drawn items.
    fn passes(&self, d: &Drawn) -> bool {
        fn any_of(wanted: &[usize], has: impl Fn(usize) -> bool) -> bool {
            wanted.is_empty() || wanted.iter().any(|w| has(*w))
        }
        let scored = |label: usize| {
            d.labels.get(&label).is_some_and(|score| {
                self.min_score
                    .is_none_or(|min| score.is_some_and(|s| SCORES[s] >= SCORES[min]))
            })
        };
        let labelled = if self.labels.is_empty() {
            (0..LABELS.len()).any(scored)
        } else {
            self.labels.iter().any(|l| scored(*l))
        };
        let reviewed = d.reviewed.get(self.viewer).copied().unwrap_or(false);
        self.cameras.as_ref().is_none_or(|c| c.contains(&d.camera))
            && self.since.is_none_or(|t| d.half_hours >= t)
            && self.until.is_none_or(|t| d.half_hours < t)
            && labelled
            && any_of(&self.zones, |z| d.zones.get(z) == Some(&true))
            && any_of(&self.people, |p| d.faces.get(p) == Some(&true))
            && any_of(&self.seen, |l| d.seen.get(l) == Some(&true))
            && self.severity.is_none_or(|alert| alert == d.alert)
            && self
                .marks
                .iter()
                .zip(d.marks)
                .all(|(wanted, set)| wanted.is_none_or(|w| w == set))
            && self.reviewed.is_none_or(|w| w == reviewed)
    }
}

/// adr/0069: every combination of filters returns exactly the items the
/// model says it does, newest first with ties by id, whatever the page
/// size; and the summary counts those same items by the caller's day.
async fn search_and_summary_match_an_in_memory_model(pool: Pool) {
    let mut runner = TestRunner::default();
    let world = vec(drawn(), 60).new_tree(&mut runner).unwrap().current();
    let repo = SqlxReviewRepo::new(pool.clone());
    let start: Timestamp = "2026-03-01T00:00:00Z".parse().unwrap();
    // The last nanosecond before each half hour, which rounding would
    // move into the next day.
    let at = |half_hours: i64| {
        start + SignedDuration::from_mins(30 * half_hours) - SignedDuration::from_nanos(1)
    };

    let cameras: [CameraId; CAMERAS] = std::array::from_fn(|_| CameraId::new());
    let users: [crate::types::User; USERS] = std::array::from_fn(|i| user(&format!("user{i}")));
    for u in &users {
        SqlxUserRepo::new(pool.clone()).create(u).await.unwrap();
    }
    let sightings = SqlxFaceSightingRepo::new(pool.clone());
    let faces = SqlxFaceRepo::new(pool.clone());
    let people: [FaceIdentityId; PEOPLE] = std::array::from_fn(|_| FaceIdentityId::new());
    for id in people {
        faces
            .create_identity(&FaceIdentity {
                id,
                name: id.to_string(),
                description: None,
                created_at: start,
                updated_at: start,
            })
            .await
            .unwrap();
    }

    // One face of each label, which stays in view from item to item.
    let in_view = SEEN.map(|_| falcon_core::FaceSightingId::new());
    let mut stored: Vec<(ReviewItemRow, &Drawn)> = Vec::new();
    for d in &world {
        let camera = cameras[d.camera];
        let mark = |i: usize| d.marks[i].then_some(start);
        let row = ReviewItemRow {
            ended_at: Some(at(d.half_hours) + SignedDuration::from_secs(9)),
            labels: d.labels.keys().map(|l| LABELS[*l].into()).collect(),
            label_scores: d
                .labels
                .iter()
                .filter_map(|(l, s)| Some((LABELS[*l].into(), SCORES[(*s)?])))
                .collect(),
            zones: (0..2)
                .filter(|z| d.zones[*z])
                .map(|z| ZONES[z].into())
                .collect(),
            acknowledged_at: mark(0),
            bookmarked_at: mark(1),
            false_positive_at: mark(2),
            ..item(
                camera,
                at(d.half_hours),
                if d.alert {
                    ReviewSeverity::Alert
                } else {
                    ReviewSeverity::Detection
                },
            )
        };
        repo.upsert(&row).await.unwrap();
        for (user, _) in users.iter().zip(d.reviewed).filter(|(_, set)| *set) {
            repo.set_reviewed(user.id, row.id, Some(start))
                .await
                .unwrap();
        }
        for (who, _) in people.iter().zip(d.faces).filter(|(_, seen)| *seen) {
            faces
                .record_match(&FaceMatchRow {
                    id: falcon_core::EventId::new(),
                    camera_id: camera,
                    recording_id: None,
                    segment_id: None,
                    review_item_id: Some(row.id),
                    identity_id: *who,
                    enrollment_id: falcon_core::FaceEnrollmentId::new(),
                    occurred_at: row.started_at,
                    similarity: 0.8,
                    bbox: [0.0; 4],
                    acknowledged_at: None,
                })
                .await
                .unwrap();
        }
        for ((label, id), _) in SEEN.iter().zip(&in_view).zip(d.seen).filter(|(_, s)| *s) {
            sightings
                .record(&FaceSightingRow {
                    id: *id,
                    camera_id: camera,
                    recording_id: None,
                    segment_id: None,
                    review_item_id: Some(row.id),
                    occurred_at: row.started_at,
                    label: *label,
                    identity_id: None,
                    confidence: 0.8,
                    bbox: [0.0; 4],
                })
                .await
                .unwrap();
        }
        stored.push((row, d));
    }
    stored.sort_by_key(|(row, _)| std::cmp::Reverse((row.started_at, row.id.to_string())));

    for _ in 0..150 {
        let q = asked().new_tree(&mut runner).unwrap().current();
        let filter = ReviewFilter {
            cameras: q
                .cameras
                .as_ref()
                .map(|c| c.iter().map(|i| cameras[*i]).collect()),
            camera_id: None,
            since: q.since.map(at),
            until: q.until.map(at),
            labels: q.labels.iter().map(|i| LABELS[*i].into()).collect(),
            min_score: q.min_score.map(|i| SCORES[i]),
            zones: q.zones.iter().map(|i| ZONES[*i].into()).collect(),
            identities: q.people.iter().map(|i| people[*i]).collect(),
            faces: q.seen.iter().map(|i| SEEN[*i]).collect(),
            severity: q.severity.map(|alert| {
                if alert {
                    ReviewSeverity::Alert
                } else {
                    ReviewSeverity::Detection
                }
            }),
            acknowledged: q.marks[0],
            bookmarked: q.marks[1],
            false_positive: q.marks[2],
            reviewed: q.reviewed,
            viewer: users.get(q.viewer).map(|u| u.id),
        };
        let expected: Vec<ReviewedItem> = stored
            .iter()
            .filter(|(_, d)| q.passes(d))
            .map(|(row, d)| ReviewedItem {
                item: row.clone(),
                reviewed_at: d
                    .reviewed
                    .get(q.viewer)
                    .is_some_and(|set| *set)
                    .then_some(start),
            })
            .collect();

        let mut got: Vec<ReviewedItem> = Vec::new();
        loop {
            let after = got.last().map(|r| ReviewCursor {
                started_at: r.item.started_at,
                id: r.item.id,
            });
            let page = repo.search(&filter, after, q.page).await.unwrap();
            let full = page.len() == q.page as usize;
            got.extend(page);
            if !full {
                break;
            }
        }
        assert_eq!(got, expected, "{q:?} over {world:?}");

        let mut days: BTreeMap<Date, ReviewDay> = BTreeMap::new();
        for r in &expected {
            let day = jiff::tz::Offset::UTC
                .to_datetime(r.item.started_at + SignedDuration::from_mins(i64::from(q.offset)))
                .date();
            let count = days.entry(day).or_insert(ReviewDay {
                day,
                alerts: 0,
                detections: 0,
            });
            match r.item.severity {
                ReviewSeverity::Alert => count.alerts += 1,
                ReviewSeverity::Detection => count.detections += 1,
            }
        }
        assert_eq!(
            repo.summary(&filter, q.offset).await.unwrap(),
            days.into_values().rev().collect::<Vec<_>>(),
            "{q:?} over {world:?}"
        );
    }
}

/// The same two items are one day or two as the caller's clock has it.
async fn a_summary_day_is_the_callers(pool: Pool) {
    let repo = SqlxReviewRepo::new(pool);
    for at in ["2026-03-01T23:59:59.999999999Z", "2026-03-02T00:00:00Z"] {
        let row = item(CameraId::new(), at.parse().unwrap(), ReviewSeverity::Alert);
        repo.upsert(&row).await.unwrap();
    }
    let days = |offset| {
        let repo = repo.clone();
        async move {
            repo.summary(&ReviewFilter::default(), offset)
                .await
                .unwrap()
                .into_iter()
                .map(|d| (d.day.to_string(), d.alerts, d.detections))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        days(0).await,
        [("2026-03-02".into(), 1, 0), ("2026-03-01".into(), 1, 0)]
    );
    assert_eq!(days(330).await, [("2026-03-02".into(), 2, 0)]);
    assert_eq!(days(-300).await, [("2026-03-01".into(), 2, 0)]);
}

/// One user's mark is theirs alone, sets again to the later time, clears,
/// and goes with their account.
async fn a_reviewed_mark_is_one_users_own(pool: Pool) {
    let users = SqlxUserRepo::new(pool.clone());
    let repo = SqlxReviewRepo::new(pool);
    let (alice, bob) = (user("alice"), user("bob"));
    for u in [&alice, &bob] {
        users.create(u).await.unwrap();
    }
    let row = item(CameraId::new(), now(), ReviewSeverity::Alert);
    repo.upsert(&row).await.unwrap();
    let reviewed_at = |viewer: UserId| {
        let repo = repo.clone();
        async move {
            let filter = ReviewFilter {
                viewer: Some(viewer),
                ..Default::default()
            };
            repo.search(&filter, None, 10).await.unwrap()[0].reviewed_at
        }
    };
    let later = now() + SignedDuration::from_secs(5);
    for at in [now(), later] {
        repo.set_reviewed(alice.id, row.id, Some(at)).await.unwrap();
    }
    // The analyzer writing the item again keeps it.
    repo.upsert(&row).await.unwrap();
    assert_eq!(reviewed_at(alice.id).await, Some(later));
    assert_eq!(reviewed_at(bob.id).await, None);
    assert_eq!(
        repo.get(row.id).await.unwrap().unwrap().acknowledged_at,
        None,
        "the shared mark is another"
    );

    repo.set_reviewed(bob.id, row.id, Some(later))
        .await
        .unwrap();
    repo.set_reviewed(alice.id, row.id, None).await.unwrap();
    assert_eq!(reviewed_at(alice.id).await, None);
    assert_eq!(reviewed_at(bob.id).await, Some(later));
    users.delete(bob.id).await.unwrap();
    assert_eq!(reviewed_at(bob.id).await, None);

    for (who, what) in [(alice.id, ReviewItemId::new()), (UserId::new(), row.id)] {
        assert!(matches!(
            repo.set_reviewed(who, what, Some(later)).await.unwrap_err(),
            DbError::NotFound { .. }
        ));
    }
}
