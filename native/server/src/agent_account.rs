//! Provider accounts: which CLIs are installed, the extra signed-in accounts
//! (each a config folder), and signing them in and out.
use super::{ApiResult, ServerState, api_error};
use crate::agent_command::AgentCommandResolver;
use axum::http::StatusCode;
use inferay_core::agent_kind::AgentKind;
use inferay_core::provider_config::{ProviderAccount, WorkspaceAgentKind};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Client storage key of the added accounts, a JSON list of `ProviderAccount`.
pub(crate) const ACCOUNTS_KEY: &str = "inferay-provider-accounts";
/// A browser sign-in the user abandons ends after this long.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Accounts whose browser sign-in is still open, by `kind:id`.
pub(crate) type PendingLogins = Arc<std::sync::Mutex<HashSet<String>>>;

#[derive(Debug, PartialEq, Eq, Serialize, ts_rs::TS)]
pub(crate) struct AgentAccountProviderStatus {
    #[ts(type = "'claude' | 'codex' | 'afk'")]
    kind: &'static str,
    #[ts(type = "'ready' | 'needs-login' | 'missing-cli'")]
    health: &'static str,
}

pub(super) async fn account_status(state: &ServerState) -> ApiResult {
    let [claude, codex, afk] = [AgentKind::Claude, AgentKind::Codex, AgentKind::Afk].map(|kind| {
        let resolver = Arc::clone(&state.agent_command_resolver);
        let home = state.allowed_paths.home_directory().to_path_buf();
        tokio::task::spawn_blocking(move || provider_status(&resolver, &home, kind))
    });
    let (claude, codex, afk) = tokio::join!(claude, codex, afk);
    Ok(json!({"providers": [claude?, codex?, afk?]}))
}

fn provider_status(
    resolver: &AgentCommandResolver,
    home: &Path,
    kind: AgentKind,
) -> AgentAccountProviderStatus {
    AgentAccountProviderStatus {
        kind: kind.as_str(),
        health: provider_health(resolver.has_agent_cli(kind), home, kind),
    }
}

fn provider_health(installed: bool, home: &Path, kind: AgentKind) -> &'static str {
    if !installed {
        "missing-cli"
    } else if auth_config_candidates(home, kind)
        .iter()
        .any(|path| path.exists())
    {
        "ready"
    } else {
        "needs-login"
    }
}

fn auth_config_candidates(home: &Path, kind: AgentKind) -> Vec<PathBuf> {
    match kind {
        AgentKind::Claude => vec![
            home.join(".claude.json"),
            home.join(".claude"),
            home.join(".config/claude"),
        ],
        AgentKind::Codex => vec![
            home.join(".codex/auth.json"),
            home.join(".codex/config.toml"),
            home.join(".config/codex"),
        ],
        AgentKind::Afk => vec![home.join(".afk/config")],
    }
}

pub(crate) fn accounts_from(entries: &Map<String, Value>) -> Vec<ProviderAccount> {
    entries
        .get(ACCOUNTS_KEY)
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

pub(crate) async fn saved_accounts(
    storage: &tokio::sync::Mutex<crate::client_storage::ClientStorage>,
) -> Vec<ProviderAccount> {
    accounts_from(
        &storage
            .lock()
            .await
            .select(&[ACCOUNTS_KEY])
            .await
            .unwrap_or_default(),
    )
}

/// Points a provider process at an account's folder, where its CLI keeps the
/// login and sessions. The default account leaves the CLI's own home.
pub(crate) fn sign_in_as(env: &mut HashMap<OsString, OsString>, kind: AgentKind, folder: &str) {
    if let Some(variable) = home_variable(kind)
        && !folder.is_empty()
    {
        env.insert(variable.into(), folder.into());
    }
}

pub(crate) fn home_variable(kind: AgentKind) -> Option<&'static str> {
    match kind {
        AgentKind::Claude => Some("CLAUDE_CONFIG_DIR"),
        AgentKind::Codex => Some("CODEX_HOME"),
        AgentKind::Afk => None,
    }
}

