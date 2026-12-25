use super::*;
use crate::testing::contract_tests;
use falcon_core::{EventId, ReviewItemId};

contract_tests!(
    deleting_an_enrollment_keeps_the_matches_it_produced,
    deleting_an_identity_still_removes_its_matches,
    identity_crud,
    list_identities_paginates_ordered_by_name,
    duplicate_name_is_a_conflict,
    enrollments_round_trip_embedding,
    enrolling_writes_the_person_and_every_photo_or_nothing,
    list_enrollments_spans_every_identity_oldest_first,
    matches_round_trip,
    migration_0028_drops_enrollments_and_nothing_else,
);

fn make_identity(name: &str) -> FaceIdentity {
    let now = Timestamp::now();
    FaceIdentity {
        id: FaceIdentityId::new(),
        name: name.into(),
        description: None,
        created_at: now,
        updated_at: now,
    }
}

fn make_enrollment(iid: FaceIdentityId) -> FaceEnrollment {
    FaceEnrollment {
        id: FaceEnrollmentId::new(),
        identity_id: iid,
        embedding: (0..512).map(|i| i as f32 * 0.001).collect(),
        source_storage_key: None,
        created_at: Timestamp::now(),
    }
}

fn make_match(cid: CameraId, iid: FaceIdentityId, eid: FaceEnrollmentId) -> FaceMatchRow {
    FaceMatchRow {
        id: EventId::new(),
        camera_id: cid,
        recording_id: None,
        review_item_id: None,
        segment_id: None,
        identity_id: iid,
        enrollment_id: eid,
        occurred_at: Timestamp::now(),
        similarity: 0.8,
        bbox: [0.0, 0.0, 1.0, 1.0],
        acknowledged_at: None,
    }
}

/// Deleting one enrollment must not delete the match history it
/// produced. `deleteFaceEnrollment` exists so an operator can drop a
/// single bad enrollment -- a mis-cropped face poisoning an identity's
/// matches -- without deleting the person; silently taking their
/// recorded matches with it turns a correction into destruction of
/// surveillance history. A match's `enrollment_id` is a hint to
/// resolve, exactly like the footage linkage 0007 added, so it may
/// dangle rather than force the row away.
async fn deleting_an_enrollment_keeps_the_matches_it_produced(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    let identity = make_identity("Alice");
    repo.create_identity(&identity).await.unwrap();
    let enrollment = make_enrollment(identity.id);
    repo.add_enrollment(&enrollment).await.unwrap();
    repo.record_match(&make_match(CameraId::new(), identity.id, enrollment.id))
        .await
        .unwrap();

    repo.delete_enrollment(enrollment.id).await.unwrap();

    let history = repo
        .list_matches_for_identity(identity.id, 50, 0)
        .await
        .unwrap();
    assert_eq!(
        history.len(),
        1,
        "deleting an enrollment destroyed the match history it produced"
    );
    assert_eq!(
        history[0].r#match.enrollment_id, enrollment.id,
        "the match must keep naming the enrollment it came from, even a deleted one"
    );
}

/// The identity-level delete keeps cascading: removing a person removes
/// their recorded matches, which is the erasure operation an operator
/// asks for deliberately. This pins that the enrollment fix above did
/// not widen into it.
async fn deleting_an_identity_still_removes_its_matches(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    let identity = make_identity("Bob");
    repo.create_identity(&identity).await.unwrap();
    let enrollment = make_enrollment(identity.id);
    repo.add_enrollment(&enrollment).await.unwrap();
    let cid = CameraId::new();
    repo.record_match(&make_match(cid, identity.id, enrollment.id))
        .await
        .unwrap();

    repo.delete_identity(identity.id).await.unwrap();

    assert!(
        repo.list_matches_for_camera(cid, 50, 0)
            .await
            .unwrap()
            .is_empty(),
        "deleting an identity must still take its matches with it"
    );
}

async fn identity_crud(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    let alice = make_identity("Alice");
    repo.create_identity(&alice).await.unwrap();
    assert_eq!(repo.list_identities(50, 0).await.unwrap().len(), 1);
    repo.rename_identity(alice.id, "Alice Smith".into(), Some("desc".into()))
        .await
        .unwrap();
    let got = repo.get_identity(alice.id).await.unwrap().unwrap();
    assert_eq!(got.name, "Alice Smith");
    assert_eq!(got.description.as_deref(), Some("desc"));
    repo.delete_identity(alice.id).await.unwrap();
    assert!(repo.list_identities(50, 0).await.unwrap().is_empty());
}

async fn list_identities_paginates_ordered_by_name(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    for name in ["Ann", "Bea", "Cal", "Dan"] {
        repo.create_identity(&make_identity(name)).await.unwrap();
    }
    let page = repo.list_identities(2, 0).await.unwrap();
    assert_eq!(
        page.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        vec!["Ann", "Bea"]
    );
    let page = repo.list_identities(2, 2).await.unwrap();
    assert_eq!(
        page.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        vec!["Cal", "Dan"]
    );
}

async fn duplicate_name_is_a_conflict(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    let a = make_identity("Bob");
    let b = make_identity("Bob");
    repo.create_identity(&a).await.unwrap();
    let err = repo.create_identity(&b).await.unwrap_err();
    assert!(matches!(err, DbError::Conflict { .. }));
}

