use super::*;

impl Workspace {
    pub(super) fn settings_panel(&self) -> El {
        let state = &self.settings_state;
        let mut panel = col();
        let parts = super::parts(state.page);
        for part in parts {
            let title = match *part {
                "about" => "About",
                "appearance" => "Appearance",
                "github" => "GitHub",
                _ => "",
            };
            // Pages that combine parts label each one, unless its cards are titled.
            if parts.len() > 1 && !title.is_empty() {
                panel = panel.child(
                    Ink::new(12.)
                        .weight(SEMIBOLD)
                        .hex(crate::colors::INK_MUTED)
                        .text(title)
                        .mb(ui(10.))
                        .mt(ui(if part == &parts[0] { 0. } else { 12. })),
                );
            }
            let Some(data) = state.data.get(part) else {
                if state.loading {
                    panel = panel.child(
                        crate::ui::border(
                            col()
                                .mb(ui(20.))
                                .padding(ui(18.))
                                .radius(ui(12.))
                                .fill(rgba(crate::colors::FILL_SUBTLE)),
                            crate::colors::STROKE,
                        )
                        .child(Ink::body().hex(crate::colors::INK_MUTED).text("Loading…")),
                    );
                }
                continue;
            };
            panel = panel.child(match *part {
                "about" => self.about_settings(data),
                "appearance" => self.appearance_settings(),
                "agents" => self.agent_settings(data),
                "accounts" => self.account_settings(data),
                "workspace" => self.folder_settings(data),
                "github" => self.github_settings(data),
                "skills" => self.skills_settings(),
                "share" => self.share_settings(data),
                "database" => self.database_settings(),
                _ => col(),
            });
        }
        panel
    }

    fn about_settings(&self, data: &Value) -> El {
        let info = &data["info"];
        let status = &data["status"];
        let updating = status["status"] == "updating";
        let mut panel = section(
            "Inferay",
            format!(
                "Version {} · {}",
                info["version"].as_str().unwrap_or("dev"),
                info["channel"].as_str().unwrap_or("stable")
            ),
        )
        .child(setting_row(if updating {
            "Installing update… Inferay will restart.".to_owned()
        } else if info["update"]["available"] == true {
            format!(
                "Version {} is available",
                info["update"]["latestVersion"].as_str().unwrap_or("")
            )
        } else {
            "No newer version available.".to_owned()
        }));
        for error in [info["update"]["error"].as_str(), status["error"].as_str()]
            .into_iter()
            .flatten()
        {
            panel = panel.child(text(Ink::body(), error));
        }
        if std::env::var_os("INFERAY_EXTERNAL_BACKEND_ADDR").is_none()
            && info["production"] == true
            && info["update"]["available"] == true
            && !updating
        {
            panel = panel.child(button("Update and restart").key("install-update").on_press(
                |s: &mut Workspace| {
                    s.save_settings(Method::POST, "/api/native/update".into(), json!({}))
                },
            ));
        }
        panel
    }

