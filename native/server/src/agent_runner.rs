//! Direct Claude, Codex and AFK child-process runners.
//!
//! This is a faithful process-boundary port of the former Bun adapters. The
//! caller owns transport-specific broadcasting by draining `ProtocolEmission`s;
//! no JavaScript process or reverse IPC is involved.

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::prompt_store::PromptStore;
use inferay_core::agent_protocol::{
    AgentProtocolContext, ClaudeProtocolState, CodexInvocationContext, CodexProtocolState,
    ProtocolEmission, build_claude_invocation_args,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

pub(crate) const PROTOCOL_BUFFER_CAPACITY: usize = 64;

const PROTOCOL_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Budget retained payloads as well as event count. An oversized event owns
/// the entire budget until applied, so large tool results cannot pile up.
#[derive(Clone)]
pub(crate) struct ProtocolSender {
    sender: mpsc::Sender<(ProtocolEmission, tokio::sync::OwnedSemaphorePermit)>,
    bytes: Arc<tokio::sync::Semaphore>,
}

pub(crate) fn protocol_channel() -> (
    ProtocolSender,
    mpsc::Receiver<(ProtocolEmission, tokio::sync::OwnedSemaphorePermit)>,
) {
    let (sender, receiver) = mpsc::channel(PROTOCOL_BUFFER_CAPACITY);
    (
        ProtocolSender {
            sender,
            bytes: Arc::new(tokio::sync::Semaphore::new(PROTOCOL_BUFFER_BYTES)),
        },
        receiver,
    )
}

impl ProtocolSender {
    pub(crate) async fn send(&self, emission: ProtocolEmission) -> Result<(), String> {
        fn value_bytes(value: &Value) -> usize {
            std::mem::size_of::<Value>()
                + match value {
                    Value::String(s) => s.capacity(),
                    Value::Array(items) => items.iter().map(value_bytes).sum(),
                    Value::Object(items) => items
                        .iter()
                        .map(|(key, value)| key.capacity() + value_bytes(value))
                        .sum(),
                    _ => 0,
                }
        }
        let size = match &emission {
            ProtocolEmission::Chat(value) => value_bytes(value),
            ProtocolEmission::Requests(values) => values.iter().map(value_bytes).sum(),
            ProtocolEmission::FileChange(paths) => {
                paths.iter().map(|path| path.as_os_str().len()).sum()
            }
            ProtocolEmission::Status { status, .. } => status.capacity(),
            ProtocolEmission::BackgroundTasks(tasks) => tasks
                .iter()
                .map(|task| task.description.capacity() + task.kind.capacity())
                .sum(),
            ProtocolEmission::TextDelta { text, .. }
            | ProtocolEmission::UserInputAcknowledged { text } => text.capacity(),
            ProtocolEmission::System(s)
            | ProtocolEmission::Session(s)
            | ProtocolEmission::Title(s) => s.capacity(),
        }
        .saturating_add(std::mem::size_of::<ProtocolEmission>())
        .min(PROTOCOL_BUFFER_BYTES);
        let budget = self
            .bytes
            .clone()
            .acquire_many_owned(size as u32)
            .await
            .map_err(|e| e.to_string())?;
        self.sender
            .send((emission, budget))
            .await
            .map_err(|_| "Protocol consumer closed".into())
    }
}

const MAX_PROVIDER_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Own partial frames across cancelled reads (the control select can interrupt
/// any read). Never allocate an unbounded NDJSON line from a provider.
struct ProviderFrames<R> {
    reader: BufReader<R>,
    partial: Vec<u8>,
}
impl<R: AsyncRead + Unpin> ProviderFrames<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            partial: Vec::new(),
        }
    }
    async fn next(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                return Ok((!self.partial.is_empty()).then(|| std::mem::take(&mut self.partial)));
            }
            let length = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(available.len(), |index| index + 1);
            let complete = available[length - 1] == b'\n';
            if self.partial.len().saturating_add(length) > MAX_PROVIDER_FRAME_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Provider response exceeds Inferay’s 32 MiB message limit",
                ));
            }
            self.partial.extend_from_slice(&available[..length]);
            self.reader.consume(length);
            if complete {
                return Ok(Some(std::mem::take(&mut self.partial)));
            }
        }
    }
}

const MAX_STREAM_CHARS: usize = 64_000;
const CODEX_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const CODEX_INTERRUPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Poll the provider while an emission waits for persistence or a file diff.
/// Backpressure caps pending events; applying them stays ordered, and the turn
/// cannot finish before they drain.
pub(crate) async fn drive_protocol<R, F, H, A>(run: R, mut apply: H) -> F::Output
where
    R: FnOnce(ProtocolSender) -> F,
    F: std::future::Future,
    H: FnMut(ProtocolEmission) -> A,
    A: std::future::Future<Output = ()>,
{
    let (sender, mut receiver) = protocol_channel();
    let (result, ()) = tokio::join!(run(sender), async {
        // Merge only contiguous, unadorned text fragments already queued.
        // Keep byte permits through delivery and stop at every semantic boundary.
        let mut pending = receiver.recv().await;
        while let Some((mut emission, mut budget)) = pending.take() {
            if let ProtocolEmission::TextDelta { index, text } = &mut emission {
                while let Ok((next, permit)) = receiver.try_recv() {
                    if let ProtocolEmission::TextDelta {
                        index: other,
                        text: fragment,
                    } = &next
                        && index == other
                        && text.len() + fragment.len() <= MAX_STREAM_CHARS
                    {
                        text.push_str(fragment);
                        budget.merge(permit);
                    } else {
                        pending = Some((next, permit));
                        break;
                    }
                }
            }
            apply(emission).await;
            drop(budget);
            if pending.is_none() {
                pending = receiver.recv().await;
            }
        }
    });
    result
}

/// Process control shared with the session owner while `run_*` is awaiting.
#[derive(Clone)]
pub struct AgentProcessHandle {
    pid: Arc<AtomicU32>,
    cancelled: Arc<AtomicBool>,
    control: Arc<Mutex<Option<mpsc::UnboundedSender<ProviderControl>>>>,
    requests: Arc<Mutex<HashMap<String, PendingProviderRequest>>>,
    started: std::time::Instant,
    timings: Arc<Mutex<serde_json::Map<String, Value>>>,
    skills: Arc<tokio::sync::Mutex<PromptStore>>,
    projects: Option<Arc<crate::project_runtime::ProjectRuntime>>,
    memory: Option<MemoryScope>,
    tools: Option<Arc<crate::project_tools::ToolScope>>,
}

#[derive(Clone)]
pub(crate) struct MemoryScope {
    pub runtime: Arc<crate::project_runtime::ProjectRuntime>,
    pub project: String,
    pub dir: PathBuf,
    pub allow_save: bool,
    pub reads: Arc<std::sync::Mutex<Vec<Value>>>,
}

#[derive(Clone)]
struct PendingProviderRequest {
    rpc_id: Value,
    method: String,
    params: Value,
}

pub(crate) enum ProviderControl {
    Steer {
        text: String,
        images: Vec<PathBuf>,
        response: oneshot::Sender<Result<(), String>>,
    },
    Respond {
        id: String,
        answer: Value,
        response: oneshot::Sender<Result<(), String>>,
    },
    Interrupt,
}

impl AgentProcessHandle {
    pub(crate) fn with_skills(skills: Arc<tokio::sync::Mutex<PromptStore>>) -> Self {
        Self {
            skills,
            projects: None,
            memory: None,
            tools: None,
            pid: Arc::default(),
            cancelled: Arc::default(),
            control: Arc::default(),
            requests: Arc::default(),
            started: std::time::Instant::now(),
            timings: Arc::default(),
        }
    }

    fn mark(&self, stage: &str) {
        self.timings
            .lock()
            .expect("provider timings")
            .entry(stage.to_owned())
            .or_insert_with(|| json!(self.started.elapsed().as_millis() as u64));
    }

    pub(crate) fn diagnostics(&self) -> Value {
        json!({"elapsedMs":self.started.elapsed().as_millis() as u64,
            "milestonesMs":self.timings.lock().expect("provider timings").clone()})
    }

    pub(crate) fn with_projects(
        mut self,
        projects: Arc<crate::project_runtime::ProjectRuntime>,
    ) -> Self {
        self.projects = Some(projects);
        self
    }

    pub(crate) fn with_memory(mut self, memory: Option<MemoryScope>) -> Self {
        self.memory = memory;
        self
    }

