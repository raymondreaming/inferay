use inferay_core::prompts::{
    Prompt, PromptError, SkillProposalView,
    commands::{self, ChainStep},
    library::{PromptLibrary, ProposalRequest},
    merge_prompts, tools,
};
use serde_json::{Map, Value};
use std::path::PathBuf;

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub(crate) struct PromptStore {
    built_ins: Vec<Prompt>,
    db: rusqlite::Connection,
}

impl PromptStore {
    pub fn open(bundled_path: PathBuf, local_path: PathBuf) -> crate::project_store::Result<Self> {
        let root = local_path.parent().ok_or("Skills directory missing")?;
        // Refuse legacy SQL profiles before creating a skills import receipt.
        if root.join("projects.sqlite3").try_exists()? {
            let projects = rusqlite::Connection::open_with_flags(
                root.join("projects.sqlite3"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            crate::project_store::database_version(&projects)?;
        }
        std::fs::create_dir_all(root)?;
        let mut db = rusqlite::Connection::open(root.join("skills.sqlite3"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS skills(id TEXT PRIMARY KEY, body TEXT NOT NULL CHECK(json_valid(body)));
            CREATE TABLE IF NOT EXISTS migrations(name TEXT PRIMARY KEY);")?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM migrations WHERE name='global-skills-v1')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            let prompts: Vec<Prompt> =
                crate::json_file::read_existing(&local_path)?.unwrap_or_default();
            for prompt in prompts.iter().filter(|p| !p.is_built_in) {
                tx.execute(
                    "INSERT INTO skills(id,body) VALUES(?,?)",
                    rusqlite::params![prompt.id, serde_json::to_string(prompt)?],
                )?;
            }
            tx.execute("INSERT INTO migrations VALUES('global-skills-v1')", [])?;
        }
        // Editable defaults belong to the profile after the first import.
        // Merging them on every read would undo a user's deletion.
        let mut built_ins: Vec<Prompt> =
            crate::json_file::read_existing(&bundled_path)?.unwrap_or_default();
        if !built_ins.is_empty()
            && tx.execute(
                "INSERT OR IGNORE INTO migrations VALUES('editable-defaults-v1')",
                [],
            )? == 1
        {
            for prompt in built_ins.iter().filter(|p| !p.is_built_in) {
                tx.execute(
                    "INSERT INTO skills(id,body) VALUES(?,?) ON CONFLICT(id) DO NOTHING",
                    rusqlite::params![prompt.id, serde_json::to_string(prompt)?],
                )?;
            }
        }
        built_ins.retain(|p| p.is_built_in);
        tx.commit()?;
        Ok(Self { built_ins, db })
    }

    pub fn load(&self) -> Result<Vec<Prompt>, String> {
        Ok(merge_prompts(
            self.built_ins.clone(),
            crate::project_store::rows(&self.db, "SELECT body FROM skills ORDER BY id", [])
                .map_err(|error| error.to_string())?,
        ))
    }

    pub fn create(&mut self, body: &Map<String, Value>, now: u64) -> Result<Prompt, PromptError> {
        let prompt = Prompt::custom(body, now)?;
        self.change(|library| library.insert(prompt))
    }

    pub fn update(
        &mut self,
        id: &str,
        body: &Map<String, Value>,
        now: u64,
    ) -> Result<Prompt, PromptError> {
        self.change(|library| library.update(id, body, now))
    }

    pub fn delete(&mut self, id: &str) -> Result<(), PromptError> {
        self.change(|library| library.delete(id))
    }

    pub fn proposal(
        &mut self,
        proposal: &Value,
        stored: &Value,
        decision: Option<&str>,
        now: u64,
    ) -> Result<(SkillProposalView, Option<Value>), PromptError> {
        let request = ProposalRequest::new(proposal, stored, decision, now)?;
        let mut library = PromptLibrary::new(if request.needs_library() {
            self.load().map_err(storage_error)?
        } else {
            Vec::new()
        });
        let result = library.proposal(request)?;
        if result
            .1
            .as_ref()
            .is_some_and(|record| record["outcome"]["status"] == "saved")
        {
            self.save(library.prompts()).map_err(storage_error)?;
        }
        Ok(result)
    }

    pub fn expand_chat_command_chain(
        &self,
        text: &str,
        command_id: Option<&str>,
        args: Option<&str>,
    ) -> Result<Vec<ChainStep>, String> {
        Ok(commands::expand_chat_command_chain(
            &self.load()?,
            text,
            command_id,
            args,
        ))
    }

    pub fn call_tool(&self, tool: &str, args: &Value) -> Result<(Value, Option<Value>), String> {
        tools::validate_tool(tool)?;
        tools::call_tool(&self.load()?, tool, args)
    }

    fn change<T>(
        &mut self,
        apply: impl FnOnce(&mut PromptLibrary) -> Result<T, PromptError>,
    ) -> Result<T, PromptError> {
        let mut library = PromptLibrary::new(self.load().map_err(storage_error)?);
        let result = apply(&mut library)?;
        self.save(library.prompts()).map_err(storage_error)?;
        Ok(result)
    }

    fn save(&mut self, prompts: &[Prompt]) -> crate::project_store::Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM skills", [])?;
        for prompt in prompts.iter().filter(|p| !p.is_built_in) {
            tx.execute(
                "INSERT INTO skills(id,body) VALUES(?,?)",
                rusqlite::params![prompt.id, serde_json::to_string(prompt)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn storage_error(message: impl std::fmt::Display) -> PromptError {
    PromptError {
        status: 500,
        message: message.to_string(),
    }
}
