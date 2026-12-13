//! Provider catalog and configuration policy shared by the native runtime and UI.
use serde_json::{Value, json};
use std::sync::LazyLock;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceAgentKind {
    Agent,
    Claude,
    Codex,
    Afk,
}

impl WorkspaceAgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Afk => "afk",
        }
    }
}
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
pub enum AgentIconKey {
    Agent,
    Anthropic,
    Openai,
}
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub short_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub max_reasoning: Option<String>,
}
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, ts_rs::TS)]
pub struct ReasoningLevel {
    pub id: String,
    pub label: String,
    pub detail: String,
}
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub id: Option<String>,
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_local_command: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_from_library: Option<bool>,
}
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefinition {
    pub kind: WorkspaceAgentKind,
    pub label: String,
    pub icon_key: AgentIconKey,
    #[serde(default)]
    pub commands: Vec<SlashCommand>,
    pub native_slash_commands: Vec<SlashCommand>,
    pub models: Vec<ModelOption>,
    pub default_model: String,
    pub reasoning_levels: Vec<ReasoningLevel>,
}
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, ts_rs::TS)]
pub struct AgentCatalog {
    pub agent: AgentDefinition,
    pub claude: AgentDefinition,
    pub codex: AgentDefinition,
    pub afk: AgentDefinition,
}
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettings {
    pub agent_kind: WorkspaceAgentKind,
    pub model: String,
    pub reasoning_level: String,
    /// The account the chat runs on; empty is the provider's default account.
    #[serde(default)]
    pub account: String,
}

/// A signed-in provider account: a CLI config folder (`CLAUDE_CONFIG_DIR` or
/// `CODEX_HOME`) that keeps its own login and sessions.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize, ts_rs::TS)]
pub struct ProviderAccount {
    pub id: String,
    pub kind: WorkspaceAgentKind,
    pub name: String,
    pub folder: String,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub struct ProviderSettingsChoice {
    kind: WorkspaceAgentKind,
    label: String,
    title: String,
    selected: bool,
    disabled: bool,
    model: String,
}
#[derive(serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub enum ProviderSettingsFieldKey {
    Model,
    ReasoningLevel,
}
#[derive(serde::Serialize, ts_rs::TS)]
pub struct ProviderSettingsOption {
    id: String,
    label: String,
}
#[derive(serde::Serialize, ts_rs::TS)]
pub struct ProviderSettingsField {
    key: ProviderSettingsFieldKey,
    label: String,
    value: String,
    options: Vec<ProviderSettingsOption>,
}
#[derive(serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettingsView {
    status_label: String,
    providers: Vec<ProviderSettingsChoice>,
    fields: Vec<ProviderSettingsField>,
}