fn agent_kind(kind: &WorkspaceAgentKind) -> Option<AgentKind> {
    match kind {
        WorkspaceAgentKind::Claude => Some(AgentKind::Claude),
        WorkspaceAgentKind::Codex => Some(AgentKind::Codex),
        _ => None,
    }
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountStatus {
    /// Empty for the provider's default account.
    id: String,
    kind: WorkspaceAgentKind,
    name: String,
    folder: String,
    signed_in: bool,
    signing_in: bool,
    email: Option<String>,
    plan: Option<String>,
    error: Option<String>,
}

/// Every account with what its CLI reports: the default one per provider
/// first, then the added ones.
pub(super) async fn accounts(state: &ServerState) -> ApiResult {
    let added = saved_accounts(&state.client_storage).await;
    let home = state.allowed_paths.home_directory();
    let mut all = Vec::new();
    for (kind, name) in [
        (WorkspaceAgentKind::Claude, "Claude"),
        (WorkspaceAgentKind::Codex, "Codex"),
    ] {
        let cli = agent_kind(&kind).expect("account provider");
        let default_folder = std::env::var_os(home_variable(cli).expect("account home"))
            .filter(|folder| !folder.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(format!(".{}", kind.as_str())));
        all.push(ProviderAccount {
            id: String::new(),
            kind: kind.clone(),
            name: name.into(),
            folder: default_folder.to_string_lossy().into_owned(),
        });
        all.extend(added.iter().filter(|account| account.kind == kind).cloned());
    }
    let pending = state.account_logins.lock().expect("login lock").clone();
    let statuses = all.into_iter().map(|account| {
        let resolver = Arc::clone(&state.agent_command_resolver);
        let signing_in = pending.contains(&login_key(&account));
        async move { status(&resolver, account, signing_in).await }
    });
    let mut statuses = futures_util::future::join_all(statuses).await;
    // A connected account is named after the email it signed in with.
    let named: Vec<(String, String)> = statuses
        .iter()
        .filter(|status| !status.id.is_empty() && status.name.is_empty())
        .filter_map(|status| Some((status.id.clone(), status.email.clone()?)))
        .collect();
    if !named.is_empty() {
        let storage = state.client_storage.lock().await;
        let mut accounts = accounts_from(&storage.select(&[ACCOUNTS_KEY]).await?);
        for account in &mut accounts {
            if let Some((_, email)) = named.iter().find(|(id, _)| *id == account.id) {
                account.name.clone_from(email);
            }
        }
        save(&storage, &accounts).await?;
    }
    for status in &mut statuses {
        if status.name.is_empty() {
            status.name = status.email.clone().unwrap_or_else(|| {
                format!(
                    "New {} account",
                    if status.kind == WorkspaceAgentKind::Codex {
                        "Codex"
                    } else {
                        "Claude"
                    }
                )
            });
        }
    }
    Ok(json!({"accounts": statuses}))
}

fn login_key(account: &ProviderAccount) -> String {
    format!("{}:{}", account.kind.as_str(), account.id)
}

async fn status(
    resolver: &AgentCommandResolver,
    account: ProviderAccount,
    signing_in: bool,
) -> AccountStatus {
    let kind = agent_kind(&account.kind).expect("account provider");
    let arguments: &[&str] = match kind {
        AgentKind::Codex => &["login", "status"],
        _ => &["auth", "status"],
    };
    let output = if resolver.has_agent_cli(kind) {
        run_cli(resolver, kind, &account, arguments, Duration::from_secs(20)).await
    } else {
        Err(format!(
            "{} is not installed",
            if kind == AgentKind::Codex {
                "Codex"
            } else {
                "Claude Code"
            }
        ))
    };
    let (signed_in, email, plan, error) = match output {
        // Codex reports on stderr, as "Logged in using ChatGPT".
        Ok((success, _, stderr)) if kind == AgentKind::Codex => (
            success,
            None,
            success
                .then(|| {
                    stderr
                        .trim()
                        .trim_start_matches("Logged in using ")
                        .to_owned()
                })
                .filter(|method| !method.is_empty() && !method.contains('\n')),
            None,
        ),
        Ok((_, stdout, _)) => {
            let report: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
            (
                report["loggedIn"] == true,
                report["email"].as_str().map(str::to_owned),
                plan_label(&report),
                None,
            )
        }
        Err(error) => (false, None, None, Some(error)),
    };
    AccountStatus {
        id: account.id,
        kind: account.kind,
        name: account.name,
        folder: account.folder,
        signed_in,
        signing_in,
        email,
        plan,
        error,
    }
}

/// "max_20x" reads "Max 20x"; the tier is more specific than the subscription.
fn plan_label(report: &Value) -> Option<String> {
    // Organization plans report an unhelpful "other" tier.
    let raw = report["planTier"]
        .as_str()
        .filter(|tier| *tier != "other")
        .or_else(|| report["subscriptionType"].as_str())?;
    let words = raw
        .split(['_', '-', ' '])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    let plan = (!words.is_empty()).then(|| words.join(" "))?;
    // A team or enterprise login belongs to an organization, which tells
    // apart two logins with one email.
    Some(
        match report["orgName"].as_str().filter(|_| {
            matches!(
                report["subscriptionType"].as_str(),
                Some("team" | "enterprise")
            )
        }) {
            Some(org) => format!("{org} · {plan}"),
            None => plan,
        },
    )
}

/// Runs the account's CLI with its folder: whether it succeeded, stdout and stderr.
async fn run_cli(
    resolver: &AgentCommandResolver,
    kind: AgentKind,
    account: &ProviderAccount,
    arguments: &[&str],
    timeout: Duration,
) -> Result<(bool, String, String), String> {
    let binary = resolver.resolve_agent_binary(kind);
    let mut env = resolver.create_agent_env(kind);
    // Naming the default folder explicitly would make Claude look for a
    // different keychain login, so the default account keeps the CLI's own.
    if !account.id.is_empty() {
        sign_in_as(&mut env, kind, &account.folder);
    }
    let mut command = vec![binary.into_os_string()];
    command.extend(arguments.iter().map(OsString::from));
    let child = crate::agent_runner::spawn_direct(
        &command,
        &std::env::temp_dir(),
        &env,
        std::process::Stdio::null(),
    )
    .map_err(|error| error.to_string())?;
    // Dropping the timed-out wait kills the process.
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| "The provider did not answer in time".to_owned())?
        .map_err(|error| error.to_string())?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "action")]
