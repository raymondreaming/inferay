use super::*;
use crate::backend::RUNTIME;
use crate::task::testing::{run_until, serial, view_runtime};
use rune::Runtime;

fn click(rt: &mut Runtime<Workspace>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
}

#[test]
fn workspace_tabs_close_and_reopen_without_deleting_chats() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.projects[0].id = Some("first".into());
    view.projects[0].name = "First".into();
    view.projects.push(Project {
        id: Some("second".into()),
        name: "Second".into(),
        repositories: vec![],
        selected_repository: None,
        selected: 1,
        dock: serde_json::Value::Null,
        dock_workspace: None,
    });
    view.conversations.push(Conversation::new(
        1,
        TextInput::new(),
        view.default_config.clone(),
    ));
    view.conversations[0].input.set_content("Keep draft");
    let mut rt = view_runtime(view, (1000., 700.));
    rt.frame(1. / 60.);
    click(&mut rt, "close-project-0");
    assert_eq!(rt.state.project, 1);
    assert_eq!(rt.state.projects.len(), 2);
    assert_eq!(rt.state.conversations[0].input.content(), "Keep draft");
    rt.update(|view, tx| view.close_project_tab(1, tx));
    rt.frame(1. / 60.);
    click(&mut rt, "reopen-project-0");
    let view = &rt.state;
    assert_eq!(view.project, 0);
    assert!(!view.project_picker);
    assert!(!view.closed_projects.contains("first"));
    assert!(view.closed_projects.contains("second"));
    assert_eq!(view.conversations.len(), 2);
}

#[test]
fn provider_question_fields_keep_separate_answers_and_stale_request_errors() {
    let _serial = serial();
    let profile = tempfile::tempdir().unwrap();
    let backend = RUNTIME
        .block_on(Backend::connect(profile.path().to_owned()))
        .unwrap();
    let mut view = Workspace::empty();
    view.status.clear();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend)));
    let chat = &mut view.conversations[0];
    chat.pane = Some("questions-pane".into());
    chat.requests = vec![
        serde_json::json!({"id":"request","method":"item/tool/requestUserInput","params":{"questions":[{"id":"color","question":"Which color?"},{"id":"size","question":"Which size?"}]}}),
    ];
    for field in ["color", "size"] {
        chat.request_inputs
            .insert(format!("request/{field}"), TextInput::new());
    }
    let mut rt = view_runtime(view, (900., 800.));
    rt.frame(1. / 60.);
    for (field, answer) in [("color", "blue"), ("size", "large")] {
        click(&mut rt, &format!("request-0-request/{field}"));
        for c in answer.chars() {
            rt.key(rune::Key::Text(c.to_string()).into());
        }
        rt.frame(1. / 60.);
    }
    assert!(rt.find("provider-requests-0").is_some());
    click(&mut rt, "answer-provider-0-0");
    run_until(&mut rt, |view| view.conversations[0].request_task.is_none());
    let chat = &rt.state.conversations[0];
    assert!(
        chat.error
            .as_ref()
            .is_some_and(|error| error.contains("Could not answer request")),
        "{:?}",
        chat.error
    );
    assert_eq!(chat.request_inputs["request/color"].content(), "blue");
    assert_eq!(chat.request_inputs["request/size"].content(), "large");
    assert!(chat.input.content().is_empty());
}

#[test]
fn repository_counts_fade_over_the_name_without_moving_the_row() {
    let _serial = serial();
    let mut view = Workspace::empty();
    let name = "a-long-repository-name-that-wraps-in-the-sidebar";
    view.projects[0].id = Some("project".into());
    view.projects[0]
        .repositories
        .push((name.into(), "/app".into()));
    let mut rt = view_runtime(view, (1000., 700.));
    rt.frame(1. / 60.);
    let title = |rt: &Runtime<Workspace>| {
        rt.elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some(name))
            .unwrap()
            .rect
    };
    let original = title(&rt);
    let close = rt.find("remove-repository-0").unwrap();
    rt.update(|s, _| {
        s.repository_stats.insert(
            "/app".into(),
            inferay_core::repository::GitChangeSummary {
                files: 1,
                additions: 12345,
                deletions: 65432,
            },
        );
    });
    rt.frame(1. / 60.);
    let opacity = |rt: &Runtime<Workspace>| {
        let elements = rt.elements();
        let [added, removed] = ["+12345", "−65432"].map(|text| {
            elements
                .iter()
                .find(|e| e.text.as_deref() == Some(text) && e.rect[1] >= original[1])
                .unwrap()
        });
        assert!(added.rect[0] + added.rect[2] <= removed.rect[0]);
        assert!(removed.rect[0] + removed.rect[2] < close.0);
        assert_eq!(added.opacity, removed.opacity);
        added.opacity
    };
    assert_eq!(opacity(&rt), 0.);
    let (x, y) = rt.find("repo-0").unwrap();
    rt.pointer_move(x, y);
    for _ in 0..3 {
        rt.frame(1. / 60.);
    }
    let alpha = opacity(&rt);
    assert!(alpha > 0. && alpha < 1., "{alpha}");
    for _ in 0..10 {
        rt.frame(1. / 60.);
    }
    assert_eq!(opacity(&rt), 1.);
    assert_eq!(title(&rt), original);
    assert_eq!(rt.find("remove-repository-0"), Some(close));
    rt.pointer_move(700., 500.);
    for _ in 0..12 {
        rt.frame(1. / 60.);
    }
    assert_eq!(opacity(&rt), 0.);
}

