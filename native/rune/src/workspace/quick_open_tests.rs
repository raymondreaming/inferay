use super::*;
use crate::backend::RUNTIME;
use crate::task::testing::{run_until, serial, view_runtime};
use rune::{Key, KeyEvent, Mods, Runtime};

fn frames(rt: &mut Runtime<Workspace>) {
    for _ in 0..3 {
        rt.frame(1. / 60.);
    }
}

fn key(rt: &mut Runtime<Workspace>, key: Key, mods: Mods) {
    rt.key(KeyEvent { key, mods });
    frames(rt);
}

fn click(rt: &mut Runtime<Workspace>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
    rt.pointer_move(x, y);
    rt.frame(1. / 60.);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    frames(rt);
}

fn texts(rt: &Runtime<Workspace>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

/// A repository the services may read: inside the source tree, where the
/// allowed paths reach, and a git checkout of its own.
fn repository() -> tempfile::TempDir {
    let parent = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    std::fs::create_dir_all(&parent).unwrap();
    let root = tempfile::Builder::new()
        .prefix("quick-open")
        .tempdir_in(parent)
        .unwrap();
    let git = |args: &[&str]| {
        assert!(
            inferay_native_diff::git_command()
                .current_dir(root.path())
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["init", "-q"]);
    std::fs::create_dir_all(root.path().join("src/workspace")).unwrap();
    for (path, content) in [
        (
            "src/workspace/quick_open.rs",
            "fn open() {}\nfn close() {}\nconst KEY: &str = \"⌘K\";\n",
        ),
        ("src/other.ts", "export const other = 1;\n"),
        ("README.md", "# Quick open\n"),
    ] {
        std::fs::write(root.path().join(path), content).unwrap();
    }
    root
}

#[test]
fn command_k_finds_a_file_and_opens_it_once_as_a_pane() {
    let _serial = serial();
    let profile = tempfile::tempdir().unwrap();
    let repository = repository();
    let root = repository.path().to_string_lossy().into_owned();
    let backend = RUNTIME
        .block_on(Backend::connect(profile.path().to_owned()))
        .unwrap();
    let mut view = Workspace::empty();
    view.status.clear();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend)));
    view.projects[0].repositories = vec![("app".into(), root.clone())];
    let mut rt = view_runtime(view, (1280., 820.));
    rt.on_key = Some(crate::on_key);
    frames(&mut rt);
    assert!(rt.find("sidebar-search").is_some());
    assert!(rt.find("quick-open").is_none());

    // ⌘K opens the palette with the project's files.
    key(
        &mut rt,
        Key::Command('k'),
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    assert!(rt.find("quick-open").is_some());
    run_until(&mut rt, |s| {
        s.quick_open.as_ref().is_some_and(|p| p.hits.len() == 3)
    });

    // Typing narrows the list to subsequence matches, best first.
    for c in "qopen".chars() {
        rt.key(Key::Text(c.to_string()).into());
    }
    frames(&mut rt);
    run_until(&mut rt, |s| {
        s.quick_open
            .as_ref()
            .is_some_and(|p| p.hits.len() == 1 && p.input.content() == "qopen")
    });
    frames(&mut rt);
    let hit = &rt.state.quick_open.as_ref().unwrap().hits[0];
    assert_eq!(hit.path, "src/workspace/quick_open.rs");
    assert!(texts(&rt).iter().any(|t| t == "quick_open.rs"));
    assert!(texts(&rt).iter().any(|t| t == "src/workspace"));

    // Enter opens it as a pane that shows the file's lines.
    key(&mut rt, Key::Enter, Mods::default());
    assert!(rt.state.quick_open.is_none());
    assert_eq!(rt.state.files.len(), 1);
    run_until(&mut rt, |s| s.files[0].text.is_some());
    frames(&mut rt);
    assert!(rt.find("file-pane-0").is_some());
    assert!(rt.find("chat-pane-0").is_some(), "the chat stays beside it");
    let shown = texts(&rt);
    for line in ["fn open() {}", "fn close() {}", "const KEY: &str = \"⌘K\";"] {
        assert!(shown.iter().any(|t| t == line), "{line} in {shown:?}");
    }
    assert!(
        shown.iter().any(|t| t == "src/workspace/"),
        "the header shows the folder path"
    );

    // Opening the same file again focuses the pane instead of adding another.
    click(&mut rt, "sidebar-search");
    assert!(rt.find("quick-open").is_some());
    for c in "quick_open".chars() {
        rt.key(Key::Text(c.to_string()).into());
    }
    frames(&mut rt);
    run_until(&mut rt, |s| {
        s.quick_open
            .as_ref()
            .is_some_and(|p| p.task.is_none() && p.input.content() == "quick_open")
    });
    frames(&mut rt);
    click(&mut rt, "quick-open-0");
    frames(&mut rt);
    assert!(rt.state.quick_open.is_none());
    assert_eq!(rt.state.files.len(), 1);
    assert_eq!(rt.presented_focus_key(), Some("file-lines-0"));

    // The close button removes the pane.
    click(&mut rt, "close-file-0");
    assert!(rt.state.files.is_empty());
    assert!(rt.find("file-pane-0").is_none());
}

