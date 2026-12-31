use super::*;

impl Workspace {
    pub(super) fn share_settings(&self, data: &Value) -> El {
        let state = &self.settings_state;
        let mut every = Vec::new();
        let mut page = col();
        for (kind, title, description) in [
            (
                "skill",
                "Skills",
                "Your custom skills. Built-in skills are already on every copy of Inferay.",
            ),
            (
                "automation",
                "Automations",
                "Custom skills an automation uses are added to the file automatically.",
            ),
        ] {
            let mut card = section(title, description);
            let items = data[format!("{kind}s")].as_array();
            if items.is_none_or(Vec::is_empty) {
                card = card.child(setting_row(format!("No {} yet.", title.to_lowercase())));
            }
            for item in items.into_iter().flatten() {
                let key = format!("{kind}:{}", item["id"].as_str().unwrap_or(""));
                let name = item["name"].as_str().unwrap_or("");
                let on = state.share.contains(&key);
                let portable = item["portable"] != false;
                let detail = if !portable {
                    "Uses project tools or files, so it can't be shared yet".to_owned()
                } else if kind == "skill" {
                    format!("/{}", item["command"].as_str().unwrap_or(""))
                } else {
                    item["projectName"].as_str().unwrap_or("").to_owned()
                };
                let mut tick = crate::ui::border(
                    col()
                        .w(ui(16.))
                        .h(ui(16.))
                        .radius(ui(4.))
                        .items_center()
                        .justify_center(),
                    crate::colors::FILL_STRONG,
                );
                if on {
                    tick = tick.child(crate::ui::icon_sized(&icons::CHECK, 12.));
                }
                let mut choice = pressable(
                    row().items_center(),
                    key.clone(),
                    name,
                    on.then_some(crate::colors::FILL_SELECTED),
                )
                .w_full()
                .py(ui(8.))
                .mt(ui(4.))
                .gap(ui(10.))
                .child(tick)
                .child(
                    col()
                        .grow(1.)
                        .min_w(0.)
                        .gap(ui(2.))
                        .child(text(Ink::small(), name))
                        .child(text(Ink::new(11.).hex(crate::colors::INK_MUTED), detail)),
                );
                if portable {
                    every.push(key.clone());
                    choice = choice.on_press(move |s: &mut Workspace| {
                        let chosen = &mut s.settings_state.share;
                        if !chosen.remove(&key) {
                            chosen.insert(key.clone());
                        }
                    });
                } else {
                    choice = choice.opacity(0.4);
                }
                card = card.child(choice);
            }
            page = page.child(card);
        }
        let count = state.share.len();
        let all = count == every.len();
        let mut export = button(&if state.busy {
            "Exporting…".to_owned()
        } else if count == 1 {
            "Export 1 item".to_owned()
        } else {
            format!("Export {count} items")
        })
        .key("export-share");
        export = if count == 0 {
            export.opacity(0.4)
        } else {
            export.on_press(|s: &mut Workspace| s.export_share())
        };
        col()
            .child(
                row()
                    .gap(ui(8.))
                    .items_center()
                    .mb(ui(16.))
                    .child(
                        button(if all { "Clear selection" } else { "Select all" })
                            .key("share-select-all")
                            .on_press(move |s: &mut Workspace| {
                                let chosen = &mut s.settings_state.share;
                                chosen.clear();
                                if !all {
                                    chosen.extend(every.iter().cloned());
                                }
                            }),
                    )
                    .child(el().grow(1.))
                    .child(export),
            )
            .child(page)
            .child(text(
                Ink::body().hex(crate::colors::INK_MUTED),
                "The file is saved to Downloads. Send it to a teammate, or drop it into any Inferay chat: the agent shows each skill and automation for approval. Automations arrive switched off, and repositories are matched by name.",
            ))
    }

    /// Writes the chosen items to one file in Downloads and shows it in Finder.
    fn export_share(&mut self) {
        let state = &mut self.settings_state;
        let Some(backend) = self.backend.get().cloned() else {
            return;
        };
        if state.busy {
            return;
        }
        state.busy = true;
        state.error = None;
        state.notice = None;
        let ids = |kind: &str| -> Vec<&str> {
            state
                .share
                .iter()
                .filter_map(|key| key.strip_prefix(kind))
                .collect()
        };
        let chosen = json!({"skills": ids("skill:"), "automations": ids("automation:")});
        state.mutation = Some(crate::task::spawn(
            async move {
                let bundle = backend
                    .request(Method::POST, "/api/share", Some(chosen))
                    .await?;
                let downloads = std::path::PathBuf::from(
                    std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("No home folder"))?,
                )
                .join("Downloads");
                // Never replace an earlier export: number the name until it is free.
                let path = (1..)
                    .map(|n| {
                        downloads.join(if n == 1 {
                            "Inferay share.inferay.json".to_owned()
                        } else {
                            format!("Inferay share {n}.inferay.json")
                        })
                    })
                    .find(|path| !path.exists())
                    .expect("an unused file name");
                std::fs::write(&path, serde_json::to_vec_pretty(&bundle)?)?;
                Ok::<_, anyhow::Error>((
                    path,
                    bundle["skills"].as_array().map_or(0, Vec::len),
                    bundle["automations"].as_array().map_or(0, Vec::len),
                ))
            },
            |s: &mut Workspace, result, _| {
                let state = &mut s.settings_state;
                state.busy = false;
                match result {
                    Ok((path, skills, automations)) => {
                        state.notice = Some(format!(
                            "Saved {skills} skills and {automations} automations to {}. Drop that file into an Inferay chat to install them.",
                            path.display()
                        ));
                        let _ = std::process::Command::new("open")
                            .arg("-R")
                            .arg(&path)
                            .spawn();
                    }
                    Err(error) => state.error = Some(error.to_string()),
                }
            },
        ));
    }
}
