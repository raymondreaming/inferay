//! Share bundles: chosen skills and automations as one portable file. Export
//! writes nothing itself; import only prepares the ordinary approval cards.
use crate::{project_runtime::ProjectRuntime, project_store::Result};
use inferay_core::{project_files::*, prompts::Prompt};
use serde_json::{Value, json};
use std::sync::Arc;

const SCHEMA: &str = "inferay.share/1";

/// Standalone automations in every project, each with its owning project.
fn automations(
    runtime: &ProjectRuntime,
    skills: &[Prompt],
) -> Result<Vec<(ProjectDefinition, AutomationDefinition)>> {
    let mut store = runtime.store()?;
    let mut found = Vec::new();
    for owner in store.catalog(None, skills)?.projects {
        let Some(project) = owner.definition else {
            continue;
        };
        for automation in crate::project_index::catalog(&store.db, Some(&owner.id))?.automations {
            if automation.file.plugin_id.is_none()
                && let Some(definition) = automation.file.definition
                && !definition.archived
            {
                found.push((project.clone(), definition));
            }
        }
    }
    Ok(found)
}

/// Library tools, project files and library skills live in one project, so an
/// automation that uses them cannot run on another computer.
fn portable(definition: &AutomationDefinition) -> bool {
    matches!(&definition.execution, DefinitionExecution::Agent { tools, skills, resources, working_directory, .. }
        if tools.is_empty() && resources.is_empty()
            && skills.iter().all(|skill| skill.starts_with("global:"))
            && !matches!(working_directory, DefinitionDirectory::Plugin { .. }))
}

/// What the Share page offers: custom skills and standalone automations.
pub(crate) async fn choices(runtime: &ProjectRuntime) -> Result<Value> {
    let skills = runtime.prompts.lock().await.load()?;
    let automations: Vec<Value> = automations(runtime, &skills)?
        .iter()
        .map(|(project, definition)| json!({"id":definition.id,"name":definition.name,"projectName":project.name,"portable":portable(definition)}))
        .collect();
    let skills: Vec<Value> = skills
        .iter()
        .filter(|skill| !skill.is_built_in)
        .map(|skill| json!({"id":skill.id,"name":skill.name,"command":skill.command}))
        .collect();
    Ok(json!({"skills":skills,"automations":automations}))
}

