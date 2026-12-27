use super::*;
use crate::colors::{self, rgb, rgba};
use crate::ui::{Ink, button, icon_sized, pin_fill, provider_mark, shadow_lg};
use crate::zoom::ui;
use rune::{Curve, Easing, El, Phase, Transition, col, el, row};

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
        self.chat_focus = !self.chat_focus;
        tx.motion_curve(Curve::tween(0.30, Easing::EASE_OUT));
        true
    }

    pub(crate) fn chat_grid(&self) -> El {
        let (tree, width, height, min_height) = inferay_presentation::dock::native_grid(
            self.pane_ids(),
            self.chat_width,
            &self.projects[self.project].dock,
        );
        let viewport = rune::memo::layout_size("chat-grid").unwrap_or([0., 0.]);
        let tree = tree.map(Arc::new);
        let motion = Curve::tween(0.30, Easing::EASE_OUT);
        let mut backdrop = col()
            .key("chat-depth")
            .pin(Some(0.), Some(0.), Some(0.), Some(0.))
            .animated_changes()
            .scale_motion(motion)
            .opacity_motion(motion);
        if self.chat_focus {
            backdrop = backdrop.scale(0.86).blur(ui(1.5)).opacity(0.30).inert();
        }
        let grid =
            col()
                .key("chat-grid")
                .grow(1.)
                .min_w(0.)
                .h_full()
                .on_layout(|s: &mut Workspace, rect| {
                    let width = rect[2] / crate::zoom::factor();
                    if (s.chat_width - width).abs() > 1. {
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
        if !self.chat_focus {
            return grid;
        }
        self.focus_stage(grid, viewport, motion)
    }

    fn focus_stage(&self, grid: El, viewport: [f32; 2], motion: Curve) -> El {
        let index = self.selected;
        let chat = &self.conversations[index];
        let mut edits = chat
            .transcript
            .rows()
            .iter()
            .rev()
            .filter(|r| {
                r.message
                    .render
                    .as_ref()
                    .is_some_and(|render| render.edit.is_some())
            })
            .peekable();
        let has_edits = edits.peek().is_some();
        let [width, height] = viewport;
        let peers: Vec<_> = self
            .conversations
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.closed && c.project == self.project)
            .map(|(i, _)| i)
            .collect();
        let multiple = peers.len() > 1;
        let wide = width >= ui(960.) && multiple && !self.sidebar;
        let compact = has_edits && width < ui(740.);
        let top = (height * 0.067).min(ui(56.));
        let bottom = if multiple { top.max(ui(48.)) } else { top };
        let mut left = ((width - ui(720.)) * 0.5).max(ui(12.));
        if wide {
            left = left.max(ui(190.));
        }
        let mut right = left;
        if has_edits && !compact {
            right = (width * 0.04).max(ui(12.));
            left = if wide {
                width * 0.22
            } else {
                ((width * 0.66 - ui(550.)) * 0.5).max(right)
            };
        }
        let mut grid = grid.child(
            pin_fill()
                .key("focus-dismiss")
                .animated_changes()
                .transition(Transition::opacity())
                .fill(rgba(0x05091170))
                .radial_gradient(
                    [0.46, 0.44],
                    [width * 0.74, height * 0.85],
                    [
                        (0., rgba(0x247eb076)),
                        (0.58, rgba(0x18507542)),
                        (0.85, rgba(0x26214528)),
                        (1., rgba(0x07091100)),
                    ],
                )
                .child(orbit(viewport))
                .on_press(|s: &mut Workspace| s.chat_focus = false),
        );
        if wide {
            let columns = if has_edits || peers.len() == 2 { 1 } else { 2 };
            for side in 0..columns {
                let mut stack = col().gap(ui(12.)).py(ui(12.));
                for &i in peers
                    .iter()
                    .filter(|&&i| i != index)
                    .skip(side)
                    .step_by(columns)
                {
                    stack = stack.child(self.chat_preview(i, side == 1));
                }
                let rail = (left - ui(22.)).min(ui(320.));
                let inset = left - rail - ui(10.);
                grid = grid.child(
                    col()
                        .key(format!("focus-switcher-{side}"))
                        .pin(
                            (side == 0).then_some(inset),
                            Some(top),
                            (side == 1).then_some(inset),
                            Some(bottom),
                        )
                        .w(rail)
                        .animated_changes()
                        .transition(
                            Transition::offset(ui(if side == 0 { -32. } else { 32. }), 0.)
                                .combined(Transition::opacity()),
                        )
                        .scroll(rune::ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(
                            stack
                                .min_h((height - top - bottom).max(0.))
                                .justify_center(),
                        ),
                );
            }
        }
        if multiple {
            grid = grid.child(self.focus_navigation(&peers, bottom));
        }
        let mut stage = (if compact { col() } else { row() })
            .key(format!("focus-stage-{index}"))
            .pin(Some(left), Some(top), Some(right), Some(bottom))
            .gap(ui(16.))
            .animated_changes()
            .transition(Transition::scale(0.84).combined(Transition::opacity()))
            .transition_motion(motion, Curve::tween(0.22, Easing::EASE_IN_OUT))
            .child(
                shadow_lg(
                    col()
                        .grow(1.)
                        .min_w(0.)
                        .min_h(0.)
                        .instant_changes()
                        .radius(ui(18.))
                        .clip_rounded(ui(18.))
                        .gradient(rgb(0x151b24), rgb(0x0e1117))
                        .border_gradient(1., rgba(0xb7edff85), rgba(0x86aaff33))
                        .border_layout()
                        .shadow(ui(12.), ui(48.), rgba(0x01040cbb))
                        .shadow(0., ui(22.), rgba(0x54d6ff18)),
                )
                .child(self.chat_pane(index)),
            );
        if has_edits {
            let mut cards = col().gap(ui(10.)).padding(ui(10.));
            let mut count = 0;
            for edit in edits {
                cards = cards.child(edit.rich.render(&format!("focus-{}", edit.message.id)));
                count += 1;
            }
            let mut panel = shadow_lg(
                col()
                    .key("focus-edits")
                    .radius(ui(14.))
                    .clip_rounded(ui(14.))
                    .gradient(rgba(0x15222ced), rgba(0x10141bed))
                    .border_gradient(1., rgba(0x9edbdc60), rgba(0xb3c9ff20))
                    .border_layout()
                    .animated_changes()
                    .transition(Transition::offset(ui(36.), 0.).combined(Transition::opacity())),
            )
            .child(
                pane_header()
                    .child(icon_sized(&crate::icons::DIFF_UNIFIED, 14.))
                    .child(Ink::small().line_text("Chat edits").grow(1.))
                    .child(
                        Ink::small()
                            .mono()
                            .hex(0x9ee8dcff)
                            .line_text(format!("{count:02}")),
                    ),
            );
            panel = if compact {
                panel.h(viewport[1] * 0.30).w_full()
            } else {
                panel
                    .w((width * 0.26).min(ui(420.)))
                    .self_center()
                    .max_h((height - top * 2.5 - bottom).max(ui(100.)))
            };
            stage = stage.child(
                panel.child(
                    col()
                        .shrink()
                        .min_h(0.)
                        .scroll(rune::ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(cards),
                ),
            );
        }
        grid.child(stage)
    }

    fn bring_forward(&mut self, index: usize, tx: &mut rune::Tx) {
        self.conversations[self.selected].input.edit.focused = false;
        self.select_chat_pane(index);
        if !self.conversations[index].loaded && !self.conversations[index].loading {
            self.load_transcript(200, tx);
        }
        self.conversations[index].input.focus();
    }

    fn chat_preview(&self, i: usize, right: bool) -> El {
        let other = &self.conversations[i];
        let working = other.run.is_working();
        let mut card = col()
            .key(format!("focus-switch-{i}"))
            .role("button")
            .focusable(true)
            .label(other.title.clone())
            .cursor(rune::Cursor::Pointer)
            .mx(ui(7.))
            .padding(ui(12.))
            .gap(ui(8.))
            .radius(ui(12.))
            .fill(rgba(0x101822df))
            .hover(rgba(0x22384aff))
            .hover_scale(1.04)
            .border_gradient(
                1.,
                rgba(if working { 0x67e7ff79 } else { 0xaec7f038 }),
                rgba(0xaec7f014),
            )
            .skew_xy(0., if right { 0.035 } else { -0.035 })
            .child(
                row()
                    .items_center()
                    .gap(ui(7.))
                    .child(provider_mark(other.config.agent_kind.as_str(), 14.))
                    .child(
                        Ink::small()
                            .weight(crate::ui::MEDIUM)
                            .line_text(other.title.clone())
                            .min_w(0.)
                            .grow(1.),
                    ),
            )
            .on_press_tx(move |s: &mut Workspace, tx| s.bring_forward(i, tx));
        if let Some(last) = other
            .transcript
            .rows()
            .iter()
            .rev()
            .map(|r| &r.message)
            .find(|m| matches!(m.role.as_str(), "user" | "assistant") && !m.content.is_empty())
        {
            card = card.child(
                Ink::small()
                    .hex(colors::INK_SECONDARY)
                    .text(
                        last.content
                            .chars()
                            .take(160)
                            .collect::<String>()
                            .replace("**", "")
                            .replace('`', ""),
                    )
                    .max_lines(3),
            );
        }
        let tone = if working {
            0x72e6ffff
        } else {
            colors::INK_MUTED
        };
        card.child(
            row()
                .items_center()
                .gap(ui(6.))
                .child(
                    el().w(ui(5.))
                        .h(ui(5.))
                        .radius(ui(3.))
                        .fill(rgba(tone))
                        .shadow(0., ui(6.), rgba(tone)),
                )
                .child(
                    Ink::detail()
                        .hex(tone)
                        .line_text(if working { "Working" } else { "Idle" }),
                ),
        )
    }

    fn focus_navigation(&self, peers: &[usize], bottom: f32) -> El {
        let pos = peers.iter().position(|i| *i == self.selected).unwrap_or(0);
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
        row()
            .pin(Some(0.), None, Some(0.), Some(0.))
            .h(bottom)
            .items_center()
            .justify_center()
            .child(
                row()
                    .items_center()
                    .gap(ui(6.))
                    .radius(ui(18.))
                    .padding(ui(3.))
                    .fill(rgba(0x111a27f5))
                    .border(1., rgba(0x94ccff38))
                    .animated_changes()
                    .transition(Transition::offset(0., ui(12.)).combined(Transition::opacity()))
                    .child(arrow(false))
                    .child(Ink::small().mono().hex(0xc3f2ffff).line_text(format!(
                        "{:02} / {:02}",
                        pos + 1,
                        peers.len()
                    )))
                    .child(arrow(true)),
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
        if self.chat_focus && index == self.selected {
            return el();
        }
        self.chat_pane(index)
    }

    fn chat_pane(&self, index: usize) -> El {
        let mut header = pane_header()
            .key(format!("chat-header-{index}"))
            .child(provider_mark(
                self.conversations[index].config.agent_kind.as_str(),
                14.,
            ))
            .child(
                Ink::small()
                    .weight(crate::ui::MEDIUM)
                    .line_text(self.conversations[index].title.clone())
                    .grow(1.)
                    .min_w(0.),
            );
        if self.chat_focus && index == self.selected {
            header = header.h(ui(42.)).child(
                button("")
                    .label("Return to grid")
                    .child(icon_sized(&crate::icons::LAYOUT_GRID, 14.))
                    .child(Ink::small().line_text("Grid  ↓"))
                    .key("focus-close")
                    .on_press(|s: &mut Workspace| s.chat_focus = false),
            );
        }
        col()
            .key(format!("chat-pane-{index}"))
            .w_full()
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
            .child(header)
            .child(self.transcript(index))
            .child(self.composer(index))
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

// A shallow ellipse behind the cards gives a fixed reference for their depth.
fn orbit([w, h]: [f32; 2]) -> El {
    rune::memo(
        "focus-orbit",
        (w.to_bits(), h.to_bits(), ui(1.).to_bits()),
        || {
            let point = |angle: f32, r: f32| {
                let (sin, cos) = angle.sin_cos();
                [
                    w * (0.5 + 0.48 * r * cos),
                    h * (0.53 + r * (0.35 * sin - 0.12 * cos)),
                ]
            };
            let mut shape = rune::Shape::new();
            for r in [1., 1.035, 1.18] {
                let path = (0..=180)
                    .map(|i| point(i as f32 * std::f32::consts::TAU / 180., r))
                    .collect::<Vec<_>>();
                shape = shape.stroke(path, 1., rgba(0x7dd7ff19));
            }
            for i in 0..120 {
                let angle = i as f32 * std::f32::consts::TAU / 120.;
                shape = shape.stroke(
                    vec![
                        point(angle, 1.04),
                        point(angle, if i % 5 == 0 { 1.065 } else { 1.05 }),
                    ],
                    1.,
                    rgba(0x9edfff50),
                );
            }
            rune::canvas(shape)
                .pin(Some(0.), Some(0.), Some(0.), Some(0.))
                .inert()
        },
    )
}