enum AccountAction {
    Connect {
        kind: WorkspaceAgentKind,
    },
    Remove {
        id: String,
    },
    Login {
        kind: WorkspaceAgentKind,
        #[serde(default)]
        id: String,
    },
    Logout {
        kind: WorkspaceAgentKind,
        #[serde(default)]
        id: String,
    },
}

pub(super) async fn act(state: &ServerState, request: axum::extract::Request) -> ApiResult {
    let bad = |message: &str| api_error(StatusCode::BAD_REQUEST, message);
    match super::api_body(request).await? {
        AccountAction::Connect { kind } => {
            if agent_kind(&kind).is_none() {
                return Err(bad("Unknown provider"));
            }
            let account = {
                let storage = state.client_storage.lock().await;
                let mut accounts = accounts_from(&storage.select(&[ACCOUNTS_KEY]).await?);
                let account = new_account(&accounts, kind, state.allowed_paths.home_directory());
                std::fs::create_dir_all(&account.folder)?;
                accounts.push(account.clone());
                save(&storage, &accounts).await?;
                account
            };
            start_login(state, account);
            Ok(json!({"message": "Sign in in your browser to connect the account."}))
        }
        AccountAction::Remove { id } => {
            let storage = state.client_storage.lock().await;
            let mut accounts = accounts_from(&storage.select(&[ACCOUNTS_KEY]).await?);
            accounts.retain(|account| account.id != id);
            save(&storage, &accounts).await?;
            // The folder and its login stay on disk; adding it again restores them.
            Ok(json!({"message": "Removed the account. Its folder was kept."}))
        }
        AccountAction::Login { kind, id } => {
            start_login(state, find(state, kind, &id).await?);
            Ok(json!({"message": "Finish signing in in your browser."}))
        }
        AccountAction::Logout { kind, id } => {
            let account = find(state, kind, &id).await?;
            let cli = agent_kind(&account.kind).expect("account provider");
            let arguments: &[&str] = match cli {
                AgentKind::Codex => &["logout"],
                _ => &["auth", "logout"],
            };
            run_cli(
                &state.agent_command_resolver,
                cli,
                &account,
                arguments,
                Duration::from_secs(30),
            )
            .await?;
            Ok(json!({"message": format!("Signed out of {}.", account.name)}))
        }
    }
}

