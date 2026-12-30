//! Live chat transport uses shared transcript admission and native task lifetimes.
use super::*;
use crate::backend::{Backend, RUNTIME};
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use inferay_core::chat_protocol::{ChatMessageBuffer, ChatTranscriptMessage};
use inferay_presentation::transcript::{ChatReplica, TranscriptAdmission};
use rune::Tx;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

pub(crate) struct Command {
    pub message: Value,
    pub completed: tokio::sync::oneshot::Sender<Result<(), String>>,
}

const UPDATE_CAPACITY: usize = 8;

#[cfg_attr(test, derive(Clone))]
pub(crate) struct Update {
    changed: Option<(usize, Vec<ChatTranscriptMessage>)>,
    total: Option<usize>,
    notice: Option<String>,
    commands: Option<tokio::sync::mpsc::Sender<Command>>,
    run_status: ChatRunStatus,
    terminal: bool,
    rejected: Vec<String>,
    prior_activity: Vec<(ChatRunStatus, bool)>,
    refresh_title: bool,
    queue: Option<Vec<Value>>,
    requests: Option<Vec<Value>>,
}

impl Update {
    // Each admitted patch replaces a suffix. Keep the earliest untouched prefix
    // and the newest suffix before performing Markdown and syntax preparation.
    fn merge(&mut self, next: Self) {
        let mut previous = std::mem::replace(self, next);
        self.rejected.append(&mut previous.rejected);
        self.changed = match (previous.changed, self.changed.take()) {
            (Some((start, mut earlier)), Some((new_start, newer))) if new_start > start => {
                assert!(new_start - start <= earlier.len());
                earlier.truncate(new_start - start);
                earlier.extend(newer);
                Some((start, earlier))
            }
            (_, Some(changed)) | (Some(changed), None) => Some(changed),
            (None, None) => None,
        };
        self.total = self.total.or(previous.total);
        self.queue = self.queue.take().or(previous.queue);
        self.requests = self.requests.take().or(previous.requests);
        self.refresh_title |= previous.refresh_title;
        let mut activity = previous.prior_activity;
        activity.push((previous.run_status, previous.terminal));
        activity.append(&mut self.prior_activity);
        self.prior_activity = activity;
    }
}

pub(crate) fn request_fields(request: &Value) -> Vec<(String, String)> {
    if request["method"] == "item/tool/requestUserInput" {
        return request["params"]["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|question| {
                let id = question["id"].as_str()?;
                let mut label = question["question"].as_str().unwrap_or(id).to_owned();
                if let Some(options) = question["options"].as_array() {
                    let options: Vec<_> = options
                        .iter()
                        .filter_map(|option| option["label"].as_str())
                        .collect();
                    if !options.is_empty() {
                        label.push_str(&format!(" ({})", options.join(" / ")));
                    }
                }
                Some((id.into(), label))
            })
            .collect();
    }
    request["params"]["requestedSchema"]["properties"]
        .as_object()
        .into_iter()
        .flat_map(|properties| properties.iter())
        .map(|(name, schema)| {
            (
                name.clone(),
                format!(
                    "{} ({}){}",
                    schema["description"].as_str().unwrap_or(name),
                    schema["type"].as_str().unwrap_or("JSON"),
                    schema["enum"]
                        .as_array()
                        .map(|values| format!(
                            " — {}",
                            values
                                .iter()
                                .map(|value| value
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| value.to_string()))
                                .collect::<Vec<_>>()
                                .join(" / ")
                        ))
                        .unwrap_or_default()
                ),
            )
        })
        .collect()
}

