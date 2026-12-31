mod appearance;
mod database;
mod panels;
mod share;
mod skills;
#[cfg(test)]
mod tests;

use super::*;
use crate::colors::{rgb, rgba};
use crate::icons;
use crate::ui::{Ink, SEMIBOLD, icon, plain_button, titlebar_surface};
use crate::zoom::ui;
use reqwest::Method;
use rune::{Color, El, Icon, col, el, row};
use serde_json::{Value, json};

/// Settings pages as the sidebar lists them: id, group, label, icon,
/// description, and the parts each one loads and shows, in order.
type Section = (
    &'static str,
    &'static str,
    &'static str,
    &'static Icon,
    &'static str,
    &'static [&'static str],
);

static SECTIONS: &[Section] = &[
    (
        "general",
        "Inferay",
        "General",
        &icons::SETTINGS,
        "Your version of Inferay, updates, and how it looks.",
        &["about", "appearance"],
    ),
    (
        "workspace",
        "Inferay",
        "Folders",
        &icons::FOLDER,
        "Where Inferay looks for your repositories.",
        &["workspace"],
    ),
    (
        "agents",
        "Agents",
        "Agents",
        &icons::SPARKLES,
        "Defaults and instructions for new chats.",
        &["agents"],
    ),
    (
        "connections",
        "Agents",
        "Connections",
        &icons::WRENCH,
        "Choose an account to manage its projects and MCP tools.",
        &["accounts", "github"],
    ),
    (
        "skills",
        "Agents",
        "Skills",
        &icons::BOOKMARK,
        "Reusable instructions for your agents, available in every project.",
        &["skills"],
    ),
    (
        "share",
        "Agents",
        "Share",
        &icons::SEND,
        "Export skills and automations as one file for a teammate or another agent.",
        &["share"],
    ),
    (
        "database",
        "Advanced",
        "Database",
        &icons::LAYOUT_GRID,
        "Explore local tables, records, and the schema that connects them.",
        &["database"],
    ),
];

fn parts(page: &str) -> &'static [&'static str] {
    SECTIONS
        .iter()
        .find(|section| section.0 == page)
        .map_or(&[], |section| section.5)
}

pub(crate) struct State {
    page: &'static str,
    data: HashMap<&'static str, Value>,
    fields: HashMap<&'static str, TextInput>,
    baselines: HashMap<&'static str, String>,
    loading: bool,
    busy: bool,
    error: Option<String>,
    notice: Option<String>,
    /// One load per part of the open page, so each shows as it arrives.
    tasks: Vec<Task>,
    poll: Option<Task>,
    mutation: Option<Task>,
    menu: Option<&'static str>,
    /// The project whose account menu is open.
    connection: Option<(String, String)>,
    inventory: Value,
    inventory_task: Option<Task>,
    assigning: bool,
    adding_server: bool,
    skill: Option<String>,
    /// Items ticked on the Share page, as `skill:<id>` or `automation:<id>`.
    share: HashSet<String>,
    delete_skill: bool,
    database: String,
    table: String,
    offset: u32,
    schema: Value,
    rows: Value,
    database_task: Option<Task>,
    database_tab: &'static str,
    cell: Option<String>,
    focus: Option<usize>,
}

impl State {
    pub(crate) fn new() -> Self {
        let fields = [
            ("search", "Search settings"),
            ("server-name", "Server name"),
            ("server-url", "https://example.com/mcp"),
            ("instructions", "Global agent instructions"),
            ("folder", "~/path/to/folder"),
            ("skill-search", "Find a skill…"),
            ("skill-name", "Skill name"),
            ("skill-command", "command-name"),
            ("skill-description", "What does this skill do?"),
            ("skill-prompt", "Instructions"),
            ("repo-search", "Find a repository…"),
            ("db-filter", "Filter records"),
        ]
        .into_iter()
        .map(|(key, placeholder)| (key, TextInput::field(placeholder)))
        .collect();
        Self {
            page: "general",
            data: HashMap::new(),
            fields,
            baselines: HashMap::new(),
            loading: false,
            busy: false,
            error: None,
            notice: None,
            tasks: Vec::new(),
            poll: None,
            mutation: None,
            menu: None,
            connection: None,
            inventory: Value::Null,
            inventory_task: None,
            assigning: false,
            adding_server: false,
            skill: None,
            share: HashSet::new(),
            delete_skill: false,
            database: "projects".into(),
            table: String::new(),
            offset: 0,
            schema: Value::Null,
            rows: Value::Null,
            database_task: None,
            database_tab: "rows",
            cell: None,
            focus: None,
        }
    }

