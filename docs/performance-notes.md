# Inferay performance

The Rune app (`native/rune`) is the only desktop UI. Measure the native release build and shared backend together. The benchmark figures below measure the shared preparation code; rerun them with the listed commands after changing it.

## Current implementation

Opened repositories retain their graph, selection, and scroll state across tab switches. Filesystem events trigger a shared status read for the project totals and visible graph. Focus changes and a periodic check cover missed events. Quick Open reuses per-repository file lists for up to 15 seconds and invalidates them on watched changes. Graph row images are decoded off the UI thread before publication; unchanged images are reused. `INFERAY_PROFILE_GIT=1` logs preparation, history, image, and total durations. These changes require live latency and frame verification; do not describe them as instant or fully verified.

Chat uses variable-height virtualized rows, retained transcripts, revision-based replica repair, and incremental Markdown parsing. The virtual list keeps its key version for text changes and tail appends. A background conversation can publish new text without asking Rune to redraw the visible project. The transcript owns message/preparation correspondence and viewport publication. Prepared text shares immutable content, styles, and links across redraws; native rendering no longer reconstructs inline Markdown or hashes code-block bodies. Queued suffix updates coalesce before preparation, while activity transitions stay ordered so a queued turn gets its own clock. Theme jobs reuse prepared Markdown and retain source identity, preventing an older recolor from overwriting a newer streaming row. Repository theme preparation also runs in the background and shares the original diff and unified rows. Text selection uses Rune's runtime-owned selection, so selecting never re-runs the view. See [desktop app capabilities](../native/rune/README.md).

Native syntax preparation has one owner in `native/rune/src/syntax.rs`, shared by chat and repository diffs. The classifier returns typed runs to native callers and flattens them only for HTTP serialization. Bundled palettes are prepared once rather than searched and decoded for every token. Conversation initialization has one constructor, and the shared transcript replica owns its reconnect request; unused browser insertion merging and string adapters have been removed.

## Long conversations and file search

When the history limit removes old messages, a version 2 update reports how many leading rows to evict before applying the suffix splice. Ordinary splices remain version 1. Positions in SQLite can start above zero. The oldest retained position is the origin for the next splice. Loading older history uses the first visible history ID as an anchor and keeps the live connection open.

A release test filled each buffer with 5,000 system messages of 100 ASCII characters, then appended 50 messages per worker. A single update encoded to 532 bytes. Before prefix eviction support, the equivalent reset encoded to 1,849,045 bytes. The table reports the range of individual worker medians for preparing and encoding each update. These synthetic streams exclude model inference, database writes and drawing.

| Concurrent buffers | Median per update |
|---|---:|
| 1 | 75 µs |
| 5 | 82–105 µs |
| 10 | 112–222 µs |

Claude and Codex produce the same typed text fragment for ordinary replies. Only adjacent queued fragments from the same block can combine. Events with additional metadata keep their full payload. The transcript counts new UTF-16 units as they arrive and checks the boundary of each append for a skill fence. Replacements, eviction, adjacent assistant rows and skill cards still receive the checks they need.

In a release test, applying 10,000 preconstructed text events to one growing reply took 312 ms before incremental counting, 15.4 ms with counting alone and 0.59–0.83 ms across five runs with reuse of the plain row. This measures in-memory transcript updates only. It excludes provider transport, publication, persistence and screen rendering.

The warm file search fixture ranks synthetic paths and keeps 20 matches. Across three queries with 12 samples each, median search time was 0.55–1.00 ms for 12,628 paths and 5.00–7.83 ms for 100,000 paths. These measurements exclude the initial Git listing, request delivery and display.

```sh
cargo test --locked --release -p inferay-server --lib -- benchmark_warm_file_search benchmark_concurrent_retention benchmark_growing_reply --ignored --nocapture --test-threads=1
```

## Retained text and streaming benchmarks

The same release harness uses two excluded warmups and 12 paired samples in alternating order. It compares repeated inline preparation with retained projection, sequential preparation of eight queued suffixes with their coalesced preparation. The fixtures verify equivalent visible text or final transcript contents before timing.

