//! `/api/review/search` and `/api/review/summary` (adr/0069): review items
//! by what was in them, and the caller's own reviewed mark.

use std::collections::BTreeSet;
use std::sync::Arc;

use falcon_core::{CameraId, MAX_UTC_OFFSET_MINUTES, ReviewItemId};
use falcon_db::{ReviewCursor, ReviewFilter};
use jiff::Timestamp;
use kynos::error::rejection::QueryRejection;
use kynos::extract::params::query::{DecodeQuery, EncodeQuery, QueryParams};
use kynos::prelude::*;
use kynos::schema::registry::Registry;
use serde::Deserialize;
use uuid::Uuid;

use super::{ReviewPath, describe, load};
use crate::auth::Principal;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::camera_groups::camera_filter;
use crate::routes::me::account;
use crate::routes::{DEFAULT_LIMIT, MAX_LIMIT};
use crate::security::{Caller, View, principal};
use crate::types::{FaceLabel, ReviewDay, ReviewPage, ReviewSeverity, ReviewedItem};

/// What was in the review items to search or count. An item must pass every
/// filter given, here and in [`ReviewState`]; each of these repeats, and
/// passes on any of its values.
#[derive(Debug, Default, PartialEq, Deserialize, Schema)]
pub(crate) struct ReviewContent {
    /// Only these cameras' items. Repeat for several.
    #[serde(default)]
    pub camera_id: Vec<Uuid>,
    /// Only items of these camera groups' members the caller may see; a
    /// group the caller may not see has none. Repeat for several.
    #[serde(default)]
    pub group_id: Vec<Uuid>,
    /// Only items that tracked one of these labels. Repeat for several.
    #[serde(default)]
    pub label: Vec<String>,
    /// Only items in which a face of one of these identities matched.
    /// Repeat for several.
    #[serde(default)]
    pub identity_id: Vec<Uuid>,
    /// Only items an object of which counted in a zone of one of these
    /// names. Repeat for several.
    #[serde(default)]
    pub zone: Vec<String>,
    /// Only items during which somebody whose face has one of these labels
    /// was in view, their face seen then or earlier. Repeat for several: all
    /// three find every item with a face.
    #[serde(default)]
    pub face: Vec<FaceLabel>,
}

// Written out because the derives read and write one value per parameter.
// The description comes from the schema, where an array is `form` style with
// `explode`: the repeated parameter these read and write.
impl QueryParams for ReviewContent {}

impl DecodeQuery for ReviewContent {
    fn decode(query: Option<&str>) -> Result<Self, QueryRejection> {
        fn id(name: &str, value: &str) -> Result<Uuid, QueryRejection> {
            value
                .parse()
                .map_err(|e: uuid::Error| QueryRejection::Invalid {
                    name: name.to_owned(),
                    detail: e.to_string(),
                })
        }
        let mut out = Self::default();
        for (name, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match &*name {
                "camera_id" => out.camera_id.push(id(&name, &value)?),
                "group_id" => out.group_id.push(id(&name, &value)?),
                "label" => out.label.push(value.into_owned()),
                "identity_id" => out.identity_id.push(id(&name, &value)?),
                "zone" => out.zone.push(value.into_owned()),
                "face" => out
                    .face
                    .push(value.parse().map_err(|_| QueryRejection::Invalid {
                        name: name.to_string(),
                        detail: "expected known, unknown or cant_tell".to_owned(),
                    })?),
                _ => {}
            }
        }
        Ok(out)
    }
}

impl EncodeQuery for ReviewContent {
    fn encode(&self) -> String {
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for (name, ids) in [
            ("camera_id", &self.camera_id),
            ("group_id", &self.group_id),
            ("identity_id", &self.identity_id),
        ] {
            out.extend_pairs(ids.iter().map(|id| (name, id.to_string())));
        }
        for (name, texts) in [("label", &self.label), ("zone", &self.zone)] {
            out.extend_pairs(texts.iter().map(|text| (name, text)));
        }
        out.extend_pairs(self.face.iter().map(|label| ("face", label.to_string())));
        out.finish()
    }
}

/// How the review items to search or count stand.
#[derive(Debug, Default, PartialEq, Schema, QueryParams)]
pub(crate) struct ReviewState {
    /// Only items in which one of the labels asked for, or any label when
    /// none is, scored at least this: 0 to 1.
    #[schema(minimum = 0, maximum = 1)]
    pub min_score: Option<f32>,
    /// Only alerts, or only detections.
    pub severity: Option<ReviewSeverity>,
    /// Only items that started at or after this instant.
    pub since: Option<Timestamp>,
    /// Only items that started before this instant.
    pub until: Option<Timestamp>,
    /// `true` only items the caller reviewed, `false` only the rest.
    pub reviewed: Option<bool>,
    /// `true` only bookmarked items, `false` only the rest.
    pub bookmarked: Option<bool>,
    /// `true` only false positives, `false` only the rest.
    pub false_positive: Option<bool>,
}

/// Two groups of query parameters read as one: an operation extracts its
/// query only once.
#[derive(Debug)]
pub(crate) struct Both<A, B>(A, B);

