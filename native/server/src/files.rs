//! File access and directory discovery under the server's allowed roots.

use crate::unix_millis as now_millis;
use inferay_core::config::DEFAULT_SEARCH_FOLDERS;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::{ApiError, ServerState, api_error};
use crate::path_resolution::{is_within_directory, resolve_lexically};
use axum::http::StatusCode;
use serde::Serialize;
use walkdir::WalkDir;

const MAX_FILE_CONTENT_BYTES: u64 = 1024 * 1024;
const MAX_SEARCH_RESULTS: usize = 50;
const MAX_DIRECTORY_DEPTH: usize = 4;

#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProjectFileEntry {
    name: String,
    path: String,
    is_dir: bool,
    cwd: String,
    /// Characters of `path` the query matched, for highlighting.
    positions: Vec<usize>,
    #[serde(skip)]
    #[ts(skip)]
    pub(super) score: i64,
}

impl ServerState {
    /// Returns the selected pane's project first, then the other unique projects in its group.
    pub(super) async fn active_cwds(&self) -> Result<Vec<String>, ApiError> {
        let agent_state = self.agent_state_store.clone();
        let allowed_paths = self.allowed_paths.clone();
        tokio::task::spawn_blocking(move || {
            let paths = agent_state
                .lock()
                .map_err(|_| ApiError::from(String::from("agent state lock poisoned")))?
                .active_cwds()
                .map_err(ApiError::from)?;
            let mut seen = HashSet::new();
            let cwds: Vec<_> = paths
                .into_iter()
                .filter_map(|cwd| resolve_lexically(Path::new(&cwd)).ok())
                .filter(|cwd| allowed_paths.is_allowed_local_path(cwd) && seen.insert(cwd.clone()))
                .map(|cwd| cwd.to_string_lossy().into_owned())
                .collect();
            Ok(if cwds.is_empty() {
                vec![allowed_paths.project_root().to_string_lossy().into_owned()]
            } else {
                cwds
            })
        })
        .await
        .map_err(|error| ApiError::from(error.to_string()))?
    }

    pub(super) fn project_cwd(&self, cwd: &str) -> Result<PathBuf, ApiError> {
        if cwd.is_empty() {
            return Err(api_error(StatusCode::BAD_REQUEST, "Invalid directory"));
        }
        let cwd = resolve_lexically(Path::new(cwd))
            .map_err(|_| api_error(StatusCode::BAD_REQUEST, "Invalid directory"))?;
        self.allowed_paths
            .is_allowed_local_path(&cwd)
            .then_some(cwd)
            .ok_or(api_error(StatusCode::BAD_REQUEST, "Invalid directory"))
    }

    fn child(&self, cwd: &Path, path: &str) -> Result<PathBuf, ApiError> {
        let child = resolve_lexically(&cwd.join(path))
            .map_err(|_| api_error(StatusCode::FORBIDDEN, "Access denied"))?;
        if self.allowed_paths.is_allowed_local_path(&child) && is_within_directory(&child, cwd) {
            Ok(child)
        } else {
            Err(api_error(StatusCode::FORBIDDEN, "Access denied"))
        }
    }

    pub(super) async fn read_project_file(&self, cwd: &str, path: &str) -> super::ApiResult {
        let cwd = self.project_cwd(cwd)?;
        if path.is_empty() {
            return Err(api_error(StatusCode::BAD_REQUEST, "No path provided"));
        }
        let file = self.child(&cwd, path)?;
        let metadata = tokio::fs::metadata(&file).await.map_err(map_io_error)?;
        if !metadata.is_file() {
            return Err(api_error(StatusCode::BAD_REQUEST, "Not a file"));
        }
        if metadata.len() > MAX_FILE_CONTENT_BYTES {
            return Err(api_error(StatusCode::PAYLOAD_TOO_LARGE, "File too large"));
        }
        let bytes = tokio::fs::read(&file).await.map_err(map_io_error)?;
        let content = String::from_utf8_lossy(&bytes);
        let (table, table_error) =
            match inferay_core::table_preview::TablePreview::from_content(path, &content) {
                Ok(table) => (table, None),
                Err(error) => (None, Some(error)),
            };
        let (draft, draft_error) =
            match inferay_core::draft_preview::DraftPreview::from_content(path, &content) {
                Ok(draft) => (draft, None),
                Err(error) => (None, Some(error)),
            };
        Ok(serde_json::json!({
            "draft": draft,
            "draftError": draft_error,
            "content": content,
            "table": table,
            "tableError": table_error,
            "hash": crate::project_store::hash(&bytes),
            "cwd": cwd.to_string_lossy(),
            "path": file.strip_prefix(&cwd).unwrap_or(&file).to_string_lossy(),
        }))
    }
}

