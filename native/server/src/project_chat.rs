use super::*;
use inferay_core::{
    chat_protocol::ChatMessageBuffer, project_files::ProjectFileCommand,
    workspace_action::AgentWorkspaceAction,
};
static IMPORT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) async fn open(state: &ServerState, request: Request) -> ApiResult {
    #[derive(Deserialize)]
    struct Input {
        id: String,
    }
    let input: Input = api_body(request).await?;
    let _guard = IMPORT_LOCK.lock().await;
    let run = state
        .projects
        .run_for_chat(&input.id)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
    // New runs already own their live chat. Never import a snapshot over it.
    if let Some(pane_id) = run
        .result
        .as_ref()
        .and_then(|value| value["chatPaneId"].as_str())
    {
        let store = state
            .agent_state_store
            .lock()
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "Workspace lock failed"))?;
        let pane = store
            .pane(pane_id)
            .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
        if let Some(pane) = pane {
            store
                .restore_pane(pane)
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
            return Ok(json!({"paneId":pane_id}));
        }
        let saved = crate::project_definitions::managed_path(
            Path::new(&run.directory),
            "inputs/chat-pane.json",
            false,
        )
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
        if saved.exists() {
            let pane: inferay_core::agent_state::Pane = serde_json::from_slice(
                &crate::project_definitions::read(
                    Path::new(&run.directory),
                    "inputs/chat-pane.json",
                    1_048_576,
                )
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?,
            )
            .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
            if pane.id != pane_id {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "Run chat identity mismatch",
                ));
            }
            store
                .restore_pane(pane)
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
            return Ok(json!({"paneId":pane_id}));
        }
        if run.snapshot["agentRuntime"] == "local-chat/1" {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "Saved chat pane metadata is missing; the conversation was not replaced.",
            ));
        }
    }
    let active = ["running", "queued", "waiting_input"].contains(&run.status.as_str());
    let execution = &run.snapshot["execution"];
    if execution["kind"] != "agent" {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Only agent runs have a conversation",
        ));
    }
    if !run.conversation_available {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "This run has no recorded agent conversation. Review its failure details in History.",
        ));
    }
    let provider = execution["provider"].as_str().unwrap_or("codex");
    let catalog = state
        .projects
        .catalog(Some(run.project_id.clone()), None)
        .await
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
    let project = catalog
        .catalog
        .projects
        .iter()
        .find(|p| p.id == run.project_id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Project not found"))?;
    let project_directory = PathBuf::from(&catalog.root)
        .join("projects")
        .join(&project.id)
        .to_string_lossy()
        .into_owned();
    let cwd = if execution["workingDirectory"]["base"] == "external" {
        PathBuf::from(
            execution["workingDirectory"]["path"]
                .as_str()
                .unwrap_or(&project_directory),
        )
    } else {
        PathBuf::from(&project_directory).join(
            execution["workingDirectory"]["path"]
                .as_str()
                .unwrap_or("."),
        )
    };
    let log = tokio::fs::read_to_string(PathBuf::from(&run.directory).join("logs/agent.jsonl"))
        .await
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
    let mut buffer = ChatMessageBuffer::default();
    buffer.push_user(
        execution["instructions"]
            .as_str()
            .unwrap_or("Automation run"),
        None,
    );
    let mut session = None;
    for line in log.lines() {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            if let Some(id) = value["providerSessionId"].as_str() {
                session = Some(id.to_owned());
            } else if let Some(text) = value["system"].as_str() {
                buffer.push_system(text);
            } else {
                buffer.apply_event(&value);
            }
        }
    }
    if active {
        buffer.push_system("Opened the automation's recorded progress as a separate chat. The automation is still running; this chat does not receive subsequent run updates.");
        session = None;
    }
    buffer.finalize();
    let prior_pane = run.result.as_ref().and_then(|v| v["chatPaneId"].as_str());
    let (pane_id, existing) = {
        let store = state
            .agent_state_store
            .lock()
            .expect("agent state lock poisoned");
        let workspace = store
            .read()
            .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
        let existing = prior_pane.and_then(|id| workspace.as_ref()?.pane(id));
        if let Some(pane) = existing {
            let pane_id = pane.id.clone();
            store
                .apply_workspace_action(
                    &AgentWorkspaceAction::SelectPane {
                        pane_id: pane_id.clone(),
                    },
                    provider,
                )
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
            (pane_id, true)
        } else {
            let value = store
                .apply_workspace_action(
                    &AgentWorkspaceAction::AddPane {
                        group_id: None,
                        agent_kind: Some(if provider == "claude" {
                            inferay_core::provider_config::WorkspaceAgentKind::Claude
                        } else {
                            inferay_core::provider_config::WorkspaceAgentKind::Codex
                        }),
                        cwd: Some(cwd.to_string_lossy().into()),
                        reference_paths: None,
                    },
                    provider,
                )
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
            let pane = value
                .selected_pane_id()
                .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "No selected pane"))?
                .to_owned();
            store
                .set_pane_summary(&pane, Some(run.name.clone()))
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
            (pane, false)
        }
    };
    if !existing {
        save_provider_configuration(
            state,
            json!({
                "paneId":pane_id, "agentKind":provider,
                "model":execution["model"], "reasoningLevel":execution["reasoningLevel"]
            }),
        )
        .await?;
        if let Some(update) = buffer.take_update() {
            state
                .chat_persistence
                .persist_update(&pane_id, &update)
                .await
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
        }
        if let Some(session) = session {
            state
                .chat_persistence
                .save_session_reference(
                    &pane_id,
                    provider,
                    &session,
                    &cwd,
                    (
                        execution["model"].as_str(),
                        execution["reasoningLevel"].as_str(),
                        "",
                    ),
                )
                .await
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
        } else {
            state.chat_persistence.save_agent_context(&pane_id,format!("Continue this prior automation run using its captured instructions and results. This is a separate conversation from the automation; it may still be running. Do not assume the run finished or repeat its work without checking its status.\n{}\n{}",execution,run.result.clone().unwrap_or(Value::Null))).await.map_err(|e|api_error(StatusCode::BAD_REQUEST,e))?;
        }
        state
            .projects
            .command(
                ProjectFileCommand::AssociateConversation {
                    project_id: run.project_id,
                    pane_id: pane_id.clone(),
                },
                true,
            )
            .await
            .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
    }
    state
        .projects
        .attach_run_chat(&run.id, &pane_id)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
    Ok(json!({"paneId":pane_id}))
}

