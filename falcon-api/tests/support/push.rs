//! A Web Push server of one fixed key.

use async_trait::async_trait;
use falcon_core::{PortError, PushKeys, PushServer};

pub const KEY: &str = "BP4z9KsN6nGRTbVYI";
pub const SERVICE: &str = "https://web.push.apple.com/";

/// Takes any subscription at [`SERVICE`]. The real check is
/// `falcon-alerts`' to test.
pub struct FakePush;

#[async_trait]
impl PushServer for FakePush {
    async fn public_key(&self) -> Result<String, PortError> {
        Ok(KEY.to_owned())
    }

    fn refusal(&self, endpoint: &str, _: &PushKeys) -> Option<String> {
        (!endpoint.starts_with(SERVICE)).then(|| "not a push service".to_owned())
    }
}