fn map_io_error(error: std::io::Error) -> ApiError {
    if error.kind() == std::io::ErrorKind::NotFound {
        api_error(StatusCode::NOT_FOUND, "File not found")
    } else {
        ApiError::from(error.to_string())
    }
}

type Listing = std::sync::Arc<std::sync::OnceLock<Vec<String>>>;
static LISTINGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, (std::time::Instant, Listing)>>,
> = std::sync::LazyLock::new(Default::default);

pub fn invalidate_file_listing(root: &Path) {
    LISTINGS.lock().unwrap().remove(root);
}

fn search_files_in_cwd(
    cwd: &Path,
    query: &str,
    limit: usize,
    cancelled: impl Fn() -> bool,
) -> Vec<ProjectFileEntry> {
    let cwd_string = cwd.to_string_lossy();
    // Concurrent requests for one repository share enumeration, never the query.
    let listing = {
        let mut entries = LISTINGS.lock().unwrap();
        entries.retain(|_, (created, _)| created.elapsed().as_secs() < 15);
        if entries.len() >= 16
            && !entries.contains_key(cwd)
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, v)| v.0)
                .map(|(k, _)| k.clone())
        {
            entries.remove(&oldest);
        }
        entries
            .entry(cwd.to_owned())
            .or_insert_with(|| (std::time::Instant::now(), Default::default()))
            .1
            .clone()
    };
    let paths = listing.get_or_init(|| {
        if let Ok(output) = inferay_native_diff::git_command()
            .arg("-C")
            .arg(cwd)
            .args(["ls-files", "-z", "-co", "--exclude-standard"])
            .output()
            && output.status.success()
            && !output.stdout.is_empty()
        {
            let mut seen = HashSet::new();
            return String::from_utf8_lossy(&output.stdout)
                .split_terminator('\0')
                .filter(|path| seen.insert(*path))
                .map(str::to_owned)
                .collect();
        }
        let paths = WalkDir::new(cwd)
            .min_depth(1)
            .max_depth(MAX_DIRECTORY_DEPTH + 1)
            .into_iter()
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                !name.starts_with('.')
                    && !matches!(name.as_ref(), "node_modules" | "build" | "dist")
            })
            .filter_map(Result::ok)
            .filter(|entry| !entry.file_type().is_dir())
            .map(|entry| {
                entry
                    .path()
                    .strip_prefix(cwd)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .into_owned()
            });
        paths.collect()
    });
    search_results(
        paths.iter().take_while(|_| !cancelled()),
        &cwd_string,
        query,
        limit,
    )
}

fn search_results<'a>(
    paths: impl Iterator<Item = &'a String>,
    cwd: &str,
    query: &str,
    limit: usize,
) -> Vec<ProjectFileEntry> {
    let tokens: Vec<Vec<char>> = query
        .split_whitespace()
        .map(|word| word.chars().map(fold).collect())
        .collect();
    let mut chars = Vec::new();
    let mut positions = Vec::new();
    let mut hits = Vec::with_capacity(limit);
    for path in paths {
        if limit == 0 {
            break;
        }
        if tokens.is_empty() {
            hits.push((400, vec![], path));
            if hits.len() == limit {
                break;
            }
            continue;
        }
        chars.clear();
        chars.extend(path.chars());
        let name = chars.iter().rposition(|&c| c == '/').map_or(0, |i| i + 1);
        let score = if let Some(score) = fuzzy(&tokens, &chars[name..], &mut positions) {
            for pos in &mut positions {
                *pos += name;
            }
            score + 400
        } else if name > 0
            && let Some(score) = fuzzy(&tokens, &chars, &mut positions)
        {
            score
        } else {
            continue;
        };
        let rank = (std::cmp::Reverse(score), path.len(), path);
        if hits.len() == limit
            && hits
                .last()
                .is_some_and(|(s, _, p): &(i64, Vec<usize>, &String)| {
                    (std::cmp::Reverse(*s), p.len(), *p) <= rank
                })
        {
            continue;
        }
        let index = hits.partition_point(|(s, _, p)| (std::cmp::Reverse(*s), p.len(), *p) < rank);
        if hits.len() == limit {
            hits.pop();
        }
        hits.insert(index, (score, positions.clone(), path));
    }
    hits.into_iter()
        .map(|(score, positions, path)| ProjectFileEntry {
            name: Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone()),
            path: path.clone(),
            is_dir: false,
            cwd: cwd.to_owned(),
            positions,
            score,
        })
        .collect()
}

