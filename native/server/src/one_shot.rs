use inferay_core::{utf16_length as javascript_len, utf16_slice as javascript_slice};
use std::ffi::OsStr;
use std::path::Path;

use crate::agent_command::AgentCommandResolver;
use inferay_core::agent_kind::AgentKind;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

pub(super) fn usable_chat_title(title: &str) -> bool {
    let title = title.trim().to_ascii_lowercase();
    !title.is_empty()
        && !title.starts_with("your organization has disabled claude subscription access")
        && !title.starts_with("not logged in")
        && !title.starts_with("invalid api key")
        && !title.starts_with("credit balance is too low")
}

pub(super) fn fallback_title(message: &str) -> String {
    let line = message.trim().split('\n').next().unwrap_or_default();
    if javascript_len(line) > 60 {
        format!("{}...", javascript_slice(line, 0, 57))
    } else {
        line.to_string()
    }
}

enum ClaudeText<'a> {
    Delta(&'a str),
    Result(&'a str),
}

fn claude_text(event: &Value) -> Option<ClaudeText<'_>> {
    match event["type"].as_str()? {
        "content_block_start" if event["content_block"]["type"] == "text" => event["content_block"]
            ["text"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(ClaudeText::Delta),
        "content_block_delta" if event["delta"]["type"] == "text_delta" => {
            event["delta"]["text"].as_str().map(ClaudeText::Delta)
        }
        "result" => event["result"].as_str().map(ClaudeText::Result),
        _ => None,
    }
}

pub(super) async fn run_btw_chat_message(
    pane_id: &str,
    text: &str,
    cwd: &Path,
    resolver: &AgentCommandResolver,
    events: tokio::sync::mpsc::UnboundedSender<Value>,
) {
    let _ = events.send(json!({"type":"chat:btw:start", "paneId":pane_id, "question":text}));
    let mut full_text = String::new();
    let result = async {
        let binary = resolver.resolve_agent_binary(AgentKind::Claude);
        let mut child = crate::agent_runner::spawn_direct(
            &[
                binary.as_os_str(),
                OsStr::new("-p"),
                OsStr::new(text),
                OsStr::new("--dangerously-skip-permissions"),
                OsStr::new("--output-format"),
                OsStr::new("stream-json"),
                OsStr::new("--verbose"),
            ],
            cwd,
            &resolver.create_agent_env(AgentKind::Claude),
            std::process::Stdio::null(),
        )?;

        let stdout = child.stdout.take().expect("piped Claude stdout");
        let stderr_task = tokio::spawn(crate::agent_runner::drain_bounded(
            child.stderr.take().expect("piped Claude stderr"),
        ));

        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line).await?;
            if read == 0 {
                break;
            }
            if let Ok(event) = serde_json::from_slice::<Value>(&line)
                && let Some(text) = claude_text(&event)
            {
                match text {
                    ClaudeText::Delta(delta) => {
                        full_text.push_str(delta);
                        let _ = events
                            .send(json!({"type":"chat:btw:delta", "paneId":pane_id, "text":delta}));
                    }
                    ClaudeText::Result(result) if full_text.is_empty() => {
                        full_text.push_str(result)
                    }
                    ClaudeText::Result(_) => {}
                }
            }
        }

        child.wait().await?;
        let (stderr, error) = stderr_task.await.map_err(std::io::Error::other)?;
        error.map_or(Ok(stderr), Err)
    }
    .await;
    if full_text.is_empty() {
        full_text = match result {
            Ok(stderr) => stderr.trim().to_string(),
            Err(error) => error.to_string(),
        };
    }
    let _ = events.send(json!({"type":"chat:btw:done", "paneId":pane_id,
        "answer": if full_text.is_empty() { "(no response)" } else { &full_text }}));
}

#[cfg(test)]
mod title_tests {
    use super::*;
    #[test]
    fn subscription_errors_are_replaced_by_user_message_titles() {
        assert!(!usable_chat_title(
            "Your organization has disabled Claude subscription access for Claude Code"
        ));
        assert!(usable_chat_title("Fix repository picker"));
        assert_eq!(
            fallback_title("  Fix repository picker\nMore details"),
            "Fix repository picker"
        );
    }
}
