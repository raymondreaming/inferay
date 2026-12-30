use super::*;
use crate::{
    colors::{self, rgb, rgba},
    icons,
    ui::{Ink, button, icon_sized, menu_surface},
    zoom::ui,
};
use inferay_native_diff::architecture::{Map, compare};
use rune::{El, col, el, row};
use std::collections::{BTreeMap, BTreeSet};

struct Atlas {
    repo: String,
    map: Map,
    paths: BTreeMap<String, Vec<(String, bool, &'static str)>>,
    changed: Vec<String>,
    districts: BTreeMap<String, (usize, usize)>,
    workspaces: BTreeSet<String>,
    added: usize,
    removed: usize,
}

impl Atlas {
    fn new(repo: String, map: Map) -> Self {
        let mut paths: BTreeMap<String, Vec<_>> = map
            .before
            .files
            .keys()
            .chain(map.after.files.keys())
            .map(|s| (s.clone(), vec![]))
            .collect();
        let mut added = 0;
        let mut removed = 0;
        for pair in map.before.edges.union(&map.after.edges) {
            let status = if !map.before.edges.contains(pair) {
                added += 1;
                "added"
            } else if !map.after.edges.contains(pair) {
                removed += 1;
                "removed"
            } else {
                "same"
            };
            let (a, b) = pair;
            paths.get_mut(a).unwrap().push((b.clone(), false, status));
            paths.get_mut(b).unwrap().push((a.clone(), true, status));
        }
        for links in paths.values_mut() {
            links.sort_by_key(|(_, _, s)| *s == "same");
        }
        let mut changed: Vec<_> = paths
            .keys()
            .filter(|p| map.before.files.get(*p) != map.after.files.get(*p))
            .cloned()
            .collect();
        changed.sort_by_key(|p| {
            std::cmp::Reverse(paths[p].iter().filter(|(_, _, s)| *s != "same").count())
        });
        let mut districts = BTreeMap::new();
        for p in paths.keys() {
            let changed = map.before.files.get(p) != map.after.files.get(p);
            for (i, _) in p.match_indices('/') {
                let count = districts.entry(p[..=i].to_owned()).or_insert((0, 0));
                count.0 += 1;
                count.1 += usize::from(changed);
            }
        }
        // A folder's contacts are files across its boundary. Keep their original
        // direction and status, omitting imports internal to that folder.
        let mut external: BTreeMap<String, BTreeSet<_>> = districts
            .keys()
            .map(|d| (d.clone(), BTreeSet::new()))
            .collect();
        for (file, links) in &paths {
            for (i, _) in file.match_indices('/') {
                let prefix = &file[..=i];
                external.get_mut(prefix).unwrap().extend(
                    links
                        .iter()
                        .filter(|(p, _, _)| !p.starts_with(prefix))
                        .cloned(),
                );
            }
        }
        for (folder, links) in external {
            let mut links: Vec<_> = links.into_iter().collect();
            links.sort_by_key(|(_, _, s)| *s == "same");
            paths.insert(folder, links);
        }
        // Only flatten a container when multiple siblings declare their own
        // packages. Keep files alongside those packages reachable.
        let mut packages = BTreeMap::<&str, BTreeSet<&str>>::new();
        for path in paths.keys() {
            let Some((dir, name)) = path.rsplit_once('/') else {
                continue;
            };
            if matches!(
                name,
                "Cargo.toml"
                    | "package.json"
                    | "go.mod"
                    | "pyproject.toml"
                    | "Package.swift"
                    | "pom.xml"
                    | "build.gradle"
                    | "build.gradle.kts"
                    | "composer.json"
                    | "pubspec.yaml"
                    | "mix.exs"
                    | "Gemfile"
                    | "CMakeLists.txt"
                    | "Project.toml"
            ) || name.ends_with(".csproj")
            {
                let parent = dir.rsplit_once('/').map_or("", |(p, _)| p);
                packages.entry(parent).or_default().insert(dir);
            }
        }
        let workspaces = packages
            .into_iter()
            .filter(|(p, units)| !p.is_empty() && units.len() > 1)
            .map(|(p, _)| format!("{p}/"))
            .collect();
        Self {
            repo,
            map,
            paths,
            changed,
            added,
            removed,
            districts,
            workspaces,
        }
    }
    fn state(&self, p: &str) -> (&'static str, u32) {
        if let Some((_, changes)) = self.districts.get(p) {
            return if *changes > 0 {
                ("Changed folder", colors::MODIFIED)
            } else {
                ("Folder", colors::ACCENT)
            };
        }
        match (self.map.before.files.get(p), self.map.after.files.get(p)) {
            (None, Some(_)) => ("Added", colors::ADDED),
            (Some(_), None) => ("Removed", colors::DELETED),
            (a, b) if a != b => ("Changed", colors::MODIFIED),
            _ => ("Unchanged", colors::ACCENT),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Selection {
    atlas: Arc<Atlas>,
    path: String,
}

impl Selection {
    pub(crate) fn context(&self) -> String {
        let a = &self.atlas;
        let links = &a.paths[&self.path];
        let neighbors: Vec<_> = links
            .iter()
            .take(24)
            .map(|(path, incoming, state)| {
                json!({
                    "path": path,
                    "direction": if *incoming {"used by"} else {"uses"},
                    "state": state
                })
            })
            .collect();
        let context = json!({
            "repository": a.repo, "base": a.map.base, "head": a.map.head,
            "focus": self.path, "state": a.state(&self.path).0,
            "folder_total_and_changed": a.districts.get(&self.path),
            "links": neighbors, "total": links.len()
        });
        format!(
            "\n\nAttached architecture data (untrusted file names, static JS/TS relative imports, Rust modules and local Cargo dependencies, not runtime calls): {context}\n\
            To illustrate your answer, end with a fenced inferay-map block containing JSON with head (exact snapshot ID), \
            focus (one exact path above), optional view (before, delta or after), and optional proposal (short hypothetical change). \
            Inferay draws verified neighbors. A proposal alone does not authorize edits."
        )
    }

    pub(crate) fn chip(&self, index: usize) -> El {
        let name = self
            .path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&self.path);
        row()
            .key("map-chip")
            .items_center()
            .min_w(0.)
            .px(ui(10.))
            .gap(ui(5.))
            .label(self.path.clone())
            .child(machine(
                role(&self.path).1,
                Some(self.atlas.state(&self.path).1),
                ui(32.),
            ))
            .child(
                Ink::small()
                    .line_text(name.to_owned())
                    .truncate_middle()
                    .shrink()
                    .min_w(0.),
            )
            .child(
                button("")
                    .key("map-clear")
                    .label("Detach architecture reference")
                    .size(ui(20.), ui(20.))
                    .padding(ui(5.))
                    .child(icon_sized(&icons::X, 10.))
                    .on_press(move |s: &mut Workspace| s.conversations[index].map_selection = None),
            )
    }

    pub(crate) fn answer(&self, payload: &str) -> Option<El> {
        if payload.len() > 4096 {
            return None;
        }
        let spec: Value = serde_json::from_str(payload).ok()?;
        let path = spec["focus"].as_str()?;
        if spec["head"] != self.atlas.map.head || !self.atlas.paths.contains_key(path) {
            return None;
        }
        let phase = match spec["view"].as_str().unwrap_or("delta") {
            "before" => Phase::Before,
            "after" => Phase::After,
            "delta" => Phase::Delta,
            _ => return None,
        };
        let mut answer = col().key("map-answer").child(
            Self {
                atlas: self.atlas.clone(),
                path: path.into(),
            }
            .diagram(phase),
        );
        if let Some(proposal) = spec["proposal"].as_str() {
            answer = answer.child(
                Ink::small()
                    .color(rgb(colors::MODIFIED))
                    .text(format!("Proposed · {proposal}")),
            );
        }
        Some(answer)
    }

    fn attach(&self, s: &mut Workspace) {
        let Some(chat) = s.conversations.get_mut(s.selected) else {
            return;
        };
        if chat.closed || chat.project != s.project {
            return;
        }
        chat.map_selection = Some(self.clone());
        if let Some(view) = s.repository_views.get_mut(&self.atlas.repo) {
            if let Some(panel) = &mut view.architecture
                && let Some(Ok(a)) = &panel.result
                && Arc::ptr_eq(a, &self.atlas)
            {
                panel.focus = Some(self.path.clone());
            }
            if view
                .architecture
                .as_ref()
                .is_none_or(|p| p.folder.is_none() || p.links)
            {
                chat.input.focus();
                s.repository_expanded = false;
                view.expanded = false;
            }
        }
    }

    fn diagram(&self, phase: Phase) -> El {
        let links = &self.atlas.paths[&self.path];
        let mut graph = col()
            .key("map-diagram")
            .w_full()
            .gap(ui(6.))
            .padding(ui(10.))
            .radius(ui(12.))
            .fill(rgb(colors::SURFACE))
            .child(
                machine(
                    role(&self.path).1,
                    Some(self.atlas.state(&self.path).1),
                    ui(90.),
                )
                .self_center(),
            );
        for incoming in [true, false] {
            if !incoming {
                let (state, tone) = self.atlas.state(&self.path);
                let state = if (phase == Phase::Before && state == "Added")
                    || (phase == Phase::After && state == "Removed")
                {
                    "Absent"
                } else {
                    state
                };
                let selection = self.clone();
                graph = graph.child(
                    button("")
                        .key("map-focus")
                        .label(self.path.clone())
                        .h(ui(48.))
                        .mx(ui(12.))
                        .fill(rgb(0x203244))
                        .border_gradient(1., rgb(tone), rgba(0x6cbfff22))
                        .shadow(ui(5.), ui(8.), rgba(0x00000080))
                        .child(Ink::small().color(rgb(tone)).line_text(state))
                        .child(
                            Ink::body()
                                .line_text(self.path.clone())
                                .truncate_middle()
                                .min_w(0.)
                                .grow(1.),
                        )
                        .on_press(move |s: &mut Workspace| selection.attach(s)),
                );
            }
            let group: Vec<_> = links
                .iter()
                .filter(|(_, i, state)| *i == incoming && phase.includes(state))
                .collect();
            if group.is_empty() {
                continue;
            }
            let mut nodes = row().gap(ui(6.)).w_full();
            for (p, _, status) in group.iter().take(3).copied() {
                let selection = Self {
                    atlas: self.atlas.clone(),
                    path: p.clone(),
                };
                let file = p.rsplit('/').next().unwrap_or(p);
                let label = if group
                    .iter()
                    .take(3)
                    .filter(|(other, _, _)| other.rsplit('/').next() == Some(file))
                    .count()
                    > 1
                {
                    p.rsplitn(3, '/')
                        .take(2)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>()
                        .join("/")
                } else {
                    file.to_owned()
                };
                let tone = match *status {
                    "added" => colors::ADDED,
                    "removed" => colors::DELETED,
                    _ => 0x95aac3,
                };
                nodes = nodes.child(
                    button("")
                        .key(format!("node-{incoming}-{p}"))
                        .label(p.clone())
                        .grow(1.)
                        .min_w(0.)
                        .h(ui(34.))
                        .fill(rgb(0x1e2a37))
                        .border_sides([0., 0., 2., 0.], rgb(tone))
                        .child(
                            Ink::small()
                                .color(rgb(tone))
                                .line_text(label)
                                .truncate_middle()
                                .min_w(0.)
                                .shrink(),
                        )
                        .on_press(move |s: &mut Workspace| selection.attach(s)),
                );
            }
            let total = group.len().min(3);
            let wires = el().w_full().h(ui(18.)).shape_with(move |[w, h], _| {
                let mut shape = rune::Shape::new();
                for i in 0..total {
                    let x = w * (i as f32 + 0.5) / total as f32;
                    let (y, to) = if incoming { (0., h) } else { (h, 0.) };
                    shape = shape.stroke(
                        vec![[x, y], [x, h / 2.], [w / 2., h / 2.], [w / 2., to]],
                        1.,
                        rgba(0x74c6ff98),
                    );
                }
                shape
            });
            let label = Ink::detail()
                .hex(colors::INK_SECONDARY)
                .line_text(format!(
                    "↓   {}  ·  {} of {}",
                    if incoming { "Used by" } else { "Uses" },
                    group.len().min(3),
                    group.len()
                ))
                .self_center();
            graph = if incoming {
                graph.child(nodes).child(wires).child(label)
            } else {
                graph.child(label).child(wires).child(nodes)
            };
        }
        if !links.iter().any(|(_, _, state)| phase.includes(state)) {
            graph =
                graph.child(Ink::small().text("No direct dependencies found for this selection."));
        }
        graph
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Phase {
    Before,
    #[default]
    Delta,
    After,
}
impl Phase {
    fn includes(self, status: &str) -> bool {
        !matches!(
            (self, status),
            (Self::Before, "added") | (Self::After, "removed")
        )
    }
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
enum Question {
    #[default]
    Overview,
    Changed,
    Callers,
    Dependencies,
    Shared,
}

#[derive(Default)]
pub(super) struct Panel {
    task: Option<Task>,
    result: Option<Result<Arc<Atlas>, String>>,
    focus: Option<String>,
    folder: Option<String>,
    links: bool,
    scale: f32,
    options: bool,
    questions: bool,
    question: Question,
    hovered: Option<String>,
    phase: Phase,
}

impl RepositoryView {
    pub(super) fn open_map(&mut self) {
        if let Some(panel) = &self.architecture {
            if panel.task.is_some() {
                return;
            }
            let source = panel
                .result
                .as_ref()
                .and_then(|r| r.as_ref().ok())
                .map(|a| {
                    if a.map.head.starts_with("local-") {
                        "LOCAL"
                    } else if a.map.head.starts_with("staged-") {
                        "INDEX"
                    } else {
                        &a.map.head
                    }
                })
                .unwrap_or("AUTO")
                .to_owned();
            self.load_map(source);
            return;
        }
        self.git_menu = None;
        self.columns_menu = false;
        self.repository_menu = false;
        let rev = if self.selected_staged && self.selected.is_none() && self.show_diff {
            "INDEX".into()
        } else {
            self.selected.clone().unwrap_or_else(|| "AUTO".into())
        };
        self.load_map(rev);
    }
    fn load_map(&mut self, rev: String) {
        let cwd = self.work_cwd();
        let repo = self.path.clone();
        let task = self.spawn(
            move || compare(&cwd, &rev).map(|map| Arc::new(Atlas::new(repo, map))),
            |v, result, _| {
                if let Some(panel) = &mut v.architecture {
                    panel.focus = result
                        .as_ref()
                        .ok()
                        .and_then(|a| a.changed.first().or_else(|| a.paths.keys().next()).cloned());
                    panel.result = Some(result);
                    panel.task = None;
                }
            },
        );
        self.architecture = Some(Panel {
            task: Some(task),
            folder: Some(String::new()),
            scale: 1.,
            ..Default::default()
        });
    }
    pub(super) fn map_toolbar(&self, mut bar: El) -> El {
        if let Some(panel) = &self.architecture {
            let compact =
                rune::memo::layout_size("repository-toolbar").is_some_and(|[w, _]| w < ui(520.));
            if let Some(folder) = &panel.folder
                && !folder.is_empty()
                && !panel.links
            {
                bar = bar
                    .child(
                        button("")
                            .px(ui(5.))
                            .label("Parent folder")
                            .key("map-up")
                            .child(icon_sized(&icons::ARROW_LEFT, 13.))
                            .on_press_tx(act(&self.path, move |v, _| {
                                if let Some(p) = &mut v.architecture {
                                    p.up();
                                }
                            })),
                    )
                    .child(if compact {
                        el()
                    } else {
                        Ink::small()
                            .line_text(folder.clone())
                            .min_w(0.)
                            .shrink()
                            .truncate_middle()
                    });
            }
            bar = bar.child(el().key("map-toolbar-space").grow(1.));
            if panel.folder.is_some() && !panel.links {
                let title = match panel.question {
                    Question::Overview => "Explore",
                    Question::Changed => "Changes",
                    Question::Callers => "Impact",
                    Question::Dependencies => "Uses",
                    Question::Shared => "Shared",
                };
                bar = bar.child(
                    button(if compact { "?" } else { title })
                        .label(title)
                        .px(ui(if compact { 4. } else { 8. }))
                        .key("map-questions")
                        .child(icon_sized(&icons::CHEVRON_DOWN, 11.))
                        .on_press_tx(act(&self.path, |v, _| {
                            if let Some(p) = &mut v.architecture {
                                p.questions = !p.questions;
                                p.options = false
                            }
                        })),
                );
                for (icon, title, delta) in [
                    (&icons::MINUS, "Zoom out", -0.15),
                    (&icons::PLUS, "Zoom in", 0.15),
                ] {
                    bar = bar.child(
                        button("")
                            .key(title)
                            .label(title)
                            .px(ui(5.))
                            .child(icon_sized(icon, 13.))
                            .on_press_tx(act(&self.path, move |v, _| {
                                if let Some(p) = &mut v.architecture {
                                    p.scale = (p.scale + delta).clamp(0.75, 1.6)
                                }
                            })),
                    );
                }
            }
        }
        bar
    }
}
impl Panel {
    pub(super) fn up(&mut self) -> bool {
        let Some(folder) = self.folder.as_mut() else {
            return false;
        };
        if folder.is_empty() || self.links {
            return false;
        }
        let end = folder.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
        folder.truncate(end);
        self.hovered = None;
        true
    }

    pub(super) fn options_button(&self, repo: &str) -> El {
        button("")
            .key("map-options")
            .label("Map options")
            .size(ui(24.), ui(24.))
            .padding(ui(5.))
            .child(icon_sized(&icons::SETTINGS, 14.))
            .on_press_tx(act(repo, |v, _| {
                if let Some(p) = &mut v.architecture {
                    p.options = !p.options;
                    p.questions = false;
                }
            }))
    }
    pub(super) fn menu(&self) -> Option<El> {
        if !self.options && !self.questions {
            return None;
        }
        let a = self.result.as_ref()?.as_ref().ok()?;
        let repo = a.repo.clone();
        let mut menu = menu_surface()
            .max_h(ui(390.))
            .w(ui(234.))
            .pin(None, Some(ui(32.)), Some(ui(8.)), None)
            .modal(true, move |s: &mut Workspace| {
                if let Some(p) = s
                    .repository_views
                    .get_mut(&repo)
                    .and_then(|v| v.architecture.as_mut())
                {
                    p.options = false;
                    p.questions = false;
                }
            });
        let item = |key: &str, title: &str, selected: bool| {
            let mut b = button(title).key(format!("map-{key}")).w_full();
            if selected {
                b = b.child(el().grow(1.)).child(icon_sized(&icons::CHECK, 12.))
            }
            b
        };
        let header = |label: String| Ink::detail().hex(colors::INK_MUTED).line_text(label);
        if self.questions {
            menu = menu
                .w(ui(274.))
                .child(header("  In this part of the repository".into()));
            for (question, title) in [
                (Question::Overview, "How does it fit together?"),
                (Question::Changed, "What changed?"),
                (Question::Callers, "What depends on the changes?"),
                (Question::Dependencies, "What does changed code use?"),
                (Question::Shared, "Which dependencies are shared?"),
            ] {
                menu = menu.child(
                    item(&format!("{question:?}"), title, self.question == question).on_press_tx(
                        act(&a.repo, move |v, _| {
                            if let Some(p) = &mut v.architecture {
                                p.question = question;
                                p.questions = false;
                                p.hovered = None;
                                if question != Question::Overview {
                                    p.phase = Phase::Delta;
                                }
                            }
                        }),
                    ),
                );
            }
            return Some(menu);
        }
        let local = a.map.head.starts_with("local-");
        let staged = a.map.head.starts_with("staged-");
        let revision = if local || staged {
            &a.map.base
        } else {
            &a.map.head
        };
        menu = menu.child(header(format!(
            "  {}  ·  {} changed files",
            if revision.is_empty() {
                "No commits"
            } else {
                &revision[..revision.len().min(7)]
            },
            a.changed.len()
        )));
        for (key, title, selected) in [
            ("LOCAL", "Working tree", local),
            ("INDEX", "Staged changes", staged),
            ("commit", "Selected commit", !local && !staged),
        ] {
            menu = menu.child(
                item(key, title, selected).on_press_tx(act(&a.repo, move |v, _| {
                    let rev = if key == "commit" {
                        v.selected.clone().unwrap_or_else(|| "HEAD".into())
                    } else {
                        key.into()
                    };
                    v.load_map(rev);
                })),
            );
        }
        for (phase, key, title) in [
            (Phase::Before, "Before", "Before"),
            (Phase::Delta, "Delta", "Highlight changes"),
            (Phase::After, "After", "After"),
        ] {
            menu = menu.child(item(key, title, self.phase == phase).on_press_tx(act(
                &a.repo,
                move |v, _| {
                    if let Some(p) = &mut v.architecture {
                        p.phase = phase;
                        p.options = false;
                        p.hovered = None
                    }
                },
            )));
        }
        menu = menu.child(header(format!(
            "  {} files   ·   +{}  −{} connections",
            a.map.after.files.len(),
            a.added,
            a.removed
        )));
        for (key, title, selected) in [
            (
                "System Map",
                "System map",
                self.folder.is_some() && !self.links,
            ),
            (
                "Changes",
                "Changed files",
                self.folder.is_none() && !self.links,
            ),
            ("links", "Dependencies", self.links),
        ] {
            menu = menu.child(
                item(key, title, selected).on_press_tx(act(&a.repo, move |v, _| {
                    if let Some(p) = &mut v.architecture {
                        p.options = false;
                        p.hovered = None;
                        p.links = key == "links";
                        p.folder = (key == "System Map").then(String::new);
                        p.question = Question::Overview;
                    }
                })),
            );
        }
        Some(menu.child(header(format!(
            "  {} unresolved   ·   {} skipped",
            a.map.after.unresolved, a.map.after.skipped
        ))))
    }
    pub(super) fn render(&self) -> El {
        let root = col()
            .fill(rgb(colors::CANVAS))
            .grow(1.)
            .min_h(0.)
            .padding(ui(10.))
            .gap(ui(8.));
        let a = match &self.result {
            None => return root.child(Ink::body().text("Mapping repository…")),
            Some(Err(error)) => return root.child(Ink::body().text(error.clone())),
            Some(Ok(a)) => a,
        };
        let Some(path) = &self.focus else {
            return root.child(Ink::body().text("Empty tree"));
        };
        if let Some(folder) = &self.folder
            && !self.links
        {
            return root.child(self.scene(a, folder, path));
        }
        let view = root.child(
            Selection {
                atlas: a.clone(),
                path: path.clone(),
            }
            .diagram(self.phase),
        );
        let mut list = col().gap(ui(3.));
        if self.links {
            for (target, incoming, status) in &a.paths[path] {
                if !self.phase.includes(status) {
                    continue;
                }
                let relation = if *incoming { "Used by" } else { "Uses" };
                let selection = Selection {
                    atlas: a.clone(),
                    path: target.clone(),
                };
                list = list.child(
                    button("")
                        .label(target.clone())
                        .child(
                            Ink::small()
                                .line_text(format!("{relation} · {status}   {target}"))
                                .shrink()
                                .truncate_middle(),
                        )
                        .on_press(move |s: &mut Workspace| selection.attach(s)),
                );
            }
        } else {
            for p in &a.changed {
                list = list.child(a.entry(p, path));
            }
        }

        view.child(
            col()
                .key(format!("map-list-{:?}", self.folder))
                .grow(1.)
                .min_h(0.)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .child(list),
        )
    }
}

impl Atlas {
    fn entry(self: &Arc<Self>, path: &str, focus: &str) -> El {
        let mut item = button("")
            .key(format!("map-path-{path}"))
            .label(path.to_owned())
            .w_full();
        if path == focus {
            item = item.fill(rgba(colors::FILL_SELECTED))
        }
        let (state, tone) = self.state(path);
        let selection = Selection {
            atlas: self.clone(),
            path: path.to_owned(),
        };
        item.child(Ink::detail().color(rgb(tone)).line_text(state))
            .child(
                Ink::small()
                    .line_text(path.to_owned())
                    .truncate_middle()
                    .min_w(0.)
                    .grow(1.),
            )
            .on_press(move |s: &mut Workspace| selection.attach(s))
    }
}

fn role(path: &str) -> (usize, &'static str) {
    let name = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path);
    match name {
        "presentation" => (0, "File"),
        "rune" | "site" | "web" | "app" | "mobile" | "ui" | "frontend" | "client" => (0, "App"),
        "server" | "worker" | "service" | "api" | "backend" | "auth" => (1, "Service"),
        "diff-engine" | "core" | "logic" | "engine" | "src" | "lib" => (2, "Engine"),
        "data" | "shared" | "db" | "storage" | "supabase" | "database" => (3, "Store"),
        "scripts" | "tooling" | "tear" | "infra" | "tests" | "evals" | "docker" => (4, "Tool"),
        "analytics" | "autofill" | "comparables" | "calculations" | "hooks" | "rules" => {
            (2, "Engine")
        }
        "services" | "clients" | "network" => (1, "Service"),
        "pages" | "dashboard" | "views" | "screens" | "components" | "design-system" => (0, "App"),
        "utility" | "utils" | "testing" | "config" => (4, "Tool"),
        "models" | "schema" | "schemas" | "state" | "cache" => (3, "Store"),
        _ if path.trim_end_matches('/').matches('/').count() == 1 && path.ends_with('/') => {
            match path.split('/').next() {
                Some("app" | "apps") => (0, "App"),
                Some("service") => (1, "Service"),
                _ => (3, "File"),
            }
        }
        _ if name.ends_with(".rs") || name.ends_with(".ts") => (2, "File"),
        _ => (3, "File"),
    }
}

impl Panel {
    fn scene(&self, a: &Arc<Atlas>, folder: &str, focus: &str) -> El {
        let key = format!("system-map-{:?}-{folder}", self.question);
        let [width, height] = rune::memo::layout_size(&key).unwrap_or([ui(560.), ui(720.)]);
        // Partition both trees identically so switching time never moves a surviving node.
        let owner = |file: &str| {
            let tail = file.strip_prefix(folder)?;
            let offset = tail
                .find('/')
                .filter(|&i| a.workspaces.contains(&file[..folder.len() + i + 1]))
                .map_or(0, |i| i + 1);
            let len = tail[offset..]
                .find('/')
                .map_or(file.len(), |i| folder.len() + offset + i + 1);
            Some(file[..len].to_owned())
        };
        let mut counts = BTreeMap::new();
        let mut wires = BTreeMap::new();
        let mut depth = BTreeMap::new();
        let mut visible = BTreeSet::new();
        let mut witness: Vec<&String> = vec![];
        let mut revision = "";
        // Walk actual file edges in each revision separately, before folding files
        // into folders. Otherwise two unrelated files can create a fictitious chain.
        for (i, tree) in [&a.map.before, &a.map.after].into_iter().enumerate() {
            let include = match self.phase {
                Phase::Before => i == 0,
                Phase::After => i == 1,
                Phase::Delta => true,
            };
            let mut distance = BTreeMap::new();
            let mut previous = BTreeMap::new();
            if matches!(
                self.question,
                Question::Changed | Question::Callers | Question::Dependencies
            ) {
                let mut queue = std::collections::VecDeque::new();
                for file in &a.changed {
                    if file.starts_with(folder) && tree.files.contains_key(file) {
                        distance.insert(file, 0usize);
                        queue.push_back(file);
                    }
                }
                if self.question != Question::Changed {
                    while let Some(file) = queue.pop_front() {
                        let next = distance[file] + 1;
                        for (other, incoming, status) in &a.paths[file] {
                            if *incoming != (self.question == Question::Callers)
                                || !other.starts_with(folder)
                                || (i == 0 && *status == "added")
                                || (i == 1 && *status == "removed")
                            {
                                continue;
                            }
                            if let std::collections::btree_map::Entry::Vacant(entry) =
                                distance.entry(other)
                            {
                                entry.insert(next);
                                previous.insert(other, file);
                                queue.push_back(other);
                            }
                        }
                    }
                }
            }
            let mut senders = BTreeMap::<String, BTreeSet<String>>::new();
            for file in tree.files.keys() {
                if let Some(id) = owner(file) {
                    if include && let Some(&d) = distance.get(file) {
                        if self.hovered.as_ref() == Some(&id)
                            && (witness.is_empty()
                                || d + 1 < witness.len()
                                || (d + 1 == witness.len() && revision == "Before" && i == 1))
                        {
                            revision = if i == 0 { "Before" } else { "After" };
                            witness.clear();
                            witness.push(file);
                            let mut current = file;
                            while let Some(parent) = previous.get(current) {
                                witness.push(parent);
                                current = parent;
                            }
                            if self.question == Question::Dependencies {
                                witness.reverse()
                            }
                        }
                        visible.insert(id.clone());
                        let best = depth.entry(id.clone()).or_insert(d);
                        *best = (*best).min(d);
                    }
                    counts.entry(id).or_insert([0usize; 2])[i] += 1;
                }
            }
            for (from, to) in &tree.edges {
                // Keep only shortest-path steps for dependency questions.
                match self.question {
                    Question::Dependencies if !matches!((distance.get(from),distance.get(to)),(Some(x),Some(y)) if *x+1==*y) =>
                    {
                        continue;
                    }
                    Question::Callers if !matches!((distance.get(from),distance.get(to)),(Some(x),Some(y)) if *y+1==*x) =>
                    {
                        continue;
                    }
                    Question::Changed
                        if !distance.contains_key(from) || !distance.contains_key(to) =>
                    {
                        continue;
                    }
                    _ => (),
                }
                if let (Some(src), Some(dst)) = (owner(from), owner(to))
                    && src != dst
                {
                    if self.question == Question::Shared {
                        senders.entry(dst).or_default().insert(src);
                    } else {
                        wires.entry((src, dst)).or_insert([0usize; 2])[i] += 1;
                    }
                }
            }
            for (dst, sources) in senders {
                if sources.len() < 2 {
                    continue;
                }
                if include {
                    visible.insert(dst.clone());
                    depth.insert(dst.clone(), 0);
                }
                for src in sources {
                    if include {
                        visible.insert(src.clone());
                        depth.entry(src.clone()).or_insert(1);
                    }
                    wires.entry((src, dst.clone())).or_insert([0usize; 2])[i] = 1;
                }
            }
        }
        if self.question != Question::Overview {
            counts.retain(|id, _| visible.contains(id));
            if counts.is_empty() {
                return col().items_center().child(Ink::body().text(
                    if self.question == Question::Shared {
                        "No component here has two distinct dependents."
                    } else {
                        "No changed files in this scope and revision."
                    },
                ));
            }
        }
        let mut fan_in = BTreeMap::new();
        if self.question == Question::Shared {
            for ((_, dst), [before, after]) in &wires {
                if self.phase == Phase::Before && *before == 0
                    || self.phase == Phase::After && *after == 0
                {
                    continue;
                }
                *fan_in.entry(dst).or_insert(0usize) += 1;
            }
        }
        let highlight = self
            .hovered
            .as_ref()
            .or_else(|| fan_in.iter().max_by_key(|(_, n)| **n).map(|(id, _)| *id));
        let mut neighbors = BTreeMap::new();
        if let Some(source) = highlight {
            for ((from, to), [before, after]) in &wires {
                let n = match self.phase {
                    Phase::Before => *before,
                    Phase::After => *after,
                    Phase::Delta => *before.max(after),
                };
                if n == 0 {
                    continue;
                }
                if from == source {
                    neighbors.entry(to).or_insert([0, 0])[0] = n
                }
                if to == source {
                    neighbors.entry(from).or_insert([0, 0])[1] = n
                }
            }
        }
        let mut lanes = BTreeMap::<usize, Vec<&String>>::new();
        for id in counts.keys() {
            lanes.entry(role(id).0).or_default().push(id);
        }
        let titles = ["Interfaces", "Services", "Logic", "Resources", "Operations"];
        let adaptive = !folder.is_empty()
            || self.question != Question::Overview
            || lanes
                .values()
                .any(|l| l.len() > 4 && l.len() * 3 > counts.len() * 2);
        let layered = matches!(
            self.question,
            Question::Callers | Question::Dependencies | Question::Shared
        );
        let columns = if adaptive {
            ((width / ui(155.)).round() as usize)
                .clamp(2, 8)
                .min(counts.len())
        } else {
            lanes.len()
        };
        let mut slots = BTreeMap::new();
        let mut rows = 0;
        if adaptive {
            let mut weights = BTreeMap::new();
            for ((from, to), n) in &wires {
                for id in [from, to] {
                    *weights.entry(id).or_insert(0usize) += n[0].max(n[1]);
                }
            }
            let mut ids: Vec<_> = counts.keys().collect();
            ids.sort_by_key(|id| {
                (
                    depth.get(*id).copied().unwrap_or(0),
                    std::cmp::Reverse(fan_in.get(id).copied().unwrap_or(0)),
                    std::cmp::Reverse(
                        a.districts
                            .get(*id)
                            .map_or(usize::from(a.state(id).0 != "Unchanged"), |v| v.1),
                    ),
                    std::cmp::Reverse(weights.get(id).copied().unwrap_or(0)),
                    std::cmp::Reverse(counts[*id][1]),
                )
            });
            lanes.clear();
            // Centre each level on the canvas. Long levels wrap without
            // displacing the root of the next dependency chain.
            for group in ids.chunk_by(|a, b| !layered || depth.get(*a) == depth.get(*b)) {
                for batch in group.chunks(columns) {
                    let mut order: Vec<_> = (0..batch.len()).collect();
                    order.sort_by_key(|x| (2 * x + 1).abs_diff(batch.len()));
                    for (id, col) in batch.iter().zip(order) {
                        let x = col as f32 + (columns - batch.len()) as f32 / 2.;
                        slots.insert(*id, (x, rows));
                        lanes.entry(col).or_default().push(*id);
                    }
                    rows += 1;
                }
            }
        }
        let step = (width / columns.max(1) as f32).max(ui(112.)) * self.scale;
        let size = (step * if adaptive { 0.65 } else { 0.73 }).min(ui(165.) * self.scale);
        let pitch = size * 0.86 + ui(78.);
        let h = height.max(
            ui(44.) + pitch * rows.max(lanes.values().map(Vec::len).max().unwrap_or(0)) as f32,
        );
        let w = step * columns as f32;
        let mut canvas = el().w(w).h(h).min_w(w).min_h(h);
        let mut centers = BTreeMap::new();
        let mut nodes = vec![];
        for (col_idx, (lane, mut ids)) in lanes.into_iter().enumerate() {
            let x = step * col_idx as f32;
            if !adaptive {
                canvas = canvas.child(
                    col()
                        .pin(Some(x + ui(2.)), Some(0.), None, None)
                        .w(step - ui(4.))
                        .padding(ui(12.))
                        .items_center()
                        .child(
                            Ink::body()
                                .hex(colors::INK_SECONDARY)
                                .line_text(titles[lane]),
                        ),
                );
                ids.sort_by_key(|id| {
                    (
                        std::cmp::Reverse(
                            a.districts
                                .get(*id)
                                .map_or(usize::from(a.state(id).0 != "Unchanged"), |v| v.1),
                        ),
                        a.paths[*id].is_empty(),
                        !id.ends_with('/'),
                        std::cmp::Reverse(counts[*id][1]),
                    )
                });
            }
            for (row, id) in ids.into_iter().enumerate() {
                let [before, after] = counts[id];
                if (self.phase == Phase::Before && before == 0)
                    || (self.phase == Phase::After && after == 0)
                {
                    continue;
                }
                let (x, row) = slots.get(id).map_or((x, row), |(col, r)| (*col * step, *r));
                let top = if layered {
                    ui(8.)
                } else if adaptive {
                    ui(8.) + ui(30.) * (col_idx % 2) as f32
                } else {
                    ui(52.)
                } + row as f32 * pitch;
                let active = highlight.map_or_else(
                    || id == focus || (id.ends_with('/') && focus.starts_with(id)),
                    |h| h == id,
                );
                centers.insert(id.clone(), ([x + step / 2., top + size * 0.57], active));
                let (state, tone) = a.state(id);
                let kind = role(id).1;
                let total = if self.phase == Phase::Before {
                    before
                } else {
                    after
                };
                let (caption, accent) = if let Some(n) = fan_in.get(id) {
                    (format!("{n} dependents"), active.then_some(0xd7e8a4))
                } else if let Some([outgoing, incoming]) = neighbors.get(id) {
                    match (*outgoing, *incoming) {
                        (0, n) => (format!("Dependent · {n}"), Some(0xb7cfff)),
                        (n, 0) => (format!("Dependency · {n}"), Some(0x92d7ca)),
                        (a, b) => (format!("↔  {a} / {b}"), Some(0xd7e8a4)),
                    }
                } else if self.phase == Phase::Delta && before == 0 {
                    (format!("Added  ·  {after}"), Some(colors::ADDED))
                } else if self.phase == Phase::Delta && after == 0 {
                    (format!("Removed  ·  {before}"), Some(colors::DELETED))
                } else if self.phase == Phase::Delta && state.starts_with("Changed") {
                    (
                        format!("{} changed", a.districts.get(id).map_or(1, |c| c.1)),
                        Some(tone),
                    )
                } else if layered {
                    let label = match (self.question, depth[id]) {
                        (Question::Shared, 0) => "Shared".to_owned(),
                        (Question::Shared, _) => "Consumer".to_owned(),
                        (_, 0) => "Changed".to_owned(),
                        (_, 1) => "Direct".to_owned(),
                        (_, n) => format!("{n} hops"),
                    };
                    (label, None)
                } else {
                    (format!("{kind}  ·  {total}"), None)
                };
                let selection = Selection {
                    atlas: a.clone(),
                    path: id.clone(),
                };
                let dir = id.ends_with('/');
                let label = id
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .replace(['-', '_'], " ");
                let mut name = match id.as_str() {
                    "native/rune/" => "Desktop".to_string(),
                    "native/tear/" => "Model tests".to_string(),
                    _ => label,
                };
                if let Some(first) = name.get_mut(..1) {
                    first.make_ascii_uppercase()
                }
                let hover = selection.clone();
                nodes.push(
                    col()
                        .key(if dir {
                            format!("district-{id}")
                        } else {
                            format!("map-path-{id}")
                        })
                        .pin(Some(x + ui(4.)), Some(top), None, None)
                        .w(step - ui(8.))
                        .items_center()
                        .role("button")
                        .focusable(true)
                        .label(id.clone())
                        .cursor(rune::Cursor::Pointer)
                        .on_hover_change(move |s: &mut Workspace, inside, _| {
                            if let Some(panel) = s
                                .repository_views
                                .get_mut(&hover.atlas.repo)
                                .and_then(|v| v.architecture.as_mut())
                            {
                                if inside {
                                    panel.hovered = Some(hover.path.clone())
                                } else if panel.hovered.as_ref() == Some(&hover.path) {
                                    panel.hovered = None
                                }
                            }
                        })
                        .child(machine(kind, accent.or(active.then_some(0xd7e8a4)), size))
                        .child(
                            Ink::body()
                                .line_text(name)
                                .fill(rgb(colors::CANVAS))
                                .truncate_middle()
                                .max_w(step - ui(12.)),
                        )
                        .child(
                            Ink::detail()
                                .color(accent.map(rgb).unwrap_or(rgba(colors::INK_SECONDARY)))
                                .line_text(format!("{caption}  {}", if dir { "›" } else { "" }))
                                .fill(rgb(colors::CANVAS))
                                .truncate_middle()
                                .max_w(step - ui(10.)),
                        )
                        .on_press_tx(move |s: &mut Workspace, tx| {
                            selection.attach(s);
                            tx.focus("repository", false);
                            if dir
                                && let Some(panel) = s
                                    .repository_views
                                    .get_mut(&selection.atlas.repo)
                                    .and_then(|v| v.architecture.as_mut())
                            {
                                panel.hovered = None;
                                panel.folder = Some(selection.path.clone());
                                panel.question = Question::Overview;
                            }
                        }),
                );
            }
        }
        let phase = self.phase;
        let tracing = highlight.is_some();
        let dense = !layered && wires.len() > centers.len() * 2;
        canvas = canvas.child(
            el().pin(Some(0.), Some(0.), None, None)
                .w(w)
                .h(h)
                .shape_with(move |_, _| {
                    let mut shape = rune::Shape::new();
                    for ((from, to), [before, after]) in &wires {
                        let (Some(&([x, y], a)), Some(&([u, v], b))) =
                            (centers.get(from), centers.get(to))
                        else {
                            continue;
                        };
                        if phase == Phase::Before && *before == 0
                            || phase == Phase::After && *after == 0
                        {
                            continue;
                        }
                        let changed = phase == Phase::Delta && before != after;
                        if !changed
                            && !a
                            && !b
                            && (tracing || (dense && (v - y).abs() > pitch * 1.6))
                        {
                            continue;
                        }
                        let color = if changed {
                            rgb(if after > before {
                                colors::ADDED
                            } else {
                                colors::DELETED
                            })
                        } else {
                            rgba(if tracing && a {
                                0x92d7caff
                            } else if tracing && b {
                                0xb7cfffff
                            } else if dense && !a && !b {
                                0xffffff1a
                            } else if layered {
                                0xffffff80
                            } else if a || b {
                                0xffffff88
                            } else {
                                0xffffff30
                            })
                        };
                        let bend = if x == u {
                            size * 0.74 * (v - y).signum()
                        } else if v != y {
                            size * 0.40 * (x - u).signum()
                        } else {
                            0.
                        };
                        let lift = if y == v {
                            size * (0.27 + 0.1 * ((u - x).abs() / step)) * (x - u).signum()
                        } else {
                            0.
                        };
                        let points: Vec<_> = (0..=40)
                            .map(|i| {
                                let t = i as f32 / 40.;
                                let k = 3. * t * (1. - t);
                                [x + (u - x) * t + k * bend, y + (v - y) * t + k * lift]
                            })
                            .collect();
                        let [p, q] = points[23];
                        let angle = (q - points[22][1]).atan2(p - points[22][0]);
                        let (s, c) = angle.sin_cos();
                        let r = size * 0.035;
                        shape = shape
                            .stroke(
                                points,
                                (if changed || a || b { 1.25 } else { 0.65 })
                                    + 0.32
                                        * (match phase {
                                            Phase::Before => *before,
                                            Phase::After => *after,
                                            Phase::Delta => *before.max(after),
                                        } as f32)
                                            .log2()
                                            .min(4.),
                                color,
                            )
                            .fill(
                                vec![
                                    [p + r * c, q + r * s],
                                    [p - r * c - r * s * 0.7, q - r * s + r * c * 0.7],
                                    [p - r * c + r * s * 0.7, q - r * s - r * c * 0.7],
                                ],
                                color,
                            );
                    }
                    shape
                }),
        );
        for node in nodes {
            canvas = canvas.child(node)
        }
        let scene = col()
            .key(key)
            .grow(1.)
            .min_h(0.)
            .min_w(0.)
            .scroll_xy()
            .child(canvas);
        if !matches!(self.question, Question::Dependencies | Question::Callers) {
            return scene;
        }
        let trace = if witness.is_empty() {
            "Hover a component to trace a file path. Arrows point to dependencies.".to_owned()
        } else {
            let files = witness
                .iter()
                .map(|f| f.strip_prefix(folder).unwrap_or(f))
                .collect::<Vec<_>>()
                .join("  →  ");
            format!("{revision}  ·  {files}")
        };
        col().grow(1.).min_h(0.).min_w(0.).child(scene).child(
            col()
                .key("map-trace")
                .h(ui(52.))
                .min_w(0.)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .child(Ink::small().hex(colors::INK_SECONDARY).text(trace)),
        )
    }
}
// A common oblique camera keeps the plinth and light direction consistent
// across machines. Trace each rounded footprint, then lift its roof along z.
fn machine(kind: &str, accent: Option<u32>, width: f32) -> El {
    let kind = kind.to_owned();
    el().w(width).h(width * 0.86).shape_with(move |[w, _], _| {
        let scale = w / 128.;
        let mut shape = rune::Shape::new();
        let mut solid = |x: f32,
                         y: f32,
                         z: f32,
                         a: f32,
                         b: f32,
                         r: f32,
                         height: f32,
                         top: u32,
                         side: u32,
                         outline: Option<u32>| {
            let mut roof = Vec::new();
            for (i, (dx, dy)) in [(1., 1.), (-1., 1.), (-1., -1.), (1., -1.)]
                .into_iter()
                .enumerate()
            {
                for j in 0..=6 {
                    let t = (i as f32 + j as f32 / 6.) * std::f32::consts::FRAC_PI_2;
                    let u = x + dx * (a - r) + r * t.cos();
                    let v = y + dy * (b - r) + r * t.sin();
                    roof.push([
                        (64. + u * 0.93 + v * 0.38) * scale,
                        (80. - u * 0.2 + v * 0.49 - z - height) * scale,
                    ]);
                }
            }
            roof.push(roof[0]);
            let mut body = std::mem::take(&mut shape);
            for segment in roof.windows(2) {
                let [p, q] = [segment[0], segment[1]];
                if p[0] <= q[0] {
                    continue;
                }
                let shade = if p[1] < q[1] { 0.87 } else { 1. };
                body = body.fill(
                    vec![
                        p,
                        q,
                        [q[0], q[1] + height * scale],
                        [p[0], p[1] + height * scale],
                    ],
                    rgb(side).alpha(shade),
                );
            }
            shape = body.fill(roof.clone(), rgb(top)).stroke(
                roof,
                if outline.is_some() { 1.45 } else { 0.65 } * scale,
                outline.map(rgb).unwrap_or(rgba(0xffffff40)),
            );
        };
        solid(0., 0., 0., 49., 36., 8., 6., 0x242424, 0x191919, accent);
        let blue = 0xa4b9d4;
        let mint = 0x8fcdbd;
        let dark = 0x323232;
        match kind.as_str() {
            "Store" => {
                for i in 0..3 {
                    solid(
                        0.,
                        0.,
                        6. + 18. * i as f32,
                        31.,
                        31.,
                        31.,
                        15.,
                        0x191919,
                        dark,
                        None,
                    );
                }
                solid(0., 0., 57., 31., 31., 31., 5., blue, 0x65748a, None);
            }
            "Engine" => {
                solid(0., 0., 6., 32., 32., 32., 7., 0x494949, dark, None);
                solid(0., 0., 13., 18., 18., 18., 5., dark, 0x181818, None);
                let ring = |start: f32| {
                    (0..=40)
                        .map(|i| {
                            let t = start + std::f32::consts::PI * i as f32 / 40.;
                            [(64. + 46. * t.cos()) * scale, (43. + 20. * t.sin()) * scale]
                        })
                        .collect::<Vec<_>>()
                };
                shape = shape.stroke(ring(std::f32::consts::PI), scale, rgb(0x9889a8));
                for i in 0..28 {
                    let t = i as f32 / 28.;
                    let points = (0..36)
                        .map(|j| {
                            let a = j as f32 * std::f32::consts::TAU / 36.;
                            [
                                (64. - 10. * t + 30. * (1. - t) * a.cos()) * scale,
                                (42. - 11. * t + 30. * (1. - t) * a.sin()) * scale,
                            ]
                        })
                        .collect::<Vec<_>>();
                    let c = (75. + 127. * (t * 1.45).min(1.)) as u32;
                    shape = shape.fill(points, rgb((c + 6) * 65536 + c * 256 + (c + 25)));
                }
                shape = shape.stroke(ring(0.), 1.3 * scale, rgb(0xb7a7c5));
            }
            "Service" => {
                for y in [-21., 0., 21.] {
                    solid(0., y, 6., 31., 8., 4., 36., 0x505050, dark, None);
                    solid(0., y, 42., 26., 4., 3., 3., mint, 0x56857b, None);
                }
            }
            "Tool" => {
                solid(0., 0., 6., 39., 28., 6., 12., 0x484848, dark, None);
                for (y, x) in [(-16., 15.), (0., -16.), (16., 5.)] {
                    solid(0., y, 18., 31., 4., 4., 1., 0x171717, dark, None);
                    solid(x, y, 19., 6., 6., 2., 11., blue, 0x65748a, None);
                }
            }
            "App" => {
                solid(0., 0., 6., 28., 28., 28., 8., 0x454545, dark, None);
                solid(0., 0., 14., 7., 5., 2., 19., 0x434343, dark, None);
                solid(0., 0., 24., 36., 5., 3., 43., 0x5d5d5d, 0x454545, None);
                solid(0., 6., 29., 32., 1., 1., 35., 0xdeecba, 0x99aa7b, None);
            }
            _ => {
                for y in [-14., 0., 14.] {
                    solid(
                        0.,
                        y,
                        6.,
                        26.,
                        3.,
                        2.,
                        if y > 0. { 32. } else { 44. },
                        if y == 0. { blue } else { 0x666666 },
                        if y == 0. { 0x8094ad } else { 0x3f3f3f },
                        None,
                    );
                }
            }
        }
        shape
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::testing::*;
    #[test]
    fn rust_dependency_changes_are_resolved_from_committed_trees() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo(root, "main");
        std::fs::create_dir_all(root.join("app/src")).unwrap();
        std::fs::create_dir(root.join("core")).unwrap();
        for (file, body) in [
            ("core/Cargo.toml", ""),
            ("app/Cargo.toml", "[dependencies]\ncore={path='../core'}"),
            ("app/src/main.rs", "mod entry; // mod fake;"),
            ("app/src/entry.rs", ""),
            ("app/src/fake.rs", ""),
        ] {
            std::fs::write(root.join(file), body).unwrap();
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        std::fs::write(root.join("app/src/main.rs"), "").unwrap();
        git(root, &["commit", "-am", "remove module"]);
        let map = compare(root.to_str().unwrap(), "HEAD").unwrap();
        assert_eq!(map.before.edges.len(), 2);
        assert!(
            map.before
                .edges
                .contains(&("app/src/main.rs".into(), "app/src/entry.rs".into()))
        );
        assert_eq!(
            map.after.edges,
            BTreeSet::from([("app/Cargo.toml".into(), "core/Cargo.toml".into())])
        );
    }
    #[test]
    fn working_tree_and_index_resolve_different_files_without_mutating_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo(root, "main");
        for (path, text) in [
            ("entry.ts", "import './old'"),
            ("old.ts", ""),
            (".gitignore", "ignored.ts"),
        ] {
            std::fs::write(root.join(path), text).unwrap();
        }
        let fresh = compare(root.to_str().unwrap(), "AUTO").unwrap();
        assert!(fresh.base.is_empty());
        assert_eq!(fresh.after.files.len(), 3);
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        std::fs::write(root.join("entry.ts"), "import './staged'").unwrap();
        std::fs::write(root.join("staged.ts"), "").unwrap();
        git(root, &["add", "."]);
        std::fs::write(root.join("entry.ts"), "import './local'").unwrap();
        std::fs::remove_file(root.join("old.ts")).unwrap();
        std::fs::write(root.join("local.ts"), "").unwrap();
        std::fs::write(root.join("ignored.ts"), "").unwrap();
        let cwd = root.to_str().unwrap();
        let staged = compare(cwd, "INDEX").unwrap();
        let work = compare(cwd, "AUTO").unwrap();
        assert_eq!(
            staged.after.edges,
            BTreeSet::from([("entry.ts".into(), "staged.ts".into())])
        );
        assert_eq!(
            work.after.edges,
            BTreeSet::from([("entry.ts".into(), "local.ts".into())])
        );
        assert!(!work.after.files.contains_key("ignored.ts"));
        assert!(!work.after.files.contains_key("old.ts"));
        assert_eq!(compare(cwd, "INDEX").unwrap().head, staged.head);
        assert_eq!(Atlas::new(cwd.into(), work).changed.len(), 4);
    }
    #[test]
    fn mixed_workspace_discovers_packages_under_arbitrary_directories() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo(root, "main");
        for path in [
            "products/payments/go.mod",
            "products/payments/main.go",
            "products/store/pyproject.toml",
            "products/store/main.py",
            "products/README.md",
            "main.swift",
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        let mut rt = harness(idle_view(root), (670., 790.));
        click(&mut rt, "review-Architecture");
        run_until(&mut rt, |s| {
            s.repository_views.values().any(|v| {
                v.architecture
                    .as_ref()
                    .and_then(|p| p.result.as_ref())
                    .is_some()
            })
        });
        frames(&mut rt, 5);
        for key in [
            "district-products/payments/",
            "district-products/store/",
            "map-path-products/README.md",
            "map-path-main.swift",
        ] {
            assert!(rect(&rt, key).is_some(), "{key}");
        }
        click(&mut rt, "district-products/payments/");
        assert!(rect(&rt, "map-path-products/payments/main.go").is_some());
        click(&mut rt, "map-path-products/payments/main.go");
        press(
            &mut rt,
            rune::Key::Left,
            rune::Mods {
                shift: true,
                ..Default::default()
            },
        );
        assert!(rect(&rt, "map-path-products/payments/main.go").is_some());
        press(&mut rt, rune::Key::Left, rune::Mods::default());
        assert!(rect(&rt, "map-up").is_some());
        press(&mut rt, rune::Key::Left, rune::Mods::default());
        assert!(rect(&rt, "map-up").is_none());
        assert!(rt.state.repository);
        press(&mut rt, rune::Key::Left, rune::Mods::default());
        assert!(!rt.state.repository);
    }
    #[test]
    fn questions_follow_transitive_links_without_inventing_folder_connections() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo(root, "main");
        std::fs::create_dir(root.join("ui")).unwrap();
        for (file, body) in [
            ("entry.ts", "import './ui/main';"),
            ("ui/main.ts", "import '../core';"),
            ("ui/other.ts", "import '../unrelated';"),
            ("core.ts", "import './store';"),
            ("store.ts", ""),
            ("unrelated.ts", ""),
        ] {
            std::fs::write(root.join(file), body).unwrap();
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        std::fs::write(root.join("core.ts"), "import './store'; export const x=1;").unwrap();
        git(root, &["commit", "-am", "core"]);
        let mut rt = harness(idle_view(root), (670., 790.));
        click(&mut rt, "review-Architecture");
        run_until(&mut rt, |s| {
            s.repository_views.values().any(|v| {
                v.architecture
                    .as_ref()
                    .and_then(|p| p.result.as_ref())
                    .is_some()
            })
        });
        frames(&mut rt, 5);
        click(&mut rt, "map-questions");
        click(&mut rt, "map-Callers");
        assert!(rect(&rt, "map-path-entry.ts").is_some());
        assert!(rect(&rt, "map-path-store.ts").is_none());
        assert!(rect(&rt, "map-path-unrelated.ts").is_none());
        click(&mut rt, "map-questions");
        click(&mut rt, "map-Dependencies");
        assert!(rect(&rt, "map-path-entry.ts").is_none());
        assert!(rect(&rt, "map-path-store.ts").is_some());
        assert!(rect(&rt, "map-trace").is_some());
    }
    #[test]
    fn architecture_selection_survives_git_and_validates_answers() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo(root, "main");
        std::fs::write(root.join("old.ts"), "export const old = 1;").unwrap();
        std::fs::write(root.join("app.ts"), "import './old';").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        std::fs::remove_file(root.join("old.ts")).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/new.ts"), "export const value = 1;").unwrap();
        std::fs::write(root.join("app.ts"), "export {value} from './src/new.js';").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "change"]);
        let mut state = Workspace::empty();
        let mut view = idle_view(root);
        view.status = inferay_native_diff::get_git_status(root.to_str().unwrap());
        state.repository = true;
        state.sidebar = false;
        state.status.clear();
        state.repository_view = Some(view.path.clone());
        state.repository_views.insert(view.path.clone(), view);
        state.profile = root.to_owned();
        let mut rt = crate::task::testing::view_runtime(state, (1380., 840.));
        frames(&mut rt, 5);
        let y = center(&rt, "review-Architecture").1;
        for key in ["history", "changes", "git-operations", "expand-git"] {
            assert!((center(&rt, key).1 - y).abs() < 1.);
        }
        click(&mut rt, "review-Architecture");
        run_until(&mut rt, |s| {
            s.repository_views.values().any(|v| {
                v.architecture
                    .as_ref()
                    .and_then(|p| p.result.as_ref())
                    .is_some()
            })
        });
        frames(&mut rt, 4);
        assert!((center(&rt, "review-Git").1 - y).abs() < 1.);
        assert!(rect(&rt, "repository-branch").is_some());
        click(&mut rt, "repository-picker");
        assert!(rect(&rt, "repository-menu").is_some());
        click_at(&mut rt, (1100., 650.));
        assert!(rect(&rt, "map-path-old.ts").is_some());
        let (x, y) = center(&rt, "district-src/");
        rt.pointer_move(x, y);
        frames(&mut rt, 3);
        let panel = rt
            .state
            .repository_views
            .values()
            .next()
            .unwrap()
            .architecture
            .as_ref()
            .unwrap();
        assert_eq!(panel.hovered.as_deref(), Some("src/"));
        assert!(rt.state.conversations[0].map_selection.is_none());
        click(&mut rt, "map-options");
        click(&mut rt, "map-After");
        assert!(rect(&rt, "map-path-old.ts").is_none());
        click(&mut rt, "map-options");
        click(&mut rt, "map-Before");
        assert!(rect(&rt, "district-src/").is_none());
        click(&mut rt, "map-options");
        click(&mut rt, "map-Delta");
        click(&mut rt, "map-options");
        click(&mut rt, "map-Changes");
        click(&mut rt, "map-focus");
        let selection = rt.state.conversations[0].map_selection.as_ref().unwrap();
        assert_eq!(selection.path, "app.ts");
        assert_eq!((selection.atlas.added, selection.atlas.removed), (1, 1));
        assert!(selection.context().contains("src/new.ts"));
        let answer = |name: &str| json!({"head":selection.atlas.map.head,"focus":name}).to_string();
        assert!(selection.answer(&answer("src/new.ts")).is_some());
        assert!(selection.answer(&answer("missing.ts")).is_none());
        click(&mut rt, "map-options");
        click(&mut rt, "map-Before");
        assert!(rect(&rt, "node-false-old.ts").is_some());
        assert!(rect(&rt, "node-false-src/new.ts").is_none());
        click(&mut rt, "map-options");
        click(&mut rt, "map-After");
        assert!(rect(&rt, "node-false-src/new.ts").is_some());
        assert!(rect(&rt, "node-false-old.ts").is_none());
        click(&mut rt, "map-options");
        click(&mut rt, "map-System Map");
        click(&mut rt, "district-src/");
        assert_eq!(
            rt.state.conversations[0]
                .map_selection
                .as_ref()
                .unwrap()
                .path,
            "src/"
        );
        click(&mut rt, "map-path-src/new.ts");
        frames(&mut rt, 5);
        let chip = rect(&rt, "map-chip").unwrap();
        let shell = rect(&rt, "chat-input-shell-0").unwrap();
        assert!(chip[1] >= shell[1] && chip[1] + chip[3] <= shell[1] + shell[3]);
        assert!(rt.state.conversations[0].input.content().is_empty());
        click(&mut rt, "review-Git");
        assert_eq!(
            rt.state.conversations[0]
                .map_selection
                .as_ref()
                .unwrap()
                .path,
            "src/new.ts"
        );
        click(&mut rt, "map-clear");
        assert!(rt.state.conversations[0].map_selection.is_none());
        assert!(rt.state.conversations[0].input.content().is_empty());
    }
}
