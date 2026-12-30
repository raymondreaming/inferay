//! Compare committed trees or overlay local edits on HEAD. A dependency is a resolved static
//! import, re-export, Rust module declaration or local Cargo dependency, not a claim about execution order or runtime reachability.
use crate::git_exec::{command, run_git};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    io::{BufRead, BufReader, Read, Seek, Write},
    process::Stdio,
};

#[derive(Default, Serialize)]
pub struct Snapshot {
    pub files: BTreeMap<String, String>,
    pub edges: BTreeSet<(String, String)>,
    pub parsed: usize,
    pub unresolved: usize,
    pub skipped: usize,
}

#[derive(Serialize)]
pub struct Map {
    pub base: String,
    pub head: String,
    pub before: Snapshot,
    pub after: Snapshot,
}

type Imports = BTreeMap<(String, String), Option<Vec<String>>>;

fn parse_imports(path: &str, text: &str, key: (String, String), cache: &mut Imports) {
    if path.ends_with(".rs") {
        if let Ok(file) = syn::parse_file(text) {
            cache.insert(
                key,
                Some(
                    file.items
                        .into_iter()
                        .filter_map(|item| {
                            let syn::Item::Mod(module) = item else {
                                return None;
                            };
                            if module.content.is_some()
                                || module.attrs.iter().any(|attr| attr.path().is_ident("path"))
                            {
                                return None;
                            }
                            Some(format!("./{}", module.ident))
                        })
                        .collect(),
                ),
            );
        }
        return;
    }
    if path.ends_with("Cargo.toml") {
        if let Ok(manifest) = text.parse::<toml::Table>() {
            let deps = ["dependencies", "dev-dependencies", "build-dependencies"]
                .into_iter()
                .filter_map(|k| manifest.get(k)?.as_table())
                .flat_map(|table| table.values())
                .filter_map(|dep| dep.get("path")?.as_str())
                .filter(|p| !p.starts_with('/'))
                .map(|p| format!("./{p}/Cargo.toml"))
                .collect();
            cache.insert(key, Some(deps));
        }
        return;
    }
    let Ok(kind) = SourceType::from_path(path) else {
        return;
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, kind).parse();
    if parsed.diagnostics.is_empty() {
        cache.insert(
            key,
            Some(
                parsed
                    .module_record
                    .requested_modules
                    .keys()
                    .map(|k| k.to_string())
                    .collect(),
            ),
        );
    }
}

fn source(path: &str) -> bool {
    matches!(
        path.rsplit('.').next().unwrap_or(""),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "mts" | "cts" | "cjs" | "rs"
    ) || path.rsplit('/').next() == Some("Cargo.toml")
}