    fn text(&self, field: &str) -> String {
        self.fields[field].content().to_owned()
    }

    fn set_text(&mut self, field: &str, value: &str) {
        if let Some(input) = self.fields.get_mut(field) {
            input.set_content(value);
        }
    }

    fn field(&self, field: &'static str) -> El {
        let input = &self.fields[field];
        let editor = crate::input::newline_on_enter(
            crate::input::field(input, format!("settings-{field}"), access(field)),
            access(field),
        );
        crate::ui::border(
            col()
                .min_w(0.)
                .px(ui(8.))
                .py(ui(5.))
                .radius(ui(6.))
                .fill(rgba(crate::colors::FILL_SUBTLE)),
            crate::colors::FILL_SELECTED,
        )
        .child(crate::input::frame(input, editor))
    }

    fn bare_field(&self, field: &'static str) -> El {
        let input = &self.fields[field];
        let editor = crate::input::newline_on_enter(
            crate::input::field(input, format!("settings-{field}"), access(field)),
            access(field),
        );
        crate::input::frame(input, editor)
    }

    fn populate(&mut self, field: &'static str, value: &str) {
        let current = self.text(field);
        if !self.baselines.contains_key(field) || self.baselines.get(field) == Some(&current) {
            self.set_text(field, value);
        }
        self.baselines.insert(field, value.to_owned());
    }
}

fn access(
    field: &'static str,
) -> impl for<'a> Fn(&'a mut Workspace) -> &'a mut TextInput + Clone + 'static {
    move |s: &mut Workspace| {
        s.settings_state
            .fields
            .get_mut(field)
            .expect("settings field")
    }
}

impl Workspace {
    pub(crate) fn set_settings(&mut self, open: bool) {
        if open && !self.settings {
            self.settings_state.focus = self
                .conversations
                .iter()
                .position(|chat| chat.input.is_focused());
            for chat in &mut self.conversations {
                chat.input.edit.focused = false;
            }
            self.load_settings(false);
        } else if !open && self.settings {
            self.settings_state.tasks.clear();
            self.select_connection(None);
            self.settings_state.poll = None;
            self.settings_state.loading = false;
            for input in self.settings_state.fields.values_mut() {
                input.edit.focused = false;
            }
            if let Some(index) = self.settings_state.focus.take()
                && let Some(chat) = self.conversations.get_mut(index)
            {
                chat.input.focus();
            }
        }
        self.settings = open;
        self.menu = None;
        self.settings_state.menu = None;
    }

    pub(crate) fn settings_page(&mut self, page: &'static str) {
        if page == self.settings_state.page {
            return;
        }
        self.select_connection(None);
        let state = &mut self.settings_state;
        state.page = page;
        state.menu = None;
        state.error = None;
        state.notice = None;
        self.load_settings(false);
    }

    fn select_connection(&mut self, account: Option<(String, String)>) {
        let state = &mut self.settings_state;
        state.connection = account;
        state.inventory = Value::Null;
        state.inventory_task = None;
        state.assigning = false;
        state.adding_server = false;
        state.set_text("server-name", "");
        state.set_text("server-url", "");
        state.error = None;
        state.notice = None;
        if state.connection.is_some() {
            self.check_connections(true);
        }
    }

    fn check_connections(&mut self, refresh: bool) {
        let Some((kind, id)) = self.settings_state.connection.clone() else {
            return;
        };
        let Some(backend) = self.backend.get().cloned() else {
            return;
        };
        let encoded = url::form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>();
        let path = format!("/api/agents/mcp-status?provider={kind}&account={encoded}");
        self.settings_state.inventory = json!({"checking":true});
        self.settings_state.inventory_task = Some(crate::task::spawn(
            async move {
                let mut response = backend
                    .request(Method::GET, &format!("{path}&refresh={refresh}"), None)
                    .await?;
                while response["checking"] == true {
                    tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                    response = backend.request(Method::GET, &path, None).await?;
                }
                Ok::<_, anyhow::Error>(response)
            },
            move |s: &mut Workspace, result, _| {
                if s.settings_state.connection.as_ref() == Some(&(kind, id)) {
                    s.settings_state.inventory =
                        result.unwrap_or_else(|err| json!({"error":err.to_string()}));
                }
            },
        ));
    }