impl<A: Schema, B> Schema for Both<A, B> {
    /// Never described as a schema: [`QueryParams::parameters`] is what an
    /// operation lists.
    fn schema(registry: &mut Registry) -> kynos::openapi::Schema {
        A::schema(registry)
    }
}

impl<A: QueryParams, B: QueryParams> QueryParams for Both<A, B> {
    fn parameters(registry: &mut Registry) -> Vec<kynos::openapi::Parameter> {
        let mut all = A::parameters(registry);
        all.extend(B::parameters(registry));
        all
    }

    fn constraint_types() -> Vec<&'static str> {
        let mut all = A::constraint_types();
        all.extend(B::constraint_types());
        all
    }
}

impl<A: DecodeQuery, B: DecodeQuery> DecodeQuery for Both<A, B> {
    fn decode(query: Option<&str>) -> Result<Self, QueryRejection> {
        Ok(Self(A::decode(query)?, B::decode(query)?))
    }
}

impl<A: EncodeQuery, B: EncodeQuery> EncodeQuery for Both<A, B> {
    fn encode(&self) -> String {
        let mut groups = [self.0.encode(), self.1.encode()].to_vec();
        groups.retain(|g| !g.is_empty());
        groups.join("&")
    }
}

/// Which page of a search to return.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct SearchPage {
    /// The `next_cursor` of the page before, sent with the same filters;
    /// the first page when absent.
    pub cursor: Option<String>,
    /// Items to return: 50 when absent, at most 500, at least 1.
    pub limit: Option<u32>,
}

/// Which day an item counts towards.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct DayOffset {
    /// The offset from UTC days are cut at, in minutes: 0 when absent.
    pub utc_offset_minutes: Option<i32>,
}

/// Where a page ended, opaque to clients.
fn encode_cursor(cursor: ReviewCursor) -> String {
    format!("{}_{}", cursor.started_at.as_nanosecond(), cursor.id)
}

fn decode_cursor(text: &str) -> Result<ReviewCursor, ApiError> {
    text.split_once('_')
        .and_then(|(at, id)| {
            Some(ReviewCursor {
                started_at: Timestamp::from_nanosecond(at.parse().ok()?).ok()?,
                id: ReviewItemId::from_uuid(id.parse().ok()?),
            })
        })
        .ok_or_else(|| ApiError::BadRequest("cursor is not one a search returned".into()))
}

/// Every filter search and the summary share.
type ReviewSelection = Both<ReviewContent, ReviewState>;

/// The repository filter for what `caller` asked, never wider than the
/// cameras they are granted.
async fn filter(
    api: &ApiContext,
    caller: &Principal,
    Both(content, state): ReviewSelection,
) -> Result<ReviewFilter, ApiError> {
    let mut cameras: Option<BTreeSet<CameraId>> =
        caller.cameras.filter().map(|c| c.into_iter().collect());
    if !content.group_id.is_empty() {
        let mut members = BTreeSet::new();
        for group in BTreeSet::from_iter(content.group_id) {
            // A named group always narrows, so this is never `None`.
            members.extend(
                camera_filter(api, caller, Some(group))
                    .await?
                    .unwrap_or_default(),
            );
        }
        cameras = Some(members);
    }
    if !content.camera_id.is_empty() {
        let named = content.camera_id.into_iter().map(CameraId::from_uuid);
        cameras = Some(match cameras {
            Some(allowed) => named.filter(|c| allowed.contains(c)).collect(),
            None => named.collect(),
        });
    }
    Ok(ReviewFilter {
        cameras: cameras.map(|c| c.into_iter().collect()),
        severity: state.severity.map(Into::into),
        since: state.since,
        until: state.until,
        bookmarked: state.bookmarked,
        false_positive: state.false_positive,
        labels: content.label,
        min_score: state.min_score,
        zones: content.zone,
        identities: content.identity_id.into_iter().map(Into::into).collect(),
        faces: content.face.into_iter().map(Into::into).collect(),
        reviewed: state.reviewed,
        viewer: caller.user_id,
        ..ReviewFilter::default()
    })
}

/// Searches review items by what was in them, newest first, each with
/// whether the caller reviewed it. An object Falcon tracked is found through
/// the item that grouped it. Follow `next_cursor` for the next page: items
/// that arrive meanwhile neither repeat nor hide any.
#[kynos::get("/review/search")]
pub(crate) async fn search_review_items(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(Both(asked, page)): Query<Both<ReviewSelection, SearchPage>>,
) -> Result<Json<ReviewPage>, ApiError> {
    let caller = principal(caller.into_inner());
    let after = page.cursor.as_deref().map(decode_cursor).transpose()?;
    let limit = page.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let filter = filter(&api, &caller, asked).await?;
    let reviews = &api.repositories.reviews;
    // One more than asked for says whether there is a next page.
    let mut rows = reviews.search(&filter, after, limit + 1).await?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next_cursor = rows.last().filter(|_| more).map(|last| {
        encode_cursor(ReviewCursor {
            started_at: last.item.started_at,
            id: last.item.id,
        })
    });
    let mut items: Vec<ReviewedItem> = rows.into_iter().map(ReviewedItem::from).collect();
    describe(&api, items.iter_mut().map(|entry| &mut entry.item)).await?;
    Ok(Json(ReviewPage { items, next_cursor }))
}

