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

/// A few-word title for a chat, written by a fast model from its first
/// message. `None` when Claude is unavailable or answers with something that
/// is not a title, so the first-line title stays.
pub(super) async fn generate_chat_title(
    message: &str,
    resolver: &AgentCommandResolver,
) -> Option<String> {
    let message = javascript_slice(message.trim(), 0, 2000);
    let prompt = format!(
        "Write a 3 to 6 word title for a chat that begins with this message. \
         Reply with the title only, in sentence case, with no quotes and no \
         final punctuation.\n\nMessage:\n{message}"
    );
    let binary = resolver.resolve_agent_binary(AgentKind::Claude);
    let child = crate::agent_runner::spawn_direct(
        &[
            binary.as_os_str(),
            OsStr::new("-p"),
            OsStr::new(&prompt),
            OsStr::new("--no-session-persistence"),
            OsStr::new("--strict-mcp-config"),
            OsStr::new("--disable-slash-commands"),
            OsStr::new("--model"),
            OsStr::new("claude-haiku-5-5"),
            OsStr::new("--tools"),
            OsStr::new(""),
        ],
        &std::env::temp_dir(),
        &resolver.create_agent_env(AgentKind::Claude),
        std::process::Stdio::null(),
    )
    .ok()?;
    let output = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    output
        .status
        .success()
        .then(|| clean_title(&String::from_utf8_lossy(&output.stdout)))
        .flatten()
}

/// The model's reply as a title: one short line, without wrapping quotes or
/// a trailing period.
fn clean_title(reply: &str) -> Option<String> {
    let title = reply
        .trim()
        .lines()
        .next()?
        .trim()
        .trim_matches(['"', '\'', '`', '*'])
        .trim_end_matches(['.', '!'])
        .trim();
    (!title.is_empty() && javascript_len(title) <= 80 && usable_chat_title(title))
        .then(|| title.to_owned())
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
    fn model_replies_become_clean_titles() {
        assert_eq!(
            super::clean_title("\"Git graph curve on merge.\"\n"),
            Some("Git graph curve on merge".into())
        );
        assert_eq!(super::clean_title("  \n"), None);
        assert_eq!(
            super::clean_title("Not logged in · Please run /login"),
            None
        );
        assert_eq!(super::clean_title(&"word ".repeat(30)), None);
    }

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