fn fold(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// MonoCode's sequential fuzzy match: every query character in order, with
/// bonuses for consecutive runs, word starts and camelCase humps, and a
/// penalty for every character the query skipped.
fn fuzzy_token(token: &[char], text: &[char], positions: &mut Vec<usize>) -> Option<i64> {
    let start = positions.len();
    let (mut score, mut run) = (0, 0);
    for (i, &c) in text.iter().enumerate() {
        let Some(&wanted) = token.get(positions.len() - start) else {
            break;
        };
        if fold(c) != wanted {
            run = 0;
            continue;
        }
        run += 1;
        score += 1 + run * 4;
        if i == 0 || matches!(text[i - 1], '/' | '\\' | '-' | '_' | '.' | ' ') {
            score += 14;
        } else if c.is_uppercase() && !text[i - 1].is_uppercase() {
            score += 10;
        }
        positions.push(i);
    }
    (positions.len() - start == token.len()).then(|| score - (text.len() - token.len()) as i64)
}

/// Every whitespace-separated query word must match on its own.
fn fuzzy(tokens: &[Vec<char>], text: &[char], positions: &mut Vec<usize>) -> Option<i64> {
    positions.clear();
    let mut score = 0;
    for token in tokens {
        score += fuzzy_token(token, text, positions)?;
    }
    positions.sort_unstable();
    positions.dedup();
    Some(score)
}

const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
impl ServerState {
    pub(super) async fn store_image(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, ApiError> {
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(api_error(StatusCode::PAYLOAD_TOO_LARGE, "File too large"));
        }
        if !is_image_extension(name) {
            return Err(api_error(StatusCode::BAD_REQUEST, "Unsupported file type"));
        }
        tokio::fs::create_dir_all(&self.temp_dir).await?;
        let timestamp = now_millis();
        let safe_name = safe_upload_name(name);
        let path = self.temp_dir.join(format!("{timestamp}-{safe_name}"));
        tokio::fs::write(&path, bytes).await?;
        Ok(path)
    }
}

pub(crate) fn safe_upload_name(name: &str) -> String {
    name.encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') => {
                char::from(byte)
            }
            _ => '_',
        })
        .collect()
}

pub(crate) fn is_image_extension(path: &str) -> bool {
    let extension = path
        .rfind('.')
        .map(|index| path[index..].to_lowercase())
        .unwrap_or_else(|| path.to_lowercase());
    matches!(
        extension.as_str(),
        ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".bmp" | ".ico" | ".svg"
    )
}

pub(crate) fn image_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentDirectory {
    name: String,
    path: String,
    is_git_repo: bool,
}

#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DirectoryQuickPicks {
    quick_picks: Vec<AgentDirectory>,
    home: String,
}