/// The bundle for the chosen items, plus every custom skill those automations
/// use, so the file installs without anything else from this computer.
pub(crate) async fn export(runtime: &ProjectRuntime, chosen: &Value) -> Result<Value> {
    let ids = |key: &str| -> Vec<&str> {
        chosen[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    let library = runtime.prompts.lock().await.load()?;
    let all = automations(runtime, &library)?;
    let mut skills = ids("skills");
    let mut shared = Vec::new();
    let wanted = ids("automations");
    for (project, definition) in all.iter().filter(|(_, d)| wanted.contains(&d.id.as_str())) {
        if !portable(definition) {
            return Err(format!(
                "{} uses project tools, files or library skills and can't be shared yet",
                definition.name
            )
            .into());
        }
        let DefinitionExecution::Agent {
            skills: used,
            repositories,
            ..
        } = &definition.execution
        else {
            unreachable!()
        };
        skills.extend(
            used.iter()
                .filter_map(|skill| skill.strip_prefix("global:")),
        );
        // Repository IDs are local; names let the receiving project match its own.
        let names: serde_json::Map<String, Value> = project
            .repositories
            .iter()
            .filter(|repository| repositories.contains(&repository.id))
            .map(|repository| (repository.id.clone(), json!(repository.name)))
            .collect();
        shared.push(json!({"definition":definition,"repositories":names}));
    }
    skills.sort_unstable();
    skills.dedup();
    let skills: Vec<Value> = library
        .iter()
        .filter(|skill| !skill.is_built_in && skills.contains(&skill.id.as_str()))
        .map(|skill| json!({"id":skill.id,"name":skill.name,"command":skill.command,"description":skill.description,"promptTemplate":skill.prompt_template}))
        .collect();
    if skills.is_empty() && shared.is_empty() {
        return Err("Choose at least one skill or automation to share".into());
    }
    Ok(json!({
        "schema":SCHEMA,
        "about":"Skills and automations shared from Inferay. To install them, drop this file into an Inferay chat and ask to set it up. The agent calls inferay_projects with action importShare and this file's path; nothing is saved until you approve each card.",
        "skills":skills,
        "automations":shared
    }))
}

/// Agent import. Without `item` it lists the bundle; with one it prepares that
/// item's approval card from the file, so nothing is retyped by the model.
pub(crate) async fn import(
    runtime: &Arc<ProjectRuntime>,
    args: &Value,
) -> std::result::Result<(Value, Option<Value>), String> {
    let path = args["path"]
        .as_str()
        .ok_or("path to the shared .inferay.json file is required")?;
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| format!("Could not read {path}: {error}"))?;
    let bundle: Value = serde_json::from_slice(&bytes)
        .ok()
        .filter(|bundle: &Value| bundle["schema"] == SCHEMA)
        .ok_or("This file is not an Inferay share bundle (schema inferay.share/1)")?;
    let empty = Vec::new();
    let skills = bundle["skills"].as_array().unwrap_or(&empty);
    let shared = bundle["automations"].as_array().unwrap_or(&empty);
    let library = runtime
        .prompts
        .lock()
        .await
        .load()
        .map_err(|e| e.to_string())?;
    let installed = |skill: &Value| {
        library
            .iter()
            .find(|local| skill["command"] == local.command)
    };
    let same = |skill: &Value, local: &Prompt| {
        skill["name"] == local.name
            && skill["description"] == local.description
            && skill["promptTemplate"] == local.prompt_template
    };
    let Some(item) = args["item"].as_u64().map(|item| item as usize) else {
        let mut items: Vec<Value> = skills.iter().map(|skill| json!({"kind":"skill","name":skill["name"],"command":skill["command"],
            "status":match installed(skill) { None => "new", Some(local) if same(skill, local) => "already installed", Some(_) => "differs from the installed skill with this command" }})).collect();
        items.extend(shared.iter().map(|entry| json!({"kind":"automation","name":entry["definition"]["name"],
            "trigger":entry["definition"]["trigger"],"permissions":entry["definition"]["may"],
            "repositories":entry["repositories"].as_object().map(|names| names.values().collect::<Vec<_>>())})));
        for (index, item) in items.iter_mut().enumerate() {
            item["item"] = json!(index);
        }
        return Ok((
            json!({"items":items,"next":"Tell the user what this bundle contains. Then call importShare once per item with the same path and item number; each call shows one approval card and saves nothing. Skip skills already installed. Propose every skill first and wait for the user to save them, because an automation can only be proposed once the skills it uses are saved. Automations also need projectId. Saved automations stay off until the user reviews and activates them."}),
            None,
        ));
    };
    if let Some(skill) = skills.get(item) {
        let mut proposal = json!({"action":"create","name":skill["name"],"command":skill["command"],
            "description":skill["description"],"promptTemplate":skill["promptTemplate"],
            "reason":"Shared from another Inferay"});
        if let Some(local) = installed(skill) {
            if same(skill, local) {
                return Ok((json!({"status":"already installed"}), None));
            }
            proposal["action"] = json!("update");
            proposal["skillId"] = json!(local.id);
            proposal["expectedUpdatedAt"] = json!(local.updated_at);
        }
        return inferay_core::prompts::tools::call_tool(
            &library,
            "inferay_propose_skill",
            &proposal,
        );
    }
    let entry = shared
        .get(item - skills.len())
        .ok_or("No such item in this bundle")?;
    let project_id = args["projectId"]
        .as_str()
        .ok_or("projectId is required to import an automation")?;
    let project = runtime
        .store()?
        .catalog(Some(project_id), &library)
        .map_err(|e| e.to_string())?
        .projects
        .into_iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.definition)
        .ok_or("Project not found")?;
    let mut definition = entry["definition"].clone();
    let id = uuid::Uuid::new_v4().to_string();
    definition["id"] = json!(id);
    let execution = &mut definition["execution"];
    for reference in execution["skills"].as_array_mut().into_iter().flatten() {
        let source = reference
            .as_str()
            .unwrap_or("")
            .trim_start_matches("global:");
        if let Some(skill) = skills.iter().find(|skill| skill["id"] == source) {
            let local = installed(skill).ok_or_else(|| {
                format!(
                    "This automation uses the skill /{}. Propose it and wait for the user to save it, then import this automation.",
                    skill["command"].as_str().unwrap_or("")
                )
            })?;
            *reference = json!(format!("global:{}", local.id));
        }
    }
    let local_repository = |source: &Value| {
        let name = entry["repositories"][source.as_str().unwrap_or("")]
            .as_str()
            .unwrap_or("");
        args["repositories"][name]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                project
                    .repositories
                    .iter()
                    .find(|repository| repository.name.eq_ignore_ascii_case(name))
                    .map(|repository| repository.id.clone())
            })
            .ok_or_else(|| {
                format!(
                    "This automation works in a repository named \"{name}\", which this project does not have. Its repositories: {}. Ask the user to link that repository to the project, or pass repositories: {{\"{name}\": \"REPOSITORY_ID\"}} to use one of these instead.",
                    json!(project.repositories)
                )
            })
    };
    for repository in execution["repositories"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        *repository = json!(local_repository(repository)?);
    }
    if execution["workingDirectory"]["base"] == "repository" {
        let local = local_repository(&execution["workingDirectory"]["id"])?;
        execution["workingDirectory"]["id"] = json!(local);
    }
    let command = ProjectFileCommand::SaveDefinition {
        project_id: project_id.to_owned(),
        path: format!("automations/{id}/automation.json"),
        content: serde_json::to_string_pretty(&definition).map_err(|e| e.to_string())?,
        expected_hash: None,
    };
    runtime
        .preview_automation(&command)
        .await
        .map_err(|error| format!("Automation proposal invalid: {error}"))?;
    Ok((
        json!({"status":"proposed","message":"Automation proposal ready. Nothing has been saved or enabled."}),
        Some(json!({"type":"inferay.automation-definition-proposal","command":command})),
    ))
}