/// Account facts and saved defaults produce the complete settings choice model.
pub fn settings_view(input: &Value) -> ProviderSettingsView {
    let settings = &input["settings"];
    let kind = settings["agentKind"].as_str().unwrap_or("codex");
    let definition = agent_definition(kind);
    let loading = input["loading"] == true;
    let status = |kind: &str| {
        input["statuses"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|status| status["kind"] == kind)
    };
    let active = status(kind);
    let label = definition.map_or("", |agent| agent.label.as_str());
    let status_label = if loading && active.is_none() {
        "Checking accounts…".into()
    } else {
        format!(
            "{label} {}",
            match active.and_then(|status| status["health"].as_str()) {
                Some("ready") => "is connected.",
                Some("needs-login") => "needs a login.",
                _ => "is not installed.",
            }
        )
    };
    let providers = [
        WorkspaceAgentKind::Claude,
        WorkspaceAgentKind::Codex,
        WorkspaceAgentKind::Afk,
    ]
    .into_iter()
    .map(|provider| {
        let name = provider.as_str();
        let definition = agent_definition(name).unwrap();
        let label = &definition.label;
        let status = status(name);
        let health = status.and_then(|status| status["health"].as_str());
        let detail = if loading && status.is_none() {
            "Checking…"
        } else {
            match health {
                Some("ready") => "Connected",
                Some("needs-login") => "Login needed",
                _ => "Not installed",
            }
        };
        ProviderSettingsChoice {
            selected: name == kind,
            disabled: if status.is_some() {
                health != Some("ready")
            } else {
                loading
            },
            model: definition.default_model.clone(),
            label: label.clone(),
            title: format!("{label} · {detail}"),
            kind: provider,
        }
    })
    .collect();
    let mut fields = vec![ProviderSettingsField {
        key: ProviderSettingsFieldKey::Model,
        label: "Model".into(),
        value: settings["model"].as_str().unwrap_or_default().into(),
        options: definition
            .into_iter()
            .flat_map(|agent| &agent.models)
            .map(|model| ProviderSettingsOption {
                id: model.id.clone(),
                label: model.label.clone(),
            })
            .collect(),
    }];
    if matches!(kind, "codex" | "claude") {
        fields.push(ProviderSettingsField {
            key: ProviderSettingsFieldKey::ReasoningLevel,
            label: "Reasoning".into(),
            value: settings["reasoningLevel"]
                .as_str()
                .unwrap_or_default()
                .into(),
            options: if kind == "codex" {
                reasoning_levels_for(settings["model"].as_str().unwrap_or_default())
            } else {
                &catalog().claude.reasoning_levels
            }
            .iter()
            .map(|level| ProviderSettingsOption {
                id: level.id.clone(),
                label: level.label.clone(),
            })
            .collect(),
        });
    }
    ProviderSettingsView {
        status_label,
        providers,
        fields,
    }
}
#[derive(Clone, Debug, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCatalog {
    pub agents: AgentCatalog,
    pub reasoning_levels: Vec<ReasoningLevel>,
    pub defaults: ProviderSettings,
    pub accounts: Vec<ProviderAccount>,
}

/// Shared serializer for the native endpoint and the build's prerender snapshot.
pub fn renderer_catalog(
    defaults: &Value,
    accounts: &[ProviderAccount],
    skills: &[crate::prompts::Prompt],
) -> ProviderCatalog {
    let mut agents = catalog().clone();
    for definition in [
        &mut agents.agent,
        &mut agents.claude,
        &mut agents.codex,
        &mut agents.afk,
    ] {
        definition.commands = composer_commands(definition.kind.as_str(), skills);
    }
    ProviderCatalog {
        agents,
        reasoning_levels: catalog().codex.reasoning_levels.clone(),
        defaults: resolve(&json!({"defaults": defaults, "accounts": accounts})),
        accounts: accounts.to_vec(),
    }
}

fn models(rows: &[(&str, &str, &str, Option<&str>)]) -> Vec<ModelOption> {
    rows.iter()
        .map(|(id, label, detail, short_label)| ModelOption {
            id: (*id).into(),
            label: (*label).into(),
            detail: Some((*detail).into()),
            short_label: short_label.map(str::to_owned),
            max_reasoning: None,
        })
        .collect()
}

fn with_max_reasoning(mut options: Vec<ModelOption>, caps: &[(&str, &str)]) -> Vec<ModelOption> {
    for option in &mut options {
        option.max_reasoning = caps
            .iter()
            .find(|(id, _)| *id == option.id)
            .map(|(_, level)| (*level).into());
    }
    options
}

/// The short name a model shows under, or its id when the catalog has none.
pub fn model_label(kind: &str, model: &str) -> String {
    agent_definition(kind)
        .and_then(|agent| agent.models.iter().find(|option| option.id == model))
        .map_or_else(
            || model.to_owned(),
            |option| {
                option
                    .short_label
                    .clone()
                    .unwrap_or_else(|| option.label.clone())
            },
        )
}