pub(super) async fn get_agent_directories(
    state: &ServerState,
    request: axum::extract::Request,
) -> super::ApiResult {
    use super::query_value;
    use serde_json::json;
    let query = query_value(&request, "q").unwrap_or_default();
    let allowed_paths = state.allowed_paths.clone();
    let mut search_paths = state.configured_search_paths().await;
    tokio::task::spawn_blocking(move || {
        let home = allowed_paths.home_directory();
        if let Some(path) = query_value(&request, "path").filter(|path| !path.is_empty()) {
            let path = allowed_paths
                .resolve_allowed_local_path(path)
                .ok_or_else(|| {
                    api_error(StatusCode::FORBIDDEN, "Path is outside allowed local roots")
                })?;
            let parent = path
                .parent()
                .filter(|parent| *parent != path && allowed_paths.is_allowed_local_path(parent));
            return Ok(json!({
                "directories": agent_directories(&path, 1).collect::<Vec<_>>(),
                "parent": parent.map(|path| path.to_string_lossy())
            }));
        }
        if !query.is_empty() {
            search_paths.insert(0, home.to_path_buf());
            search_paths.push(allowed_paths.project_root().join("apps"));
            return Ok(json!({
                "directories": discover_directories(search_paths, Some(&query)),
                "parent": null
            }));
        }
        if query_value(&request, "quickPicks").as_deref() == Some("true") {
            return Ok(json!(DirectoryQuickPicks {
                quick_picks: discover_directories(search_paths, None),
                home: home.to_string_lossy().into_owned()
            }));
        }
        Ok(json!({
            "directories": agent_directories(home, 1).collect::<Vec<_>>(),
            "parent": null,
            "home": home.to_string_lossy()
        }))
    })
    .await
    .map_err(|error| ApiError::from(error.to_string()))?
}

impl ServerState {
    async fn configured_search_paths(&self) -> Vec<PathBuf> {
        let configured_search_folders = self
            .config_manager
            .lock()
            .await
            .search_folders()
            .unwrap_or_default();
        if configured_search_folders.is_empty() {
            return default_agent_search_paths(self.allowed_paths.home_directory());
        }
        configured_search_folders
            .iter()
            .filter_map(|folder| {
                let path = if let Some(relative) = folder.strip_prefix("~/") {
                    self.allowed_paths.home_directory().join(relative)
                } else {
                    resolve_lexically(Path::new(folder)).ok()?
                };
                self.allowed_paths
                    .is_allowed_local_path(&path)
                    .then_some(path)
            })
            .collect()
    }
}

fn default_agent_search_paths(home: &Path) -> Vec<PathBuf> {
    DEFAULT_SEARCH_FOLDERS
        .iter()
        .map(|folder| home.join(folder.trim_start_matches("~/")))
        .collect()
}

fn is_real_agent_folder(name: &str) -> bool {
    let lower = name.to_lowercase();
    ![".app", ".bundle", ".plugin", ".kext", ".framework"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

fn agent_directories(base: &Path, depth: usize) -> impl Iterator<Item = AgentDirectory> {
    WalkDir::new(base)
        .min_depth(1)
        .max_depth(depth)
        .sort_by(|a, b| {
            a.file_name()
                .to_string_lossy()
                .cmp(&b.file_name().to_string_lossy())
        })
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            entry.file_type().is_dir() && !name.starts_with('.') && is_real_agent_folder(&name)
        })
        .filter_map(Result::ok)
        .map(|entry| AgentDirectory {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path().to_string_lossy().into_owned(),
            is_git_repo: false,
        })
}

/// Folders that never hold a checkout but are expensive or protected to walk.
const UNSEARCHED_FOLDERS: &[&str] = &[
    "Library",
    "Applications",
    "Pictures",
    "Movies",
    "Music",
    "Public",
    "node_modules",
    "vendor",
    "target",
    "venv",
];
const MAX_SEARCH_DEPTH: usize = 3;
const MAX_SCANNED_ENTRIES: usize = 40_000;
const MAX_SCAN_TIME: std::time::Duration = std::time::Duration::from_millis(600);
const MAX_DIRECTORY_RESULTS: usize = 30;