async fn enrollments_round_trip_embedding(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    let id = make_identity("Carol");
    repo.create_identity(&id).await.unwrap();
    let enr = make_enrollment(id.id);
    repo.add_enrollment(&enr).await.unwrap();
    let list = repo.list_enrollments_for_identity(id.id).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].embedding, enr.embedding);
}

async fn enrolling_writes_the_person_and_every_photo_or_nothing(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    let gail = make_identity("Gail");
    let first = make_enrollment(gail.id);
    let second = make_enrollment(gail.id);

    // The second row fails on its duplicate id, after the person and the
    // first were written.
    let twice = [first.clone(), first.clone()];
    repo.enroll(Some(&gail), &twice, &[]).await.unwrap_err();
    assert!(repo.get_identity(gail.id).await.unwrap().is_none());
    assert!(repo.list_enrollments().await.unwrap().is_empty());

    // The name is still free, so a retry succeeds.
    repo.enroll(Some(&gail), &[first, second], &[])
        .await
        .unwrap();
    assert!(repo.get_identity(gail.id).await.unwrap().is_some());
    let enrolled = repo.list_enrollments_for_identity(gail.id).await.unwrap();
    assert_eq!(enrolled.len(), 2);

    // An existing person gains to their enrollments.
    repo.enroll(None, &[make_enrollment(gail.id)], &[])
        .await
        .unwrap();
    let enrolled = repo.list_enrollments_for_identity(gail.id).await.unwrap();
    assert_eq!(enrolled.len(), 3);

    let namesake = make_identity("Gail");
    let err = repo
        .enroll(Some(&namesake), &[make_enrollment(namesake.id)], &[])
        .await
        .unwrap_err();
    assert!(matches!(err, DbError::Conflict { .. }), "{err}");
    let gone = make_enrollment(FaceIdentityId::new());
    let err = repo.enroll(None, &[gone], &[]).await.unwrap_err();
    assert!(
        matches!(
            err,
            DbError::NotFound {
                entity: "face_identity",
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(repo.list_enrollments().await.unwrap().len(), 3);
}

/// The matcher loads every enrollment at once: all identities, oldest
/// first, with the embedding intact, whatever order they were added in.
async fn list_enrollments_spans_every_identity_oldest_first(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    assert!(repo.list_enrollments().await.unwrap().is_empty());
    let erin = make_identity("Erin");
    let finn = make_identity("Finn");
    repo.create_identity(&erin).await.unwrap();
    repo.create_identity(&finn).await.unwrap();
    let base = Timestamp::now();
    let at = |secs: i64| {
        base.checked_sub(jiff::SignedDuration::from_secs(secs))
            .unwrap()
    };
    let mut newest = make_enrollment(erin.id);
    newest.created_at = at(0);
    let mut oldest = make_enrollment(finn.id);
    oldest.created_at = at(20);
    let mut middle = make_enrollment(erin.id);
    middle.created_at = at(10);
    for e in [&newest, &oldest, &middle] {
        repo.add_enrollment(e).await.unwrap();
    }

    let all = repo.list_enrollments().await.unwrap();
    assert_eq!(
        all.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![oldest.id, middle.id, newest.id]
    );
    assert_eq!(all[0].identity_id, finn.id);
    assert_eq!(all[0].embedding, oldest.embedding);
}

async fn matches_round_trip(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool);
    let id = make_identity("Dave");
    repo.create_identity(&id).await.unwrap();
    let enr = make_enrollment(id.id);
    repo.add_enrollment(&enr).await.unwrap();
    let cid = CameraId::new();
    let m = FaceMatchRow {
        review_item_id: Some(ReviewItemId::new()),
        ..make_match(cid, id.id, enr.id)
    };
    repo.record_match(&m).await.unwrap();
    let listed = repo.list_matches_for_camera(cid, 10, 0).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].r#match.review_item_id, m.review_item_id);
    assert_eq!(
        repo.list_matches_for_identity(id.id, 10, 0)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// The migration ran on the empty database already; it is run again over
/// a person enrolled before faces were aligned.
async fn migration_0028_drops_enrollments_and_nothing_else(pool: Pool) {
    let repo = SqlxFaceRepo::new(pool.clone());
    let identity = make_identity("Erin");
    repo.create_identity(&identity).await.unwrap();
    let enrollment = make_enrollment(identity.id);
    repo.add_enrollment(&enrollment).await.unwrap();
    repo.record_match(&make_match(CameraId::new(), identity.id, enrollment.id))
        .await
        .unwrap();
    match pool.inner() {
        crate::pool::Inner::Sqlite(p) => {
            let sql = include_str!("../../../migrations/sqlite/0028_face_enrollment_reset.sql");
            sqlx::raw_sql(sql).execute(p).await.unwrap();
        }
        crate::pool::Inner::Postgres(p) => {
            let sql = include_str!("../../../migrations/postgres/0028_face_enrollment_reset.sql");
            sqlx::raw_sql(sql).execute(p).await.unwrap();
        }
    }
    assert!(repo.list_enrollments().await.unwrap().is_empty());
    assert!(repo.get_identity(identity.id).await.unwrap().is_some());
    let matches = repo
        .list_matches_for_identity(identity.id, 10, 0)
        .await
        .unwrap();
    assert_eq!(matches.len(), 1);
}
