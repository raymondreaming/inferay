use crate::{ServerState, agent_runner};
use inferay_core::agent_kind::AgentKind;
use inferay_core::provider_config::{ProviderAccount, WorkspaceAgentKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::process::Command;

#[derive(Clone, Default, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpProviderStatus {
    pub checking: bool,
    pub checked_at: Option<u64>,
    pub error: Option<String>,
    pub servers: Vec<McpConnection>,
}

#[derive(Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpConnection {
    name: String,
    #[ts(
        type = "'Connected' | 'Needs sign-in' | 'Disabled' | 'Unavailable' | 'No tools reported' | 'Needs approval' | 'Starting'"
    )]
    status: &'static str,
    tool_count: Option<usize>,
    source: Option<inferay_core::mcp_presentation::McpToolSource>,
    icon_url: Option<String>,
    version: Option<String>,
    can_toggle: bool,
}

pub(crate) type Connections = Arc<Mutex<HashMap<(AgentKind, String), McpProviderStatus>>>;

pub(super) async fn profile(
    state: &ServerState,
    kind: AgentKind,
    id: &str,
) -> Result<ProviderAccount, crate::ApiError> {
    crate::agent_account::find(
        state,
        match kind {
            AgentKind::Claude => WorkspaceAgentKind::Claude,
            AgentKind::Codex => WorkspaceAgentKind::Codex,
            AgentKind::Afk => {
                return Err(crate::api_error(
                    crate::StatusCode::BAD_REQUEST,
                    "Unknown provider",
                ));
            }
        },
        id,
    )
    .await
}

pub(crate) fn status(
    state: &ServerState,
    kind: AgentKind,
    account: ProviderAccount,
    refresh: bool,
) -> McpProviderStatus {
    let key = (kind, account.id.clone());
    let mut statuses = state.mcp_connections.lock().expect("MCP status lock");
    let status = statuses.entry(key.clone()).or_default();
    if !status.checking && (refresh || status.checked_at.is_none()) {
        status.checking = true;
        let statuses = Arc::clone(&state.mcp_connections);
        let resolver = Arc::clone(&state.agent_command_resolver);
        let cwd = state.allowed_paths.project_root().to_path_buf();
        tokio::spawn(async move {
            let binary = resolver.resolve_agent_binary(kind);
            let env = resolver.account_env(kind, &account.id, &account.folder);
            let overrides = crate::agent_mcp::overrides(&env);
            let result = match kind {
                AgentKind::Codex => agent_runner::inspect_codex_mcp(&binary, &cwd, &env, None)
                    .await
                    .map(|(mut config, servers)| {
                        for (name, enabled) in &overrides {
                            if config.get(name).is_some() {
                                config[name]["enabled"] = serde_json::json!(enabled);
                            }
                        }
                        codex_connections(&config, servers)
                    }),
                AgentKind::Afk => Err("AFK manages its own MCP servers".into()),
                AgentKind::Claude => {
                    let command = Command::new(binary)
                        .args([
                            "--settings",
                            &crate::agent_mcp::claude_policy(&env),
                            "mcp",
                            "list",
                        ])
                        .current_dir(cwd)
                        .env_clear()
                        .envs(env)
                        .stdin(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .output();
                    match tokio::time::timeout(Duration::from_secs(45), command).await {
                        Ok(Ok(output)) if output.status.success() => {
                            Ok(claude_connections(&String::from_utf8_lossy(&output.stdout)))
                        }
                        Ok(Ok(_)) => Err("Claude could not check MCP connections".into()),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(_) => Err("Claude connection check timed out".into()),
                    }
                }
            };
            let mut statuses = statuses.lock().expect("MCP status lock");
            let Some(status) = statuses.get_mut(&key) else {
                return;
            };
            status.checking = false;
            status.checked_at = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            );
            match result {
                Ok(mut servers) => {
                    for (name, enabled) in &overrides {
                        if *enabled {
                            continue;
                        }
                        if let Some(found) = servers.iter_mut().find(|server| &server.name == name)
                        {
                            found.status = "Disabled";
                            found.tool_count = None;
                        } else {
                            servers.push(McpConnection {
                                name: name.clone(),
                                status: "Disabled",
                                tool_count: None,
                                source: source(name),
                                icon_url: None,
                                version: None,
                                can_toggle: true,
                            });
                        }
                    }
                    servers.sort_by_key(|server| server.name.to_lowercase());
                    status.servers = servers;
                    status.error = None;
                }
                Err(error) => status.error = Some(error),
            }
        });
    }
    let mut result = status.clone();
    let icons = crate::mcp_icons::manifest();
    for server in &mut result.servers {
        server.icon_url = server
            .source
            .as_ref()
            .and_then(|source| icons[&source.server_id].as_str())
            .map(str::to_owned);
    }
    result
}