pub fn reasoning_levels_for(model: &str) -> &'static [ReasoningLevel] {
    let codex = &catalog().codex;
    let cap = codex
        .models
        .iter()
        .find(|option| option.id == model)
        .and_then(|option| option.max_reasoning.as_deref())
        .unwrap_or("xhigh");
    let levels = &codex.reasoning_levels;
    let end = levels
        .iter()
        .position(|level| level.id == cap)
        .map_or(levels.len(), |index| index + 1);
    &levels[..end]
}

fn commands(rows: &[(&str, &str)]) -> Vec<SlashCommand> {
    rows.iter()
        .map(|(name, description)| SlashCommand {
            name: (*name).into(),
            description: (*description).into(),
            ..Default::default()
        })
        .collect()
}

/// Local commands take precedence over skills, then provider commands.
pub fn composer_commands(kind: &str, skills: &[crate::prompts::Prompt]) -> Vec<SlashCommand> {
    let mut result = commands(&[
        ("exit", "Close this chat pane"),
        ("clear", "Clear all messages"),
        ("help", "Show available commands"),
    ]);
    for command in &mut result {
        command.action = Some("local".into());
        command.is_local_command = Some(true);
    }
    result.extend(skills.iter().map(|skill| SlashCommand {
        id: Some(skill.id.clone()),
        name: skill.command.clone(),
        description: skill.description.clone(),
        action: Some("send".into()),
        is_from_library: Some(true),
        ..Default::default()
    }));
    if let Some(definition) = agent_definition(kind) {
        result.extend(
            definition
                .native_slash_commands
                .iter()
                .cloned()
                .map(|mut command| {
                    command.action = Some("send".into());
                    command.is_local_command = Some(true);
                    command
                }),
        );
    }
    let mut seen = std::collections::HashSet::new();
    result.retain(|command| seen.insert(command.name.to_lowercase()));
    result
}

