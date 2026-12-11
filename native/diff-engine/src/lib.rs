mod prepared_diff;
pub use prepared_diff::{
    LineTextSegment, MinimapSegment, PreparedEditDiff, PreparedEditLine, SequentialEdit,
    change_ranges, minimap_segments, prepare_conflict_lines, prepare_edit_diff,
};
mod git_exec;
mod remote;
pub use remote::fetch_git_remotes_if_due;
mod worktree_index;
use worktree_index::WorktreeIndex;
mod graph_semantics;
mod path_access;
#[cfg(test)]
mod pull_tests;

use git_exec::{run_git, run_git_timed};
use inferay_core::path_security::{AllowedPaths, is_safe_relative_path};
use inferay_core::url_encode;
use path_access::resolve_real_allowed_local_path;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
#[cfg(test)]
use std::process::Command;
use std::time::Duration;

// Keep color identities distinct through GitKraken's full ten-lane palette
// before cycling. The renderer owns the actual color values.
const GRAPH_LANE_COUNT: usize = 10;

pub use git_exec::{command as git_command, with_git_deadline};
pub(crate) use git_exec::{git_failure, remaining_git_time};
pub use inferay_core::repository::*;

#[derive(Clone, Copy)]
enum DiffOperation {
    Removed(usize),
    Unchanged(usize, usize),
    Added(usize),
}

fn diff_operations<T: PartialEq>(old_lines: &[T], new_lines: &[T]) -> Vec<DiffOperation> {
    // Trim unchanged boundaries before allocating a bounded comparison table.
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let (mut old_end, mut new_end) = (old_lines.len(), new_lines.len());
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }
    let (m, n) = (old_end - prefix, new_end - prefix);
    let mut diff_ops = Vec::with_capacity(old_lines.len() + new_lines.len());
    for i in 0..prefix {
        diff_ops.push(DiffOperation::Unchanged(i, i));
    }
    if m == 0 || n == 0 || (m + 1).saturating_mul(n + 1) > 1_000_000 {
        for i in prefix..old_end {
            diff_ops.push(DiffOperation::Removed(i));
        }
        for j in prefix..new_end {
            diff_ops.push(DiffOperation::Added(j));
        }
    } else {
        let width = n + 1;
        let mut dp = vec![0u32; (m + 1) * width];
        for i in 1..=m {
            for j in 1..=n {
                dp[i * width + j] = if old_lines[prefix + i - 1] == new_lines[prefix + j - 1] {
                    dp[(i - 1) * width + j - 1] + 1
                } else {
                    dp[(i - 1) * width + j].max(dp[i * width + j - 1])
                };
            }
        }
        let middle = diff_ops.len();
        let (mut i, mut j) = (m, n);
        while i > 0 || j > 0 {
            if i > 0 && j > 0 && old_lines[prefix + i - 1] == new_lines[prefix + j - 1] {
                diff_ops.push(DiffOperation::Unchanged(prefix + i - 1, prefix + j - 1));
                i -= 1;
                j -= 1;
            } else if j > 0 && (i == 0 || dp[i * width + j - 1] >= dp[(i - 1) * width + j]) {
                diff_ops.push(DiffOperation::Added(prefix + j - 1));
                j -= 1;
            } else {
                diff_ops.push(DiffOperation::Removed(prefix + i - 1));
                i -= 1;
            }
        }
        diff_ops[middle..].reverse();
    }
    for (i, j) in (old_end..old_lines.len()).zip(new_end..new_lines.len()) {
        diff_ops.push(DiffOperation::Unchanged(i, j));
    }

    diff_ops
}

const MAX_UNTRACKED_FILE_BYTES: u64 = 8 * 1024 * 1024;
// Bound retained source rows/bytes; the UI mounts only its visible window.
const MAX_RENDERED_DIFF_LINES: usize = 100_000;
const MAX_DIFF_TEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_RENDERED_LINE_CHARS: usize = 8_000;

fn is_untracked_git_file(cwd: &str, file_path: &str) -> bool {
    run_git_timed(
        &[
            "--literal-pathspecs",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            file_path,
        ],
        cwd,
        Duration::from_secs(2),
    )
    .is_some_and(|status| status.lines().any(|line| line.starts_with("?? ")))
}

fn get_raw_git_patch(cwd: &str, file_path: &str, staged: bool) -> (String, Option<String>) {
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
    ];
    if staged {
        args.push("--cached");
    }
    args.extend(["--binary", "--find-renames", "--", file_path]);
    let patch = run_git_timed(&args, cwd, Duration::from_secs(5)).unwrap_or_default();
    if !(patch.lines().any(|line| line.starts_with("new file mode "))
        || patch.is_empty() && !staged && is_untracked_git_file(cwd, file_path))
    {
        return (patch, None);
    }
    let original_path = git_status(cwd, false).and_then(|status| {
        status
            .files
            .into_iter()
            .find(|file| file.staged == staged && file.path == file_path)
            .and_then(|file| file.original_path)
    });
    let Some(original) = original_path.as_deref() else {
        return (patch, None);
    };
    args.pop();
    args.extend([original, file_path]);
    let rename_patch = if !staged && is_untracked_git_file(cwd, file_path) {
        WorktreeIndex::prepare(cwd, Some(&[file_path]))
            .and_then(|snapshot| snapshot.git(cwd, &args))
    } else {
        run_git_timed(&args, cwd, Duration::from_secs(5))
    };
    (
        rename_patch
            .filter(|patch| !patch.is_empty())
            .unwrap_or(patch),
        original_path,
    )
}

fn create_untracked_patch(file_path: &str, content: &str) -> String {
    let lines = content_lines(content);
    let count = lines.clone().count();
    let mut output = format!(
        "diff --git a/{file_path} b/{file_path}\nnew file mode 100644\n--- /dev/null\n+++ b/{file_path}\n"
    );
    if count > 0 {
        output.reserve(content.len() + count + 64);
        output.push_str(&format!("@@ -0,0 +1,{count} @@\n"));
        for line in lines {
            output.push('+');
            output.push_str(line);
            output.push('\n');
        }
        if !content.ends_with('\n') {
            output.push_str("\\ No newline at end of file\n");
        }
    }
    output
}

fn has_merge_conflict_markers(content: &str) -> bool {
    content.contains("<<<<<<< ") && content.contains("\n=======") && content.contains("\n>>>>>>> ")
}

fn worktree_image(path: &Path) -> String {
    format!("/api/file?path={}", url_encode(&path.to_string_lossy()))
}

fn blob_image(cwd: &str, revision: &str, path: &str) -> String {
    format!(
        "/api/git/image?cwd={}&rev={}&file={}",
        url_encode(cwd),
        url_encode(revision),
        url_encode(path)
    )
}

fn is_image_file(file_path: &str) -> bool {
    Path::new(file_path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp"
            )
        })
}

fn too_large_diff(message: &str, is_new: bool) -> GitHunkDiff {
    GitHunkDiff {
        new_lines: vec![GitDiffLine {
            number: Some(1),
            content: message.to_string(),
            line_type: GitDiffLineType::Context,
        }],
        is_new,
        ..Default::default()
    }
}

fn content_lines(content: &str) -> std::str::SplitTerminator<'_, char> {
    // A final newline terminates the last Git line; it does not add an empty row.
    content.split_terminator('\n')
}

#[derive(Clone, Copy)]
struct DiffRange {
    start: usize,
    end: usize,
}

