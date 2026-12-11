use inferay_core::{agent_state::Workspace, workspace_action::AgentWorkspaceAction};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tear_host::{Choice, Failure, Host, HostCtx, Hosts, Test, TestInfo, World, expect_eq, g};

const PATHS: [&str; 4] = ["/a", "/b", "/b/", "/c"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Action {
    AddWorkspace,
    RemoveWorkspace {
        group: usize,
    },
    SelectWorkspace {
        group: usize,
    },
    AddPane {
        group: Option<usize>,
        cwd: Option<String>,
    },
    RemovePane {
        pane: usize,
    },
    SelectPane {
        pane: usize,
    },
    SelectRepository {
        cwd: String,
    },
    DirectorySelected {
        pane: usize,
        path: Option<String>,
    },
    ReorderRepository {
        cwd: String,
        before: Option<String>,
    },
    Stage {
        pane: usize,
        paths: Vec<String>,
    },
    Consume {
        pane: usize,
    },
}

pub struct Saved {
    workspace: Workspace,
    json: Value,
}

impl Saved {
    fn groups(&self) -> &[Value] {
        self.json["groups"].as_array().map_or(&[], Vec::as_slice)
    }

    fn panes(&self) -> Vec<&Value> {
        self.groups()
            .iter()
            .flat_map(|group| group["panes"].as_array().into_iter().flatten())
            .collect()
    }

    fn group_id(&self, index: usize) -> String {
        self.groups()
            .get(index)
            .and_then(|group| group["id"].as_str())
            .unwrap_or("missing")
            .to_owned()
    }

    fn pane_id(&self, index: usize) -> String {
        self.panes()
            .get(index)
            .and_then(|pane| pane["id"].as_str())
            .unwrap_or("missing")
            .to_owned()
    }

    fn save(workspace: Workspace) -> Result<Self, Failure> {
        let json = serde_json::to_value(&workspace)
            .map_err(|error| Failure::assert("workspace-saves", error.to_string()))?;
        let mut reread: Workspace = serde_json::from_value(json.clone())
            .map_err(|error| Failure::assert("saved-workspace-reads", error.to_string()))?;
        reread
            .validate()
            .map_err(|error| Failure::assert("saved-workspace-validates", error))?;
        expect_eq!(
            "saved-workspace-is-stable",
            serde_json::to_value(&reread).unwrap_or_default(),
            json.clone()
        );
        Ok(Self {
            workspace: reread,
            json,
        })
    }

    fn apply(&mut self, action: Action) -> Result<Option<String>, Failure> {
        let mut next = self.workspace.clone();
        let result = match action {
            Action::Stage { pane, paths } => next.set_pending_workspace(&self.pane_id(pane), paths),
            Action::Consume { pane } => next
                .consume_pending_workspace(&self.pane_id(pane))
                .map(|_| ()),
            action => next.apply_action(&self.action(action), "codex"),
        };
        if let Err(error) = result {
            return Ok(Some(error));
        }
        next.validate()
            .map_err(|error| Failure::assert("applied-action-validates", error))?;
        *self = Self::save(next)?;
        Ok(None)
    }

    fn action(&self, action: Action) -> AgentWorkspaceAction {
        use AgentWorkspaceAction as A;
        match action {
            Action::AddWorkspace | Action::Stage { .. } | Action::Consume { .. } => A::AddWorkspace,
            Action::RemoveWorkspace { group } => A::RemoveWorkspace {
                group_id: self.group_id(group),
            },
            Action::SelectWorkspace { group } => A::SelectWorkspace {
                group_id: self.group_id(group),
            },
            Action::AddPane { group, cwd } => A::AddPane {
                group_id: group.map(|group| self.group_id(group)),
                agent_kind: None,
                cwd,
                reference_paths: None,
            },
            Action::RemovePane { pane } => A::RemovePane {
                pane_id: self.pane_id(pane),
            },
            Action::SelectPane { pane } => A::SelectPane {
                pane_id: self.pane_id(pane),
            },
            Action::SelectRepository { cwd } => A::SelectRepository { cwd },
            Action::DirectorySelected { pane, path } => A::DirectorySelected {
                pane_id: self.pane_id(pane),
                path,
                reference_paths: None,
            },
            Action::ReorderRepository { cwd, before } => A::ReorderRepository {
                cwd,
                before_cwd: before,
            },
        }
    }
}

struct WorkspaceHost;

impl Host for WorkspaceHost {
    type App = Saved;
    type Action = Action;
    type Reply = Option<String>;
    type Snap = Value;

    fn open(&self, _ctx: &HostCtx) -> Result<Saved, Failure> {
        Saved::save(Workspace::new("codex"))
    }

    fn act(
        &self,
        app: &mut Saved,
        action: Action,
        _ctx: &HostCtx,
    ) -> Result<Option<String>, Failure> {
        app.apply(action)
    }

    fn observe(&self, app: &Saved, _ctx: &HostCtx) -> Option<Value> {
        let selected = &app.json["selectedGroupId"];
        Some(json!({
            "selected": app.groups().iter().position(|group| group["id"] == *selected),
            "order": app.json["repositoryOrder"],
            "groups": app.groups().iter().map(|group| json!({
                "selected": group["panes"].as_array().and_then(|panes| {
                    panes.iter().position(|pane| pane["id"] == group["selectedPaneId"])
                }),
                "panes": group["panes"].as_array().into_iter().flatten().map(|pane| json!({
                    "cwd": pane["cwd"],
                    "pendingCwd": pane["pendingCwd"],
                    "staged": pane["pendingWorkspacePaths"],
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }))
    }
}

pub struct WorkspaceTest;

impl Test for WorkspaceTest {
    type State = ();
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "workspace".to_owned(),
            description: Some(
                "Workspace, chat and repository actions with a save after each".to_owned(),
            ),
            max_steps: Some(16),
            hosts: vec!["workspace".to_owned()],
            ..TestInfo::default()
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("workspace", WorkspaceHost)
    }

    fn state(&self) {}

    fn choices(&self, w: &World<'_, ()>) -> Vec<Choice<Action>> {
        let saved = w.app::<Saved>("workspace");
        let group = || g::int(0, saved.groups().len() as i64);
        let pane = || g::int(0, saved.panes().len() as i64);
        let path = || g::element(PATHS);
        let choice = |op: &str, weight: u32, fields: Vec<(&str, tear_host::GenDesc)>| {
            let fields = [vec![("op", g::constant(op))], fields].concat();
            Choice::generated(op, g::object(fields)).weight(weight)
        };
        vec![
            Choice::exact(Action::AddWorkspace),
            choice("removeWorkspace", 1, vec![("group", group())]),
            choice("selectWorkspace", 2, vec![("group", group())]),
            choice(
                "addPane",
                4,
                vec![("group", g::option(group())), ("cwd", g::option(path()))],
            ),
            choice("removePane", 4, vec![("pane", pane())]),
            choice("selectPane", 2, vec![("pane", pane())]),
            choice("selectRepository", 2, vec![("cwd", path())]),
            choice(
                "directorySelected",
                2,
                vec![("pane", pane()), ("path", g::option(path()))],
            ),
            choice(
                "reorderRepository",
                2,
                vec![("cwd", path()), ("before", g::option(path()))],
            ),
            choice(
                "stage",
                1,
                vec![("pane", pane()), ("paths", g::array(path()).max_len(2))],
            ),
            choice("consume", 1, vec![("pane", pane())]),
        ]
    }

    fn act(&self, w: &mut World<'_, ()>, action: Action) -> Result<(), Failure> {
        w.send("workspace", action);
        Ok(())
    }

    fn check(&self, w: &World<'_, ()>) -> Result<(), Failure> {
        let saved = w.app::<Saved>("workspace");
        let Some(selected) = saved
            .groups()
            .iter()
            .find(|group| group["id"] == saved.json["selectedGroupId"])
        else {
            return Err(Failure::assert(
                "selected-workspace-exists",
                saved.json.to_string(),
            ));
        };
        if selected["panes"].as_array().is_none_or(Vec::is_empty) {
            return Err(Failure::known_bug("selected-workspace-has-no-chat"));
        }
        for group in saved.groups() {
            let panes = group["panes"].as_array().map_or(&[][..], Vec::as_slice);
            let selected = &group["selectedPaneId"];
            if selected.is_null() != panes.is_empty()
                || !(panes.is_empty() || panes.iter().any(|pane| pane["id"] == *selected))
            {
                return Err(Failure::assert(
                    "selected-chat-is-in-its-workspace",
                    group.to_string(),
                ));
            }
        }
        if let Some(order) = saved.json["repositoryOrder"].as_array() {
            let mut open: Vec<&str> = saved
                .panes()
                .iter()
                .filter_map(|pane| pane["cwd"].as_str())
                .map(inferay_core::agent_state::repository_path)
                .filter(|path| !path.is_empty())
                .collect();
            open.sort_unstable();
            open.dedup();
            let mut listed: Vec<&str> = order.iter().filter_map(Value::as_str).collect();
            listed.sort_unstable();
            expect_eq!(
                "repository-order-lists-each-open-repository-once",
                listed,
                open
            );
        }
        Ok(())
    }
}