impl Workspace {
    pub(crate) fn answer_provider_request(&mut self, index: usize, id: String, accept: bool) {
        let chat = &mut self.conversations[index];
        if chat.request_task.is_some() {
            return;
        }
        let Some(request) = chat.requests.iter().find(|request| request["id"] == id) else {
            return;
        };
        let (Some(backend), Some(pane)) = (self.backend.get().cloned(), chat.pane.clone()) else {
            return;
        };
        let field_text = |field: &str| {
            chat.request_inputs
                .get(&format!("{id}/{field}"))
                .map(|input| input.content().to_owned())
                .unwrap_or_default()
        };
        let answer = if request["method"] == "item/tool/requestUserInput" {
            let mut values = serde_json::Map::new();
            for (field, _) in request_fields(request) {
                let text = field_text(&field);
                values.insert(field, json!(text));
            }
            Value::Object(values)
        } else if request["method"] == "mcpServer/elicitation/request" {
            let mut content = serde_json::Map::new();
            if accept {
                for (field, _) in request_fields(request) {
                    let text = field_text(&field);
                    let schema = &request["params"]["requestedSchema"]["properties"][&field];
                    let required = request["params"]["requestedSchema"]["required"]
                        .as_array()
                        .is_some_and(|fields| fields.iter().any(|value| value == &field));
                    if text.is_empty() && !required {
                        continue;
                    }
                    let value = if schema["type"] == "string" {
                        json!(text)
                    } else {
                        match serde_json::from_str(&text) {
                            Ok(value) => value,
                            Err(_) => {
                                chat.error = Some(format!("Enter a valid value for {field}"));
                                return;
                            }
                        }
                    };
                    content.insert(field, value);
                }
            }
            json!({"action":if accept {"accept"} else {"decline"},"content":content})
        } else {
            json!(if accept { "accept" } else { "decline" })
        };
        let target_pane = pane.clone();
        chat.request_task = Some(crate::task::spawn(
            async move {
                let pane =
                    url::form_urlencoded::byte_serialize(pane.as_bytes()).collect::<String>();
                backend
                    .request(
                        reqwest::Method::POST,
                        &format!("/api/chat-requests/{pane}"),
                        Some(json!({"requestId":id,"answer":answer})),
                    )
                    .await
            },
            move |view: &mut Workspace, result, _| {
                let chat = &mut view.conversations[index];
                if chat.closed || chat.pane.as_ref() != Some(&target_pane) {
                    return;
                }
                chat.request_task = None;
                if let Err(error) = result {
                    chat.error = Some(format!("Could not answer request: {error:#}"));
                }
            },
        ));
    }

    pub(crate) fn update_queued_message(
        &mut self,
        index: usize,
        id: String,
        text: Option<String>,
        retry: bool,
    ) {
        let text = text.map(|text| text.trim().to_owned());
        if text.as_ref().is_some_and(|text| text.is_empty()) {
            return;
        }
        let chat = &mut self.conversations[index];
        if chat.queue_task.is_some()
            || !chat.queue.iter().any(|message| {
                message["id"].as_str() == Some(&id)
                    && !message["transient"].as_bool().unwrap_or(false)
            })
        {
            return;
        }
        let (Some(backend), Some(pane)) = (self.backend.get().cloned(), chat.pane.clone()) else {
            chat.error =
                Some("Chat is connecting. Try updating the message again when connected.".into());
            return;
        };
        chat.error = None;
        let updated_id = id.clone();
        let updated_text = text.clone();
        let original = chat
            .queue
            .iter()
            .find(|message| message["id"].as_str() == Some(&id))
            .cloned();
        let target_pane = pane.clone();
        chat.queue_task = Some(crate::task::spawn(
            async move {
                let encoded = url::form_urlencoded::byte_serialize(pane.as_bytes())
                    .collect::<String>()
                    .replace('+', "%20");
                backend
                    .request(
                        reqwest::Method::PATCH,
                        &format!("/api/chat-queues/{encoded}"),
                        Some(json!({"action":if retry {"retry"} else if text.is_some() {"edit"} else {"remove"},"id":id,"text":text})),
                    )
                    .await
            },
            move |view: &mut Workspace, result, _| {
                let chat = &mut view.conversations[index];
                if chat.pane.as_ref() != Some(&target_pane) {
                    return;
                }
                chat.queue_task = None;
                match result {
                    Ok(_) => {
                        if let Some(text) = &updated_text {
                            if let Some(message) = chat
                                .queue
                                .iter_mut()
                                .find(|message| message["id"].as_str() == Some(&updated_id))
                                && Some(&*message) == original.as_ref()
                            {
                                message["text"] = text.clone().into();
                                message["displayText"] = text.clone().into();
                            }
                        } else {
                            chat.queue
                                .retain(|message| message["id"].as_str() != Some(&updated_id));
                        }
                        if chat.queue_editor.as_ref().is_some_and(|(id, input)| {
                            id == &updated_id
                                && updated_text
                                    .as_deref()
                                    .is_none_or(|text| input.content().trim() == text)
                        }) {
                            chat.queue_editor = None;
                        }
                    }
                    Err(error) => {
                        chat.error = Some(format!("Could not update queued message: {error:#}"))
                    }
                }
            },
        ));
    }

