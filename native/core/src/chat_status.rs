//! Shared turn activity transitions. Callers supply the clock; no renderer or
//! runtime owns a second interpretation of pending sends and acknowledged work.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRunStatus {
    pub is_loading: bool,
    pub status: String,
    pub start_time: Option<u64>,
    /// Work the agent keeps running after its reply ends: subagents, shells
    /// and monitors. A chat is still working while any remain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<BackgroundTask>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTask {
    /// One line: a shell without its own description reports its whole script.
    pub description: String,
    /// Claude's task type: `local_agent` for a subagent, `local_bash` for a shell.
    pub kind: String,
    pub start_time: Option<u64>,
}

impl BackgroundTask {
    /// Claude's complete list of running background tasks, which it sends as
    /// `background_tasks_changed` each time one starts or finishes.
    pub fn from_claude_event(event: &Value) -> Option<Vec<Self>> {
        (event["type"] == "system" && event["subtype"] == "background_tasks_changed").then(|| {
            event["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|task| Self {
                    description: task["description"]
                        .as_str()
                        .and_then(|text| text.trim().lines().next())
                        .unwrap_or_default()
                        .into(),
                    kind: task["task_type"].as_str().unwrap_or_default().into(),
                    start_time: task["start_time"].as_u64(),
                })
                .collect()
        })
    }
}

impl Default for ChatRunStatus {
    fn default() -> Self {
        Self {
            is_loading: false,
            status: "idle".into(),
            start_time: None,
            background: Vec::new(),
        }
    }
}

impl ChatRunStatus {
    /// Replying now, or still running background work after its reply.
    pub fn is_working(&self) -> bool {
        self.is_loading || !self.background.is_empty()
    }

    pub fn begin(&mut self, now: u64) -> bool {
        if self.is_loading {
            return false;
        }
        self.observe("sending".into(), Some(true), now);
        true
    }

    pub fn observe(&mut self, status: String, loading: Option<bool>, now: u64) {
        self.status = status;
        if let Some(loading) = loading {
            self.is_loading = loading;
            if !loading {
                self.start_time = None;
            } else if self.start_time.is_none() {
                self.start_time = Some(now);
            }
        }
    }

    pub fn admit(&mut self, mut incoming: Self, terminal: bool) {
        if self.status == "sending" && incoming.status == "idle" && !terminal {
            return;
        }
        if self.is_loading
            && incoming.is_loading
            && let Some(start) = self.start_time
        {
            incoming.start_time = Some(
                incoming
                    .start_time
                    .map_or(start, |native| native.min(start)),
            );
        }
        *self = incoming;
    }

    pub fn submission_failed(&mut self) {
        if self.status == "sending" {
            *self = Self::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_background_tasks_read_from_its_full_list_and_keep_the_chat_working() {
        // As Claude 2.1 sends it when a background agent starts.
        let event = json!({"type":"system","subtype":"background_tasks_changed","tasks":[
            {"task_id":"a8d1","run_id":"r","task_type":"local_agent","subagent_type":"general-purpose",
             "description":"Count to three","start_time":1797049664724u64,"accepts_messages":true}]});
        let tasks = BackgroundTask::from_claude_event(&event).unwrap();
        assert_eq!(
            tasks,
            [BackgroundTask {
                description: "Count to three".into(),
                kind: "local_agent".into(),
                start_time: Some(1797049664724),
            }]
        );
        let status = ChatRunStatus {
            background: tasks,
            ..Default::default()
        };
        assert!(!status.is_loading && status.is_working());
        let script = json!({"type":"system","subtype":"background_tasks_changed","tasks":[
            {"task_type":"local_bash","description":"\ncd /repo; cat > t.rs <<'E'\n#[test]\nfn t() {}\nE"}]});
        assert_eq!(
            BackgroundTask::from_claude_event(&script).unwrap()[0].description,
            "cd /repo; cat > t.rs <<'E'"
        );
        let done = json!({"type":"system","subtype":"background_tasks_changed","tasks":[]});
        assert_eq!(BackgroundTask::from_claude_event(&done), Some(vec![]));
        let other = json!({"type":"system","subtype":"task_started","task_id":"a8d1"});
        assert_eq!(BackgroundTask::from_claude_event(&other), None);
        // Older status payloads without the field still read.
        let saved: ChatRunStatus =
            serde_json::from_value(json!({"isLoading":false,"status":"idle","startTime":null}))
                .unwrap();
        assert!(saved.background.is_empty());
    }

    #[test]
    fn pending_send_survives_idle_reconnect_and_keeps_its_start_on_acknowledgement() {
        let mut status = ChatRunStatus::default();
        assert!(status.begin(100));
        assert!(!status.begin(200));
        status.admit(ChatRunStatus::default(), false);
        assert_eq!(status.status, "sending");
        let mut acknowledged = ChatRunStatus::default();
        acknowledged.observe("thinking".into(), Some(true), 300);
        status.admit(acknowledged, false);
        assert_eq!(status.status, "thinking");
        assert_eq!(status.start_time, Some(100));
        status.submission_failed();
        assert!(status.is_loading);
        status.admit(ChatRunStatus::default(), true);
        assert_eq!(status, ChatRunStatus::default());
    }

    #[test]
    fn activity_updates_keep_the_first_clock_and_failures_only_reset_pending_sends() {
        let mut status = ChatRunStatus::default();
        status.observe("thinking".into(), Some(true), 100);
        status.observe("tool:read".into(), None, 200);
        assert_eq!(status.start_time, Some(100));
        assert!(status.is_loading);
        status.observe("error".into(), Some(false), 300);
        assert_eq!(status.start_time, None);
        assert!(!status.is_loading);
        assert!(status.begin(400));
        status.submission_failed();
        assert_eq!(status, ChatRunStatus::default());
    }

    #[test]
    fn status_keeps_the_existing_websocket_shape() {
        let value = json!({"isLoading":true,"status":"tool:custom","startTime":1234});
        let status: ChatRunStatus = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(status).unwrap(), value);
        assert_eq!(
            serde_json::to_value(ChatRunStatus::default()).unwrap(),
            json!({"isLoading":false,"status":"idle","startTime":null})
        );
    }
}