| Workload | Before p50 / p95 | After p50 / p95 |
|---|---|---|
| Eight-update stream burst | 1.175 / 1.209 ms | 0.147 / 0.153 ms |

Burst preparation improves about 8× in this workload. It does not establish a whole-application improvement. The inline projection series also reports separate preparation costs; those microsecond/nanosecond results must not be presented as whole-frame latency.

```sh
cargo test --locked --release --manifest-path native/rune/Cargo.toml benchmark_ -- --ignored --nocapture --test-threads=1
```

## Diff navigation benchmark

The minimap cutover introduced an eager third syntax parse for unified mode, even when split mode was visible. Native file switching also re-read Git and rebuilt syntax for every selection. Read-only release profiling of three files in Origin commit `f58774cd47d1228acf416949c789f3e0a23e2d3b` (209–330 aligned rows) found 18–23 ms in Git and 250–489 ms in preparation before publication. These are diagnostic single samples, not paired benchmark results.

Diff geometry and navigation now publish before coloring. Unified rows borrow the appropriate before/after syntax ranges rather than parsing mixed revisions again. The per-repository cache retains up to eight files within a 24 MiB payload budget. Full commit hashes permit immediate retained selection; mutable worktree/index inputs are revalidated by Git before reuse. Only short cache lookups hold its mutex; Git and syntax work run outside it. Adjacent immutable commit files prefetch geometry at low priority; working-tree selections avoid redundant speculative Git reads, and late color jobs update only the matching retained source.

A disposable repository with 300 TypeScript rows, two excluded warmups, and 12 alternating paired release samples compares the regressed three-parse path with the new publication/retention path:

| Workload | Before p50 / p95 | After p50 / p95 |
|---|---|---|
| First-visible diff, including Git | 103.731 / 114.755 ms | 8.464 / 10.960 ms |
| Revisit working-tree diff, including Git revalidation | 102.570 / 105.052 ms | 8.089 / 8.600 ms |
| Retained immutable commit lookup | 113.425 / 116.818 ms | 0.666 / 1.042 µs |

First-visible and validated repeat preparation improve about 12× in this fixture. These measurements exclude event delivery, layout, painting, and physical display presentation. First-open syntax colors arrive asynchronously; a retained colored file already has them. The commit lookup figure is an in-process lookup, not a complete frame or a whole-application speedup. Unit and interaction checks cover immediate retained publication, same-size file edits, index/commit changes, stale recolors, and bounded retention.

The same real Origin commit subsequently took 13.6–14.9 ms in Git and 0.025–0.043 ms in geometry preparation. These single after samples confirm that syntax no longer blocks initial display; the paired fixture above supplies the comparison methodology.

```sh
cargo test --locked --release --manifest-path native/rune/Cargo.toml benchmark_diff_navigation -- --ignored --nocapture --test-threads=1
```

## Shared before/after syntax parsing

Git and inline chat diffs classify their two revisions together. The classifier parses their common prefix once, processes changed regions independently, and shares the common suffix only after both grammar and scope states match. If a changed delimiter affects subsequent lines, both sides keep parsing until their states converge. Parser state exists only for the current preparation; existing diff cache freshness and memory limits are unchanged.

The paired release benchmark compares independent before/after classification against shared parsing, including native style conversion and row projection. It uses two excluded warmups and 12 alternating measured samples on Apple M5 Pro, macOS 27.0.1. The baseline includes the Oniguruma parser improvement and the staged working tree at `0865ad92423905b7c156272c24237e416cc65685`, rather than the pristine commit. Inputs are 300 TypeScript lines and the 4,346-line native workspace source; equality is checked before timing. Complete rewrites are measured separately because they offer little shared text.

| Syntax workload | Independent p50 / p95 | Shared p50 / p95 |
|---|---|---|
| 300-line TypeScript, localized edit | 19.496 / 20.044 ms | 9.966 / 11.469 ms |
| 300-line TypeScript, every line changed | 19.360 / 20.127 ms | 19.471 / 19.881 ms |
| 4,346-line Rust file, comment inserted near start | 153.142 / 154.027 ms | 78.637 / 80.103 ms |