    pub(crate) fn with_tools(mut self, tools: Arc<crate::project_tools::ToolScope>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub(crate) fn tool_definitions(&self) -> Value {
        let mut definitions = inferay_core::prompts::tools::tool_definitions();
        if self.tools.as_ref().is_some_and(|tools| tools.available()) {
            definitions
                .as_array_mut()
                .unwrap()
                .push(crate::project_tools::ToolScope::definition());
        }
        if self.projects.is_some() {
            definitions
                .as_array_mut()
                .unwrap()
                .push(crate::project_chat::tool_definition());
        }
        if self.memory.is_some() {
            definitions.as_array_mut().unwrap().push(
                serde_json::from_str(crate::memory_store::TOOL_DEFINITION)
                    .expect("memory tool definition"),
            );
        }
        definitions
    }

    pub(crate) async fn call_tool(
        &self,
        tool: &str,
        args: Value,
    ) -> Result<(Value, Option<Value>), String> {
        if tool == "inferay_tools" {
            let scope = self
                .tools
                .as_ref()
                .ok_or("No library tools are granted to this run")?;
            return scope
                .call(args)
                .await
                .map(|result| (result, None))
                .map_err(|error| error.to_string());
        }
        if tool == "inferay_projects" {
            if let Some(projects) = &self.projects {
                match args["action"].as_str() {
                                    Some("listAutomations") => projects.discover_automations(args["projectId"].as_str().map(str::to_owned), args["query"].as_str().map(str::to_owned), None).await.map(|v|(v,None)).map_err(|e|e.to_string()),
                                    Some("readAutomation") => {
                                        let id = args["id"].as_str().filter(|id| !id.is_empty()).ok_or("An automation id from listAutomations is required")?;
                                        projects.discover_automations(None,None,Some(id.to_owned())).await.map(|v|(v,None)).map_err(|e|e.to_string())
                                    },
                                    Some("list") => projects.catalog(args["projectId"].as_str().map(str::to_owned),None).await.map(|v| { let mut value = json!(v); value["automationDiscovery"] = json!({"action":"listAutomations","scope":"Search all local projects; optional query and projectId"}); (value,None) }).map_err(|e|e.to_string()),
                                    Some("importShare") => crate::share::import(projects, &args).await,
                                    Some("help") => Ok((json!({"commands":include_str!("project_commands.json")}),None)),
                                    Some("command") => match serde_json::from_value::<inferay_core::project_files::ProjectFileCommand>(args["command"].clone()) {
                                        Ok(command @ (inferay_core::project_files::ProjectFileCommand::CreatePlugin {..} | inferay_core::project_files::ProjectFileCommand::UpdatePlugin {..})) => {
                                            match projects.preview_plugin(&command).await {
                                                Ok(()) => Ok((json!({"status":"proposed","message":"One plugin bundle card is ready for review. Nothing has been saved or enabled. Do not also propose a skill unless requested."}),Some(json!({"type":"inferay.plugin-proposal","command":command})))),
                                                Err(error) => Err(format!("Plugin proposal invalid: {error}")),
                                            }
                                        },
                                        Ok(command @ inferay_core::project_files::ProjectFileCommand::SaveDefinition {..}) => {
                                            projects.preview_automation(&command).await
                                                .map(|()| (json!({"status":"proposed","message":"Automation proposal ready. Nothing has been saved or enabled."}),
                                                    Some(json!({"type":"inferay.automation-definition-proposal","command":command}))))
                                                .map_err(|error| format!("Automation proposal invalid: {error}"))
                                        },
                                        Ok(command) => projects.command(command,false).await.map(|v|(v,None)).map_err(|e|e.to_string()),
                                        Err(error) => Err(error.to_string()),
                                    },
                                    _ => Err("Use list, listAutomations, readAutomation, importShare, help, or command".into()),
                                }
            } else {
                Err("Project tools unavailable".into())
            }
        } else if tool == "inferay_memory" {
            match &self.memory {
                Some(memory) => {
                    let result = memory.runtime.memory.tool(
                        &memory.project,
                        &memory.dir,
                        &args,
                        memory.allow_save,
                    );
                    if let (Ok((note, _)), Some("read")) = (&result, args["action"].as_str())
                        && let Ok(mut reads) = memory.reads.lock()
                    {
                        reads
                            .push(json!({"id": note["id"], "title": note["title"], "via": "tool"}));
                    }
                    result
                }
                None => {
                    Err("This conversation is not part of a project, so it has no memory".into())
                }
            }
        } else {
            self.skills.lock().await.call_tool(tool, &args)
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self.pid.load(Ordering::Acquire) {
            0 => None,
            pid => Some(pid),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Claude's graceful stop contract: SIGINT now and again after 150ms.
    pub fn stop_claude(&self) {
        self.cancelled.store(true, Ordering::Release);
        let Some(pid) = self.pid() else { return };
        signal_interrupt(pid);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            signal_interrupt(pid);
        });
    }

    /// Appends input to the provider's running turn: Codex steers its active
    /// turn, and Claude reads it at its next tool boundary (or answers it right
    /// after the current reply). It does not wait in Inferay's persisted queue.
    pub async fn steer(&self, text: String, images: Vec<PathBuf>) -> Result<(), String> {
        let sender = self
            .control
            .lock()
            .expect("provider control lock")
            .clone()
            .ok_or_else(|| "This turn is not steerable".to_string())?;
        let (response, receiver) = oneshot::channel();
        sender
            .send(ProviderControl::Steer {
                text,
                images,
                response,
            })
            .map_err(|_| "The turn has already ended".to_string())?;
        tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
            .await
            .map_err(|_| "Steering timed out".to_string())?
            .map_err(|_| "The turn ended before steering completed".to_string())?
    }

    pub(crate) fn pending_requests(&self) -> Vec<Value> {
        let requests = self.requests.lock().expect("provider requests");
        let mut entries: Vec<_> = requests
            .iter()
            .map(|(id, request)| json!({"id":id,"method":request.method,"params":request.params}))
            .collect();
        entries.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        entries
    }

    pub(crate) async fn respond(&self, id: String, answer: Value) -> Result<(), String> {
        let sender = self
            .control
            .lock()
            .expect("provider control lock")
            .clone()
            .ok_or("Provider request is no longer active")?;
        let (response, receiver) = oneshot::channel();
        sender
            .send(ProviderControl::Respond {
                id,
                answer,
                response,
            })
            .map_err(|_| "Provider turn has ended")?;
        tokio::time::timeout(CODEX_RPC_TIMEOUT, receiver)
            .await
            .map_err(|_| "Provider response timed out; reconnect to check its state")?
            .map_err(|_| "Provider turn ended before accepting the response")?
    }

    pub fn stop_codex(&self) -> bool {
        self.cancelled.store(true, Ordering::Release);
        let handle = self.clone();
        let pid = self.pid();
        tokio::spawn(async move {
            tokio::time::sleep(CODEX_INTERRUPT_TIMEOUT).await;
            if pid.is_some() && handle.pid() == pid && handle.is_cancelled() {
                handle.kill();
            }
        });
        self.control
            .lock()
            .expect("provider control lock")
            .as_ref()
            .is_some_and(|sender| sender.send(ProviderControl::Interrupt).is_ok())
    }

    pub fn kill(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.clear_control();
        if let Some(pid) = self.pid() {
            tree_kill(pid);
        }
    }

    fn set_pid(&self, pid: Option<u32>) {
        self.pid.store(pid.unwrap_or(0), Ordering::Release);
        // A stop that arrived while the process was starting had nothing to
        // signal; without this the provider ran the whole turn unseen.
        if let Some(pid) = pid
            && self.is_cancelled()
        {
            tree_kill(pid);
        }
    }

    pub(crate) fn set_control(&self, sender: mpsc::UnboundedSender<ProviderControl>) {
        *self.control.lock().expect("provider control lock") = Some(sender);
    }

    fn clear_control(&self) {
        self.requests.lock().expect("provider requests").clear();
        self.control.lock().expect("provider control lock").take();
    }
}

pub struct ProviderRun<'a> {
    pub binary: &'a Path,
    pub prompt: &'a str,
    pub invocation: &'a CodexInvocationContext,
    pub env: &'a HashMap<OsString, OsString>,
}

#[path = "agent_runner_afk.rs"]
mod afk;

pub async fn run_agent(
    run: ProviderRun<'_>,
    kind: inferay_core::agent_kind::AgentKind,
    handle: &AgentProcessHandle,
    tracker: &RuntimePidTracker,
    context: &mut AgentProtocolContext,
    emissions: &ProtocolSender,
    live: &mut Option<LiveClaude>,
) -> String {
    match kind {
        inferay_core::agent_kind::AgentKind::Codex => {
            run_codex(
                run,
                handle,
                tracker,
                context,
                &mut CodexProtocolState::default(),
                emissions,
            )
            .await
        }
        inferay_core::agent_kind::AgentKind::Claude => {
            run_claude(run, handle, tracker, context, emissions, live).await
        }
        inferay_core::agent_kind::AgentKind::Afk => {
            afk::run_afk(run, handle, tracker, context, emissions).await
        }
    }
}

fn claude_config_dir(run: &ProviderRun) -> Option<OsString> {
    run.env.get(OsStr::new("CLAUDE_CONFIG_DIR")).cloned()
}

pub(crate) enum IdleEvent {
    Turn,
    Background(Vec<inferay_core::chat_status::BackgroundTask>),
    Ended,
}

/// A Claude process kept between turns, as Claude Code keeps its terminal
/// session: stdin stays open, so background tasks, monitors and wakeups can
/// start turns of their own. Dropping it ends the process and its tasks.
pub(crate) struct LiveClaude {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: ProviderFrames<tokio::process::ChildStdout>,
    stderr: tokio::task::JoinHandle<(String, Option<std::io::Error>)>,
    bridge: crate::agent_tools_mcp::ToolBridge,
    _mcp_config: Option<tempfile::NamedTempFile>,
    tracker: RuntimePidTracker,
    pid: u32,
    binary: PathBuf,
    /// The account folder it signed in with, when not the default.
    config_dir: Option<OsString>,
    mcp_overrides: std::collections::HashMap<String, bool>,
    cwd: PathBuf,
    model: Option<String>,
    reasoning_level: Option<String>,
    mcp_servers: Option<Vec<String>>,
    session_id: Option<String>,
    /// Instruction paragraphs Claude has already been given.
    instructions: std::collections::HashSet<String>,
    /// The event that opened a turn Claude started while idle.
    opening: Option<Value>,
}

impl Drop for LiveClaude {
    fn drop(&mut self) {
        if self.child.id().is_some() {
            tree_kill(self.pid);
        }
        self.tracker.untrack_pid(self.pid);
    }
}

impl LiveClaude {
    async fn spawn(
        run: &ProviderRun<'_>,
        handle: &AgentProcessHandle,
        tracker: &RuntimePidTracker,
        emissions: &ProtocolSender,
    ) -> Result<Self, String> {
        let scoped_mcp = run
            .invocation
            .mcp_servers
            .as_deref()
            .map(|wanted| crate::agent_mcp::claude(wanted, run.env, &run.invocation.cwd))
            .transpose()?;
        let bridge = crate::agent_tools_mcp::ToolBridge::start(handle.clone(), emissions.clone())
            .await
            .map_err(|error| format!("Inferay tools could not start: {error}"))?;
        if let Some(scoped) = &scoped_mcp {
            (|| -> Result<(), String> {
                let mut config: Value =
                    serde_json::from_reader(scoped.reopen().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?;
                let internal: Value =
                    serde_json::from_reader(bridge.config.reopen().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?;
                config["mcpServers"]["inferay"] = internal["mcpServers"]["inferay"].clone();
                scoped.as_file().set_len(0).map_err(|e| e.to_string())?;
                serde_json::to_writer(scoped.reopen().map_err(|e| e.to_string())?, &config)
                    .map_err(|e| e.to_string())
            })()
            .map_err(|error| format!("Inferay tool configuration failed: {error}"))?;
        }
        let config_path = scoped_mcp.as_ref().map(|scoped| scoped.path());
        let mut arguments = claude_invocation_args(run, config_path);
        if config_path.is_none() {
            arguments.extend([
                "--mcp-config".into(),
                bridge.config.path().to_string_lossy().into_owned(),
            ]);
        }
        let mut child = spawn_direct(&arguments, &run.invocation.cwd, run.env, Stdio::piped())
            .map_err(|error| error.to_string())?;
        let pid = child.id().unwrap_or_default();
        tracker.track_pid(pid);
        Ok(Self {
            stdin: child.stdin.take().expect("piped stdin"),
            stdout: ProviderFrames::new(child.stdout.take().expect("piped stdout")),
            stderr: tokio::spawn(drain_bounded(child.stderr.take().expect("piped stderr"))),
            child,
            bridge,
            _mcp_config: scoped_mcp,
            tracker: tracker.clone(),
            pid,
            binary: run.binary.to_owned(),
            config_dir: claude_config_dir(run),
            mcp_overrides: crate::agent_mcp::overrides(run.env),
            cwd: run.invocation.cwd.clone(),
            model: run.invocation.model.clone(),
            reasoning_level: run.invocation.reasoning_level.clone(),
            mcp_servers: run.invocation.mcp_servers.clone(),
            session_id: run.invocation.session_id.clone(),
            instructions: paragraphs(run.invocation.developer_instructions.as_deref())
                .map(str::to_owned)
                .collect(),
            opening: None,
        })
    }

    /// A turn can reuse this process only with the settings it started with.
    pub(crate) fn serves(&self, run: &ProviderRun) -> bool {
        let invocation = run.invocation;
        self.binary == run.binary
            && self.config_dir == claude_config_dir(run)
            && self.mcp_overrides == crate::agent_mcp::overrides(run.env)
            && self.cwd == invocation.cwd
            && self.model == invocation.model
            && self.reasoning_level == invocation.reasoning_level
            && self.mcp_servers == invocation.mcp_servers
            && self.session_id == invocation.session_id
    }

    /// The system prompt is fixed when Claude starts, so instructions it has
    /// not seen yet (memory recalled for this message, newly activated skills)
    /// travel with the message instead.
    fn brief(&mut self, instructions: Option<&str>, prompt: &str) -> String {
        let fresh = paragraphs(instructions)
            .filter(|paragraph| self.instructions.insert((*paragraph).to_owned()))
            .collect::<Vec<_>>()
            .join("\n\n");
        if fresh.is_empty() {
            return prompt.to_owned();
        }
        format!("<inferay-turn-context>\n{fresh}\n</inferay-turn-context>\n\n{prompt}")
    }

    /// Wait while idle for Claude to start a turn on its own, change its
    /// background tasks, or end.
    pub(crate) async fn next_idle_event(&mut self) -> IdleEvent {
        loop {
            let Ok(Some(line)) = self.stdout.next().await else {
                return IdleEvent::Ended;
            };
            let Some(event) = parse_ndjson(&line) else {
                continue;
            };
            if let Some(tasks) =
                inferay_core::chat_status::BackgroundTask::from_claude_event(&event)
            {
                return IdleEvent::Background(tasks);
            }
            if matches!(
                event["type"].as_str(),
                Some("assistant" | "stream_event" | "user" | "result")
            ) || event["subtype"] == "init"
            {
                self.opening = Some(event);
                return IdleEvent::Turn;
            }
        }
    }

    async fn write(&mut self, text: &str) -> Result<(), String> {
        let mut line = json!({"type":"user","message":{"role":"user","content":text}}).to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        self.stdin.flush().await.map_err(|error| error.to_string())
    }
}

fn paragraphs(text: Option<&str>) -> impl Iterator<Item = &str> {
    text.unwrap_or_default()
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
}

/// Run one turn on `live`, starting Claude if there is none. An empty prompt
/// is a turn Claude started itself. The process stays in `live` after its
/// reply and is taken out once it has ended.
async fn run_claude(
    run: ProviderRun<'_>,
    handle: &AgentProcessHandle,
    tracker: &RuntimePidTracker,
    context: &mut AgentProtocolContext,
    emissions: &ProtocolSender,
    live: &mut Option<LiveClaude>,
) -> String {
    // A kept process that ended on its own is replaced.
    if live
        .as_mut()
        .is_some_and(|process| !matches!(process.child.try_wait(), Ok(None)))
    {
        *live = None;
    }
    let reused = live.is_some();
    if !reused {
        if run.prompt.is_empty() {
            return String::new();
        }
        match LiveClaude::spawn(&run, handle, tracker, emissions).await {
            Ok(process) => *live = Some(process),
            Err(error) => {
                if !handle.is_cancelled() {
                    emit_error(context, error);
                }
                flush_emissions(context, emissions).await;
                return String::new();
            }
        }
    }
    let process = live.as_mut().expect("Claude process");
    process.bridge.serve(handle.clone(), emissions.clone());
    handle.set_pid(process.child.id());
    handle.mark(if reused {
        "processReused"
    } else {
        "processSpawned"
    });
    // A message written into a kept process may land while Claude is still in
    // a turn it started itself; this turn ends only after Claude reads it.
    let mut prompt_unread = None;
    if !run.prompt.is_empty() {
        let prompt = if reused {
            process.brief(run.invocation.developer_instructions.as_deref(), run.prompt)
        } else {
            run.prompt.to_owned()
        };
        if let Err(error) = process.write(&prompt).await {
            emit_error(
                context,
                format!("Claude did not accept the prompt: {error}"),
            );
            flush_emissions(context, emissions).await;
            live.take();
            handle.set_pid(None);
            return String::new();
        }
        prompt_unread = reused.then_some(prompt);
    }
    let mut protocol = ClaudeProtocolState::default();
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    handle.set_control(control_tx);
    let mut control_open = true;
    // Steers written to stdin and not yet replayed by Claude: (written, original).
    let mut steering: Vec<(String, String)> = Vec::new();
    let mut opening = process.opening.take();

    let replied = loop {
        let read = if let Some(event) = opening.take() {
            Ok(Some(event))
        } else {
            tokio::select! {
                control = control_rx.recv(), if control_open => {
                    match control {
                        Some(ProviderControl::Steer { text, images, response }) => {
                            let written = claude_message(&text, &images);
                            let result = process.write(&written).await;
                            if result.is_ok() {
                                steering.push((written, text));
                            }
                            let _ = response.send(result);
                        }
                        Some(ProviderControl::Respond { response, .. }) => {
                            let _ = response.send(Err("Claude has no pending provider requests".into()));
                        }
                        Some(ProviderControl::Interrupt) => {}
                        None => control_open = false,
                    }
                    continue;
                }
                read = process.stdout.next() => match read {
                    Ok(Some(line)) => match parse_ndjson(&line) {
                        Some(event) => Ok(Some(event)),
                        None => continue,
                    },
                    ended => ended.map(|_| None),
                },
            }
        };
        match read {
            Ok(None) => break false,
            Ok(Some(event)) => {
                if event["type"] == "stream_event" || event["type"] == "assistant" {
                    handle.mark("firstOutput");
                }
                if let Some(id) = event["session_id"].as_str() {
                    process.session_id = Some(id.to_owned());
                }
                // Claude joins messages queued during a turn into one prompt, one
                // per line, and replays that once; each steer it carries was read.
                if event["type"] == "user"
                    && event["isReplay"] == true
                    && let Some(text) = event.pointer("/message/content").and_then(Value::as_str)
                {
                    let carries = |written: &str| {
                        text == written
                            || text.starts_with(&format!("{written}\n"))
                            || text.ends_with(&format!("\n{written}"))
                            || text.contains(&format!("\n{written}\n"))
                    };
                    if prompt_unread.as_deref().is_some_and(carries) {
                        prompt_unread = None;
                    }
                    let (read, unread): (Vec<_>, Vec<_>) = std::mem::take(&mut steering)
                        .into_iter()
                        .partition(|(written, _)| carries(written));
                    steering = unread;
                    for (_, original) in read {
                        context
                            .emissions
                            .push(ProtocolEmission::UserInputAcknowledged { text: original });
                    }
                }
                // The turn ends at Claude's reply. A message it has not read yet
                // keeps it going for one more.
                let replied = event["type"] == "result"
                    && ((prompt_unread.is_none() && steering.is_empty()) || handle.is_cancelled());
                protocol.handle_event(context, event);
                flush_emissions(context, emissions).await;
                if replied {
                    break true;
                }
            }
            Err(error) => {
                if !handle.is_cancelled() {
                    emit_error(context, error.to_string());
                }
                let _ = process.child.start_kill();
                break false;
            }
        }
    };
    handle.clear_control();
    if replied {
        handle.set_pid(None);
        if handle.is_cancelled() {
            // Stop ends the process, not just the turn.
            live.take();
        } else if let Some(process) = live {
            process.bridge.release();
        }
        return protocol.last_assistant_message;
    }
    let mut process = live.take().expect("Claude process");
    let exit = process.child.wait().await;
    handle.set_pid(None);
    let stderr = (&mut process.stderr)
        .await
        .unwrap_or_default()
        .0
        .trim()
        .to_string();
    if !exit.as_ref().is_ok_and(std::process::ExitStatus::success)
        && !stderr.is_empty()
        && !handle.is_cancelled()
    {
        emit_error(context, stderr);
    }
    flush_emissions(context, emissions).await;
    if exit.as_ref().is_ok_and(std::process::ExitStatus::success) {
        protocol.last_assistant_message
    } else {
        String::new()
    }
}

fn claude_invocation_args(run: &ProviderRun<'_>, mcp_config: Option<&Path>) -> Vec<String> {
    let mut arguments = build_claude_invocation_args(
        run.binary,
        run.invocation.model.as_deref(),
        run.invocation.session_id.as_deref(),
        mcp_config,
    );
    if let Some(effort) = &run.invocation.reasoning_level {
        arguments.extend(["--effort".into(), effort.clone()]);
    }
    arguments.extend([
        "--settings".into(),
        crate::agent_mcp::claude_policy(run.env),
        "--append-system-prompt".into(),
        format!(
            "{}\n\n{DIRECT_INTEGRATIONS}\n\n{RESPONSE_STYLE}",
            run.invocation
                .developer_instructions
                .as_deref()
                .unwrap_or_default()
        ),
    ]);
    arguments
}

/// Claude sees attachments only through their paths; without them an
/// image-only message would reach it empty.
pub(crate) fn claude_message(text: &str, images: &[PathBuf]) -> String {
    if images.is_empty() {
        return text.to_owned();
    }
    let paths = images
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\n");
    format!("{text}\n\nHere are the images at these paths:\n{paths}")
        .trim_start()
        .to_owned()
}

pub(crate) const RESPONSE_STYLE: &str = "Write replies and progress updates in clear, natural language that someone without a technical background can follow. Lead with the answer or what changed and why it matters to the user. Use everyday words, short paragraphs, and concrete examples when helpful. Explain any necessary technical term the first time you use it. Keep implementation details brief unless the user asks for depth. State important limits or uncertainty plainly. If the user needs to act, give one clear next step. Respect the user's requested format and level of detail.";

pub(crate) const DIRECT_INTEGRATIONS: &str = "You are running inside Inferay through the installed provider harness. Inferay owns the conversation, project bindings, queue and approval cards. Use native Inferay tools for app-owned resources; ordinary coding needs no app tools. A proposal is pending user action, not a saved change. Use absolute Markdown file links for local outputs. Inferay uses local Git and the GitHub CLI directly. GitKraken tools are disabled in Inferay. Use the direct Linear MCP tools for Linear; discover the available tools before claiming access is missing. If a direct integration is unavailable, report that specific connection failure rather than asking the user to connect GitKraken.";
// Only remember a successfully opened HTTP thread using the default endpoint.
// Changes to the account environment, executable or config layers force discovery.
fn codex_route_scope(run: &ProviderRun<'_>) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    let mut env: Vec<_> = run.env.iter().collect();
    env.sort_unstable();
    env.hash(&mut hash);
    run.invocation.cwd.hash(&mut hash);
    run.binary.hash(&mut hash);
    std::fs::metadata(run.binary)
        .ok()?
        .modified()
        .ok()?
        .hash(&mut hash);
    let home = run
        .env
        .get(OsStr::new("CODEX_HOME"))
        .map(PathBuf::from)
        .or_else(|| {
            run.env
                .get(OsStr::new("HOME"))
                .map(|h| PathBuf::from(h).join(".codex"))
        })?;
    for path in [
        home.join("config.toml"),
        PathBuf::from("/etc/codex/config.toml"),
        PathBuf::from("/etc/codex/requirements.toml"),
    ]
    .into_iter()
    .chain(
        run.invocation
            .cwd
            .ancestors()
            .map(|p| p.join(".codex/config.toml")),
    ) {
        path.hash(&mut hash);
        match std::fs::read(path) {
            Ok(bytes) => bytes.hash(&mut hash),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return None,
        }
    }
    Some(hash.finish())
}

async fn run_codex(
    run: ProviderRun<'_>,
    handle: &AgentProcessHandle,
    tracker: &RuntimePidTracker,
    context: &mut AgentProtocolContext,
    state: &mut CodexProtocolState,
    emissions: &ProtocolSender,
) -> String {
    let _ = emissions
        .send(ProtocolEmission::Status {
            status: "Starting Codex…".into(),
            is_loading: true,
        })
        .await;
    static HTTP_THREADS: Mutex<VecDeque<(u64, String)>> = Mutex::new(VecDeque::new());
    let scope = codex_route_scope(&run);
    let known_http = scope
        .zip(run.invocation.session_id.as_ref())
        .is_some_and(|(scope, id)| {
            HTTP_THREADS
                .lock()
                .unwrap()
                .iter()
                .any(|(key, thread)| *key == scope && thread == id)
        });
    let overrides = if known_http {
        codex_http_provider_overrides(&Value::Null)
    } else {
        vec![]
    };
    let mut child =
        match spawn_codex_app_server(run.binary, &run.invocation.cwd, run.env, &overrides) {
            Ok(child) => child,
            Err(error) => {
                if !handle.is_cancelled() {
                    emit_error(context, error.to_string());
                }
                flush_emissions(context, emissions).await;
                return String::new();
            }
        };
    let mut pid = child.id();
    handle.set_pid(pid);
    if let Some(pid) = pid {
        tracker.track_pid(pid);
    }
    let mut stderr = tokio::spawn(drain_bounded(child.stderr.take().expect("piped stderr")));
    let mut rpc = CodexConnection {
        stdin: child.stdin.take().expect("piped stdin"),
        stdout: ProviderFrames::new(child.stdout.take().expect("piped stdout")),
        read_failed: false,
        request_id: 0,
        pending_notifications: VecDeque::new(),
    };
    handle.mark("processSpawned");
    let startup = async {
        let mut selected_http = known_http;
        let mut default_endpoint = known_http;
        let config = loop {
            rpc.request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "inferay", "title": "Inferay", "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {"experimentalApi": true}
                }),
                (&mut *context, &mut *state, emissions),
            )
            .await?;
            rpc.write(&json!({"method":"initialized"})).await?;
            handle.mark("initialized");
            let _ = emissions.send(ProtocolEmission::Status { status: "Loading Codex configuration…".into(), is_loading: true }).await;
            let config = rpc
                .request(
                    "config/read",
                    json!({"cwd": run.invocation.cwd, "includeLayers": false}),
                    (&mut *context, &mut *state, emissions),
                )
                .await?;
            if !selected_http && config["config"]["model_provider"].as_str().unwrap_or("openai") == "openai" {
                // Codex validates the process provider before applying request overrides.
                // Read metadata only so older built-in-provider chats keep their route.
                let use_http = if let Some(thread_id) = &run.invocation.session_id {
                    let thread = rpc.request(
                        "thread/read",
                        json!({"threadId": thread_id, "includeTurns": false}),
                        (&mut *context, &mut *state, emissions),
                    ).await.map_err(|error| format!("Could not resume Codex session {thread_id}: {error}"))?;
                    thread["thread"]["modelProvider"] == "inferay_openai_http"
                } else {
                    true
                };
                if use_http {
                    default_endpoint = config["config"]["openai_base_url"].is_null();
                    if let Some(old_pid) = pid { tree_kill(old_pid); }
                    let _ = child.kill().await;
                    if let Some(old_pid) = pid.take() { tracker.untrack_pid(old_pid); }
                    handle.set_pid(None);
                    if handle.is_cancelled() { return Err("Codex startup cancelled".into()); }
                    child = spawn_codex_app_server(
                        run.binary, &run.invocation.cwd, run.env,
                        &codex_http_provider_overrides(&config["config"]),
                    ).map_err(|error| error.to_string())?;
                    pid = child.id();
                    handle.set_pid(pid);
                    if let Some(pid) = pid { tracker.track_pid(pid); }
                    stderr = tokio::spawn(drain_bounded(child.stderr.take().expect("piped stderr")));
                    rpc = CodexConnection {
                        stdin: child.stdin.take().expect("piped stdin"),
                        stdout: ProviderFrames::new(child.stdout.take().expect("piped stdout")),
                        read_failed: false,
                        request_id: 0,
                        pending_notifications: VecDeque::new(),
                    };
                    selected_http = true;
                    continue;
                }
            }
            break config;
        };
        handle.mark("configurationRead");
        let mut start_params = codex_thread_params(run.invocation);
        configure_codex_session(&mut start_params, &config["config"], run.env, run.invocation.mcp_servers.as_deref())?;
        start_params["dynamicTools"] = handle.tool_definitions();
        let _ = emissions.send(ProtocolEmission::Status { status: "Opening Codex conversation…".into(), is_loading: true }).await;
        let thread_response = if let Some(thread_id) = &run.invocation.session_id {
            let mut params = codex_thread_params(run.invocation);
            configure_codex_session(&mut params, &config["config"], run.env, run.invocation.mcp_servers.as_deref())?;
            params["threadId"] = json!(thread_id);
            // Inferay owns transcript display; resume model state without rehydrating old image/tool payloads.
            params["excludeTurns"] = json!(true);
            rpc.request(
                "thread/resume",
                params,
                (&mut *context, &mut *state, emissions),
            )
            .await
            .map(Some)
            .map_err(|error| format!("Could not resume Codex session {thread_id}: {error}"))?
        } else {
            None
        };
        let thread_response = match thread_response {
            Some(response) => response,
            None => {
                rpc.request(
                    "thread/start",
                    start_params,
                    (&mut *context, &mut *state, emissions),
                )
                .await?
            }
        };
        let thread_id = thread_response
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .ok_or("Codex App Server did not return a thread id")?
            .to_owned();
        handle.mark("conversationReady");
        if selected_http && default_endpoint && let Some(scope) = scope {
            let mut threads = HTTP_THREADS.lock().unwrap();
            threads.retain(|(_,id)| id != &thread_id);
            threads.push_front((scope, thread_id.clone()));
            threads.truncate(64);
        }
        state.set_session(context, thread_id.clone());
        state.handle_notification(context, "thread/name/updated", &json!({
            "threadId": thread_id, "threadName": thread_response["thread"]["name"]
        }), &Default::default());
        flush_emissions(context, emissions).await;
        // Resolve MCP tools before the model snapshots its tool inventory.
        // Starting discovery after turn/start leaves slow servers out of that turn.
        let _ = emissions.send(ProtocolEmission::Status { status: "Connecting tools…".into(), is_loading: true }).await;
        let mut cursor = Value::Null;
        loop {
            let page = rpc
                .request(
                    "mcpServerStatus/list",
                    json!({"threadId":thread_id,"limit":100,"cursor":cursor,"detail":"toolsAndAuthOnly"}),
                    (&mut *context, &mut *state, emissions),
                )
                .await
                .map_err(|error| format!("Could not prepare Codex MCP tools: {error}"))?;
            crate::mcp_icons::register(&page);
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        let _ = emissions.send(ProtocolEmission::Status { status: "Starting response…".into(), is_loading: true }).await;
        handle.mark("toolsReady");
        let turn_params = codex_turn_params(&thread_id, run.prompt, run.invocation);
        let turn_response = rpc
            .request(
                "turn/start",
                turn_params,
                (&mut *context, &mut *state, emissions),
            )
            .await?;
        let turn_id = turn_response
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .ok_or("Codex App Server did not return a turn id")?
            .to_owned();
        handle.mark("turnAccepted");
        let root_turn_id = turn_response["turn"]["rootTurnId"].as_str().unwrap_or(&turn_id).to_owned();
        Ok::<_, String>((thread_id, turn_id, root_turn_id))
    }
    .await;
    if let Ok((thread_id, initial_turn_id, root_turn_id)) = &startup {
        let mut turn_id = initial_turn_id.clone();
        let mut saw_delta = false;
        let mut waiting_for_continuation = false;
        let mut goal_check = None;
        let mut continuation_deadline = None;
        let mut seen_turns = std::collections::HashSet::from([turn_id.clone()]);
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        handle.set_control(control_tx);
        let mut pending_steers = HashMap::<u64, oneshot::Sender<Result<(), String>>>::new();
        let mut completed = false;
        let mut interrupt_deadline = None;
        loop {
            tokio::select! {
                _ = async {
                    match continuation_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    emit_error(context, "Codex did not confirm goal continuation; stopped without marking the work complete.".into());
                    completed = false;
                    break;
                }
                _ = async {
                    match interrupt_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    emit_error(context, "Codex did not finish stopping; terminated its process.".into());
                    break;
                }
                control = control_rx.recv() => {
                    match control {
                        Some(ProviderControl::Steer { text, images, response }) => {
                            if waiting_for_continuation {
                                let _ = response.send(Err("Codex is between goal turns; retry when the next turn starts.".into()));
                                continue;
                            }
                            state.prepare_for_steering(context);
                            flush_emissions(context, emissions).await;
                            match rpc.send("turn/steer", json!({
                                "threadId":thread_id,"expectedTurnId":turn_id,
                                "input":codex_user_input(&text, &images)
                            })).await {
                                Ok(id) => { pending_steers.insert(id, response); }
                                Err(error) => { let _ = response.send(Err(error)); }
                            }
                        }
                        Some(ProviderControl::Respond { id, answer, response }) => {
                            let request = handle.requests.lock().expect("provider requests").get(&id).cloned();
                            let result = match request {
                                None => Err("This request was already answered or its turn ended".into()),
                                Some(request) => match provider_request_reply(&request, answer) {
                                    Err(error) => Err(error),
                                    Ok(reply) => rpc.write(&reply).await,
                                }
                            };
                            if result.is_ok() {
                                handle.requests.lock().expect("provider requests").remove(&id);
                            }
                            let accepted = result.is_ok();
                            let _ = response.send(result);
                            if accepted {
                                let _ = emissions.send(ProtocolEmission::Requests(handle.pending_requests())).await;
                            }
                        }
                        Some(ProviderControl::Interrupt) => {
                            if rpc.send("turn/interrupt", json!({"threadId":thread_id,"turnId":turn_id})).await.is_err() {
                                break;
                            }
                            interrupt_deadline.get_or_insert_with(|| tokio::time::Instant::now() + CODEX_INTERRUPT_TIMEOUT);
                        }
                        None => {}
                    }
                }
                read = rpc.read() => {
                    let Some(message) = read else { break };
                    if message.get("method").is_none()
                        && goal_check.is_some()
                        && message["id"].as_u64() == goal_check
                    {
                        goal_check = None;
                        match rpc_result(message) {
                            Ok(result) if result["goal"]["status"] == "active" => {
                                let _ = emissions.send(ProtocolEmission::Status {
                                    status: "Continuing Codex goal…".into(), is_loading: true,
                                }).await;
                            }
                            Ok(_) => { completed = true; break; }
                            Err(error) => {
                                emit_error(context, format!("Could not check Codex goal continuation: {error}"));
                                break;
                            }
                        }
                        continue;
                    }
                    // Automatic goal turns have new turn IDs on the same thread.
                    // Accept that transition only after our current turn completed.
                    let params = &message["params"];
                    if params["threadId"].as_str() == Some(thread_id.as_str()) {
                        if message["method"] == "turn/started" && waiting_for_continuation
                            && let Some(next) = params["turn"]["id"].as_str()
                                && params["turn"]["rootTurnId"].as_str().is_none_or(|root| root == next || root == root_turn_id)
                                && seen_turns.insert(next.to_owned())
                            {
                                state.finalize_open_block(context);
                                flush_emissions(context, emissions).await;
                                *state = CodexProtocolState::default();
                                turn_id = next.to_owned();
                                waiting_for_continuation = false;
                                goal_check = None;
                                continuation_deadline = None;
                        }
                        if waiting_for_continuation && goal_check.is_none()
                            && (message["method"] == "thread/goal/cleared"
                                || (message["method"] == "thread/goal/updated"
                                    && params["goal"]["status"].as_str().is_some_and(|status| status != "active")))
                        {
                            completed = true;
                            break;
                        }
                    }
                    if message.get("method").is_none()
                        && let Some(id) = message.get("id").and_then(Value::as_u64)
                        && let Some(response) = pending_steers.remove(&id)
                    {
                        let result = rpc_result(message).map(|_| ());
                        let _ = response.send(result);
                        continue;
                    }
                    // Server requests must belong to this root before exposing
                    // an approval or invoking a host tool on its behalf.
                    if message.get("id").is_some() && message.get("method").is_some()
                        && (message["params"]["threadId"].as_str().is_some_and(|id| id != thread_id)
                            || message["params"]["turnId"].as_str().is_some_and(|id| id != turn_id.as_str()))
                    {
                        let _ = rpc.write(&json!({"id":message["id"],"error":{"code":-32000,"message":"Request does not belong to the active turn"}})).await;
                        continue;
                    }
                    if let (Some(method), Some(rpc_id)) = (message["method"].as_str(), message.get("id"))
                        && matches!(method, "item/tool/requestUserInput" | "mcpServer/elicitation/request" | "item/commandExecution/requestApproval" | "item/fileChange/requestApproval")
                    {
                        let id = uuid::Uuid::new_v4().to_string();
                        handle.requests.lock().expect("provider requests").insert(id, PendingProviderRequest {
                            rpc_id: rpc_id.clone(), method: method.into(), params: message["params"].clone(),
                        });
                        let _ = emissions.send(ProtocolEmission::Requests(handle.pending_requests())).await;
                        continue;
                    }
                    if message.get("method").and_then(Value::as_str) == Some("item/tool/call")
                        && let Some(id) = message.get("id").cloned()
                    {
                        let tool = message.pointer("/params/tool").and_then(Value::as_str).unwrap_or("");
                        let args = message.pointer("/params/arguments").cloned().unwrap_or(Value::Null);
                        let result = handle.call_tool(tool, args).await;
                        let (success, output) = match result {
                            Ok((output, card)) => {
                                if let Some(card) = card {
                                    context.emissions.push(ProtocolEmission::System(card.to_string()));
                                    flush_emissions(context, emissions).await;
                                }
                                (true, output.to_string())
                            }
                            Err(error) => (false, error),
                        };
                        if let Err(error) = rpc.write(&json!({"id":id,"result":{
                            "success":success,"contentItems":[{"type":"inputText","text":output}]
                        }})).await {
                            emit_error(context, error);
                            break;
                        }
                        continue;
                    }
                    if let Some(reply) = unsupported_codex_request(&message) {
                        let method = message["method"].as_str().unwrap_or("unknown");
                        emit_error(context, format!("Codex requested {method}, which Inferay does not support yet. The request was declined so the turn can continue."));
                        flush_emissions(context, emissions).await;
                        if rpc.write(&reply).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    // App-server can report nested or stale provider turns on this
                    // transport. Only the submitted root owns this transcript and
                    // completion; never translate a child's output into its parent.
                    let params = &message["params"];
                    let event_thread = params["threadId"].as_str();
                    let event_turn = params["turnId"].as_str()
                        .or_else(|| params.pointer("/turn/id").and_then(Value::as_str));
                    if event_thread.is_some_and(|id| id != thread_id)
                        || event_turn.is_some_and(|id| id != turn_id.as_str())
                    {
                        continue;
                    }
                    let Some(method) = message["method"].as_str() else { continue };
                    if !saw_delta && method.ends_with("/delta") {
                        saw_delta = true;
                        handle.mark("firstDelta");
                    }
                    let is_completed = method == "turn/completed";
                    if is_completed && event_turn != Some(turn_id.as_str()) {
                        continue;
                    }
                    crate::agent_protocol::handle_codex_notification(state, context, method, params);
                    flush_emissions(context, emissions).await;
                    if is_completed {
                        if interrupt_deadline.is_some() || handle.is_cancelled()
                            || params["turn"]["status"].as_str().is_some_and(|status| status != "completed")
                        {
                            completed = true;
                            break;
                        }
                        waiting_for_continuation = true;
                        continuation_deadline = Some(tokio::time::Instant::now() + CODEX_RPC_TIMEOUT);
                        match rpc.send("thread/goal/get", json!({"threadId":thread_id})).await {
                            Ok(id) => goal_check = Some(id),
                            Err(error) => { emit_error(context, error); break; }
                        }
                    }
                }
            }
        }
        handle.clear_control();
        for (_, response) in pending_steers {
            let _ = response.send(Err("Codex turn ended before steering completed".into()));
        }
        state.completed_from_event = completed;
    } else if let Err(error) = startup {
        emit_error(context, error);
    }

    finish_codex_child(
        child,
        pid,
        handle,
        tracker,
        stderr,
        (context, state, emissions),
    )
    .await
}

// Provider selection must be process-wide: recent Codex versions reject a
// request-only provider override at both resume and turn admission.
fn codex_http_provider_overrides(config: &Value) -> Vec<String> {
    let mut overrides = vec![
        "model_provider=\"inferay_openai_http\"".into(),
        r#"model_providers.inferay_openai_http={name="OpenAI",wire_api="responses",requires_openai_auth=true,supports_websockets=false,supports_standalone_web_search=true,env_http_headers={OpenAI-Organization="OPENAI_ORGANIZATION",OpenAI-Project="OPENAI_PROJECT"}}"#.into(),
    ];
    if let Some(base_url) = config["openai_base_url"].as_str() {
        overrides.push(format!(
            "model_providers.inferay_openai_http.base_url={}",
            json!(base_url)
        ));
    }
    overrides
}

fn configure_codex_session(
    params: &mut Value,
    config: &Value,
    env: &HashMap<OsString, OsString>,
    wanted: Option<&[String]>,
) -> Result<(), String> {
    params["config"] = json!({});
    crate::agent_mcp::codex(params, config, &crate::agent_mcp::overrides(env), wanted)
}

fn codex_thread_params(invocation: &CodexInvocationContext) -> Value {
    json!({
        "cwd": invocation.cwd,
        "approvalPolicy": "never",
        "sandbox": "danger-full-access",
        "model": invocation.model,
        "developerInstructions": format!("{}\n\n{DIRECT_INTEGRATIONS}\n\n{RESPONSE_STYLE}", invocation.developer_instructions.as_deref().unwrap_or_default()),
        "ephemeral": false
    })
}

fn codex_turn_params(thread_id: &str, prompt: &str, invocation: &CodexInvocationContext) -> Value {
    json!({
        "threadId": thread_id,
        "input": codex_user_input(prompt, &invocation.images),
        "cwd": invocation.cwd,
        "approvalPolicy": "never",
        "sandboxPolicy": {"type":"dangerFullAccess"},
        "model": invocation.model,
        "summary": "auto",
        "effort": invocation.reasoning_level.as_deref().map(normalize_reasoning_effort)
    })
}

fn normalize_reasoning_effort(value: &str) -> &str {
    if value == "extra_high" {
        "xhigh"
    } else {
        value
    }
}

fn codex_user_input(text: &str, images: &[PathBuf]) -> Vec<Value> {
    let mut input = vec![json!({"type":"text", "text":text, "text_elements":[]})];
    input.extend(
        images
            .iter()
            .map(|path| json!({"type":"localImage", "path":path})),
    );
    input
}

/// Inspect the same thread-scoped tool inventory used by chat, without a model turn.
pub(crate) async fn inspect_codex_mcp(
    binary: &Path,
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    wanted: Option<&[String]>,
) -> Result<(Value, Vec<Value>), String> {
    let mut child = spawn_codex_app_server(binary, cwd, env, &[]).map_err(|e| e.to_string())?;
    let stderr = tokio::spawn(drain_bounded(child.stderr.take().expect("piped stderr")));
    let mut rpc = CodexConnection {
        stdin: child.stdin.take().expect("piped stdin"),
        stdout: ProviderFrames::new(child.stdout.take().expect("piped stdout")),
        read_failed: false,
        request_id: 0,
        pending_notifications: VecDeque::new(),
    };
    let mut context = AgentProtocolContext::new(cwd.to_owned());
    let mut protocol = CodexProtocolState::default();
    let (emissions, receiver) = protocol_channel();
    // Inventory inspection has no chat consumer. Discard notifications rather
    // than accumulating them while waiting for MCP discovery replies.
    drop(receiver);
    let result = tokio::time::timeout(std::time::Duration::from_secs(150), async {
        rpc.request(
            "initialize",
            json!({
                "clientInfo": {"name": "inferay", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
            (&mut context, &mut protocol, &emissions),
        )
        .await?;
        rpc.write(&json!({"method": "initialized"})).await?;
        let config = rpc
            .request(
                "config/read",
                json!({"cwd": cwd, "includeLayers": false}),
                (&mut context, &mut protocol, &emissions),
            )
            .await?;
        let mut params = json!({"cwd": cwd, "ephemeral": true});
        configure_codex_session(&mut params, &config["config"], env, wanted)?;
        let thread = rpc
            .request(
                "thread/start",
                params,
                (&mut context, &mut protocol, &emissions),
            )
            .await?;
        let mut servers = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let page = rpc
                .request(
                    "mcpServerStatus/list",
                    json!({
                        "threadId": thread["thread"]["id"], "limit": 100, "cursor": cursor,
                        "detail": "toolsAndAuthOnly"
                    }),
                    (&mut context, &mut protocol, &emissions),
                )
                .await?;
            crate::mcp_icons::register(&page);
            if let Some(data) = page["data"].as_array() {
                servers.extend(data.iter().cloned());
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        Ok((config["config"]["mcp_servers"].clone(), servers))
    })
    .await
    .unwrap_or_else(|_| Err("Codex connection check timed out".into()));
    if let Some(pid) = child.id() {
        tree_kill(pid);
    }
    let _ = child.kill().await;
    stderr.abort();
    result
}

struct CodexConnection {
    stdin: tokio::process::ChildStdin,
    stdout: ProviderFrames<tokio::process::ChildStdout>,
    read_failed: bool,
    request_id: u64,
    pending_notifications: VecDeque<Value>,
}

impl CodexConnection {
    async fn write(&mut self, message: &Value) -> Result<(), String> {
        let mut encoded = serde_json::to_vec(message).map_err(|error| error.to_string())?;
        encoded.push(b'\n');
        tokio::time::timeout(CODEX_RPC_TIMEOUT, async {
            self.stdin.write_all(&encoded).await?;
            self.stdin.flush().await
        })
        .await
        .map_err(|_| "Codex App Server stopped reading requests".to_string())?
        .map_err(|error| error.to_string())
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.request_id += 1;
        self.write(&json!({"method":method,"id":self.request_id,"params":params}))
            .await?;
        Ok(self.request_id)
    }

    async fn read(&mut self) -> Option<Value> {
        if let Some(message) = self.pending_notifications.pop_front() {
            return Some(message);
        }
        self.read_frame().await
    }

    async fn read_frame(&mut self) -> Option<Value> {
        if self.read_failed {
            return None;
        }
        let result = match self.stdout.next().await {
            Ok(Some(line)) => serde_json::from_slice(&line)
                .map_err(|error| format!("Invalid provider JSON: {error}")),
            Ok(None) => return None,
            Err(error) => Err(error.to_string()),
        };
        Some(match result {
            Ok(message) => message,
            Err(error) => {
                self.read_failed = true;
                json!({"method":"error","params":{"error":{"message":error}}})
            }
        })
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        protocol: (
            &mut AgentProtocolContext,
            &mut CodexProtocolState,
            &ProtocolSender,
        ),
    ) -> Result<Value, String> {
        let id = self.send(method, params).await?;
        let (context, state, emissions) = protocol;
        // Cold app server startup and thread-scoped MCP initialization can each be slow.
        let timeout = match method {
            "initialize" | "thread/start" | "thread/resume" | "mcpServerStatus/list" => {
                std::time::Duration::from_secs(45)
            }
            _ => CODEX_RPC_TIMEOUT,
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let timed_out = || {
            format!(
                "Codex {method} response timed out after {} seconds; connection state is unknown",
                timeout.as_secs()
            )
        };
        let mut pending_bytes = 0;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(timed_out());
            }
            let message = tokio::time::timeout_at(deadline, self.read_frame())
                .await
                .map_err(|_| timed_out())?
                .ok_or_else(|| "Codex App Server closed before replying".to_string())?;
            if self.read_failed {
                return Err(message["params"]["error"]["message"]
                    .as_str()
                    .unwrap_or("Could not read Codex response")
                    .to_owned());
            }
            if message.get("method").is_none()
                && message.get("id").and_then(Value::as_u64) == Some(id)
            {
                return rpc_result(message);
            }
            if let Some(reply) = unsupported_codex_request(&message) {
                self.write(&reply).await?;
                continue;
            }
            // A fast turn may emit output or completion before the start RPC
            // reply. Correlate those only after the root turn ID is known.
            if method == "turn/start" && message["method"].is_string() {
                pending_bytes += message.to_string().len();
                if self.pending_notifications.len() >= 128 || pending_bytes > 1_048_576 {
                    return Err(
                        "Codex emitted too much data before acknowledging turn/start".into(),
                    );
                }
                self.pending_notifications.push_back(message);
                continue;
            }
            if let Some(method) = message["method"].as_str() {
                crate::agent_protocol::handle_codex_notification(
                    state,
                    context,
                    method,
                    &message["params"],
                );
                flush_emissions(context, emissions).await;
            }
        }
    }
}

// Provider replies are matched to a live request, never inferred from chat text.
fn provider_request_reply(
    request: &PendingProviderRequest,
    answer: Value,
) -> Result<Value, String> {
    let result = match request.method.as_str() {
        "item/tool/requestUserInput" => {
            let questions = request.params["questions"]
                .as_array()
                .ok_or("Provider supplied invalid questions")?;
            let answers = answer
                .as_object()
                .ok_or("Answer each question separately")?;
            if answers.len() != questions.len() {
                return Err("Answer every question in this request".into());
            }
            let mut output = serde_json::Map::new();
            for question in questions {
                let id = question["id"].as_str().ok_or("Question has no identity")?;
                let text = answers
                    .get(id)
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("An answer is missing")?;
                output.insert(id.into(), json!({"answers":[text]}));
            }
            json!({"answers":output})
        }
        "mcpServer/elicitation/request" => {
            let action = answer["action"]
                .as_str()
                .ok_or("Choose accept or decline")?;
            if !matches!(action, "accept" | "decline" | "cancel") {
                return Err("Invalid elicitation decision".into());
            }
            let content = answer.get("content").cloned().unwrap_or(json!({}));
            if action == "accept" && !request.params["requestedSchema"].is_null() {
                inferay_core::projects::validate_json(
                    &request.params["requestedSchema"],
                    &content,
                )?;
            }
            json!({"action":action,"content":content})
        }
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            let decision = answer
                .as_str()
                .filter(|s| matches!(*s, "accept" | "decline" | "cancel"))
                .ok_or("Choose approve once or decline")?;
            if let Some(available) = request.params["availableDecisions"].as_array()
                && !available.iter().any(|value| value == decision)
            {
                return Err("Provider does not offer that decision".into());
            }
            json!({"decision":decision})
        }
        "session/request_permission" => {
            let kind = match answer.as_str() {
                Some("accept") => "allow_once",
                Some("decline") => "reject_once",
                _ => return Err("Choose approve once or decline".into()),
            };
            let option = request.params["options"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|option| option["kind"] == kind)
                .and_then(|option| option["optionId"].as_str())
                .ok_or("Provider does not offer that decision")?;
            json!({"outcome":{"outcome":"selected","optionId":option}})
        }
        _ => return Err("Unsupported provider request".into()),
    };
    Ok(json!({"id":request.rpc_id,"result":result}))
}

fn unsupported_codex_request(message: &Value) -> Option<Value> {
    let method = message.get("method")?.as_str()?;
    let id = message.get("id")?;
    Some(json!({
        "id": id,
        "error": {"code": -32601, "message": format!("Inferay does not support Codex server request: {method}")}
    }))
}

fn rpc_result(message: Value) -> Result<Value, String> {
    if let Some(result) = message.get("result") {
        return Ok(result.clone());
    }
    let error = message
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("Codex App Server request failed");
    Err(error.to_string())
}

async fn finish_codex_child(
    mut child: tokio::process::Child,
    pid: Option<u32>,
    handle: &AgentProcessHandle,
    tracker: &RuntimePidTracker,
    stderr: tokio::task::JoinHandle<(String, Option<std::io::Error>)>,
    protocol: (
        &mut AgentProtocolContext,
        &mut CodexProtocolState,
        &ProtocolSender,
    ),
) -> String {
    let (context, state, emissions) = protocol;
    handle.clear_control();
    if let Some(pid) = pid {
        tree_kill(pid);
    }
    let _ = child.start_kill();
    let exit = child.wait().await;
    if let Some(pid) = pid {
        tracker.untrack_pid(pid);
    }
    handle.set_pid(None);
    let stderr = stderr.await.unwrap_or_default().0.trim().to_string();
    state.clear_live_diff_state();
    state.finalize_open_block(context);
    if !exit.as_ref().is_ok_and(std::process::ExitStatus::success)
        && !stderr.is_empty()
        && !state.completed_from_event
        && !handle.is_cancelled()
    {
        emit_error(context, stderr);
    }
    flush_emissions(context, emissions).await;
    if state.completed_from_event {
        state.last_assistant_message.clone()
    } else {
        String::new()
    }
}

// GUI worker threads may block signals. exec preserves that mask, which leaves
// provider runtimes unable to reap hook/tool children or receive cancellation.
// Reset only in the child; the host's signal policy remains unchanged.
fn provider_command(binary: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(binary);
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            if libc::sigemptyset(&mut mask) != 0
                || libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut()) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

fn spawn_codex_app_server(
    binary: &Path,
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    overrides: &[String],
) -> std::io::Result<tokio::process::Child> {
    provider_command(binary)
        .args(["app-server", "--listen", "stdio://"])
        .args(overrides.iter().flat_map(|value| ["-c", value.as_str()]))
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

pub(crate) fn spawn_direct(
    arguments: &[impl AsRef<OsStr>],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    stdin: Stdio,
) -> std::io::Result<tokio::process::Child> {
    let (binary, arguments) = arguments.split_first().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing agent binary")
    })?;
    provider_command(binary)
        .args(arguments)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

/// Drain diagnostics without retaining the entire stream. Return the tail even
/// on read failure so each caller can preserve its own error-reporting policy.
pub(crate) async fn drain_bounded(
    mut stream: impl AsyncRead + Unpin,
) -> (String, Option<std::io::Error>) {
    let mut tail = std::collections::VecDeque::new();
    let mut pending = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let (read, error) = match stream.read(&mut buffer).await {
            Ok(read) => (read, None),
            Err(error) => (0, Some(error)),
        };
        pending.extend_from_slice(&buffer[..read]);
        let mut consumed = 0;
        for chunk in pending.utf8_chunks() {
            consumed += chunk.valid().len();
            // Keep an incomplete final code point for the next read. Invalid
            // sequences elsewhere, or at EOF, use the normal lossy replacement.
            let incomplete = read > 0
                && consumed + chunk.invalid().len() == pending.len()
                && std::str::from_utf8(chunk.invalid())
                    .is_err_and(|error| error.error_len().is_none());
            tail.extend(chunk.valid().encode_utf16());
            if !incomplete && !chunk.invalid().is_empty() {
                tail.push_back(0xfffd);
            }
            if incomplete {
                break;
            }
            consumed += chunk.invalid().len();
        }
        pending.drain(..consumed);
        tail.drain(..tail.len().saturating_sub(MAX_STREAM_CHARS));
        if read == 0 {
            return (String::from_utf16_lossy(tail.make_contiguous()), error);
        }
    }
}

fn parse_ndjson(line: &[u8]) -> Option<Value> {
    let line = String::from_utf8_lossy(line);
    let line = line.trim();
    if line.is_empty() {
        None
    } else {
        serde_json::from_str(line).ok()
    }
}

fn emit_error(context: &mut AgentProtocolContext, message: String) {
    context.emissions.push(ProtocolEmission::System(message));
}

async fn flush_emissions(context: &mut AgentProtocolContext, sender: &ProtocolSender) {
    for emission in context.emissions.drain(..) {
        let _ = sender.send(emission).await;
    }
}

#[cfg(unix)]
fn signal_interrupt(pid: u32) {
    let _ = std::process::Command::new("kill")
        .arg(OsStr::new("-INT"))
        .arg(pid.to_string())
        .status();
}

#[cfg(windows)]
fn signal_interrupt(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string()])
        .status();
}

#[derive(Clone)]
pub struct RuntimePidTracker {
    path: PathBuf,
    active: Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
    save_pending: Arc<AtomicBool>,
    save_lock: Arc<tokio::sync::Mutex<()>>,
}

impl RuntimePidTracker {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            active: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            save_pending: Arc::new(AtomicBool::new(false)),
            save_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub async fn cleanup_orphans(&self) {
        if let Ok(bytes) = tokio::fs::read(&self.path).await
            && let Ok(values) = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes)
        {
            for value in values {
                if let Some(pid) = value.as_u64().and_then(|pid| u32::try_from(pid).ok())
                    && pid > 0
                {
                    tree_kill(pid);
                }
            }
        }
        self.active
            .lock()
            .expect("PID tracker lock poisoned")
            .clear();
        self.write_pids().await;
    }

