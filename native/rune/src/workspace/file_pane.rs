//! Read-only files opened beside the chats as dock panes.
use super::*;
use crate::colors;
use crate::repository::diff_view::{code, gutter};
use crate::syntax::LineStyles;
use crate::ui::{Ink, SEMIBOLD, button, icon_sized};
use crate::zoom::ui;
use rune::{El, GrowthSpec, ScrollSpec, col, row};
use std::borrow::Cow;

/// Dock ids of file panes start with this, followed by the file's absolute path.
const PREFIX: &str = "file:";

pub(crate) struct FileText {
    lines: Arc<[String]>,
    styles: Vec<LineStyles>,
}

pub(crate) struct FilePane {
    pub(crate) project: usize,
    /// The repository the file was opened from, which `/api/files/content`
    /// confines the path to.
    pub(crate) root: String,
    pub(crate) path: String,
    pub(crate) text: Option<Result<Arc<FileText>, String>>,
    task: Option<Task>,
}

impl FilePane {
    pub(crate) fn id(&self) -> String {
        format!("{PREFIX}{}/{}", self.root, self.path)
    }

    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

pub(crate) fn is_file_pane(id: &str) -> bool {
    id.starts_with(PREFIX)
}

fn tree_ids(tree: &serde_json::Value, ids: &mut Vec<String>) {
    match tree["type"].as_str() {
        Some("panel") => ids.extend(tree["id"].as_str().map(str::to_owned)),
        Some("split") => {
            tree_ids(&tree["first"], ids);
            tree_ids(&tree["second"], ids);
        }
        _ => {}
    }
}

impl Workspace {
    /// The file panes each project's saved dock layout still holds, so files
    /// reopen where they were. A file whose repository left the project stays
    /// closed.
    pub(crate) fn restore_file_panes(&mut self) {
        self.files.clear();
        for (project, saved) in self.projects.iter().enumerate() {
            let mut ids = vec![];
            tree_ids(&saved.dock["tree"], &mut ids);
            for id in ids {
                let Some(absolute) = id.strip_prefix(PREFIX) else {
                    continue;
                };
                let Some((root, path)) = saved
                    .repositories
                    .iter()
                    .filter_map(|(_, root)| {
                        let path = absolute.strip_prefix(root.as_str())?.strip_prefix('/')?;
                        Some((root.clone(), path.to_owned()))
                    })
                    .max_by_key(|(root, _)| root.len())
                else {
                    continue;
                };
                self.files.push(FilePane {
                    project,
                    root,
                    path,
                    text: None,
                    task: None,
                });
            }
        }
    }

    /// Opens `path` under `root` as a pane in the current project's grid, or
    /// brings the pane that already shows it forward.
    pub(crate) fn open_file(&mut self, root: String, path: String, tx: &mut Tx) {
        let pane = FilePane {
            project: self.project,
            root,
            path,
            text: None,
            task: None,
        };
        let id = pane.id();
        let index = match self
            .files
            .iter()
            .position(|file| file.project == self.project && file.id() == id)
        {
            Some(index) => index,
            None => {
                self.files.push(pane);
                self.save_dock(None);
                self.files.len() - 1
            }
        };
        self.load_files();
        self.project_pages.page = None;
        self.settings = false;
        if self.repository_expanded {
            self.repository = false;
        }
        for chat in &mut self.conversations {
            chat.input.edit.focused = false;
        }
        tx.scroll_into_view(file_pane_key(index));
        tx.focus(file_lines_key(index), false);
    }

    pub(crate) fn close_file(&mut self, index: usize) {
        self.files.remove(index);
        self.save_dock(None);
    }

    /// Reads the current project's files that have not been read yet.
    pub(crate) fn load_files(&mut self) {
        let theme = self.syntax_theme.clone();
        for (index, file) in self.files.iter_mut().enumerate() {
            if file.project != self.project || file.text.is_some() || file.task.is_some() {
                continue;
            }
            let id = file.id();
            let request = project_pages::query(
                "/api/files/content",
                &[("cwd", &file.root), ("path", &file.path)],
            );
            let (backend, profile) = (self.backend.clone(), self.profile.clone());
            let (path, theme) = (file.path.clone(), theme.clone());
            file.task = Some(crate::task::spawn(
                async move {
                    let response = async {
                        // At launch the services may still be finishing an earlier
                        // run, and refuse a connection for a moment: try again
                        // for a few seconds before reporting the file unreadable.
                        let mut attempt = 0;
                        let backend = loop {
                            match backend
                                .get_or_try_init(|| Backend::connect(profile.clone()))
                                .await
                            {
                                Ok(backend) => break backend.clone(),
                                Err(_) if attempt < 10 => {
                                    attempt += 1;
                                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                                }
                                Err(error) => return Err(error),
                            }
                        };
                        backend.request(reqwest::Method::GET, &request, None).await
                    }
                    .await
                    .map_err(|error| format!("Could not open {path}: {error:#}"))?;
                    let content = response["content"].as_str().unwrap_or_default();
                    let lines: Vec<&str> = content
                        .strip_suffix('\n')
                        .unwrap_or(content)
                        .split('\n')
                        .map(|line| line.strip_suffix('\r').unwrap_or(line))
                        .collect();
                    Ok(Arc::new(FileText {
                        lines: lines.into_iter().map(str::to_owned).collect(),
                        styles: vec![],
                    }))
                },
                move |s: &mut Workspace, result, _| {
                    let Some(file) = s.files.get_mut(index).filter(|f| f.id() == id) else {
                        return;
                    };
                    file.task = None;
                    file.text = Some(result);
                    let Some(Ok(plain)) = &file.text else { return };
                    let lines = plain.lines.clone();
                    let path = file.path.clone();
                    file.task = Some(crate::task::background(
                        move || {
                            let refs = lines.iter().map(String::as_str).collect::<Vec<_>>();
                            let styles = crate::syntax::line_highlights(&refs, &path, &theme);
                            Arc::new(FileText { lines, styles })
                        },
                        move |s, colored, _| {
                            if let Some(file) = s.files.get_mut(index).filter(|f| f.id() == id) {
                                file.text = Some(Ok(colored));
                                file.task = None;
                            }
                        },
                    ));
                },
            ));
        }
    }