    fn load_settings(&mut self, refresh: bool) {
        self.settings_state.poll = None;
        self.settings_state.loading = true;
        self.settings_state.error = None;
        let page = self.settings_state.page;
        self.settings_state.tasks = parts(page)
            .iter()
            .map(|&part| {
                let backend = self.backend.clone();
                let profile = self.profile.clone();
                crate::task::spawn(
                    async move {
                        let backend = backend
                            .get_or_try_init(|| Backend::connect(profile))
                            .await?
                            .clone();
                        fetch_part(&backend, part, refresh).await
                    },
                    move |s: &mut Workspace, result, _| {
                        s.settings_state.loading =
                            parts(s.settings_state.page).iter().any(|other| {
                                *other != part && !s.settings_state.data.contains_key(other)
                            });
                        match result {
                            Ok(value) => s.settings_loaded(part, refresh, value),
                            Err(error) => s.settings_state.error = Some(error.to_string()),
                        }
                    },
                )
            })
            .collect();
    }
}

async fn fetch_part(backend: &Backend, part: &'static str, refresh: bool) -> anyhow::Result<Value> {
    let get = |path: &'static str| backend.request(Method::GET, path, None);
    Ok(match part {
        "agents" => {
            let (catalog, accounts, context) = tokio::try_join!(
                get("/api/native/provider-config"),
                get("/api/agents/account-status"),
                get("/api/agent-context?paneId=global-settings")
            )?;
            json!({"catalog": catalog, "accounts": accounts, "context": context})
        }
        "appearance" => {
            let (background, font, theme) = tokio::try_join!(
                get("/api/client-storage?key=inferay-app-background"),
                get("/api/client-storage?key=inferay-app-font"),
                get("/api/client-storage?key=inferay-syntax-highlight-theme")
            )?;
            json!({
                "background": background["entries"]["inferay-app-background"],
                "font": font["entries"]["inferay-app-font"],
                "theme": theme["entries"]["inferay-syntax-highlight-theme"]
            })
        }
        "github" => {
            let accounts = get(if refresh {
                "/api/forge/accounts?refresh=1"
            } else {
                "/api/forge/accounts"
            })
            .await?;
            let repos = get(if refresh {
                "/api/forge/repos?refresh=1&limit=100"
            } else {
                "/api/forge/repos?limit=100"
            })
            .await;
            json!({
                "accounts": accounts["accounts"],
                "repos": repos.as_ref().ok().map(|v| &v["repos"]),
                "repoError": repos.err().map(|e| e.to_string())
            })
        }
        "about" => {
            let (info, status) = tokio::try_join!(get("/api/app-info"), get("/api/native/update"))?;
            json!({"info": info, "status": status})
        }
        "accounts" => {
            let mut value = get("/api/agents/accounts").await?;
            value["catalog"] = get("/api/native/provider-config").await?;
            value
        }
        "skills" => get("/api/prompts").await?,
        "share" => get("/api/share").await?,
        "database" => get("/api/databases").await?,
        "workspace" => get("/api/config/search-folders").await?,
        _ => unreachable!(),
    })
}

