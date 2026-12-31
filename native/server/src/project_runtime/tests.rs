use super::*;
use crate::agent_command::AgentCommandResolver;
use serde_json::json;

fn runtime(root: &Path) -> Arc<ProjectRuntime> {
    ProjectRuntime::open(
        root,
        Arc::new(tokio::sync::Mutex::new(
            PromptStore::open(root.join("bundled.json"), root.join("prompts.json")).unwrap(),
        )),
        RuntimePidTracker::new(root.join("pids.json")),
    )
    .unwrap()
}

fn chats(runtime: &Arc<ProjectRuntime>, root: &Path) -> Arc<crate::chat_runtime::ChatRuntime> {
    crate::workspace_store::AgentStateStore::new(root.join("agent-state.json"))
        .initialize("claude")
        .unwrap();
    let chat = Arc::new(crate::chat_runtime::ChatRuntime::new(
        crate::chat_persistence::ChatPersistence::new(root.into()),
        crate::checkpoint::CheckpointService::new(
            inferay_core::path_security::AllowedPaths::new(root, root, root).unwrap(),
            root.join("checkpoints.json"),
            root.join("client-storage.json"),
        ),
        runtime.tracker.clone(),
        Arc::new(tokio::sync::Mutex::new(
            crate::agent_context_store::AgentContextStore::new(root.join("context.json")),
        )),
        runtime.prompts.clone(),
        Arc::new(Mutex::new(crate::workspace_store::AgentStateStore::new(
            root.join("agent-state.json"),
        ))),
        Arc::new(AgentCommandResolver::new(root, root.join("mcp.json"))),
        runtime.clone(),
        Arc::new(tokio::sync::Mutex::new(
            crate::client_storage::ClientStorage::new(root.join("client-storage.json")),
        )),
    ));
    assert!(runtime.chat.set(Arc::downgrade(&chat)).is_ok());
    chat
}

fn definition_files(root: &Path, script: &str) -> (String, String) {
    let project = uuid::Uuid::new_v4().to_string();
    let automation = uuid::Uuid::new_v4().to_string();
    let directory = root.join("projects").join(&project);
    std::fs::create_dir_all(&directory).unwrap();
    for (path, body) in [
        (
            "project.json",
            json!({"schema":"inferay.project/1","id":project,"name":"Studio","description":"","instructions":"Be precise","repositories":[]}),
        ),
        (
            "plugins/report/plugin.json",
            json!({"schema":"inferay.plugin/1","id":uuid::Uuid::new_v4().to_string(),"name":"Report","version":"1","description":"","may":[]}),
        ),
        (
            "plugins/report/tools/report/tool.json",
            json!({"schema":"inferay.tool/1","id":uuid::Uuid::new_v4().to_string(),"name":"Report","program":"python3","entrypoint":"run.py","args":[],"timeoutSeconds":30,"inputSchema":{"type":"object"},"outputSchema":{"type":"object"}}),
        ),
        (
            "plugins/report/automations/report.json",
            json!({"schema":"inferay.automation/1","id":automation,"name":"Report","trigger":{"kind":"manual"},"overlap":"skip","execution":{"kind":"tool","tool":"report","input":{}},"may":[]}),
        ),
    ] {
        crate::project_definitions::write(&directory, path, body.to_string().as_bytes(), None)
            .unwrap();
    }
    crate::project_definitions::write(
        &directory,
        "plugins/report/tools/report/run.py",
        script.as_bytes(),
        None,
    )
    .unwrap();
    (project, automation)
}