fn parse_hunk_range(value: &str) -> Option<(usize, usize)> {
    let value = value.trim_start_matches(['-', '+']);
    let (start, count) = value.split_once(',').unwrap_or((value, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

fn ordered_range_contains(ranges: &[DiffRange], cursor: &mut usize, line: usize) -> bool {
    while ranges.get(*cursor).is_some_and(|range| range.end < line) {
        *cursor += 1;
    }
    ranges
        .get(*cursor)
        .is_some_and(|range| line >= range.start && line <= range.end)
}

fn push_changed_line(ranges: &mut Vec<DiffRange>, line: usize) {
    if let Some(last) = ranges.last_mut() {
        if line == last.end.saturating_add(1) {
            last.end = line;
            return;
        }
    }
    ranges.push(DiffRange {
        start: line,
        end: line,
    });
}

fn parse_changed_ranges(diff_text: &str) -> (Vec<DiffRange>, Vec<DiffRange>) {
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let mut old_line = 0usize;
    let mut new_line = 0usize;
    let mut in_hunk = false;

    for line in diff_text.lines() {
        if line.starts_with("@@") {
            let Some(rest) = line.strip_prefix("@@ ") else {
                in_hunk = false;
                continue;
            };
            let mut parts = rest.split_whitespace();
            let (Some(old), Some(new)) = (parts.next(), parts.next()) else {
                in_hunk = false;
                continue;
            };
            let (Some((old_start, _)), Some((new_start, _))) =
                (parse_hunk_range(old), parse_hunk_range(new))
            else {
                in_hunk = false;
                continue;
            };
            old_line = old_start;
            new_line = new_start;
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.starts_with('-') {
            push_changed_line(&mut removed, old_line);
            old_line += 1;
        } else if line.starts_with('+') {
            push_changed_line(&mut added, new_line);
            new_line += 1;
        } else if line.starts_with(' ') {
            old_line += 1;
            new_line += 1;
        }
    }

    (removed, added)
}

fn build_hunk_diff_from_versions(
    raw_patch: String,
    old_content: &str,
    new_content: &str,
    is_new: bool,
    is_deleted: bool,
    merge_conflict_content: Option<String>,
) -> GitHunkDiff {
    if raw_patch.contains("GIT binary patch") || raw_patch.contains("Binary files ") {
        return GitHunkDiff {
            is_binary: true,
            is_new,
            raw_patch: Some(raw_patch),
            ..Default::default()
        };
    }

    if old_content.len().saturating_add(new_content.len()) > MAX_DIFF_TEXT_BYTES {
        let mut result = too_large_diff(
            "Diff too large: text exceeds the 8 MiB preview limit",
            is_new,
        );
        result.raw_patch = Some(raw_patch);
        return result;
    }
    if content_lines(old_content)
        .take(MAX_RENDERED_DIFF_LINES + 1)
        .count()
        + content_lines(new_content)
            .take(MAX_RENDERED_DIFF_LINES + 1)
            .count()
        > MAX_RENDERED_DIFF_LINES
    {
        let mut result = too_large_diff(
            "Diff too large: preview exceeds 100,000 source lines",
            is_new,
        );
        result.raw_patch = Some(raw_patch);
        return result;
    }

    let old_file_lines: Vec<_> = content_lines(old_content).collect();
    let new_file_lines: Vec<_> = content_lines(new_content).collect();
    let old_file_lines = if is_new && !is_deleted {
        Vec::new()
    } else {
        old_file_lines
    };
    let new_file_lines = if is_deleted {
        Vec::new()
    } else {
        new_file_lines
    };

    let (removed_ranges, added_ranges) = parse_changed_ranges(&raw_patch);
    let mut old_lines = Vec::new();
    let mut new_lines = Vec::new();
    let mut old_index = 0usize;
    let mut new_index = 0usize;
    let mut removed_range_cursor = 0usize;
    let mut added_range_cursor = 0usize;

    while old_index < old_file_lines.len() || new_index < new_file_lines.len() {
        let old_number = old_index + 1;
        let new_number = new_index + 1;
        let old_removed = old_index < old_file_lines.len()
            && ordered_range_contains(&removed_ranges, &mut removed_range_cursor, old_number);
        let new_added = new_index < new_file_lines.len()
            && ordered_range_contains(&added_ranges, &mut added_range_cursor, new_number);
        let removed = old_removed || new_index == new_file_lines.len();
        let added = new_added || old_index == old_file_lines.len();
        let take_old = old_index < old_file_lines.len() && (removed || !added);
        let take_new = new_index < new_file_lines.len() && (added || !removed);
        let line = |source: &[&str], index: usize, take: bool, changed, change_type| GitDiffLine {
            number: take.then_some(index + 1),
            content: if take {
                let text = source[index];
                match text.char_indices().nth(MAX_RENDERED_LINE_CHARS) {
                    Some((end, _)) => format!("{} … [line preview truncated]", &text[..end]),
                    None => text.to_owned(),
                }
            } else {
                String::new()
            },
            line_type: if !take {
                GitDiffLineType::Spacer
            } else if changed {
                change_type
            } else {
                GitDiffLineType::Context
            },
        };
        if !is_new || is_deleted {
            old_lines.push(line(
                &old_file_lines,
                old_index,
                take_old,
                removed,
                GitDiffLineType::Remove,
            ));
        }
        new_lines.push(line(
            &new_file_lines,
            new_index,
            take_new,
            added,
            GitDiffLineType::Add,
        ));
        old_index += usize::from(take_old);
        new_index += usize::from(take_new);
    }

    GitHunkDiff {
        old_lines,
        new_lines,
        is_new: is_new && !is_deleted,
        raw_patch: Some(raw_patch),
        merge_conflict_content: if is_deleted {
            None
        } else {
            merge_conflict_content
        },
        ..Default::default()
    }
}

fn patch_header_path(raw_patch: &str, prefix: &str) -> Option<String> {
    raw_patch.lines().find_map(|line| {
        let value = line.strip_prefix(prefix)?.trim();
        (value != "/dev/null").then(|| {
            value
                .strip_prefix("a/")
                .or_else(|| value.strip_prefix("b/"))
                .unwrap_or(value)
                .to_string()
        })
    })
}

pub fn git_blob_bytes(cwd: &str, revision: &str, path: &str) -> Result<Vec<u8>, String> {
    git_exec::run_git_bytes(
        &["show", "--no-textconv", &format!("{revision}:{path}")],
        cwd,
        Duration::from_secs(5),
    )
}

fn git_file_content(cwd: &str, revision: &str, path: &str) -> Option<String> {
    run_git_timed(
        &["show", &format!("{revision}:{path}")],
        cwd,
        Duration::from_secs(5),
    )
}

fn get_git_revision_hunk_diff(
    cwd: &str,
    old_revision: Option<&str>,
    new_revision: &str,
    file_path: &str,
    review: bool,
) -> Option<GitHunkDiff> {
    let mut args = match old_revision {
        Some(_) => vec!["diff"],
        None => vec!["show", "--format=", "--root"],
    };
    args.extend([
        "--no-ext-diff",
        "--no-textconv",
        "--binary",
        "--find-renames",
    ]);
    args.extend(old_revision);
    args.extend([new_revision, "--", file_path]);
    let text = !is_image_file(file_path);
    let (raw_patch, old_guess, new_guess) = std::thread::scope(|scope| {
        let deadline = git_exec::current_git_deadline();
        let old = scope.spawn(move || {
            git_exec::with_git_deadline_until(deadline, || {
                old_revision
                    .filter(|_| text)
                    .and_then(|revision| git_file_content(cwd, revision, file_path))
            })
        });
        let new = scope.spawn(move || {
            git_exec::with_git_deadline_until(deadline, || {
                text.then(|| git_file_content(cwd, new_revision, file_path))
                    .flatten()
            })
        });
        (
            run_git_timed(&args, cwd, Duration::from_secs(5)),
            old.join().expect("Git blob worker panicked"),
            new.join().expect("Git blob worker panicked"),
        )
    });
    let raw_patch = raw_patch?;
    if raw_patch.trim().is_empty() {
        return None;
    }
    let old_path = patch_header_path(&raw_patch, "--- ").unwrap_or_else(|| file_path.to_string());
    let new_path = patch_header_path(&raw_patch, "+++ ").unwrap_or_else(|| file_path.to_string());
    let is_new = raw_patch.lines().any(|line| line == "--- /dev/null");
    let is_deleted = raw_patch.lines().any(|line| line == "+++ /dev/null");
    if is_image_file(file_path) {
        return Some(GitHunkDiff {
            is_binary: true,
            is_new,
            is_image: Some(true),
            old_image: old_revision
                .filter(|_| !is_new)
                .map(|revision| blob_image(cwd, revision, &old_path)),
            new_image: (!is_deleted).then(|| blob_image(cwd, new_revision, &new_path)),
            raw_patch: Some(raw_patch),
            ..Default::default()
        });
    }
    let old_content = old_revision
        .filter(|_| !is_new)
        .and_then(|revision| {
            if old_path == file_path {
                old_guess
            } else {
                git_file_content(cwd, revision, &old_path)
            }
        })
        .unwrap_or_default();
    let new_content = if is_deleted {
        String::new()
    } else if new_path == file_path {
        new_guess.unwrap_or_default()
    } else {
        git_file_content(cwd, new_revision, &new_path).unwrap_or_default()
    };
    let diff = build_hunk_diff_from_versions(
        raw_patch,
        &old_content,
        &new_content,
        is_new,
        is_deleted,
        None,
    );
    Some(if review {
        compact_git_hunk_diff(diff)
    } else {
        diff
    })
}

pub fn get_git_comparison_hunk_diff(
    cwd: &str,
    from_hash: &str,
    to_hash: &str,
    file_path: &str,
    review: bool,
) -> Option<GitHunkDiff> {
    if from_hash == to_hash
        || !is_safe_relative_path(file_path)
        || !valid_commit_target(cwd, from_hash)
        || !valid_commit_target(cwd, to_hash)
    {
        return None;
    }
    get_git_revision_hunk_diff(cwd, Some(from_hash), to_hash, file_path, review)
}

pub fn get_git_worktree_comparison_hunk_diff(
    allowed_paths: &AllowedPaths,
    cwd: &str,
    from_hash: &str,
    file_path: &str,
    review: bool,
) -> Option<GitHunkDiff> {
    if !is_safe_relative_path(file_path) || !valid_commit_target(cwd, from_hash) {
        return None;
    }
    let requested_path = allowed_paths.resolve_allowed_child_path(cwd, file_path)?;
    let raw_patch = run_git_timed(
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--binary",
            "--find-renames",
            from_hash,
            "--",
            file_path,
        ],
        cwd,
        Duration::from_secs(5),
    )
    .unwrap_or_default();
    let untracked = raw_patch.trim().is_empty() && is_untracked_git_file(cwd, file_path);
    if raw_patch.trim().is_empty() && !untracked {
        return None;
    }
    let deleted = raw_patch.lines().any(|line| line == "+++ /dev/null");
    let full_path = if deleted {
        requested_path
    } else {
        resolve_real_allowed_local_path(allowed_paths, requested_path)?
    };
    let new_bytes = if deleted {
        Vec::new()
    } else {
        let metadata = std::fs::metadata(&full_path).ok()?;
        if metadata.len() > MAX_UNTRACKED_FILE_BYTES {
            return Some(too_large_diff("File too large to render safely", untracked));
        }
        std::fs::read(&full_path).ok()?
    };
    if new_bytes.contains(&0) || is_image_file(file_path) {
        let image = is_image_file(file_path);
        return Some(GitHunkDiff {
            is_binary: true,
            is_new: untracked,
            is_image: Some(image),
            old_image: (image && !untracked).then(|| blob_image(cwd, from_hash, file_path)),
            new_image: (image && !deleted).then(|| worktree_image(&full_path)),
            raw_patch: Some(raw_patch),
            ..Default::default()
        });
    }
    let new_content = String::from_utf8_lossy(&new_bytes).into_owned();
    let old_content = if untracked {
        String::new()
    } else {
        git_file_content(cwd, from_hash, file_path).unwrap_or_default()
    };
    let raw_patch = if untracked {
        create_untracked_patch(file_path, &new_content)
    } else {
        raw_patch
    };
    let merge_conflict_content =
        has_merge_conflict_markers(&new_content).then(|| new_content.clone());
    let diff = build_hunk_diff_from_versions(
        raw_patch,
        &old_content,
        &new_content,
        untracked,
        deleted,
        merge_conflict_content,
    );
    Some(if review {
        compact_git_hunk_diff(diff)
    } else {
        diff
    })
}

pub fn get_git_commit_hunk_diff_for_parent(
    cwd: &str,
    hash: &str,
    requested_parent: Option<&str>,
    file_path: &str,
    review: bool,
) -> Option<GitHunkDiff> {
    if !is_safe_relative_path(file_path) {
        return None;
    }
    let lineage = run_git(&["rev-list", "--parents", "-n", "1", hash], cwd)?;
    let mut parents = lineage.split_whitespace().skip(1);
    let first = parents.next();
    let parent = requested_parent
        .filter(|candidate| Some(*candidate) == first || parents.any(|parent| parent == *candidate))
        .or(first);
    get_git_revision_hunk_diff(cwd, parent, hash, file_path, review)
}

pub fn get_git_hunk_diff(
    allowed_paths: &AllowedPaths,
    cwd: &str,
    file_path: &str,
    staged: bool,
) -> GitHunkDiff {
    let Some(requested_path) = allowed_paths.resolve_allowed_child_path(cwd, file_path) else {
        return too_large_diff("Access denied", false);
    };
    let text = !is_image_file(file_path);
    let old_revision = if staged { "HEAD" } else { "" };
    let ((raw_patch, original_path), old_guess, staged_content) = std::thread::scope(|scope| {
        let deadline = git_exec::current_git_deadline();
        let old = scope.spawn(move || {
            git_exec::with_git_deadline_until(deadline, || {
                text.then(|| git_file_content(cwd, old_revision, file_path))
            })
        });
        let new = scope.spawn(move || {
            git_exec::with_git_deadline_until(deadline, || {
                (text && staged)
                    .then(|| git_file_content(cwd, "", file_path))
                    .flatten()
            })
        });
        (
            get_raw_git_patch(cwd, file_path, staged),
            old.join().expect("Git blob worker panicked"),
            new.join().expect("Git blob worker panicked"),
        )
    });
    let old_path = original_path.as_deref().unwrap_or(file_path);
    let deleted_patch = raw_patch
        .lines()
        .any(|line| line.starts_with("deleted file mode") || line == "+++ /dev/null");
    let full_path = if deleted_patch {
        Some(requested_path)
    } else {
        resolve_real_allowed_local_path(allowed_paths, requested_path)
    };
    let Some(full_path) = full_path else {
        return too_large_diff("Access denied", false);
    };
    if is_image_file(file_path) {
        let added = raw_patch
            .lines()
            .any(|line| line.starts_with("new file mode"))
            || (raw_patch.trim().is_empty() && is_untracked_git_file(cwd, file_path));
        return GitHunkDiff {
            is_binary: true,
            is_new: added,
            is_image: Some(true),
            old_image: (!added)
                .then(|| blob_image(cwd, if staged { "HEAD" } else { "INDEX" }, old_path)),
            new_image: (!deleted_patch).then(|| {
                if staged {
                    blob_image(cwd, "INDEX", file_path)
                } else {
                    worktree_image(&full_path)
                }
            }),
            raw_patch: Some(raw_patch),
            ..Default::default()
        };
    }

    let mut current_content = String::new();
    if !deleted_patch {
        let mut read_attempts = 0;
        loop {
            let read = std::fs::metadata(&full_path).and_then(|metadata| {
                if metadata.len() > MAX_UNTRACKED_FILE_BYTES {
                    return Err(std::io::Error::other("file too large"));
                }
                std::fs::read(&full_path)
            });
            match read {
                Ok(bytes) => {
                    if bytes.contains(&0) {
                        return GitHunkDiff {
                            is_binary: true,
                            raw_patch: Some(raw_patch),
                            ..Default::default()
                        };
                    }
                    current_content = String::from_utf8_lossy(&bytes).into_owned();
                    break;
                }
                Err(error) if error.to_string() == "file too large" => {
                    let mut result = too_large_diff("File too large to render safely", true);
                    result.raw_patch = Some(raw_patch);
                    return result;
                }
                Err(_) => {
                    read_attempts += 1;
                    if read_attempts >= 3 {
                        let mut result = too_large_diff("Cannot read file", true);
                        result.raw_patch = Some(raw_patch);
                        return result;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    let merge_conflict_content =
        has_merge_conflict_markers(&current_content).then(|| current_content.clone());

    let old_result = match old_guess {
        Some(guess) if old_path == file_path => guess,
        _ => git_file_content(cwd, old_revision, old_path),
    };
    // `git show :path` can return success with an empty result when an untracked
    // path contains pathspec metacharacters such as `[...path]`. Confirm the
    // ambiguous empty case with a literal status lookup instead of treating the
    // file as an unchanged empty index entry.
    let is_new = old_result.is_none()
        || (old_result.as_deref().is_some_and(str::is_empty)
            && raw_patch.is_empty()
            && is_untracked_git_file(cwd, file_path));
    let old_content = old_result.unwrap_or_default();
    let new_content = if staged {
        staged_content.unwrap_or_default()
    } else {
        current_content
    };

    let raw_patch = if is_new && raw_patch.is_empty() {
        create_untracked_patch(file_path, &new_content)
    } else {
        raw_patch
    };
    build_hunk_diff_from_versions(
        raw_patch,
        &old_content,
        &new_content,
        is_new,
        deleted_patch,
        merge_conflict_content,
    )
}

const REVIEW_CONTEXT_LINES: usize = 4;

fn compact_context_line(hidden_count: usize) -> GitDiffLine {
    GitDiffLine {
        number: None,
        content: format!(
            "... {hidden_count} unchanged {} hidden ...",
            if hidden_count == 1 { "line" } else { "lines" }
        ),
        line_type: GitDiffLineType::Hunk,
    }
}

fn is_changed(line: &GitDiffLine) -> bool {
    matches!(
        line.line_type,
        GitDiffLineType::Add | GitDiffLineType::Remove
    )
}

fn append_review_rows(result: &mut Vec<GitDiffLine>, rows: &[&GitDiffLine]) {
    for run in rows.chunk_by(|a, b| is_changed(a) == is_changed(b)) {
        if is_changed(run[0]) {
            for kind in [GitDiffLineType::Remove, GitDiffLineType::Add] {
                result.extend(
                    run.iter()
                        .filter(|line| line.line_type == kind)
                        .map(|line| (*line).clone()),
                );
            }
        } else {
            result.extend(run.iter().map(|line| (*line).clone()));
        }
    }
}

enum ReviewSection {
    Hidden(usize),
    Visible(std::ops::Range<usize>),
}

fn review_sections(
    line_count: usize,
    changed_rows: impl Iterator<Item = usize>,
) -> Option<Vec<ReviewSection>> {
    let mut ranges = Vec::<std::ops::Range<usize>>::new();
    for row in changed_rows {
        let start = row.saturating_sub(REVIEW_CONTEXT_LINES);
        let end = (row + REVIEW_CONTEXT_LINES + 1).min(line_count);
        if let Some(previous) = ranges
            .last_mut()
            .filter(|previous| start <= previous.end + REVIEW_CONTEXT_LINES)
        {
            previous.end = previous.end.max(end);
        } else {
            ranges.push(start..end);
        }
    }
    if ranges.is_empty() {
        return None;
    }
    let mut sections = Vec::new();
    let mut cursor = 0;
    for range in ranges {
        if range.start > cursor {
            sections.push(ReviewSection::Hidden(range.start - cursor));
        }
        cursor = range.end;
        sections.push(ReviewSection::Visible(range));
    }
    if cursor < line_count {
        sections.push(ReviewSection::Hidden(line_count - cursor));
    }
    Some(sections)
}

pub fn prepare_inline_lines(
    old_lines: &[GitDiffLine],
    new_lines: &[GitDiffLine],
) -> Vec<GitDiffLine> {
    let hunk = GitDiffLine {
        number: None,
        content: String::new(),
        line_type: GitDiffLineType::Hunk,
    };
    // Plan with borrowed rows; only visible output needs owned source strings.
    let line_count = old_lines.len().max(new_lines.len());
    let mut stacked = Vec::with_capacity(line_count);
    for index in 0..line_count {
        let old_line = old_lines.get(index);
        let new_line = new_lines.get(index);
        if old_line.is_some_and(|line| line.line_type == GitDiffLineType::Hunk)
            || new_line.is_some_and(|line| line.line_type == GitDiffLineType::Hunk)
        {
            stacked.push(&hunk);
            continue;
        }
        if old_line.is_some_and(|line| line.line_type == GitDiffLineType::Context)
            && new_line.is_some_and(|line| line.line_type == GitDiffLineType::Context)
        {
            if let Some(line) = new_line {
                stacked.push(line);
            }
            continue;
        }
        if let Some(line) = old_line.filter(|line| line.line_type != GitDiffLineType::Spacer) {
            stacked.push(line);
        }
        if let Some(line) = new_line.filter(|line| line.line_type != GitDiffLineType::Spacer) {
            stacked.push(line);
        }
    }

    let changed_rows = stacked
        .iter()
        .enumerate()
        .filter_map(|(index, line)| is_changed(line).then_some(index));
    let Some(sections) = review_sections(stacked.len(), changed_rows) else {
        return stacked.into_iter().cloned().collect();
    };
    let mut result = Vec::new();
    for section in sections {
        match section {
            ReviewSection::Hidden(count) => result.push(compact_context_line(count)),
            ReviewSection::Visible(range) => append_review_rows(&mut result, &stacked[range]),
        }
    }
    result
}

fn build_review_split_lines(
    old_lines: &[GitDiffLine],
    new_lines: &[GitDiffLine],
) -> (Vec<GitDiffLine>, Vec<GitDiffLine>) {
    let line_count = old_lines.len().max(new_lines.len());
    let changed_rows = (0..line_count).filter(|&index| {
        old_lines.get(index).is_some_and(is_changed) || new_lines.get(index).is_some_and(is_changed)
    });
    let Some(sections) = review_sections(line_count, changed_rows) else {
        return (old_lines.to_vec(), new_lines.to_vec());
    };

    let spacer = || GitDiffLine {
        number: None,
        content: String::new(),
        line_type: GitDiffLineType::Spacer,
    };
    let mut compact_old = Vec::new();
    let mut compact_new = Vec::new();
    for section in sections {
        match section {
            ReviewSection::Hidden(count) => {
                let marker = compact_context_line(count);
                compact_old.push(marker.clone());
                compact_new.push(marker);
            }
            ReviewSection::Visible(range) => {
                for row in range {
                    compact_old.push(old_lines.get(row).cloned().unwrap_or_else(&spacer));
                    compact_new.push(new_lines.get(row).cloned().unwrap_or_else(&spacer));
                }
            }
        }
    }
    (compact_old, compact_new)
}

pub fn compact_git_hunk_diff(mut diff: GitHunkDiff) -> GitHunkDiff {
    if !diff.is_binary && diff.merge_conflict_content.is_none() {
        diff.compact_lines = Some(prepare_inline_lines(&diff.old_lines, &diff.new_lines));
        (diff.old_lines, diff.new_lines) =
            build_review_split_lines(&diff.old_lines, &diff.new_lines);
        diff.raw_patch = None;
    }
    diff
}

pub fn get_git_branches(cwd: &str) -> Vec<GitBranch> {
    let Some(result) = run_git(&["branch", "--format=%(HEAD) %(refname:short)"], cwd) else {
        return Vec::new();
    };
    result
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| GitBranch {
            current: line.starts_with('*'),
            name: line.get(2..).unwrap_or("").trim().to_string(),
        })
        .collect()
}

pub fn get_git_worktrees(cwd: &str) -> Vec<GitWorktree> {
    let Some(result) = run_git(&["worktree", "list", "--porcelain"], cwd) else {
        return Vec::new();
    };
    let mut worktrees: Vec<_> = result
        .split("\n\n")
        .filter_map(|block| {
            let mut path = String::new();
            let mut head = String::new();
            let mut branch = None;
            let mut bare = false;
            let mut locked = false;
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("worktree ") {
                    path = value.to_string();
                } else if let Some(value) = line.strip_prefix("HEAD ") {
                    head = value.to_string();
                } else if let Some(value) = line.strip_prefix("branch refs/heads/") {
                    branch = Some(value.to_string());
                } else if line == "bare" {
                    bare = true;
                } else if line.starts_with("locked") {
                    locked = true;
                }
            }
            (!path.is_empty()).then_some(GitWorktree {
                change_summary: None,
                is_current: false,
                path,
                head,
                branch,
                bare,
                locked,
                status: None,
            })
        })
        .collect();
    let current = std::fs::canonicalize(cwd).ok().and_then(|cwd| {
        worktrees
            .iter()
            .enumerate()
            .filter(|(_, worktree)| !worktree.bare)
            .filter_map(|(index, worktree)| {
                let path = std::fs::canonicalize(&worktree.path).ok()?;
                cwd.starts_with(&path)
                    .then_some((index, path.components().count()))
            })
            .max_by_key(|(_, depth)| *depth)
            .map(|(index, _)| index)
    });
    if let Some(index) = current {
        worktrees[index].is_current = true;
    } else if let Some(root) = run_git(&["rev-parse", "--show-toplevel"], cwd) {
        if let Some(worktree) = worktrees
            .iter_mut()
            .find(|worktree| worktree.path == root.trim())
        {
            worktree.is_current = true;
        }
    }
    worktrees
}

pub fn get_git_stashes(cwd: &str) -> Vec<GitStash> {
    run_git(&["stash", "list", "--format=%gd%x1f%H%x1f%gs%x1f%ar"], cwd)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\x1f');
            let name = parts.next()?.to_string();
            Some(GitStash {
                name,
                hash: parts.next().unwrap_or_default().to_string(),
                message: parts.next().unwrap_or_default().to_string(),
                date: parts.next().unwrap_or_default().to_string(),
            })
        })
        .collect()
}

pub fn get_git_repository_operation_state(cwd: &str) -> GitRepositoryOperationState {
    let git_dir = run_git(&["rev-parse", "--absolute-git-dir"], cwd);
    let exists = |name: &str| {
        git_dir
            .as_ref()
            .is_some_and(|dir| Path::new(dir.trim()).join(name).exists())
    };
    let kind = if exists("rebase-merge") || exists("rebase-apply") {
        GitRepositoryOperationKind::Rebase
    } else if exists("MERGE_HEAD") {
        GitRepositoryOperationKind::Merge
    } else if exists("CHERRY_PICK_HEAD") {
        GitRepositoryOperationKind::CherryPick
    } else if exists("REVERT_HEAD") {
        GitRepositoryOperationKind::Revert
    } else {
        GitRepositoryOperationKind::Idle
    };
    let conflicts = git_conflicts(cwd);
    let phase = if kind == GitRepositoryOperationKind::Idle {
        GitRepositoryOperationPhase::Idle
    } else if conflicts.is_empty() {
        GitRepositoryOperationPhase::AwaitingContinuation
    } else {
        GitRepositoryOperationPhase::Conflicted
    };
    GitRepositoryOperationState {
        kind,
        phase,
        conflicts,
    }
}

fn stable_revision_token(value: impl Hash) -> String {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    format!("{:016x}", hash.finish())
}

struct RemoteCheckout {
    reference: String,
    local: String,
}

fn resolve_remote_checkout(cwd: &str, name: &str) -> Option<RemoteCheckout> {
    let short = name.strip_prefix("refs/remotes/").unwrap_or(name);
    let reference = format!("refs/remotes/{short}");
    run_git(&["rev-parse", "--verify", "--quiet", &reference], cwd)?;
    let local = short.split_once('/')?.1.to_string();
    (!local.is_empty() && local != "HEAD").then_some(RemoteCheckout { reference, local })
}

fn git_ref_contains(cwd: &str, ancestor: &str, descendant: &str) -> bool {
    git_exec::command()
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(cwd)
        .output()
        .is_ok_and(|output| output.status.success())
}

pub fn checkout_git_branch(cwd: &str, branch_name: &str) -> GitCheckoutResult {
    let checkout = || -> Result<String, (GitOperationErrorKind, String)> {
        let branches = get_git_branches(cwd);
        let has_local = |name: &str| branches.iter().any(|branch| branch.name == name);
        let remote = if has_local(branch_name) {
            None
        } else {
            resolve_remote_checkout(cwd, branch_name)
        };
        let branch_name = remote
            .as_ref()
            .map_or(branch_name, |remote| remote.local.as_str());
        if remote.is_none() && !has_local(branch_name) {
            return Err((
                GitOperationErrorKind::InvalidInput,
                "Branch not found".into(),
            ));
        }
        let fast_forward = remote.as_ref().filter(|remote| {
            has_local(branch_name)
                && !git_ref_contains(cwd, &remote.reference, &format!("refs/heads/{branch_name}"))
        });
        let switching = current_git_branch(cwd).as_deref() != Some(branch_name);
        if !switching && fast_forward.is_none() {
            return Ok(branch_name.into());
        }
        if let Some(worktree) = get_git_worktrees(cwd).into_iter().find(|worktree| {
            !worktree.is_current && worktree.branch.as_deref() == Some(branch_name)
        }) {
            return Err((
                GitOperationErrorKind::WorktreeInUse,
                format!("Branch is already checked out at {}", worktree.path),
            ));
        }
        if get_git_repository_operation_state(cwd).kind != GitRepositoryOperationKind::Idle {
            return Err((
                GitOperationErrorKind::Conflict,
                "Continue or abort the current Git operation before checkout".into(),
            ));
        }
        if !git_status(cwd, false).is_some_and(|status| status.files.is_empty()) {
            return Err((
                GitOperationErrorKind::DirtyWorktree,
                "Commit or stash working changes before checkout".into(),
            ));
        }
        let run = |args: &[&str], failure: String| -> Result<(), (GitOperationErrorKind, String)> {
            let output = git_exec::command()
                .args(args)
                .current_dir(cwd)
                .output()
                .map_err(|_| (GitOperationErrorKind::Io, failure.clone()))?;
            if output.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let kind = classify_git_operation_error(&stderr, &git_conflicts(cwd));
            Err((kind, if stderr.is_empty() { failure } else { stderr }))
        };
        if switching {
            let create = remote.as_ref().filter(|_| !has_local(branch_name));
            let args = match &create {
                Some(remote) => vec!["checkout", "-b", branch_name, "--track", &remote.reference],
                None => vec!["checkout", branch_name],
            };
            run(&args, format!("Unable to checkout {branch_name}"))?;
        }
        if let Some(remote) = fast_forward {
            run(
                &["merge", "--ff-only", &remote.reference],
                format!("Unable to fast-forward {branch_name}"),
            )
            .map_err(|(kind, error)| match kind {
                GitOperationErrorKind::CommandFailed => (
                    GitOperationErrorKind::NonFastForward,
                    format!(
                        "{branch_name} has commits that {} does not; merge or rebase instead",
                        remote.reference.trim_start_matches("refs/remotes/")
                    ),
                ),
                _ => (kind, error),
            })?;
        }
        Ok(run_git(&["rev-parse", "--abbrev-ref", "HEAD"], cwd)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| branch_name.to_string()))
    };
    match checkout() {
        Ok(branch) => GitCheckoutResult {
            ok: true,
            branch: Some(branch),
            error_kind: None,
            error: None,
        },
        Err((kind, error)) => GitCheckoutResult {
            ok: false,
            branch: None,
            error_kind: Some(kind),
            error: Some(error),
        },
    }
}

fn current_git_branch(cwd: &str) -> Option<String> {
    run_git(&["rev-parse", "--abbrev-ref", "HEAD"], cwd)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value != "HEAD")
}

fn current_git_head(cwd: &str) -> Option<String> {
    run_git(&["rev-parse", "--verify", "HEAD"], cwd)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn git_conflicts(cwd: &str) -> Vec<String> {
    run_git(&["diff", "--name-only", "--diff-filter=U"], cwd)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn classify_git_operation_error(message: &str, conflicts: &[String]) -> GitOperationErrorKind {
    if !conflicts.is_empty() {
        return GitOperationErrorKind::Conflict;
    }
    let message = message.to_ascii_lowercase();
    if message.contains("authentication failed")
        || message.contains("permission denied (publickey)")
        || message.contains("could not read username")
        || message.contains("terminal prompts disabled")
    {
        GitOperationErrorKind::Authentication
    } else if message.contains("non-fast-forward")
        || message.contains("fetch first")
        || message.contains("failed to push some refs")
    {
        GitOperationErrorKind::NonFastForward
    } else if message.contains("could not resolve host")
        || message.contains("connection timed out")
        || message.contains("connection refused")
        || message.contains("network is unreachable")
        || message.contains("unable to access")
    {
        GitOperationErrorKind::Network
    } else if message.contains("would be overwritten")
        || message.contains("local changes")
        || message.contains("commit or stash")
        || message.contains("working tree")
    {
        GitOperationErrorKind::DirtyWorktree
    } else if message.contains("already checked out at")
        || message.contains("is already checked out")
    {
        GitOperationErrorKind::WorktreeInUse
    } else if message.contains("invalid")
        || message.contains("not found")
        || message.contains("unsupported")
        || message.contains("must be")
    {
        GitOperationErrorKind::InvalidInput
    } else {
        GitOperationErrorKind::CommandFailed
    }
}

fn ref_operation_result(
    cwd: &str,
    operation: &str,
    output: std::io::Result<std::process::Output>,
) -> GitOperationResult {
    match output {
        Ok(output) if output.status.success() => {
            let repository_operation = get_git_repository_operation_state(cwd);
            // Pull can exit successfully even when applying its autostash
            // conflicts. The index, not the exit code, determines completion.
            if operation == "pull" && !repository_operation.conflicts.is_empty() {
                return git_operation_error(
                    cwd,
                    operation,
                    "Pull left conflicts while restoring local changes. Resolve the conflicted files; Git retains any failed autostash in the stash list.",
                );
            }
            GitOperationResult {
                ok: true,
                operation: operation.to_string(),
                outcome: if repository_operation.kind == GitRepositoryOperationKind::Idle {
                    GitOperationOutcome::Completed
                } else {
                    GitOperationOutcome::AwaitingContinuation
                },

                head: current_git_head(cwd),
                conflicts: repository_operation.conflicts,
                error_kind: None,
                error: None,
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let error = if stderr.is_empty() {
                format!("Git {operation} failed")
            } else {
                stderr
            };
            git_operation_error(cwd, operation, error)
        }
        Err(error) => {
            ref_operation_failure(cwd, operation, GitOperationErrorKind::Io, error.to_string())
        }
    }
}

struct RefOperationBranch {
    reference: String,
    local: String,
    checkout_head: String,
    can_checkout: bool,
}

fn resolve_operation_branch(cwd: &str, name: &str) -> Option<RefOperationBranch> {
    let branches = get_git_branches(cwd);
    let local = name.strip_prefix("refs/heads/").unwrap_or(name);
    if branches.iter().any(|branch| branch.name == local) {
        let reference = format!("refs/heads/{local}");
        return Some(RefOperationBranch {
            checkout_head: reference.clone(),
            reference,
            local: local.into(),
            can_checkout: true,
        });
    }
    // Only explicit remote refs may create a local tracking branch.
    name.strip_prefix("refs/remotes/")?;
    let remote = resolve_remote_checkout(cwd, name)?;
    let local_ref = format!("refs/heads/{}", remote.local);
    let exists = branches.iter().any(|branch| branch.name == remote.local);
    let ahead = exists && git_ref_contains(cwd, &remote.reference, &local_ref);
    let can_checkout = !exists || ahead || git_ref_contains(cwd, &local_ref, &remote.reference);
    Some(RefOperationBranch {
        checkout_head: if ahead {
            local_ref
        } else {
            remote.reference.clone()
        },
        reference: remote.reference,
        local: remote.local,
        can_checkout,
    })
}

pub fn preflight_git_ref_operation(
    cwd: &str,
    source: &str,
    target: &str,
) -> GitRefOperationPreflight {
    let source_branch = resolve_operation_branch(cwd, source);
    let target_branch = resolve_operation_branch(cwd, target);
    let valid_refs = source != target && source_branch.is_some() && target_branch.is_some();
    let clean_worktree =
        run_git(&["status", "--porcelain"], cwd).is_some_and(|value| value.trim().is_empty());
    let worktrees = get_git_worktrees(cwd);
    let source_in_other_worktree = worktrees.iter().any(|worktree| {
        !worktree.is_current
            && source_branch
                .as_ref()
                .is_some_and(|branch| worktree.branch.as_deref() == Some(&branch.local))
    });
    let target_in_other_worktree = worktrees.iter().any(|worktree| {
        !worktree.is_current
            && target_branch
                .as_ref()
                .is_some_and(|branch| worktree.branch.as_deref() == Some(&branch.local))
    });
    let operation_idle =
        get_git_repository_operation_state(cwd).kind == GitRepositoryOperationKind::Idle;
    let common = valid_refs && clean_worktree && operation_idle;
    let can_merge = common
        && !target_in_other_worktree
        && target_branch
            .as_ref()
            .is_some_and(|branch| branch.can_checkout);
    let shared_ancestor =
        run_git(&["merge-base", source, target], cwd).is_some_and(|value| !value.trim().is_empty());
    let can_rebase = common
        && !source_in_other_worktree
        && shared_ancestor
        && source_branch
            .as_ref()
            .is_some_and(|branch| branch.can_checkout);
    let can_fast_forward = can_merge
        && target_branch
            .as_ref()
            .zip(source_branch.as_ref())
            .is_some_and(|(target, source)| {
                git_ref_contains(cwd, &target.checkout_head, &source.reference)
            });
    let mut reasons = Vec::new();
    if !valid_refs {
        reasons.push("Choose two different local or remote branches".to_string());
    }
    for branch in [&source_branch, &target_branch].into_iter().flatten() {
        if !branch.can_checkout {
            reasons.push(format!(
                "Local branch {} has diverged from {}; merge or rebase using its local label",
                branch.local,
                branch.reference.trim_start_matches("refs/remotes/")
            ));
        }
    }
    if !clean_worktree {
        reasons.push("Commit or stash working changes first".to_string());
    }
    if !operation_idle {
        reasons.push("Finish or abort the current Git operation first".to_string());
    }
    if source_in_other_worktree {
        reasons.push(format!("{source} is checked out in another worktree"));
    }
    if target_in_other_worktree {
        reasons.push(format!("{target} is checked out in another worktree"));
    }
    if common && !can_fast_forward {
        reasons.push(format!("{target} is not an ancestor of {source}"));
    }
    if common && !shared_ancestor {
        reasons.push("The branches do not share a common ancestor".to_string());
    }
    GitRefOperationPreflight {
        source: source.to_string(),
        target: target.to_string(),
        can_merge,
        can_fast_forward,
        can_rebase,
        reasons,
    }
}

fn ref_operation_failure(
    cwd: &str,
    operation: &str,
    kind: GitOperationErrorKind,
    error: String,
) -> GitOperationResult {
    GitOperationResult {
        ok: false,
        operation: operation.into(),
        outcome: GitOperationOutcome::Failed,

        head: current_git_head(cwd),
        conflicts: Vec::new(),
        error_kind: Some(kind),
        error: Some(error),
    }
}

pub fn perform_git_ref_operation(
    cwd: &str,
    operation: &str,
    source: &str,
    target: &str,
) -> GitOperationResult {
    let Some((source_branch, target_branch)) = resolve_operation_branch(cwd, source)
        .zip(resolve_operation_branch(cwd, target))
        .filter(|_| source != target)
    else {
        return ref_operation_failure(
            cwd,
            operation,
            GitOperationErrorKind::InvalidInput,
            "Source and target must be different local or remote branches".into(),
        );
    };
    if !run_git(&["status", "--porcelain"], cwd).is_some_and(|value| value.trim().is_empty()) {
        return ref_operation_failure(
            cwd,
            operation,
            GitOperationErrorKind::DirtyWorktree,
            "Commit or stash working changes before changing branch history".to_string(),
        );
    }

    let preflight = preflight_git_ref_operation(cwd, source, target);
    let allowed = match operation {
        "merge" => preflight.can_merge,
        "fastForward" => preflight.can_fast_forward,
        "rebase" => preflight.can_rebase,
        _ => false,
    };
    if !allowed {
        return ref_operation_failure(
            cwd,
            operation,
            GitOperationErrorKind::InvalidInput,
            if preflight.reasons.is_empty() {
                "Unsupported ref operation".into()
            } else {
                preflight.reasons.join("; ")
            },
        );
    }
    let (branch, args): (&str, &[&str]) = match operation {
        "merge" => (target, &["merge", "--no-edit", &source_branch.reference]),
        "fastForward" => (target, &["merge", "--ff-only", &source_branch.reference]),
        "rebase" => (source, &["rebase", &target_branch.reference]),
        _ => {
            return ref_operation_failure(
                cwd,
                operation,
                GitOperationErrorKind::InvalidInput,
                "Unsupported ref operation".to_string(),
            );
        }
    };
    let checkout = checkout_git_branch(cwd, branch.strip_prefix("refs/heads/").unwrap_or(branch));
    if !checkout.ok {
        let error = checkout
            .error
            .unwrap_or_else(|| "Unable to check out the requested branch".to_string());
        return ref_operation_failure(
            cwd,
            operation,
            classify_git_operation_error(&error, &[]),
            error,
        );
    }

    let mut command = git_exec::command();
    command.current_dir(cwd).args(args);
    if operation == "rebase" {
        command.env("GIT_EDITOR", "true");
    }
    ref_operation_result(cwd, operation, command.output())
}

pub fn finish_git_ref_operation(cwd: &str, operation: &str, action: &str) -> GitOperationResult {
    let args: &[&str] = match (operation, action) {
        ("merge", "continue") => &["merge", "--continue"],
        ("merge", "abort") => &["merge", "--abort"],
        ("rebase", "continue") => &["rebase", "--continue"],
        ("rebase", "skip") => &["rebase", "--skip"],
        ("rebase", "abort") => &["rebase", "--abort"],
        ("cherryPick", "continue") => &["cherry-pick", "--continue"],
        ("cherryPick", "skip") => &["cherry-pick", "--skip"],
        ("cherryPick", "abort") => &["cherry-pick", "--abort"],
        ("revert", "continue") => &["revert", "--continue"],
        ("revert", "skip") => &["revert", "--skip"],
        ("revert", "abort") => &["revert", "--abort"],
        _ => {
            return GitOperationResult {
                conflicts: git_conflicts(cwd),
                ..ref_operation_failure(
                    cwd,
                    operation,
                    GitOperationErrorKind::InvalidInput,
                    "Unsupported conflict action".to_string(),
                )
            };
        }
    };
    let output = git_exec::command()
        .args(args)
        .current_dir(cwd)
        .env("GIT_EDITOR", "true")
        .output();
    ref_operation_result(cwd, operation, output)
}

fn git_operation_error(cwd: &str, action: &str, error: impl Into<String>) -> GitOperationResult {
    let error = error.into();
    let conflicts = git_conflicts(cwd);
    GitOperationResult {
        outcome: if conflicts.is_empty() {
            GitOperationOutcome::Failed
        } else {
            GitOperationOutcome::Conflicted
        },
        error_kind: Some(classify_git_operation_error(&error, &conflicts)),
        conflicts,
        ..ref_operation_failure(cwd, action, GitOperationErrorKind::CommandFailed, error)
    }
}

fn resolve_commit(cwd: &str, target: &str) -> Option<String> {
    if target.is_empty() {
        return None;
    }
    run_git(
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{target}^{{commit}}"),
        ],
        cwd,
    )
    .map(|hash| hash.trim().to_owned())
}

fn valid_commit_target(cwd: &str, target: &str) -> bool {
    resolve_commit(cwd, target).is_some()
}

fn valid_ref_name(cwd: &str, kind: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let candidate = if kind == "branch" {
        name.to_string()
    } else {
        format!("refs/tags/{name}")
    };
    let mut command = git_exec::command();
    command.arg("check-ref-format");
    if kind == "branch" {
        command.arg("--branch");
    }
    command
        .arg(candidate)
        .current_dir(cwd)
        .output()
        .is_ok_and(|output| output.status.success())
}

fn git_remote_names(cwd: &str) -> Vec<String> {
    let mut remotes = run_git(&["remote"], cwd)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|remote| !remote.is_empty())
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    remotes.sort_by_key(|remote| std::cmp::Reverse(remote.len()));
    remotes
}

fn valid_remote(cwd: &str, remote: &str) -> bool {
    !remote.starts_with('-') && git_remote_names(cwd).iter().any(|name| name == remote)
}

fn split_remote_tracking_ref(cwd: &str, full_name: &str) -> Option<(String, String)> {
    let tracking_name = full_name.strip_prefix("refs/remotes/")?;
    git_remote_names(cwd).into_iter().find_map(|remote| {
        tracking_name
            .strip_prefix(&format!("{remote}/"))
            .filter(|branch| !branch.is_empty() && !branch.starts_with('-'))
            .map(|branch| (remote, branch.to_string()))
    })
}

pub fn perform_git_graph_action_with_targets(
    cwd: &str,
    action: &str,
    target: Option<&str>,
    targets: &[String],
    name: Option<&str>,
    message: Option<&str>,
) -> GitOperationResult {
    let remote_state = remote::state(cwd);
    let mut remote_state = remote_state.lock().unwrap();
    if action == "fetch" {
        return match remote_state.fetch(cwd) {
            Ok(()) => GitOperationResult {
                ok: true,
                operation: action.into(),
                outcome: GitOperationOutcome::Completed,
                head: current_git_head(cwd),
                conflicts: vec![],
                error_kind: None,
                error: None,
            },
            Err(error) => git_operation_error(cwd, action, error),
        };
    }
    let target = target.unwrap_or_default();
    let name = name.unwrap_or_default().trim();
    let operation = get_git_repository_operation_state(cwd);
    if operation.kind != GitRepositoryOperationKind::Idle {
        return git_operation_error(
            cwd,
            action,
            "Finish or abort the current Git operation before starting another",
        );
    }

    let mut command = git_exec::command();
    command.current_dir(cwd);
    match action {
        "createBranch" => {
            if !valid_commit_target(cwd, target) || !valid_ref_name(cwd, "branch", name) {
                return git_operation_error(cwd, action, "Invalid branch name or commit");
            }
            command.args(["branch", name, target]);
        }
        "createTag" => {
            if !valid_commit_target(cwd, target) || !valid_ref_name(cwd, "tag", name) {
                return git_operation_error(cwd, action, "Invalid tag name or commit");
            }
            command.arg("tag");
            if let Some(annotation) = message.filter(|value| !value.trim().is_empty()) {
                command.args(["-a", name, "-m", annotation, target]);
            } else {
                command.args([name, target]);
            }
        }
        "renameBranch" => {
            if !get_git_branches(cwd)
                .iter()
                .any(|branch| branch.name == target)
                || !valid_ref_name(cwd, "branch", name)
            {
                return git_operation_error(cwd, action, "Invalid local branch or new name");
            }
            command.args(["branch", "-m", target, name]);
        }
        "deleteBranch" => {
            if !get_git_branches(cwd)
                .iter()
                .any(|branch| branch.name == target)
            {
                return git_operation_error(cwd, action, "Local branch not found");
            }
            if current_git_branch(cwd).as_deref() == Some(target) {
                return git_operation_error(
                    cwd,
                    action,
                    "The checked-out branch cannot be deleted",
                );
            }
            command.args(["branch", "-d", target]);
        }
        "deleteTag" => {
            let full_name = format!("refs/tags/{target}");
            if target.is_empty()
                || run_git(&["show-ref", "--verify", "--quiet", &full_name], cwd).is_none()
            {
                return git_operation_error(cwd, action, "Local tag not found");
            }
            command.args(["tag", "-d", target]);
        }
        "setUpstream" => {
            if !get_git_branches(cwd)
                .iter()
                .any(|branch| branch.name == target)
                || name.is_empty()
                || name.starts_with('-')
                || !valid_commit_target(cwd, name)
            {
                return git_operation_error(cwd, action, "Invalid local branch or upstream");
            }
            command.args(["branch", &format!("--set-upstream-to={name}"), target]);
        }
        "pushSetUpstream" => {
            if !get_git_branches(cwd)
                .iter()
                .any(|branch| branch.name == target)
                || !valid_remote(cwd, name)
            {
                return git_operation_error(cwd, action, "Invalid local branch or remote");
            }
            command.args(["push", "--set-upstream", name, target]);
        }
        "deleteRemoteBranch" => {
            let Some((remote, branch)) = split_remote_tracking_ref(cwd, target) else {
                return git_operation_error(cwd, action, "Remote-tracking branch not found");
            };
            command.args(["push", &remote, "--delete", &branch]);
        }
        "pushTag" | "deleteRemoteTag" => {
            let full_name = format!("refs/tags/{target}");
            if target.is_empty()
                || target.starts_with('-')
                || !valid_remote(cwd, name)
                || run_git(&["show-ref", "--verify", "--quiet", &full_name], cwd).is_none()
            {
                return git_operation_error(cwd, action, "Invalid local tag or remote");
            }
            let refspec = if action == "deleteRemoteTag" {
                format!(":refs/tags/{target}")
            } else {
                format!("refs/tags/{target}:refs/tags/{target}")
            };
            command.args(["push", name, &refspec]);
        }
        "cherryPick" | "revert" => {
            let ordered_targets = if action == "cherryPick" && !targets.is_empty() {
                targets.iter().map(String::as_str).collect::<Vec<_>>()
            } else {
                vec![target]
            };
            if ordered_targets.is_empty()
                || ordered_targets
                    .iter()
                    .any(|candidate| !valid_commit_target(cwd, candidate))
            {
                return git_operation_error(cwd, action, "Commit not found");
            }
            if !run_git(&["status", "--porcelain"], cwd)
                .is_some_and(|value| value.trim().is_empty())
            {
                return git_operation_error(
                    cwd,
                    action,
                    "Commit or stash working changes before changing history",
                );
            }
            command.env("GIT_EDITOR", "true");
            if action == "cherryPick" {
                command.args(["cherry-pick", "--no-edit"]);
                command.args(&ordered_targets);
            } else {
                command.args(["revert", "--no-edit", target]);
            }
        }
        "stashPush" => {
            let stash_message = message
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("WIP from Inferay");
            command.args(["stash", "push", "--include-untracked", "-m", stash_message]);
        }
        "stashApply" | "stashPop" | "stashDrop" => {
            if !get_git_stashes(cwd)
                .iter()
                .any(|stash| stash.name == target)
            {
                return git_operation_error(cwd, action, "Stash not found");
            }
            let subcommand = match action {
                "stashApply" => "apply",
                "stashPop" => "pop",
                _ => "drop",
            };
            command.args(["stash", subcommand, target]);
        }
        "stashRename" => {
            if name.is_empty() {
                return git_operation_error(cwd, action, "A new stash message is required");
            }
            if !get_git_stashes(cwd)
                .iter()
                .any(|stash| stash.name == target)
            {
                return git_operation_error(cwd, action, "Stash not found");
            }
            let Some(hash) = run_git(&["rev-parse", target], cwd)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
            else {
                return git_operation_error(cwd, action, "Unable to resolve stash");
            };
            let drop = git_exec::command()
                .args(["stash", "drop", target])
                .current_dir(cwd)
                .output();
            if !drop.as_ref().is_ok_and(|output| output.status.success()) {
                return ref_operation_result(cwd, action, drop);
            }
            command.args(["stash", "store", "-m", name, &hash]);
        }
        "resetSoft" | "resetMixed" | "resetHard" => {
            if !valid_commit_target(cwd, target) || current_git_branch(cwd).is_none() {
                return git_operation_error(
                    cwd,
                    action,
                    "A commit and checked-out branch are required",
                );
            }
            let mode = match action {
                "resetSoft" => "--soft",
                "resetMixed" => "--mixed",
                _ => "--hard",
            };
            command.args(["reset", mode, target]);
        }
        "pull" | "push" | "forcePushWithLease" => {
            let Some(status) = git_status(cwd, false) else {
                return git_operation_error(cwd, action, "Repository status is unavailable");
            };
            let force = action == "forcePushWithLease";
            if status.upstream.is_none() || (force && status.branch != target) {
                return git_operation_error(
                    cwd,
                    action,
                    if force {
                        "The checked-out branch and a configured upstream are required"
                    } else {
                        "The current branch has no configured upstream"
                    },
                );
            }
            if action == "pull" {
                command
                    .args(["pull", "--no-edit", "--autostash"])
                    .env("GIT_EDITOR", "true");
            } else {
                let upstream = run_git(
                    &[
                        "for-each-ref",
                        "--format=%(upstream:remotename)%09%(upstream:remoteref)",
                        &format!("refs/heads/{}", status.branch),
                    ],
                    cwd,
                )
                .unwrap_or_default();
                let Some((remote, reference)) = upstream.trim().split_once('\t') else {
                    return git_operation_error(
                        cwd,
                        action,
                        "Unable to resolve the configured upstream destination",
                    );
                };
                command.arg("push");
                if force {
                    let Some(expected) = run_git(&["rev-parse", "@{upstream}"], cwd) else {
                        return git_operation_error(
                            cwd,
                            action,
                            "Fetch the upstream before force pushing",
                        );
                    };
                    command.arg(format!(
                        "--force-with-lease={reference}:{}",
                        expected.trim()
                    ));
                }
                command.args(["--", remote, &format!("HEAD:{reference}")]);
            }
        }
        _ => return git_operation_error(cwd, action, "Unsupported graph action"),
    };
    ref_operation_result(cwd, action, command.output())
}

/// One NUL-delimited change list supplies status, rename paths and line counts.
fn git_change_files(cwd: &str, from: Option<&str>, to: Option<&str>) -> Vec<GitCommitFile> {
    let mut args = if from.is_some() {
        vec!["diff"]
    } else {
        vec!["diff-tree", "--root", "--no-commit-id", "-r"]
    };
    args.extend([
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
        "--raw",
        "--numstat",
        "-z",
    ]);
    args.extend(from);
    args.extend(to);
    let output = run_git(&args, cwd).unwrap_or_default();
    let mut records = output.split('\0').peekable();
    let mut files = Vec::new();
    while let Some(header) = records.next_if(|record| record.starts_with(':')) {
        let status = header
            .rsplit(' ')
            .next()
            .unwrap_or("")
            .chars()
            .next()
            .unwrap_or('M');
        let Some(path) = records.next() else { break };
        let (original_path, path) = if matches!(status, 'R' | 'C') {
            let Some(destination) = records.next() else {
                break;
            };
            (Some(path.to_owned()), destination)
        } else {
            (None, path)
        };
        files.push(GitCommitFile {
            path: path.to_owned(),
            original_path,
            status: status.to_string(),
            additions: 0,
            deletions: 0,
        });
    }
    let stats = parse_numstat(records);
    for file in &mut files {
        (file.additions, file.deletions) = stats.get(&file.path).copied().unwrap_or_default();
    }
    files
}

pub fn get_git_commit_details_for_parent(
    cwd: &str,
    hash: &str,
    requested_parent: Option<&str>,
) -> Option<GitCommitDetails> {
    let first_parent = format!("{hash}^1");
    let (info, speculative) = std::thread::scope(|scope| {
        let deadline = git_exec::current_git_deadline();
        let first_parent = first_parent.as_str();
        let files = scope.spawn(move || {
            git_exec::with_git_deadline_until(deadline, || {
                requested_parent
                    .is_none()
                    .then(|| git_change_files(cwd, Some(first_parent), Some(hash)))
            })
        });
        (
            run_git(
                &[
                    "show",
                    "-s",
                    "--format=%H%x1f%P%x1f%aN%x1f%aE%x1f%aI%x1f%s%x1f%b",
                    hash,
                ],
                cwd,
            ),
            files.join().expect("Git files worker panicked"),
        )
    });
    let info = info?;
    if info.is_empty() {
        return None;
    }
    let mut info_parts = info.trim_end().splitn(7, '\x1f');
    let full_hash = info_parts.next().unwrap_or("").to_string();
    let parents: Vec<String> = info_parts
        .next()
        .unwrap_or("")
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect();
    let diff_parent = requested_parent
        .filter(|candidate| parents.iter().any(|parent| parent == candidate))
        .map(ToOwned::to_owned)
        .or_else(|| parents.first().cloned());
    let author = info_parts.next().unwrap_or("").to_string();
    let author_email = info_parts.next().unwrap_or("").to_string();
    let authored_at = info_parts.next().unwrap_or("").to_string();
    let message = info_parts.next().unwrap_or("").to_string();
    let body = info_parts.next().unwrap_or("").trim().to_string();
    let files = match speculative {
        Some(files) if !parents.is_empty() => files,
        _ => git_change_files(cwd, diff_parent.as_deref(), Some(hash)),
    };
    Some(GitCommitDetails {
        file_presentation: Some(GitFilePresentation::from_paths(
            files.iter().map(|file| file.path.clone()).collect(),
        )),
        hash: full_hash,
        message,
        body,
        author,
        author_email,
        authored_at,
        files,
    })
}

pub fn get_git_comparison_details(
    cwd: &str,
    from_hash: &str,
    to_hash: &str,
) -> Option<GitComparisonDetails> {
    if from_hash == to_hash {
        return None;
    }
    let from_hash = resolve_commit(cwd, from_hash)?;
    let to_hash = resolve_commit(cwd, to_hash)?;
    let merge_base = run_git(&["merge-base", &from_hash, &to_hash], cwd)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let files = git_change_files(cwd, Some(&from_hash), Some(&to_hash));
    Some(GitComparisonDetails {
        file_presentation: Some(GitFilePresentation::from_paths(
            files.iter().map(|file| file.path.clone()).collect(),
        )),
        from_hash,
        to_hash,
        merge_base,
        files,
    })
}

pub fn get_git_worktree_comparison_details(
    allowed_paths: &AllowedPaths,
    cwd: &str,
    from_hash: &str,
) -> Option<GitComparisonDetails> {
    let from_hash = resolve_commit(cwd, from_hash)?;
    let mut files = git_change_files(cwd, Some(&from_hash), None);
    let mut seen: HashSet<String> = files.iter().map(|file| file.path.clone()).collect();
    if let Some(status) = get_git_status(cwd) {
        for entry in status.files.into_iter().filter(|entry| {
            (entry.status == "?" || (!entry.staged && entry.status == "R"))
                && seen.insert(entry.path.clone())
        }) {
            let bytes = allowed_paths
                .resolve_allowed_child_path(cwd, &entry.path)
                .and_then(|path| resolve_real_allowed_local_path(allowed_paths, path))
                .and_then(|path| std::fs::read(path).ok())
                .unwrap_or_default();
            let binary = bytes.contains(&0);
            let additions = if binary {
                0
            } else {
                content_lines(&String::from_utf8_lossy(&bytes)).count()
            };
            files.push(GitCommitFile {
                path: entry.path,
                original_path: None,
                status: "A".to_string(),
                additions,
                deletions: 0,
            });
        }
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Some(GitComparisonDetails {
        file_presentation: Some(GitFilePresentation::from_paths(
            files.iter().map(|file| file.path.clone()).collect(),
        )),
        from_hash: from_hash.clone(),
        to_hash: "WORKTREE".to_string(),
        merge_base: Some(from_hash),
        files,
    })
}

pub fn stage_git(cwd: &str, file_path: Option<&str>) -> bool {
    match file_path {
        Some(file_path) => {
            let Some(status) = git_status(cwd, false) else {
                return false;
            };
            let original = status
                .files
                .iter()
                .find(|file| !file.staged && file.path == file_path)
                .and_then(|file| file.original_path.as_deref());
            let mut args = vec!["--literal-pathspecs", "add", "--"];
            args.extend(original);
            args.push(file_path);
            run_git(&args, cwd).is_some()
        }
        None => run_git(&["add", "-A"], cwd).is_some(),
    }
}

pub fn unstage_git(cwd: &str, file_path: Option<&str>) -> bool {
    match file_path {
        Some(file_path) => {
            let Some(status) = git_status(cwd, false) else {
                return false;
            };
            let original = status
                .files
                .iter()
                .find(|file| file.staged && file.path == file_path)
                .and_then(|file| file.original_path.as_deref());
            let mut args = vec!["--literal-pathspecs", "reset", "HEAD", "--"];
            args.extend(original);
            args.push(file_path);
            run_git(&args, cwd).is_some()
        }
        None => run_git(&["reset", "HEAD"], cwd).is_some(),
    }
}

pub fn discard_git(cwd: &str, staged: bool, file_path: Option<&str>) -> Result<(), String> {
    let status = git_status(cwd, false).ok_or("Could not read repository status")?;
    let entries: Vec<_> = status
        .files
        .iter()
        .filter(|file| file.staged == staged && file_path.is_none_or(|path| file.path == path))
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    let timeout = Duration::from_secs(30);
    let git = |args: &[&str]| git_exec::run_git_bytes(args, cwd, timeout).map(|_| ());
    if !staged {
        let (untracked, tracked): (Vec<&GitFileEntry>, Vec<&GitFileEntry>) =
            entries.into_iter().partition(|file| file.status == "?");
        if !tracked.is_empty() {
            let mut args = vec!["--literal-pathspecs", "restore", "--worktree", "--"];
            args.extend(tracked.iter().map(|file| file.path.as_str()));
            git(&args)?;
        }
        if !untracked.is_empty() {
            let mut args = vec!["--literal-pathspecs", "clean", "-f", "--"];
            args.extend(untracked.iter().map(|file| file.path.as_str()));
            git(&args)?;
        }
        return Ok(());
    }
    let overlap = || {
        "Unstaged edits overlap these staged changes. Discard or stash the unstaged changes first."
            .to_owned()
    };
    let temporary = |label: &str, bytes: &[u8]| {
        let path = std::env::temp_dir().join(format!(
            "inferay-discard-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        std::fs::write(&path, bytes)
            .map(|()| path)
            .map_err(|error| error.to_string())
    };
    let root = Path::new(cwd);
    let mut reset = vec!["--literal-pathspecs", "reset", "-q", "--"];
    let mut restore = Vec::new();
    let mut remove = Vec::new();
    let mut write = Vec::new();
    for file in &entries {
        let worktree = std::fs::read(root.join(&file.path)).ok();
        let index =
            git_exec::run_git_bytes(&["show", &format!(":{}", file.path)], cwd, timeout).ok();
        let unchanged = worktree.is_none() || worktree == index;
        reset.extend(file.original_path.as_deref());
        reset.push(&file.path);
        match (file.status.as_str(), file.original_path.as_deref()) {
            (_, Some(original)) if unchanged => {
                remove.push(file.path.as_str());
                restore.push(original);
            }
            ("A", _) if unchanged => remove.push(file.path.as_str()),
            ("D", _) if worktree.is_none() => restore.push(file.path.as_str()),
            (_, None) if worktree.is_some() && worktree == index => {
                restore.push(file.path.as_str())
            }
            ("M" | "T", None) if worktree.is_some() => {
                let base = temporary("base", &index.ok_or_else(overlap)?)?;
                let head = git_exec::run_git_bytes(
                    &["show", &format!("HEAD:{}", file.path)],
                    cwd,
                    timeout,
                )
                .and_then(|bytes| temporary("head", &bytes));
                let merged = head.as_ref().map_err(Clone::clone).and_then(|head| {
                    let ours = root.join(&file.path);
                    git_exec::run_git_bytes(
                        &[
                            "merge-file",
                            "-p",
                            &ours.to_string_lossy(),
                            &base.to_string_lossy(),
                            &head.to_string_lossy(),
                        ],
                        cwd,
                        timeout,
                    )
                });
                let _ = std::fs::remove_file(&base);
                if let Ok(head) = &head {
                    let _ = std::fs::remove_file(head);
                }
                write.push((file.path.as_str(), merged.map_err(|_| overlap())?));
            }
            _ => return Err(overlap()),
        }
    }
    git(&reset)?;
    if !restore.is_empty() {
        let mut args = vec!["--literal-pathspecs", "checkout", "--"];
        args.extend(restore);
        git(&args)?;
    }
    for path in remove {
        std::fs::remove_file(root.join(path)).map_err(|error| error.to_string())?;
    }
    for (path, bytes) in write {
        std::fs::write(root.join(path), bytes).map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn stash_git_file(cwd: &str, file_path: &str) -> Result<(), String> {
    let status = git_status(cwd, false).ok_or("Could not read repository status")?;
    let message = format!("Stash {file_path}");
    let mut args = vec![
        "--literal-pathspecs",
        "stash",
        "push",
        "--include-untracked",
        "-m",
        &message,
        "--",
    ];
    for file in status.files.iter().filter(|file| file.path == file_path) {
        args.extend(file.original_path.as_deref());
    }
    args.push(file_path);
    git_exec::run_git_bytes(&args, cwd, Duration::from_secs(30)).map(|_| ())
}

pub fn get_git_status(cwd: &str) -> Option<GitStatusResult> {
    let mut status = git_status(cwd, true)?;
    let metadata: Vec<_> = status
        .files
        .iter()
        .map(|file| {
            std::fs::metadata(Path::new(cwd).join(&file.path))
                .ok()
                .map(|metadata| (metadata.len(), metadata.modified().ok()))
        })
        .collect();
    status.revision = stable_revision_token((&status, metadata));
    status.file_presentation = Some(GitFilePresentation::from_paths(
        status.files.iter().map(|file| file.path.clone()).collect(),
    ));
    Some(status)
}

pub fn get_git_change_summary(cwd: &str) -> Option<GitChangeSummary> {
    git_status(cwd, true).map(|status| status.change_summary())
}

/// Uncommitted work across every checkout of the repository at `cwd`: its
/// own and each linked worktree's, so work on another branch still counts.
pub fn get_repository_change_summary(cwd: &str) -> Option<GitChangeSummary> {
    let mut checkouts: Vec<String> = get_git_worktrees(cwd)
        .into_iter()
        .filter(|worktree| !worktree.bare)
        .map(|worktree| worktree.path)
        .collect();
    if checkouts.is_empty() {
        checkouts.push(cwd.to_owned());
    }
    let mut total = None::<GitChangeSummary>;
    for checkout in checkouts {
        if let Some(summary) = get_git_change_summary(&checkout) {
            let total = total.get_or_insert_with(GitChangeSummary::default);
            total.files += summary.files;
            total.additions += summary.additions;
            total.deletions += summary.deletions;
        }
    }
    total
}

fn git_status(cwd: &str, include_stats: bool) -> Option<GitStatusResult> {
    let raw = run_git(
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "-b",
            "--find-renames",
            "--untracked-files=all",
        ],
        cwd,
    )?;

    let mut branch = String::from("HEAD");
    let mut upstream: Option<String> = None;
    let mut ahead = 0usize;
    let mut behind = 0usize;
    let mut files: Vec<GitFileEntry> = Vec::new();
    let mut conflicted = false;

    let mut records = raw.split('\0').filter(|record| !record.is_empty());
    while let Some(line) = records.next() {
        if let Some(branch_line) = line.strip_prefix("## ") {
            if let Some(dotdot) = branch_line.find("...") {
                branch = branch_line[..dotdot].to_string();
                let rest = &branch_line[dotdot + 3..];
                if let Some(bracket_start) = rest.find('[') {
                    upstream = Some(rest[..bracket_start].trim().to_string());
                    if let Some(bracket_end) = rest.find(']') {
                        let info = &rest[bracket_start + 1..bracket_end];
                        if let Some(value) = info
                            .split(',')
                            .find_map(|part| part.trim().strip_prefix("ahead "))
                        {
                            ahead = value.parse::<usize>().unwrap_or(0);
                        }
                        if let Some(value) = info
                            .split(',')
                            .find_map(|part| part.trim().strip_prefix("behind "))
                        {
                            behind = value.parse::<usize>().unwrap_or(0);
                        }
                    }
                } else if !rest.trim().is_empty() {
                    upstream = Some(rest.trim().to_string());
                }
            } else {
                branch = branch_line
                    .split_whitespace()
                    .next()
                    .unwrap_or("HEAD")
                    .to_string();
            }
            continue;
        }

        let x = line.chars().next().unwrap_or(' ');
        let y = line.chars().nth(1).unwrap_or(' ');
        conflicted |= x == 'U' || y == 'U' || (x == y && matches!(x, 'A' | 'D'));
        let actual_path = line.get(3..).unwrap_or("").to_string();
        let original_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            Some(records.next()?.to_owned())
        } else {
            None
        };

        for (status, staged) in [(x, true), (y, false)] {
            if status == ' ' || (status == '?' && (staged || x != '?')) {
                continue;
            }
            files.push(GitFileEntry {
                status: status.to_string(),
                staged,
                path: actual_path.clone(),
                original_path: if !matches!(status, 'R' | 'C') {
                    None
                } else {
                    original_path.clone()
                },
                additions: None,
                deletions: None,
            });
        }
    }

    let worktree_index = WorktreeIndex::for_status(cwd, &files, include_stats, conflicted);
    let diff_stats = get_working_tree_numstat(
        cwd,
        include_stats && files.iter().any(|file| !file.staged),
        include_stats && files.iter().any(|file| file.staged),
        worktree_index.as_ref(),
        &files,
    );
    if let Some(index) = worktree_index {
        for (old, new) in index.pairs {
            files.retain(|file| file.staged || file.status != "D" || file.path != old);
            if let Some(file) = files
                .iter_mut()
                .find(|file| file.status == "?" && file.path == new)
            {
                file.status = "R".to_owned();
                file.original_path = Some(old);
            }
        }
    }

    let name = cwd.rsplit('/').next().unwrap_or(cwd).to_string();
    for file in &mut files {
        let prefix = if file.staged { "staged" } else { "unstaged" };
        if let Some((additions, deletions)) = diff_stats.get(&format!("{prefix}:{}", file.path)) {
            file.additions = Some(*additions);
            file.deletions = Some(*deletions);
        }
    }

    Some(GitStatusResult {
        revision: String::new(),
        file_presentation: None,
        cwd: cwd.to_string(),
        name,
        branch,
        upstream,
        ahead,
        behind,
        files,
    })
}

fn get_working_tree_numstat(
    cwd: &str,
    unstaged: bool,
    staged: bool,
    index: Option<&WorktreeIndex>,
    files: &[GitFileEntry],
) -> HashMap<String, (usize, usize)> {
    match (unstaged, staged) {
        (false, false) => return HashMap::new(),
        (true, false) => return get_numstat_entries(cwd, false, index, files),
        (false, true) => return get_numstat_entries(cwd, true, None, files),
        (true, true) => {}
    }
    let (mut unstaged, staged) = std::thread::scope(|scope| {
        let unstaged = scope.spawn(|| get_numstat_entries(cwd, false, index, files));
        let staged = scope.spawn(|| get_numstat_entries(cwd, true, None, files));
        (
            unstaged.join().unwrap_or_default(),
            staged.join().unwrap_or_default(),
        )
    });
    unstaged.extend(staged);
    unstaged
}

fn get_numstat_entries(
    cwd: &str,
    staged: bool,
    index: Option<&WorktreeIndex>,
    files: &[GitFileEntry],
) -> HashMap<String, (usize, usize)> {
    // Status already identified both sides of changes and rename candidates.
    // Narrow sparse changes instead of statting the entire tracked tree again.
    // Larger pathspec lists cost more than an unrestricted scan (measured
    // crossover ~128 paths with 20,000 tracked files); bound argv size too.
    let paths: Vec<_> = files
        .iter()
        .filter(|file| file.staged == staged)
        .flat_map(|file| std::iter::once(&file.path).chain(file.original_path.iter()))
        .take(65)
        .collect();
    let paths = if paths.len() <= 64 && paths.iter().map(|path| path.len()).sum::<usize>() <= 16_384
    {
        paths
            .iter()
            .map(|path| format!(":(top,literal){path}"))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut args = vec![
        "--no-literal-pathspecs",
        "diff",
        "--find-renames",
        "--numstat",
        "-z",
    ];
    if staged {
        args.push("--cached");
    }
    if !paths.is_empty() {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    let prefix = if staged { "staged" } else { "unstaged" };
    let output = match index {
        Some(index) => index.git(cwd, &args),
        None => run_git(&args, cwd),
    };
    parse_numstat(output.as_deref().unwrap_or_default().split('\0'))
        .into_iter()
        .map(|(path, counts)| (format!("{prefix}:{path}"), counts))
        .collect()
}

fn parse_numstat<'a>(
    mut records: impl Iterator<Item = &'a str>,
) -> HashMap<String, (usize, usize)> {
    let mut stats = HashMap::new();
    while let Some(record) = records.next().filter(|record| !record.is_empty()) {
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            break;
        };
        let path = if path.is_empty() {
            let (Some(_old), Some(new)) = (records.next(), records.next()) else {
                break;
            };
            new
        } else {
            path
        };
        stats.insert(
            path.to_owned(),
            (added.parse().unwrap_or(0), removed.parse().unwrap_or(0)),
        );
    }
    stats
}

fn graph_ref_kind_order(kind: &GitGraphRefKind) -> usize {
    match kind {
        GitGraphRefKind::Head => 0,
        GitGraphRefKind::LocalBranch => 1,
        GitGraphRefKind::RemoteBranch => 2,
        GitGraphRefKind::Tag => 3,
        GitGraphRefKind::Stash => 4,
    }
}

fn get_graph_refs_with_worktrees(
    cwd: &str,
    worktrees: &[GitWorktree],
) -> HashMap<String, Vec<GitGraphRef>> {
    let current_worktree = worktrees.iter().find(|worktree| worktree.is_current);
    let (current_head, current_oid) = if let Some(worktree) = current_worktree {
        (
            worktree
                .branch
                .as_ref()
                .map(|branch| format!("refs/heads/{branch}")),
            Some(worktree.head.clone()),
        )
    } else {
        (
            run_git(&["symbolic-ref", "-q", "HEAD"], cwd).map(|value| value.trim().to_string()),
            run_git(&["rev-parse", "--verify", "HEAD"], cwd).map(|value| value.trim().to_string()),
        )
    };
    let worktree_paths = worktrees
        .iter()
        .filter_map(|worktree| {
            worktree
                .branch
                .as_ref()
                .map(|branch| (format!("refs/heads/{branch}"), worktree.path.clone()))
        })
        .collect::<HashMap<_, _>>();
    let raw = run_git(
        &[
            "for-each-ref",
            "--format=%(refname)%09%(objectname)%09%(*objectname)%09%(symref)%09%(upstream:short)%09%(upstream:track)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
            "refs/stash",
        ],
        cwd,
    )
    .unwrap_or_default();
    let mut refs_by_target = HashMap::<String, Vec<GitGraphRef>>::new();

    for line in raw.lines().filter(|line| !line.is_empty()) {
        let mut fields = line.splitn(6, '\t');
        let full_name = fields.next().unwrap_or("").to_string();
        let object_name = fields.next().unwrap_or("");
        let peeled_object_name = fields.next().unwrap_or("");
        let symbolic_target = fields.next().unwrap_or("");
        let upstream = fields.next().filter(|value| !value.is_empty());
        let tracking = fields.next().unwrap_or_default();
        let tracking_value = |label: &str| {
            tracking
                .trim_matches(['[', ']'])
                .split(',')
                .map(str::trim)
                .find_map(|part| part.strip_prefix(label)?.parse::<usize>().ok())
        };
        if full_name.is_empty() || object_name.is_empty() || !symbolic_target.is_empty() {
            continue;
        }
        let target = if peeled_object_name.is_empty() {
            object_name
        } else {
            peeled_object_name
        }
        .to_string();
        let is_head = current_head.as_deref() == Some(full_name.as_str());
        let (kind, display_name, remote_name) = if full_name == "refs/stash" {
            (GitGraphRefKind::Stash, "stash".to_string(), None)
        } else if let Some(name) = full_name.strip_prefix("refs/heads/") {
            (
                if is_head {
                    GitGraphRefKind::Head
                } else {
                    GitGraphRefKind::LocalBranch
                },
                name.to_string(),
                None,
            )
        } else if let Some(name) = full_name.strip_prefix("refs/remotes/") {
            (
                GitGraphRefKind::RemoteBranch,
                name.to_string(),
                name.split('/').next().map(ToOwned::to_owned),
            )
        } else if let Some(name) = full_name.strip_prefix("refs/tags/") {
            (GitGraphRefKind::Tag, name.to_string(), None)
        } else {
            continue;
        };
        refs_by_target
            .entry(target.clone())
            .or_default()
            .push(GitGraphRef {
                full_name: full_name.clone(),
                label: remote_name
                    .as_ref()
                    .and_then(|remote| display_name.strip_prefix(&format!("{remote}/")))
                    .unwrap_or(&display_name)
                    .to_owned(),
                display_name,
                kind,
                target,
                remote_name,
                is_head,
                worktree_path: worktree_paths.get(&full_name).cloned(),
                upstream: upstream.map(ToOwned::to_owned),
                ahead: tracking_value("ahead "),
                behind: tracking_value("behind "),
            });
    }

    if current_head.is_none() {
        if let Some(target) = current_oid {
            let label = format!("HEAD detached at {}", &target[..target.len().min(7)]);
            refs_by_target
                .entry(target.clone())
                .or_default()
                .push(GitGraphRef {
                    full_name: "HEAD".to_string(),
                    display_name: label.clone(),
                    label,
                    kind: GitGraphRefKind::Head,
                    target,
                    remote_name: None,
                    is_head: true,
                    worktree_path: worktrees
                        .iter()
                        .find(|worktree| worktree.is_current)
                        .map(|worktree| worktree.path.clone()),
                    upstream: None,
                    ahead: None,
                    behind: None,
                });
        }
    }

    for refs in refs_by_target.values_mut() {
        refs.sort_by(|a, b| {
            graph_ref_kind_order(&a.kind)
                .cmp(&graph_ref_kind_order(&b.kind))
                .then_with(|| a.display_name.cmp(&b.display_name))
        });
    }
    refs_by_target
}

fn parse_graph_record(
    record: &str,
    refs_by_target: &HashMap<String, Vec<GitGraphRef>>,
) -> GraphCommit {
    let mut parts = record.splitn(11, '\x1f');
    let hash = parts.next().unwrap_or("").to_string();
    GraphCommit {
        refs: refs_by_target.get(&hash).cloned().unwrap_or_default(),
        hash,
        parents: parts
            .next()
            .unwrap_or("")
            .split(' ')
            .filter(|part| !part.is_empty())
            .map(|part| part.to_string())
            .collect(),
        message: parts.next().unwrap_or("").to_string(),
        body: parts.next().unwrap_or("").trim().to_string(),
        author: parts.next().unwrap_or("").to_string(),
        author_email: parts.next().unwrap_or("").to_string(),
        committer: parts.next().unwrap_or("").to_string(),
        committer_email: parts.next().unwrap_or("").to_string(),
        date: parts.next().unwrap_or("").to_string(),
        authored_at: parts.next().unwrap_or("").to_string(),
        committed_at: parts.next().unwrap_or("").to_string(),
        ..Default::default()
    }
}

/// A stash commit is a presentation item; its second and optional third
/// parents are implementation commits for the index and untracked files.
/// Keep the base parent so the stash remains attached to history, but do not
/// expose those plumbing commits as ordinary rows.
fn collapse_stash_internal_commits(commits: &mut Vec<GraphCommit>, stashes: &[GitStash]) {
    let stash_hashes = stashes
        .iter()
        .map(|stash| stash.hash.as_str())
        .collect::<HashSet<_>>();
    let mut internal_hashes = HashSet::new();
    for commit in commits.iter_mut() {
        if !stash_hashes.contains(commit.hash.as_str()) {
            continue;
        }
        internal_hashes.extend(commit.parents.iter().skip(1).cloned());
        commit.parents.truncate(1);
    }
    commits.retain(|commit| !internal_hashes.contains(&commit.hash));
}

fn repository_snapshot_state(cwd: &str) -> (GitRepositorySnapshotState, Option<String>) {
    let git_dir = git_exec::command()
        .args(["rev-parse", "--git-dir"])
        .current_dir(cwd)
        .output();
    match git_dir {
        Err(error) => {
            return (
                GitRepositorySnapshotState::CommandFailed,
                Some(error.to_string()),
            );
        }
        Ok(output) if !output.status.success() => {
            return (GitRepositorySnapshotState::NonRepository, None);
        }
        Ok(_) => {}
    }

    let has_head = git_exec::command()
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .current_dir(cwd)
        .output()
        .is_ok_and(|output| output.status.success());
    if has_head {
        return (GitRepositorySnapshotState::Ready, None);
    }
    let has_symbolic_head = git_exec::command()
        .args(["symbolic-ref", "-q", "HEAD"])
        .current_dir(cwd)
        .output()
        .is_ok_and(|output| output.status.success());
    if has_symbolic_head {
        (GitRepositorySnapshotState::Unborn, None)
    } else {
        (GitRepositorySnapshotState::Empty, None)
    }
}

pub struct GitGraphInput {
    pub worktrees: Vec<GitWorktree>,
    pub revision: String,
    pub operation: GitRepositoryOperationState,
    refs_by_target: HashMap<String, Vec<GitGraphRef>>,
    stashes: Vec<GitStash>,
}

pub fn prepare_git_graph(cwd: &str) -> GitGraphInput {
    let mut worktrees = get_git_worktrees(cwd);
    let (operation, refs_by_target, stashes, statuses) = std::thread::scope(|scope| {
        let deadline = git_exec::current_git_deadline();
        let stashes = scope
            .spawn(move || git_exec::with_git_deadline_until(deadline, || get_git_stashes(cwd)));
        let operation = scope.spawn(move || {
            git_exec::with_git_deadline_until(deadline, || get_git_repository_operation_state(cwd))
        });
        let worktrees_for_refs = &worktrees;
        let refs = scope.spawn(move || {
            git_exec::with_git_deadline_until(deadline, || {
                get_graph_refs_with_worktrees(cwd, worktrees_for_refs)
            })
        });
        let mut statuses = Vec::with_capacity(worktrees.len());
        for chunk in worktrees.chunks(4) {
            let tasks = chunk
                .iter()
                .skip(1)
                .map(|worktree| {
                    scope.spawn(move || {
                        git_exec::with_git_deadline_until(deadline, || {
                            (!worktree.bare && (!worktree.locked || worktree.is_current))
                                .then(|| get_git_status(&worktree.path))
                                .flatten()
                        })
                    })
                })
                .collect::<Vec<_>>();
            let first = &chunk[0];
            statuses.push(
                (!first.bare && (!first.locked || first.is_current))
                    .then(|| get_git_status(&first.path))
                    .flatten(),
            );
            statuses.extend(
                tasks
                    .into_iter()
                    .map(|task| task.join().expect("Git status worker panicked")),
            );
        }
        (
            operation.join().expect("Git operation worker panicked"),
            refs.join().expect("Git refs worker panicked"),
            stashes.join().expect("Git stash worker panicked"),
            statuses,
        )
    });
    let ordered_refs = refs_by_target
        .iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut parts = vec![
        serde_json::to_string(&ordered_refs).unwrap_or_default(),
        format!("{operation:?}"),
        serde_json::to_string(&stashes).unwrap_or_default(),
    ];
    for (worktree, status) in worktrees.iter_mut().zip(statuses) {
        worktree.change_summary = status.as_ref().map(GitStatusResult::change_summary);
        worktree.status = status;
    }
    parts.push(serde_json::to_string(&worktrees).unwrap_or_default());
    GitGraphInput {
        worktrees,
        revision: stable_revision_token(&parts),
        operation,
        refs_by_target,
        stashes,
    }
}

pub fn get_git_graph_snapshot_with_query(
    cwd: &str,
    limit: usize,
    input: GitGraphInput,
    query: &str,
) -> GitGraphSnapshot {
    let (state, state_error) = repository_snapshot_state(cwd);
    if matches!(
        state,
        GitRepositorySnapshotState::NonRepository | GitRepositorySnapshotState::CommandFailed
    ) {
        return GitGraphSnapshot {
            revision: stable_revision_token(&[cwd.to_string()]),
            operation: input.operation,
            state,
            state_error,
            ..Default::default()
        };
    }
    let worktrees = input.worktrees;
    let stashes = input.stashes;
    let requested_history = limit
        .saturating_add(1)
        .saturating_add(stashes.len().saturating_mul(2));
    let history_matches =
        match graph_semantics::read_history(cwd, requested_history, query, input.refs_by_target) {
            Ok(commits) => commits,
            Err(error) => {
                eprintln!("[git-graph] {error}");
                return GitGraphSnapshot {
                    worktrees,
                    stashes,
                    revision: stable_revision_token(&[cwd.to_string(), error.clone()]),
                    operation: input.operation,
                    state: GitRepositorySnapshotState::CommandFailed,
                    state_error: Some(error),
                    ..Default::default()
                };
            }
        };
    let history_order: HashMap<_, _> = history_matches
        .iter()
        .map(|(commit, order)| (commit.hash.clone(), *order))
        .collect();
    let mut semantic_commits: Vec<_> = history_matches
        .into_iter()
        .map(|(commit, _)| commit)
        .collect();
    collapse_stash_internal_commits(&mut semantic_commits, &stashes);
    let has_more = semantic_commits.len() > limit;
    semantic_commits.truncate(limit);

    // A worktree's index and working directory are not commits. Insert a
    // synthetic child before its real HEAD. Insert the current WIP last at
    // row zero, above stashes and linked worktrees, before calculating lanes.
    for worktree in worktrees
        .iter()
        .rev()
        .filter(|worktree| !worktree.is_current)
        .chain(worktrees.iter().filter(|worktree| worktree.is_current))
        .filter(|_| query.trim().is_empty())
    {
        let has_changes = worktree
            .status
            .as_ref()
            .is_some_and(|status| !status.files.is_empty());
        if !has_changes {
            continue;
        }
        let head_index = if worktree.is_current {
            0
        } else {
            let Some(index) = semantic_commits
                .iter()
                .position(|commit| commit.hash == worktree.head)
            else {
                // The linked worktree belongs beside its HEAD, not above
                // unrelated newer history when that HEAD is not loaded.
                continue;
            };
            index
        };
        let identity = if worktree.is_current {
            format!("inferay-wip-current:{}", worktree.path)
        } else {
            format!("inferay-wip-linked:{}", worktree.path)
        };
        semantic_commits.insert(
            head_index,
            GraphCommit {
                hash: identity,
                message: "Uncommitted changes".to_string(),
                change_summary: worktree.change_summary.clone(),

                author: "Workspace".to_string(),

                committer: "Workspace".to_string(),

                date: "Now".to_string(),

                parents: (!worktree.head.is_empty()
                    && !worktree.head.bytes().all(|byte| byte == b'0'))
                .then(|| worktree.head.clone())
                .into_iter()
                .collect(),

                ..Default::default()
            },
        );
    }

    let stash_names = stashes
        .iter()
        .map(|stash| (stash.hash.as_str(), stash.name.as_str()))
        .collect::<HashMap<_, _>>();
    for commit in &mut semantic_commits {
        if stash_names.contains_key(commit.hash.as_str()) {
            commit.item_kind = GitGraphItemKind::Stash;
        }
    }
    let (mut commits, rows) = layout_graph(semantic_commits);
    for commit in &mut commits {
        commit.navigation.history_order = history_order.get(&commit.hash).copied();
        if let Some(stash_name) = stash_names.get(commit.hash.as_str()) {
            commit.id = format!("stash:{stash_name}");
            commit.item_kind = GitGraphItemKind::Stash;
            commit.stash_name = Some((*stash_name).to_string());
        }
    }
    let ancestry = graph_semantics::prepare(&mut commits);
    GitGraphSnapshot {
        ancestry,
        commits,
        rows,
        has_more,
        worktrees,
        stashes,
        revision: input.revision,
        operation: input.operation,
        state,
        state_error,
    }
}

#[derive(Default)]
struct GraphLaneAllocator {
    reservations: HashMap<String, usize>,
    columns_to_free_when_found: HashMap<String, Vec<usize>>,
    columns_used: Vec<bool>,
    has_merge_node_child: HashSet<String>,
}

impl GraphLaneAllocator {
    fn first_free_column(&mut self) -> usize {
        if let Some(column) = self.columns_used.iter().position(|used| !*used) {
            self.columns_used[column] = true;
            return column;
        }
        self.columns_used.push(true);
        self.columns_used.len() - 1
    }

    fn schedule_column_release(&mut self, hash: &str, column: usize) {
        self.columns_to_free_when_found
            .entry(hash.to_string())
            .or_default()
            .push(column);
    }

    fn reservation_column(&self, hash: &str) -> Option<usize> {
        self.reservations.get(hash).copied()
    }

    fn assign_column(&mut self, commit: &GraphCommit) -> usize {
        // GitKraken reserves one preferred column per future commit. Other
        // children may still carry duplicate edges to the same hash, but only
        // the reservation decides where that commit's node will eventually be
        // drawn. Displaced duplicate columns are released at the parent row,
        // never early, so long rails remain stable across the intervening rows.
        self.has_merge_node_child.remove(&commit.hash);
        if let Some(columns) = self.columns_to_free_when_found.remove(&commit.hash) {
            for column in columns {
                if let Some(used) = self.columns_used.get_mut(column) {
                    *used = false;
                }
            }
        }

        let current_reservation = self.reservations.remove(&commit.hash);
        let commit_column = current_reservation.unwrap_or_else(|| self.first_free_column());

        for (parent_index, parent) in commit.parents.iter().enumerate() {
            if commit.parents.len() > 1 {
                self.has_merge_node_child.insert(parent.clone());
            }

            let existing_parent = self.reservations.get(parent).copied();
            if parent_index == 0 && existing_parent.is_some_and(|column| column != commit_column) {
                let existing_parent = existing_parent.expect("checked above");
                if existing_parent > commit_column && !self.has_merge_node_child.contains(parent) {
                    self.reservations.insert(parent.clone(), commit_column);
                    self.schedule_column_release(parent, existing_parent);
                } else {
                    self.schedule_column_release(parent, commit_column);
                }
            } else if existing_parent.is_none() {
                let parent_column = if parent_index == 0 {
                    commit_column
                } else {
                    self.first_free_column()
                };
                self.reservations.insert(parent.clone(), parent_column);
            }
        }

        commit_column
    }
}

fn graph_lane_color(column: usize) -> usize {
    column % GRAPH_LANE_COUNT
}

fn layout_graph(mut commits: Vec<GraphCommit>) -> (Vec<GraphCommit>, Vec<GraphRow>) {
    // A lane is one pending child -> parent edge, not one target commit. Two
    // children can therefore carry separate lanes to the same parent. Keeping
    // those edges distinct until the parent's row is the key behavior behind
    // GitKraken's long rails and its characteristic convergence geometry.
    //
    // Empty slots are intentionally retained. Compressing the vector whenever
    // a lane ends makes every lane to its right jump sideways on that row;
    // stable holes can be reused by later tips without moving unresolved rails.
    let mut active_lanes: Vec<Option<(String, bool)>> = Vec::new();
    let mut lane_allocator = GraphLaneAllocator::default();
    let mut graph_rows = Vec::with_capacity(commits.len());

    let hashes: Vec<String> = commits.iter().map(|commit| commit.hash.clone()).collect();
    // Edges that leave a merge for a parent on the very next row, by parent:
    // they join it there from the merge's own column.
    let mut joins: HashMap<String, Vec<usize>> = HashMap::new();
    for (row_index, commit) in commits.iter_mut().enumerate() {
        let incoming_columns = active_lanes
            .iter()
            .enumerate()
            .filter_map(|(column, lane)| {
                lane.as_ref()
                    .is_some_and(|lane| lane.0 == commit.hash)
                    .then_some(column)
            })
            .collect::<Vec<_>>();
        let commit_column = lane_allocator.assign_column(commit);
        let has_incoming_lane = incoming_columns.contains(&commit_column);
        if active_lanes.len() <= commit_column {
            active_lanes.resize(commit_column + 1, None);
        }
        let commit_color = graph_lane_color(commit_column);
        if !has_incoming_lane {
            active_lanes[commit_column] = Some((commit.hash.clone(), false));
        }

        let (id, item_kind, hash, worktree_path) =
            if let Some(path) = commit.hash.strip_prefix("inferay-wip-current:") {
                (
                    "wip".to_string(),
                    GitGraphItemKind::WorktreeWip,
                    commit.parents.first().cloned().unwrap_or_default(),
                    Some(path.to_string()),
                )
            } else if let Some(path) = commit.hash.strip_prefix("inferay-wip-linked:") {
                (
                    format!("wip:{path}"),
                    GitGraphItemKind::WorktreeWip,
                    commit.parents.first().cloned().unwrap_or_default(),
                    Some(path.to_string()),
                )
            } else {
                (
                    commit.hash.clone(),
                    commit.item_kind.clone(),
                    commit.hash.clone(),
                    None,
                )
            };

        let dashed = item_kind != GitGraphItemKind::Commit;
        let incoming_dashed = active_lanes[commit_column]
            .as_ref()
            .is_some_and(|lane| lane.1);
        let has_first_parent = !commit.parents.is_empty();
        let mut rails = active_lanes
            .iter()
            .enumerate()
            .filter_map(|(column, lane)| {
                if column == commit_column || lane.as_ref()?.0 == commit.hash {
                    return None;
                }
                Some(GraphRail {
                    dashed: lane.as_ref()?.1,
                    column,
                    color_index: graph_lane_color(column),
                    starts_at_node: false,
                    ends_at_node: false,
                })
            })
            .collect::<Vec<_>>();
        if has_incoming_lane && has_first_parent && incoming_dashed != dashed {
            rails.push(GraphRail {
                column: commit_column,
                color_index: commit_color,
                starts_at_node: false,
                ends_at_node: true,
                dashed: incoming_dashed,
            });
            rails.push(GraphRail {
                column: commit_column,
                color_index: commit_color,
                starts_at_node: true,
                ends_at_node: false,
                dashed,
            });
        } else if has_incoming_lane || has_first_parent {
            rails.push(GraphRail {
                column: commit_column,
                color_index: commit_color,
                starts_at_node: !has_incoming_lane,
                ends_at_node: !has_first_parent,
                dashed: if has_incoming_lane {
                    incoming_dashed
                } else {
                    dashed
                },
            });
        }
        rails.sort_by_key(|rail| rail.column);

        let mut transitions = Vec::new();
        let mut convergences = incoming_columns
            .iter()
            .copied()
            .filter(|column| *column != commit_column)
            .map(|column| GraphTransition {
                dashed: active_lanes[column].as_ref().is_some_and(|lane| lane.1),
                from_column: column,
                to_column: commit_column,
                color_index: graph_lane_color(column),
            })
            .collect::<Vec<_>>();
        convergences.extend(
            joins
                .remove(&commit.hash)
                .into_iter()
                .flatten()
                .map(|column| GraphTransition {
                    dashed: false,
                    from_column: column,
                    to_column: commit_column,
                    color_index: graph_lane_color(column),
                }),
        );

        for column in &incoming_columns {
            active_lanes[*column] = None;
        }
        if incoming_columns.is_empty() {
            active_lanes[commit_column] = None;
        }
        if let Some(first_parent) = commit.parents.first() {
            // First-parent continuity belongs to the child lane even when
            // another child already targets the same parent. The duplicate is
            // resolved only when that parent row is reached.
            active_lanes[commit_column] = Some((first_parent.clone(), dashed));
        }

        for parent in commit.parents.iter().skip(1) {
            let mut parent_column = lane_allocator
                .reservation_column(parent)
                .expect("every additional parent receives a lane reservation");
            // A commit's edge never rides a dashed work-in-progress lane. A
            // parent on the next row is joined straight from this column;
            // a farther one gets a lane of its own to its row.
            if !dashed
                && active_lanes
                    .get(parent_column)
                    .and_then(Option::as_ref)
                    .is_some_and(|lane| lane.1)
            {
                if hashes.get(row_index + 1) == Some(parent) {
                    joins.entry(parent.clone()).or_default().push(commit_column);
                    continue;
                }
                parent_column = lane_allocator.first_free_column();
                lane_allocator.schedule_column_release(parent, parent_column);
            }
            if active_lanes.len() <= parent_column {
                active_lanes.resize(parent_column + 1, None);
            }
            if active_lanes[parent_column].is_none() {
                active_lanes[parent_column] = Some((parent.clone(), dashed));
            }
            if parent_column != commit_column {
                transitions.push(GraphTransition {
                    dashed,
                    from_column: commit_column,
                    to_column: parent_column,
                    color_index: graph_lane_color(parent_column),
                });
            }
        }

        while active_lanes.last().is_some_and(Option::is_none) {
            active_lanes.pop();
        }

        transitions.sort_by_key(|transition| (transition.from_column, transition.to_column));
        transitions.dedup_by(|a, b| {
            a.from_column == b.from_column
                && a.to_column == b.to_column
                && a.color_index == b.color_index
        });

        graph_rows.push(GraphRow {
            row: row_index,
            rails,
            transitions,
            convergences,
            truncated_edges: Vec::new(),
        });

        commit.navigation = GraphNavigation::default();
        commit.id = id;
        commit.item_kind = item_kind;
        commit.hash = hash;
        commit.worktree_path = worktree_path;
        commit.stash_name = None;
        commit.column = commit_column;
        commit.color_index = commit_color;
    }

    if let Some(last_row) = graph_rows.last_mut() {
        last_row.truncated_edges = active_lanes
            .iter()
            .enumerate()
            .filter_map(|(column, lane)| {
                lane.as_ref().map(|lane| GraphRail {
                    dashed: lane.1,
                    column,
                    color_index: graph_lane_color(column),
                    starts_at_node: false,
                    ends_at_node: false,
                })
            })
            .collect();
    }

    (commits, graph_rows)
}

#[cfg(test)]
mod graph_layout_tests {
    use super::*;

    #[test]
    fn repository_totals_count_work_in_every_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        let cwd = root.to_str().unwrap();
        let git = |args: &[&str]| run_git(args, cwd).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "Base"]);
        let linked = root.parent().unwrap().join("linked");
        git(&["worktree", "add", "-b", "side", linked.to_str().unwrap()]);
        assert_eq!(
            get_repository_change_summary(cwd),
            Some(GitChangeSummary::default())
        );
        std::fs::write(linked.join("file.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("file.txt"), "changed\n").unwrap();
        assert_eq!(
            get_repository_change_summary(cwd),
            Some(GitChangeSummary {
                files: 2,
                additions: 3,
                deletions: 1
            }),
            "the main checkout's change and the linked worktree's both count"
        );
    }

    #[test]
    fn history_files_preserve_literal_paths_counts_and_selected_merge_parent() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        let unusual = [
            "tab\tname",
            "line\nbreak",
            "unicode-é.txt",
            "literal => arrow.txt",
        ];
        for name in unusual {
            std::fs::write(root.path().join(name), "first\nsecond\nthird\n").unwrap();
        }
        std::fs::write(root.path().join("old.txt"), "rename me\n").unwrap();
        std::fs::write(root.path().join("deleted.txt"), "delete me\n").unwrap();
        std::fs::write(root.path().join("binary.dat"), b"old\0data").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let initial = get_git_commit_details_for_parent(cwd, &base, None).unwrap();
        assert_eq!(initial.files.len(), 7);
        for name in unusual {
            let file = initial.files.iter().find(|file| file.path == name).unwrap();
            assert_eq!(
                (file.status.as_str(), file.additions, file.deletions),
                ("A", 3, 0)
            );
            std::fs::write(root.path().join(name), "first\nchanged\nthird\nadded\n").unwrap();
        }
        std::fs::rename(
            root.path().join("old.txt"),
            root.path().join("renamed\tfile.txt"),
        )
        .unwrap();
        std::fs::remove_file(root.path().join("deleted.txt")).unwrap();
        std::fs::write(root.path().join("binary.dat"), b"new\0data").unwrap();
        std::fs::write(root.path().join("new.txt"), "new\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "changes"]);
        let head = git(&["rev-parse", "HEAD"]);
        let details = get_git_commit_details_for_parent(cwd, &head, None).unwrap();
        assert_eq!(details.files.len(), 8);
        for name in unusual {
            let file = details.files.iter().find(|file| file.path == name).unwrap();
            assert_eq!(
                (file.status.as_str(), file.additions, file.deletions),
                ("M", 2, 1)
            );
        }
        for (name, status, added, removed) in [
            ("binary.dat", "M", 0, 0),
            ("deleted.txt", "D", 0, 1),
            ("new.txt", "A", 1, 0),
            ("renamed\tfile.txt", "R", 0, 0),
        ] {
            let file = details.files.iter().find(|file| file.path == name).unwrap();
            assert_eq!(
                (file.status.as_str(), file.additions, file.deletions),
                (status, added, removed)
            );
        }
        let renamed = details
            .files
            .iter()
            .find(|file| file.status == "R")
            .unwrap();
        assert_eq!(renamed.original_path.as_deref(), Some("old.txt"));
        assert_eq!(
            get_git_comparison_details(cwd, &base, &head).unwrap().files,
            details.files
        );
        let index_before = std::fs::read(root.path().join(".git/index")).unwrap();
        assert_eq!(
            get_git_worktree_comparison_details(
                &AllowedPaths::new(root.path(), root.path(), root.path()).unwrap(),
                cwd,
                &base
            )
            .unwrap()
            .files,
            details.files
        );
        assert_eq!(
            std::fs::read(root.path().join(".git/index")).unwrap(),
            index_before
        );
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        let merge = git(&[
            "commit-tree",
            &tree,
            "-p",
            &base,
            "-p",
            &head,
            "-m",
            "merge",
        ]);
        assert_eq!(
            get_git_commit_details_for_parent(cwd, &merge, Some(&base))
                .unwrap()
                .files,
            details.files
        );
        assert!(
            get_git_commit_details_for_parent(cwd, &merge, Some(&head))
                .unwrap()
                .files
                .is_empty()
        );
        assert_eq!(
            get_git_commit_details_for_parent(cwd, &merge, Some("not-a-parent"))
                .unwrap()
                .files,
            details.files
        );
    }

    #[test]
    fn current_ref_matches_branch_and_detached_worktree_head() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = root.path().canonicalize().unwrap();
        let cwd = canonical_root.to_str().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.path().join("file.txt"), "content\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-m", "Initial"]);
        let head = current_git_head(cwd).unwrap();
        let subdirectory = canonical_root.join("nested");
        std::fs::create_dir(&subdirectory).unwrap();
        let worktrees = get_git_worktrees(subdirectory.to_str().unwrap());
        assert_eq!(
            worktrees
                .iter()
                .filter(|worktree| worktree.is_current)
                .count(),
            1
        );
        assert_eq!(
            worktrees
                .iter()
                .find(|worktree| worktree.is_current)
                .unwrap()
                .path,
            cwd
        );

        let refs = get_graph_refs_with_worktrees(cwd, &get_git_worktrees(cwd));
        let current = refs[&head]
            .iter()
            .find(|reference| reference.is_head)
            .unwrap();
        assert_eq!(current.full_name, "refs/heads/main");
        assert_eq!(current.kind, GitGraphRefKind::Head);
        let details = get_git_commit_details_for_parent(cwd, &head, None).unwrap();
        assert_eq!(details.files.len(), 1);

        git(&["checkout", "--detach", "HEAD"]);
        let refs = get_graph_refs_with_worktrees(cwd, &get_git_worktrees(cwd));
        let current = refs[&head]
            .iter()
            .find(|reference| reference.is_head)
            .unwrap();
        assert_eq!(current.full_name, "HEAD");
        assert_eq!(current.kind, GitGraphRefKind::Head);
        assert_eq!(current.worktree_path.as_deref(), Some(cwd));
    }

    #[test]
    fn current_wip_precedes_stashes_and_linked_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "commit.gpgsign", "false"]);
        let file = root.path().join("file.txt");
        std::fs::write(&file, "original\n").unwrap();
        git(&["add", "file.txt"]);
        git(&["commit", "-m", "Initial"]);
        std::fs::write(&file, "stashed\n").unwrap();
        git(&["stash", "push"]);
        let linked = root.path().join("linked");
        git(&["worktree", "add", "-b", "linked", linked.to_str().unwrap()]);
        std::fs::write(root.path().join(".git/info/exclude"), "linked/\n").unwrap();
        std::fs::write(linked.join("file.txt"), "linked changes\n").unwrap();
        std::fs::write(&file, "current changes\n").unwrap();
        let head = current_git_head(cwd).unwrap();

        // Worktree enumeration order must not move another WIP above the current one.
        for reverse in [false, true] {
            let mut input = prepare_git_graph(cwd);
            if reverse {
                input.worktrees.reverse();
            }
            let snapshot = get_git_graph_snapshot_with_query(cwd, 100, input, "");
            assert_eq!(snapshot.commits[0].id, "wip");
            assert_eq!(snapshot.commits[0].parents, std::slice::from_ref(&head));
            assert_eq!(snapshot.commits[1].item_kind, GitGraphItemKind::Stash);
            assert_eq!(snapshot.commits[1].parents, std::slice::from_ref(&head));
            assert_eq!(snapshot.commits[2].item_kind, GitGraphItemKind::WorktreeWip);
            assert_eq!(snapshot.commits[3].hash, head);
            assert_eq!(snapshot.commits.len(), 4);
            assert_eq!(snapshot.rows.len(), 4);
            let summary = snapshot.commits[0].change_summary.as_ref().unwrap();
            assert_eq!(
                (summary.files, summary.additions, summary.deletions),
                (1, 1, 1)
            );
            for tree in &snapshot.worktrees {
                assert_eq!(tree.change_summary.as_ref(), Some(summary));
            }
            assert!(snapshot.rows[0].rails.iter().all(|rail| rail.dashed));
            assert!(snapshot.rows[1].rails.iter().all(|rail| rail.dashed));
            assert!(snapshot.rows[3].convergences.iter().all(|edge| edge.dashed));
        }
        git(&["add", "file.txt"]);
        git(&["commit", "-m", "Newer main commit"]);
        let page = get_git_graph_snapshot_with_query(cwd, 1, prepare_git_graph(cwd), "");
        assert!(
            !page
                .commits
                .iter()
                .any(|commit| commit.item_kind == GitGraphItemKind::WorktreeWip
                    && commit.id != "wip")
        );
        let full = get_git_graph_snapshot_with_query(cwd, 100, prepare_git_graph(cwd), "");
        let wip = full
            .commits
            .iter()
            .position(|commit| {
                commit.item_kind == GitGraphItemKind::WorktreeWip && commit.id != "wip"
            })
            .unwrap();
        assert_eq!(full.commits[wip + 1].hash, head);
    }

    #[test]
    fn reset_keeps_wip_above_stashed_history_on_a_separate_lane() {
        for mode in ["--soft", "--mixed"] {
            let root = tempfile::tempdir().unwrap();
            let cwd = root.path().to_str().unwrap();
            let git = |args: &[&str]| {
                let output = Command::new("git")
                    .args(args)
                    .current_dir(root.path())
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            git(&["init", "-b", "main"]);
            git(&["config", "user.email", "fixture@example.invalid"]);
            git(&["config", "user.name", "Fixture"]);
            git(&["config", "commit.gpgsign", "false"]);
            let file = root.path().join("file.txt");
            for contents in ["base\n", "middle\n", "tip\n"] {
                std::fs::write(&file, contents).unwrap();
                git(&["add", "file.txt"]);
                git(&["commit", "-m", contents.trim()]);
            }
            std::fs::write(&file, "stashed\n").unwrap();
            git(&["stash", "push"]);
            let before = prepare_git_graph(cwd);
            assert_eq!(
                before.worktrees[0].change_summary,
                Some(GitChangeSummary::default())
            );
            git(&["reset", mode, "HEAD~2"]);
            let input = prepare_git_graph(cwd);
            assert_ne!(input.revision, before.revision);
            let snapshot = get_git_graph_snapshot_with_query(cwd, 100, input, "");
            let commits = &snapshot.commits;
            assert_eq!(commits.len(), 5);
            assert_eq!(commits[0].id, "wip");
            assert_eq!(commits[1].item_kind, GitGraphItemKind::Stash);
            assert_eq!(commits[2].message, "tip");
            assert_eq!(commits[3].message, "middle");
            assert_eq!(commits[4].message, "base");
            assert_eq!(commits[0].parents, [commits[4].hash.clone()]);
            assert_eq!(commits[0].change_summary.as_ref().unwrap().files, 1);
            assert_eq!(
                commits.iter().map(|c| c.column).collect::<Vec<_>>(),
                [0, 1, 1, 1, 0]
            );
            for row in &snapshot.rows[..4] {
                assert!(row.rails.iter().any(|rail| rail.column == 0 && rail.dashed));
            }
            assert!(snapshot.rows[1].rails.iter().all(|rail| rail.dashed));
            assert!(
                snapshot.rows[2]
                    .rails
                    .iter()
                    .any(|rail| rail.column == 1 && rail.dashed && rail.ends_at_node)
            );
            assert!(
                snapshot.rows[3]
                    .rails
                    .iter()
                    .any(|rail| rail.column == 1 && !rail.dashed)
            );
            assert!(commits[4].refs.iter().any(|reference| reference.is_head));
        }
    }

    #[test]
    fn synthetic_edge_stops_dashing_at_its_parent() {
        let (_, rows) = layout_graph(vec![
            GraphCommit {
                hash: "inferay-wip-current:/repo".into(),
                parents: vec!["head".into()],
                ..Default::default()
            },
            GraphCommit {
                hash: "head".into(),
                parents: vec!["root".into()],
                ..Default::default()
            },
            GraphCommit {
                hash: "root".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(rows[1].rails.len(), 2);
        assert!(rows[1].rails[0].dashed && rows[1].rails[0].ends_at_node);
        assert!(!rows[1].rails[1].dashed && rows[1].rails[1].starts_at_node);
        assert!(!rows[2].rails[0].dashed);
    }

    #[test]
    fn separate_child_lanes_converge_at_the_parent_and_preserve_truncated_edges() {
        let input: Vec<_> = [("a", "c"), ("b", "c"), ("c", "d")]
            .into_iter()
            .map(|(hash, parent)| GraphCommit {
                hash: hash.into(),
                parents: vec![parent.into()],
                ..Default::default()
            })
            .collect();
        let (commits, rows) = layout_graph(input.clone());
        assert_eq!(
            commits
                .iter()
                .map(|commit| commit.column)
                .collect::<Vec<_>>(),
            [0, 1, 0]
        );
        assert_eq!(
            rows[1]
                .rails
                .iter()
                .map(|rail| (rail.column, rail.starts_at_node, rail.ends_at_node))
                .collect::<Vec<_>>(),
            [(0, false, false), (1, true, false)]
        );
        assert_eq!(
            rows[2].convergences,
            [GraphTransition {
                dashed: false,
                from_column: 1,
                to_column: 0,
                color_index: graph_lane_color(1)
            }]
        );
        assert_eq!(
            rows[2].truncated_edges,
            [GraphRail {
                dashed: false,
                column: 0,
                color_index: graph_lane_color(0),
                starts_at_node: false,
                ends_at_node: false
            }]
        );
        let mut complete = input;
        complete.push(GraphCommit {
            hash: "d".into(),
            ..Default::default()
        });
        let (_, rows) = layout_graph(complete);
        assert!(rows.iter().all(|row| row.truncated_edges.is_empty()));
        assert!(rows.last().unwrap().rails[0].ends_at_node);
    }

    #[test]
    fn merges_into_the_branch_under_work_in_progress_stay_off_its_lane() {
        // Work in progress sits on main; a branch then merges main into itself.
        // Its edge to main must not ride the dashed work-in-progress lane.
        let graph = |rows: &[(&str, &[&str])]| {
            layout_graph(
                rows.iter()
                    .map(|(hash, parents)| GraphCommit {
                        hash: (*hash).into(),
                        parents: parents.iter().map(|parent| (*parent).into()).collect(),
                        ..Default::default()
                    })
                    .collect(),
            )
        };
        // Main right below the merge: the edge joins it from the merge's column.
        let (commits, rows) = graph(&[
            ("inferay-wip-current:/repo", &["m"]),
            ("x", &["p", "m"]),
            ("m", &["q"]),
            ("p", &["q"]),
            ("q", &[]),
        ]);
        let (wip, merge, main) = (commits[0].column, commits[1].column, commits[2].column);
        assert_eq!(wip, main);
        assert!(rows[1].transitions.is_empty(), "no hook out of the merge");
        assert!(rows[2].convergences.iter().any(|convergence| {
            convergence.from_column == merge && convergence.to_column == main && !convergence.dashed
        }));
        // Main further down: the edge keeps a lane of its own until main's row.
        let (commits, rows) = graph(&[
            ("inferay-wip-current:/repo", &["m"]),
            ("x", &["p", "m"]),
            ("p", &["q"]),
            ("m", &["q"]),
            ("q", &[]),
        ]);
        let (wip, merge, main) = (commits[0].column, commits[1].column, commits[3].column);
        let edge = rows[1]
            .transitions
            .iter()
            .find(|transition| transition.from_column == merge)
            .expect("the merge draws an edge towards main")
            .to_column;
        assert_ne!(edge, wip, "the merge edge shares the dashed lane");
        assert!(
            rows[2]
                .rails
                .iter()
                .any(|rail| rail.column == edge && !rail.dashed)
        );
        assert!(rows[3].convergences.iter().any(|convergence| {
            convergence.from_column == edge && convergence.to_column == main && !convergence.dashed
        }));
    }
}

#[cfg(test)]
mod checkout_tests {
    #[test]
    fn remote_ref_operations_use_local_tracking_branches_and_preserve_remotes() {
        for operation in ["merge", "fastForward", "rebase"] {
            let temp = tempfile::tempdir().unwrap();
            let cwd = temp.path().to_str().unwrap();
            let git = |args: &[&str]| {
                let output = git_exec::command()
                    .current_dir(cwd)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            };
            git(&["init", "-b", "idle"]);
            git(&["config", "user.name", "Test"]);
            git(&["config", "user.email", "test@example.invalid"]);
            git(&["config", "commit.gpgsign", "false"]);
            git(&["commit", "--allow-empty", "-m", "Base"]);
            let base = git(&["rev-parse", "HEAD"]);
            git(&["remote", "add", "origin", cwd]);
            git(&["update-ref", "refs/remotes/origin/target", "HEAD"]);
            git(&["commit", "--allow-empty", "-m", "Source"]);
            let source = git(&["rev-parse", "HEAD"]);
            git(&["update-ref", "refs/remotes/origin/source", "HEAD"]);
            let from = "refs/remotes/origin/source";
            let to = "refs/remotes/origin/target";
            let preflight = preflight_git_ref_operation(cwd, from, to);
            assert!(preflight.can_merge && preflight.can_rebase && preflight.can_fast_forward);
            assert_eq!(git(&["branch", "--show-current"]), "idle");
            std::fs::write(temp.path().join("dirty"), "keep").unwrap();
            assert!(!preflight_git_ref_operation(cwd, from, to).can_merge);
            assert_eq!(
                perform_git_ref_operation(cwd, operation, from, to).error_kind,
                Some(GitOperationErrorKind::DirtyWorktree)
            );
            assert_eq!(git(&["branch", "--show-current"]), "idle");
            std::fs::remove_file(temp.path().join("dirty")).unwrap();
            let result = perform_git_ref_operation(cwd, operation, from, to);
            assert!(result.ok, "{operation}: {:?}", result.error);
            let local = if operation == "rebase" {
                "source"
            } else {
                "target"
            };
            assert_eq!(git(&["branch", "--show-current"]), local);
            assert_eq!(
                git(&["rev-parse", "--abbrev-ref", "@{upstream}"]),
                format!("origin/{local}")
            );
            assert_eq!(git(&["rev-parse", from]), source);
            assert_eq!(git(&["rev-parse", to]), base);

            git(&["checkout", "idle"]);
            // A divergent local namesake must not be silently rewritten.
            git(&["checkout", "-B", local, &base]);
            git(&["commit", "--allow-empty", "-m", "Diverged"]);
            git(&[
                "update-ref",
                &format!("refs/remotes/origin/{local}"),
                &source,
            ]);
            git(&["checkout", "idle"]);
            let before = git(&["rev-parse", local]);
            let blocked = perform_git_ref_operation(cwd, operation, from, to);
            assert!(!blocked.ok);
            assert_eq!(git(&["branch", "--show-current"]), "idle");
            assert_eq!(git(&["rev-parse", local]), before);
        }
    }

    use super::*;

    #[test]
    fn checkout_remote_branch_fast_forwards_or_creates_the_local_branch() {
        let root = std::env::temp_dir().join(format!(
            "inferay-remote-checkout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let origin = root.join("origin");
        let clone = root.join("clone");
        std::fs::create_dir_all(&origin).unwrap();
        let run = |directory: &std::path::Path, args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(directory)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        let identify = |directory: &std::path::Path| {
            run(
                directory,
                &["config", "user.email", "fixture@example.invalid"],
            );
            run(directory, &["config", "user.name", "Fixture"]);
            run(directory, &["config", "commit.gpgsign", "false"]);
        };
        run(&origin, &["init", "-b", "main"]);
        identify(&origin);
        std::fs::write(origin.join("file.txt"), "one\n").unwrap();
        run(&origin, &["add", "."]);
        run(&origin, &["commit", "-m", "one"]);
        run(
            &root,
            &["clone", origin.to_str().unwrap(), clone.to_str().unwrap()],
        );
        identify(&clone);
        let cwd = clone.to_str().unwrap();
        std::fs::write(origin.join("file.txt"), "two\n").unwrap();
        run(&origin, &["commit", "-am", "two"]);
        run(&origin, &["branch", "feature"]);
        run(&clone, &["fetch", "origin"]);
        let behind = current_git_head(cwd).unwrap();

        let fast_forwarded = checkout_git_branch(cwd, "origin/main");
        assert!(fast_forwarded.ok, "{:?}", fast_forwarded.error);
        assert_eq!(current_git_branch(cwd).as_deref(), Some("main"));
        assert_ne!(current_git_head(cwd).unwrap(), behind);
        assert_eq!(
            std::fs::read_to_string(clone.join("file.txt")).unwrap(),
            "two\n"
        );

        let created = checkout_git_branch(cwd, "refs/remotes/origin/feature");
        assert!(created.ok, "{:?}", created.error);
        assert_eq!(current_git_branch(cwd).as_deref(), Some("feature"));

        run(&clone, &["checkout", "main"]);
        std::fs::write(clone.join("local.txt"), "local\n").unwrap();
        run(&clone, &["add", "."]);
        run(&clone, &["commit", "-m", "local"]);
        std::fs::write(origin.join("file.txt"), "three\n").unwrap();
        run(&origin, &["commit", "-am", "three"]);
        run(&clone, &["fetch", "origin"]);
        assert_eq!(
            checkout_git_branch(cwd, "origin/main").error_kind,
            Some(GitOperationErrorKind::NonFastForward)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn checkout_preserves_dirty_worktree_operation_and_worktree_guards() {
        let root = std::env::temp_dir().join(format!(
            "inferay-checkout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let cwd = root.to_str().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file.txt"), "original\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "Initial"]);
        git(&["branch", "next"]);
        assert!(checkout_git_branch(cwd, "next").ok);
        assert_eq!(current_git_branch(cwd).as_deref(), Some("next"));
        std::fs::write(root.join("file.txt"), "dirty\n").unwrap();
        assert!(checkout_git_branch(cwd, "next").ok);
        assert_eq!(
            checkout_git_branch(cwd, "main").error_kind,
            Some(GitOperationErrorKind::DirtyWorktree)
        );
        assert_eq!(
            checkout_git_branch(cwd, "missing").error_kind,
            Some(GitOperationErrorKind::InvalidInput)
        );
        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            "dirty\n"
        );
        git(&["restore", "file.txt"]);
        let worktree = root.join("linked");
        git(&["worktree", "add", worktree.to_str().unwrap(), "main"]);
        assert_eq!(
            checkout_git_branch(cwd, "main").error_kind,
            Some(GitOperationErrorKind::WorktreeInUse)
        );
        git(&["worktree", "remove", worktree.to_str().unwrap()]);
        let head = current_git_head(cwd).unwrap();
        std::fs::write(root.join(".git/MERGE_HEAD"), head).unwrap();
        assert_eq!(
            checkout_git_branch(cwd, "main").error_kind,
            Some(GitOperationErrorKind::Conflict)
        );
        assert!(checkout_git_branch(cwd, "next").ok);
        std::fs::remove_file(root.join(".git/MERGE_HEAD")).unwrap();
        assert!(checkout_git_branch(cwd, "main").ok);
        for operation in ["merge", "fastForward", "rebase"] {
            git(&["checkout", "main"]);
            let source = format!("source-{operation}");
            git(&["checkout", "-b", &source]);
            let path = format!("{operation}.txt");
            std::fs::write(root.join(&path), operation).unwrap();
            git(&["add", &path]);
            git(&["commit", "-m", operation]);
            git(&["checkout", "main"]);
            let result = perform_git_ref_operation(cwd, operation, &source, "main");
            assert!(result.ok, "{operation}: {:?}", result.error);
            assert_eq!(
                current_git_branch(cwd).as_deref(),
                Some(if operation == "rebase" {
                    source.as_str()
                } else {
                    "main"
                })
            );
            assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), operation);
        }
        let branch = current_git_branch(cwd);
        assert_eq!(
            perform_git_ref_operation(cwd, "unsupported", "next", "main").error_kind,
            Some(GitOperationErrorKind::InvalidInput)
        );
        assert_eq!(current_git_branch(cwd), branch);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod file_mode_tests {
    use super::*;
    #[test]
    fn untracked_patches_preserve_exact_file_contents() {
        use std::io::Write;
        use std::process::Stdio;

        let root = tempfile::tempdir().unwrap();
        for (index, content) in ["", "\n", "one", "one\n", "one\n\n", "one\r\ntwo\r\n"]
            .into_iter()
            .enumerate()
        {
            let path = format!("{index}.txt");
            let patch = create_untracked_patch(&path, content);
            let mut child = Command::new("git")
                .args(["apply", "-"])
                .current_dir(root.path())
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(patch.as_bytes())
                .unwrap();
            let result = child.wait_with_output().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join(path)).unwrap(),
                content
            );
        }
    }

    #[test]
    fn additions_and_deletions_use_the_shared_alignment_without_extra_rows() {
        for (content, count) in [
            ("", 0),
            ("\n", 1),
            ("one", 1),
            ("one\n", 1),
            ("one\ntwo\n", 2),
            ("one\n\n", 2),
            ("one\r\ntwo\r\n", 2),
        ] {
            let added =
                build_hunk_diff_from_versions(String::new(), "", content, true, false, None);
            assert!(added.is_new && added.old_lines.is_empty());
            assert_eq!(added.new_lines.len(), count, "{content:?}");
            assert!(
                added
                    .new_lines
                    .iter()
                    .all(|line| line.line_type == GitDiffLineType::Add)
            );
            let deleted =
                build_hunk_diff_from_versions(String::new(), content, "", false, true, None);
            assert_eq!(deleted.old_lines.len(), added.new_lines.len());
            assert_eq!(deleted.old_lines.len(), deleted.new_lines.len());
            assert!(
                deleted
                    .old_lines
                    .iter()
                    .all(|line| line.line_type == GitDiffLineType::Remove)
            );
            assert!(
                deleted
                    .new_lines
                    .iter()
                    .all(|line| line.line_type == GitDiffLineType::Spacer && line.number.is_none())
            );
        }
    }
}

#[cfg(test)]
mod image_diff_tests {
    use super::*;

    const PIXEL: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn modified_images_carry_both_sides_and_added_images_carry_only_the_new_one() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let cwd = root.to_str().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "commit.gpgsign", "false"]);
        let allowed = AllowedPaths::new(&root, &root, &root).unwrap();
        let icon = root.join("icon.png");

        std::fs::write(&icon, PIXEL).unwrap();
        let untracked = get_git_hunk_diff(&allowed, cwd, "icon.png", false);
        assert_eq!(untracked.is_image, Some(true));
        assert!(untracked.is_new && untracked.old_image.is_none());
        assert!(untracked.new_image.unwrap().starts_with("/api/file?path="));

        git(&["add", "icon.png"]);
        git(&["commit", "-m", "add icon"]);
        let mut changed = PIXEL.to_vec();
        changed.extend_from_slice(b"\x00trailer");
        std::fs::write(&icon, &changed).unwrap();
        let modified = get_git_hunk_diff(&allowed, cwd, "icon.png", false);
        assert!(!modified.is_new);
        assert!(modified.old_image.unwrap().contains("rev=INDEX"));
        assert!(modified.new_image.unwrap().starts_with("/api/file?path="));

        git(&["add", "icon.png"]);
        let staged = get_git_hunk_diff(&allowed, cwd, "icon.png", true);
        assert!(staged.old_image.unwrap().contains("rev=HEAD"));
        assert!(staged.new_image.unwrap().contains("rev=INDEX"));
        git(&["commit", "-m", "change icon"]);

        let head = current_git_head(cwd).unwrap();
        let parent = run_git(&["rev-parse", "HEAD~1"], cwd)
            .unwrap()
            .trim()
            .to_owned();
        let commit = get_git_commit_hunk_diff_for_parent(cwd, &head, None, "icon.png", false)
            .expect("commit diff");
        assert!(commit.is_binary && commit.is_image == Some(true));
        assert!(commit.old_image.unwrap().contains(&format!("rev={parent}")));
        assert!(commit.new_image.unwrap().contains(&format!("rev={head}")));

        std::fs::remove_file(&icon).unwrap();
        let deleted = get_git_hunk_diff(&allowed, cwd, "icon.png", false);
        assert!(deleted.new_image.is_none());
        assert!(deleted.old_image.unwrap().contains("rev=INDEX"));

        assert_eq!(git_blob_bytes(cwd, &head, "icon.png").unwrap(), changed);
    }
}

#[cfg(test)]
mod commit_preview_tests {
    use super::*;

    #[test]
    fn large_text_and_long_unicode_lines_remain_viewable() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let cwd = root.to_str().unwrap();
        run_git(&["init"], cwd).unwrap();
        let allowed = AllowedPaths::new(&root, &root, &root).unwrap();
        let text = format!(
            "{}\n{}",
            "é".repeat(10_000),
            "ordinary text line\n".repeat(32_000)
        );
        assert!(text.len() > 500_000);
        std::fs::write(root.join("large.txt"), &text).unwrap();
        let diff = get_git_hunk_diff(&allowed, cwd, "large.txt", false);
        assert!(!diff.is_binary);
        assert!(diff.new_lines.len() >= 32_000);
        assert!(
            diff.new_lines[0]
                .content
                .ends_with("[line preview truncated]")
        );
        assert!(diff.new_lines[1].content.contains("ordinary text"));
        std::fs::write(root.join("icon.svg"),r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10"/></svg>"#).unwrap();
        let svg = get_git_hunk_diff(&allowed, cwd, "icon.svg", false);
        assert_eq!(svg.is_image, Some(true));
        assert!(svg.old_image.is_none());
        assert!(svg.new_image.is_some());
    }
}

#[cfg(test)]
mod discard_tests {
    use super::*;

    fn repository(name: &str) -> (std::path::PathBuf, impl Fn(&[&str]) -> String) {
        let root = std::env::temp_dir().join(format!(
            "inferay-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let directory = root.clone();
        let run = move |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(&directory)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "fixture@example.invalid"]);
        run(&["config", "user.name", "Fixture"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file.txt"), "one\ntwo\nthree\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "base"]);
        (root, run)
    }

    #[test]
    fn discarding_unstaged_changes_keeps_the_staged_version() {
        let (root, run) = repository("discard-unstaged");
        let cwd = root.to_str().unwrap();
        std::fs::write(root.join("file.txt"), "ONE\ntwo\nthree\n").unwrap();
        run(&["add", "file.txt"]);
        std::fs::write(root.join("file.txt"), "ONE\ntwo\nTHREE\n").unwrap();
        std::fs::write(root.join("new.txt"), "scratch\n").unwrap();

        discard_git(cwd, false, None).unwrap();

        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            "ONE\ntwo\nthree\n"
        );
        assert!(!root.join("new.txt").exists());
        assert_eq!(run(&["diff", "--cached", "--name-only"]), "file.txt\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discarding_staged_changes_keeps_separate_unstaged_edits() {
        let (root, run) = repository("discard-staged");
        let cwd = root.to_str().unwrap();
        std::fs::write(root.join("file.txt"), "ONE\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("added.txt"), "added\n").unwrap();
        run(&["add", "."]);
        std::fs::write(root.join("file.txt"), "ONE\ntwo\nTHREE\n").unwrap();

        discard_git(cwd, true, None).unwrap();

        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            "one\ntwo\nTHREE\n"
        );
        assert!(!root.join("added.txt").exists());
        assert_eq!(run(&["diff", "--cached", "--name-only"]), "");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discarding_staged_changes_refuses_overlapping_unstaged_edits() {
        let (root, run) = repository("discard-overlap");
        let cwd = root.to_str().unwrap();
        std::fs::write(root.join("file.txt"), "ONE\ntwo\nthree\n").unwrap();
        run(&["add", "file.txt"]);
        std::fs::write(root.join("file.txt"), "ONE!\ntwo\nthree\n").unwrap();

        assert!(discard_git(cwd, true, Some("file.txt")).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            "ONE!\ntwo\nthree\n"
        );
        assert_eq!(run(&["diff", "--cached", "--name-only"]), "file.txt\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stashing_a_file_leaves_other_changes_in_place() {
        let (root, run) = repository("stash-file");
        let cwd = root.to_str().unwrap();
        std::fs::write(root.join("other.txt"), "base\n").unwrap();
        run(&["add", "other.txt"]);
        run(&["commit", "-m", "other"]);
        std::fs::write(root.join("file.txt"), "changed\n").unwrap();
        std::fs::write(root.join("other.txt"), "changed\n").unwrap();

        stash_git_file(cwd, "file.txt").unwrap();

        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("other.txt")).unwrap(),
            "changed\n"
        );
        assert!(run(&["stash", "list"]).contains("Stash file.txt"));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod status_revision_tests {
    use super::*;

    #[test]
    fn same_size_edits_change_status_revision_without_changing_line_totals() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        assert!(run_git(&["init", "-q"], cwd).is_some());
        let path = root.path().join("source.txt");
        std::fs::write(&path, "base\n").unwrap();
        assert!(run_git(&["add", "source.txt"], cwd).is_some());
        std::fs::write(&path, "aaaa\n").unwrap();
        let before = get_git_status(cwd).unwrap();
        assert!(!before.revision.is_empty());
        assert_eq!(before.revision, get_git_status(cwd).unwrap().revision);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, "bbbb\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified + Duration::from_secs(1)))
            .unwrap();
        let after = get_git_status(cwd).unwrap();
        assert_eq!(before.files, after.files);
        assert_eq!(before.change_summary(), after.change_summary());
        assert_ne!(before.revision, after.revision);
        assert_eq!(after.revision, get_git_status(cwd).unwrap().revision);
    }
}