    fn agent_settings(&self, data: &Value) -> El {
        let state = &self.settings_state;
        let view = serde_json::to_value(inferay_core::provider_config::settings_view(&json!({
            "settings": data["catalog"]["defaults"],
            "statuses": data["accounts"]["providers"],
            "loading": state.loading
        })))
        .unwrap_or(Value::Null);
        let mut providers = row().gap(ui(4.));
        for provider in view["providers"].as_array().into_iter().flatten() {
            let kind = provider["kind"].as_str().unwrap_or("codex").to_owned();
            let model = provider["model"].clone();
            let disabled = provider["disabled"] == true;
            let mut choice = selected(
                kind.clone(),
                provider["label"].as_str().unwrap_or(""),
                provider["selected"] == true,
            );
            if disabled || state.busy {
                choice = choice.opacity(0.4);
            }
            providers = providers.child(choice.on_press(move |s: &mut Workspace| {
                if disabled {
                    return;
                }
                let mut config = s.settings_state.data["agents"]["catalog"]["defaults"].clone();
                config["agentKind"] = kind.clone().into();
                config["model"] = model.clone();
                s.save_settings(Method::POST, "/api/native/provider-config".into(), config);
            }));
        }
        let mut defaults = section(
            "New chats",
            "The provider, model, and reasoning level used by default.",
        )
        .child(setting_row("Provider").child(providers))
        .child(col().py(ui(6.)).child(text(
            Ink::new(11.).hex(crate::colors::INK_MUTED),
            view["statusLabel"].as_str().unwrap_or(""),
        )));
        for field in view["fields"].as_array().into_iter().flatten() {
            let key = match field["key"].as_str() {
                Some("model") => "model",
                _ => "reasoningLevel",
            };
            let options = field["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| {
                    (
                        v["id"].as_str().unwrap_or("").to_owned(),
                        v["label"].as_str().unwrap_or("").to_owned(),
                    )
                })
                .collect();
            defaults =
                defaults.child(setting_row(field["label"].as_str().unwrap_or("")).child(
                    self.settings_choice(key, field["value"].as_str().unwrap_or(""), options),
                ));
        }
        let config = &self.default_config;
        let mut accounts = self
            .accounts
            .iter()
            .filter(|account| account.kind == config.agent_kind)
            .map(|account| (account.id.clone(), account.name.clone()))
            .peekable();
        if accounts.peek().is_some() {
            let options = std::iter::once((String::new(), "Default".to_owned()))
                .chain(accounts)
                .collect();
            defaults = defaults.child(setting_row("Account").child(self.settings_choice(
                "account",
                &config.account,
                options,
            )));
        }
        let instructions = section(
            "Global agent instructions",
            "Your default AGENTS.md. Every new chat inherits these instructions.",
        )
        .child(state.field("instructions"))
        .child(
            row().justify_end().mt(ui(8.)).child(
                button(if state.busy { "Saving…" } else { "Save" }).key("save-instructions").on_press(
                    |s: &mut Workspace| {
                        let instructions = s.settings_state.text("instructions");
                        s.save_settings(
                            Method::PUT,
                            "/api/agent-context".into(),
                            json!({"scope":"global","paneId":"global-settings","instructions":instructions,"mode":"inherit"}),
                        );
                    },
                ),
            ),
        );
        col()
            .child(defaults)
            .child(
                button("Accounts and MCP connections  ›")
                    .key("open-connections")
                    .mb(ui(16.))
                    .on_press(|s: &mut Workspace| s.settings_page("connections")),
            )
            .child(instructions)
    }

    fn account_settings(&self, data: &Value) -> El {
        let state = &self.settings_state;
        let mut panel = col().gap(ui(18.)).mb(ui(16.));
        for (group, title) in [("claude", "Claude"), ("codex", "Codex")] {
            let mut card = crate::ui::border(
                col()
                    .radius(ui(14.))
                    .px(ui(16.))
                    .pb(ui(6.))
                    .fill(rgba(crate::colors::FILL_SUBTLE)),
                crate::colors::STROKE,
            )
            .child(
                row()
                    .items_center()
                    .gap(ui(8.))
                    .py(ui(12.))
                    .child(crate::ui::provider_mark(group, 24.))
                    .child(text(Ink::new(16.).weight(SEMIBOLD), title).grow(1.))
                    .child(
                        button("+ Add account")
                            .key(format!("connect-{group}-account"))
                            .on_press(move |s: &mut Workspace| {
                                s.save_settings(
                                    Method::POST,
                                    "/api/agents/accounts".into(),
                                    json!({"action":"connect","kind":group}),
                                )
                            }),
                    ),
            );
            for (index, account) in data["accounts"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, a)| a["kind"] == group)
            {
                let id = account["id"].as_str().unwrap_or("");
                let scope = (group.to_owned(), id.to_owned());
                let open = state.connection.as_ref() == Some(&scope);
                let signed = account["signedIn"] == true;
                let label = account["email"]
                    .as_str()
                    .or(account["name"].as_str())
                    .unwrap_or(title);
                let default = id.is_empty();
                let mut projects = Vec::new();
                let mut picker = row().flex_wrap().gap(ui(6.));
                for project in &self.projects {
                    let Some(pid) = project
                        .id
                        .as_ref()
                        .filter(|p| !self.closed_projects.contains(*p))
                    else {
                        continue;
                    };
                    let assigned = self
                        .project_accounts
                        .get(pid)
                        .filter(|id| self.accounts.iter().any(|account| account.id == **id));
                    let on = if default {
                        assigned.is_none() && group == self.default_config.agent_kind.as_str()
                    } else {
                        assigned.is_some_and(|v| v == id)
                    };
                    if on {
                        projects.push(project.name.as_str());
                    }
                    if open
                        && state.assigning
                        && (!default || group == self.default_config.agent_kind.as_str())
                    {
                        let target = (!on && !default).then(|| id.to_owned());
                        let project_id = pid.clone();
                        picker = picker.child(
                            choice(
                                format!("account-{id}-project-{pid}"),
                                &format!("{}{}", if on { "✓  " } else { "+  " }, project.name),
                                on.then_some((crate::colors::ACCENT << 8) | 0x38),
                            )
                            .on_press(move |s: &mut Workspace| {
                                s.set_project_account(project_id.clone(), target.clone())
                            }),
                        );
                    }
                }
                let summary = if open {
                    let path = account["folder"].as_str().unwrap_or("");
                    match std::env::var("HOME")
                        .ok()
                        .and_then(|home| path.strip_prefix(&home))
                    {
                        Some(rest) => format!("~{rest}"),
                        None => path.to_owned(),
                    }
                } else if projects.is_empty() {
                    "No assigned projects".into()
                } else {
                    projects.join("  ·  ")
                };
                let mut heading = row()
                    .items_center()
                    .gap(ui(8.))
                    .child(text(Ink::new(13.).weight(SEMIBOLD), label).shrink());
                if default {
                    heading = heading.child(
                        text(Ink::new(10.).hex(crate::colors::INK_SECONDARY), "Default")
                            .px(ui(6.))
                            .py(ui(2.))
                            .radius(ui(5.))
                            .fill(rgba(crate::colors::FILL_SELECTED)),
                    );
                }
                let status = if account["signingIn"] == true {
                    "Signing in…"
                } else if !signed {
                    "Signed out"
                } else {
                    account["plan"].as_str().unwrap_or("Signed in")
                };
                let key = format!("profile-{group}-{id}");
                let header = crate::ui::swap_fill(
                    plain_button("")
                        .key(key.clone())
                        .label(format!("{title} · {label}"))
                        .h(ui(62.))
                        .w_full()
                        .radius(ui(9.))
                        .px(ui(10.))
                        .py(ui(12.))
                        .gap(ui(10.)),
                    &key,
                    open.then(|| rgba((crate::colors::ACCENT << 8) | 0x18)),
                    rgba(crate::colors::FILL_HOVER),
                )
                .child(el().w(ui(7.)).h(ui(7.)).radius(ui(4.)).fill(rgb(if signed {
                    0x56c995
                } else {
                    0xe5a755
                })))
                .child(
                    col().grow(1.).min_w(0.).gap(ui(4.)).child(heading).child(
                        Ink::new(11.)
                            .hex(crate::colors::INK_MUTED)
                            .line_text(summary),
                    ),
                )
                .child(text(Ink::new(11.).hex(crate::colors::INK_SECONDARY), status).shrink())
                .child(icon(if open {
                    &icons::CHEVRON_DOWN
                } else {
                    &icons::CHEVRON_RIGHT
                }))
                .on_press(move |s: &mut Workspace| {
                    s.select_connection((!open).then(|| scope.clone()))
                });
                card = card.child(
                    col()
                        .border_sides([1., 0., 0., 0.], rgba(crate::colors::STROKE))
                        .border_layout()
                        .py(ui(5.))
                        .child(header),
                );
                if !open {
                    continue;
                }
                let mut body = col().px(ui(12.)).pb(ui(12.)).gap(ui(10.));
                if !default || group == self.default_config.agent_kind.as_str() {
                    body = body.child(
                        row()
                            .items_center()
                            .gap(ui(8.))
                            .child(icon(&icons::FOLDER))
                            .child(text(Ink::new(13.).weight(SEMIBOLD), "Projects"))
                            .child(
                                Ink::small()
                                    .hex(crate::colors::INK_SECONDARY)
                                    .line_text(if projects.is_empty() {
                                        "None".into()
                                    } else {
                                        projects.join("  ·  ")
                                    })
                                    .grow(1.)
                                    .min_w(0.),
                            )
                            .child(
                                button(if state.assigning { "Done" } else { "Manage" })
                                    .key("manage-projects")
                                    .on_press(|s: &mut Workspace| {
                                        s.settings_state.assigning = !s.settings_state.assigning
                                    }),
                            ),
                    );
                    if state.assigning {
                        body = body.child(picker);
                    }
                }
                if signed {
                    body = body.child(self.mcp_settings(group, id));
                }
                if let Some(error) = account["error"].as_str() {
                    body = body.child(text(Ink::small().color(rgb(0xff8888)), error));
                }
                let id = id.to_owned();
                let action = move |action: &'static str| {
                    let body = json!({"action":action,"kind":group,"id":id});
                    move |s: &mut Workspace| {
                        s.select_connection(None);
                        s.save_settings(Method::POST, "/api/agents/accounts".into(), body.clone())
                    }
                };
                let mut footer = row()
                    .gap(ui(8.))
                    .items_center()
                    .pt(ui(10.))
                    .border_sides([1., 0., 0., 0.], rgba(crate::colors::STROKE))
                    .border_layout()
                    .child(el().grow(1.))
                    .child(if signed {
                        button("Sign out")
                            .key(format!("account-sign-out-{index}"))
                            .on_press(action("logout"))
                    } else {
                        button("Sign in")
                            .key(format!("account-sign-in-{index}"))
                            .on_press(action("login"))
                    });
                if !default {
                    footer = footer.child(
                        button("Remove")
                            .key(format!("account-remove-{index}"))
                            .on_press(action("remove")),
                    );
                }
                card = card.child(body.child(footer));
            }
            panel = panel.child(card);
        }
        panel
    }

    fn folder_settings(&self, data: &Value) -> El {
        let state = &self.settings_state;
        let mut panel = section(
            "Search folders",
            "Directories to scan when searching for projects. Use ~/path for home-relative paths.",
        )
        .child(
            row().justify_end().child(
                button("Browse")
                    .key("browse-folder")
                    .child(icon(&icons::FOLDER))
                    .on_press_tx(|s: &mut Workspace, tx| s.pick_settings_folder(None, tx)),
            ),
        );
        for (index, path) in data["folders"].as_array().into_iter().flatten().enumerate() {
            panel = panel.child(
                setting_row(path.as_str().unwrap_or("")).child(
                    button("Remove")
                        .key(format!("remove-folder-{index}"))
                        .on_press(move |s: &mut Workspace| {
                            let mut folders = s.settings_state.data["workspace"]["folders"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                            if index < folders.len() {
                                folders.remove(index);
                            }
                            s.save_settings(
                                Method::PUT,
                                "/api/config/search-folders".into(),
                                json!({"folders": folders}),
                            );
                        }),
                ),
            );
        }
        panel.child(
            setting_row("Add a folder")
                .child(state.field("folder").grow(1.))
                .child(
                    button("Add")
                        .key("add-folder")
                        .on_press(|s: &mut Workspace| {
                            let path = s.settings_state.text("folder").trim().to_owned();
                            if path.is_empty() {
                                return;
                            }
                            let mut folders = s
                                .settings_state
                                .data
                                .get("workspace")
                                .and_then(|d| d["folders"].as_array())
                                .cloned()
                                .unwrap_or_default();
                            if !folders.iter().any(|f| f == &path) {
                                folders.push(path.into());
                            }
                            s.save_settings(
                                Method::PUT,
                                "/api/config/search-folders".into(),
                                json!({"folders": folders}),
                            );
                        }),
                ),
        )
    }

    fn mcp_settings(&self, provider: &str, id: &str) -> El {
        let state = &self.settings_state;
        let info = &state.inventory;
        let servers = info["servers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let checking = info["checking"] == true;
        let mut header = row()
            .gap(ui(8.))
            .items_center()
            .child(icon(&icons::WRENCH))
            .child(text(Ink::new(13.).weight(SEMIBOLD), "MCP connections").grow(1.));
        if !checking {
            header = header.child(
                button("Refresh")
                    .key("refresh-mcp")
                    .on_press(|s: &mut Workspace| s.check_connections(true)),
            );
            if info["error"].is_null() {
                header = header.child(
                    button(if state.adding_server {
                        "Cancel"
                    } else {
                        "+ Add connection"
                    })
                    .key("add-mcp")
                    .fill(rgba((crate::colors::ACCENT << 8) | 0x2e))
                    .on_press(|s: &mut Workspace| {
                        s.settings_state.adding_server = !s.settings_state.adding_server
                    }),
                );
            }
        }
        let mut panel = col().gap(ui(8.)).child(header);
        if checking {
            return panel.child(text(
                Ink::small().hex(crate::colors::INK_MUTED),
                "Checking connections…",
            ));
        }
        if let Some(error) = info["error"].as_str() {
            return panel.child(text(Ink::small().color(rgb(0xff8888)), error));
        }
        if state.adding_server {
            let body = json!({"provider":provider,"account":id,"name":state.text("server-name"),"url":state.text("server-url"),"action":"add"});
            panel = panel.child(
                col()
                    .gap(ui(8.))
                    .padding(ui(12.))
                    .radius(ui(10.))
                    .fill(rgba(crate::colors::FILL_HOVER))
                    .child(
                        row()
                            .gap(ui(8.))
                            .child(state.field("server-name").w(ui(135.)))
                            .child(state.field("server-url").grow(1.)),
                    )
                    .child(
                        row()
                            .items_center()
                            .gap(ui(8.))
                            .child(
                                if servers.iter().any(|server| {
                                    server["name"]
                                        .as_str()
                                        .is_some_and(|name| name.eq_ignore_ascii_case("linear"))
                                }) {
                                    el()
                                } else {
                                    button("Use Linear").key("linear-preset").on_press(
                                        |s: &mut Workspace| {
                                            s.settings_state.set_text("server-name", "linear");
                                            s.settings_state.set_text(
                                                "server-url",
                                                "https://mcp.linear.app/mcp",
                                            );
                                        },
                                    )
                                },
                            )
                            .child(el().grow(1.))
                            .child(button("Add via Terminal").key("confirm-mcp").on_press(
                                move |s: &mut Workspace| {
                                    s.save_settings(
                                        Method::POST,
                                        "/api/agents/mcp-action".into(),
                                        body.clone(),
                                    )
                                },
                            )),
                    ),
            );
        } else if servers.is_empty() {
            panel = panel.child(text(
                Ink::small().hex(crate::colors::INK_MUTED),
                "No tools connected yet.",
            ));
        }
        for (index, server) in servers.iter().enumerate() {
            let name = server["name"].as_str().unwrap_or("");
            let status = server["status"].as_str().unwrap_or("Unavailable");
            let color = match status {
                "Connected" => 0x56c995,
                "Disabled" => 0x999999,
                _ => 0xe5a755,
            };
            let letter = name
                .trim_start_matches("claude.ai ")
                .chars()
                .next()
                .unwrap_or('?')
                .to_uppercase()
                .to_string();
            let mut line = row()
                .items_center()
                .gap(ui(9.))
                .py(ui(5.))
                .child(
                    row()
                        .items_center()
                        .justify_center()
                        .w(ui(28.))
                        .h(ui(28.))
                        .radius(ui(8.))
                        .fill(rgba(crate::colors::FILL_SELECTED))
                        .child(text(Ink::new(13.).weight(SEMIBOLD), letter)),
                )
                .child(text(Ink::body(), name).grow(1.).min_w(0.))
                .child(
                    row()
                        .items_center()
                        .gap(ui(5.))
                        .px(ui(7.))
                        .py(ui(3.))
                        .radius(ui(10.))
                        .fill(rgba((color << 8) | 0x16))
                        .child(el().w(ui(5.)).h(ui(5.)).radius(ui(3.)).fill(rgb(color)))
                        .child(text(Ink::new(11.).color(rgb(color)), status)),
                );
            if let Some(n) = server["toolCount"].as_u64() {
                line = line.child(text(
                    Ink::new(11.).hex(crate::colors::INK_MUTED),
                    format!("{n} tools"),
                ));
            }
            if server["canToggle"] == true {
                let action = |op: &str| {
                    let body = json!({"provider":provider,"account":id,"name":name,"action":op});
                    move |s: &mut Workspace| {
                        s.save_settings(Method::POST, "/api/agents/mcp-action".into(), body.clone())
                    }
                };
                if !matches!(status, "Connected" | "Disabled") {
                    line = line.child(
                        button(if status == "Needs sign-in" {
                            "Sign in"
                        } else {
                            "Reconnect"
                        })
                        .key(format!("reconnect-mcp-{index}"))
                        .on_press(action("reconnect")),
                    );
                }
                let enabled = status != "Disabled";
                let op = if enabled { "disable" } else { "connect" };
                line = line.child(
                    plain_button("")
                        .key(format!("{op}-mcp-{index}"))
                        .label(format!(
                            "{} {name}",
                            if enabled { "Disable" } else { "Enable" }
                        ))
                        .w(ui(32.))
                        .h(ui(19.))
                        .pl(ui(if enabled { 16. } else { 3. }))
                        .pr(ui(3.))
                        .radius(ui(10.))
                        .fill(if enabled {
                            rgb(crate::colors::ACCENT)
                        } else {
                            rgba(crate::colors::FILL_STRONG)
                        })
                        .child(
                            el().w(ui(13.))
                                .h(ui(13.))
                                .radius(ui(7.))
                                .fill(rgb(0xffffff)),
                        )
                        .on_press(action(op)),
                );
            }
            panel = panel.child(line);
        }
        panel
    }

    fn github_settings(&self, data: &Value) -> El {
        let state = &self.settings_state;
        let needle = state.text("repo-search").to_lowercase();
        let mut accounts = section(
            "Accounts",
            "Your GitHub identity, detected from the GitHub CLI.",
        );
        for account in data["accounts"].as_array().into_iter().flatten() {
            let mut line = setting_row(account["login"].as_str().unwrap_or("")).child(
                text(
                    Ink::body().hex(crate::colors::INK_MUTED),
                    account["host"].as_str().unwrap_or("github.com"),
                )
                .shrink(),
            );
            if account["active"] == true {
                line = line.child(text(Ink::body().color(rgb(0x55d68b)), "Active").shrink());
            }
            accounts = accounts.child(line);
        }
        accounts = accounts.child(
            col()
                .mt(ui(8.))
                .child(button("Connect GitHub").key("connect-github").on_press(
                    |s: &mut Workspace| {
                        s.save_settings(
                            Method::POST,
                            "/api/forge/connect".into(),
                            json!({"provider":"github"}),
                        );
                    },
                )),
        );
        let mut repos = section(
            "Repositories",
            "Find repositories from your connected account and clone them locally.",
        )
        .child(state.field("repo-search"));
        if let Some(error) = data["repoError"].as_str() {
            repos = repos.child(text(Ink::body().color(rgb(0xff8888)), error));
        }
        for (index, repo) in data["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|repo| {
                repo["full_name"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&needle)
            })
            .enumerate()
        {
            let url = repo["html_url"].as_str().unwrap_or("").to_owned();
            let clone_url = url.clone();
            repos =
                repos.child(
                    col()
                        .py(ui(12.))
                        .border_sides([0., 0., 1., 0.], rgba(crate::colors::STROKE))
                        .border_layout()
                        .child(
                            row()
                                .items_center()
                                .child(col().grow(1.).min_w(0.).child(text(
                                    Ink::body(),
                                    repo["full_name"].as_str().unwrap_or(""),
                                )))
                                .child(
                                    button("Open")
                                        .key(format!("open-github-{index}"))
                                        .on_press_tx(move |_: &mut Workspace, tx| {
                                            let _ = tx.open_url(&url);
                                        }),
                                )
                                .child(
                                    button("Clone")
                                        .key(format!("clone-github-{index}"))
                                        .on_press_tx(move |s: &mut Workspace, tx| {
                                            s.pick_settings_folder(Some(clone_url.clone()), tx)
                                        }),
                                ),
                        )
                        .child(text(
                            Ink::new(11.).hex(crate::colors::INK_MUTED),
                            repo["description"].as_str().unwrap_or(""),
                        )),
                );
        }
        col().child(accounts).child(repos)
    }

    pub(super) fn settings_choice(
        &self,
        key: &'static str,
        current: &str,
        choices: Vec<(String, String)>,
    ) -> El {
        let label = choices
            .iter()
            .find(|c| c.0 == current)
            .map(|c| c.1.as_str())
            .unwrap_or(current)
            .to_owned();
        let mut trigger = button(&label)
            .key(key)
            .child(icon(&icons::CHEVRON_DOWN))
            .on_press(move |s: &mut Workspace| {
                s.settings_state.menu = if s.settings_state.menu == Some(key) {
                    None
                } else {
                    Some(key)
                };
            });
        if self.settings_state.busy {
            trigger = trigger.opacity(0.4);
        }
        let mut anchor = el().child(trigger);
        if self.settings_state.menu == Some(key) {
            let mut menu = crate::ui::menu_surface()
                .key(format!("settings-menu-{key}"))
                .pin(None, Some(ui(30.)), Some(0.), None)
                .w(ui(240.))
                .modal(true, |s: &mut Workspace| s.settings_state.menu = None);
            for (value, label) in choices {
                let on = value == current;
                menu = menu.child(
                    selected(format!("{key}-{value}"), &label, on)
                        .w_full()
                        .on_press(move |s: &mut Workspace| s.select_setting(key, value.clone())),
                );
            }
            anchor = anchor.child(menu);
        }
        anchor
    }

    fn select_setting(&mut self, key: &str, value: String) {
        self.settings_state.menu = None;
        if matches!(key, "model" | "reasoningLevel" | "account") {
            let mut config = self.settings_state.data["agents"]["catalog"]["defaults"].clone();
            config[key] = value.into();
            self.save_settings(Method::POST, "/api/native/provider-config".into(), config);
        } else if key == "font" || key == "theme" {
            let storage_key = if key == "font" {
                "inferay-app-font"
            } else {
                "inferay-syntax-highlight-theme"
            };
            self.save_settings(
                Method::POST,
                "/api/client-storage".into(),
                json!({"entries": {storage_key: value}}),
            );
        }
    }

    fn pick_settings_folder(&mut self, clone: Option<String>, tx: &mut rune::Tx) {
        if self.settings_state.busy {
            return;
        }
        self.settings_state.busy = true;
        let _ = tx;
        let prompt = crate::platform::PathPrompt {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose a folder"),
        };
        crate::platform::prompt_for_paths(prompt, move |s: &mut Workspace, paths, _| {
            s.settings_state.busy = false;
            if let Some(path) = paths.and_then(|paths| paths.into_iter().next()) {
                let folder = path.to_string_lossy().into_owned();
                if let Some(url) = clone {
                    s.save_settings(
                        Method::POST,
                        "/api/forge/clone".into(),
                        json!({"gitUrl": url, "cloneDirectory": folder}),
                    );
                } else {
                    let mut folders = s
                        .settings_state
                        .data
                        .get("workspace")
                        .and_then(|d| d["folders"].as_array())
                        .cloned()
                        .unwrap_or_default();
                    if !folders.iter().any(|v| v == folder.as_str()) {
                        folders.push(folder.into());
                    }
                    s.save_settings(
                        Method::PUT,
                        "/api/config/search-folders".into(),
                        json!({"folders": folders}),
                    );
                }
            }
        });
    }

    /// Chooses the account `project`'s new chats start on; `None` returns it
    /// to the defaults.
    pub(crate) fn set_project_account(&mut self, project: String, account: Option<String>) {
        if self.settings_state.busy {
            return;
        }
        match account {
            Some(account) => self.project_accounts.insert(project, account),
            None => self.project_accounts.remove(&project),
        };
        let saved = serde_json::to_string(&self.project_accounts).unwrap_or_default();
        self.save_settings(
            Method::POST,
            "/api/client-storage".into(),
            json!({"entries": {"inferay-project-accounts": saved}}),
        );
    }
}
