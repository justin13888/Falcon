//! `falcon cameras`: list, show, add, change and remove cameras.

use eyre::{Result, WrapErr as _, bail, ensure, eyre};
use falcon_client::types::{
    AddCamera, AddCameraCredentials, AddCameraRequired, AddCameraSettings, Camera,
    CameraSettingsPatchMotionSource as MotionSource, UpdateCamera, UpdateCameraCredentials,
    UpdateCameraSettings,
};
use falcon_client::{Client, ListCamerasParams, Nullable};
use uuid::Uuid;

use super::api::{PAGE, body, print_fields, print_json, print_table, printable, sent};
use super::args::{CameraChangeArgs, CamerasArgs, CamerasCommand, MotionSourceArg};
use super::{block_on, coverage, session};
use crate::args::TransportArg;

/// Run `falcon cameras`.
///
/// # Errors
///
/// When not signed in, when no camera or several have the name, or when the server
/// refuses the change.
pub fn cameras(args: CamerasArgs) -> Result<()> {
    let client = session::connect(&args.remote)?;
    block_on(run(&client, args))
}

async fn run(client: &Client, args: CamerasArgs) -> Result<()> {
    let json = args.remote.json;
    match args.command {
        CamerasCommand::List => {
            let cameras = all(client).await?;
            if json {
                return print_json(&cameras);
            }
            let rows = cameras.into_iter().map(|c| {
                let detail = c.state_detail.into_option().unwrap_or_default();
                [c.name, c.id.to_string(), c.state.as_str().into(), detail]
            });
            print_table(["NAME", "ID", "STATE", "DETAIL"], rows);
            Ok(())
        }
        CamerasCommand::Show { camera } => {
            let camera = find(client, &camera).await?;
            if json {
                print_json(&camera)
            } else {
                print_fields(&camera)
            }
        }
        CamerasCommand::Add { name, url, changes } => {
            let camera = body(
                client
                    .add_camera(addition(name, url.into(), changes)?)
                    .await,
            )?;
            report("added", &camera, json)
        }
        CamerasCommand::Update {
            camera,
            name,
            url,
            clear_credentials,
            changes,
        } => {
            let mut update = update(changes)?;
            update.name = sent(name);
            update.url = sent(url.map(Into::into));
            update.clear_credentials = sent(clear_credentials.then_some(true));
            ensure!(
                update != UpdateCamera::default(),
                "nothing to change: pass at least one option"
            );
            let id = find(client, &camera).await?.id;
            let camera = body(client.update_camera(id, update).await)?;
            report("updated", &camera, json)
        }
        CamerasCommand::Coverage(args) => coverage::run(client, args, json).await,
        CamerasCommand::Remove { camera, yes } => {
            let camera = find(client, &camera).await?;
            let name = printable(&camera.name);
            if !yes {
                bail!(
                    "removing '{name}' ({}) deletes everything it recorded: pass --yes to do it",
                    camera.id
                );
            }
            body(client.remove_camera(camera.id).await)?;
            if json {
                return print_json(&camera);
            }
            println!("removed camera '{name}' ({})", camera.id);
            Ok(())
        }
    }
}

/// Say what was done to `camera`.
fn report(done: &str, camera: &Camera, json: bool) -> Result<()> {
    if json {
        return print_json(camera);
    }
    println!(
        "{done} camera '{}' ({})",
        printable(&camera.name),
        camera.id
    );
    Ok(())
}

/// Every camera the caller may see.
pub(super) async fn all(client: &Client) -> Result<Vec<Camera>> {
    let mut cameras = Vec::new();
    for offset in (0..).step_by(PAGE as usize) {
        let page = ListCamerasParams::default().limit(PAGE).offset(offset);
        let page = body(client.list_cameras(page).await)?;
        let last = page.len() < PAGE as usize;
        cameras.extend(page);
        if last {
            break;
        }
    }
    Ok(cameras)
}