impl Workspace {
    fn settings_loaded(&mut self, page: &'static str, refresh: bool, value: Value) {
        let state = &mut self.settings_state;
        if matches!(page, "agents" | "accounts") {
            self.accounts =
                serde_json::from_value(value["catalog"]["accounts"].clone()).unwrap_or_default();
            self.default_config = inferay_core::provider_config::resolve(
                &json!({"defaults": value["catalog"]["defaults"], "accounts": self.accounts}),
            );
        }
        if page == "agents" {
            state.populate(
                "instructions",
                value["context"]["global"]["instructions"]
                    .as_str()
                    .unwrap_or(""),
            );
        }
        let checking = (page == "about" && value["status"]["status"] == "updating")
            || page == "accounts"
                && value["accounts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|account| account["signingIn"] == true);
        state.data.insert(page, value);
        if checking {
            state.poll = Some(crate::task::spawn(
                async { tokio::time::sleep(std::time::Duration::from_secs(2)).await },
                |s: &mut Workspace, _, _| {
                    if s.settings
                        && matches!(s.settings_state.page, "connections" | "general" | "agents")
                    {
                        s.load_settings(false);
                    }
                },
            ));
        }
        if page == "appearance" {
            self.apply_appearance();
        }
        if page == "database" && (refresh || self.settings_state.schema.is_null()) {
            self.load_database(true);
        }
    }

    fn save_settings(&mut self, method: Method, path: String, body: Value) {
        if self.settings_state.busy || self.settings_state.loading {
            return;
        }
        let Some(backend) = self.backend.get().cloned() else {
            return;
        };
        self.settings_state.busy = true;
        self.settings_state.error = None;
        self.settings_state.notice = None;
        let page = self.settings_state.page;
        let mcp_action = path == "/api/agents/mcp-action";
        let saved_defaults = path == "/api/native/provider-config";
        let saved_skill = path.starts_with("/api/prompts");
        // Stored preferences show their new value in place; a notice above
        // the page would shift it on every click.
        let quiet = path == "/api/client-storage";
        let deleted_skill = saved_skill && method == Method::DELETE;
        let submitted = body.clone();
        let work = async move { backend.request(method, &path, Some(body)).await };
        self.settings_state.mutation = Some(crate::task::spawn(
            work,
            move |s: &mut Workspace, result, tx| {
                s.settings_state.busy = false;
                match result {
                    Ok(value) => {
                        if mcp_action {
                            if s.settings_state
                                .connection
                                .as_ref()
                                .is_some_and(|(kind, id)| {
                                    submitted["provider"] == *kind && submitted["account"] == *id
                                })
                            {
                                if let Some(url) = value["url"].as_str() {
                                    let _ = tx.open_url(url);
                                }
                                let state = &mut s.settings_state;
                                state.adding_server = false;
                                state.set_text("server-name", "");
                                state.set_text("server-url", "");
                                state.notice = value["message"].as_str().map(str::to_owned);
                                s.check_connections(false);
                            }
                            return;
                        }
                        if saved_defaults {
                            s.default_config = inferay_core::provider_config::resolve(
                                &json!({"defaults": value, "accounts": s.accounts}),
                            );
                        }
                        if saved_skill {
                            if deleted_skill {
                                s.settings_state.skill = None;
                            } else {
                                s.settings_state.skill = value["_id"].as_str().map(str::to_owned);
                                for (field, key) in skills::FIELDS {
                                    s.settings_state.baselines.insert(
                                        field,
                                        submitted[key].as_str().unwrap_or("").into(),
                                    );
                                }
                            }
                            s.settings_state.delete_skill = false;
                        }
                        if page == "agents"
                            && let Some(instructions) = submitted["instructions"].as_str()
                        {
                            s.settings_state
                                .baselines
                                .insert("instructions", instructions.into());
                        }
                        if let Some(url) = value["url"].as_str() {
                            let _ = tx.open_url(url);
                        }
                        if !quiet {
                            s.settings_state.notice =
                                Some(value["message"].as_str().unwrap_or("Saved").to_owned());
                        }
                        if !quiet && s.settings && page == s.settings_state.page {
                            s.load_settings(false);
                        }
                    }
                    Err(error) => s.settings_state.error = Some(error.to_string()),
                }
            },
        ));
    }

    pub(crate) fn set_background(&mut self, value: &Value) {
        use inferay_presentation::appearance::{AppBackgroundId, AppBackgroundMode};
        let background = inferay_presentation::appearance::normalize_background(value);
        self.appearance = match background.mode {
            AppBackgroundMode::Glass => Appearance::Glass,
            AppBackgroundMode::Scene => Appearance::Scene,
            _ => Appearance::Dark,
        };
        self.glass_opacity = (background.glass_opacity / 100.) as f32;
        self.scene_dim = (background.dim / 100.) as f32;
        self.scene_task = None;
        if self.appearance != Appearance::Scene {
            return;
        }
        let path = self.profile.join("backgrounds/custom-background");
        let work = move || {
            let bytes = match background.id {
                AppBackgroundId::Custom => std::fs::read(path).ok(),
                id => appearance::scene_bytes(id).map(<[u8]>::to_vec),
            }?;
            let mut image = image::load_from_memory(&bytes).ok()?;
            if background.blur > 0. {
                image = image.blur(background.blur as f32);
            }
            let pixels = image.into_rgba8();
            let scene = rune::Pixels::new();
            scene.set(pixels.width(), pixels.height(), pixels.into_raw());
            Some(scene)
        };
        self.scene_task = Some(crate::task::background(
            work,
            |s: &mut Workspace, image, _| {
                s.scene = image;
                s.scene_task = None;
            },
        ));
    }

    fn apply_appearance(&mut self) {
        let data = &self.settings_state.data["appearance"];
        let background: Value = data["background"]
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        self.set_background(&background);
        let data = &self.settings_state.data["appearance"];
        self.font = Workspace::font_family(data["font"].as_str().unwrap_or(""));
        let theme = data["theme"].as_str().unwrap_or("vscode-black").to_owned();
        if theme != self.syntax_theme {
            self.syntax_theme = theme.clone();
            for index in 0..self.conversations.len() {
                self.refresh_chat_theme(index);
            }
            for view in self.repository_views.values_mut() {
                view.set_syntax_theme(theme.clone());
            }
        }
    }

    pub(crate) fn settings_view(&self, canvas: Color) -> El {
        let state = &self.settings_state;
        let section = SECTIONS
            .iter()
            .find(|section| section.0 == state.page)
            .expect("settings section");
        let query = state.text("search").to_lowercase();
        let body = Ink::body();
        // Back always leaves settings; the sidebar is how pages are reached.
        let titlebar = titlebar_surface()
            .key("settings-titlebar")
            .pr(ui(12.))
            .gap(ui(10.))
            .child(
                crate::ui::swap_fill(
                    plain_button("")
                        .key("settings-back")
                        .label("Back to app")
                        .h(ui(28.))
                        .px(ui(10.))
                        .gap(ui(6.))
                        .radius(ui(8.)),
                    "settings-back",
                    None,
                    rgba(crate::colors::FILL_HOVER),
                )
                .child(icon(&icons::ARROW_LEFT))
                .child(
                    Ink::small()
                        .hex(crate::colors::INK_SECONDARY)
                        .line_text("Back to app"),
                )
                .on_press(|s: &mut Workspace| s.set_settings(false)),
            )
            .child(el().grow(1.).h_full().window_drag());
        let mut navigation = col()
            .key("settings-navigation")
            .w(ui(232.))
            .px(ui(12.))
            .pt(ui(4.))
            .gap(ui(18.))
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            })
            .child(
                col()
                    .gap(ui(10.))
                    .child(Ink::new(20.).weight(SEMIBOLD).text("Settings").px(ui(6.)))
                    .child(
                        crate::ui::border(
                            row()
                                .items_center()
                                .gap(ui(6.))
                                .px(ui(8.))
                                .py(ui(5.))
                                .radius(ui(8.))
                                .fill(rgba(crate::colors::FILL_SUBTLE)),
                            crate::colors::STROKE,
                        )
                        .child(crate::ui::icon_sized(&icons::SEARCH, 12.))
                        .child(col().grow(1.).min_w(0.).child(state.bare_field("search"))),
                    ),
            );
        for group in ["Inferay", "Agents", "Advanced"] {
            let mut entries = col().gap(ui(2.)).child(
                Ink::new(11.)
                    .weight(SEMIBOLD)
                    .hex(crate::colors::INK_FAINT)
                    .text(group)
                    .px(ui(8.))
                    .pb(ui(4.)),
            );
            let mut shown = false;
            for &(page, _, label, glyph, _, _) in SECTIONS.iter().filter(|entry| {
                entry.1 == group
                    && format!("{} {} {}", entry.2, entry.1, entry.4)
                        .to_lowercase()
                        .contains(&query)
            }) {
                shown = true;
                let current = state.page == page;
                entries = entries.child(
                    crate::ui::swap_fill(
                        plain_button("")
                            .key(page)
                            .label(label)
                            .w_full()
                            .h(ui(32.))
                            .px(ui(8.))
                            .gap(ui(10.))
                            .radius(ui(8.)),
                        page,
                        current.then_some(rgba(crate::colors::STROKE)),
                        rgba(crate::colors::FILL_HOVER),
                    )
                    .child(icon(glyph).opacity(if current { 1. } else { 0.7 }))
                    .child(
                        Ink::new(13.)
                            .hex(if current {
                                crate::colors::INK
                            } else {
                                crate::colors::INK_SECONDARY
                            })
                            .line_text(label)
                            .shrink(),
                    )
                    .on_press(move |s: &mut Workspace| s.settings_page(page)),
                );
            }
            if shown {
                navigation = navigation.child(entries);
            }
        }
        let wide = matches!(state.page, "database" | "skills");
        let mut page = col()
            .w_full()
            .max_w(ui(if wide { 1400. } else { 760. }))
            .px(ui(40.))
            .pt(ui(36.))
            .pb(ui(56.))
            .child(Ink::new(22.).weight(SEMIBOLD).text(section.2))
            .child(
                body.hex(crate::colors::INK_MUTED)
                    .text(section.4)
                    .mt(ui(6.))
                    .mb(ui(24.)),
            );
        if let Some(error) = &state.error {
            page = page.child(body.color(rgb(0xff8888)).text(error.clone()).mb(ui(16.)));
        }
        if let Some(notice) = &state.notice {
            page = page.child(
                body.hex(crate::colors::INK_SECONDARY)
                    .text(notice.clone())
                    .mb(ui(16.)),
            );
        }
        page = page.child(self.settings_panel());
        let content = crate::ui::border(
            col()
                .key("settings-content")
                .grow(1.)
                .min_w(0.)
                .min_h(0.)
                .mr(ui(8.))
                .mb(ui(8.))
                .radius(ui(14.))
                .clip_rounded(ui(14.))
                .fill(canvas)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                }),
            crate::colors::FILL_HOVER,
        )
        .child(col().w_full().items_center().child(page));
        col()
            .w_full()
            .h_full()
            .child(titlebar)
            .child(row().grow(1.).min_h(0.).child(navigation).child(content))
    }
}