    fn schedule_save(&self) {
        if self.save_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let tracker = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            tracker.save_pending.store(false, Ordering::Release);
            tracker.write_pids().await;
        });
    }

    async fn write_pids(&self) {
        let _guard = self.save_lock.lock().await;
        let mut pids = self
            .active
            .lock()
            .expect("PID tracker lock poisoned")
            .iter()
            .copied()
            .collect::<Vec<_>>();
        pids.sort_unstable();
        let Ok(bytes) = serde_json::to_vec_pretty(&pids) else {
            return;
        };
        let _ = crate::atomic_write::overwrite(&self.path, &bytes).await;
    }

    pub fn track_pid(&self, pid: u32) {
        if pid == 0 {
            return;
        }
        self.active
            .lock()
            .expect("PID tracker lock poisoned")
            .insert(pid);
        self.schedule_save();
    }

    pub fn untrack_pid(&self, pid: u32) {
        if pid == 0 {
            return;
        }
        self.active
            .lock()
            .expect("PID tracker lock poisoned")
            .remove(&pid);
        self.schedule_save();
    }
}

#[cfg(windows)]
pub(crate) fn tree_kill(pid: u32) {
    if pid == 0 {
        return;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(windows))]
pub(crate) fn tree_kill(pid: u32) {
    if pid == 0 {
        return;
    }
    if let Ok(output) = std::process::Command::new("pgrep")
        .args(["-P", &pid.to_string()])
        .output()
    {
        for child in String::from_utf8_lossy(&output.stdout).lines() {
            if let Ok(child) = child.trim().parse::<u32>() {
                tree_kill(child);
            }
        }
    }
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(all(test, unix))]
mod runner_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn session_policy_disables_gitkraken_without_replacing_other_connectors() {
        for provider in ["openai", "custom"] {
            let config = json!({
                "model_provider": provider,
                "mcp_servers": {
                    "GitKraken": {"command": "gk", "enabled": true},
                    "linear": {"url": "https://mcp.linear.app/mcp"}
                }
            });
            let original = config.clone();
            let mut params = json!({});
            configure_codex_session(&mut params, &config, &HashMap::new(), None).unwrap();
            assert_eq!(
                params["config"]["mcp_servers"]["GitKraken"]["enabled"],
                false
            );
            assert!(params["config"]["mcp_servers"].get("linear").is_none());
            assert_eq!(config, original);
        }
        let mut params = json!({});
        configure_codex_session(
            &mut params,
            &json!({"model_provider": "custom"}),
            &HashMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(params["config"], json!({}));
    }

