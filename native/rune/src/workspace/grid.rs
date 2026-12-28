use super::*;
use crate::colors::{self, rgb, rgba};
use crate::ui::{Ink, button, icon_sized, provider_mark};
use crate::zoom::ui;
use rune::{Curve, Easing, El, Phase, Transition, col, el, row};

pub(super) fn focus_motion() -> Curve {
    Curve::tween(0.24, Easing::EASE_IN_OUT)
}

impl Workspace {
    /// The dock ids of the current project's panes: its chats, then its files.
    pub(crate) fn pane_ids(&self) -> Vec<String> {
        self.conversations
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.closed && c.project == self.project)
            .map(|(i, c)| c.pane.clone().unwrap_or_else(|| format!("draft-{i}")))
            .chain(
                self.files
                    .iter()
                    .filter(|file| file.project == self.project)
                    .map(|file| file.id()),
            )
            .collect()
    }

    pub(crate) fn visible_columns(&self) -> serde_json::Value {
        inferay_presentation::dock::responsive_columns(
            &serde_json::json!({"width": self.chat_width, "columns":3}),
        )
    }

    pub(crate) fn chat_focus_key(&mut self, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if event.key != rune::Key::Down
            || event.mods != rune::Mods::default()
            || self.settings
            || self.menu.is_some()
            || self.quick_open.is_some()
            || self.project_pages.page.is_some()
            || self.project_picker
            || self.new_menu
            || !self
                .conversations
                .get(self.selected)
                .is_some_and(|c| !c.closed && c.project == self.project)
        {
            return false;
        }
        if self.chat_focus.is_some() {
            self.return_to_grid(tx);
        } else {
            self.focus_chat(self.selected, tx);
        }
        true
    }

    fn focus_chat(&mut self, index: usize, tx: &mut rune::Tx) {
        tx.motion_curve(focus_motion());
        self.chat_focus = Some(ChatFocus {
            graph_open: self.repository,
            graph_expanded: self.repository_expanded,
            graph_width: self.repository_width,
        });
        self.repository_expanded = false;
        if !self.repository
            && self.chat_width >= 740.
            && let Some(path) = self.active_repository_path().cloned()
        {
            self.repository_width = self.repository_width.min(self.chat_width * 0.4);
            self.open_repository(path);
            self.repository = true;
            if let Some(view) = self.current_repository_mut() {
                view.focus_graph();
            }
        }
        self.bring_forward(index, tx);
    }

    pub(crate) fn return_to_grid(&mut self, tx: &mut rune::Tx) {
        tx.motion_curve(focus_motion());
        self.exit_chat_focus();
        tx.scroll_into_view(format!("chat-pane-{}", self.selected));
    }

    pub(crate) fn exit_chat_focus(&mut self) {
        if let Some(previous) = self.chat_focus.take() {
            self.repository_expanded = previous.graph_expanded;
            if !previous.graph_open {
                self.repository_width = previous.graph_width;
                self.close_graph();
            }
        }
    }

    pub(crate) fn chat_grid(&self) -> El {
        let (tree, width, height, min_height) = inferay_presentation::dock::native_grid(
            self.pane_ids(),
            self.chat_width,
            &self.projects[self.project].dock,
        );
        let viewport = rune::memo::layout_size("chat-grid-scroll").unwrap_or([0., 0.]);
        let tree = tree.map(Arc::new);
        let motion = Curve::tween(0.16, Easing::EASE_OUT);
        let mut backdrop = col()
            .key("chat-depth")
            .pin(Some(0.), Some(0.), Some(0.), Some(0.))
            .animated_changes()
            .opacity_motion(motion);
        if self.chat_focus.is_some() {
            backdrop = backdrop
                .pin(Some(0.), Some(0.), None, Some(0.))
                .w(ui(self.chat_width))
                .opacity(0.)
                .inert();
        }
        let grid =
            col()
                .key("chat-grid")
                .grow(1.)
                .min_w(0.)
                .h_full()
                .on_layout(|s: &mut Workspace, rect| {
                    let width = rect[2] / crate::zoom::factor();
                    // Preserve grid positions while the graph takes space from the chat.
                    if s.chat_focus.is_none() && (s.chat_width - width).abs() > 1. {
                        s.chat_width = width;
                    }
                })
                .child(
                    backdrop.child(
                        col()
                            .instant_changes()
                            .key("chat-grid-scroll")
                            .pin(Some(0.), Some(0.), Some(0.), Some(0.))
                            .scroll(rune::ScrollSpec {
                                stick_bottom: false,
                            })
                            .child(
                                col()
                                    .h((viewport[1] * height).max(ui(min_height)))
                                    .w(viewport[0] * width)
                                    .child(tree.as_ref().map_or_else(el, |tree| {
                                        self.dock_branch(tree, tree, vec![])
                                    })),
                            ),
                    ),
                );
        if self.chat_focus.is_none() {
            return grid;
        }
        grid.child(
            col()
                .key("focus-stage")
                .pin(Some(0.), Some(0.), Some(0.), Some(0.))
                .animated_changes()
                .transition(Transition::opacity())
                .transition_motion(motion, motion)
                .child(self.chat_pane(
                    self.selected,
                    self.focus_header(rune::memo::layout_size("chat-grid").unwrap_or(viewport)[0]),
                )),
        )
    }

    fn bring_forward(&mut self, index: usize, tx: &mut rune::Tx) {
        self.conversations[self.selected].input.edit.focused = false;
        self.select_chat_pane(index);
        if !self.conversations[index].loaded && !self.conversations[index].loading {
            self.load_transcript(200, tx);
        }
        self.conversations[index].input.focus();
    }

    fn chat_title(&self, index: usize, container: El) -> El {
        let chat = &self.conversations[index];
        container
            .child(provider_mark(chat.config.agent_kind.as_str(), 14.))
            .child(
                Ink::small()
                    .weight(crate::ui::MEDIUM)
                    .line_text(chat.title.clone())
                    .grow(1.)
                    .min_w(0.),
            )
    }

    fn focus_header(&self, width: f32) -> El {
        let peers: Vec<_> = self
            .conversations
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.closed && c.project == self.project)
            .map(|(i, _)| i)
            .collect();
        let pos = peers.iter().position(|i| *i == self.selected).unwrap_or(0);
        let mut header = self.chat_title(
            self.selected,
            pane_header().key(format!("chat-header-{}", self.selected)),
        );
        let arrow = |forward: bool| {
            let i = peers[(pos + if forward { 1 } else { peers.len() - 1 }) % peers.len()];
            button("")
                .key(if forward {
                    "focus-next"
                } else {
                    "focus-previous"
                })
                .label(if forward {
                    "Next chat"
                } else {
                    "Previous chat"
                })
                .child(
                    icon_sized(&crate::icons::CHEVRON_RIGHT, 14.).rotate(if forward {
                        0.
                    } else {
                        std::f32::consts::PI
                    }),
                )
                .on_press_tx(move |s: &mut Workspace, tx| s.bring_forward(i, tx))
        };
        if peers.len() > 1 && width >= ui(260.) {
            let mut nav = row().items_center().child(arrow(false));
            if width >= ui(360.) {
                nav = nav.child(Ink::small().hex(colors::INK_MUTED).line_text(format!(
                    "{} / {}",
                    pos + 1,
                    peers.len()
                )));
            }
            header = header.child(nav.child(arrow(true)));
        }
        if self.repository
            && width >= ui(490.)
            && let Some(stats) = self
                .repository_view
                .as_ref()
                .and_then(|path| self.repository_stats.get(path))
        {
            let files = stats.files;
            header = header.child(
                row()
                    .key("focus-changes")
                    .gap(ui(6.))
                    .items_center()
                    .child(icon_sized(&crate::icons::DIFF_UNIFIED, 14.))
                    .child(
                        Ink::small()
                            .hex(colors::INK_MUTED)
                            .line_text(if files == 1 {
                                "1 file".into()
                            } else {
                                format!("{files} files")
                            }),
                    )
                    .child(
                        Ink::small()
                            .color(rgb(colors::ADDED))
                            .line_text(format!("+{}", stats.additions)),
                    )
                    .child(
                        Ink::small()
                            .color(rgb(colors::DELETED))
                            .line_text(format!("−{}", stats.deletions)),
                    ),
            );
        }
        header.child(
            button("")
                .label("Return to grid")
                .child(icon_sized(&crate::icons::LAYOUT_GRID, 14.))
                .child(Ink::small().line_text("Grid"))
                .key("focus-close")
                .on_press_tx(|s: &mut Workspace, tx| {
                    s.return_to_grid(tx);
                }),
        )
    }

    fn dock_branch(
        &self,
        tree: &inferay_presentation::dock::Tree,
        root: &Arc<inferay_presentation::dock::Tree>,
        path: Vec<&'static str>,
    ) -> El {
        use inferay_presentation::dock::Tree;
        if let Tree::Split {
            ratio,
            direction,
            first,
            second,
        } = tree
        {
            let ratio = *ratio as f32;
            let horizontal = direction == "horizontal";
            let key = format!("dock-split-{path:?}");
            let bounds = rune::memo::window_layout(&key).unwrap_or([0., 0., 1., 1.]);
            let mut first_path = path.clone();
            first_path.push("first");
            let mut second_path = path.clone();
            second_path.push("second");
            let container = if horizontal { row() } else { col() };
            let root_tree = root.clone();
            let divider_path = path.clone();
            let mut divider = el()
                .key(format!("divider-{path:?}"))
                .fill(rgba(0xffffff00))
                .on_drag(move |s: &mut Workspace, drag, _| {
                    let [x, y] = drag.window_point();
                    let ratio = if horizontal {
                        (x - bounds[0]) / bounds[2]
                    } else {
                        (y - bounds[1]) / bounds[3]
                    };
                    match drag.phase {
                        Phase::Down => {
                            s.dock_resize = Some(DockResize {
                                path: divider_path.clone(),
                                tree: serde_json::to_value(root_tree.as_ref()).unwrap(),
                            });
                        }
                        Phase::Move => s.preview_dock_resize(ratio),
                        _ => s.finish_dock_resize(ratio, drag.cancelled()),
                    }
                })
                .child(
                    if horizontal {
                        el().pin(Some(ui(2.)), Some(0.), None, Some(0.)).w(ui(1.))
                    } else {
                        el().pin(Some(0.), Some(ui(2.)), Some(0.), None).h(ui(1.))
                    }
                    .fill(rgba(crate::colors::FILL_SELECTED)),
                );
            divider = if horizontal {
                divider
                    .w(ui(5.))
                    .mx(ui(-2.))
                    .h_full()
                    .cursor(rune::Cursor::ResizeColumn)
            } else {
                divider
                    .h(ui(5.))
                    .my(ui(-2.))
                    .w_full()
                    .cursor(rune::Cursor::ResizeRow)
            };
            return container
                .key(key)
                .w_full()
                .h_full()
                .min_h(0.)
                .min_w(0.)
                .child(
                    col()
                        .grow(ratio)
                        .min_w(0.)
                        .min_h(0.)
                        .clip_rounded(0.)
                        .child(self.dock_branch(first, root, first_path)),
                )
                .child(divider)
                .child(
                    col()
                        .grow(1. - ratio)
                        .min_w(0.)
                        .min_h(0.)
                        .clip_rounded(0.)
                        .child(self.dock_branch(second, root, second_path)),
                );
        }
        let Tree::Panel { id } = tree else {
            return el();
        };
        let id = id.as_str();
        if super::file_pane::is_file_pane(id) {
            return self
                .files
                .iter()
                .position(|file| file.project == self.project && file.id() == id)
                .map_or_else(el, |index| self.file_pane(index));
        }
        let Some(index) = self
            .conversations
            .iter()
            .enumerate()
            .find(|(i, c)| {
                c.pane
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("draft-{i}"))
                    == id
            })
            .map(|(i, _)| i)
        else {
            return el();
        };
        // Keep the dock geometry and scroll positions while this pane is in front.
        if self.chat_focus.is_some() && index == self.selected {
            return el();
        }
        let header = self.chat_title(index, pane_header().key(format!("chat-header-{index}")));
        self.chat_pane(
            index,
            header.child(
                button("")
                    .key(format!("focus-open-{index}"))
                    .label("Focus chat")
                    .px(ui(6.))
                    .child(icon_sized(&crate::icons::EXPAND, 13.))
                    .on_press_tx(move |s: &mut Workspace, tx| s.focus_chat(index, tx)),
            ),
        )
    }

    fn chat_pane(&self, index: usize, header: El) -> El {
        let mut pane = col().key(format!("chat-pane-{index}"));
        // Only match visible panes. Switching focused chats must not animate
        // their hidden grid counterparts across the workspace.
        if self.chat_focus.is_none() || self.selected == index {
            pane = pane
                .animated_changes()
                .frame_motion(rune::Anim::INSTANT)
                .matched(format!("chat-{index}"))
                .matched_crop()
                .matched_motion(focus_motion());
        }
        pane.w_full()
            .h_full()
            .min_w(0.)
            .min_h(0.)
            .on_drop_files(move |s: &mut Workspace, paths, _| {
                s.attach_images(index, paths.to_vec())
            })
            // A click anywhere in the pane puts the cursor in its message box,
            // unless it landed on something that took focus itself: selectable
            // message text (for ⌘A / ⌘C) or a control.
            .on_press_tx(move |s: &mut Workspace, tx| {
                s.select_chat_pane(index);
                if tx.focused().is_none() {
                    s.conversations[index].input.focus();
                }
            })
            .child(header.instant_changes())
            .child(self.transcript(index).instant_changes())
            .child(self.composer(index).instant_changes())
    }

    pub(crate) fn select_chat_pane(&mut self, index: usize) {
        if self.selected != index {
            self.selected = index;
            self.projects[self.project].selected = index;
            self.persist_workspace_preferences(None);
        }
    }

    fn preview_dock_resize(&mut self, ratio: f32) {
        let Some(resize) = &self.dock_resize else {
            return;
        };
        if let Ok(updated) = inferay_presentation::dock::resize_preview(
            &serde_json::json!({"tree":resize.tree,"path":resize.path,"ratio":ratio}),
        ) {
            self.projects[self.project].dock =
                serde_json::json!({"tree":updated["tree"],"preset":["grid",3]});
        }
    }

    fn finish_dock_resize(&mut self, ratio: f32, cancelled: bool) {
        let Some(resize) = self.dock_resize.take() else {
            return;
        };
        if cancelled {
            return;
        }
        self.save_dock(Some(
            serde_json::json!({"type":"resize","path":resize.path,"ratio":ratio}),
        ));
    }

    /// Saves the current project's panes and, with an action, the change to
    /// their layout, so the grid reopens the same way.
    pub(crate) fn save_dock(&mut self, action: Option<serde_json::Value>) {
        let Some((workspace, legacy)) = self.projects[self.project].dock_workspace.clone() else {
            return;
        };
        let mut request = serde_json::json!({
            "workspaceId":workspace,"legacyWorkspaceId":legacy,"ids":self.pane_ids(),"columns":3,
            "visibleColumns":self.visible_columns()
        });
        if let Some(action) = action {
            request["action"] = action;
        }
        self.persist_workspace_preferences(Some(request));
    }
}

/// The bar along the top of every grid pane, chat or file: the same height
/// and divider, so panes side by side line up.
pub(super) fn pane_header() -> El {
    row()
        .h(ui(34.))
        .shrink()
        .pl(ui(12.))
        .pr(ui(6.))
        .gap(ui(8.))
        .items_center()
        .border_sides([0., 0., 1., 0.], rgba(crate::colors::STROKE))
        .border_layout()
}