fn snapshot(cwd: &str, rev: &str, cache: &mut Imports) -> Result<Snapshot, String> {
    let mut out = Snapshot::default();
    if rev.is_empty() {
        return Ok(out);
    }
    let staged = rev == "INDEX";
    let tree = if staged {
        run_git(&["ls-files", "--stage", "-z"], cwd)
    } else {
        run_git(&["ls-tree", "-rzl", rev], cwd)
    }
    .ok_or("Cannot read Git tree")?;
    let mut queries = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut bytes = 0;
    let mut pending = vec![];
    for row in tree.split_terminator('\0') {
        let (meta, path) = row.split_once('\t').ok_or("Invalid tree record")?;
        let mut fields = meta.split_whitespace();
        if fields.next().is_none_or(|m| !m.starts_with("100")) {
            continue;
        }
        let hash = fields
            .nth(if staged { 0 } else { 1 })
            .ok_or("Missing blob")?;
        if staged && fields.next() != Some("0") {
            return Err("Resolve Git conflicts to map staged files".into());
        }
        out.files.insert(path.into(), hash.into());
        let ext = path.rsplit('.').next().unwrap_or("");
        if !source(path) {
            continue;
        }
        let key = (hash.to_owned(), ext.to_owned());
        if cache.contains_key(&key) {
            continue;
        }
        cache.insert(key.clone(), None);
        if !staged {
            let size = fields
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or("Missing size")?;
            if size > 8_000_000 || bytes + size > 256_000_000 {
                continue;
            }
            bytes += size;
        }
        writeln!(queries, "{hash}").map_err(|e| e.to_string())?;
        pending.push((key, path));
    }
    queries.rewind().map_err(|e| e.to_string())?;
    let mut child = command()
        .current_dir(cwd)
        .args(["cat-file", "--batch"])
        .stdin(queries)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let read = (|| -> std::io::Result<()> {
        let mut remaining = 256_000_000;
        for (key, path) in pending {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let size = header
                .trim_end()
                .strip_prefix(&format!("{} blob ", key.0))
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(|| std::io::Error::other("Git blob mismatch"))?;
            if size > 8_000_000 || size > remaining {
                std::io::copy(
                    &mut reader.by_ref().take(size as u64 + 1),
                    &mut std::io::sink(),
                )?;
                continue;
            }
            remaining -= size;
            let mut data = vec![0; size + 1];
            reader.read_exact(&mut data)?;
            let Ok(text) = std::str::from_utf8(&data[..size]) else {
                continue;
            };
            parse_imports(path, text, key, cache);
        }
        Ok(())
    })();
    drop(reader);
    if !child.wait().map_err(|e| e.to_string())?.success() {
        return Err("Cannot read Git blobs".into());
    }
    read.map_err(|e| e.to_string())?;
    resolve(&mut out, cache);
    Ok(out)
}

fn resolve(out: &mut Snapshot, cache: &Imports) {
    for (path, hash) in &out.files {
        let Some(imports) =
            cache.get(&(hash.clone(), path.rsplit('.').next().unwrap_or("").into()))
        else {
            continue;
        };
        let Some(imports) = imports else {
            out.skipped += 1;
            continue;
        };
        out.parsed += 1;
        for spec in imports.iter().filter(|s| s.starts_with('.')) {
            let mut parts: Vec<_> = path.split('/').collect();
            let file = parts.pop().unwrap();
            let rust = file.ends_with(".rs");
            if rust && !matches!(file, "lib.rs" | "main.rs" | "mod.rs") {
                parts.push(file.trim_end_matches(".rs"));
            }
            let mut valid = true;
            for segment in spec.split('/') {
                match segment {
                    "." | "" => (),
                    ".." => {
                        if parts.pop().is_none() {
                            valid = false
                        }
                    }
                    _ => parts.push(segment),
                }
            }
            let full = parts.join("/");
            let stem = full.strip_suffix(".js").unwrap_or(&full);
            let suffixes: &[&str] = if rust {
                &[".rs", "/mod.rs"]
            } else if file == "Cargo.toml" {
                &[""]
            } else {
                &[
                    "",
                    ".ts",
                    ".tsx",
                    ".js",
                    ".jsx",
                    "/index.ts",
                    "/index.tsx",
                    "/index.js",
                    "/index.jsx",
                ]
            };
            let target = suffixes
                .iter()
                .map(|suffix| {
                    if suffix.is_empty() {
                        full.clone()
                    } else {
                        format!("{stem}{suffix}")
                    }
                })
                .find(|p| valid && out.files.contains_key(p));
            if let Some(target) = target {
                out.edges.insert((path.clone(), target));
            } else {
                out.unresolved += 1
            }
        }
    }
}

