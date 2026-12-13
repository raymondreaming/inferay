use inferay_core::chat_protocol::ChatTranscriptMessage;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    any::Any,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ts_rs::TS)]
pub struct QueuedMessageInfo {
    pub id: String,
    pub text: String,
    #[serde(rename = "displayText")]
    pub display_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub images: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub execution: Option<QueuedExecution>,
    #[serde(default)]
    pub interrupted: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct QueuedExecution {
    pub provider: String,
    pub model: Option<String>,
    pub reasoning_level: Option<String>,
    #[serde(default)]
    pub account: String,
    pub cwd: PathBuf,
    pub reference_paths: Vec<PathBuf>,
    pub mcp_servers: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSessionReference {
    pub provider: String,
    pub session_id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_level: Option<String>,
    /// The provider account whose folder holds the session; empty is the default.
    #[serde(default)]
    pub account: String,
}

#[derive(Clone)]
pub struct ChatPersistence {
    path: PathBuf,
    writer: Arc<OnceLock<StoreWriter>>,
}

type StoreResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MAX_UPDATE_BYTES: usize = 32 * 1024 * 1024;

// Requests retain their order, but concurrently waiting requests share a durable
// commit. Reply only after commit succeeds: publication never outruns storage.
type StoredValue = Box<dyn Any + Send>;
type StoreOperation = Box<dyn FnOnce(&Connection) -> StoreResult<StoredValue> + Send>;
struct StoreJob {
    operation: Option<StoreOperation>,
    /// Must survive power loss once acknowledged (claims, queues, references).
    /// Streaming transcript updates are crash-safe without it and are made
    /// durable by the next durable commit.
    durable: bool,
    reply: tokio::sync::oneshot::Sender<Result<StoredValue, String>>,
}
struct StoreWriter {
    sender: Option<tokio::sync::mpsc::Sender<StoreJob>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl StoreWriter {
    fn start(path: PathBuf) -> Self {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<StoreJob>(64);
        let thread = std::thread::Builder::new()
            .name("inferay-chat-storage".into())
            .spawn(move || {
                let mut connection = None;
                while let Some(first) = receiver.blocking_recv() {
                    let mut jobs = vec![first];
                    // No timer on the quiet path. Work arriving during a commit is
                    // naturally grouped into the next transaction, up to this bound.
                    while jobs.len() < 64 {
                        let Ok(job) = receiver.try_recv() else { break };
                        jobs.push(job);
                    }
                    let result = (|| -> StoreResult<Vec<StoreResult<StoredValue>>> {
                        if connection.is_none() {
                            connection = Some(open_connection(&path)?);
                        }
                        commit_jobs(connection.as_mut().unwrap(), &mut jobs)
                    })();
                    match result {
                        Ok(results) => {
                            for (job, result) in jobs.into_iter().zip(results) {
                                let _ = job.reply.send(result.map_err(|error| error.to_string()));
                            }
                        }
                        Err(error) => {
                            let error = error.to_string();
                            for job in jobs {
                                let _ = job.reply.send(Err(error.clone()));
                            }
                        }
                    }
                }
            })
            .expect("Could not start chat storage worker");
        Self {
            sender: Some(sender),
            thread: Some(thread),
        }
    }
}
impl Drop for StoreWriter {
    fn drop(&mut self) {
        // Drain accepted jobs and close SQLite before the final store is released.
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn commit_jobs(
    connection: &mut Connection,
    jobs: &mut [StoreJob],
) -> StoreResult<Vec<StoreResult<StoredValue>>> {
    // WAL with NORMAL never corrupts the database and survives an app crash;
    // FULL also syncs the log on commit, which costs a device flush each time.
    let durable = jobs.iter().any(|job| job.durable);
    connection.pragma_update(None, "synchronous", if durable { "FULL" } else { "NORMAL" })?;
    let mut transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut results = Vec::with_capacity(jobs.len());
    for job in jobs {
        // A malformed update rolls back only its own changes. Failure of the
        // outer commit fails every acknowledgement, including successful reads.
        let savepoint = transaction.savepoint()?;
        let result = job.operation.take().unwrap()(&savepoint);
        if result.is_ok() {
            savepoint.commit()?;
        } else {
            savepoint.finish()?;
        }
        results.push(result);
    }
    transaction.commit()?;
    Ok(results)
}
fn open_connection(path: &Path) -> StoreResult<Connection> {
    std::fs::create_dir_all(path.parent().ok_or("Invalid chat database path")?)?;
    let connection = Connection::open(path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    let started = std::time::Instant::now();
    loop {
        // SQLite can bypass the busy handler during lock upgrades.
        // Only these idempotent setup statements may be replayed.
        let initialized = connection.execute_batch(
                    "PRAGMA journal_mode=WAL;
                     PRAGMA synchronous=FULL;
                     PRAGMA fullfsync=ON;
                     PRAGMA cache_size=-2048;
                     CREATE TABLE IF NOT EXISTS documents (
                         pane TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL CHECK(json_valid(body)),
                         PRIMARY KEY(pane, kind));
                     CREATE TABLE IF NOT EXISTS chat_submissions (
                         pane TEXT NOT NULL, id TEXT NOT NULL, request_hash TEXT NOT NULL,
                         owner TEXT NOT NULL, handled INTEGER NOT NULL DEFAULT 0,
                         PRIMARY KEY(pane, id));
                     CREATE TABLE IF NOT EXISTS transcripts (
                         pane TEXT PRIMARY KEY NOT NULL, epoch TEXT NOT NULL, revision TEXT NOT NULL);
                     CREATE TABLE IF NOT EXISTS retired_epochs (
                         pane TEXT NOT NULL, epoch TEXT NOT NULL, PRIMARY KEY(pane, epoch));
                     CREATE TABLE IF NOT EXISTS transcript_messages (
                         pane TEXT NOT NULL, position INTEGER NOT NULL, body TEXT NOT NULL CHECK(json_valid(body)),
                         PRIMARY KEY(pane, position));"
                    );
        match initialized {
            Ok(()) => break,
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && started.elapsed() < std::time::Duration::from_secs(5) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => {
                return Err(format!("Chat database initialization failed: {error}").into());
            }
        }
    }
    Ok(connection)
}

impl ChatPersistence {
    pub fn new(user_data_dir: PathBuf) -> Self {
        Self {
            path: user_data_dir.join("chat.sqlite3"),
            writer: Arc::default(),
        }
    }

    // SQLite owns synchronization and recovery; no operation blocks the async runtime.
    async fn transaction<T: Send + 'static>(
        &self,
        pane_id: &str,
        operation: impl FnOnce(&Connection, &str) -> StoreResult<T> + Send + 'static,
    ) -> Result<T, String> {
        self.submit(pane_id, true, operation).await
    }

    async fn submit<T: Send + 'static>(
        &self,
        pane_id: &str,
        durable: bool,
        operation: impl FnOnce(&Connection, &str) -> StoreResult<T> + Send + 'static,
    ) -> Result<T, String> {
        if pane_id.is_empty()
            || !pane_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        {
            return Err("Invalid pane id".into());
        }
        let pane_id = pane_id.to_owned();
        let writer = self
            .writer
            .get_or_init(|| StoreWriter::start(self.path.clone()));
        let (reply, received) = tokio::sync::oneshot::channel();
        writer
            .sender
            .as_ref()
            .unwrap()
            .send(StoreJob {
                operation: Some(Box::new(move |connection| {
                    operation(connection, &pane_id).map(|value| Box::new(value) as StoredValue)
                })),
                durable,
                reply,
            })
            .await
            .map_err(|_| "Chat storage worker stopped".to_string())?;
        received
            .await
            .map_err(|_| "Chat storage worker stopped".to_string())??
            .downcast::<T>()
            .map(|value| *value)
            .map_err(|_| "Invalid chat storage result".to_string())
    }

    async fn edit_queue<T>(
        &self,
        pane_id: &str,
        edit: impl FnOnce(&mut Vec<QueuedMessageInfo>) -> StoreResult<T> + Send + 'static,
    ) -> Result<T, String>
    where
        T: Send + 'static,
    {
        self.transaction(pane_id, move |connection, pane| {
            let mut document = read_queue_document(connection, pane)?;
            let result = edit(&mut document)?;
            write_document(connection, pane, "queue", &document)?;
            Ok(result)
        })
        .await
    }

    pub async fn read_transcript(&self, pane_id: &str) -> Option<Vec<ChatTranscriptMessage>> {
        let result = self
            .transaction(pane_id, |connection, pane| {
                let exists: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM transcripts WHERE pane=?1)",
                    [pane],
                    |row| row.get(0),
                )?;
                if !exists {
                    return Ok(None);
                }
                let mut statement = connection.prepare(
                    "SELECT body FROM transcript_messages WHERE pane=?1 ORDER BY position",
                )?;
                let messages = statement
                    .query_and_then([pane], |row| {
                        let mut message: ChatTranscriptMessage =
                            serde_json::from_str(row.get_ref(0)?.as_str()?)?;
                        message.is_streaming = Some(false);
                        Ok(message)
                    })?
                    .collect::<StoreResult<Vec<_>>>()?;
                Ok(Some(messages))
            })
            .await;
        match result {
            Ok(messages) => messages,
            Err(error) => {
                eprintln!("Failed to restore chat for {pane_id}: {error}");
                None
            }
        }
    }

    /// Persist only changed message rows, atomically with their epoch and revision.
    pub async fn persist_update(&self, pane_id: &str, update: &Value) -> Result<(), String> {
        // Measure the encoded size without building the encoding.
        struct Counted(usize);
        impl std::io::Write for Counted {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += bytes.len();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut size = Counted(0);
        serde_json::to_writer(&mut size, update).map_err(|error| error.to_string())?;
        if size.0 > MAX_UPDATE_BYTES {
            return Err("Chat update exceeds safety limit".into());
        }
        let update = update.clone();
        self.submit(pane_id, false, move |connection, pane| {
            apply_update(connection, pane, update)
        })
        .await
    }

    pub async fn save_session_reference(
        &self,
        pane_id: &str,
        provider: &str,
        session_id: &str,
        cwd: &Path,
        configuration: (Option<&str>, Option<&str>, &str),
    ) -> Result<(), String> {
        if provider.trim().is_empty() || session_id.trim().is_empty() {
            return Err("Missing provider session reference".into());
        }
        let reference = ChatSessionReference {
            provider: provider.into(),
            session_id: session_id.into(),
            cwd: cwd.into(),
            model: configuration.0.map(str::to_owned),
            reasoning_level: configuration.1.map(str::to_owned),
            account: configuration.2.into(),
        };
        self.transaction(pane_id, move |connection, pane| {
            write_document(connection, pane, "session", &reference)
        })
        .await
    }

    /// Claim before any provider side effect. A retry is an acknowledgement,
    /// never permission to run an uncertain submission again after a restart.
    pub async fn claim_submission(
        &self,
        pane: &str,
        id: &str,
        body: Value,
        owner: &str,
    ) -> Result<bool, String> {
        if id.is_empty() || id.len() > 256 {
            return Err("Invalid message ID".into());
        }
        let id = id.to_owned();
        let owner = owner.to_owned();
        let body =
            crate::project_store::hash(&serde_json::to_vec(&body).map_err(|e| e.to_string())?);
        self.transaction(pane, move |connection, pane| {
            let previous: Option<String> = connection
                .query_row(
                    "SELECT request_hash FROM chat_submissions WHERE pane=?1 AND id=?2",
                    params![pane, id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(previous) = previous {
                if previous != body {
                    return Err("Message ID was already used for a different submission".into());
                }
                return Ok(false);
            }
            connection.execute(
                "INSERT INTO chat_submissions(pane,id,request_hash,owner) VALUES(?1,?2,?3,?4)",
                params![pane, id, body, owner],
            )?;
            Ok(true)
        })
        .await
    }

    pub async fn finish_submission(&self, pane: &str, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.transaction(pane, move |connection, pane| {
            connection.execute(
                "UPDATE chat_submissions SET handled=1 WHERE pane=?1 AND id=?2",
                params![pane, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn clear_session(&self, pane_id: &str, epoch: Option<String>) -> Result<(), String> {
        self.transaction(pane_id, move |connection, pane| {
            connection.execute("INSERT OR IGNORE INTO retired_epochs SELECT pane,epoch FROM transcripts WHERE pane=?1", [pane])?;
            if let Some(epoch) = epoch {
                connection.execute("INSERT OR IGNORE INTO retired_epochs(pane,epoch) VALUES(?1,?2)", [pane, &epoch])?;
            }
            connection.execute("UPDATE chat_submissions SET handled=1 WHERE pane=?1", [pane])?;
            connection.execute("DELETE FROM transcript_messages WHERE pane=?1", [pane])?;
            connection.execute("DELETE FROM documents WHERE pane=?1 AND kind IN ('session','queue','agentContext','queuedActive')", [pane])?;
            write_document(connection, pane, "legacySummaryCleared", &true)?;
            // Retain an empty transcript so legacy provider history cannot restore a cleared chat.
            connection.execute("INSERT INTO transcripts(pane,epoch,revision) VALUES(?1,?2,'0') ON CONFLICT(pane) DO UPDATE SET epoch=excluded.epoch,revision='0'", [pane, &uuid::Uuid::new_v4().to_string()])?;
            Ok(())
        }).await
    }

    pub async fn legacy_summary(&self, pane_id: &str) -> Option<String> {
        if self
            .transaction(pane_id, |connection, pane| {
                read_document::<bool>(connection, pane, "legacySummaryCleared")
            })
            .await
            .ok()?
        {
            return None;
        }
        crate::client_storage::ClientStorage::new(self.path.with_file_name("client-storage.json"))
            .select(&[&format!("inferay-chat-summary-{pane_id}")])
            .await
            .ok()?
            .get(&format!("inferay-chat-summary-{pane_id}"))?
            .as_str()
            .map(str::to_owned)
    }

    pub async fn save_agent_context(&self, pane_id: &str, context: String) -> Result<(), String> {
        self.transaction(pane_id, move |connection, pane| {
            write_document(connection, pane, "agentContext", &context)
        })
        .await
    }

    pub async fn read_agent_context(&self, pane_id: &str) -> Option<String> {
        self.transaction(pane_id, |connection, pane| {
            read_document::<Option<String>>(connection, pane, "agentContext")
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn read_session_reference(&self, pane_id: &str) -> Option<ChatSessionReference> {
        self.transaction(pane_id, |connection, pane| {
            read_document::<Option<ChatSessionReference>>(connection, pane, "session")
        })
        .await
        .ok()
        .flatten()
        .filter(|reference| {
            !reference.provider.trim().is_empty() && !reference.session_id.trim().is_empty()
        })
    }

    pub async fn save_diagnostics(&self, pane: &str, value: Value) -> Result<(), String> {
        self.transaction(pane, move |connection, pane| {
            write_document(connection, pane, "diagnostics", &value)
        })
        .await
    }

    pub async fn read_diagnostics(&self, pane: &str) -> Result<Value, String> {
        self.transaction(pane, |connection, pane| {
            read_document(connection, pane, "diagnostics")
        })
        .await
    }

    pub async fn read_queue(&self, pane_id: &str) -> Result<Vec<QueuedMessageInfo>, String> {
        self.transaction(pane_id, |connection, pane| {
            read_queue_document(connection, pane)
        })
        .await
    }

    /// Appends `messages` in order, or places them ahead of existing work when
    /// `front` resumes a stopped pipeline.
    pub async fn enqueue_runtime(
        &self,
        pane_id: &str,
        messages: Vec<QueuedMessageInfo>,
        front: bool,
    ) -> Result<(), String> {
        self.edit_queue(pane_id, move |queue| {
            let at = if front { 0 } else { queue.len() };
            queue.splice(at..at, messages);
            Ok(())
        })
        .await
    }

    /// Queue edits, enqueue, and drain commit through the same transaction boundary.
    pub async fn mutate_queue_item(
        &self,
        pane_id: &str,
        id: &str,
        text: Option<&str>,
    ) -> Result<Vec<QueuedMessageInfo>, String> {
        let (id, text) = (id.to_owned(), text.map(str::to_owned));
        self.edit_queue(pane_id, move |queue| {
            if let Some(index) = queue.iter().position(|item| item.id == id) {
                if let Some(text) = text {
                    let text = text.trim();
                    if text.is_empty() {
                        return Err("Queued message cannot be empty".into());
                    }
                    queue[index].text = text.into();
                    queue[index].display_text = text.into();
                } else {
                    queue.remove(index);
                }
            }
            Ok(queue.clone())
        })
        .await
    }

    pub async fn claim_queued(
        &self,
        pane_id: &str,
        owner: &str,
        retry_id: Option<&str>,
    ) -> Result<Option<QueuedMessageInfo>, String> {
        let owner = owner.to_owned();
        let retry_id = retry_id.map(str::to_owned);
        self.transaction(pane_id, move |connection, pane| {
            let active: Value = read_document(connection, pane, "queuedActive")?;
            if !active.is_null() {
                return Err("Queued work is already claimed".into());
            }
            let mut queue = read_queue_document(connection, pane)?;
            let index = if let Some(id) = &retry_id {
                queue
                    .iter()
                    .position(|message| &message.id == id)
                    .ok_or("Queued message no longer exists")?
            } else {
                if queue.first().is_none_or(|message| message.interrupted) {
                    return Ok(None);
                }
                0
            };
            let mut next = queue.remove(index);
            next.interrupted = false;
            write_document(
                connection,
                pane,
                "queuedActive",
                &serde_json::json!({"owner":owner,"message":next}),
            )?;
            write_document(connection, pane, "queue", &queue)?;
            Ok(Some(next))
        })
        .await
    }

    pub async fn finish_queued(&self, pane: &str, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.transaction(pane, move |connection, pane| {
            let active: Value = read_document(connection, pane, "queuedActive")?;
            if active["message"]["id"] == id {
                connection.execute(
                    "DELETE FROM documents WHERE pane=?1 AND kind='queuedActive'",
                    [pane],
                )?;
            }
            Ok(())
        })
        .await
    }

    pub async fn recover_queued(&self, pane: &str, owner: &str) -> Result<(), String> {
        let owner = owner.to_owned();
        self.transaction(pane, move |connection, pane| {
            let active: Value = read_document(connection, pane, "queuedActive")?;
            if active.is_null() || active["owner"] == owner {
                return Ok(());
            }
            let mut message: QueuedMessageInfo = serde_json::from_value(active["message"].clone())?;
            message.interrupted = true;
            let mut queue = read_queue_document(connection, pane)?;
            queue.insert(0, message);
            write_document(connection, pane, "queue", &queue)?;
            connection.execute(
                "DELETE FROM documents WHERE pane=?1 AND kind='queuedActive'",
                [pane],
            )?;
            Ok(())
        })
        .await
    }
}

fn read_queue_document(connection: &Connection, pane: &str) -> StoreResult<Vec<QueuedMessageInfo>> {
    Ok(read_document::<Vec<Value>>(connection, pane, "queue")?
        .into_iter()
        .filter_map(|message| serde_json::from_value(message).ok())
        .collect())
}

fn read_document<T: serde::de::DeserializeOwned + Default>(
    connection: &Connection,
    pane: &str,
    kind: &str,
) -> StoreResult<T> {
    connection
        .prepare("SELECT body FROM documents WHERE pane=?1 AND kind=?2")?
        .query_and_then([pane, kind], |row| {
            Ok(serde_json::from_str(row.get_ref(0)?.as_str()?)?)
        })?
        .next()
        .transpose()
        .map(Option::unwrap_or_default)
}

fn write_document(
    connection: &Connection,
    pane: &str,
    kind: &str,
    value: &impl Serialize,
) -> StoreResult<()> {
    let body = serde_json::to_string(value)?;
    connection.execute("INSERT INTO documents(pane,kind,body) VALUES(?1,?2,?3) ON CONFLICT(pane,kind) DO UPDATE SET body=excluded.body", [pane, kind, &body])?;
    Ok(())
}

fn apply_update(connection: &Connection, pane: &str, mut update: Value) -> StoreResult<()> {
    let Some(Value::Array(changes)) = update.get_mut("messages").map(Value::take) else {
        return Err("Invalid transcript messages".into());
    };
    let integer = |key: &str| {
        update[key]
            .as_u64()
            .ok_or_else(|| format!("Invalid transcript {key}"))
    };
    let evict = match (integer("version")?, update.get("evict")) {
        (1, None) => 0,
        (2, Some(_)) if update["reset"] == false => i64::try_from(integer("evict")?)?,
        _ => return Err("Unsupported transcript version".into()),
    };
    let epoch = update["epoch"]
        .as_str()
        .filter(|epoch| !epoch.is_empty())
        .ok_or("Missing transcript epoch")?;
    let retired: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM retired_epochs WHERE pane=?1 AND epoch=?2)",
        [pane, epoch],
        |row| row.get(0),
    )?;
    if retired {
        return Err("Transcript update belongs to a retired epoch".into());
    }
    let revision = integer("revision")?;
    let base = integer("baseRevision")?;
    let reset = update["reset"]
        .as_bool()
        .ok_or("Invalid transcript reset")?;
    let prior: Option<(String, String)> = connection
        .query_row(
            "SELECT epoch,revision FROM transcripts WHERE pane=?1",
            [pane],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let prior_revision = prior
        .as_ref()
        .map(|(_, revision)| revision.parse::<u64>())
        .transpose()?
        .unwrap_or(0);
    let prior_epoch = prior.as_ref().map(|(epoch, _)| epoch.as_str());
    // Splices maintain contiguous positions; the final index gives the count
    // without scanning the entire history on every streaming update.
    let first: i64 = connection.query_row(
        "SELECT COALESCE(MIN(position),0) FROM transcript_messages WHERE pane=?1",
        [pane],
        |row| row.get(0),
    )?;
    let limit: i64 = connection.query_row(
        "SELECT COALESCE(MAX(position)+1,0) FROM transcript_messages WHERE pane=?1",
        [pane],
        |row| row.get(0),
    )?;
    if evict > limit - first {
        return Err("Invalid transcript eviction".into());
    }
    let origin = first + evict;
    let count = limit - origin;
    if reset && changes.is_empty() && count > 0
        || prior_epoch == Some(epoch) && revision <= prior_revision
    {
        return Ok(());
    }
    if !reset && (prior_epoch != Some(epoch) || base != prior_revision) {
        return Err("Transcript update has an epoch or revision gap".into());
    }
    if revision <= base {
        return Err("Transcript revision did not advance".into());
    }
    let start = i64::try_from(integer("start")?)?;
    let delete = if reset {
        if start != 0 {
            return Err("Transcript reset must start at zero".into());
        }
        integer("deleteCount")?;
        count
    } else {
        i64::try_from(integer("deleteCount")?)?
    };
    if start > count || delete > count - start {
        return Err("Transcript splice is outside retained messages".into());
    }
    let start = origin + start;
    if evict > 0 {
        connection.execute(
            "DELETE FROM transcript_messages WHERE pane=?1 AND position<?2",
            params![pane, origin],
        )?;
    }
    let shift = i64::try_from(changes.len())? - delete;
    if shift < 0 {
        connection.execute(
            "DELETE FROM transcript_messages WHERE pane=?1 AND position>=?2 AND position<?3",
            params![pane, start + delete + shift, start + delete],
        )?;
    }
    if shift != 0 && start + delete < limit {
        // Move the suffix out of the positive index range before shifting to avoid key collisions.
        connection.execute(
            "UPDATE transcript_messages SET position=-position-1 WHERE pane=?1 AND position>=?2",
            params![pane, start + delete],
        )?;
        connection.execute(
            "UPDATE transcript_messages SET position=-position-1+?2 WHERE pane=?1 AND position<0",
            params![pane, shift],
        )?;
    }
    let mut insert = connection.prepare_cached(
        "INSERT INTO transcript_messages(pane,position,body) VALUES(?1,?2,?3)
         ON CONFLICT(pane,position) DO UPDATE SET body=excluded.body WHERE body<>excluded.body",
    )?;
    for (offset, mut change) in changes.into_iter().enumerate() {
        let offset = i64::try_from(offset)?;
        let Some(Value::Object(mut fields)) = change.get_mut("message").map(Value::take) else {
            return Err("Invalid transcript message".into());
        };
        let complete = fields.contains_key("content");
        let append = change.get("appendContent");
        if complete && append.is_some() {
            return Err("Transcript patch includes both content and appendContent".into());
        }
        if !complete {
            if reset || offset >= delete {
                return Err("Transcript message has no matching prior content".into());
            }
            fields.insert("content".into(), Value::String(String::new()));
        }
        let message: ChatTranscriptMessage = serde_json::from_value(Value::Object(fields))?;
        if message.id.is_empty() {
            return Err("Missing transcript message id".into());
        }
        let body = serde_json::to_string(&message)?;
        if complete {
            insert.execute(params![pane, start + offset, body])?;
        } else {
            let suffix = match append {
                Some(value) => value
                    .as_str()
                    .ok_or("Invalid appended transcript content")?,
                None => "",
            };
            // Preserve the validated previous text inside SQLite. A mismatched
            // identity rolls back this entire splice, including prefix eviction.
            let changed = connection.prepare_cached(
                "UPDATE transcript_messages SET body=json_set(?4,'$.content',json_extract(body,'$.content') || ?5)
                 WHERE pane=?1 AND position=?2 AND json_extract(body,'$.id')=?3")?
                .execute(params![pane,start+offset,message.id,body,suffix])?;
            if changed != 1 {
                return Err("Transcript message has no matching prior content".into());
            }
        }
    }
    if let Some(old_epoch) = prior_epoch.filter(|old| *old != epoch) {
        connection.execute(
            "INSERT INTO retired_epochs(pane,epoch) VALUES(?1,?2)",
            [pane, old_epoch],
        )?;
    }
    connection.execute("INSERT INTO transcripts(pane,epoch,revision) VALUES(?1,?2,?3) ON CONFLICT(pane) DO UPDATE SET epoch=excluded.epoch,revision=excluded.revision", [pane, epoch, &revision.to_string()])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_durable_work_waits_for_a_full_sync() {
        let root = tempfile::tempdir().unwrap();
        let store = ChatPersistence::new(root.path().to_owned());
        let mode = |connection: &Connection| -> StoreResult<i64> {
            Ok(connection.query_row("PRAGMA synchronous", [], |row| row.get(0))?)
        };
        // 2 is FULL, 1 is NORMAL.
        assert_eq!(
            store
                .transaction("pane", move |c, _| mode(c))
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .submit("pane", false, move |c, _| mode(c))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .transaction("pane", move |c, _| mode(c))
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn submission_receipts_survive_restart_and_reject_conflicting_retries() {
        let root = tempfile::tempdir().unwrap();
        let store = ChatPersistence::new(root.path().to_owned());
        let body = serde_json::json!({"text":"do work"});
        let (a, b) = tokio::join!(
            store.claim_submission("pane", "id", body.clone(), "boot-one"),
            store.claim_submission("pane", "id", body.clone(), "boot-one")
        );
        assert_ne!(a.unwrap(), b.unwrap());
        let restored = ChatPersistence::new(root.path().to_owned());
        assert!(
            !restored
                .claim_submission("pane", "id", body.clone(), "boot-two")
                .await
                .unwrap()
        );
        assert!(
            restored
                .claim_submission(
                    "pane",
                    "id",
                    serde_json::json!({"text":"different"}),
                    "boot-two"
                )
                .await
                .is_err()
        );
        restored.finish_submission("pane", "id").await.unwrap();
        restored.clear_session("pane", None).await.unwrap();
        assert!(
            !restored
                .claim_submission("pane", "id", body.clone(), "boot-two")
                .await
                .unwrap()
        );
        assert!(
            restored
                .claim_submission("another-pane", "id", body, "boot-two")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn evicted_rows_keep_physical_positions_and_later_appends_match() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatPersistence::new(dir.path().into());
        let mut source = inferay_core::chat_protocol::ChatMessageBuffer::default();
        for _ in 0..5 {
            source.push_system(&"x".repeat(200_000));
        }
        store
            .persist_update("p", &source.take_update().unwrap())
            .await
            .unwrap();
        source.push_system("tail");
        let update = source.take_update().unwrap();
        assert_eq!(update["evict"], 1);
        store.persist_update("p", &update).await.unwrap();
        let revision = source.revision();
        let id = &source.messages().last().unwrap().id;
        store.persist_update("p",&serde_json::json!({"version":1,"epoch":source.epoch(),"revision":revision+1,"baseRevision":revision,"reset":false,"start":4,"deleteCount":1,"messages":[{"message":{"id":id,"role":"system"},"appendContent":"!"}]})).await.unwrap();
        let rows = store.read_transcript("p").await.unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].id, source.messages()[0].id);
        assert_eq!(rows[4].content, "tail!");
        let db = Connection::open(dir.path().join("chat.sqlite3")).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT MIN(position) FROM transcript_messages WHERE pane='p'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn transcript_splices_preserve_content_and_reject_invalid_replacements() {
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let store = ChatPersistence::new(directory.path().into());
        let message = |id: &str, content: &str| json!({"message":{"id":id,"role":"assistant","content":content}});
        let apply =
            async |revision, start, delete, messages: Vec<Value>| {
                store.persist_update("pane", &json!({
                "version":1,"epoch":"one","baseRevision":revision-1,"revision":revision,
                "reset":revision==1,"start":start,"deleteCount":delete,"messages":messages
            })).await
            };
        apply(
            1,
            0,
            0,
            vec![
                message("a", "alpha"),
                message("b", "beta"),
                message("c", "gamma"),
            ],
        )
        .await
        .unwrap();
        apply(
            2,
            1,
            1,
            vec![
                json!({"message":{"id":"b","role":"assistant"},"appendContent":" 🙂"}),
                message("d", "delta"),
            ],
        )
        .await
        .unwrap();
        for invalid in [
            Value::Null,
            json!({"message":[]}),
            json!({"message":{"id":"missing","role":"assistant"}}),
            json!({"message":{"id":"b","role":"assistant"},"appendContent":null}),
            json!({"message":{"id":"b","role":"assistant","content":"both"},"appendContent":"invalid"}),
            json!({"message":{"id":"b","role":"assistant","content":42}}),
        ] {
            assert!(
                apply(3, 0, 2, vec![message("a", "must not save"), invalid])
                    .await
                    .is_err()
            );
        }
        // Metadata-only patches keep prior content; complete replacements take
        // their supplied content. Insertions preserve the shifted suffix.
        apply(
            3,
            0,
            2,
            vec![
                message("a", "replacement"),
                json!({"message":{"id":"b","role":"assistant","isStreaming":false}}),
            ],
        )
        .await
        .unwrap();
        let restored = store.read_transcript("pane").await.unwrap();
        assert_eq!(
            restored
                .iter()
                .map(|m| (m.id.as_str(), m.content.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("a", "replacement"),
                ("b", "beta 🙂"),
                ("d", "delta"),
                ("c", "gamma")
            ]
        );
        assert!(apply(4, 5, 0, vec![]).await.is_err());
        apply(4, 0, 4, vec![]).await.unwrap();
        assert!(store.read_transcript("pane").await.unwrap().is_empty());
        apply(5, 0, 0, vec![message("z", "new")]).await.unwrap();
        assert_eq!(
            store.read_transcript("pane").await.unwrap()[0].content,
            "new"
        );
    }

    fn job(operation: impl FnOnce(&Connection) -> StoreResult<()> + Send + 'static) -> StoreJob {
        let (reply, _) = tokio::sync::oneshot::channel();
        StoreJob {
            durable: true,
            operation: Some(Box::new(move |connection| {
                operation(connection).map(|()| Box::new(()) as StoredValue)
            })),
            reply,
        }
    }

    #[tokio::test]
    async fn queue_claims_recover_once_with_original_execution_settings() {
        let root = tempfile::tempdir().unwrap();
        let store = ChatPersistence::new(root.path().to_owned());
        let message: QueuedMessageInfo = serde_json::from_value(serde_json::json!({
            "id":"queued", "text":"work", "displayText":"work", "execution":{
                "provider":"codex","model":"chosen","reasoningLevel":"high",
                "cwd":"/original","referencePaths":["/reference"],"mcpServers":[]
            }
        }))
        .unwrap();
        store
            .enqueue_runtime("pane", vec![message.clone()], false)
            .await
            .unwrap();
        let claimed = store
            .claim_queued("pane", "first", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claimed, message);
        assert!(store.claim_queued("pane", "first", None).await.is_err());
        store.recover_queued("pane", "first").await.unwrap();
        assert!(store.read_queue("pane").await.unwrap().is_empty());
        store.recover_queued("pane", "second").await.unwrap();
        store.recover_queued("pane", "second").await.unwrap();
        let recovered = store.read_queue("pane").await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0].interrupted);
        assert_eq!(recovered[0].execution, message.execution);
        assert!(
            store
                .claim_queued("pane", "second", None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .claim_queued("pane", "second", Some("missing"))
                .await
                .is_err()
        );
        assert_eq!(
            store
                .claim_queued("pane", "second", Some("queued"))
                .await
                .unwrap()
                .unwrap(),
            message
        );
        store.finish_queued("pane", "stale").await.unwrap();
        assert!(store.claim_queued("pane", "second", None).await.is_err());
        store.finish_queued("pane", "queued").await.unwrap();
        store.recover_queued("pane", "third").await.unwrap();
        assert!(store.read_queue("pane").await.unwrap().is_empty());
    }

    #[test]
    fn failed_operation_rolls_back_without_discarding_neighbors() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE items (value TEXT)")
            .unwrap();
        let mut jobs = vec![
            job(|connection| {
                connection.execute("INSERT INTO items VALUES ('first')", [])?;
                Ok(())
            }),
            job(|connection| {
                connection.execute("INSERT INTO items VALUES ('invalid')", [])?;
                Err("invalid update".into())
            }),
            job(|connection| {
                let count: i64 =
                    connection.query_row("SELECT count(*) FROM items", [], |r| r.get(0))?;
                assert_eq!(count, 1, "Later operations must not see rolled-back writes");
                connection.execute("INSERT INTO items VALUES ('last')", [])?;
                Ok(())
            }),
        ];
        let results = commit_jobs(&mut connection, &mut jobs).unwrap();
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
        assert!(results[2].is_ok());
        let values: String = connection
            .query_row("SELECT group_concat(value, ',') FROM items", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(values, "first,last");
    }

    #[test]
    fn failed_outer_commit_rolls_back_every_operation() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "PRAGMA foreign_keys=ON;
            CREATE TABLE parent(id INTEGER PRIMARY KEY);
            CREATE TABLE child(parent INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
            CREATE TABLE items(value TEXT);",
            )
            .unwrap();
        let mut jobs = vec![
            job(|connection| {
                connection.execute("INSERT INTO items VALUES ('must roll back')", [])?;
                Ok(())
            }),
            job(|connection| {
                connection.execute("INSERT INTO child VALUES (42)", [])?;
                Ok(())
            }),
        ];
        assert!(commit_jobs(&mut connection, &mut jobs).is_err());
        let count: i64 = connection
            .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    #[ignore = "benchmark"]
    async fn benchmark_streaming_persist_update() {
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let store = ChatPersistence::new(directory.path().into());
        let filler = "streamed words and code ".repeat(80);
        let seed: Vec<Value> = (0..400)
            .map(|i| json!({"message":{"id":format!("m{i}"),"role":"assistant","content":filler}}))
            .collect();
        store
            .persist_update(
                "pane",
                &json!({"version":1,"epoch":"e","baseRevision":0,"revision":1,
            "reset":true,"start":0,"deleteCount":0,"messages":seed}),
            )
            .await
            .unwrap();
        let mut samples = Vec::new();
        for i in 0..400u64 {
            let update = json!({"version":1,"epoch":"e","baseRevision":i+1,"revision":i+2,
                "reset":false,"start":399,"deleteCount":1,
                "messages":[{"message":{"id":"m399","role":"assistant"},"appendContent":" next token"}]});
            let started = std::time::Instant::now();
            store.persist_update("pane", &update).await.unwrap();
            samples.push(started.elapsed().as_secs_f64() * 1000.);
        }
        let measured = &mut samples[20..];
        measured.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let at = |q: f64| measured[((measured.len() - 1) as f64 * q) as usize];
        eprintln!(
            "persist_update: p50 {:.3} ms  p95 {:.3} ms  max {:.3} ms  (n={}, 20 warmup excluded)",
            at(0.5),
            at(0.95),
            measured[measured.len() - 1],
            measured.len()
        );
    }
}

#[test]
#[ignore = "release benchmark for concurrent saturated conversations"]
fn benchmark_concurrent_retention() {
    use inferay_core::chat_protocol::{CHAT_MESSAGE_RETAIN_LIMIT, ChatMessageBuffer};
    for count in [1, 5, 10] {
        let barrier = std::sync::Barrier::new(count);
        std::thread::scope(|scope| {
            for index in 0..count {
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut buffer = ChatMessageBuffer::default();
                    let text = "a".repeat(100);
                    for _ in 0..CHAT_MESSAGE_RETAIN_LIMIT {
                        buffer.push_system(&text);
                    }
                    buffer.take_update();
                    barrier.wait();
                    let mut samples = vec![];
                    for _ in 0..50 {
                        let start = std::time::Instant::now();
                        buffer.push_system(&text);
                        let bytes = serde_json::to_vec(&buffer.take_update().unwrap())
                            .unwrap()
                            .len();
                        samples.push(start.elapsed());
                        assert!(bytes < 1024);
                        if index == 0 && samples.len() == 1 {
                            eprintln!("streams={count} bytes={bytes}");
                        }
                    }
                    samples.sort();
                    eprintln!(
                        "streams={count} worker={index} p50={:?} p95={:?}",
                        samples[25], samples[47]
                    );
                });
            }
        });
    }
}

#[test]
#[ignore = "release timing for growing replies"]
fn benchmark_growing_reply() {
    let mut buffer = inferay_core::chat_protocol::ChatMessageBuffer::default();
    buffer.apply_event(
        &serde_json::json!({"type":"content_block_start","content_block":{"type":"text"}}),
    );
    let text = "Hello 🌳 ";
    let event =
        serde_json::json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}});
    let started = std::time::Instant::now();
    for _ in 0..10000 {
        buffer.apply_event(&event);
    }
    eprintln!("10k reply fragments {:?}", started.elapsed());
    assert_eq!(buffer.messages()[0].content, text.repeat(10000));
}