// Shared by live tool discovery and the generated MCP reference.
pub(crate) fn tool_definition() -> Value {
    json!({"type":"function","name":"inferay_projects","description":"Discover local automations with listAutomations (optional query and projectId; omit projectId to search every local project). Use readAutomation with its id for the complete definition and sourceHash before proposing edits. Inspect file-backed Inferay projects, resources and plugins. Use help for the current file formats and commands. createPlugin and updatePlugin prepare one complete library proposal card without saving or enabling it. Read the current library hash before proposing updates. Standalone automation saveDefinition prepares an automation card. Definitions are files; never edit SQLite. Approval, writes and execution require a user action. Skills are reusable instructions; automations are scheduled or manually triggered executions. Do not create a skill for an automation request unless explicitly asked. importShare installs a .inferay.json bundle of skills and automations shared from another Inferay: call it with the file's path to list its items, then once per item (same path, item number, and projectId for automations) to show that item's approval card. Never read or retype the bundle yourself.","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["list","listAutomations","readAutomation","importShare","help","command"]},"projectId":{"type":"string"},"query":{"type":"string"},"id":{"type":"string"},"command":{"type":"object"},"path":{"type":"string","description":"importShare: absolute path of the shared .inferay.json file"},"item":{"type":"integer","description":"importShare: item number from the bundle listing"},"repositories":{"type":"object","description":"importShare: optional map from a repository name in the bundle to a repository ID in the target project","additionalProperties":{"type":"string"}}},"required":["action"],"anyOf":[{"properties":{"action":{"enum":["list","help","listAutomations"]}}},{"properties":{"action":{"const":"importShare"}},"required":["path"]},{"properties":{"action":{"const":"readAutomation"}},"required":["id"]},{"properties":{"action":{"const":"command"}},"required":["command"]}],"additionalProperties":false}})
}
