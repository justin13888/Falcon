//! `falcon admin`: account administration against the database directly,
//! for when no admin can sign in yet (adr/0039).
//!
//! `falcon admin create` is the scripted alternative to first-run setup: it
//! runs migrations, then creates a local account. The password is read from
//! the environment variable `--password-env` names, or else from the first
//! line of standard input; never from an argument, since process listings
//! are world-readable.

use std::path::PathBuf;

use eyre::{Result, WrapErr as _, eyre};
use falcon_core::{FalconConfig, UserId, init_minimal};
use falcon_db::{DbError, Pool, Repositories, Role, User};
use jiff::Timestamp;

use falcon_cli::{AdminArgs, AdminCommand, CreateAccountArgs, RoleArg};

/// Run `falcon admin`.
///
/// # Errors
///
/// When the configuration, the database, or the account is invalid.
pub(crate) fn run(config_path: Option<PathBuf>, args: AdminArgs) -> Result<()> {
    match args.command {
        AdminCommand::Create(create) => {
            let password = read_password(create.password_env.as_deref(), std::io::stdin().lock())?;
            let cfg = FalconConfig::load(config_path.as_deref())?;
            let _g = init_minimal(&cfg.observability.log_filter)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let user = runtime.block_on(async move {
                let pool = Pool::connect(&cfg.database).await?;
                pool.migrate().await?;
                create_account(&Repositories::from_pool(pool), &create, password).await
            })?;
            println!(
                "created {} '{}' ({})",
                user.role.as_str(),
                user.username,
                user.id
            );
            Ok(())
        }
    }
}

/// The password from `$<env>`, else the first line of `stdin`.
fn read_password(env: Option<&str>, mut stdin: impl std::io::BufRead) -> Result<String> {
    if let Some(name) = env {
        return std::env::var(name)
            .wrap_err_with(|| format!("--password-env names {name}, which is not set"));
    }
    let mut line = String::new();
    stdin
        .read_line(&mut line)
        .wrap_err("reading the password from stdin")?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// Create the account `args` describes, with `password`.
///
/// # Errors
///
/// When the username or password breaks the rules, the name is taken, or
/// the store fails.
pub(crate) async fn create_account(
    repos: &Repositories,
    args: &CreateAccountArgs,
    password: String,
) -> Result<User> {
    let username = falcon_api::normalize_username(&args.username).map_err(|m| eyre!(m))?;
    falcon_api::validate_password(&password).map_err(|e| eyre!(e.to_string()))?;
    let hash = falcon_api::hash_password(password)
        .await
        .map_err(|e| eyre!(e.to_string()))?;
    let role = match args.role {
        RoleArg::Viewer => Role::Viewer,
        RoleArg::Operator => Role::Operator,
        RoleArg::Admin => Role::Admin,
    };
    let now = Timestamp::now();
    let user = User {
        id: UserId::new(),
        username,
        display_name: None,
        password_hash: Some(hash),
        role,
        all_cameras: role == Role::Admin || args.all_cameras,
        disabled: false,
        oidc: None,
        created_at: now,
        updated_at: now,
    };
    match repos.users.create(&user).await {
        Ok(()) => Ok(user),
        Err(DbError::Conflict { .. }) => Err(eyre!("username '{}' is taken", user.username)),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_password_is_the_first_stdin_line_without_its_newline() {
        let got = read_password(None, std::io::Cursor::new("s3cret pass\r\nmore\n")).unwrap();
        assert_eq!(got, "s3cret pass");
        assert!(read_password(Some("FALCON_TEST_UNSET_VARIABLE_X"), std::io::empty()).is_err());
    }

    #[tokio::test]
    async fn create_makes_an_account_that_verifies_and_refuses_duplicates() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repos = Repositories::from_pool(pool);
        let args = CreateAccountArgs {
            username: "Root".into(),
            role: RoleArg::Admin,
            password_env: None,
            all_cameras: false,
        };
        let user = create_account(&repos, &args, "long enough".into())
            .await
            .unwrap();
        assert_eq!(user.username, "root");
        assert!(user.all_cameras, "an admin sees every camera");
        let stored = repos.users.get_by_username("root").await.unwrap().unwrap();
        assert!(stored.password_hash.unwrap().starts_with("$argon2id$"));
        assert!(
            create_account(&repos, &args, "long enough".into())
                .await
                .is_err()
        );
        let short = CreateAccountArgs {
            username: "other".into(),
            ..args
        };
        assert!(
            create_account(&repos, &short, "short".into())
                .await
                .is_err()
        );
    }
}