    pub(super) fn file_pane(&self, index: usize) -> El {
        let file = &self.files[index];
        let header = super::grid::pane_header()
            .child(icon_sized(crate::icons::file_icon(file.name()), 14.))
            // The whole path, its folders quiet and the file name strong.
            .child({
                let folder = &file.path[..file.path.len() - file.name().len()];
                let mut path = row().grow(1.).min_w(0.).items_center();
                if !folder.is_empty() {
                    path = path.child(
                        Ink::small()
                            .hex(colors::INK_MUTED)
                            .line_text(folder.to_owned())
                            .key(format!("file-path-{index}"))
                            .shrink(),
                    );
                }
                path.child(
                    Ink::small()
                        .weight(SEMIBOLD)
                        .line_text(file.name().to_owned()),
                )
            })
            .child(
                button("")
                    .key(format!("close-file-{index}"))
                    .label(format!("Close {}", file.path))
                    .w(ui(24.))
                    .h(ui(24.))
                    .px(ui(0.))
                    .justify_center()
                    .child(icon_sized(&crate::icons::X, 12.))
                    .on_press(move |s: &mut Workspace| s.close_file(index)),
            );
        let message = |text: String| {
            col()
                .grow(1.)
                .padding(ui(12.))
                .child(Ink::small().hex(colors::INK_MUTED).text(text))
        };
        let body = match &file.text {
            None => message("Opening…".into()),
            Some(Err(error)) => message(error.clone()),
            Some(Ok(text)) => {
                let text = text.clone();
                let ink = Ink::new(colors::DIFF_TEXT).mono().line(colors::DIFF_ROW);
                // Long lines scroll sideways: the code is as wide as its longest
                // line (monospace, about 0.62 em a character), or the pane.
                let longest = text
                    .lines
                    .iter()
                    .map(|line| line.chars().count())
                    .max()
                    .unwrap_or(0) as f32;
                let pane = rune::memo::layout_size(&file_pane_key(index)).map_or(0., |[w, _]| w);
                let width = (colors::DIFF_GUTTER + 24. + longest * colors::DIFF_TEXT * 0.62)
                    .max(pane / crate::zoom::factor());
                col()
                    .key(format!("file-scroll-x-{index}"))
                    .grow(1.)
                    .min_h(0.)
                    .min_w(0.)
                    .scroll_x()
                    .child(
                        col()
                            .w(ui(width))
                            .key(format!("file-code-{index}"))
                            .h_full()
                            .child(
                                col()
                                    .key(file_lines_key(index))
                                    .focusable(true)
                                    .no_focus_ring()
                                    .grow(1.)
                                    .min_h(0.)
                                    .min_w(0.)
                                    .py(ui(6.))
                                    .scroll(ScrollSpec {
                                        stick_bottom: false,
                                    })
                                    .child(
                                        col()
                                            .key(format!("file-rows-{index}"))
                                            .growth(GrowthSpec::default())
                                            .virtual_rows(
                                                text.lines.len(),
                                                ui(colors::DIFF_ROW),
                                                move |_: &Workspace, line| {
                                                    Cow::Owned(format!("file-{index}-line-{line}"))
                                                },
                                                move |_: &Workspace, line| {
                                                    row()
                                                        .key(format!("file-{index}-line-{line}"))
                                                        .w_full()
                                                        .h(ui(colors::DIFF_ROW))
                                                        .clip_rounded(0.)
                                                        .gap(ui(12.))
                                                        .pr(ui(12.))
                                                        .child(gutter(Some(line + 1), ink))
                                                        .child(code(
                                                            &text.lines[line],
                                                            text.styles
                                                                .get(line)
                                                                .map_or(&[], Vec::as_slice),
                                                            ink,
                                                        ))
                                                },
                                            )
                                            .virtual_rows_version(0),
                                    ),
                            ),
                    )
            }
        };
        col()
            .key(file_pane_key(index))
            .w_full()
            .h_full()
            .min_w(0.)
            .min_h(0.)
            .child(header)
            .child(body)
    }
}

pub(crate) fn file_pane_key(index: usize) -> String {
    format!("file-pane-{index}")
}

fn file_lines_key(index: usize) -> String {
    format!("file-lines-{index}")
}