fn source(name: &str) -> Option<inferay_core::mcp_presentation::McpToolSource> {
    let name = name.replace("claude.ai ", "claude_ai_");
    inferay_core::mcp_presentation::resolve(&format!("mcp__{name}__status"))
        .map(|(source, _)| source)
}

fn codex_connections(config: &Value, servers: Vec<Value>) -> Vec<McpConnection> {
    servers
        .into_iter()
        .filter_map(|server| {
            let name = server["name"].as_str()?;
            let tools = server["tools"].as_object().map_or(0, |tools| tools.len());
            let status = if name.eq_ignore_ascii_case("gitkraken")
                || config[name]["enabled"] == false
                || server["runtimeStatus"] == "disabled"
            {
                "Disabled"
            } else if server["authStatus"] == "notLoggedIn"
                || server["runtimeStatus"] == "authenticationRequired"
            {
                "Needs sign-in"
            } else if matches!(
                server["runtimeStatus"].as_str(),
                Some("failed" | "cancelled")
            ) || server["toolsError"].is_string()
            {
                "Unavailable"
            } else if matches!(
                server["runtimeStatus"].as_str(),
                Some("starting" | "notStarted")
            ) {
                "Starting"
            } else if server["runtimeStatus"] == "connected"
                || tools > 0
                || server["resources"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            {
                "Connected"
            } else {
                "No tools reported"
            };
            Some(McpConnection {
                name: name.into(),
                status,
                tool_count: Some(tools),
                source: source(name),
                icon_url: None,
                version: server
                    .pointer("/serverInfo/version")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                can_toggle: config.get(name).is_some()
                    && !name.contains('.')
                    && !name.eq_ignore_ascii_case("gitkraken"),
            })
        })
        .collect()
}

fn claude_connections(output: &str) -> Vec<McpConnection> {
    output
        .lines()
        .filter_map(|line| {
            let (endpoint, health) = line.rsplit_once(" - ")?;
            let (name, _) = endpoint.split_once(": ")?;
            let status = if health.contains("Needs authentication") {
                "Needs sign-in"
            } else if health.contains("Connected") {
                "Connected"
            } else if health.contains("Pending approval") {
                "Needs approval"
            } else if health.to_lowercase().contains("disabled") {
                "Disabled"
            } else {
                "Unavailable"
            };
            Some(McpConnection {
                name: name.into(),
                status,
                tool_count: None,
                source: source(name),
                icon_url: None,
                version: None,
                can_toggle: !name.eq_ignore_ascii_case("gitkraken"),
            })
        })
        .collect()
}

#[test]
fn inventories_distinguish_authentication_from_loaded_tools_and_keep_secrets_private() {
    use serde_json::json;
    let codex = codex_connections(
        &json!({}),
        vec![
            json!({"name":"GitKraken", "tools":{}}),
            json!({"name":"linear", "authStatus":"oAuth", "tools":{"list_issues":{}}}),
            json!({"name":"offline", "authStatus":"oAuth", "tools":{}}),
            json!({"name":"login", "authStatus":"notLoggedIn", "tools":{}}),
            json!({"name":"stale", "runtimeStatus":"failed", "tools":{"cached":{}}}),
            json!({"name":"starting", "runtimeStatus":"starting", "tools":{}}),
            json!({"name":"expired", "runtimeStatus":"authenticationRequired", "authStatus":"oAuth", "tools":{}}),
        ],
    );
    assert_eq!(
        codex.iter().map(|s| s.status).collect::<Vec<_>>(),
        [
            "Disabled",
            "Connected",
            "No tools reported",
            "Needs sign-in",
            "Unavailable",
            "Starting",
            "Needs sign-in"
        ]
    );
    let claude = claude_connections(
        "Checking MCP server health…\nlinear: https://mcp.linear.app/mcp?secret=private - ✔ Connected\nplugin:example:tools: https://example.com - ! Needs authentication\n",
    );
    assert_eq!(claude[0].name, "linear");
    assert_eq!(claude[1].name, "plugin:example:tools");
    assert_eq!(claude[1].status, "Needs sign-in");
    assert!(!serde_json::to_string(&claude).unwrap().contains("private"));
}

#[derive(Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpAction {
    #[ts(type = "'codex' | 'claude'")]
    provider: String,
    #[serde(default)]
    account: String,
    url: Option<String>,
    name: String,
    action: McpOperation,
}
#[derive(Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
enum McpOperation {
    Add,
    Connect,
    Reconnect,
    Disable,
}