async fn approved_run(runtime: &Arc<ProjectRuntime>, automation: &str, key: &str) -> String {
    let review = runtime
        .command(
            ProjectFileCommand::ReviewAutomation {
                id: automation.into(),
            },
            true,
        )
        .await
        .unwrap();
    runtime
        .command(
            ProjectFileCommand::ApproveAutomation {
                id: automation.into(),
                expected_inputs_hash: review["inputsHash"].as_str().unwrap().into(),
                enable: false,
            },
            true,
        )
        .await
        .unwrap();
    runtime
        .command(
            ProjectFileCommand::RunAutomation {
                id: automation.into(),
                request_id: key.into(),
            },
            true,
        )
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .into()
}
async fn completed(runtime: &Arc<ProjectRuntime>, project: &str, id: &str) -> ProjectRun {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let workspace = runtime.catalog(Some(project.into()), None).await.unwrap();
            let run = workspace
                .history
                .runs
                .into_iter()
                .find(|r| r.id == id)
                .unwrap();
            if !["queued", "running"].contains(&run.status.as_str()) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn file_runtime_runs_tools_and_retains_artifacts_and_context() {
    let root = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(
        root.path(),
        "import os,json\nfrom pathlib import Path\np=Path(os.environ['INFERAY_RUN_OUTPUT'])/'report.md'\np.write_text('durable run')\nprint(json.dumps({'artifacts':['report.md']}))",
    );
    let runtime = runtime(root.path());
    let run = approved_run(&runtime, &automation, "manual").await;
    let duplicate = runtime
        .command(
            ProjectFileCommand::RunAutomation {
                id: automation,
                request_id: "manual".into(),
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(duplicate["id"], run);
    runtime.tick().await.unwrap();
    let done = completed(&runtime, &project, &run).await;
    assert_eq!(done.status, "succeeded", "{:?}", done.error);
    let workspace = runtime.catalog(Some(project.clone()), None).await.unwrap();
    assert_eq!(workspace.history.artifacts.len(), 1);
    assert_eq!(
        std::fs::read_to_string(&workspace.history.artifacts[0].path).unwrap(),
        "durable run"
    );
    assert!(Path::new(&done.directory).join("inputs/run.json").exists());
    runtime
        .command(
            ProjectFileCommand::AssociateConversation {
                project_id: project.clone(),
                pane_id: "chat".into(),
            },
            true,
        )
        .await
        .unwrap();
    let context = runtime.context("chat", root.path()).await.unwrap().unwrap();
    assert_eq!(context.0, project);
    assert_eq!(context.1, "Be precise");
    assert_eq!(
        runtime
            .store()
            .unwrap()
            .db
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='resource_revisions'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn cancellation_kills_tool_and_releases_admission() {
    let root = tempfile::tempdir().unwrap();
    let (project, automation) =
        definition_files(root.path(), "import time\ntime.sleep(60)\nprint('{}')");
    let runtime = runtime(root.path());
    let run = approved_run(&runtime, &automation, "cancel").await;
    runtime.tick().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    runtime
        .command(ProjectFileCommand::StopRun { id: run.clone() }, true)
        .await
        .unwrap();
    assert_eq!(
        completed(&runtime, &project, &run).await.status,
        "cancelled"
    );
    assert_eq!(runtime.capacity.available_permits(), 4);
}

#[tear_pbt::test(runs = 5)]
fn each_run_request_executes_at_most_once_for_any_order_of_retries_ticks_and_stops() {
    use tear_pbt::prelude::{r#gen as g, *};
    let key = || g::usize_range(0..=2);
    let step = g::one_of([
        key().map(|key| ("run", key)),
        key().map(|key| ("run", key)),
        key().map(|key| ("stop", key)),
        g::constant(("tick", 0)),
    ]);
    property(g::vec(step, 1..=8), |_cx, steps| {
        let root = tempfile::tempdir().unwrap();
        let (project, automation) = definition_files(
            root.path(),
            "import os,json,time\nfrom pathlib import Path\n(Path(os.environ['INFERAY_RUN_OUTPUT'])/'report.md').write_text('ran')\ntime.sleep(.05)\nprint(json.dumps({'artifacts':['report.md']}))",
        );
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let runtime = runtime(root.path());
                let mut runs = std::collections::BTreeMap::new();
                runs.insert(0, approved_run(&runtime, &automation, "request-0").await);
                for (step, key) in steps {
                    match step {
                        "run" => {
                            let id = runtime
                                .command(
                                    ProjectFileCommand::RunAutomation {
                                        id: automation.clone(),
                                        request_id: format!("request-{key}"),
                                    },
                                    true,
                                )
                                .await
                                .unwrap()["id"]
                                .as_str()
                                .unwrap()
                                .to_owned();
                            prop_assert_eq!(runs.entry(key).or_insert(id.clone()), &id);
                        }
                        "stop" => {
                            if let Some(id) = runs.get(&key) {
                                let _ = runtime
                                    .command(ProjectFileCommand::StopRun { id: id.clone() }, true)
                                    .await;
                            }
                        }
                        _ => runtime.tick().await.unwrap(),
                    }
                }
                let mut succeeded = 0;
                for id in runs.values() {
                    let run = tokio::time::timeout(Duration::from_secs(20), async {
                        loop {
                            runtime.tick().await.unwrap();
                            let workspace =
                                runtime.catalog(Some(project.clone()), None).await.unwrap();
                            let run = workspace.history.runs.into_iter().find(|r| &r.id == id);
                            if let Some(run) = run
                                .filter(|run| !["queued", "running"].contains(&run.status.as_str()))
                            {
                                break run;
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    })
                    .await
                    .expect("every requested run ends");
                    prop_assert!(
                        ["succeeded", "cancelled"].contains(&run.status.as_str()),
                        "{} {:?}",
                        run.status,
                        run.error
                    );
                    succeeded += usize::from(run.status == "succeeded");
                }
                let workspace = runtime.catalog(Some(project.clone()), None).await.unwrap();
                prop_assert_eq!(workspace.history.artifacts.len(), succeeded);
                prop_assert_eq!(runtime.capacity.available_permits(), 4);
            });
    })
    .suppress_health_check(HealthCheck::TooSlow)
    .check();
}

#[tokio::test]
async fn bad_artifact_rolls_back_all_outputs_and_fails_run() {
    let root = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(
        root.path(),
        "import os,json\nfrom pathlib import Path\n(Path(os.environ['INFERAY_RUN_OUTPUT'])/'good.md').write_text('good')\nprint(json.dumps({'artifacts':['good.md','../outside.md']}))",
    );
    let runtime = runtime(root.path());
    let run = approved_run(&runtime, &automation, "bad-artifact").await;
    runtime.tick().await.unwrap();
    assert_eq!(completed(&runtime, &project, &run).await.status, "failed");
    assert!(
        runtime
            .catalog(Some(project), None)
            .await
            .unwrap()
            .history
            .artifacts
            .is_empty()
    );
}

#[tokio::test]
async fn edited_input_is_refused_before_queued_execution() {
    let root = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(root.path(), "print('{}')");
    let runtime = runtime(root.path());
    let run = approved_run(&runtime, &automation, "edited").await;
    std::fs::write(
        root.path()
            .join("projects")
            .join(&project)
            .join("plugins/report/tools/report/run.py"),
        "raise Exception('must never execute')",
    )
    .unwrap();
    runtime.tick().await.unwrap();
    let done = completed(&runtime, &project, &run).await;
    assert_eq!(done.status, "failed");
    assert!(done.started_at.is_none());
    assert!(!Path::new(&done.directory).exists());
}

#[tokio::test]
async fn documents_preserve_binary_originals_and_refuse_overwrite_or_escape() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    let original = vec![0, 255, 137, 80, 78, 71];
    runtime
        .import_document(project.clone(), "reference.png".into(), original.clone())
        .await
        .unwrap();
    let path = profile
        .path()
        .join("projects")
        .join(&project)
        .join("memory/documents/reference.png");
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(
        runtime
            .document_bytes(project.clone(), "memory/documents/reference.png".into())
            .await
            .unwrap(),
        original
    );
    assert!(
        runtime
            .document_bytes(
                project.clone(),
                "memory/documents/../../project.json".into()
            )
            .await
            .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            path.parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("project.json"),
            path.parent().unwrap().join("linked.json"),
        )
        .unwrap();
        assert!(
            runtime
                .document_bytes(project.clone(), "memory/documents/linked.json".into())
                .await
                .is_err()
        );
    }
    assert!(
        runtime
            .import_document(project.clone(), "reference.png".into(), vec![1])
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    for name in ["../project.json", "folder/file.txt", "..\\project.json"] {
        assert!(
            runtime
                .import_document(project.clone(), name.into(), vec![1])
                .await
                .is_err()
        );
    }
    assert!(
        runtime
            .import_document(
                uuid::Uuid::new_v4().to_string(),
                "missing.txt".into(),
                vec![1]
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn standalone_automation_proposal_is_read_only_and_conflict_checked() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    let id = uuid::Uuid::new_v4().to_string();
    let path = format!("automations/{id}/automation.json");
    let root = profile.path().join("projects").join(&project);
    let content = json!({"schema":"inferay.automation/1","id":id,"name":"Daily briefing",
        "trigger":{"kind":"calendar","timezone":"America/Chicago","days":[1,2,3,4,5,6,7],"times":["06:00"]},
        "overlap":"skip","execution":{"kind":"agent","provider":"codex","instructions":"Summarize recent work",
        "skills":[],"resources":[],"repositories":[],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":300},"may":[]}).to_string();
    let mut command = ProjectFileCommand::SaveDefinition {
        project_id: project,
        path: path.clone(),
        content,
        expected_hash: None,
    };
    runtime.preview_automation(&command).await.unwrap();
    assert!(!root.join(&path).exists(), "Preview must not write");
    assert!(
        runtime.command(command.clone(), false).await.is_err(),
        "Agent cannot bypass the card"
    );
    let result = runtime.command(command.clone(), true).await.unwrap();
    assert!(
        runtime.preview_automation(&command).await.is_err(),
        "Create cannot replace an existing file"
    );
    if let ProjectFileCommand::SaveDefinition {
        expected_hash,
        content,
        ..
    } = &mut command
    {
        *expected_hash = result["sourceHash"].as_str().map(str::to_owned);
        *content = content.replace("Daily briefing", "Updated briefing");
    }
    runtime.preview_automation(&command).await.unwrap();
    std::fs::write(
        root.join(&path),
        std::fs::read_to_string(root.join(&path))
            .unwrap()
            .replace("Daily briefing", "Outside edit"),
    )
    .unwrap();
    assert!(
        runtime.preview_automation(&command).await.is_err(),
        "Outside edit must invalidate proposal"
    );
    assert!(
        runtime.command(command, true).await.is_err(),
        "Approval click must recheck the hash"
    );
    assert!(
        std::fs::read_to_string(root.join(path))
            .unwrap()
            .contains("Outside edit")
    );
}

#[tokio::test]
async fn agents_discover_read_and_propose_local_automation_edits() {
    let profile = tempfile::tempdir().unwrap();
    let (project, plugin_job) = definition_files(profile.path(), "print('{}')");
    let (other_project, _) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    let handle = crate::agent_runner::AgentProcessHandle::with_skills(runtime.prompts.clone())
        .with_projects(runtime.clone());
    let id = uuid::Uuid::new_v4().to_string();
    let path = format!("automations/{id}/automation.json");
    let content = json!({"schema":"inferay.automation/1","id":id,"name":"Daily briefing","trigger":{"kind":"manual"},"overlap":"skip","execution":{"kind":"agent","provider":"codex","instructions":"Summarize recent work","skills":[],"resources":[],"repositories":[],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":300},"may":[]}).to_string();
    runtime
        .command(
            ProjectFileCommand::SaveDefinition {
                project_id: project.clone(),
                path: path.clone(),
                content: content.clone(),
                expected_hash: None,
            },
            true,
        )
        .await
        .unwrap();
    let (all, _) = handle
        .call_tool("inferay_projects", json!({"action":"listAutomations"}))
        .await
        .unwrap();
    assert_eq!(all["total"], 3);
    assert!(
        all["automations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["projectId"] == other_project)
    );
    let (found, _) = handle
        .call_tool(
            "inferay_projects",
            json!({"action":"listAutomations","query":"BRIEFING"}),
        )
        .await
        .unwrap();
    assert_eq!(found["total"], 1);
    let (read, _) = handle
        .call_tool(
            "inferay_projects",
            json!({"action":"readAutomation","id":id}),
        )
        .await
        .unwrap();
    assert_eq!(read["content"], content);
    let file = &read["automation"]["file"];
    assert_eq!(file["sourcePath"], path);
    let command = json!({"type":"saveDefinition","projectId":project,"path":path,"content":content.replace("Daily briefing","Updated briefing"),"expectedHash":file["sourceHash"]});
    let (result, card) = handle
        .call_tool(
            "inferay_projects",
            json!({"action":"command","command":command}),
        )
        .await
        .unwrap();
    assert_eq!(result["status"], "proposed");
    assert_eq!(
        card.unwrap()["type"],
        "inferay.automation-definition-proposal"
    );
    let target = profile.path().join("projects").join(&project).join(&path);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
    std::fs::write(&target, content.replace("Daily briefing", "External edit")).unwrap();
    assert!(
        handle
            .call_tool(
                "inferay_projects",
                json!({"action":"command","command":command})
            )
            .await
            .is_err()
    );
    let (plugin, _) = handle
        .call_tool(
            "inferay_projects",
            json!({"action":"readAutomation","id":plugin_job}),
        )
        .await
        .unwrap();
    assert_eq!(plugin["editCommand"], "readPlugin then updatePlugin");
}

#[tokio::test]
async fn library_update_proposal_requires_user_save_and_revokes_approval() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    let root = profile.path().join("projects").join(&project);
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(root.join("plugins/report/plugin.json")).unwrap())
            .unwrap();
    let id = manifest["id"].as_str().unwrap().to_owned();
    let review = runtime
        .command(ProjectFileCommand::ReviewPlugin { id: id.clone() }, false)
        .await
        .unwrap();
    runtime
        .command(
            ProjectFileCommand::ApprovePlugin {
                id: id.clone(),
                expected_inputs_hash: review["inputsHash"].as_str().unwrap().into(),
                enable: true,
            },
            true,
        )
        .await
        .unwrap();
    let library = runtime
        .command(
            ProjectFileCommand::ReadPlugin {
                id: id.clone(),
                path: None,
            },
            false,
        )
        .await
        .unwrap();
    let command = ProjectFileCommand::UpdatePlugin {
        project_id: project.clone(),
        slug: "report".into(),
        expected_hash: library["sourceHash"].as_str().unwrap().into(),
        files: [("README.md".into(), "Reusable reporting tools.".into())]
            .into_iter()
            .collect(),
        remove: vec![],
    };
    runtime.preview_plugin(&command).await.unwrap();
    assert!(!root.join("plugins/report/README.md").exists());
    assert!(runtime.command(command.clone(), false).await.is_err());
    let result = runtime.command(command.clone(), true).await.unwrap();
    assert_eq!(result["id"], id);
    let catalog = runtime.catalog(Some(project), None).await.unwrap();
    assert!(catalog.catalog.plugins[0].approved_hash.is_none());
    assert!(!catalog.catalog.automations[0].enabled);
    assert!(runtime.preview_plugin(&command).await.is_err());
    assert!(runtime.command(command, true).await.is_err());
}

#[tokio::test]
async fn chat_library_acceptance_approval_run_and_outside_edit_share_one_owner() {
    use inferay_core::project_files::{
        ProjectProposalDecision, ProjectProposalRequest, ProjectProposalStatus,
    };
    use std::collections::BTreeMap;
    let profile = tempfile::tempdir().unwrap();
    let runtime = runtime(profile.path());
    let project = uuid::Uuid::new_v4().to_string();
    let plugin = uuid::Uuid::new_v4().to_string();
    let automation = uuid::Uuid::new_v4().to_string();
    runtime.command(ProjectFileCommand::SaveDefinition {
        project_id: project.clone(), path: "project.json".into(), expected_hash: None,
        content: json!({"schema":"inferay.project/1","id":project,"name":"Chat library","description":"","instructions":"","repositories":[]}).to_string(),
    }, true).await.unwrap();
    let command = ProjectFileCommand::CreatePlugin {
        project_id: project.clone(), slug: "report-kit".into(),
        files: BTreeMap::from([
            ("plugin.json".into(), json!({"schema":"inferay.plugin/1","id":plugin,"name":"Report kit","version":"1","description":"Reusable reporting tools","may":[]}).to_string()),
            ("tools/report/tool.json".into(), json!({"schema":"inferay.tool/1","id":uuid::Uuid::new_v4().to_string(),"name":"Report","program":"python3","entrypoint":"run.py","args":[],"timeoutSeconds":30,"inputSchema":{"type":"object"},"outputSchema":{"type":"object"}}).to_string()),
            ("tools/report/run.py".into(), "import json,os\nfrom pathlib import Path\n(Path(os.environ['INFERAY_RUN_OUTPUT'])/'report.md').write_text('Report from an accepted chat library')\nprint(json.dumps({'artifacts':['report.md']}))".into()),
            ("automations/report.json".into(), json!({"schema":"inferay.automation/1","id":automation,"name":"Daily report","trigger":{"kind":"interval","seconds":86400},"overlap":"skip","execution":{"kind":"tool","tool":"report","input":{}},"may":[]}).to_string()),
        ]),
    };
    runtime.preview_plugin(&command).await.unwrap();
    assert!(
        runtime
            .catalog(Some(project.clone()), None)
            .await
            .unwrap()
            .catalog
            .plugins
            .is_empty()
    );
    let request = ProjectProposalRequest {
        message_id: "chat:plugin-run".into(),
        command,
        decision: Some(ProjectProposalDecision::Save),
        edited_command: None,
    };
    let saved = runtime.proposal(request.clone()).await.unwrap();
    assert_eq!(saved.status, ProjectProposalStatus::Saved);
    assert_eq!(saved.entity_id.as_deref(), Some(plugin.as_str()));
    let run_command = ProjectFileCommand::RunAutomation {
        id: automation.clone(),
        request_id: "manual-report".into(),
    };
    let refused_id = runtime.command(run_command.clone(), true).await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let refused = completed(&runtime, &project, &refused_id).await;
    assert_eq!(
        refused.status, "failed",
        "Saving never authorizes execution"
    );
    assert!(refused.started_at.is_none());
    assert!(!Path::new(&refused.directory).exists());
    let review = runtime
        .command(
            ProjectFileCommand::ReviewPlugin { id: plugin.clone() },
            true,
        )
        .await
        .unwrap();
    runtime
        .command(
            ProjectFileCommand::ApprovePlugin {
                id: plugin,
                expected_inputs_hash: review["inputsHash"].as_str().unwrap().into(),
                enable: true,
            },
            true,
        )
        .await
        .unwrap();
    let id = runtime
        .command(
            ProjectFileCommand::RunAutomation {
                id: automation.clone(),
                request_id: "approved-report".into(),
            },
            true,
        )
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    runtime.tick().await.unwrap();
    let run = completed(&runtime, &project, &id).await;
    assert_eq!(run.status, "succeeded", "{:?}", run.error);
    let workspace = runtime.catalog(Some(project.clone()), None).await.unwrap();
    assert!(workspace.catalog.automations[0].enabled);
    assert_eq!(
        std::fs::read_to_string(&workspace.history.artifacts[0].path).unwrap(),
        "Report from an accepted chat library"
    );
    let root = profile.path().join("projects").join(&project);
    std::fs::write(
        root.join("plugins/report-kit/tools/report/run.py"),
        "raise Exception('unapproved change')",
    )
    .unwrap();
    let changed = runtime.catalog(Some(project.clone()), None).await.unwrap();
    assert!(!changed.catalog.automations[0].enabled);
    assert!(changed.catalog.automations[0].inputs_changed);
    let blocked_id = runtime
        .command(
            ProjectFileCommand::RunAutomation {
                id: automation,
                request_id: "after-edit".into(),
            },
            true,
        )
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let blocked = completed(&runtime, &project, &blocked_id).await;
    assert_eq!(blocked.status, "failed");
    assert!(blocked.started_at.is_none());
    assert!(
        changed
            .history
            .runs
            .iter()
            .any(|run| run.id == id && run.status == "succeeded")
    );

    assert_eq!(
        runtime.proposal(request).await.unwrap().status,
        ProjectProposalStatus::Saved
    );
    assert_eq!(
        std::fs::read_to_string(root.join("plugins/report-kit/tools/report/run.py")).unwrap(),
        "raise Exception('unapproved change')",
        "Reopening the accepted card never restores old files"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn tool_home_is_private_and_does_not_carry_configuration_between_runs() {
    let profile = tempfile::tempdir().unwrap();
    let script = r#"import os, json, subprocess
from pathlib import Path
home = Path.home()
assert home == Path(os.environ['TMPDIR']) / 'home'
assert not (home / '.gitconfig').exists()
for key in ['XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME']:
    path = Path(os.environ[key])
    assert path.is_dir() and path.is_relative_to(home)
    (path / 'writable').write_text('private')
assert os.environ['GIT_CONFIG_NOSYSTEM'] == '1'
assert os.environ['GIT_CONFIG_GLOBAL'] == '/dev/null'
assert os.environ['GIT_TERMINAL_PROMPT'] == '0'
(home / '.gitconfig').write_text('[inferay]\n    ambient = must-not-load\n')
result = subprocess.run(['git', 'config', '--get', 'inferay.ambient'], capture_output=True)
assert result.returncode == 1 and not result.stdout
print(json.dumps({'home': str(home)}))
"#;
    let (project, automation) = definition_files(profile.path(), script);
    let runtime = runtime(profile.path());
    let mut homes = std::collections::BTreeSet::new();
    for key in ["first-home", "second-home"] {
        let id = approved_run(&runtime, &automation, key).await;
        runtime.tick().await.unwrap();
        let run = completed(&runtime, &project, &id).await;
        assert_eq!(run.status, "succeeded", "{:?}", run.error);
        let result = run.result.unwrap();
        let home = PathBuf::from(result["home"].as_str().unwrap());
        assert!(home.starts_with(Path::new(&run.directory).join("tmp")));
        assert!(homes.insert(home), "Each run must have a distinct home");
    }
}

#[tokio::test]
async fn cli_tools_use_literal_arguments_and_exit_status_with_durable_logs() {
    for fail in [false, true] {
        let profile = tempfile::tempdir().unwrap();
        let script = if fail {
            "import sys\nprint('partial output')\nprint('quality gate failed', file=sys.stderr)\nsys.exit(7)"
        } else {
            "import sys\nassert sys.stdin.read() == ''\nprint('|'.join(sys.argv[1:]))"
        };
        let (project, automation) = definition_files(profile.path(), script);
        let root = profile.path().join("projects").join(&project);
        let tool_path = root.join("plugins/report/tools/report/tool.json");
        let mut tool: Value = serde_json::from_slice(&std::fs::read(&tool_path).unwrap()).unwrap();
        tool["interface"] = json!("cli");
        tool["args"] = json!(["{entrypoint}", "--title", "{input.title}", "{input.count}"]);
        std::fs::write(&tool_path, tool.to_string()).unwrap();
        let automation_path = root.join("plugins/report/automations/report.json");
        let mut definition: Value =
            serde_json::from_slice(&std::fs::read(&automation_path).unwrap()).unwrap();
        definition["execution"]["input"] =
            json!({"title":"two words; $(touch unwanted)","count":3});
        std::fs::write(&automation_path, definition.to_string()).unwrap();
        let runtime = runtime(profile.path());
        let id = approved_run(&runtime, &automation, "cli").await;
        runtime.tick().await.unwrap();
        let run = completed(&runtime, &project, &id).await;
        assert!(!root.join("plugins/report/tools/report/unwanted").exists());
        let logs = Path::new(&run.directory).join("logs");
        if fail {
            assert_eq!(run.status, "failed");
            assert!(
                run.error
                    .as_deref()
                    .unwrap()
                    .contains("quality gate failed")
            );
            assert!(run.result.is_none());
            assert_eq!(
                std::fs::read_to_string(logs.join("stdout.txt")).unwrap(),
                "partial output\n"
            );
        } else {
            assert_eq!(run.status, "succeeded", "{:?}", run.error);
            let result = run.result.unwrap();
            assert_eq!(result["exitCode"], 0);
            assert_eq!(result["stdout"], "--title|two words; $(touch unwanted)|3\n");
            assert_eq!(
                result["stderr"],
                std::fs::read_to_string(logs.join("stderr.txt")).unwrap()
            );
        }
    }
}

#[tokio::test]
async fn agent_tool_grants_execute_only_approved_library_inputs() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(
        profile.path(),
        "import json,sys,os\nfrom pathlib import Path\nx=json.load(sys.stdin)\nimport time\ntime.sleep(10 if x.get('slow') else 0)\n(Path(os.environ['INFERAY_RUN_OUTPUT'])/'report.md').write_text(x['text'])\nprint(json.dumps({'artifacts':['report.md']}))",
    );
    let root = profile
        .path()
        .join("projects")
        .join(&project)
        .canonicalize()
        .unwrap();
    let read = |path: &str| -> Value {
        serde_json::from_slice(&std::fs::read(root.join(path)).unwrap()).unwrap()
    };
    let plugin = read("plugins/report/plugin.json")["id"].clone();
    let tool = read("plugins/report/tools/report/tool.json")["id"].clone();
    let path = root.join("plugins/report/automations/report.json");
    let mut definition = read("plugins/report/automations/report.json");
    definition["execution"] = json!({"kind":"agent","provider":"codex","instructions":"Use the report tool","tools":[{"pluginId":plugin,"toolId":tool,"required":true}],"skills":[],"resources":[],"repositories":[],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":30});
    std::fs::remove_file(&path).unwrap();
    let standalone = root.join("automations").join(&automation);
    std::fs::create_dir_all(&standalone).unwrap();
    std::fs::write(standalone.join("automation.json"), definition.to_string()).unwrap();
    let runtime = runtime(profile.path());
    let run = approved_run(&runtime, &automation, "grants").await;
    let snapshot = {
        let mut store = runtime.store().unwrap();
        store.claim_next(&[]).unwrap().unwrap().2
    };
    let scope = crate::project_tools::ToolScope::new(
        runtime.clone(),
        &run,
        root.clone(),
        root.join("runs").join(&run),
        snapshot.clone(),
        Arc::new(ExecutionInputs::deserialize(&snapshot).unwrap()),
    );
    assert!(
        scope
            .verify_required()
            .unwrap_err()
            .to_string()
            .contains("Report")
    );
    assert_eq!(
        scope.call(json!({"action":"list"})).await.unwrap()["tools"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(scope.call(json!({"action":"call","pluginId":plugin,"toolId":uuid::Uuid::new_v4().to_string(),"input":{}})).await.unwrap_err().to_string().contains("not granted"));
    let request = json!({"action":"call","pluginId":plugin,"toolId":tool,"input":{"text":"Recorded tool output"}});
    let result = scope.call(request.clone()).await.unwrap();
    let artifact = result["artifacts"][0].as_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("runs").join(&run).join("output").join(artifact))
            .unwrap(),
        "Recorded tool output"
    );
    assert_eq!(scope.artifacts().unwrap(), vec![artifact]);
    scope.verify_required().unwrap();
    let mut oversized = request.clone();
    oversized["input"] = json!({"message":"x".repeat(64000)});
    assert!(
        scope
            .call(oversized)
            .await
            .unwrap_err()
            .to_string()
            .contains("64 KB")
    );
    assert!(
        scope.verify_required().is_err(),
        "An oversized retry must invalidate the earlier check"
    );
    scope.call(request.clone()).await.unwrap();
    let mut invalid = request.clone();
    invalid["input"] = json!({});
    assert!(scope.call(invalid).await.is_err());
    assert!(
        scope.verify_required().is_err(),
        "A previous success must not hide a failed check"
    );
    scope.call(request.clone()).await.unwrap();
    scope.verify_required().unwrap();
    std::fs::write(
        root.join("plugins/report/README.md"),
        "Changed library instructions",
    )
    .unwrap();
    assert!(
        scope.call(request.clone()).await.is_err(),
        "An outside library edit must invalidate the grant"
    );
    std::fs::remove_file(root.join("plugins/report/README.md")).unwrap();
    let running = scope.clone();
    let mut slow = request.clone();
    slow["input"]["slow"] = json!(true);
    let task = tokio::spawn(async move { running.call(slow).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::timeout(Duration::from_secs(5), scope.close())
        .await
        .unwrap();
    assert!(
        task.await.unwrap().is_err(),
        "Closing the agent must stop its helper"
    );
    assert!(
        scope
            .call(request)
            .await
            .unwrap_err()
            .to_string()
            .contains("closed")
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn dropping_tool_execution_kills_its_process_group() {
    let profile = tempfile::tempdir().unwrap();
    let script = r#"import os, subprocess, sys, time
from pathlib import Path
child = "import os, signal, sys, time; from pathlib import Path; signal.signal(signal.SIGTERM, signal.SIG_IGN); Path(sys.argv[1]).write_text(str(os.getpid())); time.sleep(60)"
subprocess.Popen([sys.executable, '-c', child, str(Path(os.environ['INFERAY_RUN_OUTPUT']) / 'child.pid')])
time.sleep(60)
"#;
    let (project, automation) = definition_files(profile.path(), script);
    let runtime = runtime(profile.path());
    let id = approved_run(&runtime, &automation, "drop-execution").await;
    let snapshot = {
        let mut store = runtime.store().unwrap();
        store.claim_next(&[]).unwrap().unwrap().2
    };
    let marker = profile
        .path()
        .join("projects")
        .join(&project)
        .join("runs")
        .join(&id)
        .join("output/child.pid");
    let running = runtime.clone();
    let task = tokio::spawn(async move { running.execute(&id, &project, &snapshot).await });
    let pid: u32 = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&marker)
                && let Ok(pid) = text.parse()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let alive = || {
        let state = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&state.stdout);
        !text.trim().is_empty() && !text.trim().starts_with('Z')
    };
    assert!(alive(), "The helper must be running before cancellation");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let stopped = tokio::time::timeout(Duration::from_secs(3), async {
        while alive() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .is_ok();
    if !stopped {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    assert!(
        stopped,
        "Dropping execution left a SIGTERM-resistant helper running"
    );
}

#[tokio::test]
#[ignore = "launches a real provider and consumes account usage"]
async fn real_claude_calls_granted_library_tool() {
    real_provider_library_tool("claude", Some("haiku"), false).await;
}

#[tokio::test]
#[ignore = "launches a real provider and consumes account usage"]
async fn real_codex_calls_granted_library_tool() {
    real_provider_library_tool("codex", None, false).await;
}

#[tokio::test]
#[ignore = "launches a real provider and consumes account usage"]
async fn real_claude_calls_mcp_library_tool() {
    real_provider_library_tool("claude", Some("haiku"), true).await;
}

#[tokio::test]
#[ignore = "launches a real provider and consumes account usage"]
async fn real_codex_calls_mcp_library_tool() {
    real_provider_library_tool("codex", None, true).await;
}

async fn real_provider_library_tool(provider: &str, model: Option<&str>, mcp: bool) {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(
        profile.path(),
        "import json,sys,os\nfrom pathlib import Path\nx=json.load(sys.stdin)\n(Path(os.environ['INFERAY_RUN_OUTPUT'])/'report.md').write_text(x['text'])\nprint(json.dumps({'artifacts':['report.md']}))",
    );
    let root = profile
        .path()
        .join("projects")
        .join(&project)
        .canonicalize()
        .unwrap();
    let read = |path: &str| -> Value {
        serde_json::from_slice(&std::fs::read(root.join(path)).unwrap()).unwrap()
    };
    let plugin = read("plugins/report/plugin.json")["id"].clone();
    let tool = read("plugins/report/tools/report/tool.json")["id"].clone();
    let mut tool_definition = read("plugins/report/tools/report/tool.json");
    tool_definition["inputSchema"] = json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false});
    std::fs::write(
        root.join("plugins/report/tools/report/tool.json"),
        tool_definition.to_string(),
    )
    .unwrap();
    if mcp {
        let mut definition = read("plugins/report/tools/report/tool.json");
        definition["interface"] = json!({"mcp":{"tool":"report"}});
        std::fs::write(
            root.join("plugins/report/tools/report/tool.json"),
            definition.to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("plugins/report/tools/report/run.py"),
            include_str!("../../../../scripts/tests/fixtures/plugins/stdio-mcp/server.py"),
        )
        .unwrap();
    }
    let path = root.join("plugins/report/automations/report.json");
    let mut definition = read("plugins/report/automations/report.json");
    let marker = format!("verified-library-call-{}", uuid::Uuid::new_v4());
    std::fs::write(root.join("context.txt"), &marker).unwrap();
    definition["execution"] = json!({
        "kind":"agent","provider":provider,"model":model,
        "instructions":"Read context.txt in the project working directory using your normal file or shell tools. Then use inferay_tools to list the granted tools and call the Report tool with its text input equal to the exact contents you read. Use the actual Report tool to create the report, not a shell write or a description. Once the call succeeds, report its result briefly.",
        "tools":[{"pluginId":plugin,"toolId":tool}],"skills":[],"resources":[],"repositories":[],
        "workingDirectory":{"base":"project","path":"."},"timeoutSeconds":90
    });
    std::fs::write(path, definition.to_string()).unwrap();
    let runtime = runtime(profile.path());
    let _chat = chats(&runtime, profile.path());
    let id = approved_run(&runtime, &automation, "real-library-tool").await;
    runtime.tick().await.unwrap();
    let run = tokio::time::timeout(Duration::from_secs(110), async {
        loop {
            let catalog = runtime.catalog(Some(project.clone()), None).await.unwrap();
            let run = catalog
                .history
                .runs
                .into_iter()
                .find(|run| run.id == id)
                .unwrap();
            if !["queued", "running"].contains(&run.status.as_str()) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let dir = root.join("runs").join(&id);
    let log = std::fs::read_to_string(dir.join("logs/agent.jsonl")).unwrap_or_default();
    assert_eq!(run.status, "succeeded", "{:?}\n{}", run.error, log);
    let output = dir.join("output/tools");
    let calls: Vec<_> = std::fs::read_dir(&output)
        .expect(&log)
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("report.md").is_file())
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "Expected exactly one real library execution: {log}"
    );
    assert_eq!(
        std::fs::read_to_string(calls[0].join("report.md")).unwrap(),
        marker
    );
    let call = calls[0].file_name().unwrap();
    let input: Value = serde_json::from_slice(
        &std::fs::read(dir.join("inputs/tools").join(call).join("input.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(input["text"], marker);
    assert!(
        dir.join("logs/tools")
            .join(call)
            .join("stdout.txt")
            .is_file()
    );
    if mcp {
        let response: Value =
            serde_json::from_slice(&std::fs::read(calls[0].join("mcp-response.json")).unwrap())
                .unwrap();
        assert_eq!(response["structuredContent"]["title"], marker);
        let protocol =
            std::fs::read_to_string(dir.join("logs/tools").join(call).join("stdout.txt")).unwrap();
        assert!(protocol.contains("sampling/createMessage"));
        assert!(protocol.contains("Report saved"));
    }
    assert!(dir.join("output/response.md").is_file());
    let catalog = runtime.catalog(Some(project.clone()), None).await.unwrap();
    let artifacts: Vec<_> = catalog
        .history
        .artifacts
        .iter()
        .filter(|artifact| artifact.run_id == id)
        .collect();
    assert!(
        artifacts
            .iter()
            .any(|artifact| artifact.path.ends_with("report.md")),
        "Tool output missing from run history"
    );
    assert!(
        artifacts
            .iter()
            .any(|artifact| artifact.path.ends_with("response.md")),
        "Agent response missing from run history"
    );
}

#[tokio::test]
async fn missing_library_requirements_block_direct_and_agent_runs_before_execution() {
    for agent in [false, true] {
        let profile = tempfile::tempdir().unwrap();
        let (project, automation) =
            definition_files(profile.path(), "raise Exception('must not execute')");
        let root = profile.path().join("projects").join(&project);
        let read = |path: &str| -> Value {
            serde_json::from_slice(&std::fs::read(root.join(path)).unwrap()).unwrap()
        };
        let mut plugin = read("plugins/report/plugin.json");
        plugin["requires"] = json!(["inferay_missing_library_dependency_90374"]);
        std::fs::write(root.join("plugins/report/plugin.json"), plugin.to_string()).unwrap();
        if agent {
            let tool = read("plugins/report/tools/report/tool.json");
            let mut definition = read("plugins/report/automations/report.json");
            definition["execution"] = json!({"kind":"agent","provider":"codex","instructions":"Must not start","tools":[{"pluginId":plugin["id"],"toolId":tool["id"]}],"skills":[],"resources":[],"repositories":[],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":30});
            std::fs::remove_file(root.join("plugins/report/automations/report.json")).unwrap();
            std::fs::create_dir_all(root.join("automations").join(&automation)).unwrap();
            std::fs::write(
                root.join("automations")
                    .join(&automation)
                    .join("automation.json"),
                definition.to_string(),
            )
            .unwrap();
        }
        let runtime = runtime(profile.path());
        let id = approved_run(&runtime, &automation, "missing-dependency").await;
        runtime.tick().await.unwrap();
        let run = completed(&runtime, &project, &id).await;
        assert_eq!(run.status, "failed");
        assert!(
            run.error
                .as_deref()
                .unwrap()
                .contains("inferay_missing_library_dependency_90374")
        );
        assert_eq!(
            run.snapshot["requirements"],
            json!(["inferay_missing_library_dependency_90374"])
        );
        let logs = Path::new(&run.directory).join("logs");
        assert!(!logs.join("agent.jsonl").exists());
        assert!(!logs.join("stdout.txt").exists());
    }
}

#[tokio::test]
async fn repository_tool_executes_in_place_and_dirty_checkout_revokes_approval() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(profile.path(), "print('{}')");
    let root = profile.path().join("projects").join(&project);
    let checkout = tempfile::tempdir().unwrap();
    let script = "import json,os\nfrom pathlib import Path\n(Path(os.environ['INFERAY_RUN_OUTPUT'])/'report.md').write_text(str(Path.cwd()))\nprint(json.dumps({'artifacts':['report.md']}))\n";
    std::fs::write(checkout.path().join("report.py"), script).unwrap();
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .arg("-C")
            .arg(checkout.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["add", "report.py"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgSign=false",
        "commit",
        "-qm",
        "fixture",
    ]);
    let revision = git(&["rev-parse", "HEAD"]);
    let repository = uuid::Uuid::new_v4().to_string();
    let mut definition: Value =
        serde_json::from_slice(&std::fs::read(root.join("project.json")).unwrap()).unwrap();
    definition["repositories"] = json!([{"id":repository,"name":"Kit"}]);
    std::fs::write(root.join("project.json"), definition.to_string()).unwrap();
    let path = root.join("plugins/report/tools/report/tool.json");
    let mut tool: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    tool["entrypoint"] = json!("report.py");
    tool["pack"] = json!({"repositoryId":repository,"commit":revision,"sha256":project_store::hash(script.as_bytes())});
    std::fs::write(path, tool.to_string()).unwrap();
    std::fs::remove_file(root.join("plugins/report/tools/report/run.py")).unwrap();
    for path in [
        "plugins/report/plugin.json",
        "plugins/report/automations/report.json",
    ] {
        let file = root.join(path);
        let mut definition: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        definition["may"] = json!(["read_repositories"]);
        std::fs::write(file, definition.to_string()).unwrap();
    }
    let runtime = runtime(profile.path());
    runtime
        .command(
            ProjectFileCommand::SaveProject {
                definition: serde_json::from_slice(
                    &std::fs::read(root.join("project.json")).unwrap(),
                )
                .unwrap(),
                expected_hash: Some(project_store::hash(
                    &std::fs::read(root.join("project.json")).unwrap(),
                )),
                repository_paths: [(repository, checkout.path().display().to_string())]
                    .into_iter()
                    .collect(),
            },
            true,
        )
        .await
        .unwrap();
    let id = approved_run(&runtime, &automation, "pack").await;
    runtime.tick().await.unwrap();
    let run = completed(&runtime, &project, &id).await;
    assert_eq!(run.status, "succeeded", "{:?}", run.error);
    assert_eq!(
        std::fs::read_to_string(Path::new(&run.directory).join("output/report.md")).unwrap(),
        checkout
            .path()
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    );
    assert!(!root.join("plugins/report/tools/report/report.py").exists());
    std::fs::write(checkout.path().join("report.py"), "print('changed')").unwrap();
    let result = runtime
        .command(
            ProjectFileCommand::RunAutomation {
                id: automation,
                request_id: "changed-pack".into(),
            },
            true,
        )
        .await
        .unwrap();
    let refused = completed(&runtime, &project, result["id"].as_str().unwrap()).await;
    assert_eq!(refused.status, "failed");
    assert!(refused.error.as_deref().unwrap().contains("clean checkout"));
}

fn clone_origin_kit() -> (tempfile::TempDir, String) {
    let source =
        std::env::var("INFERAY_ORIGIN_KIT_REPOSITORY").expect("Set INFERAY_ORIGIN_KIT_REPOSITORY");
    let checkout = tempfile::tempdir().unwrap();
    let clone = std::process::Command::new("git")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "clone",
            "--local",
            "--no-hardlinks",
            "--quiet",
            "--",
        ])
        .arg(&source)
        .arg(checkout.path())
        .output()
        .unwrap();
    assert!(
        clone.status.success(),
        "{}",
        String::from_utf8_lossy(&clone.stderr)
    );
    let revision = std::process::Command::new("git")
        .arg("-C")
        .arg(checkout.path())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(revision.status.success());
    let revision = String::from_utf8(revision.stdout)
        .unwrap()
        .trim()
        .to_owned();
    (checkout, revision)
}

#[tokio::test]
#[ignore = "Requires INFERAY_ORIGIN_KIT_REPOSITORY pointing to a local Origin checkout"]
async fn real_origin_copy_gate_runs_as_a_repository_tool() {
    let (checkout, revision) = clone_origin_kit();
    let entrypoint = "Plugins/design-blender/content/scripts/copy_check.py";
    let bytes = std::fs::read(checkout.path().join(entrypoint)).unwrap();
    eprintln!(
        "Origin copy gate: commit {revision}, SHA-256 {}",
        project_store::hash(&bytes)
    );
    for (key, text, passes) in [
        (
            "pass",
            "The Blender scene contains 3 objects. Each mesh uses the same blue material.",
            true,
        ),
        (
            "fail",
            "Unlock game-changing innovation and revolutionize your workflow!",
            false,
        ),
    ] {
        let profile = tempfile::tempdir().unwrap();
        let (project, automation) = definition_files(profile.path(), "unused");
        let root = profile.path().join("projects").join(&project);
        let repository = uuid::Uuid::new_v4().to_string();
        let path = root.join("project.json");
        let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        definition["repositories"] = json!([{"id":repository,"name":"Origin kit"}]);
        std::fs::write(&path, definition.to_string()).unwrap();
        let path = root.join("plugins/report/tools/report/tool.json");
        let mut tool: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        tool["name"] = json!("Caption quality gate");
        tool["interface"] = json!("cli");
        tool["entrypoint"] = json!(entrypoint);
        tool["requires"] = json!(["python3"]);
        tool["args"] = json!([
            "-B",
            "{entrypoint}",
            "--text",
            "{input.text}",
            "--platform",
            "instagram",
            "--cta-allowed",
            "no",
            "--json"
        ]);
        tool["pack"] = json!({"repositoryId":repository,"commit":revision,"sha256":project_store::hash(&bytes)});
        std::fs::write(path, tool.to_string()).unwrap();
        std::fs::remove_file(root.join("plugins/report/tools/report/run.py")).unwrap();
        let path = root.join("plugins/report/automations/report.json");
        let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        definition["execution"]["input"] = json!({"text":text});
        std::fs::write(path, definition.to_string()).unwrap();
        let runtime = runtime(profile.path());
        runtime
            .command(
                ProjectFileCommand::SaveProject {
                    definition: serde_json::from_slice(
                        &std::fs::read(root.join("project.json")).unwrap(),
                    )
                    .unwrap(),
                    expected_hash: Some(project_store::hash(
                        &std::fs::read(root.join("project.json")).unwrap(),
                    )),
                    repository_paths: [(repository, checkout.path().display().to_string())]
                        .into_iter()
                        .collect(),
                },
                true,
            )
            .await
            .unwrap();
        let id = approved_run(&runtime, &automation, key).await;
        runtime.tick().await.unwrap();
        let run = completed(&runtime, &project, &id).await;
        let stdout =
            std::fs::read_to_string(Path::new(&run.directory).join("logs/stdout.txt")).unwrap();
        assert_eq!(
            run.status,
            if passes { "succeeded" } else { "failed" },
            "{:?}\n{stdout}",
            run.error
        );
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["ok"], passes);
        if passes {
            assert_eq!(run.result.unwrap()["exitCode"], 0);
        } else {
            assert!(
                report["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|finding| finding["level"] == "fail")
            );
            assert!(run.result.is_none());
        }
        assert!(
            !root
                .join("plugins/report/tools/report/copy_check.py")
                .exists()
        );
    }
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(checkout.path())
        .args([
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored=matching",
        ])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert!(
        status.stdout.is_empty(),
        "The quality gate changed its source checkout"
    );
}

#[tokio::test]
async fn cli_outputs_are_indexed_and_output_links_fail_the_run() {
    for symlink in [false, true] {
        let profile = tempfile::tempdir().unwrap();
        let script = if symlink {
            "import sys\nfrom pathlib import Path\np=Path(sys.argv[1]);p.mkdir();(p/'escape').symlink_to('/etc/hosts')\n"
        } else {
            "import sys\nfrom pathlib import Path\nassert sys.argv[2]=='{output}'\np=Path(sys.argv[1]);p.mkdir();(p/'report.md').write_text('actual output')\nprint('render complete')\n"
        };
        let (project, automation) = definition_files(profile.path(), script);
        let root = profile.path().join("projects").join(&project);
        let path = root.join("plugins/report/tools/report/tool.json");
        let mut tool: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        tool["interface"] = json!("cli");
        tool["args"] = json!(["{entrypoint}", "{output}/images", "{input.text}"]);
        std::fs::write(path, tool.to_string()).unwrap();
        let path = root.join("plugins/report/automations/report.json");
        let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        definition["execution"]["input"] = json!({"text":"{output}"});
        std::fs::write(path, definition.to_string()).unwrap();
        let runtime = runtime(profile.path());
        let id = approved_run(&runtime, &automation, "cli-output").await;
        runtime.tick().await.unwrap();
        let run = completed(&runtime, &project, &id).await;
        let catalog = runtime.catalog(Some(project), None).await.unwrap();
        let artifacts: Vec<_> = catalog
            .history
            .artifacts
            .iter()
            .filter(|artifact| artifact.run_id == id)
            .collect();
        if symlink {
            assert_eq!(run.status, "failed");
            assert!(run.error.unwrap().contains("regular files"));
            assert!(artifacts.is_empty());
        } else {
            assert_eq!(run.status, "succeeded", "{:?}", run.error);
            assert_eq!(artifacts.len(), 1);
            assert_eq!(artifacts[0].name, "images/report.md");
            assert_eq!(
                std::fs::read_to_string(Path::new(&run.directory).join("output/images/report.md"))
                    .unwrap(),
                "actual output"
            );
        }
    }
}

#[tokio::test]
#[ignore = "Requires INFERAY_ORIGIN_KIT_REPOSITORY and Blender 5 on PATH"]
async fn real_origin_blender_render_retains_image_artifacts() {
    let (checkout, revision) = clone_origin_kit();
    let entrypoint = "Plugins/design-blender/content/scripts/crate_families/run.py";
    let bytes = std::fs::read(checkout.path().join(entrypoint)).unwrap();
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(profile.path(), "unused");
    let root = profile.path().join("projects").join(&project);
    for path in [
        "plugins/report/plugin.json",
        "plugins/report/automations/report.json",
    ] {
        let path = root.join(path);
        let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        definition["may"] = json!(["gpu"]);
        std::fs::write(path, definition.to_string()).unwrap();
    }
    let repository = uuid::Uuid::new_v4().to_string();
    let path = root.join("project.json");
    let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    definition["repositories"] = json!([{"id":repository,"name":"Origin kit"}]);
    std::fs::write(&path, definition.to_string()).unwrap();
    let path = root.join("plugins/report/tools/report/tool.json");
    let mut tool: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    tool["program"] = json!("blender");
    tool["interface"] = json!("cli");
    tool["entrypoint"] = json!(entrypoint);
    tool["requires"] = json!(["blender>=5.0"]);
    tool["timeoutSeconds"] = json!(180);
    tool["args"] = json!([
        "--factory-startup",
        "--background",
        "-noaudio",
        "--python-exit-code",
        "1",
        "--python",
        "{entrypoint}",
        "--",
        "--family",
        "pillar-stack",
        "--seed",
        "3",
        "--out",
        "{output}/proof",
        "--scale",
        "0.1",
        "--samples",
        "2"
    ]);
    tool["pack"] =
        json!({"repositoryId":repository,"commit":revision,"sha256":project_store::hash(&bytes)});
    std::fs::write(path, tool.to_string()).unwrap();
    std::fs::remove_file(root.join("plugins/report/tools/report/run.py")).unwrap();
    let runtime = runtime(profile.path());
    runtime
        .command(
            ProjectFileCommand::SaveProject {
                definition: serde_json::from_slice(
                    &std::fs::read(root.join("project.json")).unwrap(),
                )
                .unwrap(),
                expected_hash: Some(project_store::hash(
                    &std::fs::read(root.join("project.json")).unwrap(),
                )),
                repository_paths: [(repository, checkout.path().display().to_string())]
                    .into_iter()
                    .collect(),
            },
            true,
        )
        .await
        .unwrap();
    let id = approved_run(&runtime, &automation, "real-render").await;
    runtime.tick().await.unwrap();
    let run = tokio::time::timeout(Duration::from_secs(200), async {
        loop {
            let catalog = runtime.catalog(Some(project.clone()), None).await.unwrap();
            let run = catalog
                .history
                .runs
                .into_iter()
                .find(|run| run.id == id)
                .unwrap();
            if !["queued", "running"].contains(&run.status.as_str()) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
    for name in ["stdout.txt", "stderr.txt"] {
        let log = std::fs::read_to_string(Path::new(&run.directory).join("logs").join(name))
            .unwrap_or_default();
        eprintln!(
            "{name}: {}",
            log.chars()
                .rev()
                .take(6000)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        );
    }
    assert_eq!(run.status, "succeeded", "{:?}", run.error);
    let catalog = runtime.catalog(Some(project), None).await.unwrap();
    let artifacts: Vec<_> = catalog
        .history
        .artifacts
        .iter()
        .filter(|artifact| artifact.run_id == id)
        .collect();
    assert_eq!(artifacts.len(), 2);
    for name in ["proof_raw.png", "proof_raw_z.png"] {
        assert!(artifacts.iter().any(|artifact| artifact.name == name));
        let bytes = std::fs::read(Path::new(&run.directory).join("output").join(name)).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 108);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 144);
        if let Some(directory) = std::env::var_os("INFERAY_PROOF_OUTPUT_DIR") {
            let directory = Path::new(&directory);
            std::fs::create_dir_all(directory).unwrap();
            std::fs::write(directory.join(name), &bytes).unwrap();
        }
    }
    runtime
        .command(
            ProjectFileCommand::ReviewAutomation { id: automation },
            true,
        )
        .await
        .unwrap();
    eprintln!("Origin render verified at {revision}; two 108x144 PNG artifacts");
}

#[tokio::test]
#[ignore = "Runs real Codex and Blender with a disposable scheduled Origin studio project"]
async fn real_scheduled_studio_uses_library_skill_and_required_tools() {
    let (checkout, revision) = clone_origin_kit();
    assert_eq!(
        revision, "271fb05956913c730a5f496378406677e03f422f",
        "Use the fixture's pinned kit revision in the supplied checkout"
    );
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/tests/fixtures/plugins/origin-studio");
    let profile = tempfile::tempdir().unwrap();
    let project = "4b3ed31d-1e35-55af-94af-2968a11bc10b";
    let automation = "f5b40ea3-3aea-5319-b295-dca7f110827b";
    let root = profile.path().join("projects").join(project);
    for entry in walkdir::WalkDir::new(&source) {
        let entry = entry.unwrap();
        let target = root.join(entry.path().strip_prefix(&source).unwrap());
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(target).unwrap();
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
    let runtime = runtime(profile.path());
    let _chat = chats(&runtime, profile.path());
    runtime
        .command(
            ProjectFileCommand::SaveProject {
                definition: serde_json::from_slice(
                    &std::fs::read(root.join("project.json")).unwrap(),
                )
                .unwrap(),
                expected_hash: Some(project_store::hash(
                    &std::fs::read(root.join("project.json")).unwrap(),
                )),
                repository_paths: [(
                    "ceb98bdc-9cb0-5d60-b4e5-b17026f15a20".into(),
                    checkout.path().display().to_string(),
                )]
                .into_iter()
                .collect(),
            },
            true,
        )
        .await
        .unwrap();
    let review = runtime
        .command(
            ProjectFileCommand::ReviewAutomation {
                id: automation.into(),
            },
            true,
        )
        .await
        .unwrap();
    runtime
        .command(
            ProjectFileCommand::ApproveAutomation {
                id: automation.into(),
                expected_inputs_hash: review["inputsHash"].as_str().unwrap().into(),
                enable: true,
            },
            true,
        )
        .await
        .unwrap();
    runtime
        .store()
        .unwrap()
        .db
        .execute(
            "UPDATE automation_state SET next_due_at=? WHERE automation_id=?",
            rusqlite::params![now() - 1000, automation],
        )
        .unwrap();
    runtime.tick().await.unwrap();
    let run = tokio::time::timeout(Duration::from_secs(270), async {
        loop {
            let catalog = runtime.catalog(Some(project.into()), None).await.unwrap();
            if let Some(run) = catalog.history.runs.into_iter().find(|run| {
                run.automation_id == automation
                    && !["queued", "running"].contains(&run.status.as_str())
            }) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .unwrap();
    let log = std::fs::read_to_string(Path::new(&run.directory).join("logs/agent.jsonl"))
        .unwrap_or_default();
    assert_eq!(
        run.status,
        "succeeded",
        "{:?}\n{}",
        run.error,
        log.chars()
            .rev()
            .take(10000)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>()
    );
    assert!(
        run.snapshot["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skill| skill["name"] == "Procedural studio")
    );
    assert!(run.conversation_available);
    let catalog = runtime.catalog(Some(project.into()), None).await.unwrap();
    assert_eq!(
        catalog.history.runs.len(),
        1,
        "One due occurrence should create one run"
    );
    let artifacts: Vec<_> = catalog
        .history
        .artifacts
        .iter()
        .filter(|artifact| artifact.run_id == run.id)
        .collect();
    assert!(
        artifacts
            .iter()
            .any(|artifact| artifact.name.ends_with("render_raw.png"))
    );
    assert!(
        artifacts
            .iter()
            .any(|artifact| artifact.name.ends_with("render_raw_z.png"))
    );
    assert!(
        artifacts
            .iter()
            .any(|artifact| artifact.name == "response.md")
    );
    runtime
        .command(
            ProjectFileCommand::ReviewAutomation {
                id: automation.into(),
            },
            true,
        )
        .await
        .unwrap();
    eprintln!(
        "Scheduled studio run: {}\n{}",
        run.id,
        std::fs::read_to_string(Path::new(&run.directory).join("output/response.md")).unwrap()
    );
}

#[tokio::test]
async fn history_projects_latest_reported_usage_without_guessing_missing_counts() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    let id = approved_run(&runtime, &automation, "usage-history").await;
    assert!(runtime.run_for_chat(&id).unwrap().usage.is_none());
    {
        let store = runtime.store().unwrap();
        store
            .db
            .execute(
                "UPDATE runs SET status='failed',error='fixture interruption' WHERE id=?",
                [&id],
            )
            .unwrap();
        for input in [10, 30] {
            event(&store.db, &id, "provider_usage", &json!({"provider":"codex","usage":{"total":{"inputTokens":input,"outputTokens":4,"cachedInputTokens":2}}})).unwrap();
        }
    }
    let history = runtime.catalog(Some(project), None).await.unwrap().history;
    let run = history.runs.iter().find(|run| run.id == id).unwrap();
    assert_eq!(run.status, "failed");
    let usage = run.usage.as_ref().unwrap();
    assert_eq!(usage.input_tokens, Some(30));
    assert_eq!(usage.output_tokens, Some(4));
    assert_eq!(usage.reported_cost_usd, None);
    assert_eq!(
        runtime.run_for_chat(&id).unwrap().usage.as_ref(),
        Some(usage)
    );
}

#[tokio::test]
#[ignore = "launches a real provider and consumes account usage"]
async fn real_codex_usage_is_durable_before_cancellation() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(profile.path(), "print('{}')");
    let root = profile.path().join("projects").join(&project);
    let path = root.join("plugins/report/automations/report.json");
    let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    definition["execution"] = json!({"kind":"agent","provider":"codex","instructions":"This is a disposable cancellation test. Execute exactly one shell command: sleep 30. Wait for it to finish before replying done. Do not substitute a shorter wait or perform any other task.","tools":[],"skills":[],"resources":[],"repositories":[],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":90});
    std::fs::write(path, definition.to_string()).unwrap();
    let runtime = runtime(profile.path());
    let _chat = chats(&runtime, profile.path());
    let id = approved_run(&runtime, &automation, "live-usage").await;
    runtime.tick().await.unwrap();
    let observed = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let run = runtime.run_for_chat(&id).unwrap();
            if run.usage.is_some() || !["queued", "running"].contains(&run.status.as_str()) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    runtime
        .command(ProjectFileCommand::StopRun { id: id.clone() }, true)
        .await
        .unwrap();
    let done = completed(&runtime, &project, &id).await;
    let observed = observed.expect("Provider did not report usage before timeout");
    assert_eq!(
        observed.status, "running",
        "Usage arrived only after the run finished"
    );
    let usage = observed.usage.expect("No live usage");
    assert!(usage.input_tokens.is_some_and(|count| count > 0));
    assert_eq!(done.status, "cancelled");
    assert!(
        done.usage
            .as_ref()
            .and_then(|usage| usage.input_tokens)
            .is_some_and(|count| count >= usage.input_tokens.unwrap())
    );
    let db = rusqlite::Connection::open(profile.path().join("projects.sqlite3")).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM run_events WHERE run_id=? AND kind='provider_usage'",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        count > 0,
        "Usage must be committed, not just held in memory"
    );
}

#[tokio::test]
async fn history_keeps_active_work_visible_without_changing_past_pagination() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    let id = approved_run(&runtime, &automation, "active-history").await;
    let store = runtime.store().unwrap();
    store
        .db
        .execute(
            "UPDATE runs SET status='running',requested_at=1 WHERE id=?",
            [&id],
        )
        .unwrap();
    for index in 0..53 {
        store.db.execute(
            "INSERT INTO runs (id,project_id,automation_id,name,status,requested_at,snapshot,request_key,input_hash) SELECT ?1,project_id,automation_id,name,?2,?3,snapshot,?1,input_hash FROM runs WHERE id=?4",
            params![format!("history-{index:03}"), if index == 52 { "queued" } else { "succeeded" }, 100 + index, id],
        ).unwrap();
    }
    let latest = crate::project_runs::history(&store.db, profile.path(), &project, None).unwrap();
    assert_eq!(latest.runs.len(), 52);
    assert!(latest.runs.iter().any(|run| run.id == id));
    assert!(latest.runs.iter().any(|run| run.status == "queued"));
    assert!(latest.has_more_runs);
    assert_eq!(latest.next_run_cursor.as_deref(), Some("102:history-002"));
    let older = crate::project_runs::history(
        &store.db,
        profile.path(),
        &project,
        latest.next_run_cursor.as_deref(),
    )
    .unwrap();
    assert_eq!(
        older
            .runs
            .iter()
            .map(|run| run.id.as_str())
            .collect::<Vec<_>>(),
        vec!["history-001", "history-000"]
    );
    assert!(!older.has_more_runs);
    assert!(older.next_run_cursor.is_none());
}

#[tokio::test]
async fn mcp_library_tools_use_approved_processes_and_retain_protocol_failures() {
    let script = include_str!("../../../../scripts/tests/fixtures/plugins/stdio-mcp/server.py");
    for mode in [
        "success",
        "missing",
        "error",
        "slow",
        "overflow",
        "invalid-schema",
        "collision",
    ] {
        let profile = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("unapproved.txt");
        let (project, automation) = definition_files(profile.path(), script);
        let root = profile.path().join("projects").join(&project);
        let path = root.join("plugins/report/tools/report/tool.json");
        let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        definition["interface"] = json!({"mcp":{"tool":"report"}});
        definition["args"] = json!([mode]);
        definition["timeoutSeconds"] = json!(if mode == "slow" { 1 } else { 5 });
        std::fs::write(&path, definition.to_string()).unwrap();
        let path = root.join("plugins/report/automations/report.json");
        let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        definition["execution"]["input"] = json!({"text":"Reviewed report", "outside":target});
        std::fs::write(path, definition.to_string()).unwrap();
        let runtime = runtime(profile.path());
        let id = approved_run(&runtime, &automation, mode).await;
        runtime.tick().await.unwrap();
        let run = completed(&runtime, &project, &id).await;
        let logs = Path::new(&run.directory).join("logs");
        let output = Path::new(&run.directory).join("output");
        let stdout = std::fs::read(logs.join("stdout.txt")).unwrap();
        assert!(stdout.len() <= 1_048_577);
        assert!(
            !target.exists(),
            "MCP servers must use the native permission boundary"
        );
        if mode == "success" {
            assert_eq!(run.status, "succeeded", "{:?}", run.error);
            let result = run.result.unwrap();
            assert_eq!(
                result["response"]["structuredContent"]["title"],
                "Reviewed report"
            );
            assert!(
                result["artifacts"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("report.md"))
            );
            assert!(output.join("mcp-response.json").is_file());
        } else {
            assert_eq!(run.status, "failed");
            let expected = match mode {
                "missing" => "did not provide the declared tool",
                "error" => "MCP tool reported failure",
                "slow" => "MCP tool timed out",
                "invalid-schema" => "inputSchema must describe an object",
                "collision" => "File exists",
                _ => "MCP stdout exceeded",
            };
            assert!(
                run.error.as_deref().unwrap().contains(expected),
                "{mode}: {:?}",
                run.error
            );
            if matches!(mode, "missing" | "overflow" | "invalid-schema") {
                assert!(!output.join("called.txt").exists());
            }
            if mode == "error" {
                assert!(String::from_utf8_lossy(&stdout).contains("Fix the missing title"));
                assert!(
                    std::fs::read_to_string(logs.join("stderr.txt"))
                        .unwrap()
                        .contains("quality check failed")
                );
            }
        }
        if mode == "collision" {
            assert_eq!(
                std::fs::read_to_string(output.join("mcp-response.json")).unwrap(),
                "server-owned output"
            );
        }
        let process: Value =
            serde_json::from_slice(&std::fs::read(logs.join("process.json")).unwrap()).unwrap();
        let pid = process["pid"].as_u64().unwrap().to_string();
        assert!(
            !std::process::Command::new("/bin/kill")
                .args(["-0", pid.as_str()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success(),
            "MCP server must be stopped after every outcome"
        );
    }
}

#[tokio::test]
async fn mcp_agent_grant_records_outputs_and_revokes_after_library_edit() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(
        profile.path(),
        include_str!("../../../../scripts/tests/fixtures/plugins/stdio-mcp/server.py"),
    );
    let root = profile
        .path()
        .join("projects")
        .join(&project)
        .canonicalize()
        .unwrap();
    let read = |path: &str| -> Value {
        serde_json::from_slice(&std::fs::read(root.join(path)).unwrap()).unwrap()
    };
    let plugin = read("plugins/report/plugin.json")["id"].clone();
    let mut tool = read("plugins/report/tools/report/tool.json");
    tool["interface"] = json!({"mcp":{"tool":"report"}});
    std::fs::write(
        root.join("plugins/report/tools/report/tool.json"),
        tool.to_string(),
    )
    .unwrap();
    let mut definition = read("plugins/report/automations/report.json");
    definition["execution"] = json!({"kind":"agent","provider":"codex","instructions":"Use the report tool","tools":[{"pluginId":plugin,"toolId":tool["id"],"required":true}],"skills":[],"resources":[],"repositories":[],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":30});
    std::fs::write(
        root.join("plugins/report/automations/report.json"),
        definition.to_string(),
    )
    .unwrap();
    let runtime = runtime(profile.path());
    let run = approved_run(&runtime, &automation, "mcp-grant").await;
    let snapshot = {
        let mut store = runtime.store().unwrap();
        store.claim_next(&[]).unwrap().unwrap().2
    };
    let scope = crate::project_tools::ToolScope::new(
        runtime.clone(),
        &run,
        root.clone(),
        root.join("runs").join(&run),
        snapshot.clone(),
        Arc::new(ExecutionInputs::deserialize(&snapshot).unwrap()),
    );
    assert!(scope.verify_required().is_err());
    let request = json!({"action":"call","pluginId":plugin,"toolId":tool["id"],"input":{"text":"Agent MCP report"}});
    let result = scope.call(request.clone()).await.unwrap();
    assert_eq!(
        result["response"]["structuredContent"]["title"],
        "Agent MCP report"
    );
    scope.verify_required().unwrap();
    let artifacts = scope.artifacts().unwrap();
    let report = artifacts
        .iter()
        .find(|path| path.ends_with("report.md"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("runs").join(&run).join("output").join(report)).unwrap(),
        "Agent MCP report"
    );
    std::fs::write(root.join("plugins/report/tools/report/run.py"), "changed").unwrap();
    assert!(
        scope.call(request).await.is_err(),
        "An edited MCP implementation must require fresh review"
    );
    scope.close().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "uses a temporary test-only Keychain entry and the native tool sandbox"]
async fn credential_relay_tool_scope_has_no_raw_key_and_requires_network() {
    use inferay_core::connections::ConnectionCommand;
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(
        profile.path(),
        r#"import os,json,urllib.request,urllib.error
from pathlib import Path
url=os.environ['INFERAY_CONNECTIONS_URL']
try:
 urllib.request.urlopen(url+'/UNKNOWN?path=hash',timeout=5)
 raise AssertionError('ungranted connection was accepted')
except urllib.error.HTTPError as error:
 assert error.code == 404, error.code
Path(os.environ['INFERAY_RUN_OUTPUT'],'relay.json').write_text(json.dumps({'url':url,'environment':dict(os.environ)}))
print(json.dumps({'artifacts':['relay.json']}))
"#,
    );
    let runtime = runtime(profile.path());
    let secret = format!("temporary-relay-key-{}", uuid::Uuid::new_v4());
    let saved = runtime
        .connections
        .apply(ConnectionCommand::Save {
            project_id: project.clone(),
            id: None,
            expected_revision: None,
            name: "Tool relay fixture".into(),
            secret: secret.clone(),
        })
        .unwrap()
        .unwrap();
    struct Cleanup(
        Arc<crate::connections::Store>,
        inferay_core::connections::ConnectionInfo,
    );
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.apply(ConnectionCommand::Delete {
                project_id: self.1.project_id.clone(),
                id: self.1.id.clone(),
                expected_revision: self.1.revision.clone(),
            });
        }
    }
    let _cleanup = Cleanup(runtime.connections.clone(), saved.clone());
    let root = profile.path().join("projects").join(&project);
    let tool_file = root.join("plugins/report/tools/report/tool.json");
    let mut tool: Value = serde_json::from_slice(&std::fs::read(&tool_file).unwrap()).unwrap();
    tool["connections"] = json!({"SERVICE":{"id":saved.id,"baseUrl":"https://api.example.test/v1/","header":"Authorization","prefix":"Bearer "}});
    std::fs::write(&tool_file, tool.to_string()).unwrap();
    runtime.catalog(Some(project.clone()), None).await.unwrap();
    let denied = approved_run(&runtime, &automation, "no-network").await;
    runtime.tick().await.unwrap();
    let denied = completed(&runtime, &project, &denied).await;
    assert_eq!(denied.status, "failed");
    assert!(denied.error.unwrap().contains("network permission"));
    assert!(
        !Path::new(&denied.directory)
            .join("output/relay.json")
            .exists()
    );
    for path in [
        "plugins/report/plugin.json",
        "plugins/report/automations/report.json",
    ] {
        let file = root.join(path);
        let mut body: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        body["may"] = json!(["network"]);
        std::fs::write(file, body.to_string()).unwrap();
    }
    runtime.catalog(Some(project.clone()), None).await.unwrap();
    let id = approved_run(&runtime, &automation, "with-network").await;
    runtime.tick().await.unwrap();
    let done = completed(&runtime, &project, &id).await;
    assert_eq!(done.status, "succeeded", "{:?}", done.error);
    let output: Value = serde_json::from_slice(
        &std::fs::read(Path::new(&done.directory).join("output/relay.json")).unwrap(),
    )
    .unwrap();
    let expired = format!("{}/UNKNOWN?path=hash", output["url"].as_str().unwrap());
    assert!(reqwest::Client::new().get(expired).send().await.is_err());
    fn check_files(path: &Path, secret: &str) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                check_files(&entry.path(), secret);
            } else if entry.file_type().unwrap().is_file() {
                let bytes = std::fs::read(entry.path()).unwrap();
                assert!(
                    !bytes
                        .windows(secret.len())
                        .any(|window| window == secret.as_bytes()),
                    "credential leaked into {}",
                    entry.path().display()
                );
            }
        }
    }
    check_files(Path::new(&done.directory), &secret);
}

#[tokio::test]
async fn finishing_a_run_preserves_its_open_chat() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    for (key, result) in [
        ("success", Ok(json!({"message":"Done"}))),
        ("failure", Err("Failed".into())),
    ] {
        let id = approved_run(&runtime, &automation, key).await;
        runtime
            .store()
            .unwrap()
            .db
            .execute("UPDATE runs SET status='running' WHERE id=?", [&id])
            .unwrap();
        runtime.attach_run_chat(&id, "existing-chat").unwrap();
        runtime.finish(&id, &project, result).unwrap();
        let run = runtime.run_for_chat(&id).unwrap();
        assert_eq!(run.result.unwrap()["chatPaneId"], "existing-chat");
    }
}

#[tokio::test]
async fn effect_artifacts_are_durable_deduplicated_and_conflict_safe() {
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(profile.path(), "print('{}')");
    let runtime = runtime(profile.path());
    let mut first = String::new();
    for (key, text, expected_status) in [
        ("original", "Hello", "succeeded"),
        ("retry", "Hello", "succeeded"),
        ("conflict", "Changed", "failed"),
    ] {
        let id = approved_run(&runtime, &automation, key).await;
        if first.is_empty() {
            first.clone_from(&id);
        }
        runtime
            .store()
            .unwrap()
            .db
            .execute("UPDATE runs SET status='running' WHERE id=?", [&id])
            .unwrap();
        let output = profile
            .path()
            .join("projects")
            .join(&project)
            .join("runs")
            .join(&id)
            .join("output");
        std::fs::create_dir_all(&output).unwrap();
        let intent = json!({"schema":"inferay.effect/1","key":"daily-message","kind":"fixture.send","target":"test-account","payload":{"text":text},"notBefore":null});
        std::fs::write(output.join("intent.json"), intent.to_string()).unwrap();
        let artifacts = if key == "conflict" {
            let mut first_intent = intent.clone();
            first_intent["key"] = json!("must-roll-back");
            std::fs::write(output.join("first.json"), first_intent.to_string()).unwrap();
            json!(["first.json", "intent.json"])
        } else {
            json!(["intent.json"])
        };
        runtime
            .finish(&id, &project, Ok(json!({"artifacts":artifacts})))
            .unwrap();
        assert_eq!(runtime.run_for_chat(&id).unwrap().status, expected_status);
        let history = runtime.store().unwrap().history(&project, None).unwrap();
        assert_eq!(history.effects.len(), 1);
        assert_eq!(history.effects[0].run_id, first);
        assert_eq!(history.effects[0].intent.payload["text"], "Hello");
        if expected_status == "failed" {
            assert!(
                !history
                    .artifacts
                    .iter()
                    .any(|artifact| artifact.run_id == id)
            );
        }
    }
    let effect = runtime
        .store()
        .unwrap()
        .history(&project, None)
        .unwrap()
        .effects
        .remove(0);
    let mut review = inferay_core::projects::EffectReviewRequest {
        id: effect.id,
        intent_hash: "stale".into(),
    };
    assert!(crate::project_effects::dismiss(&runtime.store().unwrap().db, &review).is_err());
    review.intent_hash = effect.intent_hash;
    let dismissed = crate::project_effects::dismiss(&runtime.store().unwrap().db, &review).unwrap();
    assert_eq!(
        crate::project_effects::dismiss(&runtime.store().unwrap().db, &review).unwrap(),
        dismissed
    );
    drop(runtime);
    let reopened = self::runtime(profile.path());
    let history = reopened
        .store
        .lock()
        .unwrap()
        .history(&project, None)
        .unwrap();
    assert_eq!(history.effects.len(), 1);
    assert_eq!(history.effects[0].artifact, "intent.json");
    assert_eq!(history.effects[0].dismissed_at, Some(dismissed));
}

#[tokio::test]
async fn shared_tool_runner_uses_explicit_authority_without_an_automation_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = runtime(temp.path());
    let root = temp.path().join("callable");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let script = "import json,os,pathlib\npathlib.Path(os.environ['INFERAY_RUN_OUTPUT'],'ran.txt').write_text('ran')\nprint(json.dumps({'artifacts':['ran.txt']}))\n";
    std::fs::write(root.join("handler.py"), script).unwrap();
    let make_tool = || LocalTool {
        interface: ToolInterface::JsonStdin,
        program: "python3".into(),
        entrypoint: ProjectPath::Project {
            path: "handler.py".into(),
        },
        arguments: vec![ToolArgument::Literal(
            root.join("handler.py").to_string_lossy().into(),
        )],
        working_directory: ProjectPath::Project { path: ".".into() },
        timeout_seconds: 5,
        input_schema: json!({"type":"object"}),
        output_schema: json!({"type":"object"}),
    };
    let snapshot = json!({"projectId":"fixture","repositoryPaths":{}});
    let permissions = std::collections::BTreeSet::new();
    let digest = project_store::hash(script.as_bytes());
    let cancelled_dir = root.join("cancelled");
    let error = tool::execute(
        &runtime,
        tool::Invocation {
            id: "cancelled",
            root: &root,
            dir: &cancelled_dir,
            call: None,
            connection_tool: None,
            tool: make_tool(),
            input: json!({}),
            snapshot: &snapshot,
            entrypoint_hash: &digest,
            permissions: &permissions,
            cancelled: &|| true,
        },
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("Cancelled before tool launch"),
        "{error}"
    );
    assert!(!cancelled_dir.exists());
    assert!(!cancelled_dir.join("output/ran.txt").exists());
    let invalid_dir = root.join("invalid-input");
    let mut invalid_tool = make_tool();
    invalid_tool.input_schema =
        json!({"type":"object","required":["count"],"properties":{"count":{"type":"integer"}}});
    assert!(
        tool::execute(
            &runtime,
            tool::Invocation {
                id: "invalid",
                root: &root,
                dir: &invalid_dir,
                call: None,
                connection_tool: None,
                tool: invalid_tool,
                input: json!({"count":"wrong"}),
                snapshot: &snapshot,
                entrypoint_hash: &digest,
                permissions: &permissions,
                cancelled: &|| false,
            }
        )
        .await
        .is_err()
    );
    assert!(!invalid_dir.exists());
    let dir = root.join("allowed");
    let result = tool::execute(
        &runtime,
        tool::Invocation {
            id: "allowed",
            root: &root,
            dir: &dir,
            call: None,
            connection_tool: None,
            tool: make_tool(),
            input: json!({}),
            snapshot: &snapshot,
            entrypoint_hash: &digest,
            permissions: &permissions,
            cancelled: &|| false,
        },
    )
    .await
    .unwrap();
    assert_eq!(result["artifacts"], json!(["ran.txt"]));
    assert_eq!(
        std::fs::read_to_string(dir.join("output/ran.txt")).unwrap(),
        "ran"
    );
}

#[tokio::test]
async fn effect_handlers_cannot_enter_ordinary_automation_execution() {
    let root = tempfile::tempdir().unwrap();
    let (project, automation) =
        definition_files(root.path(), "raise Exception('must never launch')");
    let tool_path = root
        .path()
        .join("projects")
        .join(&project)
        .join("plugins/report/tools/report/tool.json");
    let mut tool: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&tool_path).unwrap()).unwrap();
    tool["effectHandler"] = json!({"kinds":["example.deliver"],"retrySafety":"never"});
    std::fs::write(&tool_path, tool.to_string()).unwrap();
    let runtime = runtime(root.path());
    let error = runtime
        .command(
            ProjectFileCommand::ReviewAutomation {
                id: automation.clone(),
            },
            true,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Effect handlers require delivery approval"),
        "{error}"
    );
    let automation_path = root
        .path()
        .join("projects")
        .join(&project)
        .join("plugins/report/automations/report.json");
    let plugin: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            root.path()
                .join("projects")
                .join(&project)
                .join("plugins/report/plugin.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut definition: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&automation_path).unwrap()).unwrap();
    definition["execution"] = json!({"kind":"agent","provider":"codex","model":null,"reasoningLevel":null,"instructions":"Use the library","skills":[],"resources":[],"repositories":[],"tools":[{"pluginId":plugin["id"],"toolId":tool["id"]}],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":60});
    std::fs::write(automation_path, definition.to_string()).unwrap();
    runtime.catalog(Some(project.clone()), None).await.unwrap();
    let error = runtime
        .command(
            ProjectFileCommand::ReviewAutomation { id: automation },
            true,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Effect handlers require delivery approval"),
        "{error}"
    );
    assert!(
        runtime
            .catalog(Some(project), None)
            .await
            .unwrap()
            .history
            .runs
            .is_empty()
    );
}

#[tokio::test]
async fn idle_scheduler_does_not_load_skills_or_take_a_database_write_lock() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path());
    std::fs::write(root.path().join("bundled.json"), b"invalid").unwrap();
    let writer = rusqlite::Connection::open(root.path().join("projects.sqlite3")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    runtime.tick().await.unwrap();
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(runtime.capacity.available_permits(), 4);
    assert_eq!(runtime.background.available_permits(), 2);
}

#[tokio::test]
async fn scheduler_obeys_shared_and_background_capacity() {
    let root = tempfile::tempdir().unwrap();
    let definitions: Vec<_> = (0..3)
        .map(|_| definition_files(root.path(), "import time\ntime.sleep(60)\nprint('{}')"))
        .collect();
    let runtime = runtime(root.path());
    let mut runs = Vec::new();
    for (i, (project, automation)) in definitions.iter().enumerate() {
        runs.push((
            project.clone(),
            approved_run(&runtime, automation, &format!("capacity-{i}")).await,
        ));
    }
    let foreground = runtime
        .capacity
        .clone()
        .acquire_many_owned(3)
        .await
        .unwrap();
    runtime.tick().await.unwrap();
    assert_eq!(runtime.capacity.available_permits(), 0);
    assert_eq!(runtime.background.available_permits(), 1);
    drop(foreground);
    runtime.tick().await.unwrap();
    assert_eq!(runtime.capacity.available_permits(), 2);
    assert_eq!(runtime.background.available_permits(), 0);
    assert_eq!(
        runtime
            .store()
            .unwrap()
            .db
            .query_row(
                "SELECT count(*) FROM runs WHERE status='queued'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    for (_, id) in &runs {
        runtime
            .command(ProjectFileCommand::StopRun { id: id.clone() }, true)
            .await
            .unwrap();
    }
    for (project, id) in runs {
        assert_eq!(completed(&runtime, &project, &id).await.status, "cancelled");
    }
}

#[tokio::test]
async fn scheduler_starts_due_work_after_an_idle_tick() {
    let root = tempfile::tempdir().unwrap();
    let (project, automation) = definition_files(root.path(), "print('{}')");
    let path = root.path().join(format!(
        "projects/{project}/plugins/report/automations/report.json"
    ));
    let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    definition["trigger"] = json!({"kind":"interval","seconds":60});
    std::fs::write(path, serde_json::to_vec(&definition).unwrap()).unwrap();
    let runtime = runtime(root.path());
    let review = runtime
        .command(
            ProjectFileCommand::ReviewAutomation {
                id: automation.clone(),
            },
            true,
        )
        .await
        .unwrap();
    runtime
        .command(
            ProjectFileCommand::ApproveAutomation {
                id: automation.clone(),
                expected_inputs_hash: review["inputsHash"].as_str().unwrap().into(),
                enable: true,
            },
            true,
        )
        .await
        .unwrap();
    runtime.tick().await.unwrap();
    assert_eq!(
        runtime
            .store()
            .unwrap()
            .db
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    runtime
        .store()
        .unwrap()
        .db
        .execute(
            "UPDATE automation_state SET next_due_at=? WHERE automation_id=?",
            params![now() - 1, automation],
        )
        .unwrap();
    runtime.tick().await.unwrap();
    let run: String = runtime
        .store()
        .unwrap()
        .db
        .query_row(
            "SELECT id FROM runs WHERE automation_id=? AND occurrence_at IS NOT NULL",
            [&automation],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        completed(&runtime, &project, &run).await.status,
        "succeeded"
    );
}

#[cfg(unix)]
fn chat_fixture(root: &Path) -> (String, String) {
    use std::os::unix::fs::PermissionsExt;
    let binary = root.join(".local/bin/claude");
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    std::fs::write(&binary, r#"#!/usr/bin/python3
import json, sys, time
from pathlib import Path
args = sys.argv[1:]
assert '--tools' not in args, args
assert 'provider-native filesystem tools and shell access are disabled' not in str(args)
assert '<available-skills>' in str(args), args
assert 'Captured skill instructions' in str(args), args
# Like Claude with --input-format stream-json, the prompt arrives on stdin.
prompt = json.loads(sys.stdin.readline())['message']['content']
with Path('invocations.jsonl').open('a') as f:
    f.write(json.dumps(args + [prompt]) + '\n')
print(json.dumps({'type':'system','subtype':'init','session_id':'automation-session'}), flush=True)
Path('started').write_text('yes')
while Path('block').exists():
    time.sleep(.02)
if Path('fail').exists():
    print(json.dumps({'type':'result','is_error':True,'result':'fixture failure'}), flush=True)
    sys.exit(1)
Path('normal-chat-write').write_text('written')
print(json.dumps({'type':'result','result':'follow-up complete' if '--resume' in args else 'task complete','usage':{'input_tokens':10,'output_tokens':5}}), flush=True)
# Messages written during or after the turn are replayed and answered until stdin closes.
for line in sys.stdin:
    text = json.loads(line)['message']['content']
    with Path('followups.jsonl').open('a') as f:
        f.write(json.dumps(text) + '\n')
    print(json.dumps({'type':'user','isReplay':True,'message':{'role':'user','content':text}}), flush=True)
    print(json.dumps({'type':'result','result':'follow-up complete','usage':{'input_tokens':10,'output_tokens':5}}), flush=True)
"#).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        AgentCommandResolver::new(root, root.join("mcp.json"))
            .resolve_agent_binary(inferay_core::agent_kind::AgentKind::Claude),
        binary
    );
    let (project, automation) = definition_files(root, "print('{}')");
    let path = root.join(format!(
        "projects/{project}/plugins/report/automations/report.json"
    ));
    let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    definition["trigger"] = json!({"kind":"interval","seconds":60});
    definition["execution"] = json!({"kind":"agent","provider":"claude","model":"haiku",
        "instructions":"Complete the task", "skills":[],"resources":[],"repositories":[],
        "workingDirectory":{"base":"project","path":"."},"timeoutSeconds":10});
    std::fs::write(path, definition.to_string()).unwrap();
    (project, automation)
}

#[tokio::test]
#[cfg(unix)]
async fn manual_and_scheduled_agents_are_durable_regular_chats() {
    for scheduled in [false, true] {
        let profile = tempfile::tempdir().unwrap();
        let (project, automation) = chat_fixture(profile.path());
        let runtime = runtime(profile.path());
        let chat = chats(&runtime, profile.path());
        let root = profile.path().join("projects").join(&project);
        std::fs::write(root.join("block"), "").unwrap();
        let id = if scheduled {
            let review = runtime
                .command(
                    ProjectFileCommand::ReviewAutomation {
                        id: automation.clone(),
                    },
                    true,
                )
                .await
                .unwrap();
            runtime
                .command(
                    ProjectFileCommand::ApproveAutomation {
                        id: automation.clone(),
                        expected_inputs_hash: review["inputsHash"].as_str().unwrap().into(),
                        enable: true,
                    },
                    true,
                )
                .await
                .unwrap();
            runtime
                .store()
                .unwrap()
                .db
                .execute(
                    "UPDATE automation_state SET next_due_at=? WHERE automation_id=?",
                    params![now() - 1, automation],
                )
                .unwrap();
            runtime.tick().await.unwrap();
            runtime
                .store()
                .unwrap()
                .db
                .query_row(
                    "SELECT id FROM runs WHERE automation_id=?",
                    [&automation],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
        } else {
            let id = approved_run(&runtime, &automation, "manual-chat").await;
            runtime.tick().await.unwrap();
            id
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while !root.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let live = runtime.run_for_chat(&id).unwrap();
        assert_eq!(live.status, "running");
        assert!(live.conversation_available);
        let pane = live.result.as_ref().unwrap()["chatPaneId"]
            .as_str()
            .unwrap()
            .to_owned();
        let store =
            crate::workspace_store::AgentStateStore::new(profile.path().join("agent-state.json"));
        assert!(store.pane(&pane).unwrap().is_some());
        assert_eq!(
            runtime.capacity.available_permits(),
            3,
            "Chat must consume exactly one shared permit"
        );
        let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
        assert!(
            persistence
                .read_transcript(&pane)
                .await
                .unwrap()
                .iter()
                .any(|message| message.role == "user" && message.content == "Complete the task")
        );
        chat.send_message(crate::chat_runtime::SendMessageInput {
            pane_id: pane.clone(),
            agent_kind: "claude".into(),
            model: Some("haiku".into()),
            text: "A follow-up while running".into(),
            ..Default::default()
        })
        .await;
        std::fs::remove_file(root.join("block")).unwrap();
        let done = completed(&runtime, &project, &id).await;
        assert_eq!(done.status, "succeeded", "{:?}", done.error);
        assert_eq!(done.result.as_ref().unwrap()["chatPaneId"], pane);
        assert_eq!(runtime.capacity.available_permits(), 4);
        assert!(root.join("normal-chat-write").is_file());
        assert_eq!(
            persistence
                .read_session_reference(&pane)
                .await
                .unwrap()
                .session_id,
            "automation-session"
        );
        // Closing the grid pane does not destroy the chat; restore its identity.
        let saved: inferay_core::agent_state::Pane = serde_json::from_slice(
            &std::fs::read(Path::new(&done.directory).join("inputs/chat-pane.json")).unwrap(),
        )
        .unwrap();
        store
            .apply_workspace_action(
                &inferay_core::workspace_action::AgentWorkspaceAction::RemovePane {
                    pane_id: pane.clone(),
                },
                "claude",
            )
            .unwrap();
        store.restore_pane(saved.clone()).unwrap();
        store.restore_pane(saved).unwrap();
        assert_eq!(
            store.read().unwrap().unwrap().selected_pane_id(),
            Some(pane.as_str())
        );
        // A newly constructed chat runtime resumes the persisted provider session.
        drop(chat);
        drop(runtime);
        let reopened = self::runtime(profile.path());
        let chat = chats(&reopened, profile.path());
        chat.send_message(crate::chat_runtime::SendMessageInput {
            pane_id: pane.clone(),
            agent_kind: "claude".into(),
            cwd: root.clone(),
            cwd_provided: true,
            model: Some("haiku".into()),
            text: "Continue with my follow-up".into(),
            ..Default::default()
        })
        .await;
        let transcript = persistence.read_transcript(&pane).await.unwrap();
        assert!(
            transcript
                .iter()
                .any(|message| message.content == "task complete")
        );
        assert!(
            transcript
                .iter()
                .any(|message| message.content == "follow-up complete")
        );
        assert!(
            transcript
                .iter()
                .any(|message| message.content == "Continue with my follow-up")
        );
        // The follow-up sent while running steered the live process instead of
        // waiting for a second one.
        assert!(transcript.iter().any(
            |message| message.role == "user" && message.content == "A follow-up while running"
        ));
        assert_eq!(
            std::fs::read_to_string(root.join("invocations.jsonl"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }
}

#[tokio::test]
#[cfg(unix)]
async fn chat_automation_failure_and_cancellation_keep_the_conversation() {
    for outcome in ["failure", "cancel", "timeout", "chat-stop"] {
        let profile = tempfile::tempdir().unwrap();
        let (project, automation) = chat_fixture(profile.path());
        let runtime = runtime(profile.path());
        let chat = chats(&runtime, profile.path());
        let root = profile.path().join("projects").join(&project);
        std::fs::write(
            root.join(if outcome == "failure" {
                "fail"
            } else {
                "block"
            }),
            "",
        )
        .unwrap();
        if outcome == "timeout" {
            let path = root.join("plugins/report/automations/report.json");
            let mut definition: Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            definition["execution"]["timeoutSeconds"] = json!(1);
            std::fs::write(path, definition.to_string()).unwrap();
        }
        let id = approved_run(&runtime, &automation, "failed-chat").await;
        runtime.tick().await.unwrap();
        if matches!(outcome, "cancel" | "chat-stop") {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !root.join("started").exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            if outcome == "chat-stop" {
                let run = runtime.run_for_chat(&id).unwrap();
                chat.stop_generation(run.result.as_ref().unwrap()["chatPaneId"].as_str().unwrap())
                    .await;
            } else {
                runtime
                    .command(ProjectFileCommand::StopRun { id: id.clone() }, true)
                    .await
                    .unwrap();
            }
        }
        let done = completed(&runtime, &project, &id).await;
        assert_eq!(
            done.status,
            if matches!(outcome, "cancel" | "chat-stop") {
                "cancelled"
            } else {
                "failed"
            },
            "{:?}",
            done.error
        );
        assert!(done.conversation_available);
        assert!(done.result.as_ref().unwrap()["chatPaneId"].is_string());
        assert_eq!(runtime.capacity.available_permits(), 4);
    }
}

#[tokio::test]
#[cfg(unix)]
async fn codex_automation_keeps_normal_tools_and_resumes_the_same_thread() {
    use std::os::unix::fs::PermissionsExt;
    let profile = tempfile::tempdir().unwrap();
    let (project, automation) = chat_fixture(profile.path());
    let root = profile.path().join("projects").join(&project);
    let binary = profile.path().join(".local/bin/codex");
    std::fs::write(&binary, r#"#!/usr/bin/python3
import json, sys
from pathlib import Path
def send(value): print(json.dumps(value), flush=True)
resumed = False
for line in sys.stdin:
    m = json.loads(line)
    method = m.get('method')
    if method == 'initialize': send({'id':m['id'],'result':{}})
    elif method == 'config/read':
        provider = 'inferay_openai_http' if 'model_provider="inferay_openai_http"' in sys.argv else 'openai'
        send({'id':m['id'],'result':{'config':{'model_provider':provider}}})
    elif method == 'thread/read': send({'id':m['id'],'result':{'thread':{'id':'automation-codex','modelProvider':'inferay_openai_http'}}})
    elif method in ['thread/start','thread/resume']:
        assert 'model_provider="inferay_openai_http"' in sys.argv
        p = m['params']
        assert p['sandbox'] == 'danger-full-access', p
        assert p['config'].get('features', {}).get('shell_tool') != False, p
        assert '<available-skills>' in p['developerInstructions'], p
        assert 'Captured skill instructions' in p['developerInstructions'], p
        assert method == 'thread/resume' or any(t['name'] == 'inferay_projects' for t in p['dynamicTools']), p
        assert all(t['name'] != 'inferay_exec' for t in p.get('dynamicTools', [])), p
        resumed = method == 'thread/resume'
        if resumed: assert p['threadId'] == 'automation-codex'
        send({'id':m['id'],'result':{'thread':{'id':'automation-codex'}}})
    elif method == 'thread/goal/get': send({'id':m['id'],'result':{'goal':None}})
    elif method == 'mcpServerStatus/list': send({'id':m['id'],'result':{'data':[],'nextCursor':None}})
    elif method == 'turn/start':
        assert m['params']['sandboxPolicy']['type'] == 'dangerFullAccess'
        with Path('codex-turns').open('a') as f: f.write('resume\n' if resumed else 'start\n')
        send({'id':m['id'],'result':{'turn':{'id':'turn'}}})
        send({'method':'item/completed','params':{'item':{'type':'agentMessage','text':'continued' if resumed else 'completed'}}})
        send({'method':'turn/completed','params':{'turn':{'id':'turn','status':'completed'}}})
"#).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        AgentCommandResolver::new(profile.path(), profile.path().join("mcp.json"))
            .resolve_agent_binary(inferay_core::agent_kind::AgentKind::Codex),
        binary
    );
    let path = root.join("plugins/report/automations/report.json");
    let mut definition: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    definition["execution"]["provider"] = json!("codex");
    definition["execution"]["model"] = Value::Null;
    std::fs::write(path, definition.to_string()).unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let id = approved_run(&runtime, &automation, "codex-chat").await;
    runtime.tick().await.unwrap();
    let done = completed(&runtime, &project, &id).await;
    assert_eq!(done.status, "succeeded", "{:?}", done.error);
    let pane = done.result.unwrap()["chatPaneId"]
        .as_str()
        .unwrap()
        .to_owned();
    chat.send_message(crate::chat_runtime::SendMessageInput {
        pane_id: pane.clone(),
        agent_kind: "codex".into(),
        text: "Continue".into(),
        ..Default::default()
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(root.join("codex-turns")).unwrap(),
        "start\nresume\n"
    );
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    let transcript = persistence.read_transcript(&pane).await.unwrap();
    assert!(
        transcript
            .iter()
            .any(|message| message.content == "completed")
    );
    assert!(
        transcript
            .iter()
            .any(|message| message.content == "continued")
    );
}

#[tokio::test]
async fn retrying_a_chat_submission_runs_the_provider_once_and_replays_small_gaps() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    let binary = profile.path().join(".local/bin/claude");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "assert 'Captured skill instructions' in str(args), args",
        "assert '<skill-library>' not in str(args), args",
    );
    std::fs::write(binary, script).unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let cwd = profile.path().join("projects").join(project);
    let input = crate::chat_runtime::SendMessageInput {
        pane_id: "receipt-test".into(),
        agent_kind: "claude".into(),
        client_message_id: Some("stable-message".into()),
        text: "Do the fixture work".into(),
        cwd: cwd.clone(),
        cwd_provided: true,
        ..Default::default()
    };
    // Concurrent retries must share admission even before a transcript exists.
    tokio::join!(
        chat.send_message(input.clone()),
        chat.send_message(input.clone())
    );
    chat.send_message(input).await;
    let invocations = std::fs::read_to_string(cwd.join("invocations.jsonl")).unwrap();
    let chats = invocations
        .lines()
        .filter(|line| line.contains("stream-json"))
        .count();
    assert_eq!(chats, 1);
    let (sender, mut receiver) = tokio::sync::broadcast::channel(512);
    chat.reconnect(crate::chat_runtime::ReconnectInput {
        limit: None,
        pane_id: "receipt-test",
        client_id: 1,
        sender: sender.clone(),
        provider: None,
        provider_session_id: None,
        cwd: None,
        cursor: None,
    })
    .await;
    let mut sync = Value::Null;
    while let Ok(frame) = receiver.try_recv() {
        let event: Value = serde_json::from_str(frame.as_str()).unwrap();
        if event["type"] == "chat:sync" {
            sync = event;
        }
    }
    assert!(
        sync["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == "task complete")
    );
    chat.publish_command_response(
        crate::chat_runtime::SendMessageInput {
            pane_id: "receipt-test".into(),
            ..Default::default()
        },
        "small update",
    )
    .await;
    while receiver.try_recv().is_ok() {}
    chat.reconnect(crate::chat_runtime::ReconnectInput {
        limit: None,
        pane_id: "receipt-test",
        client_id: 1,
        sender,
        provider: None,
        provider_session_id: None,
        cwd: None,
        cursor: Some((
            sync["epoch"].as_str().unwrap(),
            sync["revision"].as_u64().unwrap(),
        )),
    })
    .await;
    let frames: Vec<Value> = std::iter::from_fn(|| receiver.try_recv().ok())
        .map(|s| serde_json::from_str(s.as_str()).unwrap())
        .collect();
    assert!(
        frames
            .iter()
            .any(|frame| frame["type"] == "chat:model" && frame["transcriptUpdate"].is_object())
    );
    assert!(frames.iter().any(|frame| frame["type"] == "chat:sync"
        && frame["unchanged"] == true
        && frame["messages"].is_null()));
}

#[tear_pbt::test(runs = 8)]
fn every_chat_message_reaches_the_provider_once_for_any_retry_pattern() {
    use tear_pbt::prelude::{r#gen as g, *};
    let send = g::tuple((g::usize_range(0..=1), g::usize_range(0..=2), g::bool()));
    property(g::vec(send, 1..=5), |_cx, sends| {
        let profile = tempfile::tempdir().unwrap();
        let (project, _) = chat_fixture(profile.path());
        let binary = profile.path().join(".local/bin/claude");
        let script = std::fs::read_to_string(&binary).unwrap().replace(
            "assert 'Captured skill instructions' in str(args), args",
            "# ordinary chat fixture",
        );
        std::fs::write(binary, script).unwrap();
        let cwd = profile.path().join("projects").join(project);
        let text = |pane: usize, message: usize| format!("task-{pane}-{message}");
        let delivered = || {
            ["invocations.jsonl", "followups.jsonl"]
                .map(|file| std::fs::read_to_string(cwd.join(file)).unwrap_or_default())
                .concat()
        };
        let mut rounds = Vec::<Vec<(usize, usize)>>::new();
        for (pane, message, overlap) in sends.iter().copied() {
            match rounds.last_mut().filter(|_| overlap) {
                Some(round) => round.push((pane, message)),
                None => rounds.push(vec![(pane, message)]),
            }
        }
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let runtime = runtime(profile.path());
                let chat = chats(&runtime, profile.path());
                for round in &rounds {
                    futures_util::future::join_all(round.iter().map(|(pane, message)| {
                        chat.send_message(crate::chat_runtime::SendMessageInput {
                            pane_id: format!("pane-{pane}"),
                            agent_kind: "claude".into(),
                            client_message_id: Some(format!("message-{message}")),
                            text: text(*pane, *message),
                            cwd: cwd.clone(),
                            cwd_provided: true,
                            ..Default::default()
                        })
                    }))
                    .await;
                }
                let _ = tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    while sends
                        .iter()
                        .any(|(pane, message, _)| !delivered().contains(&text(*pane, *message)))
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                for pane in 0..=1 {
                    let _ = chat.destroy_session(&format!("pane-{pane}")).await;
                }
            });
        let delivered = delivered();
        for (pane, message, _) in sends {
            let text = text(pane, message);
            prop_assert_eq!(
                delivered.matches(&text).count(),
                1,
                "{text} in {rounds:?}: {delivered}"
            );
        }
    })
    .suppress_health_check(HealthCheck::TooSlow)
    .check();
}

#[tokio::test]
async fn queued_turn_keeps_its_directory_and_starts_a_fresh_provider_session() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    let binary = profile.path().join(".local/bin/claude");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "assert 'Captured skill instructions' in str(args), args",
        "# ordinary chat fixture",
    );
    std::fs::write(binary, script).unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let first = profile.path().join("projects").join(project);
    let second = profile.path().join("second-repository");
    std::fs::create_dir_all(&second).unwrap();
    std::fs::write(first.join("block"), "").unwrap();
    let owner = chat.clone();
    let first_cwd = first.clone();
    let running = tokio::spawn(async move {
        owner
            .send_message(crate::chat_runtime::SendMessageInput {
                pane_id: "queue-settings".into(),
                agent_kind: "claude".into(),
                text: "First task".into(),
                cwd: first_cwd,
                cwd_provided: true,
                ..Default::default()
            })
            .await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !first.join("started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    chat.send_message(crate::chat_runtime::SendMessageInput {
        pane_id: "queue-settings".into(),
        agent_kind: "claude".into(),
        text: "Second task".into(),
        client_message_id: Some("second-turn".into()),
        cwd: second.clone(),
        cwd_provided: true,
        ..Default::default()
    })
    .await;
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    let queue = persistence.read_queue("queue-settings").await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].execution.as_ref().unwrap().cwd, second);
    std::fs::remove_file(first.join("block")).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), running)
        .await
        .unwrap()
        .unwrap();
    let args: Value = serde_json::from_str(
        std::fs::read_to_string(second.join("invocations.jsonl"))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert!(!args.as_array().unwrap().iter().any(|arg| arg == "--resume"));
    assert!(
        args.to_string()
            .contains("Opening user request: First task")
    );
    assert!(second.join("normal-chat-write").exists());
    assert!(
        persistence
            .read_queue("queue-settings")
            .await
            .unwrap()
            .is_empty()
    );
    let diagnostics = persistence
        .read_diagnostics("queue-settings")
        .await
        .unwrap();
    assert!(
        diagnostics["contextBytes"]["developerTotal"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(diagnostics["providerTiming"]["milestonesMs"]["processSpawned"].is_number());
}

#[tokio::test]
async fn resumed_chat_refreshes_custom_skill_catalog_without_inlining_bodies() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    let binary = profile.path().join(".local/bin/claude");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "assert 'Captured skill instructions' in str(args), args",
        "# ordinary chat fixture",
    );
    std::fs::write(binary, script).unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let old = runtime.prompts.lock().await.create(json!({"name":"Old catalog skill","command":"catalog-old","description":"old skill","promptTemplate":"OLD_PRIVATE_BODY"}).as_object().unwrap(),1).unwrap();
    let cwd = profile.path().join("projects").join(project);
    chat.send_message(crate::chat_runtime::SendMessageInput {
        pane_id: "catalog-chat".into(),
        agent_kind: "claude".into(),
        text: "First ordinary task".into(),
        cwd: cwd.clone(),
        cwd_provided: true,
        ..Default::default()
    })
    .await;
    runtime.prompts.lock().await.delete(&old.id).unwrap();
    runtime.prompts.lock().await.create(json!({"name":"New catalog skill","command":"catalog-new","description":"new skill","promptTemplate":"NEW_PRIVATE_BODY"}).as_object().unwrap(),2).unwrap();
    chat.send_message(crate::chat_runtime::SendMessageInput {
        pane_id: "catalog-chat".into(),
        agent_kind: "claude".into(),
        text: "Continue the ordinary task".into(),
        ..Default::default()
    })
    .await;
    let log = std::fs::read_to_string(cwd.join("invocations.jsonl")).unwrap();
    assert_eq!(
        log.lines().count(),
        1,
        "the next message reuses the process"
    );
    let first = log.lines().next().unwrap();
    // Claude's system prompt is fixed at launch, so the refreshed catalog
    // travels with the message written into the kept process.
    let followups = std::fs::read_to_string(cwd.join("followups.jsonl")).unwrap();
    let last = followups.lines().last().unwrap();
    assert!(first.contains("catalog-old"));
    assert!(last.contains("<inferay-turn-context>"));
    assert!(last.contains("catalog-new"));
    assert!(!last.contains("catalog-old"));
    assert!(!last.contains("NEW_PRIVATE_BODY"));
    assert!(last.ends_with("Continue the ordinary task\""));
    assert!(!first.contains("OLD_PRIVATE_BODY"));
}

#[tokio::test]
async fn sending_while_a_stop_unwinds_runs_first_then_resumes_the_queue() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    let binary = profile.path().join(".local/bin/claude");
    // Like Claude, the fixture finishes its interrupted turn a moment after SIGINT.
    let script = std::fs::read_to_string(&binary)
        .unwrap()
        .replace(
            "assert 'Captured skill instructions' in str(args), args",
            "# ordinary chat fixture",
        )
        .replace(
            "import json, sys, time",
            "import json, sys, time, signal\nsignal.signal(signal.SIGINT, lambda *_: (time.sleep(1), sys.exit(130)))",
        );
    std::fs::write(binary, script).unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let cwd = profile.path().join("projects").join(project);
    std::fs::write(cwd.join("block"), "").unwrap();
    let message = |text: &str| crate::chat_runtime::SendMessageInput {
        pane_id: "stop-queue".into(),
        agent_kind: "claude".into(),
        text: text.into(),
        client_message_id: Some(text.into()),
        cwd: cwd.clone(),
        cwd_provided: true,
        ..Default::default()
    };
    let owner = chat.clone();
    let first = message("First task");
    let running = tokio::spawn(async move { owner.send_message(first).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !cwd.join("started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    chat.send_message(message("Queued one")).await;
    chat.send_message(message("Queued two")).await;
    chat.stop_generation("stop-queue").await;
    std::fs::remove_file(cwd.join("block")).unwrap();
    chat.send_message(message("After stop")).await;
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    let queue = persistence.read_queue("stop-queue").await.unwrap();
    assert_eq!(
        queue
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        ["After stop", "Queued one", "Queued two"]
    );
    tokio::time::timeout(std::time::Duration::from_secs(20), running)
        .await
        .unwrap()
        .unwrap();
    assert!(
        persistence
            .read_queue("stop-queue")
            .await
            .unwrap()
            .is_empty()
    );
    let order: Vec<_> = std::fs::read_to_string(cwd.join("invocations.jsonl"))
        .unwrap()
        .lines()
        .map(|line| {
            ["First task", "After stop", "Queued one", "Queued two"]
                .into_iter()
                .filter(|task| line.contains(task))
                .collect::<Vec<_>>()
        })
        .collect();
    // Stop ended the first process; the queue then runs in the one started
    // for the message sent during the stop.
    assert_eq!(order, [vec!["First task"], vec!["After stop"]]);
    let followups = std::fs::read_to_string(cwd.join("followups.jsonl")).unwrap();
    let followups: Vec<_> = followups.lines().collect();
    assert_eq!(followups.len(), 2);
    assert!(followups[0].contains("Queued one"));
    assert!(followups[1].contains("Queued two"));
}

#[tokio::test]
#[cfg(unix)]
async fn claude_reads_a_message_sent_mid_turn_at_its_next_tool_boundary() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    // Claude takes stdin messages at tool boundaries and replays each it accepts.
    std::fs::write(
        profile.path().join(".local/bin/claude"),
        r#"#!/usr/bin/python3
import json, select, sys, time
from pathlib import Path
args = sys.argv[1:]
prompt = json.loads(sys.stdin.readline())['message']['content']
with Path('invocations.jsonl').open('a') as f:
    f.write(json.dumps(args + [prompt]) + '\n')
print(json.dumps({'type':'system','subtype':'init','session_id':'steer-session'}), flush=True)
Path('started').write_text('yes')
while Path('block').exists():
    time.sleep(.02)
steer = None
if select.select([sys.stdin], [], [], 5)[0]:
    steer = json.loads(sys.stdin.readline())['message']['content']
    print(json.dumps({'type':'user','isReplay':True,'message':{'role':'user','content':steer}}), flush=True)
print(json.dumps({'type':'result','result':f'done with {steer}','usage':{'input_tokens':10,'output_tokens':5}}), flush=True)
for _ in sys.stdin:
    pass
"#,
    )
    .unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let cwd = profile.path().join("projects").join(project);
    std::fs::write(cwd.join("block"), "").unwrap();
    let message = |text: &str| crate::chat_runtime::SendMessageInput {
        pane_id: "claude-steer".into(),
        agent_kind: "claude".into(),
        text: text.into(),
        client_message_id: Some(text.into()),
        cwd: cwd.clone(),
        cwd_provided: true,
        ..Default::default()
    };
    let owner = chat.clone();
    let first = message("Start the work");
    let running = tokio::spawn(async move { owner.send_message(first).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !cwd.join("started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    chat.send_message(message("Use the newer approach")).await;
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    assert!(
        persistence
            .read_queue("claude-steer")
            .await
            .unwrap()
            .is_empty(),
        "a same-settings message steers the running turn instead of queueing"
    );
    std::fs::remove_file(cwd.join("block")).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), running)
        .await
        .unwrap()
        .unwrap();
    let transcript = persistence.read_transcript("claude-steer").await.unwrap();
    let position = |content: &str| {
        transcript
            .iter()
            .position(|message| message.content == content)
            .unwrap_or_else(|| panic!("{content} missing from {transcript:#?}"))
    };
    assert!(position("Start the work") < position("Use the newer approach"));
    assert!(position("Use the newer approach") < position("done with Use the newer approach"));
    assert_eq!(
        std::fs::read_to_string(cwd.join("invocations.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
#[cfg(unix)]
async fn chats_the_user_starts_never_wait_for_automation_capacity() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    let binary = profile.path().join(".local/bin/claude");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "assert 'Captured skill instructions' in str(args), args",
        "# ordinary chat fixture",
    );
    std::fs::write(binary, script).unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let cwd = profile.path().join("projects").join(project);
    std::fs::write(cwd.join("block"), "").unwrap();
    let mut running = Vec::new();
    for i in 0..6 {
        let owner = chat.clone();
        let input = crate::chat_runtime::SendMessageInput {
            pane_id: format!("pane-{i}"),
            agent_kind: "claude".into(),
            text: format!("Task {i}"),
            cwd: cwd.clone(),
            cwd_provided: true,
            ..Default::default()
        };
        running.push(tokio::spawn(async move { owner.send_message(input).await }));
    }
    let invocations = || {
        std::fs::read_to_string(cwd.join("invocations.jsonl"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while invocations() < 6 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("every chat starts its provider while four others are busy");
    assert_eq!(runtime.capacity.available_permits(), 4);
    std::fs::remove_file(cwd.join("block")).unwrap();
    for task in running {
        tokio::time::timeout(std::time::Duration::from_secs(20), task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
#[cfg(unix)]
async fn claude_runs_end_when_it_reads_several_steers_as_one_message() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    // Like Claude Code: messages queued during a turn are joined into one
    // prompt, one per line, and replayed once.
    std::fs::write(
        profile.path().join(".local/bin/claude"),
        r#"#!/usr/bin/python3
import json, os, select, sys, time
from pathlib import Path
args = sys.argv[1:]
first = b''
while not first.endswith(b'\n'):
    first += os.read(0, 1)
prompt = json.loads(first)['message']['content']
with Path('invocations.jsonl').open('a') as f:
    f.write(json.dumps(args + [prompt]) + '\n')
print(json.dumps({'type':'system','subtype':'init','session_id':'merged-session'}), flush=True)
Path('started').write_text('yes')
while Path('block').exists():
    time.sleep(.02)
pending = b''
while select.select([0], [], [], 1)[0]:
    chunk = os.read(0, 65536)
    if not chunk:
        break
    pending += chunk
queued = [json.loads(line)['message']['content'] for line in pending.decode().splitlines() if line.strip()]
if queued:
    joined = '\n'.join(queued)
    print(json.dumps({'type':'user','isReplay':True,'message':{'role':'user','content':joined}}), flush=True)
print(json.dumps({'type':'result','result':f'answered {len(queued)} at once','usage':{'input_tokens':10,'output_tokens':5}}), flush=True)
while os.read(0, 65536):
    pass
"#,
    )
    .unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let cwd = profile.path().join("projects").join(project);
    std::fs::write(cwd.join("block"), "").unwrap();
    let message = |text: &str| crate::chat_runtime::SendMessageInput {
        pane_id: "merged-steers".into(),
        agent_kind: "claude".into(),
        text: text.into(),
        client_message_id: Some(text.into()),
        cwd: cwd.clone(),
        cwd_provided: true,
        ..Default::default()
    };
    let owner = chat.clone();
    let first = message("Look into the failures");
    let running = tokio::spawn(async move { owner.send_message(first).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !cwd.join("started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    chat.send_message(message("No, I mean our own posting failures"))
        .await;
    chat.send_message(message("hmmm")).await;
    std::fs::remove_file(cwd.join("block")).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), running)
        .await
        .expect("the run ends once Claude has read both steers in one message")
        .unwrap();
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    let transcript = persistence.read_transcript("merged-steers").await.unwrap();
    for steer in ["No, I mean our own posting failures", "hmmm"] {
        assert!(
            transcript
                .iter()
                .any(|m| m.role == "user" && m.content == steer),
            "{steer} was acknowledged"
        );
    }
    assert!(transcript.iter().any(|m| m.content == "answered 2 at once"));
    assert!(
        persistence
            .read_queue("merged-steers")
            .await
            .unwrap()
            .is_empty()
    );
}

/// Like Claude Code with stdin left open: it stays up after its reply, takes
/// the next message as a new turn, and when the background task it started
/// finishes it reports that in a turn of its own.
const LIVE_CLAUDE: &str = r#"#!/usr/bin/python3
import json, os, select, sys, time
from pathlib import Path
args = sys.argv[1:]
Path('effort').write_text(args[args.index('--effort') + 1] if '--effort' in args else '')
def emit(event):
    print(json.dumps(event), flush=True)
def result(text):
    emit({'type':'result','result':text,'usage':{'input_tokens':10,'output_tokens':5}})
with Path('invocations.jsonl').open('a') as f:
    f.write('spawn\n')
Path('claude.pid').write_text(str(os.getpid()))
pending = b''
watching = False
while True:
    if watching and Path('finish').exists():
        watching = False
        emit({'type':'system','subtype':'task_notification','task_id':'watch','status':'completed'})
        emit({'type':'system','subtype':'background_tasks_changed','tasks':[]})
        emit({'type':'system','subtype':'init','session_id':'live-session'})
        result('The watch finished')
    if not select.select([0], [], [], .02)[0]:
        continue
    chunk = os.read(0, 65536)
    if not chunk:
        break
    pending += chunk
    while b'\n' in pending:
        line, pending = pending.split(b'\n', 1)
        prompt = json.loads(line)['message']['content']
        emit({'type':'system','subtype':'init','session_id':'live-session'})
        emit({'type':'user','isReplay':True,'message':{'role':'user','content':prompt}})
        if prompt == 'Watch it':
            watching = True
            emit({'type':'system','subtype':'background_tasks_changed','tasks':[{'task_id':'watch','task_type':'local_agent','description':'Watch the build','start_time':1}]})
            result('Watching')
        elif prompt == 'Quick job':
            # The task finished during the reply, so Claude answers it at once.
            result('Started the quick job')
            emit({'type':'system','subtype':'task_notification','task_id':'quick','status':'completed'})
            emit({'type':'system','subtype':'init','session_id':'live-session'})
            result('The quick job finished')
        else:
            result('answered ' + prompt.split('\n')[-1])
"#;

async fn live_claude_chat(
    profile: &Path,
    pane: &str,
) -> (
    Arc<crate::chat_runtime::ChatRuntime>,
    PathBuf,
    impl Fn(&str) -> crate::chat_runtime::SendMessageInput,
) {
    let (project, _) = chat_fixture(profile);
    std::fs::write(profile.join(".local/bin/claude"), LIVE_CLAUDE).unwrap();
    let runtime = runtime(profile);
    let chat = chats(&runtime, profile);
    let cwd = profile.join("projects").join(project);
    let (pane, dir) = (pane.to_owned(), cwd.clone());
    let message = move |text: &str| crate::chat_runtime::SendMessageInput {
        pane_id: pane.clone(),
        agent_kind: "claude".into(),
        text: text.into(),
        client_message_id: Some(text.into()),
        cwd: dir.clone(),
        cwd_provided: true,
        ..Default::default()
    };
    (chat, cwd, message)
}

fn process_alive(cwd: &Path) -> bool {
    let pid = std::fs::read_to_string(cwd.join("claude.pid")).unwrap();
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

async fn wait_until(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !condition().await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

#[tokio::test]
#[cfg(unix)]
async fn claude_stays_up_between_turns_and_reports_its_background_work_as_a_turn() {
    let profile = tempfile::tempdir().unwrap();
    let (chat, cwd, message) = live_claude_chat(profile.path(), "live-claude").await;
    // A client sees the work Claude keeps running after its reply.
    let (sender, mut receiver) = tokio::sync::broadcast::channel(4096);
    chat.reconnect(crate::chat_runtime::ReconnectInput {
        limit: None,
        pane_id: "live-claude",
        client_id: 1,
        sender,
        provider: Some("claude"),
        provider_session_id: None,
        cwd: Some(cwd.clone()),
        cursor: None,
    })
    .await;
    let mut background = Value::Null;
    let mut seen_background = move || {
        while let Ok(frame) = receiver.try_recv() {
            let event: Value = serde_json::from_str(frame.as_str()).unwrap();
            if event["runStatus"].is_object() {
                background = event["runStatus"]["background"].clone();
            }
        }
        background.clone()
    };
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    let transcript = async || {
        persistence
            .read_transcript("live-claude")
            .await
            .unwrap()
            .into_iter()
            .map(|m| (m.role, m.content))
            .collect::<Vec<_>>()
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        chat.send_message(message("Watch it")),
    )
    .await
    .expect("the turn ends at Claude's reply, not when its background task does");
    assert!(process_alive(&cwd), "Claude stays up after its reply");
    assert_eq!(
        seen_background(),
        json!([{"description":"Watch the build","kind":"local_agent","startTime":1}]),
        "the finished reply still shows the task it left running"
    );

    std::fs::write(cwd.join("finish"), "").unwrap();
    wait_until("Claude's own turn reaches the transcript", async || {
        transcript()
            .await
            .contains(&("assistant".into(), "The watch finished".into()))
    })
    .await;

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        chat.send_message(message("Next")),
    )
    .await
    .unwrap();
    let transcript = transcript().await;
    let position = |content: &str| {
        transcript
            .iter()
            .position(|(_, text)| text == content)
            .unwrap_or_else(|| panic!("{content} missing from {transcript:#?}"))
    };
    assert_eq!(seen_background(), Value::Null, "the finished task is gone");
    assert!(position("Watching") < position("The watch finished"));
    assert!(position("The watch finished") < position("Next"));
    assert!(position("Next") < position("answered Next"));
    assert_eq!(
        std::fs::read_to_string(cwd.join("invocations.jsonl")).unwrap(),
        "spawn\n",
        "the next message goes to the running process"
    );

    chat.stop_generation("live-claude").await;
    wait_until("Stop ends the kept process", async || !process_alive(&cwd)).await;
}

#[tokio::test]
#[cfg(unix)]
async fn claude_turn_started_while_the_last_one_wraps_up_still_reaches_the_transcript() {
    let profile = tempfile::tempdir().unwrap();
    let (chat, _, message) = live_claude_chat(profile.path(), "quick-claude").await;
    chat.send_message(message("Quick job")).await;
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    wait_until("Claude's own turn reaches the transcript", async || {
        persistence
            .read_transcript("quick-claude")
            .await
            .unwrap()
            .iter()
            .any(|m| m.role == "assistant" && m.content == "The quick job finished")
    })
    .await;
}

#[tokio::test]
#[ignore = "launches a real provider and consumes account usage"]
async fn real_claude_reports_background_work_in_its_own_turn() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    std::fs::remove_file(profile.path().join(".local/bin/claude")).unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let cwd = profile.path().join("projects").join(project);
    let message = |text: &str| crate::chat_runtime::SendMessageInput {
        pane_id: "real-live-claude".into(),
        agent_kind: "claude".into(),
        model: Some("claude-haiku-5-5".into()),
        mcp_servers: Some(Vec::new()),
        text: text.into(),
        client_message_id: Some(text.into()),
        cwd: cwd.clone(),
        cwd_provided: true,
        ..Default::default()
    };
    chat.send_message(message("Use the Bash tool with run_in_background set to true to run: sleep 5 && echo marker-done . Then reply with only the word started. Do not wait for it or check on it.")).await;
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    let replies = async || {
        persistence
            .read_transcript("real-live-claude")
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.role == "assistant" && !m.content.trim().is_empty())
            .map(|m| m.content)
            .collect::<Vec<_>>()
    };
    let first = replies().await.len();
    tokio::time::timeout(Duration::from_secs(90), async {
        while replies().await.len() <= first {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("Claude reports the finished background command in a turn of its own");
    // Sent while Claude's own turn may still run, so it can steer that turn.
    chat.send_message(message("Reply with only: second-answer"))
        .await;
    tokio::time::timeout(Duration::from_secs(60), async {
        while !replies()
            .await
            .iter()
            .any(|reply| reply.contains("second-answer"))
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the next message is answered");
    println!("{:#?}", replies().await);
    chat.stop_generation("real-live-claude").await;
}

#[tokio::test]
#[cfg(unix)]
async fn closing_a_chat_ends_its_kept_claude_process() {
    let profile = tempfile::tempdir().unwrap();
    let (chat, cwd, message) = live_claude_chat(profile.path(), "closed-claude").await;
    chat.send_message(message("Watch it")).await;
    assert!(process_alive(&cwd));
    chat.destroy_session("closed-claude").await.unwrap();
    wait_until("closing the pane ends the process", async || {
        !process_alive(&cwd)
    })
    .await;
}

#[tokio::test]
#[cfg(unix)]
async fn changed_settings_replace_the_kept_claude_process() {
    let profile = tempfile::tempdir().unwrap();
    let (chat, cwd, message) = live_claude_chat(profile.path(), "switched-claude").await;
    chat.send_message(message("Watch it")).await;
    let first = std::fs::read_to_string(cwd.join("claude.pid")).unwrap();
    let mut switched = message("On another model");
    switched.model = Some("claude-haiku-5-5".into());
    chat.send_message(switched).await;
    assert_eq!(
        std::fs::read_to_string(cwd.join("invocations.jsonl")).unwrap(),
        "spawn\nspawn\n"
    );
    assert!(
        !std::process::Command::new("kill")
            .args(["-0", first.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success(),
        "the process for the old settings ended"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn claude_runs_at_the_chats_reasoning_level() {
    let profile = tempfile::tempdir().unwrap();
    let (chat, cwd, message) = live_claude_chat(profile.path(), "claude-effort").await;
    let at = |text: &str, level: &str| crate::chat_runtime::SendMessageInput {
        reasoning_level: Some(level.into()),
        reasoning_level_provided: true,
        ..message(text)
    };
    chat.send_message(at("Think hard", "high")).await;
    assert_eq!(std::fs::read_to_string(cwd.join("effort")).unwrap(), "high");
    chat.send_message(at("Quick one", "low")).await;
    assert_eq!(std::fs::read_to_string(cwd.join("effort")).unwrap(), "low");
    assert_eq!(
        std::fs::read_to_string(cwd.join("invocations.jsonl")).unwrap(),
        "spawn\nspawn\n",
        "a new level restarts the kept process"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_chats_account_folder_reaches_claude_and_switching_accounts_starts_a_new_session() {
    let profile = tempfile::tempdir().unwrap();
    let (project, _) = chat_fixture(profile.path());
    let binary = profile.path().join(".local/bin/claude");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "assert 'Captured skill instructions' in str(args), args",
        "import os\nwith Path('accounts.jsonl').open('a') as f:\n    f.write(json.dumps([os.environ.get('CLAUDE_CONFIG_DIR'), '--resume' in args]) + '\\n')",
    );
    std::fs::write(binary, script).unwrap();
    let folder = profile.path().join(".claude-work");
    let accounts = json!([{"id":"claude-work","kind":"claude","name":"Work","folder":folder}]);
    std::fs::write(
        profile.path().join("client-storage.json"),
        json!({crate::agent_account::ACCOUNTS_KEY: accounts.to_string()}).to_string(),
    )
    .unwrap();
    let runtime = runtime(profile.path());
    let chat = chats(&runtime, profile.path());
    let cwd = profile.path().join("projects").join(project);
    let send = |text: &str, account: &str| crate::chat_runtime::SendMessageInput {
        pane_id: "account-chat".into(),
        agent_kind: "claude".into(),
        account: account.into(),
        text: text.into(),
        cwd: cwd.clone(),
        cwd_provided: true,
        ..Default::default()
    };
    chat.send_message(send("On the work account", "claude-work"))
        .await;
    let persistence = crate::chat_persistence::ChatPersistence::new(profile.path().into());
    let reference = persistence
        .read_session_reference("account-chat")
        .await
        .unwrap();
    assert_eq!(reference.account, "claude-work");
    chat.send_message(send("Back on the default account", ""))
        .await;
    let launches = std::fs::read_to_string(cwd.join("accounts.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    // The kept work process cannot serve the default account, and the work
    // session is not resumed outside its folder.
    assert_eq!(
        launches,
        [json!([folder, false]), json!([null, false])],
        "{launches:?}"
    );
    assert_eq!(
        persistence
            .read_session_reference("account-chat")
            .await
            .unwrap()
            .account,
        ""
    );
}

#[tokio::test]
async fn shared_bundle_installs_on_another_profile_through_approval_cards() {
    let project = |root: &Path, repository: &str| {
        let (id, repo) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        let directory = root.join("projects").join(&id);
        std::fs::create_dir_all(&directory).unwrap();
        crate::project_definitions::write(&directory, "project.json", json!({"schema":"inferay.project/1","id":id,"name":"Studio","description":"","instructions":"","repositories":[{"id":repo,"name":repository}]}).to_string().as_bytes(), None).unwrap();
        (id, repo)
    };
    let skill = json!({"name":"Daily","command":"daily","description":"Daily review","promptTemplate":"Review the day"});
    let sender = tempfile::tempdir().unwrap();
    let (sender_project, sender_repo) = project(sender.path(), "app");
    let source = runtime(sender.path());
    let skill_id = source
        .prompts
        .lock()
        .await
        .create(skill.as_object().unwrap(), 7)
        .unwrap()
        .id;
    let id = uuid::Uuid::new_v4().to_string();
    source.command(ProjectFileCommand::SaveDefinition {
        project_id: sender_project,
        path: format!("automations/{id}/automation.json"),
        content: json!({"schema":"inferay.automation/1","id":id,"name":"Daily briefing","trigger":{"kind":"manual"},"overlap":"skip","execution":{"kind":"agent","provider":"codex","instructions":"Summarize","skills":[format!("global:{skill_id}")],"resources":[],"repositories":[sender_repo],"workingDirectory":{"base":"project","path":"."},"timeoutSeconds":300},"may":["read_repositories"]}).to_string(),
        expected_hash: None,
    }, true).await.unwrap();
    let choices = crate::share::choices(&source).await.unwrap();
    assert_eq!(choices["automations"][0]["portable"], true);
    // Only the automation is chosen; the skill it uses comes along.
    let bundle = crate::share::export(&source, &json!({"automations":[id]}))
        .await
        .unwrap();
    assert_eq!(bundle["skills"][0]["command"], "daily");
    let file = sender.path().join("share.inferay.json");
    std::fs::write(&file, bundle.to_string()).unwrap();

    let receiver = tempfile::tempdir().unwrap();
    let (target_project, target_repo) = project(receiver.path(), "App");
    let target = runtime(receiver.path());
    let handle = crate::agent_runner::AgentProcessHandle::with_skills(target.prompts.clone())
        .with_projects(target.clone());
    let import = |item: Option<u64>| {
        handle.call_tool(
            "inferay_projects",
            json!({"action":"importShare","path":file,"item":item,"projectId":target_project}),
        )
    };
    let (listing, _) = import(None).await.unwrap();
    assert_eq!(listing["items"][0]["status"], "new");
    assert_eq!(listing["items"][1]["kind"], "automation");
    assert!(
        import(Some(1)).await.unwrap_err().contains("/daily"),
        "An automation waits for its skill"
    );
    let (_, card) = import(Some(0)).await.unwrap();
    assert_eq!(card.unwrap()["promptTemplate"], "Review the day");
    let local = target
        .prompts
        .lock()
        .await
        .create(skill.as_object().unwrap(), 99)
        .unwrap()
        .id;
    assert_eq!(
        import(Some(0)).await.unwrap().0["status"],
        "already installed"
    );
    let (_, card) = import(Some(1)).await.unwrap();
    let command: ProjectFileCommand =
        serde_json::from_value(card.unwrap()["command"].clone()).unwrap();
    let ProjectFileCommand::SaveDefinition { content, .. } = &command else {
        panic!("expected an automation proposal")
    };
    let saved: Value = serde_json::from_str(content).unwrap();
    assert_ne!(saved["id"], id, "Imports never reuse the sender's identity");
    assert_eq!(
        saved["execution"]["skills"],
        json!([format!("global:{local}")])
    );
    assert_eq!(saved["execution"]["repositories"], json!([target_repo]));
    target.command(command, true).await.unwrap();
}