fn catalog() -> &'static AgentCatalog {
    static CATALOG: LazyLock<AgentCatalog> = LazyLock::new(|| AgentCatalog {
        agent: AgentDefinition {
            kind: WorkspaceAgentKind::Agent,
            label: "Agent".into(),
            icon_key: AgentIconKey::Agent,
            commands: vec![],
            native_slash_commands: vec![],
            models: vec![],
            default_model: String::new(),
            reasoning_levels: vec![],
        },
        claude: AgentDefinition {
            kind: WorkspaceAgentKind::Claude,
            label: "Claude".into(),
            icon_key: AgentIconKey::Anthropic,
            commands: vec![],
            native_slash_commands: commands(&[
                ("btw", "Ask a side question without adding to conversation"),
                ("bug", "Report bugs or issues"),
                ("compact", "Compact conversation history"),
                ("config", "Open config panel"),
                ("cost", "Show token usage and costs"),
                ("doctor", "Check Claude Code health"),
                ("init", "Initialize project with CLAUDE.md"),
                ("login", "Switch accounts or login"),
                ("logout", "Logout from current account"),
                ("memory", "Edit CLAUDE.md memory file"),
                ("model", "Switch AI model"),
                ("pr-comments", "View PR comments"),
                ("review", "Review code changes"),
                ("agent-setup", "Setup agent integration"),
                ("vim", "Toggle vim mode"),
            ]),
            models: models(&[
                ("claude-fable-5-2", "Fable 5.2", "★ Most capable", None),
                ("claude-fable-5-1", "Fable 5.1", "Previous Fable", None),
                ("claude-fable-5", "Fable 5", "Older Fable", None),
                ("claude-opus-5-5", "Opus 5.5", "Faster, lighter", None),
                ("claude-opus-5", "Opus 5", "Previous Opus", None),
                ("claude-opus-4-8", "Opus 4.8", "Older Opus", None),
                ("claude-opus-4-7", "Opus 4.7", "Older Opus", None),
                ("claude-opus-4-6", "Opus 4.6", "Older Opus", None),
                ("claude-sonnet-5-5", "Sonnet 5.5", "Best value", None),
                ("claude-sonnet-5", "Sonnet 5", "Previous Sonnet", None),
                ("claude-sonnet-4-6", "Sonnet 4.6", "Older Sonnet", None),
                ("claude-haiku-5-5", "Haiku 5.5", "Fastest", None),
                ("claude-haiku-4-5", "Haiku 4.5", "Previous Haiku", None),
            ]),
            default_model: "claude-fable-5-2".into(),
            reasoning_levels: [
                ("low", "Low", "Fastest, lightest thinking"),
                ("medium", "Medium", "Balanced (default)"),
                ("high", "High", "Greater depth"),
                ("xhigh", "Extra High", "Deep reasoning"),
                ("max", "Max", "Longest deliberation"),
            ]
            .into_iter()
            .map(|(id, label, detail)| ReasoningLevel {
                id: id.into(),
                label: label.into(),
                detail: detail.into(),
            })
            .collect(),
        },
        codex: AgentDefinition {
            kind: WorkspaceAgentKind::Codex,
            label: "Codex".into(),
            icon_key: AgentIconKey::Openai,
            commands: vec![],
            native_slash_commands: commands(&[(
                "goal",
                "Start, pause, resume, clear, or inspect a Codex objective",
            )]),
            models: with_max_reasoning(
                models(&[
                    (
                        "gpt-6.3-astra",
                        "GPT-6.3 Astra",
                        "Latest frontier model",
                        Some("Astra 6.3"),
                    ),
                    (
                        "gpt-6.2-sol",
                        "GPT-6.2 Sol",
                        "Everyday coding workhorse",
                        Some("Sol 6.2"),
                    ),
                    (
                        "gpt-6.2-astra",
                        "GPT-6.2 Astra",
                        "Previous Astra",
                        Some("Astra 6.2"),
                    ),
                    (
                        "gpt-6.1-terra",
                        "GPT-6.1 Terra",
                        "Fast visual and everyday work",
                        Some("Terra 6.1"),
                    ),
                    (
                        "gpt-6.1-sol",
                        "GPT-6.1 Sol",
                        "Previous Sol",
                        Some("Sol 6.1"),
                    ),
                    (
                        "gpt-6-astra",
                        "GPT-6 Astra",
                        "Complex agentic work",
                        Some("Astra"),
                    ),
                    ("gpt-6-sol", "GPT-6 Sol", "Earlier Sol model", Some("Sol")),
                    (
                        "gpt-6-luna",
                        "GPT-6 Luna",
                        "Fast & affordable",
                        Some("Luna"),
                    ),
                    ("gpt-5.6-sol", "GPT-5.6 Sol", "Previous Sol", None),
                    (
                        "gpt-5.6-terra",
                        "GPT-5.6 Terra",
                        "Balanced everyday work",
                        Some("Terra"),
                    ),
                    ("gpt-5.6-luna", "GPT-5.6 Luna", "Previous Luna", None),
                    ("gpt-5.5", "GPT-5.5", "Legacy coding model", None),
                ]),
                &[
                    ("gpt-6.3-astra", "ultra"),
                    ("gpt-6.2-sol", "ultra"),
                    ("gpt-6.2-astra", "ultra"),
                    ("gpt-6.1-terra", "ultra"),
                    ("gpt-6.1-sol", "ultra"),
                    ("gpt-6-astra", "ultra"),
                    ("gpt-6-sol", "ultra"),
                    ("gpt-6-luna", "max"),
                    ("gpt-5.6-sol", "ultra"),
                    ("gpt-5.6-terra", "ultra"),
                    ("gpt-5.6-luna", "max"),
                ],
            ),
            default_model: "gpt-6.3-astra".into(),
            reasoning_levels: [
                ("low", "Low", "Fast responses (default)"),
                ("medium", "Medium", "Balanced"),
                ("high", "High", "Greater depth"),
                ("xhigh", "Extra High", "Deep reasoning"),
                ("max", "Max", "Longer deliberation"),
                ("ultra", "Ultra", "Maximum reasoning"),
            ]
            .into_iter()
            .map(|(id, label, detail)| ReasoningLevel {
                id: id.into(),
                label: label.into(),
                detail: detail.into(),
            })
            .collect(),
        },
        afk: AgentDefinition {
            kind: WorkspaceAgentKind::Afk,
            label: "AFK".into(),
            icon_key: AgentIconKey::Agent,
            commands: vec![],
            native_slash_commands: vec![],
            models: vec![],
            default_model: String::new(),
            reasoning_levels: vec![],
        },
    });
    &CATALOG
}

