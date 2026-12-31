use crate::{
    project_definitions::{self as files, DefinitionFile},
    project_store::{Result, hash},
};
use inferay_core::project_files::*;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

fn indexed<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<IndexedDefinition<T>> {
    let body: Option<String> = row.get(6)?;
    let definition = body
        .map(|body| serde_json::from_str(&body))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e))
        })?;
    Ok(IndexedDefinition {
        id: row.get(0)?,
        project_id: row.get(1)?,
        plugin_id: row.get(2)?,
        source_path: row.get(3)?,
        source_hash: row.get(4)?,
        error: row.get(5)?,
        definition,
    })
}

pub(crate) fn catalog(db: &Connection, project: Option<&str>) -> Result<ProjectFileCatalog> {
    let projects = db.prepare("SELECT id,project_id,plugin_id,source_path,source_hash,error,body FROM projects ORDER BY id LIMIT 256")?
        .query_map([], indexed)?.collect::<std::result::Result<_,_>>()?;
    let project = project.unwrap_or("");
    let resources = db.prepare("SELECT id,project_id,plugin_id,source_path,source_hash,error,body FROM resources WHERE project_id=? ORDER BY source_path LIMIT 512")?
        .query_map([project], indexed)?.collect::<std::result::Result<_,_>>()?;
    let plugins = db.prepare("SELECT p.id,p.project_id,p.plugin_id,p.source_path,p.source_hash,p.error,p.body,s.approved_hash,s.approved_at FROM plugins p LEFT JOIN plugin_state s ON s.plugin_id=p.id WHERE p.project_id=? ORDER BY p.source_path LIMIT 100")?
        .query_map([project], |r| Ok(IndexedPlugin {overview:Default::default(),file:indexed(r)?,approved_hash:r.get(7)?,approved_at:r.get(8)?}))?.collect::<std::result::Result<_,_>>()?;
    let automations = db.prepare("SELECT a.id,a.project_id,a.plugin_id,a.source_path,a.source_hash,a.error,a.body,coalesce(s.enabled,0),s.next_due_at,coalesce(s.inputs_changed,0),s.error FROM automations a LEFT JOIN automation_state s ON s.automation_id=a.id WHERE a.project_id=? ORDER BY a.source_path LIMIT 256")?
        .query_map([project], |r| Ok(IndexedAutomation {file:indexed(r)?,enabled:r.get(7)?,next_due_at:r.get(8)?,inputs_changed:r.get(9)?,execution_error:r.get(10)?}))?.collect::<std::result::Result<_,_>>()?;
    let mut issues = Vec::new();
    for table in TABLES
        .iter()
        .copied()
        .chain(std::iter::once("definition_errors"))
    {
        issues.extend(db.prepare(&format!("SELECT project_id,source_path,error FROM {table} WHERE project_id=? AND error IS NOT NULL ORDER BY source_path"))?
            .query_map([project], |r|Ok(DefinitionIssue {project_id:r.get(0)?,source_path:r.get(1)?,error:r.get(2)?}))?.collect::<std::result::Result<Vec<_>,_>>()?);
    }
    issues.sort_by(|a, b| a.source_path.cmp(&b.source_path));
    let repository_paths = db.prepare("SELECT r.repository_id,r.path FROM repository_paths r JOIN projects p ON p.id=r.project_id WHERE r.project_id=? AND p.valid=1 AND EXISTS (SELECT 1 FROM json_each(p.body,'$.repositories') WHERE json_extract(value,'$.id')=r.repository_id) ORDER BY r.repository_id")?
        .query_map([project], |r|Ok((r.get(0)?,r.get(1)?)))?.collect::<std::result::Result<_,_>>()?;
    let tools = db.prepare("SELECT id,project_id,plugin_id,source_path,source_hash,error,body FROM tools WHERE project_id=? ORDER BY source_path LIMIT 512")?
        .query_map([project], indexed)?.collect::<std::result::Result<_,_>>()?;
    let skills = db.prepare("SELECT id,project_id,plugin_id,source_path,source_hash,error,body FROM project_skills WHERE project_id=? ORDER BY source_path LIMIT 512")?
        .query_map([project], indexed)?.collect::<std::result::Result<_,_>>()?;
    let mut catalog = ProjectFileCatalog {
        resource_choices: vec![],
        repository_users: Default::default(),
        skill_choices: vec![],
        tool_choices: vec![],
        tools,
        skills,
        projects,
        resources,
        plugins,
        automations,
        issues,
        repository_paths,
    };
    catalog.derive_relationships();
    Ok(catalog)
}

const TABLES: &[&str] = &[
    "projects",
    "resources",
    "plugins",
    "tools",
    "automations",
    "resource_types",
    "project_skills",
];