pub(super) async fn act(state: &ServerState, request: axum::extract::Request) -> crate::ApiResult {
    let input: McpAction = crate::api_body(request).await?;
    use crate::{StatusCode, api_error};
    let kind = match input.provider.as_str() {
        "codex" => AgentKind::Codex,
        "claude" => AgentKind::Claude,
        _ => return Err(api_error(StatusCode::BAD_REQUEST, "Unknown agent provider")),
    };
    let account = profile(state, kind, &input.account).await?;
    let binary = state.agent_command_resolver.resolve_agent_binary(kind);
    let launch = |args: Vec<&str>| {
        let mut command = vec![binary.to_string_lossy().into_owned()];
        let variable = crate::agent_account::home_variable(kind).expect("validated provider");
        if !account.folder.is_empty() {
            command.insert(0, format!("{variable}={}", account.folder));
        } else if let Ok(folder) = std::env::var(variable) {
            command.insert(0, format!("{variable}={folder}"));
        } else {
            // A new terminal may otherwise inherit another profile from shell startup.
            #[cfg(unix)]
            command.splice(0..0, ["-u".into(), variable.into()]);
        }
        command.extend(args.into_iter().map(str::to_owned));
        command
    };
    let key = (kind, account.id.clone());
    let inventory = state
        .mcp_connections
        .lock()
        .expect("MCP status lock")
        .get(&key)
        .cloned()
        .unwrap_or_default();
    if inventory.checking || inventory.checked_at.is_none() || inventory.error.is_some() {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Refresh connections before changing this server",
        ));
    }
    if matches!(input.action, McpOperation::Add) {
        let name = input.name.trim();
        let url = input.url.as_deref().unwrap_or_default().trim();
        if name.is_empty()
            || name.len() > 80
            || name.starts_with('-')
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            || ["inferay", "gitkraken"]
                .iter()
                .any(|n| name.eq_ignore_ascii_case(n))
            || inventory
                .servers
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(name))
            || !reqwest::Url::parse(url).is_ok_and(|u| {
                u.scheme() == "https"
                    && u.host().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.query().is_none()
                    && u.fragment().is_none()
            })
            || url.chars().any(char::is_control)
        {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "Use a unique server name and an HTTPS address without credentials or query parameters.",
            ));
        }
        let command = launch(if kind == AgentKind::Claude {
            vec![
                "mcp",
                "add",
                "--scope",
                "user",
                "--transport",
                "http",
                name,
                url,
            ]
        } else {
            vec!["mcp", "add", name, "--url", url]
        });
        open_cli(&command).await?;
        return Ok(
            serde_json::json!({"message":"Finish setup in Terminal, then refresh this account."}),
        );
    }
    let server = inventory
        .servers
        .iter()
        .find(|server| server.name == input.name)
        .cloned()
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "Refresh connections before changing this server",
            )
        })?;
    if !server.can_toggle {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "This connection is managed by the provider or Inferay policy",
        ));
    }
    let enabled = !matches!(input.action, McpOperation::Disable);
    state
        .agent_command_resolver
        .set_mcp_enabled(kind, &account.id, &input.name, enabled)?;
    if enabled && server.status == "Needs sign-in" && input.name.starts_with("claude.ai ") {
        return Ok(serde_json::json!({
            "message": "Connect this service in Claude, then refresh connections.",
            "url": "https://claude.ai/customize/connectors"
        }));
    }
    let message = if enabled && server.status == "Needs sign-in" {
        open_cli(&launch(vec!["mcp", "login", "--", &input.name])).await?;
        "Complete sign-in in the browser or terminal, then refresh connections."
    } else if enabled {
        "Reconnecting. Changes apply to the next chat turn."
    } else {
        "Disabled in Inferay. This takes effect on the next chat turn."
    };
    status(state, kind, account, true);
    Ok(serde_json::json!({"message":message}))
}

async fn open_cli(command: &[String]) -> Result<(), String> {
    #[cfg(unix)]
    {
        crate::native_app::open_terminal_command(
            std::path::Path::new("/usr/bin/env"),
            &command.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if command[0].starts_with("CLAUDE_CONFIG_DIR=") || command[0].starts_with("CODEX_HOME=") {
            return Err("Run this account’s MCP setup in its own terminal.".into());
        }
        crate::native_app::open_terminal_command(
            std::path::Path::new(&command[0]),
            &command[1..].iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await?;
        Ok(())
    }
}