#[test]
fn repository_add_stays_visible_when_empty_or_populated() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.projects[0].id = Some("project".into());
    let mut rt = view_runtime(view, (1000., 700.));
    rt.frame(1. / 60.);
    assert!(rt.find("sidebar-add-repository").is_some());
    rt.state.projects[0]
        .repositories
        .push(("App".into(), "/app".into()));
    rt.invalidate();
    rt.frame(1. / 60.);
    assert!(rt.find("repo-0").is_some());
    assert!(rt.find("sidebar-add-repository").is_some());
    click(&mut rt, "new-button");
    click(&mut rt, "new-project");
    assert!(rt.find("new-project-repository").is_some());
    rt.update(|s, _| s.new_project_repository = Some("/app".into()));
    rt.frame(1. / 60.);
    click(&mut rt, "clear-project-repository");
    assert!(rt.state.new_project_repository.is_none());
    click(&mut rt, "cancel-new-project");
    assert!(rt.state.new_project_name.is_none());
}

#[test]
fn project_creation_saves_repository_and_new_chat_association() {
    let _serial = serial();
    let profile = tempfile::tempdir().unwrap();
    let repository = tempfile::tempdir().unwrap();
    let backend = RUNTIME
        .block_on(Backend::connect(profile.path().to_owned()))
        .unwrap();
    let mut view = Workspace::empty();
    view.profile = profile.path().to_owned();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend.clone())));
    let mut rt = view_runtime(view, (1000., 700.));
    rt.frame(1. / 60.);
    click(&mut rt, "new-button");
    click(&mut rt, "new-project");
    rt.state
        .new_project_name
        .as_mut()
        .unwrap()
        .set_content("My app");
    rt.state.new_project_repository = Some(repository.path().to_owned());
    click(&mut rt, "create-new-project");
    run_until(&mut rt, |s| s.new_project_task.is_none());
    assert!(rt.state.new_project_name.is_none(), "{}", rt.state.status);
    let project = &rt.state.projects[rt.state.project];
    let id = project.id.clone().unwrap();
    assert_eq!(project.name, "My app");
    assert_eq!(
        project.repositories[0].1,
        repository.path().canonicalize().unwrap().to_string_lossy()
    );
    let saved = RUNTIME
        .block_on(backend.request(
            reqwest::Method::GET,
            &format!("/api/projects?projectId={id}"),
            None,
        ))
        .unwrap();
    let saved: inferay_core::project_files::ProjectWorkspace =
        serde_json::from_value(saved).unwrap();
    assert_eq!(saved.catalog.repository_paths.len(), 1);
    let second = tempfile::tempdir().unwrap();
    let second_path = second.path().to_string_lossy().into_owned();
    rt.update(|s, _| s.apply_repository_edit(second_path.clone(), None, false));
    run_until(&mut rt, |s| s.repository_edit_task.is_none());
    assert_eq!(
        rt.state.projects[rt.state.project].repositories.len(),
        2,
        "{}",
        rt.state.status
    );
    rt.update(|s, _| s.close_repository(second_path));
    rt.update(|s, tx| s.new_chat(tx));
    run_until(&mut rt, |s| !s.conversations[s.selected].loading);
    let chat = &rt.state.conversations[rt.state.selected];
    assert!(chat.error.is_none(), "{:?}", chat.error);
    let restored = crate::session::load(profile.path()).unwrap();
    assert!(restored.projects.iter().any(|p| {
        p.repositories.len() == 2
            && p.id.as_ref() == Some(&id)
            && p.panes.iter().any(|c| {
                Some(&c.id) == chat.pane.as_ref()
                    && c.cwd.as_deref()
                        == Some(profile.path().join("projects").join(&id).to_str().unwrap())
            })
    }));
}