fn button(label: &str) -> El {
    crate::ui::button(label)
}

fn choice(key: impl Into<String>, label: &str, selected: Option<u32>) -> El {
    let key = key.into();
    let Some(rest) = selected else {
        return button(label).key(key);
    };
    let mut button = crate::ui::swap_fill(
        plain_button("").key(key.clone()).label(label.to_owned()),
        &key,
        Some(rgba(rest)),
        rgba(crate::colors::FILL_HOVER),
    );
    if !label.is_empty() {
        button = button.child(Ink::small().line_text(label.to_owned()));
    }
    button
}

fn pressable(base: El, key: impl Into<String>, label: &str, selected: Option<u32>) -> El {
    let key = key.into();
    let base = base
        .key(key.clone())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .no_focus_ring()
        .gap(ui(6.))
        .px(ui(9.))
        .radius(ui(6.))
        .cursor(rune::Cursor::Pointer);
    match selected {
        Some(rest) => crate::ui::swap_fill(
            base,
            &key,
            Some(rgba(rest)),
            rgba(crate::colors::FILL_HOVER),
        ),
        None => base.hover(rgba(crate::colors::FILL_HOVER)),
    }
}

fn selected(key: impl Into<String>, label: &str, on: bool) -> El {
    choice(key, label, on.then_some(crate::colors::FILL_SELECTED))
}

fn text(ink: Ink, content: impl Into<String>) -> El {
    let content = content.into();
    ink.text(if content.is_empty() {
        " ".to_owned()
    } else {
        content
    })
}

/// A card: its title and description, then rows divided by hairlines.
fn section(title: impl Into<String>, description: impl Into<String>) -> El {
    crate::ui::border(
        col()
            .mb(ui(20.))
            .px(ui(18.))
            .pt(ui(16.))
            .pb(ui(10.))
            .radius(ui(12.))
            .fill(rgba(crate::colors::FILL_SUBTLE)),
        crate::colors::STROKE,
    )
    .child(text(Ink::new(14.).weight(SEMIBOLD), title))
    .child(
        text(Ink::body().hex(crate::colors::INK_MUTED), description)
            .mt(ui(3.))
            .mb(ui(8.)),
    )
}

fn setting_row(label: impl Into<String>) -> El {
    row()
        .items_center()
        .gap(ui(12.))
        .py(ui(11.))
        .border_sides([1., 0., 0., 0.], rgba(crate::colors::STROKE))
        .border_layout()
        .child(col().grow(1.).min_w(0.).child(text(Ink::body(), label)))
}
