use super::*;
use rune::{Env, Key, KeyEvent, Mods, Runtime};

fn runtime(view: Workspace, size: (f32, f32)) -> Runtime<Workspace> {
    let mut rt = Runtime::new(view, crate::workspace::view, size, Env::new(true, 1.));
    rt.on_key = Some(crate::on_key);
    rt.frame(0.);
    rt
}

fn command(c: char) -> KeyEvent {
    KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            logo: true,
            ..Default::default()
        },
    }
}

fn workspace(profile: &std::path::Path) -> Workspace {
    let mut view = Workspace::empty();
    view.profile = profile.into();
    view.status.clear();
    view
}

#[test]
fn native_control_clearance_survives_minimum_zoom_in_workspace_and_settings() {
    let profile = tempfile::tempdir().unwrap();
    let mut rt = runtime(workspace(profile.path()), (1000., 720.));
    for percent in [50, 80, 100, 150, 200] {
        for settings in [false, true] {
            rt.state.zoom = crate::zoom::Zoom::restore(Some(&percent.to_string()));
            rt.state.settings = settings;
            rt.invalidate();
            rt.frame(1. / 60.);
            let (header, _) = rt
                .presented(if settings {
                    "settings-titlebar"
                } else {
                    "workspace-titlebar"
                })
                .unwrap_or_else(|| panic!("titlebar at zoom {percent}"));
            let (control, _) = rt
                .presented(if settings {
                    "settings-back"
                } else {
                    "sidebar-toggle"
                })
                .unwrap_or_else(|| panic!("first control at zoom {percent}"));
            assert!(header[3] >= 42., "zoom {percent}");
            assert!(control[0] - header[0] >= 96., "zoom {percent}");
            assert!(control[1] >= header[1], "zoom {percent}");
            assert!(
                control[1] + control[3] <= header[1] + header[3],
                "zoom {percent}"
            );
        }
    }
}

#[test]
fn global_zoom_scales_layout_with_composer_and_settings_focus_and_persists() {
    let profile = tempfile::tempdir().unwrap();
    let mut rt = runtime(workspace(profile.path()), (1400., 900.));
    rt.state.settings = true;
    rt.state
        .settings_state
        .fields
        .get_mut("search")
        .unwrap()
        .focus();
    rt.invalidate();
    rt.frame(1. / 60.);
    assert!(rt.state.settings_state.fields["search"].is_focused());
    let (narrow, _) = rt.presented("settings-navigation").unwrap();
    rt.key(command('='));
    rt.frame(1. / 60.);
    assert_eq!(rt.state.zoom.percent(), 110);
    rt.frame(1. / 60.);
    let (wide, _) = rt.presented("settings-navigation").unwrap();
    assert!((wide[2] - narrow[2] * 1.1).abs() < 1.);
    rt.key(command('-'));
    rt.frame(1. / 60.);
    assert_eq!(rt.state.zoom.percent(), 100);
    rt.key(command('='));
    rt.frame(1. / 60.);
    assert_eq!(rt.state.zoom.percent(), 110);
    assert_eq!(rt.state.settings_state.text("search"), "");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while crate::session::load(profile.path())
        .map(|s| s.zoom.percent())
        .unwrap_or(0)
        != 110
    {
        assert!(std::time::Instant::now() < deadline, "zoom persisted");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    rt.key(command('0'));
    rt.frame(1. / 60.);
    assert_eq!(rt.state.zoom.percent(), 100);
}

#[test]
fn refreshing_settings_preserves_cleared_and_edited_instructions() {
    let mut state = State::new();
    state.populate("instructions", "Saved instructions");
    assert_eq!(state.text("instructions"), "Saved instructions");
    state.set_text("instructions", "");
    state.populate("instructions", "Saved instructions");
    assert_eq!(state.text("instructions"), "");
    state.set_text("instructions", "Unsaved draft");
    state.populate("instructions", "Updated elsewhere");
    assert_eq!(state.text("instructions"), "Unsaved draft");
}

#[test]
fn settings_restores_input_focus_and_draft() {
    let profile = tempfile::tempdir().unwrap();
    let mut view = workspace(profile.path());
    view.conversations[0].input.set_content("unfinished");
    view.conversations[0].input.focus();
    view.set_settings(true);
    assert!(!view.conversations[0].input.is_focused());
    view.set_settings(false);
    assert!(view.conversations[0].input.is_focused());
    assert_eq!(view.conversations[0].input.content(), "unfinished");
}

#[test]
fn back_leaves_settings_however_many_pages_were_visited() {
    let profile = tempfile::tempdir().unwrap();
    let mut rt = runtime(workspace(profile.path()), (1200., 800.));
    rt.update(|s, _| s.set_settings(true));
    rt.frame(1. / 60.);
    for page in ["agents", "connections", "skills", "workspace", "general"] {
        rt.update(move |s, _| s.settings_page(page));
        rt.frame(1. / 60.);
        assert!(rt.presented(page).is_some(), "{page} is in the sidebar");
    }
    let (back, _) = rt.presented("settings-back").unwrap();
    let (x, y) = (back[0] + back[2] / 2., back[1] + back[3] / 2.);
    rt.pointer_move(x, y);
    rt.frame(1. / 60.);
    rt.pointer_down(x, y);
    rt.frame(1. / 60.);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert!(!rt.state.settings, "one press of Back leaves settings");
}

#[test]
fn clicking_a_project_under_an_account_starts_its_chats_there() {
    let profile = tempfile::tempdir().unwrap();
    let mut view = workspace(profile.path());
    view.projects[0].id = Some("aivre".into());
    view.projects[0].name = "Aivre".into();
    view.accounts = vec![inferay_core::provider_config::ProviderAccount {
        id: "claude-aivre".into(),
        kind: inferay_core::provider_config::WorkspaceAgentKind::Claude,
        name: "Aivre".into(),
        folder: "/tmp/claude-aivre".into(),
    }];
    view.default_config = inferay_core::provider_config::resolve(&json!({"agentKind": "claude"}));
    view.settings = true;
    view.settings_state.page = "agents";
    view.settings_state.data.insert(
        "accounts",
        json!({"accounts":[
            {"id":"","kind":"claude","name":"Claude","folder":"~/.claude","signedIn":true,"email":"me@example.com"},
            {"id":"claude-aivre","kind":"claude","name":"Aivre","folder":"/tmp/claude-aivre","signedIn":false}
        ]}),
    );
    let mut rt = runtime(view, (1200., 1600.));
    rt.frame(1. / 60.);
    let chip = "account-claude-aivre-project-aivre";
    let (x, y) = rt
        .find(chip)
        .expect("the Aivre account lists the Aivre project");
    rt.pointer_move(x, y);
    rt.frame(1. / 60.);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert_eq!(
        rt.state.project_accounts.get("aivre").map(String::as_str),
        Some("claude-aivre")
    );
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert!(
        !rt.state.project_accounts.contains_key("aivre"),
        "clicking again unassigns it"
    );
    // The default account lists the project too, and takes it back.
    rt.update(|s, _| s.set_project_account("aivre".into(), Some("claude-aivre".into())));
    rt.frame(1. / 60.);
    let (x, y) = rt
        .find("account--project-aivre")
        .expect("the default account lists every project");
    rt.pointer_move(x, y);
    rt.frame(1. / 60.);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1. / 60.);
    assert!(!rt.state.project_accounts.contains_key("aivre"));
}
