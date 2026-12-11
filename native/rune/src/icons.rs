use rune::Icon;

pub static ARROW_LEFT: Icon = Icon {
    name: "ArrowLeft",
    view: 24.0,
    body: include_str!("../assets/icons/ArrowLeft.svg"),
};
pub static BOOKMARK: Icon = Icon {
    name: "Bookmark",
    view: 24.0,
    body: include_str!("../assets/icons/Bookmark.svg"),
};
pub static CHECK: Icon = Icon {
    name: "Check",
    view: 24.0,
    body: include_str!("../assets/icons/Check.svg"),
};
pub static CHEVRON_DOWN: Icon = Icon {
    name: "ChevronDown",
    view: 24.0,
    body: include_str!("../assets/icons/ChevronDown.svg"),
};
pub static CHEVRON_RIGHT: Icon = Icon {
    name: "ChevronRight",
    view: 24.0,
    body: include_str!("../assets/icons/ChevronRight.svg"),
};
pub static COLLAPSE: Icon = Icon {
    name: "Collapse",
    view: 24.0,
    body: include_str!("../assets/icons/Collapse.svg"),
};
pub static COMMIT_GRAPH: Icon = Icon {
    name: "CommitGraph",
    view: 24.0,
    body: include_str!("../assets/icons/CommitGraph.svg"),
};
pub static COPY: Icon = Icon {
    name: "Copy",
    view: 24.0,
    body: include_str!("../assets/icons/Copy.svg"),
};
pub static DIFF_SPLIT: Icon = Icon {
    name: "DiffSplit",
    view: 24.0,
    body: include_str!("../assets/icons/DiffSplit.svg"),
};
pub static DIFF_UNIFIED: Icon = Icon {
    name: "DiffUnified",
    view: 24.0,
    body: include_str!("../assets/icons/DiffUnified.svg"),
};
pub static EXPAND: Icon = Icon {
    name: "Expand",
    view: 24.0,
    body: include_str!("../assets/icons/Expand.svg"),
};
pub static FILE_PATH: Icon = Icon {
    name: "FilePath",
    view: 24.0,
    body: include_str!("../assets/icons/FilePath.svg"),
};
pub static FILE_TREE: Icon = Icon {
    name: "FileTree",
    view: 24.0,
    body: include_str!("../assets/icons/FileTree.svg"),
};
pub static FOLDER: Icon = Icon {
    name: "Folder",
    view: 24.0,
    body: include_str!("../assets/icons/Folder.svg"),
};
pub static GIT_BRANCH: Icon = Icon {
    name: "GitBranch",
    view: 24.0,
    body: include_str!("../assets/icons/GitBranch.svg"),
};
pub static LAYOUT_GRID: Icon = Icon {
    name: "LayoutGrid",
    view: 24.0,
    body: include_str!("../assets/icons/LayoutGrid.svg"),
};
pub static MINUS: Icon = Icon {
    name: "Minus",
    view: 24.0,
    body: include_str!("../assets/icons/Minus.svg"),
};
pub static PANEL_LEFT: Icon = Icon {
    name: "PanelLeft",
    view: 24.0,
    body: include_str!("../assets/icons/PanelLeft.svg"),
};
pub static PENCIL: Icon = Icon {
    name: "Pencil",
    view: 24.0,
    body: include_str!("../assets/icons/Pencil.svg"),
};
pub static PLUS: Icon = Icon {
    name: "Plus",
    view: 24.0,
    body: include_str!("../assets/icons/Plus.svg"),
};
pub static RENAME: Icon = Icon {
    name: "Rename",
    view: 24.0,
    body: include_str!("../assets/icons/Rename.svg"),
};
pub static SEARCH: Icon = Icon {
    name: "Search",
    view: 24.0,
    body: include_str!("../assets/icons/Search.svg"),
};
pub static SEND: Icon = Icon {
    name: "Send",
    view: 24.0,
    body: include_str!("../assets/icons/Send.svg"),
};
pub static SETTINGS: Icon = Icon {
    name: "Settings",
    view: 24.0,
    body: include_str!("../assets/icons/Settings.svg"),
};
pub static SPARKLES: Icon = Icon {
    name: "Sparkles",
    view: 24.0,
    body: include_str!("../assets/icons/Sparkles.svg"),
};
pub static STOP: Icon = Icon {
    name: "Stop",
    view: 24.0,
    body: include_str!("../assets/icons/Stop.svg"),
};
pub static TRASH: Icon = Icon {
    name: "Trash",
    view: 24.0,
    body: include_str!("../assets/icons/Trash.svg"),
};
pub static WORKFLOW: Icon = Icon {
    name: "Workflow",
    view: 24.0,
    body: include_str!("../assets/icons/Workflow.svg"),
};
pub static WRENCH: Icon = Icon {
    name: "Wrench",
    view: 24.0,
    body: include_str!("../assets/icons/Wrench.svg"),
};
pub static X: Icon = Icon {
    name: "X",
    view: 24.0,
    body: include_str!("../assets/icons/X.svg"),
};
/// Provider marks keep their own colors; see `is_artwork`.
pub static CODEX: Icon = Icon {
    name: "codex",
    view: 37.0,
    body: include_str!("../assets/icons/codex.svg"),
};
pub static CLAUDE: Icon = Icon {
    name: "claude",
    view: 37.0,
    body: include_str!("../assets/icons/claude.svg"),
};
pub static GITHUB: Icon = Icon {
    name: "Github",
    view: 24.0,
    body: include_str!("../assets/icons/Github.svg"),
};
pub static LAPTOP: Icon = Icon {
    name: "Laptop",
    view: 24.0,
    body: include_str!("../assets/icons/Laptop.svg"),
};
pub static TREE: Icon = Icon {
    name: "Tree",
    view: 24.0,
    body: include_str!("../assets/icons/Tree.svg"),
};