/// Counts the review items a search would return by the day they started on
/// and severity, newest day first. A day without any is left out.
#[kynos::get("/review/summary")]
pub(crate) async fn summarize_review_items(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(Both(asked, day)): Query<Both<ReviewSelection, DayOffset>>,
) -> Result<Json<Vec<ReviewDay>>, ApiError> {
    let caller = principal(caller.into_inner());
    let offset = day.utc_offset_minutes.unwrap_or(0);
    if !(-MAX_UTC_OFFSET_MINUTES..=MAX_UTC_OFFSET_MINUTES).contains(&offset) {
        return Err(ApiError::BadRequest(format!(
            "utc_offset_minutes must be -{MAX_UTC_OFFSET_MINUTES} to {MAX_UTC_OFFSET_MINUTES}"
        )));
    }
    let filter = filter(&api, &caller, asked).await?;
    let days = api.repositories.reviews.summary(&filter, offset).await?;
    Ok(Json(days.into_iter().map(ReviewDay::from).collect()))
}

/// Set or clear the caller's own reviewed mark, then answer the item.
async fn set_reviewed(
    api: &ApiContext,
    caller: Scoped<Caller, View>,
    id: Uuid,
    at: Option<Timestamp>,
) -> Result<Json<ReviewedItem>, ApiError> {
    let caller = principal(caller.into_inner());
    let user = account(&caller)?;
    let id = ReviewItemId::from_uuid(id);
    let item = load(api, &caller, id).await?;
    api.repositories.reviews.set_reviewed(user, id, at).await?;
    Ok(Json(ReviewedItem {
        item,
        reviewed_at: at,
    }))
}

/// Marks a review item reviewed by the caller now. The mark is theirs
/// alone: other users see neither it nor any change to the item.
#[kynos::put("/review/{review_item_id}/reviewed")]
pub(crate) async fn mark_review_item_reviewed(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewedItem>, ApiError> {
    set_reviewed(&api, caller, path.review_item_id, Some(Timestamp::now())).await
}

/// Clears the caller's own reviewed mark from a review item.
#[kynos::delete("/review/{review_item_id}/reviewed")]
pub(crate) async fn clear_review_item_reviewed(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewedItem>, ApiError> {
    set_reviewed(&api, caller, path.review_item_id, None).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// A cursor names the same place once read back, to the nanosecond.
        #[test]
        fn a_cursor_round_trips(at in -377_705_023_201_000_000_000_i128..253_402_207_200_000_000_000, id: u128) {
            let cursor = ReviewCursor {
                started_at: Timestamp::from_nanosecond(at).unwrap(),
                id: ReviewItemId::from_uuid(Uuid::from_u128(id)),
            };
            prop_assert_eq!(decode_cursor(&encode_cursor(cursor)).unwrap(), cursor);
        }

        /// What the typed URI writes is what a request reads.
        #[test]
        fn a_selection_round_trips(
            ids in proptest::collection::vec(any::<u128>(), 0..3),
            label in proptest::collection::vec(".*", 0..3),
            zone in proptest::collection::vec(".*", 0..3),
            face in proptest::sample::subsequence(
                vec![FaceLabel::Known, FaceLabel::Unknown, FaceLabel::CantTell], 0..=3),
            min_score in proptest::option::of(0.0_f32..=1.0),
            reviewed in proptest::option::of(any::<bool>()),
        ) {
            let asked = Both(
                ReviewContent {
                    camera_id: ids.iter().copied().map(Uuid::from_u128).collect(),
                    group_id: ids.iter().rev().copied().map(Uuid::from_u128).collect(),
                    label,
                    identity_id: ids.iter().skip(1).copied().map(Uuid::from_u128).collect(),
                    zone,
                    face,
                },
                ReviewState { min_score, reviewed, ..ReviewState::default() },
            );
            let read = ReviewSelection::decode(Some(&asked.encode())).unwrap();
            prop_assert_eq!(read.0, asked.0);
            prop_assert_eq!(read.1, asked.1);
        }

        #[test]
        fn a_made_up_cursor_is_refused_not_a_panic(text in ".*") {
            prop_assume!(!text.contains('_'));
            prop_assert!(decode_cursor(&text).is_err());
        }
    }

    #[test]
    fn lists_repeat_and_bad_values_are_refused() {
        let Both(content, state) = ReviewSelection::decode(Some(
            "label=person&label=a%2Cb+c&min_score=0.5&zone=&unknown=1",
        ))
        .unwrap();
        assert_eq!(content.label, ["person", "a,b c"]);
        assert_eq!(content.zone, [""]);
        assert_eq!(state.min_score, Some(0.5));
        for bad in [
            "min_score=NaN",
            "min_score=1.1",
            "min_score=-0.1",
            "camera_id=front",
            "since=today",
            "reviewed=yes",
            "face=friend",
        ] {
            assert!(ReviewSelection::decode(Some(bad)).is_err(), "{bad}");
        }
    }
}