pub(crate) fn save_definition(
    db: &mut Connection,
    profile: &Path,
    project: &str,
    path: &str,
    bytes: &[u8],
    expected_hash: Option<&str>,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<String> {
    uuid::Uuid::parse_str(project).map_err(|_| "Invalid project ID")?;
    let root = profile.join("projects").join(project);
    files::managed_path(profile, &format!("projects/{project}/project.json"), true)?;
    let globals = skills.iter().map(|s| format!("global:{}", s.id)).collect();
    files::validate_write(&root, path, bytes, &globals)?;
    // A host edit can carry the existing schedule across presentation and
    // inference settings only. Predict the exact new fingerprint from the
    // approved snapshot. Refresh still checks every file and binding.
    let mut carry = None;
    if let Some(previous) = expected_hash
        && path.starts_with("automations/")
        && let Ok(definition) = parse::<AutomationDefinition>(path, bytes)
        && path == format!("automations/{}/automation.json", definition.id)
        && matches!(definition.execution, DefinitionExecution::Agent { .. })
        && let Ok(mut inputs) = execution_inputs(db, profile, &definition.id, skills)
        && inputs["projectId"] == project
        && inputs["files"][path] == previous
        && inputs["automation"]["execution"]["kind"] == "agent"
    {
        let updated = serde_json::to_value(&definition)?;
        let old_hash = hash(&serde_json::to_vec(&inputs)?);
        inputs["automation"]["name"] = updated["name"].clone();
        for field in ["model", "reasoningLevel"] {
            inputs["automation"]["execution"][field] = updated["execution"][field].clone();
            inputs["execution"][field] = updated["execution"][field].clone();
        }
        if inputs["automation"] == updated {
            inputs["files"][path] = json!(hash(bytes));
            carry = Some((definition.id, old_hash, hash(&serde_json::to_vec(&inputs)?)));
        }
    }
    let saved = files::write(&root, path, bytes, expected_hash)?;
    if let Some((id, old, new)) = carry {
        db.execute("UPDATE automation_state SET approved_hash=? WHERE automation_id=? AND enabled=1 AND inputs_changed=0 AND approved_hash=?", params![new,id,old])?;
    }
    refresh(db, profile, skills)?;
    Ok(saved)
}

/// The host saves membership and machine-local bindings in one operation. Validate
/// all folders before writing the definition; never publish a half-added folder
/// because a later renderer request failed.
pub(crate) fn save_project(
    db: &mut Connection,
    profile: &Path,
    definition: &ProjectDefinition,
    expected_hash: Option<&str>,
    paths: BTreeMap<String, String>,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<String> {
    uuid::Uuid::parse_str(&definition.id)?;
    let root = profile.join("projects").join(&definition.id);
    let original = match files::read(&root, "project.json", MANIFEST_LIMIT) {
        Ok(bytes) => Some(bytes),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    let original_hash = original.as_deref().map(hash);
    if original_hash.as_deref() != expected_hash {
        return Err("Project changed; reload before saving (expected hash conflict)".into());
    }
    let mut bindings = db
        .prepare("SELECT repository_id,path FROM repository_paths WHERE project_id=?")?
        .query_map([&definition.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
    let previous_count = bindings.len();
    bindings.retain(|id, _| definition.repositories.iter().any(|r| &r.id == id));
    let mut changed = bindings.len() != previous_count;
    for (id, path) in paths {
        if definition.archived || !definition.repositories.iter().any(|r| r.id == id) {
            return Err("Repository is not declared in this project".into());
        }
        let path = Path::new(&path).canonicalize()?;
        if !path.is_dir() {
            return Err("Repository path must be a directory".into());
        }
        let path = path.to_string_lossy().into_owned();
        changed |= bindings.get(&id) != Some(&path);
        bindings.insert(id, path);
    }
    if bindings.values().collect::<BTreeSet<_>>().len() != bindings.len() {
        return Err("This folder is already linked to the project".into());
    }
    let unchanged = original
        .as_deref()
        .map(|bytes| parse::<ProjectDefinition>("project.json", bytes))
        .transpose()?
        .as_ref()
        == Some(definition);
    let source_hash = if unchanged {
        original_hash.ok_or("Project file missing")?
    } else {
        save_definition(
            db,
            profile,
            &definition.id,
            "project.json",
            &serde_json::to_vec_pretty(definition)?,
            expected_hash,
            skills,
        )?
    };
    if !changed {
        return Ok(source_hash);
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM repository_paths WHERE project_id=?",
        [&definition.id],
    )?;
    for (id, path) in bindings {
        tx.execute(
            "INSERT INTO repository_paths VALUES(?,?,?)",
            params![definition.id, id, path],
        )?;
    }
    tx.execute("UPDATE automation_state SET enabled=0,next_due_at=NULL,inputs_changed=1,error='Repository location changed. Review before running.' WHERE automation_id IN (SELECT id FROM automations WHERE project_id=?)",[&definition.id])?;
    tx.commit()?;
    Ok(source_hash)
}

#[derive(Clone, Copy)]
pub(crate) enum Approval<'a> {
    Automation(&'a str),
    Plugin(&'a str),
}

/// Approval consumes one verified capture; the caller's transaction makes a
/// library and all of its automation approvals visible together.
pub(crate) fn approve(
    db: &rusqlite::Transaction<'_>,
    profile: &Path,
    approval: Approval<'_>,
    expected_inputs_hash: &str,
    enable: bool,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<()> {
    let capture = || match approval {
        Approval::Automation(id) => execution_inputs(db, profile, id, skills),
        Approval::Plugin(id) => plugin_inputs(db, profile, id, skills),
    };
    let inputs = capture()?;
    if hash(&serde_json::to_vec(&inputs)?) != expected_inputs_hash {
        return Err("Execution inputs changed since review. Review again before approving.".into());
    }
    let snapshots: Vec<(&str, &Value)> = match approval {
        Approval::Automation(id) => vec![(id, &inputs)],
        Approval::Plugin(_) => inputs["automations"]
            .as_object()
            .ok_or("Plugin automations missing")?
            .iter()
            .map(|(id, snapshot)| (id.as_str(), snapshot))
            .collect(),
    };
    let now = crate::project_store::now();
    for (id, snapshot) in snapshots {
        let trigger: Trigger = serde_json::from_value(snapshot["automation"]["trigger"].clone())?;
        let enabled = enable
            && (matches!(approval, Approval::Automation(_)) || !matches!(trigger, Trigger::Manual));
        let next = if enabled {
            Some(
                trigger
                    .next_after(now)?
                    .ok_or("Choose a schedule before enabling")?,
            )
        } else {
            None
        };
        let fingerprint = hash(&serde_json::to_vec(snapshot)?);
        db.execute("INSERT INTO automation_state(automation_id,enabled,next_due_at,approved_hash,approved_at,inputs_changed,error) VALUES(?,?,?,?,?,0,NULL) ON CONFLICT(automation_id) DO UPDATE SET enabled=excluded.enabled,next_due_at=excluded.next_due_at,approved_hash=excluded.approved_hash,approved_at=excluded.approved_at,inputs_changed=0,error=NULL", params![id,enabled,next,fingerprint,now])?;
    }
    if let Approval::Plugin(id) = approval {
        if capture()? != inputs {
            return Err("Plugin inputs changed while approving".into());
        }
        db.execute("INSERT INTO plugin_state(plugin_id,approved_hash,approved_at,approved_inputs) VALUES(?,?,?,?) ON CONFLICT(plugin_id) DO UPDATE SET approved_hash=excluded.approved_hash,approved_at=excluded.approved_at,approved_inputs=excluded.approved_inputs",params![id,expected_inputs_hash,now,inputs.to_string()])?;
    }
    Ok(())
}

pub(crate) fn disable_automation(db: &Connection, automation: &str) -> Result<()> {
    if db.execute(
        "UPDATE automation_state SET enabled=0,next_due_at=NULL WHERE automation_id=?",
        [automation],
    )? != 1
    {
        return Err("Automation not found".into());
    }
    Ok(())
}

pub(crate) fn approved_inputs(
    db: &Connection,
    profile: &Path,
    automation: &str,
    scheduled: bool,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<Value> {
    let (enabled, approved, changed): (bool, Option<String>, bool) = db.query_row(
        "SELECT enabled,approved_hash,inputs_changed FROM automation_state WHERE automation_id=?",
        [automation],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if scheduled && !enabled {
        return Err("Schedule is off".into());
    }
    let captured = execution_inputs(db, profile, automation, skills);
    let error = match &captured {
        Ok(inputs)
            if !changed
                && approved.as_deref() == Some(hash(&serde_json::to_vec(inputs)?).as_str()) =>
        {
            return captured;
        }
        Ok(_) => "Execution inputs changed or need approval. Review before running.".to_string(),
        Err(error) => error.to_string(),
    };
    db.execute("UPDATE automation_state SET enabled=0,next_due_at=NULL,inputs_changed=1,error=? WHERE automation_id=?", params![error,automation])?;
    Err(error.into())
}

pub(crate) fn create_schema(db: &Connection) -> Result<()> {
    for table in TABLES {
        db.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table}(
            id TEXT PRIMARY KEY,project_id TEXT NOT NULL,plugin_id TEXT,
            source_path TEXT NOT NULL,source_hash TEXT,valid INTEGER NOT NULL,error TEXT,
            body TEXT CHECK(body IS NULL OR json_valid(body)),
            UNIQUE(project_id,source_path));
            CREATE INDEX IF NOT EXISTS {table}_project ON {table}(project_id,valid);"
        ))?;
    }
    db.execute_batch("CREATE TABLE IF NOT EXISTS automation_state(
        automation_id TEXT PRIMARY KEY,enabled INTEGER NOT NULL DEFAULT 0,
        next_due_at INTEGER,approved_hash TEXT,approved_at INTEGER,
        inputs_changed INTEGER NOT NULL DEFAULT 0,error TEXT);
        CREATE TABLE IF NOT EXISTS project_proposals(
            message_id TEXT PRIMARY KEY,command_hash TEXT NOT NULL,project_id TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('applying','saved','declined')),
            output_hash TEXT,entity_id TEXT);
        CREATE TABLE IF NOT EXISTS plugin_state(plugin_id TEXT PRIMARY KEY,approved_hash TEXT,approved_at INTEGER);
        CREATE TABLE IF NOT EXISTS repository_paths(project_id TEXT NOT NULL,repository_id TEXT NOT NULL,path TEXT NOT NULL,PRIMARY KEY(project_id,repository_id));
        CREATE TABLE IF NOT EXISTS definition_errors(project_id TEXT NOT NULL,source_path TEXT NOT NULL,error TEXT NOT NULL,PRIMARY KEY(project_id,source_path));")?;
    let has_edit: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('project_proposals') WHERE name='accepted_command')", [], |r|r.get(0))?;
    if !has_edit {
        db.execute_batch("ALTER TABLE project_proposals ADD COLUMN accepted_command TEXT CHECK(accepted_command IS NULL OR json_valid(accepted_command))")?;
    }
    let has_snapshot: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('plugin_state') WHERE name='approved_inputs')", [], |r|r.get(0))?;
    if !has_snapshot {
        db.execute_batch("ALTER TABLE plugin_state ADD COLUMN approved_inputs TEXT CHECK(approved_inputs IS NULL OR json_valid(approved_inputs))")?;
    }
    Ok(())
}

pub(crate) fn execution_inputs(
    db: &Connection,
    profile: &Path,
    automation: &str,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<Value> {
    let project: String = db.query_row(
        "SELECT project_id FROM automations WHERE id=? AND valid=1",
        [automation],
        |r| r.get(0),
    )?;
    let capture = InputCapture::new(profile, &project, skills)?;
    let snapshot = capture.execution(db, automation)?;
    capture.verify()?;
    Ok(snapshot)
}

/// One review owns one scanned definition snapshot. Package hashes are shared
/// only inside this capture, then checked again before the snapshot is returned.
struct InputCapture<'a> {
    profile: &'a Path,
    project: &'a str,
    skills: &'a [inferay_core::prompts::Prompt],
    root: std::path::PathBuf,
    scanned: Vec<files::IndexedFile>,
    packages: std::cell::RefCell<BTreeMap<String, BTreeMap<String, String>>>,
    inputs: std::cell::RefCell<BTreeMap<String, String>>,
}
impl<'a> InputCapture<'a> {
    fn new(
        profile: &'a Path,
        project: &'a str,
        skills: &'a [inferay_core::prompts::Prompt],
    ) -> Result<Self> {
        let root = profile.canonicalize()?.join("projects").join(project);
        let globals = skills.iter().map(|s| format!("global:{}", s.id)).collect();
        let scanned = files::scan(&root, &globals)?;
        Ok(Self {
            profile,
            project,
            skills,
            root,
            scanned,
            packages: Default::default(),
            inputs: Default::default(),
        })
    }

    fn package(&self, prefix: &str) -> Result<BTreeMap<String, String>> {
        let mut packages = self.packages.borrow_mut();
        if let Some(package) = packages.get(prefix) {
            return Ok(package.clone());
        }
        let package = files::package_files(&self.root, prefix)?;
        let directory = format!("{prefix}/");
        for entry in self
            .scanned
            .iter()
            .filter(|entry| entry.path.starts_with(&directory))
        {
            if entry.hash.as_ref() != package.get(&entry.path) {
                return Err(format!(
                    "Definition changed while capturing execution inputs: {}",
                    entry.path
                )
                .into());
            }
        }
        packages.insert(prefix.into(), package.clone());
        Ok(package)
    }

    fn verify(&self) -> Result<()> {
        let packages = self.packages.borrow();
        for (prefix, package) in packages.iter() {
            if files::package_files(&self.root, prefix)? != *package {
                return Err("Plugin files changed while capturing execution inputs".into());
            }
        }
        // Package verification already reads every package member. Only project
        // and resource inputs need an additional read.
        for (path, expected) in self.inputs.borrow().iter() {
            if !packages.values().any(|package| package.contains_key(path))
                && hash(&files::read(&self.root, path, PLUGIN_BYTE_LIMIT)?) != *expected
            {
                return Err(format!("Execution input changed while reading: {path}").into());
            }
        }
        Ok(())
    }

    fn execution(&self, db: &Connection, automation: &str) -> Result<Value> {
        let path: String = db.query_row(
            "SELECT source_path FROM automations WHERE id=? AND project_id=? AND valid=1",
            params![automation, self.project],
            |row| row.get(0),
        )?;
        let Self {
            root,
            project,
            skills,
            profile,
            scanned,
            ..
        } = self;
        let entry = scanned
            .iter()
            .find(|e| e.path == path)
            .ok_or("Automation file is missing")?;
        if let Some(error) = &entry.error {
            return Err(error.clone().into());
        }
        let Some(DefinitionFile::Automation(definition)) = &entry.definition else {
            return Err("Automation file is invalid".into());
        };
        if definition.id != automation || definition.archived {
            return Err("Automation identity changed or was archived".into());
        }
        let project_entry = scanned
            .iter()
            .find(|e| e.path == "project.json")
            .ok_or("Project file is missing")?;
        let Some(DefinitionFile::Project(project_definition)) = &project_entry.definition else {
            return Err("Project file is invalid".into());
        };
        if project_definition.archived || project_definition.id != *project {
            return Err("Project identity changed or was archived".into());
        }
        let prefix = path.split('/').take(2).collect::<Vec<_>>().join("/");
        let mut inputs = self.package(&prefix)?;
        inputs.insert(
            "project.json".into(),
            project_entry.hash.clone().ok_or("Project hash missing")?,
        );
        let mut granted_tools = BTreeMap::new();
        let mut selected_skills = BTreeMap::new();
        let mut skill_context = Vec::new();
        let mut resource_context = Vec::new();
        let mut repositories = BTreeMap::new();
        if let DefinitionExecution::Agent {
            skills: selected,
            tools: grants,
            resources,
            repositories: selected_repositories,
            working_directory,
            ..
        } = &definition.execution
        {
            for grant in grants {
                let owner = scanned.iter().find(|entry| matches!(&entry.definition, Some(DefinitionFile::Plugin(plugin)) if plugin.id == grant.plugin_id)).ok_or("Granted tool library is missing")?;
                let owner_prefix = owner
                    .path
                    .strip_suffix("/plugin.json")
                    .ok_or("Invalid library path")?;
                let Some(DefinitionFile::Plugin(plugin)) = &owner.definition else {
                    unreachable!()
                };
                if !plugin.may.is_subset(&definition.may) {
                    return Err(format!(
                        "Granted tool library {} requires permissions absent from this automation",
                        plugin.name
                    )
                    .into());
                }
                if let Some(entry) = scanned.iter().find(|entry| {
                    entry.path.starts_with(&format!("{owner_prefix}/")) && entry.error.is_some()
                }) {
                    return Err(format!(
                        "Granted library needs repair: {}",
                        entry.error.as_deref().unwrap()
                    )
                    .into());
                }
                let entry = scanned.iter().find(|entry| entry.path.starts_with(&format!("{owner_prefix}/tools/")) && matches!(&entry.definition, Some(DefinitionFile::Tool(tool)) if tool.id == grant.tool_id)).ok_or("Granted tool is missing")?;
                let Some(DefinitionFile::Tool(tool)) = &entry.definition else {
                    unreachable!()
                };
                if tool.effect_handler.is_some() {
                    return Err("Effect handlers require delivery approval and cannot be granted as ordinary automation tools".into());
                }
                let package = self.package(owner_prefix)?;
                let directory = entry
                    .path
                    .strip_suffix("/tool.json")
                    .ok_or("Invalid tool path")?
                    .to_owned();
                let (entrypoint, working_directory, entrypoint_hash) =
                    crate::project_packs::resolve(
                        db,
                        root,
                        project_definition,
                        tool,
                        &directory,
                        &mut repositories,
                    )?;
                granted_tools.insert(
                    grant.key(),
                    crate::project_tools::CapturedTool {
                        grant: grant.clone(),
                        definition: tool.clone(),
                        directory,
                        entrypoint,
                        working_directory,
                        entrypoint_hash,
                    },
                );
                inputs.extend(package);
            }
            for id in resources {
                let entry = scanned
                .iter()
                .find(|e| matches!(&e.definition, Some(DefinitionFile::Resource(r)) if &r.id == id))
                .ok_or("Selected resource is missing")?;
                if let Some(error) = &entry.error {
                    return Err(error.clone().into());
                }
                if matches!(&entry.definition, Some(DefinitionFile::Resource(resource)) if resource.archived)
                {
                    return Err(format!("Selected resource {id} is archived").into());
                }
                inputs.insert(
                    entry.path.clone(),
                    entry.hash.clone().ok_or("Resource hash missing")?,
                );
                if let Some(DefinitionFile::Resource(resource)) = &entry.definition {
                    resource_context.push(resource.clone());
                }
            }
            for id in selected {
                if let Some(global) = id.strip_prefix("global:") {
                    let skill = skills
                        .iter()
                        .find(|s| s.id == global)
                        .ok_or("Selected global skill is missing")?;
                    selected_skills.insert(id.clone(), hash(&serde_json::to_vec(skill)?));
                    skill_context.push(
                        json!({"id":id,"name":skill.name,"instructions":skill.prompt_template}),
                    );
                } else if let Some(reference) = id.strip_prefix("plugin:") {
                    let (plugin_id, skill_id) = reference
                        .split_once(':')
                        .ok_or("Invalid plugin skill reference")?;
                    let owner = scanned.iter().find(|entry| matches!(&entry.definition, Some(DefinitionFile::Plugin(plugin)) if plugin.id == plugin_id)).ok_or("Selected skill library is missing")?;
                    let owner_prefix = owner
                        .path
                        .strip_suffix("/plugin.json")
                        .ok_or("Invalid skill library path")?;
                    if scanned.iter().any(|entry| {
                        entry.path.starts_with(&format!("{owner_prefix}/")) && entry.error.is_some()
                    }) {
                        return Err("Selected skill library needs repair".into());
                    }
                    let skill = scanned
                        .iter()
                        .find_map(|entry| {
                            if !entry.path.starts_with(&format!("{owner_prefix}/skills/")) {
                                return None;
                            }
                            match &entry.definition {
                                Some(DefinitionFile::Skill(skill)) if skill.id == skill_id => {
                                    Some(skill)
                                }
                                _ => None,
                            }
                        })
                        .ok_or("Selected library skill is missing")?;
                    let package = self.package(owner_prefix)?;
                    inputs.extend(package);
                    skill_context
                        .push(json!({"id":id,"name":skill.name,"instructions":skill.instructions}));
                } else {
                    let skill = scanned
                        .iter()
                        .find_map(|entry| {
                            if entry.path.starts_with(&format!("{prefix}/skills/"))
                                && let Some(DefinitionFile::Skill(skill)) = &entry.definition
                                && &skill.id == id
                            {
                                return Some(skill);
                            }
                            None
                        })
                        .ok_or("Selected plugin skill is missing")?;
                    skill_context.push(serde_json::to_value(skill)?);
                }
            }
            let mut ids: BTreeSet<_> = selected_repositories.iter().collect();
            if let DefinitionDirectory::Repository { id } = working_directory {
                ids.insert(id);
            }
            for id in ids {
                let path: String = db
                    .query_row(
                        "SELECT path FROM repository_paths WHERE project_id=? AND repository_id=?",
                        params![project, id],
                        |r| r.get(0),
                    )
                    .map_err(|_| format!("Repository {id} is not linked on this machine"))?;
                let path = Path::new(&path)
                    .canonicalize()
                    .map_err(|_| format!("Repository {id} is unavailable"))?;
                if !path.is_dir() {
                    return Err(format!("Repository {id} is not a directory").into());
                }
                repositories.insert(id.clone(), path.to_string_lossy().into_owned());
            }
        }
        self.inputs.borrow_mut().extend(inputs.clone());
        let mut snapshot = json!({"projectId":project,"automation":definition,"files":inputs,"globalSkills":selected_skills,"repositoryPaths":repositories,"projectInstructions":project_definition.instructions,"resources":resource_context,"skills":skill_context,"tools":granted_tools});
        use inferay_core::projects::{LocalTool, ProjectExecution, ProjectPath};
        if matches!(definition.execution, DefinitionExecution::Agent { .. }) {
            // Access now follows ordinary local chat policy. Old restricted-run
            // approvals must not silently authorize the changed execution mode.
            snapshot["agentRuntime"] = json!("local-chat/1");
        }
        let execution = match &definition.execution {
            DefinitionExecution::Agent {
                provider,
                model,
                reasoning_level,
                instructions,
                skills,
                resources,
                working_directory,
                timeout_seconds,
                ..
            } => {
                let directory = match working_directory {
                    DefinitionDirectory::Repository { id } => ProjectPath::External {
                        path: repositories
                            .get(id)
                            .ok_or("Repository binding missing")?
                            .clone(),
                    },
                    DefinitionDirectory::Project { path } => {
                        ProjectPath::Project { path: path.clone() }
                    }
                    DefinitionDirectory::Plugin { path } => ProjectPath::Project {
                        path: if path == "." {
                            prefix.clone()
                        } else {
                            format!("{prefix}/{path}")
                        },
                    },
                };
                crate::project_store::resolve_path(root, &directory)?;
                ProjectExecution::Agent {
                    instructions: instructions.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    reasoning_level: reasoning_level.clone(),
                    skill_ids: skills.clone(),
                    resource_ids: resources.clone(),
                    working_directory: directory,
                    timeout_seconds: *timeout_seconds,
                }
            }
            DefinitionExecution::Tool { tool, input } => {
                let directory = format!("{prefix}/tools/{tool}");
                let entry = scanned
                    .iter()
                    .find(|entry| entry.path == format!("{directory}/tool.json"))
                    .ok_or("Selected tool is missing")?;
                let Some(DefinitionFile::Tool(tool)) = &entry.definition else {
                    return Err("Selected tool is invalid".into());
                };
                if tool.effect_handler.is_some() {
                    return Err("Effect handlers require delivery approval and cannot run as ordinary automation tools".into());
                }
                inferay_core::projects::validate_json(&tool.input_schema, input)?;
                let (entrypoint, working_directory, entrypoint_hash) =
                    crate::project_packs::resolve(
                        db,
                        root,
                        project_definition,
                        tool,
                        &directory,
                        &mut repositories,
                    )?;
                let path = crate::project_store::resolve_path(root, &entrypoint)?;
                snapshot["entrypointHash"] = json!(entrypoint_hash);
                snapshot["entrypoint"] = json!(path);
                snapshot["tool"] = serde_json::to_value(LocalTool {
                    interface: tool.interface.clone(),
                    program: tool.program.clone(),
                    entrypoint,
                    arguments: tool.interface.arguments(
                        &tool.args,
                        input,
                        &path.to_string_lossy(),
                    )?,
                    working_directory,
                    timeout_seconds: tool.timeout_seconds,
                    input_schema: tool.input_schema.clone(),
                    output_schema: tool.output_schema.clone(),
                })?;
                ProjectExecution::Tool {
                    tool_id: tool.id.clone(),
                    input: input.clone(),
                }
            }
        };
        let mut requirements = BTreeSet::new();
        let mut connections = BTreeMap::new();
        let mut connection_tool_names = BTreeMap::new();
        let mut connection_requests = BTreeMap::new();
        let mut selected_tools: BTreeSet<String> = granted_tools
            .values()
            .map(|grant| format!("{}/tool.json", grant.directory))
            .collect();
        if let DefinitionExecution::Tool { tool, .. } = &definition.execution {
            selected_tools.insert(format!("{prefix}/tools/{tool}/tool.json"));
        }
        for entry in scanned {
            match &entry.definition {
                Some(DefinitionFile::Plugin(plugin))
                    if entry.path == format!("{prefix}/plugin.json")
                        || granted_tools
                            .values()
                            .any(|tool| tool.grant.plugin_id == plugin.id) =>
                {
                    requirements.extend(plugin.requires.iter().cloned());
                }
                Some(DefinitionFile::Tool(tool)) if selected_tools.contains(&entry.path) => {
                    requirements.extend(tool.requires.iter().cloned());
                    if !tool.connections.is_empty() {
                        connections.insert(
                            tool.id.clone(),
                            tool.connections
                                .iter()
                                .map(|(alias, connection)| (alias.clone(), connection.id.clone()))
                                .collect(),
                        );
                        connection_tool_names.insert(tool.id.clone(), tool.name.clone());
                        connection_requests.insert(tool.id.clone(), tool.connections.clone());
                    }
                }
                _ => {}
            }
        }
        if !connections.is_empty() {
            snapshot["connectionToolNames"] = json!(connection_tool_names);
            snapshot["connectionRequests"] = json!(connection_requests);
            snapshot["connections"] = serde_json::to_value(
                crate::connections::Store::open(profile)?.capture(project, &connections)?,
            )?;
        }
        let project_path = root.to_string_lossy().into_owned();
        let git_metadata = crate::automation_sandbox::git_metadata_directories(
            repositories.values().chain(std::iter::once(&project_path)),
        )?;
        if !git_metadata.is_empty() {
            snapshot["gitMetadataPaths"] = serde_json::to_value(git_metadata)?;
        }
        let git_writes = crate::automation_sandbox::AutomationSandbox::new(
            &definition.may,
            &json!(repositories),
            root,
        )
        .git_write_paths()?;
        if !git_writes.is_empty() {
            snapshot["gitWritePaths"] = serde_json::to_value(git_writes)?;
        }
        snapshot["repositoryPaths"] = json!(repositories);
        snapshot["requirements"] = json!(requirements);
        snapshot["execution"] = serde_json::to_value(execution)?;
        Ok(snapshot)
    }
}

pub(crate) fn plugin_inputs(
    db: &Connection,
    profile: &Path,
    id: &str,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<Value> {
    let (project, path): (String, String) = db.query_row(
        "SELECT project_id,source_path FROM plugins WHERE id=? AND valid=1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let capture = InputCapture::new(profile, &project, skills)?;
    let root = &capture.root;
    let scanned = &capture.scanned;
    let prefix = path
        .strip_suffix("/plugin.json")
        .ok_or("Invalid plugin path")?;
    for entry in scanned {
        if (entry.path == "project.json" || entry.path.starts_with(&format!("{prefix}/")))
            && entry.error.is_some()
        {
            return Err(format!("{}: {}", entry.path, entry.error.as_deref().unwrap()).into());
        }
    }
    let project_bytes = files::read(root, "project.json", MANIFEST_LIMIT)?;
    let project_definition: ProjectDefinition = parse("project.json", &project_bytes)?;
    if project_definition.id != project || project_definition.archived {
        return Err("Project changed or archived".into());
    }
    let package = capture.package(prefix)?;
    let mut contents = BTreeMap::<String, Option<String>>::new();
    for (path, expected) in &package {
        let bytes = files::read(root, path, PLUGIN_BYTE_LIMIT)?;
        if hash(&bytes) != *expected {
            return Err("Plugin changed during review".into());
        }
        contents.insert(
            path.clone(),
            if bytes.len() <= ENTRYPOINT_LIMIT {
                String::from_utf8(bytes).ok()
            } else {
                None
            },
        );
    }
    let manifest: PluginDefinition =
        parse("plugin.json", &files::read(root, &path, MANIFEST_LIMIT)?)?;
    if manifest.id != id {
        return Err("Plugin identity changed".into());
    }
    let mut automations = BTreeMap::new();
    for entry in scanned {
        if entry.path.starts_with(&format!("{prefix}/"))
            && let Some(DefinitionFile::Automation(automation)) = &entry.definition
            && !automation.archived
        {
            automations.insert(
                automation.id.clone(),
                capture.execution(db, &automation.id)?,
            );
        }
    }
    capture.verify()?;
    if files::read(root, "project.json", MANIFEST_LIMIT)? != project_bytes {
        return Err("Plugin or project changed during review".into());
    }
    Ok(
        json!({"plugin":manifest,"projectHash":hash(&project_bytes),"files":package,"contents":contents,"automations":automations}),
    )
}

fn take_text(value: &mut Value) -> Option<String> {
    match value.take() {
        Value::String(text) => Some(text),
        _ => None,
    }
}

pub(crate) fn review_plugin(
    db: &Connection,
    profile: &Path,
    id: &str,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<PluginReview> {
    let mut inputs = plugin_inputs(db, profile, id, skills)?;
    let inputs_hash = hash(&serde_json::to_vec(&inputs)?);
    let manifest: PluginDefinition = serde_json::from_value(inputs["plugin"].take())?;
    let mut automations = Vec::new();
    let mut git_write_paths = BTreeSet::new();
    let mut connection_access = BTreeMap::new();
    for snapshot in inputs["automations"]
        .as_object_mut()
        .ok_or("Plugin automations missing")?
        .values_mut()
    {
        git_write_paths.extend(
            snapshot["gitWritePaths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
        for access in inferay_core::connections::ConnectionAccess::from_snapshot(snapshot)? {
            connection_access.insert(
                (
                    access.tool_id.clone(),
                    access.alias.clone(),
                    access.connection.revision.clone(),
                ),
                access,
            );
        }
        automations.push(serde_json::from_value(snapshot["automation"].take())?);
    }
    let previous: Option<String> = db
        .query_row(
            "SELECT approved_inputs FROM plugin_state WHERE plugin_id=?",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let mut previous: Value = previous
        .map(|text| serde_json::from_str(&text))
        .transpose()?
        .unwrap_or(Value::Null);
    let paths: BTreeSet<_> = inputs["files"]
        .as_object()
        .into_iter()
        .flat_map(|files| files.keys())
        .chain(
            previous["files"]
                .as_object()
                .into_iter()
                .flat_map(|files| files.keys()),
        )
        .cloned()
        .collect();
    let files = paths
        .into_iter()
        .map(|path| PluginReviewFile {
            hash: take_text(&mut inputs["files"][&path]),
            previous_hash: take_text(&mut previous["files"][&path]),
            content: take_text(&mut inputs["contents"][&path]),
            previous_content: take_text(&mut previous["contents"][&path]),
            path,
        })
        .collect();
    Ok(PluginReview {
        connections: connection_access.into_values().collect(),
        git_write_paths: git_write_paths.into_iter().collect(),
        id: id.into(),
        name: manifest.name,
        inputs_hash,
        permissions: manifest.may,
        automations,
        files,
    })
}

// Preserve unchanged rows, including invalid definitions. REPLACE also handles an
// ID moving to a different source path; local approval/history tables are separate.
fn index_definition(
    db: &Connection,
    table: &str,
    id: &str,
    project: &str,
    plugin: Option<&String>,
    entry: &files::IndexedFile,
) -> Result<()> {
    let body = entry
        .definition
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    db.prepare_cached(&format!("INSERT OR REPLACE INTO {table}(id,project_id,plugin_id,source_path,source_hash,valid,error,body)
        SELECT ?1,?2,?3,?4,?5,?6,?7,?8 WHERE NOT EXISTS (
        SELECT 1 FROM {table} WHERE id=?1 AND project_id=?2 AND plugin_id IS ?3
        AND source_path=?4 AND source_hash IS ?5 AND valid=?6 AND error IS ?7 AND body IS ?8)"))?
        .execute(params![id,project,plugin,entry.path,entry.hash,entry.error.is_none(),entry.error,body])?;
    Ok(())
}

pub(crate) fn refresh(
    db: &mut Connection,
    profile: &Path,
    skills: &[inferay_core::prompts::Prompt],
) -> Result<()> {
    let globals = skills.iter().map(|s| format!("global:{}", s.id)).collect();
    let directory = profile.join("projects");
    fs::create_dir_all(&directory)?;
    if fs::symlink_metadata(&directory)?.file_type().is_symlink() {
        return Err("Projects directory cannot be a symlink".into());
    }
    let mut projects = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "Project directory is not UTF-8")?;
        if name.starts_with('.') {
            continue;
        }
        if projects.len() >= 256 {
            return Err("Profile exceeds 256 project directories".into());
        }
        if uuid::Uuid::parse_str(&name).is_err() {
            continue;
        }
        projects.push((name, entry.path()));
    }
    projects.sort_by(|a, b| a.0.cmp(&b.0));
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut seen: BTreeMap<_, BTreeSet<String>> = TABLES
        .iter()
        .map(|table| (*table, BTreeSet::new()))
        .collect();
    let mut seen_errors = BTreeSet::new();
    for (project_id, root) in projects {
        let scanned = match files::scan(&root, &globals) {
            Ok(scanned) => scanned,
            Err(error) => {
                index_definition(
                    &tx,
                    "projects",
                    &project_id,
                    &project_id,
                    None,
                    &files::IndexedFile {
                        path: "project.json".into(),
                        hash: None,
                        definition: None,
                        error: Some(error.to_string()),
                    },
                )?;
                seen.get_mut("projects").unwrap().insert(project_id);
                continue;
            }
        };
        let plugins: BTreeMap<String, String> = scanned
            .iter()
            .filter_map(|entry| match &entry.definition {
                Some(DefinitionFile::Plugin(plugin)) => Some((
                    entry.path.rsplit_once('/').unwrap().0.into(),
                    plugin.id.clone(),
                )),
                _ => None,
            })
            .collect();
        for entry in scanned {
            let Some(table) = files::definition_table(&entry.path) else {
                if let Some(error) = entry.error {
                    tx.prepare_cached("INSERT INTO definition_errors VALUES(?1,?2,?3) ON CONFLICT(project_id,source_path) DO UPDATE SET error=excluded.error WHERE definition_errors.error IS NOT excluded.error")?
                        .execute(params![project_id, entry.path, error])?;
                    seen_errors.insert((project_id.clone(), entry.path));
                }
                continue;
            };
            let owner = entry.path.split('/').take(2).collect::<Vec<_>>().join("/");
            let plugin_id = plugins.get(&owner);
            let id = if let Some(definition) = &entry.definition {
                match definition {
                    DefinitionFile::Project(_) => project_id.clone(),
                    DefinitionFile::Skill(_) | DefinitionFile::Tool(_) => format!(
                        "{}/{}",
                        plugin_id.map(String::as_str).unwrap_or(&owner),
                        definition.id()
                    ),
                    DefinitionFile::ResourceType(_) => format!(
                        "{}/{}",
                        plugin_id.map(String::as_str).unwrap_or(&owner),
                        entry.path.rsplit('/').next().unwrap()
                    ),
                    _ => definition.id().to_owned(),
                }
            } else {
                format!(
                    "invalid:{}",
                    hash(format!("{project_id}/{}", entry.path).as_bytes())
                )
            };
            let visited = seen.get_mut(table).unwrap();
            let id = if visited.contains(&id) {
                format!(
                    "invalid:{}",
                    hash(format!("{project_id}/{}", entry.path).as_bytes())
                )
            } else {
                id
            };
            index_definition(&tx, table, &id, &project_id, plugin_id, &entry)?;
            visited.insert(id.clone());
            if table == "automations" {
                tx.execute(
                    "INSERT OR IGNORE INTO automation_state(automation_id) VALUES(?)",
                    [id],
                )?;
            }
        }
    }
    for (table, visited) in seen {
        let ids = tx
            .prepare_cached(&format!("SELECT id FROM {table}"))?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids.into_iter().filter(|id| !visited.contains(id)) {
            tx.prepare_cached(&format!("DELETE FROM {table} WHERE id=?"))?
                .execute([id])?;
        }
    }
    let errors = tx
        .prepare_cached("SELECT project_id,source_path FROM definition_errors")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (project, path) in errors.into_iter().filter(|key| !seen_errors.contains(key)) {
        tx.prepare_cached("DELETE FROM definition_errors WHERE project_id=? AND source_path=?")?
            .execute(params![project, path])?;
    }
    let approved = tx.prepare("SELECT automation_id,approved_hash FROM automation_state WHERE inputs_changed=0 AND (approved_hash IS NOT NULL OR enabled=1)")?
        .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)))?
        .collect::<std::result::Result<Vec<_>,_>>()?;
    for (id, expected) in approved {
        let current = execution_inputs(&tx, profile, &id, skills)
            .and_then(|inputs| Ok(hash(&serde_json::to_vec(&inputs)?)));
        if current.as_ref().ok() != expected.as_ref() || expected.is_none() {
            let error = current
                .err()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Execution inputs changed. Review before running.".into());
            tx.execute("UPDATE automation_state SET enabled=0,next_due_at=NULL,inputs_changed=1,error=? WHERE automation_id=?",params![error,id])?;
        }
    }
    let approved_plugins = tx
        .prepare(
            "SELECT plugin_id,approved_hash FROM plugin_state WHERE approved_hash IS NOT NULL",
        )?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (id, expected) in approved_plugins {
        let current = plugin_inputs(&tx, profile, &id, skills)
            .and_then(|inputs| Ok(hash(&serde_json::to_vec(&inputs)?)));
        if current.as_ref().ok() != Some(&expected) {
            tx.execute(
                "UPDATE plugin_state SET approved_hash=NULL WHERE plugin_id=?",
                [id],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}
#[cfg(test)]
mod tests;