Localized edits improve about 1.95×; the complete rewrite remains essentially unchanged. Regression checks compare the complete classification against independent parsing for Unicode, additions/deletions, trailing newlines, size limits, and inserted/removed multiline delimiters.

These measurements cover syntax preparation, not Git reads, event delivery, layout, or display presentation. Initial plain-text publication remains asynchronous from coloring. They do not establish a whole-diff or whole-application 2× speedup.

```sh
cargo test --release --manifest-path native/rune/Cargo.toml benchmark_paired_diff_coloring -- --ignored --nocapture --test-threads=1
```

## Streaming persistence

A 10-second `sample` of the running release app during two active chats ranked `chat_persistence::commit_jobs` first among Inferay's own work (703 samples, 399 of them in SQLite WAL checkpoints) and `__fcntl` (`F_FULLFSYNC`) high among leaf frames. Every streamed event waits for `persist_update` before publication, so each commit's device flush delayed visible text.

Streaming transcript updates now commit with `synchronous=NORMAL`; claims, queues, references and every other operation keep `FULL`, and a batch containing any of them commits with `FULL`, which also makes earlier transcript updates durable. WAL with `NORMAL` survives application crashes without corruption; a power loss can lose the most recent transcript updates. `fullfsync` stays on for full commits and checkpoints, and the autocheckpoint returns to SQLite's 1,000-page default. `persist_update` also measures the encoded size without serializing and re-parsing the update.

The release benchmark seeds 400 messages, then awaits 400 single-token appends through `ChatPersistence::persist_update` (20 excluded warmups, 380 samples, two alternating rounds on Apple M5 Pro):

| Workload | Before p50 / p95 | After p50 / p95 |
|---|---|---|
| Streamed transcript update, including commit | 3.018–3.044 / 4.274–6.013 ms | 0.051–0.067 / 0.100–0.116 ms |

Worst cases (8–11 ms) remain checkpoints, which still flush fully. A copy of a real 208 MB `chat.sqlite3` showed the same pattern for raw commits (p50 0.43–0.57 → 0.02 ms).

```sh
cargo test -p inferay-server --release --lib benchmark_streaming_persist_update -- --ignored --nocapture
```

## Streaming code highlighting

The same profile ranked `RichText::message` → `syntax::highlights` → `classify_line` second. Each streamed update re-prepares the whole message, so every finished code block was re-highlighted on every token. `syntax::highlights` now keeps results for exact code, language and theme in a cache bounded to 8 MiB of code (oldest evicted first; blocks above 2 MiB are not kept). Only the block still growing is classified again.

The release benchmark prepares an assistant reply with six finished 60-line Rust blocks while a seventh grows by a token on every update (200 updates, 20 excluded warmups, 180 samples, two alternating rounds):

| Workload | Before p50 / p95 | After p50 / p95 |
|---|---|---|
| Streamed message preparation | 7.206–10.072 / 7.466–13.806 ms | 0.464–0.552 / 0.778–0.790 ms |

These figures are preparation on transcript workers, not frame or input-to-paint latency. Cached results are checked against fresh classification for the same and different languages and themes, and the byte budget is checked after eviction.

```sh
cargo test --locked --release --manifest-path native/rune/Cargo.toml benchmark_streaming_message_preparation -- --ignored --nocapture
```

## Measurement rules

Use equivalent release builds/workloads, alternate baseline and candidate runs, exclude warmups, and report p50/p95 plus sample counts. Do not benchmark alongside compilation. Use disposable profiles and repositories, disable real providers and remote access, and verify output equivalence and failure behavior.

For macOS memory report physical footprint and peak RSS separately. Include backend and Git child CPU. Model or endpoint latency does not measure window rendering or input latency. Record first-open, repeat-open, tab-switch, resize, scroll, and active-stream behavior separately.
