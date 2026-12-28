#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::{
    AlertAudience, AlertChannel, AlertChannelId, AlertChannelKind, AlertStore, ArmingMode,
    BroadcastEventBus, CameraGroupId, EventBus, QuietHours, ReviewSeverity,
};
use proptest::prelude::*;
use tokio::sync::Notify;

use super::*;
use crate::testing::{FakeCameras, FakeStore, TestClock};
use falcon_core::{
    AlertRule, AlertRuleId, FootageEvictedEvent, HealthStatus, ReplicaBacklog, SystemHealthEvent,
    UserId,
};

/// 2026-12-07T12:00:00Z.
fn noon() -> Timestamp {
    "2026-12-07T12:00:00Z".parse().unwrap()
}

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

struct Rig {
    store: Arc<FakeStore>,
    cameras: Arc<FakeCameras>,
    clock: Arc<TestClock>,
    monitor: FaultMonitor,
    camera: CameraId,
    user: UserId,
}

impl Rig {
    /// A household that is disarmed, with a camera and one user.
    fn new() -> Self {
        let store = Arc::new(FakeStore::default());
        store.arming.lock().unwrap().mode = ArmingMode::Off;
        let clock = Arc::new(TestClock::at(noon()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let engine = AlertEngine::new(
            store.clone() as Arc<dyn AlertStore>,
            bus,
            clock.clone(),
            Arc::new(Notify::new()),
        );
        let cameras = Arc::new(FakeCameras::default());
        let monitor = FaultMonitor::new(Arc::new(engine), cameras.clone(), clock.clone());
        let camera = CameraId::new();
        store.cameras.lock().unwrap().insert(camera, "Front".into());
        let rig = Self {
            store,
            cameras,
            clock,
            monitor,
            camera,
            user: UserId::new(),
        };
        rig.admit(rig.user, AlertAudience::All);
        rig
    }

    fn admit(&self, user: UserId, audience: AlertAudience) {
        self.store.audiences.lock().unwrap().insert(user, audience);
    }

    fn rule(&self, triggers: &[AlertTrigger]) -> AlertRule {
        AlertRule {
            id: AlertRuleId::new(),
            user_id: self.user,
            name: "Faults".into(),
            enabled: true,
            triggers: triggers.to_vec(),
            cameras: Vec::new(),
            camera_groups: Vec::new(),
            labels: vec!["person".into()],
            zones: vec!["porch".into()],
            severities: vec![ReviewSeverity::Alert],
            arming_modes: vec![ArmingMode::Away],
            faults_follow_arming: false,
            camera_offline_seconds: 30,
            replication_lag_seconds: 3_600,
            cooldown_seconds: 0,
            quiet_hours: None,
            created_at: noon(),
            updated_at: noon(),
        }
    }

    fn add(&self, rule: AlertRule) {
        self.store.rules.lock().unwrap().push(rule);
    }

    /// The camera's last frame came `frame` seconds ago, and its last
    /// footage ended `footage` seconds ago.
    fn delivers(&self, frame: Option<u64>, footage: Option<u64>) {
        *self.cameras.0.lock().unwrap() = vec![CameraDelivery {
            camera_id: self.camera,
            running_for: secs(86_400),
            last_frame_ago: frame.map(secs),
            last_footage_at: footage.map(|s| before(self.clock.now(), secs(s))),
        }];
    }

    /// `seconds` pass and the monitor checks; the triggers it raised.
    async fn after(&self, seconds: i64) -> Vec<AlertTrigger> {
        self.clock.advance(SignedDuration::from_secs(seconds));
        kinds(&self.monitor.check().await)
    }

    async fn health(&self, component: &str, status: HealthStatus) -> Vec<AlertNotification> {
        self.monitor
            .observe(Event {
                at: self.clock.now(),
                ..Event::new(EventPayload::SystemHealth(SystemHealthEvent {
                    component: component.into(),
                    status,
                    detail: Some(format!("{component} says so")),
                }))
            })
            .await
    }

    async fn evicted(&self, camera_id: CameraId) -> Vec<AlertNotification> {
        self.monitor
            .observe(Event {
                at: self.clock.now(),
                ..Event::new(EventPayload::FootageEvicted(FootageEvictedEvent {
                    camera_id,
                    limit: EvictionLimit::Disk,
                    chunks: 3,
                    event_chunks: 1,
                    bytes: 1_000,
                    started_at: before(noon(), secs(7_200)),
                    ended_at: before(noon(), secs(3_600)),
                }))
            })
            .await
    }
}

fn kinds(raised: &[AlertNotification]) -> Vec<AlertTrigger> {
    raised.iter().map(|n| n.trigger.unwrap()).collect()
}

const OFFLINE: AlertTrigger = AlertTrigger::CameraOffline;
const ONLINE: AlertTrigger = AlertTrigger::CameraOnline;

/// A camera whose frames stop raises exactly one offline alert, once they
/// have been gone as long as the rule asks, and exactly one online alert
/// when they return, however often it is checked, with the household
/// disarmed and the rule's cooldown running.
#[tokio::test]
async fn frames_that_stop_raise_one_offline_and_one_online_alert() {
    let rig = Rig::new();
    rig.add(AlertRule {
        cooldown_seconds: 3_600,
        ..rig.rule(&[OFFLINE, ONLINE])
    });
    rig.delivers(Some(0), Some(1));
    assert_eq!(rig.after(0).await, []);
    rig.delivers(Some(9), Some(10));
    assert_eq!(rig.after(9).await, []);
    rig.delivers(Some(29), Some(30));
    assert_eq!(rig.after(20).await, []);
    rig.delivers(Some(34), Some(35));
    assert_eq!(rig.after(5).await, [OFFLINE]);
    for gone in [39, 44, 4_000] {
        rig.delivers(Some(gone), Some(gone));
        assert_eq!(rig.after(5).await, []);
    }
    rig.delivers(Some(0), Some(4_005));
    assert_eq!(rig.after(5).await, [ONLINE]);
    for _ in 0..3 {
        rig.delivers(Some(0), Some(1));
        assert_eq!(rig.after(5).await, []);
    }

    let told = rig.store.notifications();
    assert_eq!(kinds(&told), [OFFLINE, ONLINE]);
    assert_eq!(told[0].title, "Front is offline");
    assert_eq!(told[0].body, "Faults · no video for 34 s");
    assert_eq!(told[1].title, "Front is back online");
    assert!(told.iter().all(|n| n.camera_id == Some(rig.camera)
        && n.review_item_id.is_none()
        && n.labels.is_empty()
        && !n.test));
}

/// A camera that never connected is offline from when it began running.
#[tokio::test]
async fn a_camera_that_never_delivered_is_offline() {
    let rig = Rig::new();
    rig.add(rig.rule(&[OFFLINE]));
    let mut never = CameraDelivery {
        camera_id: rig.camera,
        running_for: secs(29),
        last_frame_ago: None,
        last_footage_at: None,
    };
    *rig.cameras.0.lock().unwrap() = vec![never];
    assert_eq!(rig.after(0).await, []);
    never.running_for = secs(34);
    *rig.cameras.0.lock().unwrap() = vec![never];
    assert_eq!(rig.after(5).await, [OFFLINE]);
}

/// Restarting every camera, as a settings change does, neither ends an
/// outage nor begins another.
#[tokio::test]
async fn an_outage_spans_a_settings_change() {
    let rig = Rig::new();
    rig.add(rig.rule(&[OFFLINE, ONLINE]));
    rig.delivers(Some(60), None);
    assert_eq!(rig.after(0).await, [OFFLINE]);
    rig.cameras.0.lock().unwrap().clear();
    assert_eq!(rig.after(20).await, []);
    for running_for in [1, 60] {
        *rig.cameras.0.lock().unwrap() = vec![CameraDelivery {
            camera_id: rig.camera,
            running_for: secs(running_for),
            last_frame_ago: None,
            last_footage_at: None,
        }];
        assert_eq!(rig.after(5).await, []);
    }
    rig.delivers(Some(0), None);
    assert_eq!(rig.after(5).await, [ONLINE]);
}

/// Each rule's own `camera_offline_seconds` decides, at both ends: a blip
/// shorter than a rule asks about is no outage under it.
#[tokio::test]
async fn each_rule_sets_how_long_is_offline() {
    let rig = Rig::new();
    let patient = UserId::new();
    rig.admit(patient, AlertAudience::All);
    rig.add(rig.rule(&[ONLINE]));
    rig.add(AlertRule {
        user_id: patient,
        camera_offline_seconds: 300,
        ..rig.rule(&[OFFLINE, ONLINE])
    });
    rig.delivers(Some(60), None);
    assert_eq!(rig.after(0).await, []);
    rig.delivers(Some(0), Some(0));
    let raised = rig.monitor.check().await;
    assert_eq!(kinds(&raised), [ONLINE]);
    assert_eq!(raised[0].user_id, rig.user);
}

/// Fault alerts fire while disarmed, unless the rule opts out; then its
/// arming modes decide, and arming the household mid-fault raises it.
#[tokio::test]
async fn faults_ignore_arming_unless_the_rule_opts_out() {
    let rig = Rig::new();
    let follower = UserId::new();
    rig.admit(follower, AlertAudience::All);
    rig.add(rig.rule(&AlertTrigger::ALL));
    rig.add(AlertRule {
        user_id: follower,
        faults_follow_arming: true,
        ..rig.rule(&AlertTrigger::ALL)
    });
    rig.delivers(Some(60), None);
    let heard =
        |raised: Vec<AlertNotification>| raised.into_iter().map(|n| n.user_id).collect::<Vec<_>>();
    assert_eq!(heard(rig.monitor.check().await), [rig.user]);
    assert_eq!(
        heard(rig.health("storage:writes", HealthStatus::Degraded).await),
        [rig.user]
    );
    rig.store.arming.lock().unwrap().mode = ArmingMode::Home;
    assert_eq!(heard(rig.monitor.check().await), []);
    rig.store.arming.lock().unwrap().mode = ArmingMode::Away;
    assert_eq!(heard(rig.monitor.check().await), [follower, follower]);
}

/// A flapping camera is quiet for the cooldown at both ends, and one still
/// offline when the cooldown is over is told of then. Review items cool
/// down apart, so a person seen just before the camera goes hides nothing.
#[tokio::test]
async fn cooldown_holds_an_outage_back_and_then_tells_it() {
    let rig = Rig::new();
    let rule = AlertRule {
        cooldown_seconds: 600,
        ..rig.rule(&[AlertTrigger::ReviewItem, OFFLINE, ONLINE])
    };
    let seen = AlertNotification {
        id: falcon_core::AlertNotificationId::new(),
        user_id: rig.user,
        rule_id: Some(rule.id),
        trigger: Some(AlertTrigger::ReviewItem),
        camera_id: Some(rig.camera),
        review_item_id: Some(falcon_core::ReviewItemId::new()),
        fault_key: None,
        title: String::new(),
        body: String::new(),
        labels: Vec::new(),
        zones: Vec::new(),
        quiet: false,
        test: false,
        created_at: noon(),
    };
    rig.store.notifications.lock().unwrap().push(seen);
    rig.add(rule);
    rig.delivers(Some(30), None);
    assert_eq!(rig.after(0).await, [OFFLINE]);
    rig.delivers(Some(0), Some(0));
    assert_eq!(rig.after(5).await, [ONLINE]);
    rig.delivers(Some(30), None);
    assert_eq!(rig.after(40).await, []);
    rig.delivers(Some(0), Some(0));
    assert_eq!(rig.after(5).await, [], "its start was never told");
    rig.delivers(Some(30), None);
    assert_eq!(rig.after(40).await, []);
    rig.delivers(Some(600), None);
    assert_eq!(rig.after(570).await, [OFFLINE]);
}

/// A user hears of a fault once, through their oldest matching rule; a
/// rule for other cameras, or a user without the camera, hears nothing.
#[tokio::test]
async fn a_fault_follows_the_rules_cameras_and_grants() {
    let rig = Rig::new();
    let (granted, stranger) = (UserId::new(), UserId::new());
    let only = |c| AlertAudience::Only([c].into_iter().collect());
    rig.admit(granted, only(rig.camera));
    rig.admit(stranger, only(CameraId::new()));
    let (group, other_group) = (CameraGroupId::new(), CameraGroupId::new());
    rig.store
        .groups
        .lock()
        .unwrap()
        .insert(rig.camera, vec![group]);
    let first = AlertRule {
        camera_groups: vec![group],
        ..rig.rule(&[OFFLINE])
    };
    for rule in [
        AlertRule {
            cameras: vec![CameraId::new()],
            ..rig.rule(&[OFFLINE])
        },
        AlertRule {
            camera_groups: vec![other_group],
            ..rig.rule(&[OFFLINE])
        },
        first.clone(),
        rig.rule(&[OFFLINE]),
        AlertRule {
            user_id: granted,
            ..rig.rule(&[OFFLINE])
        },
        AlertRule {
            user_id: stranger,
            ..rig.rule(&[OFFLINE])
        },
    ] {
        rig.add(rule);
    }
    rig.delivers(Some(60), None);
    let raised = rig.monitor.check().await;
    let by: Vec<_> = raised.iter().map(|n| n.user_id).collect();
    assert_eq!(by, [rig.user, granted]);
    assert_eq!(raised[0].rule_id, Some(first.id));
}

/// A camera that delivers video nobody stores is in a gap, told once until
/// footage is stored again. One that is silent, or has only just returned,
/// is not.
#[tokio::test]
async fn video_that_is_not_stored_is_a_recording_gap() {
    const GAP: AlertTrigger = AlertTrigger::RecordingGap;
    let rig = Rig::new();
    rig.add(rig.rule(&[GAP]));
    // `seconds` later, with the last frame and footage that long ago then.
    let footage = |seconds, frame, stored| {
        rig.clock.advance(SignedDuration::from_secs(seconds));
        rig.delivers(Some(frame), Some(stored));
        rig.after(0)
    };
    assert_eq!(footage(0, 300, 300).await, [], "offline, not in a gap");
    assert_eq!(footage(5, 0, 305).await, [], "just returned");
    assert_eq!(footage(5, 0, 1).await, []);
    assert_eq!(footage(28, 0, 29).await, []);
    assert_eq!(footage(5, 0, 34).await, [GAP]);
    assert_eq!(footage(5, 0, 39).await, []);
    assert_eq!(footage(5, 0, 1).await, []);
    assert_eq!(footage(30, 0, 31).await, [GAP], "another gap");
    assert_eq!(
        rig.store.notifications()[0].body,
        "Faults · it sends video, but none was stored for 34 s"
    );
}

/// A clock set forward is no gap while footage is stored.
#[tokio::test]
async fn a_clock_set_forward_is_not_a_recording_gap() {
    let rig = Rig::new();
    rig.add(rig.rule(&[AlertTrigger::RecordingGap]));
    rig.delivers(Some(0), Some(3));
    assert_eq!(rig.after(0).await, []);
    rig.clock.advance(SignedDuration::from_hours(1));
    assert_eq!(rig.after(0).await, []);
}

/// A gap is told of 30 s after footage stops being stored, though the clock
/// was set back an hour just before.
#[tokio::test]
async fn a_clock_set_back_does_not_hide_a_recording_gap() {
    let rig = Rig::new();
    rig.add(rig.rule(&[AlertTrigger::RecordingGap]));
    rig.delivers(Some(0), Some(1));
    assert_eq!(rig.after(0).await, []);
    rig.clock.advance(SignedDuration::from_hours(-1));
    for stored in [1, 6, 11, 16, 21, 26] {
        rig.delivers(Some(0), Some(stored));
        assert_eq!(rig.after(0).await, []);
        rig.clock.advance(SignedDuration::from_secs(5));
    }
    rig.delivers(Some(0), Some(31));
    assert_eq!(rig.after(0).await, [AlertTrigger::RecordingGap]);
}

/// A camera restarted by a settings change, on a new meter that has seen no
/// footage, is in a gap 30 s after the restart and no sooner, whether or
/// not a check fell before its first frame.
#[tokio::test]
async fn a_restarted_camera_is_not_in_a_gap_since_before_the_restart() {
    const GAP: AlertTrigger = AlertTrigger::RecordingGap;
    for check_before_first_frame in [false, true] {
        let rig = Rig::new();
        rig.add(rig.rule(&[GAP]));
        let restarted = |running_for, last_frame_ago: Option<u64>| {
            *rig.cameras.0.lock().unwrap() = vec![CameraDelivery {
                camera_id: rig.camera,
                running_for: secs(running_for),
                last_frame_ago: last_frame_ago.map(secs),
                last_footage_at: None,
            }];
        };
        rig.delivers(Some(0), Some(1));
        assert_eq!(rig.after(0).await, []);
        rig.clock.advance(SignedDuration::from_secs(7_200));
        rig.delivers(Some(0), Some(1));
        assert_eq!(rig.after(0).await, []);
        restarted(3, (!check_before_first_frame).then_some(0));
        assert_eq!(rig.after(5).await, [], "just restarted");
        restarted(8, Some(0));
        assert_eq!(rig.after(5).await, []);
        restarted(28, Some(0));
        assert_eq!(rig.after(20).await, []);
        restarted(38, Some(0));
        assert_eq!(rig.after(10).await, [GAP]);
        let lasted = if check_before_first_frame { 30 } else { 38 };
        assert_eq!(
            rig.store.notifications()[0].body,
            format!("Faults · it sends video, but none was stored for {lasted} s")
        );
    }
}

/// A degraded store is told of once until it recovers, to every account;
/// components that are no store raise nothing.
#[tokio::test]
async fn a_degraded_store_is_told_once_until_it_recovers() {
    let rig = Rig::new();
    let viewer = UserId::new();
    rig.admit(viewer, AlertAudience::Only([].into_iter().collect()));
    let rule = AlertRule {
        cameras: vec![CameraId::new()],
        ..rig.rule(&[AlertTrigger::StorageFailure])
    };
    rig.add(rule.clone());
    rig.add(AlertRule {
        id: AlertRuleId::new(),
        user_id: viewer,
        ..rule
    });
    for quiet in ["cv:persistence", "settings", "storage:disk"] {
        assert!(rig.health(quiet, HealthStatus::Degraded).await.is_empty());
    }
    let raised = rig.health("storage:writes", HealthStatus::Degraded).await;
    assert_eq!(raised.len(), 2);
    assert_eq!(raised[0].title, "Storage problem");
    assert_eq!(raised[0].body, "Faults · storage:writes says so");
    assert_eq!(raised[0].camera_id, None);
    assert_eq!(rig.after(5).await, []);
    let other = rig.health("storage:identity", HealthStatus::Down).await;
    assert_eq!(other.len(), 2, "another store's fault");
    assert!(
        rig.health("storage:writes", HealthStatus::Up)
            .await
            .is_empty()
    );
    assert_eq!(rig.after(5).await, []);
    let again = rig.health("storage:writes", HealthStatus::Degraded).await;
    assert_eq!(again.len(), 2);
}

/// One spell of eviction is one alert however many passes and cameras it
/// takes, and its cooldown spans cameras; the next spell is another.
#[tokio::test]
async fn a_spell_of_eviction_is_one_alert() {
    let rig = Rig::new();
    let mine = UserId::new();
    let other = CameraId::new();
    rig.admit(mine, AlertAudience::Only([other].into_iter().collect()));
    let rule = AlertRule {
        cooldown_seconds: 60,
        ..rig.rule(&[AlertTrigger::FootageEvicted])
    };
    rig.add(rule.clone());
    rig.add(AlertRule {
        id: AlertRuleId::new(),
        user_id: mine,
        ..rule
    });
    rig.health("storage:disk", HealthStatus::Degraded).await;
    let raised = rig.evicted(rig.camera).await;
    assert_eq!(raised.len(), 1);
    assert_eq!(raised[0].title, "Footage from Front deleted early");
    assert_eq!(
        raised[0].body,
        "Faults · the disk is short of room: 2026-12-07T10:00:00Z to \
         2026-12-07T11:00:00Z is gone, events included"
    );
    // The other user hears through the camera they may see.
    let raised = rig.evicted(other).await;
    assert_eq!(raised.iter().map(|n| n.user_id).collect::<Vec<_>>(), [mine]);
    assert!(rig.evicted(rig.camera).await.is_empty());
    rig.health("storage:disk", HealthStatus::Up).await;
    rig.clock.advance(SignedDuration::from_secs(1));
    rig.health("storage:disk", HealthStatus::Degraded).await;
    assert!(rig.evicted(other).await.is_empty(), "cooling down");
    rig.clock.advance(SignedDuration::from_secs(60));
    assert_eq!(rig.evicted(other).await.len(), 2);
}

/// A settings change mid-spell makes a new sweeper, whose health starts
/// afresh: the old one's recovery never comes. Its next spell is told.
#[tokio::test]
async fn eviction_is_told_again_after_a_recovery_that_never_came() {
    let rig = Rig::new();
    rig.add(rig.rule(&[AlertTrigger::FootageEvicted]));
    for spell in 0..2 {
        rig.clock.advance(SignedDuration::from_secs(3_600));
        rig.health("storage:disk", HealthStatus::Degraded).await;
        assert_eq!(rig.evicted(rig.camera).await.len(), 1, "spell {spell}");
        assert!(rig.evicted(rig.camera).await.is_empty());
    }
}

/// An off-site copy is told of once it is as far behind as the rule asks,
/// and again only after it caught up.
#[tokio::test]
async fn replication_lags_past_the_rules_threshold() {
    const LAG: AlertTrigger = AlertTrigger::ReplicationLag;
    let rig = Rig::new();
    rig.add(rig.rule(&[LAG]));
    let owed_for = |seconds: u64| {
        *rig.store.backlogs.lock().unwrap() = vec![ReplicaBacklog {
            target: "s3://offsite".into(),
            oldest_queued_at: before(rig.clock.now(), secs(seconds)),
        }];
    };
    owed_for(3_000);
    assert_eq!(rig.after(0).await, []);
    assert_eq!(rig.after(590).await, []);
    assert_eq!(rig.after(5).await, [], "checked once a minute");
    assert_eq!(rig.after(55).await, [LAG]);
    owed_for(4_000);
    assert_eq!(rig.after(60).await, []);
    owed_for(0);
    assert_eq!(rig.after(1).await, []);
    rig.store.backlogs.lock().unwrap().clear();
    assert_eq!(rig.after(60).await, []);
    owed_for(4_000);
    assert_eq!(rig.after(60).await, [LAG]);
    let told = rig.store.notifications();
    assert_eq!(told[0].title, "Off-site copy is behind");
    assert_eq!(told[0].body, "Faults · s3://offsite is 60 min behind");
}

/// A notification the store refuses is raised at the next check, at either
/// end of an outage.
#[tokio::test]
async fn a_failed_evaluation_is_tried_again() {
    let rig = Rig::new();
    rig.add(rig.rule(&[OFFLINE, ONLINE]));
    for (frame, trigger) in [(60, OFFLINE), (0, ONLINE)] {
        rig.delivers(Some(frame), None);
        *rig.store.fail_next_record.lock().unwrap() = true;
        assert_eq!(rig.after(0).await, []);
        assert_eq!(rig.after(0).await, [trigger]);
        assert_eq!(rig.after(0).await, []);
    }
}

/// Events lost to lag may have held a recovery: what was degraded is
/// forgotten, so the next failure is heard.
#[tokio::test]
async fn lost_events_do_not_hide_the_next_failure() {
    let rig = Rig::new();
    rig.add(rig.rule(&[AlertTrigger::StorageFailure]));
    assert_eq!(
        rig.health("storage:writes", HealthStatus::Degraded)
            .await
            .len(),
        1
    );
    rig.monitor
        .observe(Event::new(EventPayload::Lagged { lost: 3 }))
        .await;
    rig.clock.advance(SignedDuration::from_secs(1));
    assert_eq!(
        rig.health("storage:writes", HealthStatus::Degraded)
            .await
            .len(),
        1
    );
}

/// A fault takes the channels a review item does: one delivery each, but
/// no push in quiet hours.
#[tokio::test]
async fn quiet_hours_spare_the_phone() {
    let rig = Rig::new();
    rig.add(AlertRule {
        quiet_hours: Some(QuietHours {
            start_minute: 12 * 60,
            end_minute: 13 * 60,
            utc_offset_minutes: 0,
        }),
        ..rig.rule(&[OFFLINE])
    });
    for kind in [AlertChannelKind::Webhook, AlertChannelKind::UnifiedPush] {
        rig.store.channels.lock().unwrap().push(AlertChannel {
            id: AlertChannelId::new(),
            user_id: rig.user,
            name: kind.as_str().into(),
            kind,
            url: "http://example.invalid/".into(),
            secret: None,
            created_at: noon(),
        });
    }
    rig.delivers(Some(60), None);
    let raised = rig.monitor.check().await;
    assert!(raised[0].quiet);
    assert_eq!(rig.store.deliveries().len(), 1);
}

proptest! {
    /// Whatever a camera does, a user is never told twice running that it
    /// is offline or that it is online, and once it delivers video the
    /// last word is never that it is offline.
    #[test]
    fn offline_and_online_alternate(
        steps in proptest::collection::vec((any::<bool>(), 1u64..90), 1..60),
        cooldown_seconds in prop_oneof![Just(0u32), 1u32..400],
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async {
            let rig = Rig::new();
            rig.add(AlertRule { cooldown_seconds, ..rig.rule(&[OFFLINE, ONLINE]) });
            let mut silent_for = 0;
            for (delivering, seconds) in steps {
                silent_for = if delivering { 0 } else { silent_for + seconds };
                rig.delivers(Some(silent_for), None);
                rig.after(i64::try_from(seconds).unwrap()).await;
                let told = kinds(&rig.store.notifications());
                for (i, trigger) in told.iter().enumerate() {
                    let want = if i % 2 == 0 { OFFLINE } else { ONLINE };
                    prop_assert_eq!(*trigger, want);
                }
                if delivering {
                    prop_assert_ne!(told.last(), Some(&OFFLINE));
                }
            }
            Ok(())
        })?;
    }
}
