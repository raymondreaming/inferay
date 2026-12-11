//! ⌘K: find a file in the project's repositories and open it as a pane.
use super::*;
use crate::colors::{self, rgba};
use crate::icons;
use crate::input;
use crate::ui::{Ink, MEDIUM, border, icon_sized, shadow_lg};
use crate::zoom::ui;
use rune::{El, Key, KeyEvent, col, el, row};

const LIMIT: &str = "50";

pub(crate) struct Hit {
    pub(crate) root: String,
    pub(crate) path: String,
    /// Characters of `path` the query matched.
    positions: Vec<usize>,
}

pub(crate) struct Palette {
    pub(crate) input: TextInput,
    pub(crate) hits: Vec<Hit>,
    pub(crate) selected: usize,
    pub(crate) error: Option<String>,
    pub(crate) task: Option<Task>,
}

/// `text` with the characters at `positions` (counted from `offset`) in the accent.
fn highlighted(text: &str, offset: usize, positions: &[usize], ink: Ink) -> El {
    let mut spans = vec![];
    for (i, (start, c)) in text.char_indices().enumerate() {
        if positions.contains(&(offset + i)) {
            let mut span = rune::Span::new(start, start + c.len_utf8());
            span.color = Some(rgba((colors::ACCENT << 8) | 0xff));
            spans.push(span);
        }
    }
    rune::rich(text.to_owned(), spans)
        .font(ink.style())
        .color(ink.color)
        .truncate()
        .offset(0., ink.baseline())
}

impl Workspace {
    /// The repositories the palette searches: the one the repository panel
    /// shows, or else every open repository of the project.
    fn search_roots(&self) -> Vec<(String, String)> {
        let open = self.projects[self.project]
            .repositories
            .iter()
            .filter(|(_, path)| self.repository_is_open(path));
        match self.repository_view.as_ref().filter(|_| self.repository) {
            Some(shown) => open.filter(|(_, path)| path == shown).cloned().collect(),
            None => open.cloned().collect(),
        }
    }

    pub(crate) fn open_quick_open(&mut self, tx: &mut Tx) {
        let mut input = TextInput::field("Go to file");
        input.height_limits = (20., 20.);
        input.focus();
        for chat in &mut self.conversations {
            chat.input.edit.focused = false;
        }
        self.quick_open = Some(Palette {
            input,
            hits: vec![],
            selected: 0,
            error: None,
            task: None,
        });
        self.search_files();
        tx.focus("quick-open-input", false);
    }

    pub(crate) fn close_quick_open(&mut self) {
        self.quick_open = None;
        if let Some(chat) = self.conversations.get_mut(self.selected) {
            chat.input.focus();
        }
    }

    fn search_files(&mut self) {
        let roots = self.search_roots();
        let (backend, profile) = (self.backend.clone(), self.profile.clone());
        let Some(palette) = &mut self.quick_open else {
            return;
        };
        palette.selected = 0;
        if roots.is_empty() {
            palette.hits.clear();
            palette.task = None;
            return;
        }
        let query = palette.input.content().to_owned();
        let mut pairs = vec![("q", query.as_str()), ("limit", LIMIT)];
        pairs.extend(roots.iter().map(|(_, root)| ("cwd", root.as_str())));
        let request = project_pages::query("/api/files/search", &pairs);
        palette.task = Some(crate::task::spawn(
            async move {
                backend
                    .get_or_try_init(|| Backend::connect(profile))
                    .await?
                    .request(reqwest::Method::GET, &request, None)
                    .await
            },
            |s: &mut Workspace, result, _| {
                let Some(palette) = &mut s.quick_open else {
                    return;
                };
                palette.task = None;
                match result {
                    Ok(response) => {
                        palette.error = None;
                        palette.hits = response["results"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|hit| Hit {
                                root: hit["cwd"].as_str().unwrap_or_default().to_owned(),
                                path: hit["path"].as_str().unwrap_or_default().to_owned(),
                                positions: hit["positions"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|p| p.as_u64().map(|p| p as usize))
                                    .collect(),
                            })
                            .collect();
                    }
                    Err(error) => palette.error = Some(format!("{error:#}")),
                }
            },
        ));
    }

    fn pick_file(&mut self, index: usize, tx: &mut Tx) {
        let Some(hit) = self
            .quick_open
            .as_mut()
            .and_then(|palette| palette.hits.get(index))
        else {
            return;
        };
        let (root, path) = (hit.root.clone(), hit.path.clone());
        self.quick_open = None;
        self.open_file(root, path, tx);
    }

