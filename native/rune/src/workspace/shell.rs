use super::*;
use crate::colors::{self, rgb, rgba};
use crate::icons;
use crate::input;
use crate::ui::HOVER_MENU_GRACE;
use crate::ui::{
    Ink, MEDIUM, border, button, icon, icon_sized, menu_surface, shadow_lg, titlebar_surface,
};
use crate::zoom::ui;
use rune::{Cx, El, Phase, col, el, row};
use std::time::Duration;

pub(crate) fn view(s: &Workspace, cx: &mut Cx<Workspace>) -> El {
    crate::zoom::apply(s.zoom);
    crate::zoom::set_scale(cx.env().scale);
    crate::baseline::set_frame(s.font, cx.env().scale);
    let height = s.zoom.titlebar_height();
    cx.set_titlebar(rune::Titlebar::new(height).traffic_lights(16., (height - 14.) / 2.));
    s.root()
        .key("workspace-root")
        .on_window_focus(|s: &mut Workspace, active, _| {
            if active && !s.watched_roots.is_empty() {
                s.reconcile_repositories.notify_one();
            }
        })
        .instant_changes()
        .hover_motion_within(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .on_layout(|s: &mut Workspace, rect| {
            let size = (rect[2], rect[3]);
            if s.viewport != size {
                s.viewport = size;
            }
            let width = size.0 / crate::zoom::factor();
            if s.project_pages.viewport_width != width {
                s.project_pages.viewport_width = width;
            }
        })
}

impl Workspace {
    fn shell_colors(&self) -> (rune::Color, rune::Color) {
        let shell = match self.appearance {
            Appearance::Dark => rgba((colors::SURFACE << 8) | 255),
            Appearance::Glass => rgba((self.glass_opacity * 255.) as u32),
            Appearance::Scene => rgba(0x18212a88),
        };
        let canvas = match self.appearance {
            Appearance::Dark => rgba((colors::CANVAS << 8) | 255),
            Appearance::Glass => rgba(0x04040478),
            // The Dim setting alone darkens a scene, evenly across the window.
            Appearance::Scene => rgba(0),
        };
        (shell, canvas)
    }

    fn root(&self) -> El {
        let (shell, canvas) = self.shell_colors();
        if self.project_picker
            || self
                .projects
                .iter()
                .all(|p| self.closed_projects.contains(p.id.as_deref().unwrap_or("")))
        {
            let body = Ink::body();
            let mut picker = col()
                .padding(ui(24.))
                .gap(ui(8.))
                .child(body.text("Open a workspace"))
                .child(body.text("Closing a tab keeps its chats, repositories and files."));
            for (index, project) in self.projects.iter().enumerate() {
                picker = picker.child(
                    button(&project.name)
                        .key(format!("reopen-project-{index}"))
                        .on_press_tx(move |s: &mut Workspace, tx| {
                            s.select_project(index, tx);
                            s.persist_workspace_preferences(None);
                        }),
                );
            }
            return col()
                .w_full()
                .h_full()
                .fill(shell)
                .child(self.titlebar())
                .child(picker)
                .children(self.new_menu_overlay());
        }
        let mut root = el().w_full().h_full().fill(shell);
        if self.appearance == Appearance::Scene {
            if let Some(scene) = &self.scene {
                root = root.child(
                    el().pin(Some(0.), Some(0.), Some(0.), Some(0.))
                        .pixels_fit(scene, rune::SurfaceFit::Fill),
                );
            }
            root = root.child(
                el().pin(Some(0.), Some(0.), Some(0.), Some(0.))
                    .fill(rgba((self.scene_dim * 255.) as u32)),
            );
        }
        if self.appearance == Appearance::Glass {
            root = root.child(
                el().pin(Some(0.), Some(0.), Some(0.), Some(0.))
                    .fill(rgba(crate::colors::FILL_SUBTLE)),
            );
        }
        if self.settings {
            return root.child(self.settings_view(canvas));
        }
        let mut body = row().grow(1.).min_h(0.).pr(ui(6.)).pb(ui(6.));
        if !self.sidebar {
            body = body.pl(ui(6.)).child(
                el().key("sidebar-peek-edge")
                    .pin(Some(0.), Some(0.), None, Some(0.))
                    .w(ui(8.))
                    .on_hover_change(|s: &mut Workspace, inside, tx| {
                        if inside {
                            s.sidebar_peek = true;
                            s.new_menu = false;
                        } else if !tx.is_hovered("sidebar-peek") {
                            s.sidebar_peek = false;
                        }
                    })
                    .hover_delays(Duration::ZERO, HOVER_MENU_GRACE),
            );
        } else {
            body = body.child(self.sidebar_view(false));
        }
        let mut card = border(
            row()
                .grow(1.)
                .min_w(0.)
                .h_full()
                .radius(ui(12.))
                .clip_rounded(ui(12.))
                .fill(canvas),
            crate::colors::FILL_HOVER,
        );
        if self.project_pages.page.is_some() {
            card = card.child(self.project_page());
        } else {
            if !(self.repository && self.repository_expanded) {
                card = card.child(self.chat_grid());
            }
            if self.repository
                && let Some(path) = &self.repository_view
                && let Some(view) = self.repository_views.get(path)
            {
                let mut panel = col().h_full().min_w(0.);
                panel = if self.repository_expanded {
                    panel.grow(1.)
                } else {
                    panel.w(ui(self.repository_width.min(self.max_repository_width())))
                };
                if self
                    .chat_focus
                    .as_ref()
                    .is_some_and(|focus| !focus.graph_open)
                {
                    let motion = super::grid::focus_motion();
                    panel = panel
                        .key("focus-graph")
                        .animated_changes()
                        .transition(
                            rune::Transition::offset(ui(48.), 0.)
                                .combined(rune::Transition::opacity()),
                        )
                        .transition_motion(motion, motion);
                }
                panel = panel.child(view.render().instant_changes());
                if !self.repository_expanded {
                    let start = self.repository_width.min(self.max_repository_width());
                    panel = panel.child(
                        el().key("resize-repository")
                            .pin(Some(0.), Some(0.), None, Some(0.))
                            .w(ui(6.))
                            .cursor(rune::Cursor::ResizeColumn)
                            .on_drag(move |s: &mut Workspace, drag, _| {
                                if drag.phase == Phase::Down {
                                    s.repository_resize = Some(start);
                                }
                                if let Some(width) = s.repository_resize {
                                    s.repository_width = (width - drag.dx / crate::zoom::factor())
                                        .clamp(280., s.max_repository_width());
                                }
                                if matches!(drag.phase, Phase::Up) {
                                    s.repository_resize = None;
                                }
                            }),
                    );
                }
                card = card.child(panel);
            }
        }
        root.child(
            col()
                .w_full()
                .h_full()
                .child(self.titlebar())
                .child(body.child(card).children(self.sidebar_peek_view())),
        )
        .children(self.project_page_overlay())
        .children(self.new_menu_overlay())
        .children(self.quick_open_overlay())
    }

    fn titlebar(&self) -> El {
        let mut tabs = row()
            .key("project-tabs")
            .gap(ui(6.))
            .grow(1.)
            .min_w(0.)
            .scroll_x();
        let mut strip = row().gap(ui(6.)).h_full().items_center();
        for (i, project) in self.projects.iter().enumerate() {
            if self
                .closed_projects
                .contains(project.id.as_deref().unwrap_or(""))
            {
                continue;
            }
            let name = project.name.clone();
            let mut tab = row()
                .key(format!("project-{i}"))
                .role("tab")
                .label(name.clone())
                .h(ui(30.))
                .pl(ui(12.))
                .pr(ui(4.))
                .items_center()
                .gap(ui(7.))
                .radius(ui(7.))
                .cursor(rune::Cursor::Pointer);
            tab = if self.project == i {
                crate::ui::swap_fill(
                    tab,
                    &format!("project-{i}"),
                    Some(rgba(crate::colors::FILL_SELECTED)),
                    rgba(crate::colors::STROKE),
                )
            } else {
                tab.hover(rgba(crate::colors::STROKE))
            };
            tab = tab
                .child(icon(&icons::FOLDER))
                .child(Ink::small().weight(MEDIUM).line_text(name.clone()));
            {
                let (additions, deletions) = project
                    .repositories
                    .iter()
                    .filter(|(_, path)| self.repository_open_in(i, path))
                    .filter_map(|(_, path)| self.repository_stats.get(path))
                    .fold((0, 0), |(a, d), stats| {
                        (a + stats.additions, d + stats.deletions)
                    });
                if additions + deletions > 0 {
                    tab = tab.child(
                        row()
                            .key(format!("project-changes-{i}"))
                            .gap(ui(4.))
                            .child(
                                Ink::new(11.)
                                    .color(rgb(0x4fbd83))
                                    .line_text(format!("+{additions}")),
                            )
                            .child(
                                Ink::new(11.)
                                    .color(rgb(0xdf6464))
                                    .line_text(format!("−{deletions}")),
                            ),
                    );
                }
            }
            if self
                .conversations
                .iter()
                .any(|chat| !chat.closed && chat.project == i && chat.run.is_working())
            {
                tab = tab.child(
                    crate::ui::border_beam(&format!("project-{i}"), ui(7.))
                        .key(format!("project-beam-{i}")),
                );
            }
            tab = tab
                .child(
                    button("")
                        .key(format!("close-project-{i}"))
                        .label(format!("Close {name} workspace tab"))
                        .px(ui(0.))
                        .w(ui(24.))
                        .h(ui(24.))
                        .justify_center()
                        .child(icon_sized(&icons::X, 12.))
                        .on_press_tx(move |s: &mut Workspace, tx| s.close_project_tab(i, tx)),
                )
                .on_press_tx(move |s: &mut Workspace, tx| {
                    s.select_project(i, tx);
                    s.persist_workspace_preferences(None);
                });
            strip = strip.child(tab);
        }
        tabs = tabs.child(strip.child(el().grow(1.).h_full().min_w(ui(16.)).window_drag()));
        titlebar_surface()
            .key("workspace-titlebar")
            .pr(ui(8.))
            .gap(ui(4.))
            .child(
                button("")
                    .key("sidebar-toggle")
                    .label("Toggle sidebar")
                    .child(icon(&icons::PANEL_LEFT))
                    .on_hover_change(|s: &mut Workspace, inside, tx| {
                        if inside && !s.sidebar {
                            s.sidebar_peek = true;
                            s.new_menu = false;
                        } else if !inside && !tx.is_hovered("sidebar-peek") {
                            s.sidebar_peek = false;
                        }
                    })
                    .hover_delays(Duration::ZERO, HOVER_MENU_GRACE)
                    .on_press(|s: &mut Workspace| {
                        s.sidebar = !s.sidebar;
                        s.sidebar_peek = false;
                        s.persist_workspace_preferences(None);
                    }),
            )
            .child(
                button("New")
                    .key("new-button")
                    .child(icon_sized(&icons::PLUS, 12.))
                    .on_hover_change(|s: &mut Workspace, inside, tx| {
                        if inside {
                            s.new_menu = true;
                            s.sidebar_peek = false;
                        } else if s.new_project_name.is_none() && !tx.is_hovered("new-menu") {
                            s.new_menu = false;
                        }
                    })
                    .hover_delays(Duration::ZERO, HOVER_MENU_GRACE)
                    .on_press(|s: &mut Workspace| s.new_menu = true),
            )
            .child(tabs)
            .child(
                button("")
                    .key("repository-toggle")
                    .label("Toggle repository panel")
                    .child(icon(&icons::GIT_BRANCH))
                    .on_press_tx(|s: &mut Workspace, tx| {
                        if s.repository {
                            s.close_graph();
                        } else {
                            s.show_graph(None, tx);
                        }
                    }),
            )
    }

    fn new_menu_overlay(&self) -> Option<El> {
        if !(self.new_menu || self.new_project_name.is_some()) {
            return None;
        }
        let close = |s: &mut Workspace| {
            if s.new_project_task.is_none() {
                s.new_menu = false;
                s.new_project_name = None;
                s.new_project_repository = None;
            }
        };
        let mut menu = menu_surface()
            .key("new-menu")
            .w(ui(if self.new_project_name.is_some() {
                340.
            } else {
                180.
            }))
            .anchored("new-button", rune::Side::Bottom, rune::Align::Start, ui(8.))
            .on_hover_change(|s: &mut Workspace, inside, _| {
                if !inside && s.new_project_name.is_none() {
                    s.new_menu = false;
                }
            });
        // Only the project form holds the pointer; the hover menu must let the
        // sidebar button beside it take hover.
        if self.new_project_name.is_some() {
            menu = menu.modal(true, close);
        }
        if let Some(name) = &self.new_project_name {
            let field = input::field(name, "new-project-name", |s: &mut Workspace| {
                s.new_project_name.as_mut().expect("new project name")
            })
            .single_line()
            .on_submit(|s: &mut Workspace, tx| s.create_project(tx));
            let muted = Ink::small().hex(colors::INK_MUTED);
            let choose_folder = |s: &mut Workspace| {
                if s.new_project_task.is_some() {
                    return;
                }
                crate::platform::prompt_for_paths(
                    crate::platform::PathPrompt {
                        files: false,
                        directories: true,
                        multiple: false,
                        prompt: Some("Choose repository"),
                    },
                    |s, paths, _| {
                        if s.new_project_task.is_some() {
                            return;
                        }
                        let Some(name) = s.new_project_name.as_mut() else {
                            return;
                        };
                        if let Some(path) = paths.and_then(|paths| paths.into_iter().next()) {
                            if name.content().trim().is_empty()
                                && let Some(folder) = path.file_name()
                            {
                                name.set_content(&folder.to_string_lossy());
                            }
                            s.new_project_repository = Some(path);
                        }
                    },
                );
            };
            // The repository is one row: its folder once chosen, else a prompt to choose one.
            let mut repository = row()
                .key("new-project-repository")
                .role("button")
                .label("Choose repository folder")
                .items_center()
                .gap(ui(8.))
                .h(ui(34.))
                .px(ui(10.))
                .radius(ui(8.))
                .border(1., rgba(colors::FILL_HOVER))
                .border_layout()
                .hover(rgba(colors::FILL_HOVER))
                .cursor(rune::Cursor::Pointer)
                .child(icon_sized(&icons::FOLDER, 13.))
                .on_press(choose_folder);
            repository = match &self.new_project_repository {
                Some(path) => repository
                    .child(
                        Ink::small()
                            .line_text(path.to_string_lossy().into_owned())
                            .grow(1.)
                            .min_w(0.),
                    )
                    .child(
                        button("")
                            .key("clear-project-repository")
                            .label("Remove folder")
                            .w(ui(22.))
                            .h(ui(22.))
                            .px(ui(5.))
                            .child(icon_sized(&icons::X, 11.))
                            .on_press(|s: &mut Workspace| {
                                if s.new_project_task.is_none() {
                                    s.new_project_repository = None;
                                }
                            }),
                    ),
                None => repository.child(
                    muted
                        .line_text("Link a repository (optional)")
                        .grow(1.)
                        .min_w(0.),
                ),
            };
            menu = menu
                .padding(ui(16.))
                .gap(ui(12.))
                .child(
                    col()
                        .gap(ui(3.))
                        .child(Ink::body().weight(MEDIUM).text("New project"))
                        .child(
                            muted.text("Linked repositories are available to every chat in it."),
                        ),
                )
                .child(input::frame(name, field))
                .child(repository);
            if !self.status.is_empty() {
                menu = menu.child(muted.text(self.status.clone()));
            }
            menu = menu.child(
                row()
                    .justify_end()
                    .gap(ui(6.))
                    .mt(ui(4.))
                    .child(button("Cancel").key("cancel-new-project").on_press(
                        |s: &mut Workspace| {
                            if s.new_project_task.is_none() {
                                s.new_project_name = None;
                                s.new_project_repository = None;
                            }
                        },
                    ))
                    .child(
                        crate::ui::swap_fill(
                            crate::ui::plain_button_ink(
                                if self.new_project_task.is_some() {
                                    "Creating…"
                                } else {
                                    "Create"
                                },
                                Ink::small().weight(MEDIUM).hex(0x0d0d0dff),
                            )
                            .key("create-new-project")
                            .radius(ui(7.))
                            .px(ui(14.)),
                            "create-new-project",
                            Some(rgba(colors::INK)),
                            rgba(colors::INK_SECONDARY),
                        )
                        .on_press_tx(|s: &mut Workspace, tx| s.create_project(tx)),
                    ),
            );
        } else {
            menu = menu
                .child(
                    button("Chat")
                        .key("new-chat")
                        .label("New chat")
                        .w_full()
                        .on_press_tx(|s: &mut Workspace, tx| {
                            s.new_menu = false;
                            s.new_chat(tx);
                        }),
                )
                .child(
                    button("Project")
                        .key("new-project")
                        .label("New project")
                        .w_full()
                        .on_press(|s: &mut Workspace| s.begin_project_creation()),
                )
                .child(
                    button("Add repository…")
                        .key("new-repository")
                        .label("Add repository to current project")
                        .w_full()
                        .on_press_tx(|s: &mut Workspace, tx| {
                            s.new_menu = false;
                            s.edit_repository(None, tx);
                        }),
                );
        }
        Some(menu)
    }

    /// The closed sidebar's repositories and chats, floating over the chats in
    /// the ⌘K palette's style until the pointer leaves it.
    fn sidebar_peek_view(&self) -> Option<El> {
        if self.sidebar || !self.sidebar_peek {
            return None;
        }
        Some(shadow_lg(border(
            el().key("sidebar-peek")
                .pin(Some(ui(6.)), Some(0.), None, None)
                .w(ui(self.sidebar_width))
                .py(ui(4.))
                .radius(ui(10.))
                .clip_rounded(ui(10.))
                .fill(rgb(colors::RAISED))
                .on_hover_change(|s: &mut Workspace, inside, _| {
                    if !inside {
                        s.sidebar_peek = false;
                    }
                })
                .child(self.sidebar_view(true)),
            colors::FILL_STRONG,
        )))
    }

    /// The sidebar, or with `peek` its compact floating form: content height,
    /// no Settings footer and no resize handle.
    fn sidebar_view(&self, peek: bool) -> El {
        let small = Ink::small();
        let viewport = rune::memo::layout_size("sidebar-scroll").map_or(0., |[_, h]| h);
        let mut content = col().min_h(if peek { 0. } else { viewport });
        // The preview carries only repositories and chats.
        let pages: &[&'static str] = if peek {
            &[]
        } else {
            &["Memory", "Automations"]
        };
        if !peek {
            content = content.child(self.sidebar_search());
        }
        for &name in pages {
            let mut item = button("")
                .key(format!("page-{name}"))
                .label(name)
                .h(ui(32.))
                .gap(ui(10.));
            if self.project_pages.page == Some(name) {
                item = crate::ui::plain_button("")
                    .key(format!("page-{name}"))
                    .label(name)
                    .h(ui(32.))
                    .gap(ui(10.));
                item = crate::ui::swap_fill(
                    item,
                    &format!("page-{name}"),
                    Some(rgba(crate::colors::STROKE)),
                    rgba(crate::colors::FILL_HOVER),
                );
            }
            content = content.child(
                item.child(small.weight(MEDIUM).line_text(name))
                    .on_press_tx(move |s: &mut Workspace, tx| s.open_project_page(name, tx)),
            );
        }
        content = content.children((!peek).then(|| {
            row()
                .key("repositories-header")
                .h(ui(32.))
                .pl(ui(9.))
                .items_center()
                .child(
                    small
                        .weight(MEDIUM)
                        .line_text(if self.repository_edit_task.is_some() {
                            "Updating repositories…"
                        } else {
                            "Repositories"
                        })
                        .grow(1.)
                        .min_w(0.),
                )
                .child(
                    button("")
                        .key("sidebar-add-repository")
                        .label("Add repository to current project")
                        .w(ui(28.))
                        .h(ui(28.))
                        .px(ui(7.))
                        .child(icon(&icons::PLUS))
                        .on_press_tx(|s: &mut Workspace, tx| s.edit_repository(None, tx)),
                )
        }));
        for (i, (name, path)) in self.projects[self.project].repositories.iter().enumerate() {
            if !self.repository_is_open(path) {
                continue;
            }
            let selected_path = path.clone();
            let removed_path = path.clone();
            let key = format!("repo-{i}");
            // A repository row behaves as a chat row: one hover over the whole
            // row, the close button inside it.
            let selected = self.repository && self.repository_view.as_deref() == Some(path);
            let mut title = col().grow(1.).min_w(0.).child(small.text(name.clone()));
            if let Some(stats) = self.repository_stats.get(path) {
                // Keep the counts out of layout so hovering never reflows the name.
                title = title.child(
                    row()
                        .pin(Some(0.), Some(0.), Some(0.), Some(0.))
                        .justify_end()
                        .items_center()
                        .inert()
                        .group_opacity(0., 1.)
                        .child(
                            row()
                                .gap(ui(6.))
                                .px(ui(5.))
                                .py(ui(2.))
                                .radius(ui(4.))
                                .fill(rgb(colors::RAISED))
                                .child(
                                    Ink::new(11.)
                                        .color(rgb(0x4fbd83))
                                        .line_text(format!("+{}", stats.additions)),
                                )
                                .child(
                                    Ink::new(11.)
                                        .color(rgb(0xdf6464))
                                        .line_text(format!("−{}", stats.deletions)),
                                ),
                        ),
                );
            }
            let fade = rune::Curve::tween(0.12, rune::Easing::EASE_OUT);
            let mut entry = row()
                .key(key.clone())
                .role("button")
                .label(format!("{name}: {path}"))
                .items_center()
                .gap(ui(8.))
                .px(ui(9.))
                .min_h(ui(if peek { 28. } else { 32. }))
                .hover_group_pointer()
                .hover_motion(fade, fade)
                .mb(ui(if peek { 1. } else { 3. }))
                .radius(ui(6.))
                .border(
                    1.,
                    if selected {
                        rgba(crate::colors::STROKE)
                    } else {
                        rgba(0)
                    },
                )
                .border_layout()
                .cursor(rune::Cursor::Pointer)
                .child(icon_sized(&icons::GIT_BRANCH, 13.))
                .child(title);
            entry = if selected {
                crate::ui::swap_fill(
                    entry,
                    &key,
                    Some(rgba(crate::colors::FILL_SELECTED)),
                    rgba(crate::colors::FILL_HOVER),
                )
            } else {
                entry.hover(rgba(crate::colors::FILL_HOVER))
            };
            content = content.child(
                entry
                    .child(
                        button("")
                            .key(format!("remove-repository-{i}"))
                            .label(format!(
                                "Close {name}: {path}. Keep project references and files."
                            ))
                            .child(icon_sized(&icons::X, 12.))
                            .on_press(move |s: &mut Workspace| {
                                s.close_repository(removed_path.clone())
                            }),
                    )
                    .on_press_tx(move |s: &mut Workspace, tx| {
                        s.show_graph(Some(selected_path.clone()), tx);
                    }),
            );
        }
        content = content.child(
            el().h(ui(1.))
                .fill(rgba(crate::colors::STROKE))
                .my(ui(if peek { 6. } else { 14. })),
        );
        for (i, chat) in self.conversations.iter().enumerate() {
            if chat.closed || chat.project != self.project {
                continue;
            }
            let selected = i == self.selected;
            let mut item = row()
                .key(format!("sidebar-chat-{i}"))
                .role("button")
                .label(chat.title.clone())
                .items_center()
                .gap(ui(8.))
                .px(ui(9.))
                .min_h(ui(if peek { 30. } else { 36. }))
                .py(ui(if peek { 5. } else { 8. }))
                .mb(ui(if peek { 1. } else { 3. }))
                .radius(ui(6.))
                .border(
                    1.,
                    if selected {
                        rgba(crate::colors::STROKE)
                    } else {
                        rgba(0)
                    },
                )
                .border_layout()
                .cursor(rune::Cursor::Pointer);
            item = if selected {
                crate::ui::swap_fill(
                    item,
                    &format!("sidebar-chat-{i}"),
                    Some(rgba(crate::colors::FILL_SELECTED)),
                    rgba(crate::colors::FILL_HOVER),
                )
            } else {
                item.hover(rgba(crate::colors::FILL_HOVER))
            };
            content = content.child(
                item.child(crate::ui::provider_mark(
                    chat.config.agent_kind.as_str(),
                    16.,
                ))
                .child(
                    col()
                        .grow(1.)
                        .min_w(0.)
                        .gap(ui(1.))
                        .child(Ink::small().line(15.).text(chat.title.clone()))
                        .child({
                            // What the chat runs on, or that it is working now.
                            let mut detail = if chat.run.is_loading {
                                "Working".to_owned()
                            } else if !chat.run.background.is_empty() {
                                format!("{} running in background", chat.run.background.len())
                            } else {
                                inferay_core::provider_config::model_label(
                                    chat.config.agent_kind.as_str(),
                                    &chat.config.model,
                                )
                            };
                            if !chat.queue.is_empty() {
                                detail.push_str(&format!(" · {} queued", chat.queue.len()));
                            }
                            Ink::new(10.)
                                .hex(if chat.run.is_working() {
                                    (crate::colors::ACCENT << 8) | 0xff
                                } else {
                                    crate::colors::INK_MUTED
                                })
                                .line_text(detail)
                        }),
                )
                .child(
                    button("")
                        .key(format!("close-chat-{i}"))
                        .label("Close chat and stop agent")
                        .child(icon_sized(&icons::X, 12.))
                        .on_press(move |s: &mut Workspace| s.close_chat(i)),
                )
                .on_press_tx(move |s: &mut Workspace, tx| {
                    s.project_pages.page = None;
                    // A full-screen graph hides the chats; choosing one returns to them.
                    if s.repository_expanded {
                        s.repository = false;
                    }
                    s.selected = i;
                    s.projects[s.project].selected = i;
                    s.persist_workspace_preferences(None);
                    s.settings = false;
                    if !s.conversations[i].loaded && !s.conversations[i].loading {
                        s.load_transcript(200, tx);
                    }
                }),
            );
        }
        if peek {
            return col()
                .key("sidebar-scroll")
                .w_full()
                .max_h(ui(460.))
                .px(ui(8.))
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .child(content);
        }
        content = content.child(el().grow(1.)).child(
            button("")
                .key("settings")
                .child(icon(&icons::SETTINGS))
                .child(small.line_text("Settings"))
                .on_press(|s: &mut Workspace| s.set_settings(true)),
        );
        if self.update_available {
            content = content.child(button("Update available").key("update-available").on_press(
                |s: &mut Workspace| {
                    s.set_settings(true);
                    s.settings_page("general");
                },
            ));
        }
        let start = self.sidebar_width;
        el().key("sidebar")
            .w(ui(self.sidebar_width))
            .h_full()
            .child(
                col()
                    .key("sidebar-scroll")
                    .w_full()
                    .h_full()
                    .px(ui(8.))
                    .scroll(rune::ScrollSpec {
                        stick_bottom: false,
                    })
                    .child(content),
            )
            .child(
                el().key("sidebar-resize")
                    .pin(None, Some(0.), Some(ui(-2.)), Some(0.))
                    .w(ui(5.))
                    .cursor(rune::Cursor::ResizeColumn)
                    .on_drag(move |s: &mut Workspace, drag, _| {
                        if drag.phase == Phase::Down {
                            s.sidebar_resize = Some(SidebarResize { width: start });
                        }
                        if let Some(resize) = &s.sidebar_resize {
                            s.sidebar_width =
                                (resize.width + drag.dx / crate::zoom::factor()).clamp(188., 340.);
                        }
                        if matches!(drag.phase, Phase::Up) && s.sidebar_resize.take().is_some() {
                            s.persist_workspace_preferences(None);
                        }
                    }),
            )
    }
}
