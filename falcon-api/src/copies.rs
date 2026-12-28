//! Who took a copy of which footage (adr/0095).
//!
//! A download is many requests: a player or a resumed download asks for one
//! range after another. [`Copies`] remembers the ones just audited, so a
//! download is one entry and not one for each request.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use falcon_core::ClipRange;
use parking_lot::Mutex;

use crate::auth::Principal;
use crate::context::ApiContext;
use crate::routes::write_audit;
use crate::types::AuditedFootage;

/// Requests for a file this long after one before it are the same download.
const SAME_DOWNLOAD: Duration = Duration::from_secs(600);

/// The downloads under way: who, of what, and when last asked for.
#[derive(Debug, Default)]
pub struct Copies(Mutex<HashMap<(String, String), Instant>>);

impl Copies {
    /// Whether this request begins a download, rather than going on with one.
    fn begins(&self, actor: &str, file: &str, now: Instant) -> bool {
        let mut under_way = self.0.lock();
        under_way.retain(|_, asked| now.saturating_duration_since(*asked) < SAME_DOWNLOAD);
        let key = (actor.to_owned(), file.to_owned());
        under_way.insert(key, now).is_none()
    }
}

/// Audit that `caller` did `action` with footage of `range`, as `resource`
/// `id`.
pub(crate) async fn audit(
    api: &ApiContext,
    caller: &Principal,
    action: &str,
    (resource, id): (&str, String),
    range: ClipRange,
) {
    let footage = AuditedFootage {
        camera_id: range.camera_id.as_uuid(),
        from: range.from,
        to: range.to,
    };
    let mut details = serde_json::Map::new();
    details.insert("footage".into(), serde_json::json!(footage));
    write_audit(
        api,
        caller.actor(),
        action,
        resource,
        Some(id),
        Some(details),
    )
    .await;
}

/// [`audit`] a download, once however many requests it takes.
pub(crate) async fn audit_download(
    api: &ApiContext,
    caller: &Principal,
    action: &str,
    (resource, id): (&str, String),
    range: ClipRange,
) {
    let file = format!("{resource} {id} {} {}", range.from, range.to);
    if api.copies.begins(&caller.actor(), &file, Instant::now()) {
        audit(api, caller, action, (resource, id), range).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_is_one_until_it_has_long_stopped() {
        let copies = Copies::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(copies.begins("user:a", "x", at(0)));
        assert!(!copies.begins("user:a", "x", at(500)));
        assert!(!copies.begins("user:a", "x", at(1_000)), "it goes on");
        assert!(copies.begins("user:b", "x", at(1_000)), "someone else's");
        assert!(copies.begins("user:a", "y", at(1_000)), "another file");
        assert!(copies.begins("user:a", "x", at(1_600)), "it had stopped");
        assert_eq!(copies.0.lock().len(), 1, "what has stopped is forgotten");
    }
}