    fn quick_open_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        let Some(palette) = &mut self.quick_open else {
            return false;
        };
        let count = palette.hits.len();
        match event.key {
            Key::Up | Key::Down if count > 0 => {
                palette.selected = if matches!(event.key, Key::Up) {
                    (palette.selected + count - 1) % count
                } else {
                    (palette.selected + 1) % count
                };
                tx.scroll_into_view(format!("quick-open-{}", palette.selected));
                true
            }
            _ => false,
        }
    }

    /// The sidebar's Search field, which opens the palette.
    pub(super) fn sidebar_search(&self) -> El {
        let open = self.quick_open.is_some();
        let field = border(
            row()
                .key("sidebar-search")
                .role("button")
                .label("Search (⌘K)")
                .h(ui(32.))
                .px(ui(8.))
                .mt(ui(4.))
                .mb(ui(6.))
                .gap(ui(8.))
                .items_center()
                .radius(ui(6.))
                .cursor(rune::Cursor::Pointer),
            colors::STROKE,
        );
        let field = if open {
            field.fill(rgba(colors::FILL_SELECTED))
        } else {
            field.hover(rgba(colors::FILL_HOVER))
        };
        field
            .child(icon_sized(&icons::SEARCH, 14.).opacity(0.7))
            .child(
                Ink::small()
                    .weight(MEDIUM)
                    .hex(if open { colors::INK } else { colors::INK_MUTED })
                    .line_text("Search")
                    .grow(1.)
                    .min_w(0.),
            )
            .child(Ink::new(11.).hex(colors::INK_FAINT).line_text("⌘K"))
            .on_press_tx(|s: &mut Workspace, tx| s.open_quick_open(tx))
    }

    pub(super) fn quick_open_overlay(&self) -> Option<El> {
        let palette = self.quick_open.as_ref()?;
        let field = input::field(&palette.input, "quick-open-input", |s: &mut Workspace| {
            &mut s.quick_open.as_mut().expect("quick open").input
        })
        .single_line()
        .on_input_key(|s: &mut Workspace, event, tx| s.quick_open_key(event, tx))
        .on_input_change(|s: &mut Workspace, _| s.search_files())
        .on_submit(|s: &mut Workspace, tx| {
            let selected = s.quick_open.as_ref().map_or(0, |p| p.selected);
            s.pick_file(selected, tx)
        });
        let search = row()
            .h(ui(42.))
            .px(ui(12.))
            .gap(ui(8.))
            .items_center()
            .border_sides([0., 0., 1., 0.], rgba(colors::STROKE))
            .border_layout()
            .child(icon_sized(&icons::SEARCH, 14.).opacity(0.7))
            .child(
                col()
                    .grow(1.)
                    .min_w(0.)
                    .child(input::frame(&palette.input, field)),
            );
        let viewport = rune::memo::window_layout("chat-grid").unwrap_or([
            0.,
            0.,
            self.viewport.0,
            self.viewport.1,
        ]);
        let width = ui(560.).min(viewport[2] - ui(24.));
        let roots = self.search_roots();
        let mut list = col()
            .key("quick-open-results")
            .max_h(ui(380.))
            .padding(ui(6.))
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            });
        let query = !palette.input.content().trim().is_empty();
        let empty = if roots.is_empty() {
            Some("Add a repository to this project to search its files".to_owned())
        } else if let Some(error) = &palette.error {
            Some(error.clone())
        } else if palette.hits.is_empty() && palette.task.is_some() {
            Some("Searching…".to_owned())
        } else if palette.hits.is_empty() {
            Some(
                if query {
                    "No matching files"
                } else {
                    "No files found"
                }
                .to_owned(),
            )
        } else {
            None
        };
        if let Some(empty) = empty {
            list = list.child(
                el().px(ui(6.))
                    .py(ui(6.))
                    .child(Ink::small().hex(colors::INK_MUTED).text(empty)),
            );
        }
        for (i, hit) in palette.hits.iter().enumerate() {
            let slash = hit.path.rfind('/');
            let name = slash.map_or(hit.path.as_str(), |at| &hit.path[at + 1..]);
            let offset = slash.map_or(0, |at| hit.path[..at + 1].chars().count());
            let mut folder = slash.map_or("", |at| &hit.path[..at]).to_owned();
            // With several repositories, say which one the file is in.
            if roots.len() > 1
                && let Some((repository, _)) = roots.iter().find(|(_, root)| *root == hit.root)
            {
                folder = if folder.is_empty() {
                    repository.clone()
                } else {
                    format!("{repository}/{folder}")
                };
            }
            // Folder positions move past the repository name put in front.
            let prefix = folder.chars().count() - offset.saturating_sub(1);
            let shifted: Vec<usize> = hit.positions.iter().map(|p| p + prefix).collect();
            let mut item = row()
                .key(format!("quick-open-{i}"))
                .role("option")
                .label(hit.path.clone())
                .checked(i == palette.selected)
                .h(ui(30.))
                .px(ui(8.))
                .gap(ui(8.))
                .items_center()
                .radius(ui(6.))
                .cursor(rune::Cursor::Pointer)
                .on_press_tx(move |s: &mut Workspace, tx| s.pick_file(i, tx));
            item = if i == palette.selected {
                item.fill(rgba(colors::FILL_SELECTED))
            } else {
                item.hover(rgba(colors::FILL_HOVER))
            };
            item = item.child(icon_sized(icons::file_icon(name), 16.)).child(
                row().grow(1.).min_w(0.).child(highlighted(
                    name,
                    offset,
                    if query { &hit.positions } else { &[] },
                    Ink::new(13.).hex(colors::INK),
                )),
            );
            if !folder.is_empty() {
                item = item.child(
                    row()
                        .max_w(width * 0.45)
                        .min_w(0.)
                        .shrink()
                        .justify_end()
                        .child(highlighted(
                            &folder,
                            0,
                            if query { &shifted } else { &[] },
                            Ink::new(11.).mono().hex(colors::INK_MUTED),
                        )),
                );
            }
            list = list.child(item);
        }
        let panel = shadow_lg(border(
            col()
                .key("quick-open")
                .role("dialog")
                .label("Go to file")
                .w(width)
                .radius(ui(10.))
                .clip_rounded(ui(10.))
                .fill(colors::rgb(colors::RAISED))
                .modal(true, |s: &mut Workspace| s.close_quick_open()),
            colors::FILL_STRONG,
        ))
        .pin(
            Some(viewport[0] + (viewport[2] - width) / 2.),
            Some(viewport[1] + viewport[3] * 0.12),
            None,
            None,
        )
        .child(search)
        .child(list);
        Some(panel)
    }
}