macro_rules! file_types {
    ($($glyph:ident = $file:literal),* $(,)?) => {
        $(static $glyph: Icon = Icon::svg(
            $file,
            include_str!(concat!("../assets/icons/files/", $file, ".svg")),
        );)*
        static FILE_TYPES: &[&Icon] = &[$(&$glyph),*];
    };
}

// Material Icon Theme's file-type badges; see NOTICE.
file_types! {
    TYPESCRIPT = "typescript",
    REACT_TS = "react_ts",
    REACT = "react",
    JAVASCRIPT = "javascript",
    RUST = "rust",
    SWIFT = "swift",
    PYTHON = "python",
    GO = "go",
    JSON = "json",
    MARKDOWN = "markdown",
    CSS = "css",
    HTML = "html",
    YAML = "yaml",
    TOML = "toml",
    TEST_TS = "test-ts",
    TEST_JS = "test-js",
    IMAGE = "image",
    CONSOLE = "console",
    LOCK = "lock",
    FILE = "file",
    FOLDER_TYPE = "folder",
}

/// Brand and file-type artwork that draws in its own colors instead of the
/// interface ink.
pub fn is_artwork(glyph: &Icon) -> bool {
    [&CLAUDE, &CODEX]
        .into_iter()
        .chain(FILE_TYPES.iter().copied())
        .any(|artwork| std::ptr::eq(artwork, glyph))
}

/// The file-type icon for a file name or path; a trailing `/` names a folder.
pub fn file_icon(name: &str) -> &'static Icon {
    if name.ends_with('/') {
        return &FOLDER_TYPE;
    }
    let name = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    let test = name.contains(".test.") || name.contains(".spec.");
    if name.ends_with(".lock")
        || name.ends_with(".lockb")
        || name == "package-lock.json"
        || name == "pnpm-lock.yaml"
    {
        return &LOCK;
    }
    match extension {
        "ts" | "tsx" | "mts" | "cts" if test => &TEST_TS,
        "js" | "jsx" | "mjs" | "cjs" if test => &TEST_JS,
        "ts" | "mts" | "cts" => &TYPESCRIPT,
        "tsx" => &REACT_TS,
        "jsx" => &REACT,
        "js" | "mjs" | "cjs" => &JAVASCRIPT,
        "rs" => &RUST,
        "swift" => &SWIFT,
        "py" => &PYTHON,
        "go" => &GO,
        "json" | "jsonc" | "json5" => &JSON,
        "md" | "mdx" | "markdown" => &MARKDOWN,
        "css" | "scss" | "sass" | "less" => &CSS,
        "html" | "htm" => &HTML,
        "yml" | "yaml" => &YAML,
        "toml" => &TOML,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp" | "avif" => &IMAGE,
        "sh" | "bash" | "zsh" | "fish" => &CONSOLE,
        _ => &FILE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_map_to_their_type_badges() {
        for (name, icon) in [
            ("src/main.rs", "rust"),
            ("App.tsx", "react_ts"),
            ("index.ts", "typescript"),
            ("button.test.tsx", "test-ts"),
            ("util.spec.js", "test-js"),
            ("Cargo.lock", "lock"),
            ("package-lock.json", "lock"),
            ("package.json", "json"),
            ("README.md", "markdown"),
            ("ci.yml", "yaml"),
            ("Cargo.toml", "toml"),
            ("logo.PNG", "image"),
            ("install.sh", "console"),
            ("Makefile", "file"),
            ("src/", "folder"),
        ] {
            assert_eq!(file_icon(name).name, icon, "{name}");
        }
    }

    #[test]
    fn badges_and_marks_keep_their_colors_but_interface_icons_do_not() {
        assert!(is_artwork(file_icon("main.rs")));
        assert!(is_artwork(&CLAUDE));
        assert!(!is_artwork(&SEARCH));
        for glyph in FILE_TYPES {
            assert!(glyph.view_box().is_some(), "{}", glyph.name);
        }
    }
}