fn agent_definition(kind: &str) -> Option<&'static AgentDefinition> {
    let agents = catalog();
    match kind {
        "agent" => Some(&agents.agent),
        "claude" => Some(&agents.claude),
        "codex" => Some(&agents.codex),
        "afk" => Some(&agents.afk),
        _ => None,
    }
}

/// Settings a chat can run with. An account survives only when `accounts`
/// lists it for the same provider; anything else runs on the default account.
pub fn resolve(input: &Value) -> ProviderSettings {
    let defaults = &input["defaults"];
    let default_kind = defaults["agentKind"]
        .as_str()
        .filter(|kind| matches!(*kind, "claude" | "codex" | "afk"))
        .unwrap_or("codex");
    let agent = input["agentKind"]
        .as_str()
        .and_then(agent_definition)
        .unwrap_or_else(|| agent_definition(default_kind).unwrap());
    let model = input["model"]
        .as_str()
        .into_iter()
        .chain(
            defaults["model"]
                .as_str()
                .filter(|_| agent.kind.as_str() == default_kind),
        )
        .find(|model| agent.models.iter().any(|option| option.id == *model))
        .unwrap_or(&agent.default_model);
    // Claude's levels are the first of Codex's, so one ordering maps either.
    let (supported, fallback) = if agent.kind.as_str() == "codex" {
        (reasoning_levels_for(model), "low")
    } else {
        (agent.reasoning_levels.as_slice(), "medium")
    };
    let all = &catalog().codex.reasoning_levels;
    let reasoning = input["reasoningLevel"]
        .as_str()
        .into_iter()
        .chain(
            defaults["reasoningLevel"]
                .as_str()
                .filter(|_| agent.kind.as_str() == default_kind),
        )
        .find_map(|level| {
            let index = all.iter().position(|option| option.id == level)?;
            Some(
                supported
                    .get(index.min(supported.len().checked_sub(1)?))?
                    .id
                    .as_str(),
            )
        })
        .unwrap_or(fallback);
    let account = input["account"]
        .as_str()
        .or_else(|| {
            defaults["account"]
                .as_str()
                .filter(|_| input["account"].is_null() && agent.kind.as_str() == default_kind)
        })
        .filter(|id| {
            input["accounts"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|account| account["id"] == *id && account["kind"] == agent.kind.as_str())
        })
        .unwrap_or_default();
    ProviderSettings {
        agent_kind: agent.kind.clone(),
        model: model.into(),
        account: account.into(),
        reasoning_level: if agent.reasoning_levels.is_empty() {
            String::new()
        } else {
            reasoning.into()
        },
    }
}

/// An unknown previous model is a restored session, not evidence of a config change.
pub fn requires_new_session(
    previous_kind: &str,
    previous_model: Option<&str>,
    previous_reasoning: Option<&str>,
    next_kind: &str,
    next_model: Option<&str>,
    next_reasoning: Option<&str>,
) -> bool {
    previous_kind != next_kind
        || previous_model.is_some_and(|value| Some(value) != next_model)
        || (next_kind == "codex"
            && previous_reasoning.is_some_and(|value| Some(value) != next_reasoning))
}
