use inferay_core::provider_config::{reasoning_levels_for, resolve};
use serde_json::json;

fn resolved_reasoning(model: &str, level: &str) -> String {
    resolve(&json!({"agentKind": "codex", "model": model, "reasoningLevel": level})).reasoning_level
}

#[test]
fn codex_reasoning_never_exceeds_the_selected_model() {
    assert_eq!(resolved_reasoning("gpt-6-sol", "ultra"), "ultra");
    assert_eq!(resolved_reasoning("gpt-6-luna", "ultra"), "max");
    assert_eq!(resolved_reasoning("gpt-6-sol", "persistent"), "ultra");
    assert_eq!(
        resolved_reasoning("gpt-6.3-astra", "persistent"),
        "persistent"
    );
    assert_eq!(resolved_reasoning("gpt-6.3-astra", "medium"), "medium");
    assert_eq!(resolved_reasoning("gpt-6-sol", "unknown"), "low");
    assert_eq!(
        reasoning_levels_for("gpt-6-luna")
            .iter()
            .map(|level| level.id.as_str())
            .collect::<Vec<_>>(),
        ["low", "medium", "high", "xhigh", "max"]
    );
}

#[test]
fn claude_chats_carry_their_own_reasoning_level() {
    let claude = |input: serde_json::Value| resolve(&input).reasoning_level;
    assert_eq!(claude(json!({"agentKind": "claude"})), "medium");
    assert_eq!(
        claude(json!({"agentKind": "claude", "reasoningLevel": "high"})),
        "high"
    );
    assert_eq!(
        claude(json!({"agentKind": "claude", "reasoningLevel": "ultra"})),
        "max",
        "Codex's top level maps to Claude's"
    );
    assert_eq!(
        claude(
            json!({"agentKind": "claude", "defaults": {"agentKind": "codex", "reasoningLevel": "low"}})
        ),
        "medium",
        "a Codex default does not set Claude's level"
    );
}

#[test]
fn models_show_under_their_short_names() {
    use inferay_core::provider_config::model_label;
    assert_eq!(model_label("claude", "claude-fable-5-2"), "Fable 5.2");
    assert_eq!(model_label("claude", "claude-opus-5-6"), "Opus 5.6");
    assert_eq!(model_label("claude", "claude-sonnet-5-6"), "Sonnet 5.6");
    assert_eq!(model_label("codex", "unknown-model"), "unknown-model");
}

#[test]
fn chats_keep_only_listed_accounts_of_their_own_provider() {
    let accounts = json!([
        {"id": "claude-work", "kind": "claude", "name": "Work", "folder": "/tmp/work"},
        {"id": "codex-home", "kind": "codex", "name": "Home", "folder": "/tmp/home"}
    ]);
    let account = |input: serde_json::Value| {
        let mut input = input;
        input["accounts"] = accounts.clone();
        resolve(&input).account
    };
    assert_eq!(
        account(json!({"agentKind": "claude", "account": "claude-work"})),
        "claude-work"
    );
    assert_eq!(
        account(json!({"agentKind": "codex", "account": "claude-work"})),
        ""
    );
    assert_eq!(
        account(json!({"agentKind": "claude", "account": "removed"})),
        ""
    );
    assert_eq!(
        resolve(&json!({"agentKind": "claude", "account": "claude-work"})).account,
        "",
        "an account nobody lists runs on the default"
    );
    let defaults = json!({"agentKind": "claude", "account": "claude-work"});
    assert_eq!(
        account(json!({"agentKind": "claude", "defaults": defaults})),
        "claude-work"
    );
    assert_eq!(
        account(json!({"agentKind": "claude", "account": "", "defaults": defaults})),
        "",
        "a chat that chose the default keeps it"
    );
    assert_eq!(
        account(json!({"agentKind": "codex", "defaults": defaults})),
        ""
    );
}

#[test]
fn current_codex_models_resolve_without_losing_model_or_effort() {
    for model in [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6.1-sol",
    ] {
        let settings =
            resolve(&json!({"agentKind": "codex", "model": model, "reasoningLevel": "ultra"}));
        assert_eq!(settings.model, model);
        assert_eq!(settings.reasoning_level, "ultra");
    }
    assert_eq!(
        resolve(&json!({"agentKind": "codex"})).model,
        "gpt-6.3-astra"
    );
    let dropped =
        resolve(&json!({"agentKind": "codex", "model": "gpt-5.5", "reasoningLevel": "high"}));
    assert_eq!(
        (dropped.model.as_str(), dropped.reasoning_level.as_str()),
        ("gpt-6.3-astra", "high"),
        "a model Codex no longer offers moves to the default and keeps its effort"
    );
    assert_ne!(
        inferay_core::provider_config::model_label("codex", "gpt-6.3-astra"),
        inferay_core::provider_config::model_label("codex", "gpt-6.2-astra")
    );
}
