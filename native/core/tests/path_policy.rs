use inferay_core::path_security::{
    AllowedPaths, is_safe_relative_path, is_within_directory, resolve_lexically,
};
use std::path::{Path, PathBuf};

fn base() -> PathBuf {
    PathBuf::from(if cfg!(windows) {
        r"C:\path-policy-fixture"
    } else {
        "/path-policy-fixture"
    })
}

#[test]
fn relative_paths_use_only_the_supplied_working_directory() {
    let base = base();
    assert_eq!(
        resolve_lexically(Path::new("repo/../home/file"), &base).unwrap(),
        base.join("home/file")
    );
    assert!(resolve_lexically(Path::new("file"), Path::new("relative-base")).is_err());
    assert_eq!(
        resolve_lexically(&base.join("file"), Path::new("")).unwrap(),
        base.join("file")
    );
    let allowed = AllowedPaths::new("repo", "home", &base).unwrap();
    assert_eq!(allowed.project_root(), base.join("repo"));
    assert!(allowed.is_allowed_local_path("repo/missing/file"));
    assert!(allowed.is_allowed_local_path("home/file"));
    assert!(!allowed.is_allowed_local_path("repo-other/file"));
    assert!(!allowed.is_allowed_local_path("repo/../../outside"));
}

#[test]
fn child_paths_cannot_escape_their_parent_or_use_ambient_resolution() {
    let base = base();
    let allowed = AllowedPaths::new("repo", "home", &base).unwrap();
    assert_eq!(
        allowed.resolve_allowed_child_path("repo", "src/file.rs"),
        Some(base.join("repo/src/file.rs"))
    );
    for path in [
        "",
        "..",
        "../file",
        "src/../../file",
        r"src\..\file",
        "file\0name",
    ] {
        assert!(!is_safe_relative_path(path));
        assert!(allowed.resolve_allowed_child_path("repo", path).is_none());
    }
    assert!(!is_within_directory("relative", &base));
    assert!(!is_within_directory(
        base.join("repo-other"),
        base.join("repo")
    ));
    assert!(is_within_directory(
        base.join("repo/./src/../file"),
        base.join("repo")
    ));
}

#[tear_pbt::test]
fn resolved_paths_never_leave_their_allowed_roots() {
    use std::path::Component;
    use tear_pbt::prelude::{r#gen as g, *};
    let segments = || {
        g::vec(
            g::constant_from([
                "repo",
                "home",
                "src",
                "repo-other",
                "..",
                ".",
                "",
                "...",
                "..\\x",
                " ",
            ]),
            0..=6,
        )
    };
    let root = g::constant_from([
        "",
        "repo/",
        "/path-policy-fixture/repo/",
        "/path-policy-fixture/",
        "/",
        "//",
    ]);
    let separator = g::constant_from(["/", "/", "\\"]);
    property(
        (
            root,
            segments(),
            segments(),
            separator,
            g::usize_range(0..=6),
        ),
        |cx, (root, directory, child, separator, detour)| {
            let base = base();
            let allowed = AllowedPaths::new("repo", "home", &base).unwrap();
            let roots = [base.join("repo"), base.join("home")];
            let lexical = |path: &Path| {
                path.components()
                    .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
            };
            let path = format!("{root}{}", directory.join(separator));
            let resolved = allowed.resolve_allowed_local_path(&path);
            cx.collect(if resolved.is_some() {
                "allowed"
            } else {
                "refused"
            });
            prop_assert_eq!(resolved.is_some(), allowed.is_allowed_local_path(&path));
            if let Some(resolved) = &resolved {
                prop_assert!(lexical(resolved), "{resolved:?} is not normalized");
                prop_assert!(roots.iter().any(|root| resolved.starts_with(root)));
            }
            let mut detoured = directory.clone();
            let at = detour.max(1).min(detoured.len());
            detoured.splice(at..at, ["src", "..", "."]);
            prop_assert_eq!(
                allowed.resolve_allowed_local_path(format!("{root}{}", detoured.join("/"))),
                allowed.resolve_allowed_local_path(format!("{root}{}", directory.join("/"))),
                "a detour through src/.. changed the resolution"
            );
            let child = child.join(separator);
            if let Some(file) = allowed.resolve_allowed_child_path(&path, &child) {
                cx.collect("child allowed");
                prop_assert!(lexical(&file), "{file:?} is not normalized");
                prop_assert!(file.starts_with(resolved.as_ref().unwrap()));
                prop_assert!(is_safe_relative_path(&child));
            }
        },
    )
    .check();
}
