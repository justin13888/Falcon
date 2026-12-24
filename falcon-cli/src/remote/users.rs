//! `falcon users`: list, show, create, change and delete accounts, and say
//! which cameras each may see.

use eyre::{Result, WrapErr as _, ensure, eyre};
use falcon_client::types::{
    Account, AccountRole, CameraGrants, CreateAccount, CreateAccountRequired, UpdateAccount,
    UpdateAccountRole,
};
use falcon_client::{Client, ListUsersParams};
use uuid::Uuid;

use super::api::{PAGE, body, print_fields, print_json, print_table, printable, sent};
use super::args::{UsersArgs, UsersCommand};
use super::{block_on, cameras, session};
use crate::args::RoleArg;

/// Run `falcon users`.
///
/// # Errors
///
/// When not signed in, when no such account exists, or when the server
/// refuses the change.
pub fn users(args: UsersArgs) -> Result<()> {
    let client = session::connect(&args.remote)?;
    block_on(run(&client, args))
}

async fn run(client: &Client, args: UsersArgs) -> Result<()> {
    let json = args.remote.json;
    match args.command {
        UsersCommand::List => {
            let accounts = all(client).await?;
            if json {
                return print_json(&accounts);
            }
            let rows = accounts.into_iter().map(|a| {
                let cameras = if a.all_cameras { "all" } else { "granted" };
                let state = if a.disabled { "disabled" } else { "active" };
                [
                    a.username,
                    a.id.to_string(),
                    a.role.as_str().into(),
                    cameras.into(),
                    state.into(),
                ]
            });
            print_table(["USERNAME", "ID", "ROLE", "CAMERAS", "STATE"], rows);
            Ok(())
        }
        UsersCommand::Show { user } => {
            let account = find(client, &user).await?;
            if json {
                return print_json(&account);
            }
            print_fields(&account)?;
            if !account.all_cameras {
                print_fields(&body(client.get_user_cameras(account.id).await)?)?;
            }
            Ok(())
        }
        UsersCommand::Create {
            username,
            role,
            display_name,
            password_env,
            all_cameras,
        } => {
            let password = session::password(password_env.as_deref())?;
            let mut account = CreateAccount::from(CreateAccountRequired {
                username,
                password,
                role: match role {
                    RoleArg::Viewer => AccountRole::Viewer,
                    RoleArg::Operator => AccountRole::Operator,
                    RoleArg::Admin => AccountRole::Admin,
                },
            });
            account.display_name = sent(display_name);
            account.all_cameras = sent(all_cameras.then_some(true));
            report("created", &body(client.create_user(account).await)?, json)
        }
        UsersCommand::Update {
            user,
            role,
            display_name,
            password_env,
            all_cameras,
            disabled,
        } => {
            let update = UpdateAccount {
                display_name: sent(display_name),
                role: sent(role.map(|role| match role {
                    RoleArg::Viewer => UpdateAccountRole::Viewer,
                    RoleArg::Operator => UpdateAccountRole::Operator,
                    RoleArg::Admin => UpdateAccountRole::Admin,
                })),
                all_cameras: sent(all_cameras),
                disabled: sent(disabled),
                password: sent(
                    password_env
                        .map(|var| session::password(Some(&var)))
                        .transpose()
                        .wrap_err("reading the new password")?,
                ),
            };
            ensure!(
                update != UpdateAccount::default(),
                "nothing to change: pass at least one option"
            );
            let id = find(client, &user).await?.id;
            report(
                "updated",
                &body(client.update_user(id, update).await)?,
                json,
            )
        }
        UsersCommand::Delete { user } => {
            let account = find(client, &user).await?;
            body(client.delete_user(account.id).await)?;
            report("deleted", &account, json)
        }
        UsersCommand::SignOut { user } => {
            let account = find(client, &user).await?;
            body(client.revoke_user_sessions(account.id).await)?;
            report("signed out", &account, json)
        }
        UsersCommand::Grant { user, cameras } => {
            regrant(client, &user, &cameras, json, |granted, id| {
                if !granted.contains(&id) {
                    granted.push(id);
                }
            })
            .await
        }
        UsersCommand::Revoke { user, cameras } => {
            regrant(client, &user, &cameras, json, |granted, id| {
                granted.retain(|other| *other != id);
            })
            .await
        }
    }
}

/// Say what was done to `account`.
fn report(done: &str, account: &Account, json: bool) -> Result<()> {
    if json {
        return print_json(account);
    }
    println!(
        "{done} {} '{}' ({})",
        printable(account.role.as_str()),
        printable(&account.username),
        account.id
    );
    Ok(())
}

/// Change the cameras granted to `user` by applying `change` to each of
/// `cameras`. The API replaces the whole list, so the last of two admins
/// changing one account at the same moment wins.
async fn regrant(
    client: &Client,
    user: &str,
    cameras: &[String],
    json: bool,
    change: impl Fn(&mut Vec<Uuid>, Uuid),
) -> Result<()> {
    let account = find(client, user).await?;
    let mut ids = Vec::new();
    for camera in cameras {
        ids.push(cameras::find(client, camera).await?.id);
    }
    let mut camera_ids = body(client.get_user_cameras(account.id).await)?.camera_ids;
    for id in ids {
        change(&mut camera_ids, id);
    }
    let grants = CameraGrants { camera_ids };
    let grants = body(client.set_user_cameras(account.id, grants).await)?;
    if json {
        return print_json(&grants);
    }
    println!(
        "'{}' is granted {} camera(s)",
        printable(&account.username),
        grants.camera_ids.len()
    );
    if account.all_cameras {
        println!("it sees every camera all the same: `falcon users update --all-cameras false`");
    }
    Ok(())
}

/// Every account.
async fn all(client: &Client) -> Result<Vec<Account>> {
    let mut accounts = Vec::new();
    for offset in (0..).step_by(PAGE as usize) {
        let page = ListUsersParams::default().limit(PAGE).offset(offset);
        let page = body(client.list_users(page).await)?;
        let last = page.len() < PAGE as usize;
        accounts.extend(page);
        if last {
            break;
        }
    }
    Ok(accounts)
}

/// The account `wanted` names, by id or by username.
async fn find(client: &Client, wanted: &str) -> Result<Account> {
    if let Ok(id) = wanted.parse::<Uuid>() {
        return body(client.get_user(id).await);
    }
    // Usernames are kept in lower case.
    let username = wanted.to_lowercase();
    all(client)
        .await?
        .into_iter()
        .find(|a| a.username == username)
        .ok_or_else(|| eyre!("no account is named '{wanted}'"))
}