/// Rank matching folders without retaining or reading timestamps for unrelated entries.
fn discover_directories(paths: Vec<PathBuf>, query: Option<&str>) -> Vec<AgentDirectory> {
    let query = query.map(str::to_lowercase);
    let mut results = Vec::new();
    for path in paths {
        let mut walker = WalkDir::new(path)
            .min_depth(1)
            .max_depth(MAX_SEARCH_DEPTH)
            .sort_by(|a, b| {
                a.file_name()
                    .to_string_lossy()
                    .cmp(&b.file_name().to_string_lossy())
            })
            .into_iter()
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                entry.file_type().is_dir()
                    && !name.starts_with('.')
                    && is_real_agent_folder(&name)
                    && !UNSEARCHED_FOLDERS.contains(&name.as_ref())
            });
        let deadline = std::time::Instant::now() + MAX_SCAN_TIME;
        for _ in 0..MAX_SCANNED_ENTRIES {
            let Some(entry) = walker.next() else { break };
            if std::time::Instant::now() > deadline {
                break;
            }
            let Ok(entry) = entry else { continue };
            let is_git_repo = entry.path().join(".git").exists();
            if is_git_repo {
                walker.skip_current_dir();
            }
            let (rank, modified) = if let Some(query) = &query {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                let rank = if name == *query {
                    0
                } else if name.starts_with(query) {
                    2
                } else if name.contains(query) {
                    4
                } else {
                    continue;
                };
                (rank + u8::from(!is_git_repo), UNIX_EPOCH)
            } else if is_git_repo {
                (
                    0,
                    entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .unwrap_or(UNIX_EPOCH),
                )
            } else {
                continue;
            };
            results.push((rank, std::cmp::Reverse(modified), entry, is_git_repo));
        }
    }
    results.sort_by_key(|(rank, modified, _, _)| (*rank, *modified));
    let mut seen = HashSet::new();
    results
        .into_iter()
        .filter(|(_, _, entry, _)| seen.insert(entry.path().to_path_buf()))
        .take(MAX_DIRECTORY_RESULTS)
        .map(|(_, _, entry, is_git_repo)| AgentDirectory {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path().to_string_lossy().into_owned(),
            is_git_repo,
        })
        .collect()
}

pub(super) async fn search_project_files(
    cwd: PathBuf,
    query: &str,
    limit: usize,
) -> Result<Vec<ProjectFileEntry>, ApiError> {
    let query = query.to_lowercase();
    let limit = limit.min(MAX_SEARCH_RESULTS);
    static SEARCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
    let permit = SEARCHES
        .acquire()
        .await
        .map_err(|e| ApiError::from(e.to_string()))?;
    let (send, receive) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if send.is_closed() {
            return;
        }
        let hits = search_files_in_cwd(&cwd, &query, limit, || send.is_closed());
        let _ = send.send(hits);
    });
    receive.await.map_err(|e| ApiError::from(e.to_string()))
}

/// Bound both the decoded bitmap and concurrent decoding, not just compressed bytes.
/// The original file remains the agent attachment; this is only its UI preview.
pub(super) async fn image_thumbnail(path: PathBuf) -> Result<Vec<u8>, String> {
    static DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let permit = DECODERS
        .acquire()
        .await
        .map_err(|error| error.to_string())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        use image::ImageDecoder;
        let mut reader = image::ImageReader::open(path)
            .map_err(|error| error.to_string())?
            .with_guessed_format()
            .map_err(|error| error.to_string())?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(256 * 1024 * 1024);
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        reader.limits(limits);
        let mut decoder = reader.into_decoder().map_err(|error| error.to_string())?;
        let orientation = decoder.orientation().map_err(|error| error.to_string())?;
        let bitmap =
            image::DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
        let mut thumbnail = bitmap.thumbnail(512.min(bitmap.width()), 512.min(bitmap.height()));
        drop(bitmap);
        thumbnail.apply_orientation(orientation);
        let mut bytes = std::io::Cursor::new(Vec::new());
        thumbnail
            .write_to(&mut bytes, image::ImageFormat::Png)
            .map_err(|error| error.to_string())?;
        Ok(bytes.into_inner())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(test)]
mod directory_tests {
    use super::*;

    #[test]
    fn file_search_ranks_subsequence_matches_by_name_first() {
        let paths = [
            "docs/quick-open.md",
            "src/workspace/quick_open.rs",
            "src/quiet/OpenPanel.tsx",
            "README.md",
            "qo/notes.txt",
        ]
        .map(str::to_owned);
        let ranked = search_results(paths.iter(), "/repo", "qopen", 10);
        let order: Vec<_> = ranked.iter().map(|entry| entry.path.as_str()).collect();
        assert_eq!(
            order,
            [
                "docs/quick-open.md",
                "src/workspace/quick_open.rs",
                "src/quiet/OpenPanel.tsx"
            ]
        );
        assert_eq!(ranked[1].positions, [14, 20, 21, 22, 23]);
        assert_eq!(
            search_results(paths.iter(), "/repo", "panel tsx", 10)[0].path,
            "src/quiet/OpenPanel.tsx"
        );
        // A folder-only match still counts, below any file-name match.
        let folder = search_results(paths.iter(), "/repo", "qonotes", 10);
        assert_eq!(folder[0].path, "qo/notes.txt");
        assert_eq!(folder[0].positions, [0, 1, 3, 4, 5, 6, 7]);
        assert_eq!(search_results(paths.iter(), "/repo", "", 2).len(), 2);
    }

