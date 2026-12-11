use inferay_presentation::dock::project;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use tear_host::{Choice, Failure, Host, HostCtx, Hosts, Test, TestInfo, World, expect_eq, g};

const COLUMNS: u64 = 3;
const POOL: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
const EDGES: [&str; 5] = ["center", "left", "right", "top", "bottom"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Action {
    Open {
        id: String,
    },
    Close {
        id: String,
    },
    Narrow {
        visible: u64,
    },
    Place {
        source: String,
        target: String,
        edge: String,
        outer: bool,
    },
    Resize {
        path: Vec<String>,
        percent: i64,
    },
    Insert {
        target: String,
        edge: String,
        outer: bool,
    },
    Migrate,
}

pub struct Dock {
    ids: Vec<String>,
    visible: u64,
    layout: Value,
}

impl Dock {
    fn input(&self, action: Value) -> Value {
        json!({
            "ids": self.ids,
            "columns": COLUMNS,
            "visibleColumns": self.visible,
            "saved": self.layout["saved"],
            "action": action,
        })
    }

    fn apply(&mut self, action: Action) -> Result<(), Failure> {
        let action = match action {
            Action::Open { id } => {
                self.ids.push(id);
                Value::Null
            }
            Action::Close { id } => {
                self.ids.retain(|open| *open != id);
                Value::Null
            }
            Action::Narrow { visible } => {
                self.visible = visible;
                Value::Null
            }
            Action::Place {
                source,
                target,
                edge,
                outer,
            } => json!({
                "type": "place", "source": source, "target": target, "edge": edge, "outer": outer
            }),
            Action::Resize { path, percent } => json!({
                "type": "resize", "path": path, "ratio": percent as f64 / 100.
            }),
            Action::Insert {
                target,
                edge,
                outer,
            } => {
                let Some(source) = POOL
                    .iter()
                    .find(|id| !self.ids.iter().any(|open| open == *id))
                else {
                    return Ok(());
                };
                self.project(self.input(json!({
                    "type": "place", "source": source, "target": target, "edge": edge,
                    "outer": outer, "insert": true
                })))?;
                self.ids.push((*source).to_owned());
                Value::Null
            }
            Action::Migrate => {
                let saved = self.layout["saved"]["tree"].clone();
                let mut input = self.input(Value::Null);
                input["saved"] = Value::Null;
                input["legacy"] = saved.clone();
                self.project(input)?;
                expect_eq!(
                    "legacy-layout-is-kept",
                    self.layout["saved"]["tree"].clone(),
                    saved
                );
                return Ok(());
            }
        };
        self.project(self.input(action))
    }

    fn project(&mut self, input: Value) -> Result<(), Failure> {
        self.layout = catch_unwind(AssertUnwindSafe(|| project(&input)))
            .map_err(|_| {
                Failure::assert("project-returns", format!("project panicked on {input}"))
            })?
            .map_err(|error| Failure::assert("project-accepts", error))?;
        Ok(())
    }
}

fn panels(tree: &Value) -> Vec<String> {
    match tree["type"].as_str() {
        Some("panel") => vec![tree["id"].as_str().unwrap_or_default().to_owned()],
        Some("split") => [panels(&tree["first"]), panels(&tree["second"])].concat(),
        _ => vec![],
    }
}

fn ratios(tree: &Value) -> Vec<f64> {
    if tree["type"] == "split" {
        [
            vec![tree["ratio"].as_f64().unwrap_or(f64::NAN)],
            ratios(&tree["first"]),
            ratios(&tree["second"]),
        ]
        .concat()
    } else {
        vec![]
    }
}

fn columns(tree: &Value) -> u64 {
    match tree["type"].as_str() {
        Some("empty") => tree["columns"].as_u64().unwrap_or(0),
        Some("split") => {
            let (first, second) = (columns(&tree["first"]), columns(&tree["second"]));
            if tree["direction"] == "horizontal" {
                first + second
            } else {
                first.max(second)
            }
        }
        _ => 1,
    }
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

struct DockHost;

impl Host for DockHost {
    type App = Dock;
    type Action = Action;
    type Reply = ();
    type Snap = Value;

    fn open(&self, _ctx: &HostCtx) -> Result<Dock, Failure> {
        let mut dock = Dock {
            ids: vec![],
            visible: COLUMNS,
            layout: Value::Null,
        };
        dock.layout = project(&dock.input(Value::Null)).map_err(|e| Failure::assert("open", e))?;
        Ok(dock)
    }

    fn act(&self, app: &mut Dock, action: Action, _ctx: &HostCtx) -> Result<(), Failure> {
        app.apply(action)
    }

    fn observe(&self, app: &Dock, _ctx: &HostCtx) -> Option<Value> {
        Some(json!({ "ids": app.ids, "visible": app.visible, "layout": app.layout }))
    }
}

pub struct DockTest;

impl Test for DockTest {
    type State = ();
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "dock".to_owned(),
            description: Some("Opening, closing, moving and resizing dock panes".to_owned()),
            max_steps: Some(12),
            hosts: vec!["dock".to_owned()],
            ..TestInfo::default()
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("dock", DockHost)
    }

    fn state(&self) {}

    fn choices(&self, w: &World<'_, ()>) -> Vec<Choice<Action>> {
        let dock = w.app::<Dock>("dock");
        let mut choices = vec![Choice::generated(
            "narrow",
            g::object([("op", g::constant("narrow")), ("visible", g::int(1, 3))]),
        )];
        if let Some(id) = POOL
            .iter()
            .find(|id| !dock.ids.iter().any(|open| open == *id))
        {
            choices.push(
                Choice::exact(Action::Open {
                    id: (*id).to_owned(),
                })
                .weight(3),
            );
        }
        if !dock.ids.is_empty() {
            let open = || g::element(dock.ids.clone());
            choices.push(Choice::generated(
                "close",
                g::object([("op", g::constant("close")), ("id", open())]),
            ));
            choices.push(
                Choice::generated(
                    "place",
                    g::object([
                        ("op", g::constant("place")),
                        ("source", open()),
                        ("target", open()),
                        ("edge", g::element(EDGES)),
                        ("outer", g::boolean()),
                    ]),
                )
                .weight(3),
            );
            choices.push(Choice::exact(Action::Migrate));
            choices.push(Choice::generated(
                "insert",
                g::object([
                    ("op", g::constant("insert")),
                    ("target", open()),
                    ("edge", g::element(&EDGES[1..])),
                    ("outer", g::boolean()),
                ]),
            ));
            choices.push(
                Choice::generated(
                    "resize",
                    g::object([
                        ("op", g::constant("resize")),
                        ("path", g::array(g::element(["first", "second"])).max_len(3)),
                        ("percent", g::int(0, 100)),
                    ]),
                )
                .weight(2),
            );
        }
        choices
    }

    fn act(&self, w: &mut World<'_, ()>, action: Action) -> Result<(), Failure> {
        w.send("dock", action);
        Ok(())
    }

    fn check(&self, w: &World<'_, ()>) -> Result<(), Failure> {
        let dock = w.app::<Dock>("dock");
        let saved = &dock.layout["saved"]["tree"];
        let shown = &dock.layout["tree"];
        let open = sorted(dock.ids.clone());
        expect_eq!(
            "saved-panes-are-the-open-panes",
            sorted(panels(saved)),
            open
        );
        expect_eq!(
            "shown-panes-are-the-open-panes",
            sorted(panels(shown)),
            open
        );
        let limit = dock.visible.min(dock.ids.len().max(1) as u64);
        if columns(shown) > limit {
            return Err(Failure::assert(
                "shown-fits-visible-columns",
                format!("{} columns shown in {limit}: {shown}", columns(shown)),
            ));
        }
        if let Some(ratio) = [ratios(saved), ratios(shown)]
            .concat()
            .into_iter()
            .find(|ratio| !(0.14..=0.86).contains(ratio))
        {
            return Err(Failure::assert(
                "split-ratios-keep-both-sides-visible",
                format!("ratio {ratio} in {}", dock.layout),
            ));
        }
        let again = project(&dock.input(Value::Null))
            .map_err(|error| Failure::assert("reprojection-accepts", error))?;
        expect_eq!("reprojection-is-stable", again, dock.layout.clone());
        Ok(())
    }
}
