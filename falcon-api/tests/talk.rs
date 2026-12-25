//! `POST /api/cameras/{id}/talk` (adr/0082): who may talk to which camera,
//! what it is sent, and what stays on record.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;

use async_trait::async_trait;
use falcon_api::{TalkError, Talkback, Talker};
use falcon_core::CameraId;
use falcon_db::{CameraRecord, Role};
use parking_lot::Mutex;
use serde_json::{Value, json};
use support::{ADMIN, Harness, OPERATOR, Options, VIEWER};
use tokio::sync::mpsc;

/// Which camera was sent which samples.
type Said = Vec<(CameraId, Vec<i16>)>;

/// A camera that answers as told, and what was said to it.
#[derive(Clone, Default)]
struct FakeSpeaker {
    refuse: Option<TalkError>,
    fail: Option<TalkError>,
    said: Arc<Mutex<Said>>,
}

struct FakeTalker(CameraId, FakeSpeaker);

#[async_trait]
impl Talkback for FakeSpeaker {
    async fn open(&self, camera: &CameraRecord) -> Result<Box<dyn Talker>, TalkError> {
        match &self.refuse {
            Some(e) => Err(e.clone()),
            None => Ok(Box::new(FakeTalker(camera.camera.id, self.clone()))),
        }
    }
}

#[async_trait]
impl Talker for FakeTalker {
    async fn say(self: Box<Self>, speech: &[i16]) -> Result<(), TalkError> {
        self.1.said.lock().push((self.0, speech.to_vec()));
        self.1.fail.map_or(Ok(()), Err)
    }
}

async fn harness(speaker: &FakeSpeaker) -> Harness {
    Harness::with(Options {
        talkback: Arc::new(speaker.clone()),
        ..Options::default()
    })
    .await
}