    #[test]
    fn discovery_preserves_ranking_pruning_and_unique_results() {
        let root = tempfile::tempdir().unwrap();
        for path in [
            "a/needle/.git",
            "b/needle",
            "needle-prefix/.git",
            "needle-plain",
            "x-needle/.git",
            "x-needle-plain",
            "a/needle/needle-hidden",
            ".hidden/needle",
            "node_modules/needle",
            "App.app/needle",
            "deep/one/two/needle",
            "Library/needle",
        ] {
            std::fs::create_dir_all(root.path().join(path)).unwrap();
        }
        // Worktrees use a .git file rather than a directory.
        std::fs::write(root.path().join("needle-plain/.git"), "gitdir: elsewhere").unwrap();
        let paths = vec![root.path().to_path_buf(), root.path().to_path_buf()];
        let result = discover_directories(paths.clone(), Some("NEEDLE"));
        let relative: Vec<_> = result
            .iter()
            .map(|entry| {
                (
                    Path::new(&entry.path)
                        .strip_prefix(root.path())
                        .unwrap()
                        .to_str()
                        .unwrap(),
                    entry.is_git_repo,
                )
            })
            .collect();
        assert_eq!(
            relative,
            [
                ("a/needle", true),
                ("b/needle", false),
                ("needle-plain", true),
                ("needle-prefix", true),
                ("x-needle", true),
                ("x-needle-plain", false),
            ]
        );
        assert!(discover_directories(paths.clone(), Some("absent")).is_empty());
        for i in 0..40 {
            std::fs::create_dir(root.path().join(format!("item{i:02}"))).unwrap();
        }
        let result = discover_directories(paths, Some("item"));
        assert_eq!(result.len(), 30);
        assert_eq!(result.last().unwrap().name, "item29");
    }

    #[test]
    #[cfg(unix)]
    fn quick_picks_order_repositories_by_recency() {
        let root = tempfile::tempdir().unwrap();
        for (name, seconds) in [("older", 10), ("newer", 20)] {
            let directory = root.path().join(name);
            std::fs::create_dir_all(directory.join(".git")).unwrap();
            std::fs::File::open(directory)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new()
                        .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
                )
                .unwrap();
        }
        std::fs::create_dir(root.path().join("ordinary")).unwrap();
        let result = discover_directories(vec![root.path().to_path_buf(); 2], None);
        assert_eq!(
            result
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["newer", "older"]
        );
        assert!(result.iter().all(|entry| entry.is_git_repo));
    }
}

#[test]
#[ignore = "release workload for warm file search"]
fn benchmark_warm_file_search() {
    for count in [12_628, 100_000] {
        let files = (0..count)
            .map(|i| format!("apps/project-{i}/src/workspace/quick_open_{i}.rs"))
            .collect::<Vec<_>>();
        for query in ["qopen", "workspace", "nothing"] {
            let mut samples = vec![];
            for _ in 0..12 {
                let start = std::time::Instant::now();
                let results = search_results(files.iter(), "/repo", query, 20);
                samples.push(start.elapsed());
                assert_eq!(results.len(), if query == "nothing" { 0 } else { 20 });
            }
            samples.sort();
            eprintln!(
                "files={count} query={query} p50={:?} p95={:?}",
                samples[6], samples[11]
            );
        }
    }
}

#[test]
fn file_listing_is_shared_until_invalidation() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("first.txt"), "").unwrap();
    assert_eq!(
        search_files_in_cwd(root.path(), "first", 10, || false).len(),
        1
    );
    std::fs::write(root.path().join("second.txt"), "").unwrap();
    assert!(search_files_in_cwd(root.path(), "second", 10, || false).is_empty());
    invalidate_file_listing(root.path());
    assert_eq!(
        search_files_in_cwd(root.path(), "second", 10, || false).len(),
        1
    );
}