/// Runs the account's CLI sign-in in the background: it opens the browser and
/// waits for its local callback. A second request while one runs is a no-op.
fn start_login(state: &ServerState, account: ProviderAccount) {
    let key = login_key(&account);
    if !state
        .account_logins
        .lock()
        .expect("login lock")
        .insert(key.clone())
    {
        return;
    }
    let resolver = Arc::clone(&state.agent_command_resolver);
    let pending = Arc::clone(&state.account_logins);
    tokio::spawn(async move {
        let cli = agent_kind(&account.kind).expect("account provider");
        let arguments: &[&str] = match cli {
            AgentKind::Codex => &["login"],
            _ => &["auth", "login"],
        };
        let _ = run_cli(&resolver, cli, &account, arguments, LOGIN_TIMEOUT).await;
        pending.lock().expect("login lock").remove(&key);
    });
}

/// An added account, or the provider's default one for an empty id.
pub(super) async fn find(
    state: &ServerState,
    kind: WorkspaceAgentKind,
    id: &str,
) -> Result<ProviderAccount, super::ApiError> {
    if id.is_empty() {
        return agent_kind(&kind)
            .map(|_| ProviderAccount {
                id: String::new(),
                name: if kind == WorkspaceAgentKind::Codex {
                    "Codex"
                } else {
                    "Claude"
                }
                .into(),
                kind,
                folder: String::new(),
            })
            .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Unknown provider"));
    }
    saved_accounts(&state.client_storage)
        .await
        .into_iter()
        .find(|account| account.id == id && account.kind == kind)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "That account no longer exists"))
}

async fn save(
    storage: &crate::client_storage::ClientStorage,
    accounts: &[ProviderAccount],
) -> Result<(), String> {
    storage
        .update(std::collections::BTreeMap::from([(
            ACCOUNTS_KEY.into(),
            Some(Value::String(
                serde_json::to_string(accounts).expect("accounts serialize"),
            )),
        )]))
        .await
}

/// The next connected account: `~/.<provider>-account-<n>` for its folder,
/// and no name until it signs in and takes its email.
fn new_account(
    existing: &[ProviderAccount],
    kind: WorkspaceAgentKind,
    home: &Path,
) -> ProviderAccount {
    (2..)
        .map(|n| {
            let id = format!("{}-account-{n}", kind.as_str());
            let folder = home.join(format!(".{id}")).to_string_lossy().into_owned();
            ProviderAccount {
                id,
                kind: kind.clone(),
                name: String::new(),
                folder,
            }
        })
        .find(|candidate| {
            existing
                .iter()
                .all(|account| account.id != candidate.id && account.folder != candidate.folder)
        })
        .expect("a free account slot")
}

#[test]
fn connected_accounts_take_the_next_free_folder() {
    let home = Path::new("/Users/me");
    let first = new_account(&[], WorkspaceAgentKind::Claude, home);
    assert_eq!(first.id, "claude-account-2");
    assert_eq!(first.folder, "/Users/me/.claude-account-2");
    assert!(first.name.is_empty());
    let second = new_account(
        std::slice::from_ref(&first),
        WorkspaceAgentKind::Claude,
        home,
    );
    assert_eq!(second.folder, "/Users/me/.claude-account-3");
}

#[test]
fn plans_read_as_words() {
    assert_eq!(
        plan_label(&json!({"subscriptionType": "max", "planTier": "max_20x"})).as_deref(),
        Some("Max 20x")
    );
    assert_eq!(
        plan_label(&json!({"subscriptionType": "pro"})).as_deref(),
        Some("Pro")
    );
    assert_eq!(plan_label(&json!({})), None);
    assert_eq!(
        plan_label(
            &json!({"subscriptionType": "team", "planTier": "other", "orgName": "Aivre Inc."})
        )
        .as_deref(),
        Some("Aivre Inc. · Team")
    );
}