#[test]
fn missing_repository_keeps_project_draft_without_creating_project() {
    let _serial = serial();
    let profile = tempfile::tempdir().unwrap();
    let backend = RUNTIME
        .block_on(Backend::connect(profile.path().to_owned()))
        .unwrap();
    let mut view = Workspace::empty();
    view.profile = profile.path().to_owned();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend)));
    let mut input = TextInput::field("Project name");
    input.set_content("Keep draft");
    view.new_project_name = Some(input);
    view.new_project_repository = Some(profile.path().join("missing"));
    let mut rt = view_runtime(view, (1000., 700.));
    rt.frame(1. / 60.);
    click(&mut rt, "create-new-project");
    run_until(&mut rt, |s| s.new_project_task.is_none());
    assert_eq!(rt.state.projects.len(), 1);
    assert!(rt.state.status.starts_with("Could not create project:"));
    assert_eq!(
        rt.state.new_project_name.as_ref().unwrap().content(),
        "Keep draft"
    );
    assert!(rt.state.new_project_repository.is_some());
}

#[test]
fn adding_repository_from_other_chats_opens_project_creation() {
    let _serial = serial();
    let mut rt = view_runtime(Workspace::empty(), (1000., 700.));
    rt.frame(1. / 60.);
    click(&mut rt, "sidebar-add-repository");
    assert!(rt.find("new-project-repository").is_some());
    assert!(rt.state.new_project_name.is_some());
    assert!(rt.state.status.contains("Create a project"));
}

#[test]
fn long_queued_messages_keep_actions_visible_and_preserve_edit_text() {
    let _serial = serial();
    for text in ["longword".repeat(2000), "Line one\nLine two\n".repeat(1000)] {
        let mut view = Workspace::empty();
        view.conversations[0].queue = vec![serde_json::json!({"id":"queued","text":text})];
        let mut rt = view_runtime(view, (780., 560.));
        for _ in 0..4 {
            rt.frame(1. / 60.);
        }
        let queue = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("chat-queue-0"))
            .unwrap()
            .rect;
        for key in ["edit-queued-0-0", "remove-queued-0-0"] {
            let rect = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap()
                .rect;
            assert!(
                rect[0] >= queue[0] && rect[0] + rect[2] <= queue[0] + queue[2] + 1.,
                "{key}: {rect:?} outside {queue:?}"
            );
            assert!(rect[1] >= queue[1] && rect[1] + rect[3] <= queue[1] + queue[3] + 1.);
        }
        click(&mut rt, "edit-queued-0-0");
        assert_eq!(
            rt.state.conversations[0]
                .queue_editor
                .as_ref()
                .unwrap()
                .1
                .content(),
            text
        );
    }
}

#[test]
fn project_tabs_show_change_totals_and_glow_while_running() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.projects[0].name = "Origin".into();
    view.projects[0].repositories = vec![
        ("app".into(), "/repos/app".into()),
        ("site".into(), "/repos/site".into()),
    ];
    for (path, additions, deletions) in [("/repos/app", 12, 3), ("/repos/site", 5, 0)] {
        view.repository_stats.insert(
            path.into(),
            inferay_core::repository::GitChangeSummary {
                files: 1,
                additions,
                deletions,
            },
        );
    }
    view.sidebar = false;
    let mut rt = view_runtime(view, (1200., 700.));
    rt.frame(1. / 60.);
    let texts = |rt: &Runtime<Workspace>| -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter(|e| e.path.contains("project-changes-0"))
            .filter_map(|e| e.text)
            .collect()
    };
    assert_eq!(texts(&rt), ["+17", "−3"]);
    assert!(rt.find("project-beam-0").is_none());
    rt.update(|s, _| s.conversations[0].run.is_loading = true);
    rt.frame(1. / 60.);
    rt.frame(1. / 60.);
    assert!(
        rt.find("project-beam-0").is_some(),
        "a running chat lights its project tab"
    );
    rt.update(|s, _| {
        s.conversations[0].run.is_loading = false;
        s.sidebar = true;
    });
    rt.frame(1. / 60.);
    assert_eq!(
        texts(&rt),
        ["+17", "−3"],
        "totals show with the sidebar open too"
    );
    assert!(rt.find("project-beam-0").is_none());
    rt.update(|s, _| s.close_repository("/repos/app".into()));
    rt.frame(1. / 60.);
    assert_eq!(
        texts(&rt),
        ["+5", "−0"],
        "closed repositories leave the total"
    );
    rt.update(|s, _| s.close_repository("/repos/site".into()));
    rt.frame(1. / 60.);
    assert!(
        texts(&rt).is_empty(),
        "no numbers once every changed repository is closed"
    );
    rt.update(|s, _| {
        s.reopen_repositories();
        s.repository_stats.clear();
    });
    rt.frame(1. / 60.);
    assert!(texts(&rt).is_empty(), "no numbers when nothing changed");
}

