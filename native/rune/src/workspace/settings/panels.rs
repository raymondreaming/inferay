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
                "mcp" => "MCP servers",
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
                "accounts" => col()
                    .child(self.account_settings(data))
                    .child(self.project_account_settings()),
                "workspace" => self.folder_settings(data),
                "mcp" => self.mcp_settings(data),
                "github" => self.github_settings(data),
                "skills" => self.skills_settings(),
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
        col().child(defaults).child(instructions)
    }

    /// Each provider's default account, then the added ones, with what their
    /// CLI reports and the actions it supports.
    fn account_settings(&self, data: &Value) -> El {
        let state = &self.settings_state;
        let home = std::env::var("HOME").unwrap_or_default();
        let tilde = |folder: &str| match folder.strip_prefix(&home) {
            Some(rest) if !home.is_empty() => format!("~{rest}"),
            _ => folder.to_owned(),
        };
        let mut card = section(
            "Accounts",
            "Each account signs in with its own folder. Chats pick one from the provider menu.",
        );
        for (index, account) in data["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let kind = account["kind"].as_str().unwrap_or("claude").to_owned();
            let id = account["id"].as_str().unwrap_or("").to_owned();
            let signed_in = account["signedIn"] == true;
            let details = [account["email"].as_str(), account["plan"].as_str()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            let status = if account["signingIn"] == true {
                "Finish signing in in your browser…".to_owned()
            } else if let Some(error) = account["error"].as_str() {
                error.to_owned()
            } else if !signed_in {
                "Not signed in".to_owned()
            } else if details.is_empty() {
                "Signed in".to_owned()
            } else {
                details
            };
            let mut name = row()
                .items_center()
                .gap(ui(6.))
                .child(text(Ink::body(), account["name"].as_str().unwrap_or("")).shrink());
            if id.is_empty() {
                name = name.child(text(Ink::new(11.).hex(crate::colors::INK_FAINT), "Default"));
            }
            let mut line = row()
                .items_center()
                .gap(ui(12.))
                .py(ui(11.))
                .border_sides([1., 0., 0., 0.], rgba(crate::colors::STROKE))
                .border_layout()
                .child(crate::ui::provider_mark(&kind, 16.))
                .child(
                    col()
                        .grow(1.)
                        .min_w(0.)
                        .gap(ui(2.))
                        .child(name)
                        .child(text(
                            Ink::new(11.).hex(if signed_in {
                                crate::colors::INK_SECONDARY
                            } else {
                                crate::colors::INK_MUTED
                            }),
                            status,
                        ))
                        .child(text(
                            Ink::new(11.).hex(crate::colors::INK_FAINT),
                            tilde(account["folder"].as_str().unwrap_or("")),
                        ))
                        .child({
                            // Which projects start their chats on this account.
                            let used: Vec<&str> = self
                                .projects
                                .iter()
                                .filter(|project| {
                                    project.id.as_ref().is_some_and(|project| {
                                        self.project_accounts.get(project).map(String::as_str)
                                            == account["id"].as_str().filter(|id| !id.is_empty())
                                    })
                                })
                                .map(|project| project.name.as_str())
                                .collect();
                            if used.is_empty() {
                                col()
                            } else {
                                text(
                                    Ink::new(11.).hex((crate::colors::ACCENT << 8) | 0xff),
                                    format!("Used by {}", used.join(", ")),
                                )
                            }
                        }),
                );
            let action = move |action: &'static str| {
                let body = json!({"action": action, "kind": kind, "id": id});
                move |s: &mut Workspace| {
                    s.save_settings(Method::POST, "/api/agents/accounts".into(), body.clone())
                }
            };
            line = line.child(if signed_in {
                button("Sign out")
                    .key(format!("account-sign-out-{index}"))
                    .on_press(action("logout"))
            } else {
                button("Sign in")
                    .key(format!("account-sign-in-{index}"))
                    .on_press(action("login"))
            });
            if account["id"].as_str().is_some_and(|id| !id.is_empty()) {
                line = line.child(
                    button("Remove")
                        .key(format!("account-remove-{index}"))
                        .on_press(action("remove")),
                );
            }
            if state.busy {
                line = line.opacity(0.6);
            }
            card = card.child(line);
        }
        let kind = state.account_kind;
        let mut providers = row().gap(ui(4.));
        for (value, label) in [("claude", "Claude"), ("codex", "Codex")] {
            providers = providers.child(
                selected(format!("account-kind-{value}"), label, kind == value)
                    .on_press(move |s: &mut Workspace| s.settings_state.account_kind = value),
            );
        }
        let slug = state
            .text("account-name")
            .to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        card.child(setting_row("Add an account").child(providers))
            .child(
                row()
                    .gap(ui(8.))
                    .pb(ui(6.))
                    .child(state.field("account-name").w(ui(180.)))
                    .child(state.field("account-folder").grow(1.))
                    .child(
                        button("Add")
                            .key("add-account")
                            .on_press(|s: &mut Workspace| {
                                let state = &s.settings_state;
                                let body = json!({
                                    "action": "add",
                                    "kind": state.account_kind,
                                    "name": state.text("account-name"),
                                    "folder": state.text("account-folder"),
                                });
                                s.save_settings(Method::POST, "/api/agents/accounts".into(), body);
                            }),
                    ),
            )
            .child(
                text(
                    Ink::new(11.).hex(crate::colors::INK_MUTED),
                    format!(
                        "An empty folder means ~/.{kind}-{}. It is created if missing.",
                        if slug.is_empty() { "name" } else { &slug }
                    ),
                )
                .pb(ui(6.)),
            )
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

    fn mcp_settings(&self, data: &Value) -> El {
        let mut panel = col();
        for (provider, label) in [("claude", "Claude"), ("codex", "Codex")] {
            let connections = &data[provider];
            let count = connections["servers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["status"] == "Connected")
                .count();
            let mut group = section(
                label,
                if connections["checking"] == true {
                    "Checking…".to_owned()
                } else {
                    format!("{count} connected")
                },
            );
            if let Some(error) = connections["error"].as_str() {
                group = group.child(text(Ink::body().color(rgb(0xff8888)), error));
            }
            for (index, server) in connections["servers"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let name = server["name"].as_str().unwrap_or("").to_owned();
                let disabled = server["status"] == "Disabled";
                let status = format!(
                    "{}{}",
                    server["status"].as_str().unwrap_or("Unknown"),
                    server["toolCount"]
                        .as_u64()
                        .map(|n| format!(" · {n} tools"))
                        .unwrap_or_default()
                );
                let mut line = setting_row(name.clone())
                    .child(text(Ink::new(11.).hex(crate::colors::INK_MUTED), status).shrink());
                if server["canToggle"] == true {
                    let connect_name = name.clone();
                    line = line.child(
                        button(if disabled { "Enable" } else { "Connect" })
                            .key(format!("connect-mcp-{provider}-{index}"))
                            .on_press(move |s: &mut Workspace| {
                                s.save_settings(
                                    Method::POST,
                                    "/api/agents/mcp-action".into(),
                                    json!({"provider":provider,"name":connect_name,"action":"connect"}),
                                );
                            }),
                    );
                    if !disabled {
                        line = line.child(
                            button("Disable")
                                .key(format!("disable-mcp-{provider}-{index}"))
                                .on_press(move |s: &mut Workspace| {
                                    s.save_settings(
                                        Method::POST,
                                        "/api/agents/mcp-action".into(),
                                        json!({"provider":provider,"name":name,"action":"disable"}),
                                    );
                                }),
                        );
                    }
                }
                group = group.child(line);
            }
            panel = panel.child(group);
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

    /// Which account each project's new chats start on.
    fn project_account_settings(&self) -> El {
        let mut card = section(
            "Accounts by project",
            "New chats in a project start on the account chosen for it. Any chat can still switch from the provider menu in its message box.",
        );
        let label = |id: Option<&String>| {
            id.and_then(|id| self.accounts.iter().find(|account| &account.id == id))
                .map_or_else(
                    || "Default".to_owned(),
                    |account| {
                        let provider = match account.kind.as_str() {
                            "codex" => "Codex",
                            _ => "Claude",
                        };
                        format!("{provider} · {}", account.name)
                    },
                )
        };
        for project in &self.projects {
            let Some(id) = project.id.clone() else {
                continue;
            };
            let current = self.project_accounts.get(&id);
            let toggle = id.clone();
            let mut anchor = el().child(
                button(&label(current))
                    .key(format!("project-account-{id}"))
                    .child(icon(&icons::CHEVRON_DOWN))
                    .on_press(move |s: &mut Workspace| {
                        let menu = &mut s.settings_state.project_menu;
                        *menu = (menu.as_deref() != Some(&toggle)).then(|| toggle.clone());
                    }),
            );
            if self.settings_state.project_menu.as_deref() == Some(id.as_str()) {
                let mut menu = crate::ui::menu_surface()
                    .key(format!("project-account-menu-{id}"))
                    .pin(None, Some(ui(30.)), Some(0.), None)
                    .w(ui(240.))
                    .modal(true, |s: &mut Workspace| {
                        s.settings_state.project_menu = None
                    });
                let choices =
                    std::iter::once(None).chain(self.accounts.iter().map(|a| Some(&a.id)));
                for choice in choices {
                    let (project, account) = (id.clone(), choice.cloned());
                    menu = menu.child(
                        selected(
                            format!(
                                "project-account-{id}-{}",
                                choice.map_or("default", String::as_str)
                            ),
                            &label(choice),
                            choice == current,
                        )
                        .w_full()
                        .on_press(move |s: &mut Workspace| {
                            s.set_project_account(project.clone(), account.clone())
                        }),
                    );
                }
                anchor = anchor.child(menu);
            }
            card = card.child(setting_row(project.name.clone()).child(anchor));
        }
        card
    }

    /// Chooses the account `project`'s new chats start on; `None` returns it
    /// to the defaults.
    pub(crate) fn set_project_account(&mut self, project: String, account: Option<String>) {
        self.settings_state.project_menu = None;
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