    pub(crate) fn attach_images(&mut self, index: usize, paths: Vec<std::path::PathBuf>) {
        let chat = &mut self.conversations[index];
        for path in paths {
            if !matches!(
                path.extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            ) {
                chat.error = Some("Choose PNG, JPEG, WebP, or GIF images.".into());
                continue;
            }
            if !chat.images.contains(&path) {
                chat.images.push(path);
            }
        }
    }

    pub(crate) fn pick_chat_images(&mut self, index: usize, _tx: &mut Tx) {
        crate::platform::prompt_for_paths(
            crate::platform::PathPrompt {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some("Attach images"),
            },
            move |s: &mut Workspace, paths, _| {
                if let Some(paths) = paths {
                    s.attach_images(index, paths);
                }
            },
        );
    }

    pub(crate) fn send_chat(&mut self, index: usize, stop: bool, tx: &mut Tx) {
        // Every message runs on the account its project assigns, so moving a
        // project to another account carries its chats along.
        let chat = &self.conversations[index];
        let account = self.chat_account(chat.project, chat.config.agent_kind.as_str());
        let chat = &mut self.conversations[index];
        chat.config.account = account;
        if chat.sending {
            return;
        }
        let text = chat.input.content().to_owned();
        if !stop && text.trim().is_empty() && chat.images.is_empty() {
            return;
        }
        let (Some(commands), Some(pane), Some(backend)) = (
            chat.commands.clone(),
            chat.pane.clone(),
            self.backend.get().cloned(),
        ) else {
            chat.error =
                Some("Chat is connecting. Your draft is kept; try again when connected.".into());
            return;
        };
        let config = chat.config.clone();
        chat.sending = true;
        chat.error = None;
        let local_command = text.split_whitespace().next().is_some_and(|command| {
            ["/help", "/clear", "/exit", "/btw"]
                .iter()
                .any(|local| command.eq_ignore_ascii_case(local))
        });
        let started = !stop
            && !local_command
            && chat.run.begin(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            );
        let message_id = if !stop && !local_command {
            let echo = crate::transcript::Row::outgoing(&text, &chat.images);
            let id = echo.message.id.clone();
            chat.transcript.pending.push(echo);
            tx.scroll_to_bottom(super::conversation::transcript_key(index));
            Some(id)
        } else {
            None
        };
        let sent_id = message_id.clone();
        let sent_text = text.clone();
        let mut text = text;
        if !stop
            && !local_command
            && let Some(selection) = &chat.map_selection
        {
            text.push_str(&selection.context());
        }
        let sent_images = chat.images.clone();
        let images = sent_images.clone();
        // The box empties as the message leaves, and so does the saved draft,
        // so a restart never offers a sent message again. A failed send puts
        // the text back.
        if !stop {
            chat.input.clear();
            chat.images.clear();
        }
        chat.command_task = Some(crate::task::spawn(
            async move {
                let message = if stop {
                    json!({"type":"chat:stop", "paneId":pane})
                } else {
                    let mut preferences = serde_json::to_value(&config)?;
                    preferences["paneId"] = pane.clone().into();
                    preferences["prepareSend"] = true.into();
                    let saved = backend
                        .request(
                            reqwest::Method::POST,
                            "/api/native/provider-config",
                            Some(preferences),
                        )
                        .await?;
                    let uploaded: Vec<String> = futures_util::stream::iter(images)
                        .map(|path| async {
                            backend.upload_image(path, "/api/upload-temp").await?["path"]
                                .as_str()
                                .map(str::to_owned)
                                .ok_or_else(|| anyhow::anyhow!("Image upload returned no path"))
                        })
                        .buffered(3)
                        .try_collect()
                        .await?;
                    let mut message = json!({"images":uploaded,"type":"chat:send", "messageId":message_id, "paneId":pane, "text":text,
                        "agentKind":config.agent_kind, "model":config.model, "reasoningLevel":config.reasoning_level,
                        "account":config.account});
                    if let Some(cwd) = saved["cwd"].as_str() {
                        message["cwd"] = cwd.into();
                    }
                    message["referencePaths"] = saved["referencePaths"].clone();
                    message
                };
                let (completed, result) = tokio::sync::oneshot::channel();
                commands
                    .send(Command { message, completed })
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("Chat disconnected before the request was sent")
                    })?;
                result
                    .await
                    .map_err(|_| anyhow::anyhow!("Chat disconnected before the request was sent"))?
                    .map_err(anyhow::Error::msg)
            },
            move |view: &mut Workspace, result, tx| {
                let chat = &mut view.conversations[index];
                chat.sending = false;
                let mut restored = false;
                match result {
                    Ok(()) if !stop => {
                        tx.scroll_to_bottom(super::conversation::transcript_key(index));
                    }
                    Ok(()) => {}
                    Err(error) => {
                        if let Some(id) = sent_id {
                            chat.transcript.pending.retain(|echo| echo.message.id != id);
                        }
                        if started {
                            chat.run.submission_failed();
                        }
                        if !stop && chat.input.content().is_empty() && chat.images.is_empty() {
                            chat.input.set_content(&sent_text);
                            chat.images = sent_images;
                            restored = true;
                        }
                        chat.error = Some(format!(
                            "Could not {}: {error:#}",
                            if stop {
                                "stop generation"
                            } else {
                                "send message"
                            }
                        ))
                    }
                }
                if restored {
                    view.draft_changed(index);
                }
            },
        ));
        if !stop {
            self.draft_changed(index);
        }
    }

    pub(crate) fn connect_chat(&mut self, index: usize) {
        self.track_draft(index, false);
        let chat = &mut self.conversations[index];
        if chat.live_task.is_some() {
            return;
        }
        let Some(pane) = chat.pane.clone() else {
            return;
        };
        let backend = self.backend.clone();
        let profile = self.profile.clone();
        let (updates, mut incoming) = tokio::sync::mpsc::channel(UPDATE_CAPACITY);
        let mut window_limit = chat.transcript.rows().len().max(200);
        RUNTIME.spawn(async move {
            let mut replica = ChatReplica::window(window_limit);
            let mut buffer = ChatMessageBuffer::default();
            let mut queue = json!([]);
            let mut status = ChatRunStatus::default();
            let mut failures = 0u32;
            loop {
                let connected_at = std::time::Instant::now();
                let session = async {
                    let backend = backend
                        .get_or_try_init(|| Backend::connect(profile.clone()))
                        .await?;
                    let mut socket = backend.chat_socket().await?;
                    let (commands, mut pending) = tokio::sync::mpsc::channel::<Command>(1);
                    let mut ready = false;
                    let reconnect = replica.reconnect(&pane);
                    socket.send(Message::Text(reconnect.to_string().into())).await?;
                    loop {
                        let frame = tokio::select! {
                            frame = socket.next() => match frame { Some(frame) => frame, None => break },
                            Some(command) = pending.recv(), if ready => {
                                let result = socket.send(Message::Text(command.message.to_string().into())).await;
                                let failed = result.is_err();
                                let _ = command.completed.send(result.map_err(|error| error.to_string()));
                                if failed { break; }
                                continue;
                            }
                        };
                        let event: Value = match frame? {
                            Message::Text(text) => serde_json::from_str(text.as_str())?,
                            Message::Close(_) => break,
                            _ => continue,
                        };
                        let Some(plan) = replica.event(&event, &pane, &status) else {
                            continue;
                        };
                        ready |= event["type"] == "chat:sync";
                        let range = match plan.admission {
                            TranscriptAdmission::Ignore => continue,
                            TranscriptAdmission::Resync { reconnect: retry } => {
                                if retry {
                                    socket
                                        .send(Message::Text(
                                            json!({"type":"chat:reconnect","paneId":pane,"limit":window_limit})
                                                .to_string()
                                                .into(),
                                        ))
                                        .await?;
                                }
                                continue;
                            }
                            TranscriptAdmission::Prepend => {
                                let messages = event["messages"].as_array().cloned().unwrap_or_default();
                                window_limit = buffer.messages().len()+messages.len();
                                Some((0..0,messages))
                            },
                            TranscriptAdmission::Sync { .. } => Some((
                                0..buffer.messages().len(),
                                event["messages"].as_array().cloned().unwrap_or_default(),
                            )),
                            TranscriptAdmission::Patch { evict, start, delete_count } => {
                                if evict > 0 { buffer.evict_replica_prefix(evict); }
                                let mut messages = Vec::new();
                                for (offset, change) in event["transcriptUpdate"]["messages"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .enumerate()
                                {
                                    let mut message = change["message"].clone();
                                    if let Some(append) = change["appendContent"].as_str() {
                                        let old = buffer
                                            .messages()
                                            .get(start + offset)
                                            .ok_or_else(|| anyhow::anyhow!("Missing transcript append target"))?;
                                        message["content"] = format!("{}{append}", old.content).into();
                                    }
                                    messages.push(message);
                                }
                                Some((start..start + delete_count, messages))
                            }
                            TranscriptAdmission::None => None,
                        };
                        if let Some(next) = plan.status {
                            status = next;
                        }
                        let queue_update = if event["type"] == "chat:sync"
                            || plan.control.as_deref() == Some("cleared")
                            || !plan.pending_steers.is_empty()
                            || plan.stage_steer
                            || plan.resolve_steer.is_some()
                            || plan.queue
                        {
                            let previous_queue = queue.clone();
                            if event["type"] == "chat:sync" || plan.control.as_deref() == Some("cleared") {
                                queue = json!([]);
                            }
                            for position in plan.pending_steers {
                                queue = inferay_presentation::composer::update_queue(
                                    &json!({"current":queue,"message":event["pendingSteers"][position]}),
                                    true,
                                );
                            }
                            if plan.stage_steer {
                                queue = inferay_presentation::composer::update_queue(
                                    &json!({"current":queue,"message":event["message"]}),
                                    true,
                                );
                            }
                            if let Some(id) = plan.resolve_steer {
                                queue = inferay_presentation::composer::update_queue(
                                    &json!({"current":queue,"id":id}),
                                    false,
                                );
                            }
                            if plan.queue {
                                queue = inferay_presentation::composer::merge_queue(
                                    &json!({"current":queue,"persisted":event["queue"]}),
                                );
                            }
                            (queue != previous_queue).then(|| queue.as_array().cloned().unwrap_or_default())
                        } else {
                            None
                        };
                        let changed = if plan.control.as_deref() == Some("cleared") {
                            replica.clear();
                            buffer = ChatMessageBuffer::default();
                            Some((0, Vec::new()))
                        } else if let Some((range, messages)) = range {
                            let messages = messages
                                .into_iter()
                                .map(serde_json::from_value)
                                .collect::<Result<Vec<_>, _>>()?;
                            let start = buffer.splice_replica_messages(range, messages);
                            Some((start, buffer.messages()[start..].to_vec()))
                        } else {
                            None
                        };
                        updates
                            .send(Update {
                                total: Some(replica.total()),
                                changed,
                                requests: if event["requests"].is_array() {
                                    event["requests"].as_array().cloned()
                                } else if matches!(event["type"].as_str(), Some("chat:done" | "chat:error")) {
                                    Some(vec![])
                                } else {
                                    None
                                },
                                queue: queue_update,
                                notice: plan.notice,
                                commands: ready.then(|| commands.clone()),
                                refresh_title: matches!(event["type"].as_str(), Some("chat:sync" | "chat:summary")),
                                run_status: status.clone(),
                                terminal: matches!(event["type"].as_str(), Some("chat:done" | "chat:error")),
                                rejected: event["rejectedMessageId"].as_str().map(String::from).into_iter().collect(),
                                prior_activity: vec![],
                            })
                            .await
                            .map_err(|_| anyhow::anyhow!("Chat view closed"))?;
                    }
                    anyhow::bail!("Chat disconnected; reconnecting…")
                };
                let result: anyhow::Result<()> = tokio::select! {
                    _ = updates.closed() => return,
                    result = session => result,
                };
                if let Err(error) = result
                    && updates
                        .send(Update {
                            total: None,
                            changed: None,
                            queue: None,
                            requests: None,
                            notice: Some(format!("{error:#}")),
                            commands: None,
                            refresh_title: false,
                            run_status: status.clone(),
                            terminal: false,
                            rejected: vec![],
                            prior_activity: vec![],
                        })
                        .await
                        .is_err()
                {
                    return;
                }
                if connected_at.elapsed() >= std::time::Duration::from_secs(30) {
                    failures = 0;
                }
                let delay = (1u64 << failures.min(5)).min(30);
                failures = failures.saturating_add(1);
                let jitter = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_millis() as u64
                    % 500;
                tokio::select! {
                    _ = updates.closed() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(delay * 1000 + jitter)) => {},
                }
            }
        });
        let mut retained = chat.transcript.snapshot();
        retained.theme = self.syntax_theme.clone();
        let task = crate::task::guarded(move |alive| async move {
            let mut stream = crate::rich_text::StreamingText::default();
            while let Some(mut update) = incoming.recv().await {
                // Coalesce at frame cadence. Keep just one publication in flight
                // so a busy window never builds up a queue of stale frames.
                let paced = tokio::time::Instant::now() + std::time::Duration::from_millis(16);
                while let Ok(next) = incoming.try_recv() {
                    update.merge(next);
                }
                if !alive.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                let total = update.total;
                // The transcript is prepared off the main thread, then lands
                // in the same view update as the status that came with it.
                let prepared = match update.changed.take() {
                    None => None,
                    Some((start, messages)) => {
                        let theme = crate::syntax::current_theme();
                        let Ok((mut prepared, next_stream, next_retained)) =
                            tokio::task::spawn_blocking(move || {
                                let result = PreparedTranscript::prepare_stream(
                                    start,
                                    messages.into_iter().map(std::sync::Arc::new),
                                    &theme,
                                    &mut stream,
                                    Some(&mut retained),
                                );
                                (result, stream, retained)
                            })
                            .await
                        else {
                            return;
                        };
                        stream = next_stream;
                        retained = next_retained;
                        loop {
                            let theme = crate::syntax::current_theme();
                            if theme == prepared.theme {
                                break;
                            }
                            let Ok(next) =
                                tokio::task::spawn_blocking(move || prepared.retheme(&theme)).await
                            else {
                                return;
                            };
                            prepared = next;
                        }
                        Some(prepared)
                    }
                };
                let gate = alive.clone();
                let (published, ack) = tokio::sync::oneshot::channel();
                crate::task::update_if(move |view, _| {
                    if !gate.load(std::sync::atomic::Ordering::Acquire) {
                        return false;
                    }
                    let chat = &view.conversations[index];
                    let visible = chat.project == view.project
                        && !view.settings
                        && !(view.repository && view.repository_expanded)
                        && view.project_pages.page.is_none()
                        && !view.project_picker;
                    let was_working = chat.run.is_working();
                    let attention =
                        update.requests.is_some() || update.notice.is_some() || update.terminal;
                    view.apply_live_update(index, update);
                    if let Some(prepared) = prepared {
                        view.conversations[index]
                            .transcript
                            .publish(prepared, total);
                    }
                    let _ = published.send(());
                    visible
                        || attention
                        || was_working != view.conversations[index].run.is_working()
                });
                if ack.await.is_err() {
                    return;
                }
                tokio::time::sleep_until(paced).await;
            }
        });
        chat.live_task = Some(task);
    }

    fn apply_live_update(&mut self, index: usize, mut update: Update) {
        self.track_draft(index, false);
        if update.refresh_title {
            self.refresh_chat_title(index);
        }
        let chat = &mut self.conversations[index];
        let mut restored = false;
        for id in update.rejected {
            if let Some(position) = chat
                .transcript
                .pending
                .iter()
                .position(|row| row.message.id == id)
            {
                let echo = chat.transcript.pending.remove(position);
                if chat.input.content().is_empty() && chat.images.is_empty() {
                    chat.input.set_content(&echo.message.content);
                    restored = true;
                    chat.images = echo
                        .message
                        .images
                        .iter()
                        .flatten()
                        .map(Into::into)
                        .collect();
                }
                chat.error = Some(
                    "Message was not accepted. Check the conversation before retrying.".into(),
                );
            }
        }
        chat.connection_error = update.notice.take();
        chat.commands = update.commands.take();
        for (status, terminal) in update.prior_activity {
            chat.run.admit(status, terminal);
        }
        chat.run.admit(update.run_status, update.terminal);
        if let Some(requests) = update.requests.take() {
            chat.requests = requests;
            let fields: Vec<_> = chat
                .requests
                .iter()
                .flat_map(|request| {
                    let id = request["id"].as_str().unwrap_or("");
                    request_fields(request)
                        .into_iter()
                        .map(move |(field, _)| format!("{id}/{field}"))
                })
                .collect();
            chat.request_inputs.retain(|key, _| fields.contains(key));
            for field in fields {
                chat.request_inputs.entry(field).or_default();
            }
        }
        if let Some(queue) = update.queue.take() {
            chat.transcript
                .pending
                .retain(|echo| !queue.iter().any(|item| item["id"] == echo.message.id));
            chat.queue = queue;
            if chat.queue_editor.as_ref().is_some_and(|(id, _)| {
                !chat
                    .queue
                    .iter()
                    .any(|m| m["id"].as_str() == Some(id.as_str()))
            }) {
                chat.queue_editor = None;
            }
        }
        if restored {
            self.draft_changed(index);
        }
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