#[test]
fn clicking_a_chat_pane_activates_its_message_box_but_text_stays_selectable() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.conversations[0].loaded = true;
    let message: inferay_core::chat_protocol::ChatTranscriptMessage = serde_json::from_value(
        serde_json::json!({"id":"answer","role":"assistant","content":"The build is green."}),
    )
    .unwrap();
    view.conversations[0].transcript.publish(
        crate::transcript::PreparedTranscript::prepare(
            0,
            [std::sync::Arc::new(message)],
            "vscode-black",
        ),
        None,
    );
    let mut rt = view_runtime(view, (1200., 800.));
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    for _ in 0..3 {
        rt.frame(1. / 60.);
    }
    let press = |rt: &mut Runtime<Workspace>, (x, y): (f32, f32)| {
        rt.pointer_move(x, y);
        rt.frame(1. / 60.);
        rt.pointer_down(x, y);
        rt.frame(1. / 60.);
        rt.pointer_up(x, y);
        rt.frame(1. / 60.);
        rt.frame(1. / 60.);
    };
    assert!(!rt.state.conversations[0].input.is_focused());
    // Empty space in the pane, well away from the message.
    let pane = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("chat-pane-0"))
        .unwrap()
        .rect;
    press(&mut rt, (pane[0] + pane[2] / 2., pane[1] + pane[3] * 0.6));
    assert!(
        rt.state.conversations[0].input.is_focused(),
        "a click in the pane activates its message box"
    );
    // The message text keeps its own focus for selection and copying.
    let text = rt
        .elements()
        .into_iter()
        .find(|e| e.text.as_deref() == Some("The build is green."))
        .unwrap()
        .rect;
    // A click on the message itself hands it the keyboard, even from a focused message box.
    press(&mut rt, (text[0] + 10., text[1] + text[3] / 2.));
    assert!(!rt.state.conversations[0].input.is_focused());
    for c in ['a', 'c'] {
        rt.key(rune::KeyEvent {
            key: rune::Key::Command(c),
            mods: rune::Mods {
                cmd: true,
                ..rune::Mods::default()
            },
        });
        rt.frame(1. / 60.);
    }
    assert_eq!(
        clipboard.text().as_deref().map(String::as_str),
        Some("The build is green.")
    );
    // Empty space again returns the cursor to the message box.
    press(&mut rt, (pane[0] + pane[2] / 2., pane[1] + pane[3] * 0.6));
    assert!(rt.state.conversations[0].input.is_focused());
}

#[test]
fn a_chats_account_follows_its_project_and_never_shows_in_the_menu() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.projects[0].id = Some("aivre".into());
    view.accounts = vec![inferay_core::provider_config::ProviderAccount {
        id: "claude-aivre".into(),
        kind: inferay_core::provider_config::WorkspaceAgentKind::Claude,
        name: "raymond@aivre.example".into(),
        folder: "/tmp/claude-aivre".into(),
    }];
    view.project_accounts
        .insert("aivre".into(), "claude-aivre".into());
    let mut rt = view_runtime(view, (1000., 700.));
    rt.frame(1. / 60.);
    click(&mut rt, "provider-0");
    assert!(
        rt.find("composer-option-0-claude-aivre").is_none(),
        "accounts are not offered per chat"
    );
    click(&mut rt, "composer-option-0-claude");
    assert_eq!(
        rt.state.conversations[0].config.account, "claude-aivre",
        "Claude in this project runs on its account"
    );
    assert!(
        !rt.elements()
            .into_iter()
            .filter_map(|e| e.text)
            .any(|text| text.contains("aivre.example")),
        "the account is not shown on the chat"
    );
    click(&mut rt, "provider-0");
    click(&mut rt, "composer-option-0-codex");
    assert_eq!(rt.state.conversations[0].config.account, "");
    assert_eq!(rt.state.chat_account(0, "claude"), "claude-aivre");
    rt.state.project_accounts.clear();
    assert_eq!(rt.state.chat_account(0, "claude"), "");
}