/// A camera that may be talked to.
async fn camera(h: &Harness) -> CameraId {
    let id = h.camera("gate").await;
    h.client
        .patch(&format!("/api/cameras/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "settings": { "talkback_enabled": true } }))
        .send()
        .await
        .assert_status(200);
    id
}

/// 8 kHz 16-bit mono.
fn wav(samples: &[i16]) -> Vec<u8> {
    let len = u32::try_from(samples.len() * 2).unwrap();
    let mut wav = [b"RIFF", &(len + 36).to_le_bytes()[..], b"WAVEfmt "].concat();
    wav.extend([16, 0, 0, 0, 1, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x80, 0x3e, 0, 0]);
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend(len.to_le_bytes());
    wav.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    wav
}

async fn talk(h: &Harness, token: &str, camera: CameraId, body: Vec<u8>) -> (u16, Value) {
    let res = h
        .client
        .post(&format!("/api/cameras/{camera}/talk"))
        .bearer(token)
        .body("audio/wav", body)
        .send()
        .await;
    let status = res.status().as_u16();
    let body = if status == 204 {
        Value::Null
    } else {
        res.json()
    };
    (status, body)
}

async fn talks_on_record(h: &Harness) -> Vec<(String, Option<String>)> {
    let audit = h.infra.repos.audit.list(None, None, 50, 0).await.unwrap();
    audit
        .into_iter()
        .filter(|entry| entry.action == "camera.talk")
        .map(|entry| (entry.actor, entry.resource_id))
        .collect()
}

#[tokio::test]
async fn an_operator_is_heard_and_on_record() {
    let speaker = FakeSpeaker::default();
    let h = harness(&speaker).await;
    let id = camera(&h).await;
    let (status, _) = talk(&h, OPERATOR, id, wav(&[1, -2, 3])).await;
    assert_eq!(status, 204);
    assert_eq!(*speaker.said.lock(), [(id, vec![1, -2, 3])]);
    let record = talks_on_record(&h).await;
    assert_eq!(record.len(), 1);
    assert_eq!(record[0].1, Some(id.to_string()));
}

/// Talking needs `operate`, and a camera one is not granted does not exist.
#[tokio::test]
async fn only_operators_of_the_camera_may_talk() {
    let speaker = FakeSpeaker::default();
    let h = harness(&speaker).await;
    let id = camera(&h).await;
    let (_, stranger) = h.account("oscar", Role::Operator).await;
    for (token, camera, expected) in [
        (VIEWER, id, 403),
        (stranger.as_str(), id, 404),
        (ADMIN, CameraId::new(), 404),
    ] {
        assert_eq!(talk(&h, token, camera, wav(&[1])).await.0, expected);
    }
    assert!(speaker.said.lock().is_empty());
    assert!(talks_on_record(&h).await.is_empty());
}

/// adr/0082: nobody talks through a camera until it is allowed to.
#[tokio::test]
async fn talk_back_is_off_until_turned_on() {
    let speaker = FakeSpeaker::default();
    let h = harness(&speaker).await;
    let id = h.camera("gate").await;
    let (status, problem) = talk(&h, ADMIN, id, wav(&[1])).await;
    assert_eq!(status, 422);
    let detail = problem["detail"].as_str().unwrap();
    assert!(detail.contains("talkback_enabled"), "{detail}");
    assert!(speaker.said.lock().is_empty());
}

#[tokio::test]
async fn audio_that_cannot_be_played_is_refused() {
    let speaker = FakeSpeaker::default();
    let h = harness(&speaker).await;
    let id = camera(&h).await;
    for body in [b"hello".to_vec(), wav(&[]), wav(&vec![0; 30 * 8_000 + 1])] {
        assert_eq!(talk(&h, OPERATOR, id, body).await.0, 400);
    }
    let (status, _) = talk(&h, OPERATOR, id, wav(&vec![0; 30 * 8_000])).await;
    assert_eq!(status, 204);
}

/// A camera that refuses was not talked to; one that hangs up was.
#[tokio::test]
async fn a_failure_says_why() {
    for (refuse, fail, expected, on_record) in [
        (Some(TalkError::Busy), None, 409, 0),
        (Some(TalkError::Unsupported("mute".into())), None, 422, 0),
        (Some(TalkError::Unreachable), None, 503, 0),
        (Some(TalkError::Internal), None, 500, 0),
        (None, Some(TalkError::Interrupted), 503, 1),
    ] {
        let why = refuse.clone().or(fail.clone()).unwrap().to_string();
        let speaker = FakeSpeaker {
            refuse,
            fail,
            ..FakeSpeaker::default()
        };
        let h = harness(&speaker).await;
        let id = camera(&h).await;
        let (status, problem) = talk(&h, OPERATOR, id, wav(&[1])).await;
        assert_eq!((status, &problem["detail"]), (expected, &json!(why)));
        assert_eq!(talks_on_record(&h).await.len(), on_record);
    }
}

/// A camera somebody never stops talking to. It tells when they start and
/// when they are cut off.
#[derive(Clone)]
struct EndlessTalk(mpsc::UnboundedSender<&'static str>);

struct EndlessTalker(mpsc::UnboundedSender<&'static str>);

impl Drop for EndlessTalker {
    fn drop(&mut self) {
        let _ = self.0.send("ended");
    }
}

#[async_trait]
impl Talkback for EndlessTalk {
    async fn open(&self, _camera: &CameraRecord) -> Result<Box<dyn Talker>, TalkError> {
        Ok(Box::new(EndlessTalker(self.0.clone())))
    }
}

#[async_trait]
impl Talker for EndlessTalker {
    async fn say(self: Box<Self>, _speech: &[i16]) -> Result<(), TalkError> {
        let _ = self.0.send("started");
        std::future::pending().await
    }
}

/// Over a real connection: hanging up stops the audio, and so does the
/// server shutting down, which is answered.
#[tokio::test]
async fn hanging_up_and_shutting_down_stop_the_audio() {
    let (tell, mut told) = mpsc::unbounded_channel();
    let h = Harness::with(Options {
        talkback: Arc::new(EndlessTalk(tell)),
        ..Options::default()
    })
    .await;
    let id = camera(&h).await;
    let service = falcon_api::service(h.api.clone()).unwrap();
    let router = falcon_api::with_api(axum::Router::new(), service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    let call = || {
        reqwest::Client::new()
            .post(format!("http://{address}/api/cameras/{id}/talk"))
            .bearer_auth(OPERATOR)
            .header("content-type", "audio/wav")
            .body(wav(&[1]))
            .send()
    };

    let caller = tokio::spawn(call());
    assert_eq!(told.recv().await, Some("started"));
    caller.abort();
    assert_eq!(told.recv().await, Some("ended"));

    let caller = tokio::spawn(call());
    assert_eq!(told.recv().await, Some("started"));
    h.api.context().shutdown.cancel();
    assert_eq!(told.recv().await, Some("ended"));
    assert_eq!(caller.await.unwrap().unwrap().status().as_u16(), 503);
}