// Git supplies the paths. Read regular files without staging anything or
// following links outside the checkout. Re-resolve unchanged importers too.
fn local(cwd: &str, base: String, cache: &mut Imports, fallback: bool) -> Result<Map, String> {
    let tracked = if base.is_empty() {
        run_git(&["ls-files", "--cached", "-z"], cwd)
    } else {
        run_git(
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "--no-ext-diff",
                "-z",
                &base,
                "--",
            ],
            cwd,
        )
    }
    .ok_or("Cannot list local changes")?;
    let extra = run_git(&["ls-files", "--others", "--exclude-standard", "-z"], cwd)
        .ok_or("Cannot list new files")?;
    if fallback && !base.is_empty() && tracked.is_empty() && extra.is_empty() {
        return compare(cwd, &base);
    }
    let before = snapshot(cwd, &base, cache)?;
    let mut after = Snapshot {
        files: before.files.clone(),
        ..Snapshot::default()
    };
    let root = std::fs::canonicalize(cwd).map_err(|e| e.to_string())?;
    let mut budget = 256_000_000;
    for path in tracked
        .split_terminator('\0')
        .chain(extra.split_terminator('\0'))
    {
        after.files.remove(path);
        if path.contains(char::REPLACEMENT_CHARACTER) {
            return Err("Cannot map a non-UTF-8 path".into());
        }
        let file = root.join(path);
        let meta = match file.symlink_metadata() {
            Ok(m) => m,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        if !meta.is_file() || file.canonicalize().map_err(|e| e.to_string())? != file {
            continue;
        }
        let mut hash = DefaultHasher::new();
        if meta.len() > 8_000_000 || meta.len() > budget || !source(path) {
            meta.len().hash(&mut hash);
            meta.modified().ok().hash(&mut hash);
            if source(path) {
                after.skipped += 1;
            }
        } else {
            let mut data = Vec::new();
            std::fs::File::open(file)
                .and_then(|f| f.take(8_000_001).read_to_end(&mut data))
                .map_err(|e| e.to_string())?;
            budget = budget.saturating_sub(data.len() as u64);
            data.hash(&mut hash);
            let key = (
                format!("local-{:016x}", hash.finish()),
                path.rsplit('.').next().unwrap_or("").to_owned(),
            );
            cache.insert(key.clone(), None);
            if let Ok(text) = std::str::from_utf8(&data) {
                parse_imports(path, text, key, cache);
            }
        }
        after
            .files
            .insert(path.into(), format!("local-{:016x}", hash.finish()));
    }
    resolve(&mut after, cache);
    let mut id = DefaultHasher::new();
    base.hash(&mut id);
    after.files.hash(&mut id);
    Ok(Map {
        base,
        head: format!("local-{:016x}", id.finish()),
        before,
        after,
    })
}

pub fn compare(cwd: &str, revision: &str) -> Result<Map, String> {
    if matches!(revision, "AUTO" | "LOCAL" | "INDEX") {
        let base = run_git(&["rev-parse", "--verify", "HEAD"], cwd)
            .or_else(|| run_git(&["symbolic-ref", "-q", "HEAD"], cwd).map(|_| String::new()))
            .ok_or("No readable commit")?;
        let base = base.trim().to_owned();
        let mut cache = Imports::new();
        if revision == "INDEX" {
            let before = snapshot(cwd, &base, &mut cache)?;
            let after = snapshot(cwd, "INDEX", &mut cache)?;
            let mut id = DefaultHasher::new();
            base.hash(&mut id);
            after.files.hash(&mut id);
            return Ok(Map {
                base,
                head: format!("staged-{:016x}", id.finish()),
                before,
                after,
            });
        }
        return local(cwd, base, &mut cache, revision == "AUTO");
    }
    if revision != "HEAD"
        && !(revision.len() >= 7 && revision.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err("Select a commit".into());
    }
    let lineage =
        run_git(&["rev-list", "--parents", "-1", revision], cwd).ok_or("No readable commit")?;
    let mut ids = lineage.split_whitespace();
    let head = ids.next().ok_or("No commit")?.to_owned();
    let base = ids.next().unwrap_or_default().to_owned();
    let mut cache = Imports::new();
    let after = snapshot(cwd, &head, &mut cache)?;
    let before = snapshot(cwd, &base, &mut cache)?;
    Ok(Map {
        base,
        head,
        before,
        after,
    })
}