/// The camera `wanted` names, by id or by name. An older server lets two
/// cameras share a name, and picking one could remove the wrong one's footage.
pub(super) async fn find(client: &Client, wanted: &str) -> Result<Camera> {
    if let Ok(id) = wanted.parse::<Uuid>() {
        return body(client.get_camera(id).await);
    }
    let mut named = all(client).await?;
    named.retain(|c| c.name == wanted);
    if named.len() > 1 {
        let ids: Vec<String> = named.iter().map(|c| c.id.to_string()).collect();
        bail!(
            "{} cameras are named '{wanted}', use an id: {}",
            ids.len(),
            ids.join(", ")
        );
    }
    named
        .pop()
        .ok_or_else(|| eyre!("no camera is named '{wanted}'"))
}

/// The settings `$changes` hold as `$settings`: the API gives a new camera's
/// and an existing one's the same fields under two types. The literal names
/// every field, so a setting the API gains does not compile until it has an
/// option.
macro_rules! settings {
    ($settings:ident, $changes:expr) => {{
        let changes = $changes;
        $settings {
            substream_url: sent(changes.substream_url),
            onvif_url: sent(changes.onvif_url),
            onvif_events: sent(changes.onvif_events),
            motion_source: sent(changes.motion_source.map(motion_source)),
            onvif_motion_hold_seconds: sent(changes.onvif_motion_hold_seconds),
            onvif_max_alarm_seconds: sent(changes.onvif_max_alarm_seconds),
            segment_duration_seconds: sent(changes.segment_duration_seconds),
            llhls: sent(changes.llhls),
            part_duration_seconds: sent(changes.part_duration_seconds),
            motion_sensitivity: sent(changes.motion_sensitivity),
            motion_luma_threshold: sent(changes.motion_luma_threshold),
            motion_cooldown_seconds: sent(changes.motion_cooldown_seconds),
            detection_enabled: sent(changes.detection_enabled),
            face_enabled: sent(changes.face_enabled),
            talkback_enabled: sent(changes.talkback_enabled),
        }
    }};
}

/// The request to add a camera.
pub(super) fn addition(name: String, url: String, changes: CameraChangeArgs) -> Result<AddCamera> {
    let mut camera = AddCamera::from(AddCameraRequired { name, url });
    camera.transport = sent(changes.transport.map(transport));
    if let Some((username, password)) = credentials(&changes)? {
        camera.credentials = Nullable::Value(AddCameraCredentials { username, password });
    }
    let settings = settings!(AddCameraSettings, changes);
    if settings != AddCameraSettings::default() {
        camera.settings = Nullable::Value(settings);
    }
    Ok(camera)
}

/// The request to make `changes` to a camera, without its name and URL.
pub(super) fn update(changes: CameraChangeArgs) -> Result<UpdateCamera> {
    let mut update = UpdateCamera {
        transport: sent(changes.transport.map(transport)),
        ..UpdateCamera::default()
    };
    if let Some((username, password)) = credentials(&changes)? {
        update.credentials = Nullable::Value(UpdateCameraCredentials { username, password });
    }
    let settings = settings!(UpdateCameraSettings, changes);
    if settings != UpdateCameraSettings::default() {
        update.settings = Nullable::Value(settings);
    }
    Ok(update)
}

/// The user name and password to store, when any are given.
fn credentials(changes: &CameraChangeArgs) -> Result<Option<(String, String)>> {
    let (Some(username), Some(var)) = (&changes.username, &changes.password_env) else {
        return Ok(None);
    };
    let password = std::env::var(var)
        .wrap_err_with(|| format!("--password-env names {var}, which is not set"))?;
    Ok(Some((username.clone(), password)))
}

fn transport(arg: TransportArg) -> String {
    match arg {
        TransportArg::Tcp => "tcp".into(),
        TransportArg::Udp => "udp".into(),
    }
}

fn motion_source(arg: MotionSourceArg) -> MotionSource {
    match arg {
        MotionSourceArg::Luma => MotionSource::Luma,
        MotionSourceArg::Onvif => MotionSource::Onvif,
        MotionSourceArg::Both => MotionSource::Both,
    }
}