#[test]
fn palette_arrows_move_the_selection_and_escape_closes_it() {
    let _serial = serial();
    let profile = tempfile::tempdir().unwrap();
    let repository = repository();
    let backend = RUNTIME
        .block_on(Backend::connect(profile.path().to_owned()))
        .unwrap();
    let mut view = Workspace::empty();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend)));
    view.projects[0].repositories = vec![(
        "app".into(),
        repository.path().to_string_lossy().into_owned(),
    )];
    view.conversations[0].input.focus();
    let mut rt = view_runtime(view, (1280., 820.));
    rt.on_key = Some(crate::on_key);
    frames(&mut rt);
    // ⌘K works from a focused message box too.
    key(
        &mut rt,
        Key::Command('k'),
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    run_until(&mut rt, |s| {
        s.quick_open.as_ref().is_some_and(|p| p.hits.len() == 3)
    });
    frames(&mut rt);
    let selected = |rt: &Runtime<Workspace>| rt.state.quick_open.as_ref().unwrap().selected;
    key(&mut rt, Key::Down, Mods::default());
    key(&mut rt, Key::Down, Mods::default());
    assert_eq!(selected(&rt), 2);
    key(&mut rt, Key::Down, Mods::default());
    assert_eq!(selected(&rt), 0, "the selection wraps");
    key(&mut rt, Key::Up, Mods::default());
    assert_eq!(selected(&rt), 2);
    key(&mut rt, Key::Escape, Mods::default());
    assert!(rt.state.quick_open.is_none());
    assert!(rt.find("quick-open").is_none());
    assert!(rt.state.files.is_empty());
}

#[test]
fn file_panes_reopen_from_the_saved_dock_layout() {
    let mut view = Workspace::empty();
    view.projects[0].repositories = vec![
        ("app".into(), "/work/app".into()),
        ("lib".into(), "/work/app-lib".into()),
    ];
    view.projects[0].dock = serde_json::json!({"tree":{
        "type":"split","direction":"horizontal","ratio":0.5,
        "first":{"type":"panel","id":"draft-0"},
        "second":{"type":"split","direction":"vertical","ratio":0.5,
            "first":{"type":"panel","id":"file:/work/app-lib/src/lib.rs"},
            "second":{"type":"panel","id":"file:/elsewhere/gone.rs"}}
    },"preset":["grid",3]});
    view.restore_file_panes();
    assert_eq!(
        view.files.len(),
        1,
        "a file outside the project stays closed"
    );
    assert_eq!(view.files[0].root, "/work/app-lib");
    assert_eq!(view.files[0].path, "src/lib.rs");
    assert_eq!(
        view.pane_ids(),
        ["draft-0", "file:/work/app-lib/src/lib.rs"]
    );
}

#[test]
fn opening_and_closing_files_saves_the_dock_layout() {
    let _serial = serial();
    let profile = tempfile::tempdir().unwrap();
    let repository = repository();
    let root = repository.path().to_string_lossy().into_owned();
    let backend = RUNTIME
        .block_on(Backend::connect(profile.path().to_owned()))
        .unwrap();
    let services = backend.clone();
    let mut view = Workspace::empty();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend)));
    view.projects[0].repositories = vec![("app".into(), root.clone())];
    view.projects[0].dock_workspace = Some(("files-layout".into(), "files-layout".into()));
    let mut rt = view_runtime(view, (1280., 820.));
    let id = format!("file:{root}/README.md");
    let saved = |rt: &mut Runtime<Workspace>| {
        crate::task::testing::run_until_idle(rt);
        let stored = RUNTIME
            .block_on(services.request(
                reqwest::Method::GET,
                "/api/client-storage?key=native-workspace-dock:files-layout",
                None,
            ))
            .unwrap();
        stored["entries"]["native-workspace-dock:files-layout"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    rt.update(|s, tx| s.open_file(root.clone(), "README.md".into(), tx));
    assert!(saved(&mut rt).contains(&id));
    rt.update(|s, _| s.close_file(0));
    assert!(!saved(&mut rt).contains(&id));
}

#[test]
fn long_lines_scroll_sideways_instead_of_being_cut_off() {
    let _serial = serial();
    let profile = tempfile::tempdir().unwrap();
    let repository = repository();
    let root = repository.path().to_string_lossy().into_owned();
    std::fs::write(
        repository.path().join("wide.rs"),
        format!("let x = \"{}\";\n", "w".repeat(400)),
    )
    .unwrap();
    let backend = RUNTIME
        .block_on(Backend::connect(profile.path().to_owned()))
        .unwrap();
    let mut view = Workspace::empty();
    view.status.clear();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend)));
    view.projects[0].repositories = vec![("app".into(), root.clone())];
    let mut rt = view_runtime(view, (1280., 820.));
    frames(&mut rt);
    rt.update(move |s, tx| s.open_file(root.clone(), "wide.rs".into(), tx));
    run_until(&mut rt, |s| {
        s.files.first().is_some_and(|file| file.text.is_some())
    });
    frames(&mut rt);
    let (pane, _) = rt.presented("file-scroll-x-0").unwrap();
    let (code, _) = rt.presented("file-code-0").unwrap();
    assert!(
        code[2] > pane[2] * 1.5,
        "the code is wider than its pane: {code:?} {pane:?}"
    );
}

#[test]
fn external_file_changes_refresh_status_without_reopening_the_repository() {
    let _serial = serial();
    let repo = repository();
    let path = repo
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut view = Workspace::empty();
    view.projects[0].repositories = vec![("test".into(), path.clone())];
    view.refresh_repository_stats();
    let mut rt = crate::task::testing::runtime(view);
    run_until(&mut rt, |s| s.repository_stats.contains_key(&path));
    let before = rt.state.repository_stats[&path].files;
    std::fs::write(repo.path().join("added.txt"), "file").unwrap();
    run_until(&mut rt, |s| s.repository_stats[&path].files == before + 1);
}