#[test]
fn titlebar_hover_menus_close_when_the_pointer_leaves_without_entering_them() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.sidebar = false;
    let mut rt = view_runtime(view, (1200., 800.));
    let rest = |rt: &mut Runtime<Workspace>| {
        for _ in 0..30 {
            rt.frame(1. / 60.);
        }
    };
    let center = |rt: &Runtime<Workspace>, key: &str| {
        rt.find(key).unwrap_or_else(|| panic!("no element {key}"))
    };
    rest(&mut rt);
    // Into a trigger, then straight out to the chats: the panel must not stay.
    for (trigger, open) in [
        (
            "sidebar-toggle",
            (|s: &Workspace| s.sidebar_peek) as fn(&Workspace) -> bool,
        ),
        ("new-button", |s: &Workspace| s.new_menu),
    ] {
        let (x, y) = center(&rt, trigger);
        rt.pointer_move(x, y);
        rest(&mut rt);
        assert!(open(&rt.state), "{trigger} opens its panel on hover");
        rt.pointer_move(700., 500.);
        rest(&mut rt);
        assert!(
            !open(&rt.state),
            "{trigger} panel closes once the pointer leaves"
        );
    }
    // Moving from the trigger into its panel keeps it open.
    let (x, y) = center(&rt, "new-button");
    rt.pointer_move(x, y);
    rest(&mut rt);
    let (mx, my) = center(&rt, "new-menu");
    rt.pointer_move(mx, my);
    rest(&mut rt);
    assert!(
        rt.state.new_menu,
        "the menu stays while the pointer is on it"
    );
}

#[test]
fn a_projects_new_chats_start_on_the_account_chosen_for_it() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.projects[0].id = Some("aivre".into());
    view.projects[0].name = "Aivre".into();
    view.accounts = vec![inferay_core::provider_config::ProviderAccount {
        id: "claude-aivre".into(),
        kind: inferay_core::provider_config::WorkspaceAgentKind::Claude,
        name: "Aivre".into(),
        folder: "/tmp/claude-aivre".into(),
    }];
    view.settings = true;
    view.settings_page("agents");
    let mut rt = view_runtime(view, (1200., 1400.));
    rt.update(|s, _| s.set_project_account("aivre".into(), Some("claude-aivre".into())));
    rt.frame(1. / 60.);
    assert_eq!(
        rt.state.project_accounts.get("aivre").map(String::as_str),
        Some("claude-aivre")
    );
    rt.update(|s, _| s.add_chat());
    let config = &rt.state.conversations.last().unwrap().config;
    assert_eq!(config.agent_kind.as_str(), "claude");
    assert_eq!(
        config.account, "claude-aivre",
        "the new chat starts on the project's account"
    );
    // Back to the defaults: new chats follow the New chats settings again.
    rt.update(|s, _| s.set_project_account("aivre".into(), None));
    rt.update(|s, _| s.add_chat());
    assert_eq!(rt.state.conversations.last().unwrap().config.account, "");
}

#[test]
fn background_agents_keep_a_finished_chat_looking_busy() {
    let _serial = serial();
    let mut view = Workspace::empty();
    view.conversations[0].run.background = ["Media lifecycle", "Batch 4"]
        .map(|description| inferay_core::chat_status::BackgroundTask {
            description: description.into(),
            kind: "local_agent".into(),
            start_time: None,
        })
        .into();
    let mut rt = view_runtime(view, (1200., 800.));
    for _ in 0..3 {
        rt.frame(1. / 60.);
    }
    assert!(!rt.state.conversations[0].run.is_loading);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(
        texts
            .iter()
            .any(|text| text == "2 agents running · Media lifecycle, Batch 4"),
        "{texts:?}"
    );
    assert!(rt.find("project-beam-0").is_some(), "the tab glows");
    rt.update(|s, _| {
        s.conversations[0].run.background[0].description = "long command ".repeat(100);
    });
    rt.frame(1. / 60.);
    let bounds = |key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap()
            .rect
    };
    let tasks = bounds("background-tasks-0");
    let input = bounds("chat-input-shell-0");
    assert!(tasks[2] > 0. && tasks[0] + tasks[2] <= input[0] + input[2]);
    rt.update(|s, _| s.conversations[0].run.background.clear());
    for _ in 0..3 {
        rt.frame(1. / 60.);
    }
    assert!(rt.find("background-tasks-0").is_none());
    assert!(rt.find("project-beam-0").is_none());
}