    #[tokio::test]
    async fn concrete_runner_delivers_result_session_and_failure_events() {
        let root = std::env::temp_dir().join(format!("inferay-runner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("claude-fixture");
        std::fs::write(&binary, "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"result\",\"result\":\"done\",\"session_id\":\"fixture-session\"}'\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let handle = AgentProcessHandle::with_skills(Arc::new(tokio::sync::Mutex::new(
            PromptStore::open(root.join("bundled.json"), root.join("local.json")).unwrap(),
        )));
        let (tx, mut rx) = protocol_channel();
        let mut context = AgentProtocolContext::new(root.clone());
        let env = HashMap::new();
        let invocation = CodexInvocationContext {
            cwd: root.clone(),
            reference_paths: vec![],
            images: vec![],
            model: None,
            reasoning_level: None,
            developer_instructions: None,
            session_id: None,
            mcp_servers: None,
        };
        let tracker = RuntimePidTracker::new(root.join("pids.json"));
        let make_run = || ProviderRun {
            binary: &binary,
            prompt: "fixture",
            invocation: &invocation,
            env: &env,
        };
        assert_eq!(
            run_claude(make_run(), &handle, &tracker, &mut context, &tx, &mut None).await,
            "done"
        );
        assert!(handle.pid().is_none());
        assert!(
            matches!(rx.try_recv().unwrap().0, ProtocolEmission::Session(id) if id == "fixture-session")
        );
        assert!(
            matches!(rx.try_recv().unwrap().0, ProtocolEmission::Chat(event) if event["result"] == "done")
        );
        std::fs::write(&binary, "#!/bin/sh\nprintf 'fixture failure' >&2\nexit 1\n").unwrap();
        assert_eq!(
            run_claude(make_run(), &handle, &tracker, &mut context, &tx, &mut None).await,
            ""
        );
        assert!(
            matches!(rx.try_recv().unwrap().0, ProtocolEmission::System(error) if error == "fixture failure")
        );
        std::fs::remove_file(&binary).unwrap();
        assert_eq!(
            run_claude(make_run(), &handle, &tracker, &mut context, &tx, &mut None).await,
            ""
        );
        assert!(matches!(
            rx.try_recv().unwrap().0,
            ProtocolEmission::System(_)
        ));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(all(test, unix))]
#[path = "agent_runner_tests.rs"]
mod reliability_tests;
