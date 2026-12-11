use inferay_server::chat_persistence::{ChatPersistence, QueuedMessageInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tear_host::{
    Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, g, parallel_round,
};

const PANE: &str = "pane";
const OWNERS: [&str; 2] = ["w1", "w2"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Action {
    Enqueue { id: Option<String>, front: bool },
    Claim { owner: String },
    Finish { id: String },
    Recover { owner: String },
    Remove { id: String },
    Submit { id: String, body: u8, owner: String },
}

pub struct Store {
    chat: ChatPersistence,
    runtime: tokio::runtime::Runtime,
    _directory: tempfile::TempDir,
}

impl Store {
    fn apply(&self, action: Action) -> Value {
        let result = self.runtime.block_on(async {
            match action {
                Action::Enqueue { id, front } => {
                    let id = id.unwrap_or_default();
                    let message = QueuedMessageInfo {
                        text: id.clone(),
                        display_text: id.clone(),
                        id,
                        images: None,
                        execution: None,
                        interrupted: false,
                    };
                    self.chat
                        .enqueue_runtime(PANE, vec![message], front)
                        .await
                        .map(|()| Value::Null)
                }
                Action::Claim { owner } => self
                    .chat
                    .claim_queued(PANE, &owner, None)
                    .await
                    .map(|message| json!({ "claimed": message.map(|message| message.id) })),
                Action::Finish { id } => self
                    .chat
                    .finish_queued(PANE, &id)
                    .await
                    .map(|()| Value::Null),
                Action::Recover { owner } => self
                    .chat
                    .recover_queued(PANE, &owner)
                    .await
                    .map(|()| Value::Null),
                Action::Remove { id } => self
                    .chat
                    .mutate_queue_item(PANE, &id, None)
                    .await
                    .map(|_| Value::Null),
                Action::Submit { id, body, owner } => self
                    .chat
                    .claim_submission(PANE, &id, json!(body), &owner)
                    .await
                    .map(|won| json!({ "won": won })),
            }
        });
        result.unwrap_or_else(|error| json!({ "error": error }))
    }
}

struct QueueHost;

impl Host for QueueHost {
    type App = Store;
    type Action = Action;
    type Reply = Value;
    type Snap = Vec<String>;

    fn open(&self, _ctx: &HostCtx) -> Result<Store, Failure> {
        let directory =
            tempfile::tempdir().map_err(|error| Failure::assert("open", error.to_string()))?;
        Ok(Store {
            chat: ChatPersistence::new(directory.path().to_path_buf()),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .build()
                .map_err(|error| Failure::assert("open", error.to_string()))?,
            _directory: directory,
        })
    }

    fn act(&self, app: &mut Store, action: Action, _ctx: &HostCtx) -> Result<Value, Failure> {
        Ok(app.apply(action))
    }

    fn round(
        &self,
        app: &mut Store,
        actions: Vec<Action>,
        _ctx: &HostCtx,
    ) -> Result<Vec<Value>, Failure> {
        parallel_round(app, actions, |app, action| Ok(app.apply(action)))
    }

    fn observe(&self, app: &Store, _ctx: &HostCtx) -> Option<Vec<String>> {
        let queue = app.runtime.block_on(app.chat.read_queue(PANE)).ok()?;
        Some(queue.into_iter().map(|message| message.id).collect())
    }
}

#[derive(Default, Serialize)]
pub struct Seen {
    enqueued: Vec<String>,
    removed: BTreeSet<String>,
    claimed: BTreeSet<String>,
    submissions_won: BTreeMap<String, u32>,
    step: usize,
    claimed_this_step: Vec<String>,
    released_this_step: u32,
}

pub struct QueueTest;

impl Test for QueueTest {
    type State = Seen;
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "queue".to_owned(),
            description: Some(
                "Overlapping enqueues, claims, finishes and recoveries on one chat's queue"
                    .to_owned(),
            ),
            max_steps: Some(12),
            hosts: vec!["queue".to_owned()],
            concurrency: Some(2),
            ..TestInfo::default()
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("queue", QueueHost)
    }

    fn state(&self) -> Seen {
        Seen::default()
    }

    fn choices(&self, w: &World<'_, Seen>) -> Vec<Choice<Action>> {
        let owner = || g::element(OWNERS);
        let mut choices = vec![
            Choice::generated(
                "enqueue",
                g::object([("op", g::constant("enqueue")), ("front", g::boolean())]),
            )
            .weight(3),
            Choice::generated(
                "claim",
                g::object([("op", g::constant("claim")), ("owner", owner())]),
            )
            .weight(4),
            Choice::generated(
                "recover",
                g::object([("op", g::constant("recover")), ("owner", owner())]),
            ),
            Choice::generated(
                "submit",
                g::object([
                    ("op", g::constant("submit")),
                    ("id", g::element(["s0", "s1"])),
                    ("body", g::int(0, 1)),
                    ("owner", owner()),
                ]),
            )
            .weight(2),
        ];
        if !w.state.claimed.is_empty() {
            choices.push(
                Choice::generated(
                    "finish",
                    g::object([
                        ("op", g::constant("finish")),
                        ("id", g::element(w.state.claimed.iter())),
                    ]),
                )
                .weight(2),
            );
        }
        if !w.state.enqueued.is_empty() {
            choices.push(Choice::generated(
                "remove",
                g::object([
                    ("op", g::constant("remove")),
                    ("id", g::element(w.state.enqueued.iter())),
                ]),
            ));
        }
        choices
    }

    fn act(&self, w: &mut World<'_, Seen>, mut action: Action) -> Result<(), Failure> {
        if w.state.step != w.step {
            w.state.step = w.step;
            w.state.claimed_this_step.clear();
            w.state.released_this_step = 0;
        }
        match &mut action {
            Action::Enqueue { id, .. } => {
                let next = format!("m{}", w.state.enqueued.len());
                w.state.enqueued.push(next.clone());
                *id = Some(next);
            }
            Action::Remove { id } => {
                w.state.removed.insert(id.clone());
            }
            Action::Finish { .. } | Action::Recover { .. } => w.state.released_this_step += 1,
            Action::Claim { .. } | Action::Submit { .. } => {}
        }
        w.send("queue", action);
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, Seen>, sent: &Sent, reply: Value) -> Result<(), Failure> {
        if let Some(id) = reply["claimed"].as_str() {
            if !w.state.enqueued.iter().any(|known| known == id) {
                return Err(Failure::assert(
                    "claim-returns-an-enqueued-message",
                    format!("{id} was never enqueued"),
                ));
            }
            w.state.claimed.insert(id.to_owned());
            w.state.claimed_this_step.push(id.to_owned());
        }
        if reply["won"] == true {
            let id = sent.action["id"].as_str().unwrap_or_default().to_owned();
            let wins = w.state.submissions_won.entry(id.clone()).or_default();
            *wins += 1;
            if *wins > 1 {
                return Err(Failure::assert(
                    "submission-is-claimed-once",
                    format!("{id} was claimed {wins} times"),
                ));
            }
        }
        Ok(())
    }

    fn check(&self, w: &World<'_, Seen>) -> Result<(), Failure> {
        let queue: Vec<String> = w
            .snapshot("queue")
            .and_then(|queue| serde_json::from_value(queue.clone()).ok())
            .ok_or_else(|| Failure::assert("queue-reads", "the queue could not be read"))?;
        let unique: BTreeSet<&String> = queue.iter().collect();
        if unique.len() != queue.len() {
            return Err(Failure::assert(
                "queued-messages-are-unique",
                format!("{queue:?}"),
            ));
        }
        if let Some(id) = queue.iter().find(|id| !w.state.enqueued.contains(id)) {
            return Err(Failure::assert(
                "queue-holds-only-enqueued-messages",
                format!("{id} in {queue:?}"),
            ));
        }
        if let Some(id) = w.state.enqueued.iter().find(|id| {
            !queue.contains(id) && !w.state.claimed.contains(*id) && !w.state.removed.contains(*id)
        }) {
            return Err(Failure::assert(
                "no-message-is-lost",
                format!("{id} is neither queued nor claimed: {queue:?}"),
            ));
        }
        if w.state.step == w.step {
            let claims = w.state.claimed_this_step.len() as u32;
            if claims > 1 + w.state.released_this_step {
                return Err(Failure::assert(
                    "one-message-runs-at-a-time",
                    format!("{:?} were claimed together", w.state.claimed_this_step),
                ));
            }
            if w.state.released_this_step == 0
                && let Some(id) = w
                    .state
                    .claimed_this_step
                    .iter()
                    .find(|id| queue.contains(id))
            {
                return Err(Failure::assert(
                    "claimed-message-leaves-the-queue",
                    format!("{id} is still in {queue:?}"),
                ));
            }
        }
        Ok(())
    }
}
