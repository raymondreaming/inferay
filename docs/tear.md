# Testing with Tear

[Tear](https://github.com/anomalyco/tear) generates inputs and sequences of actions against the real code, shrinks any failure to the smallest case that still fails, and prints a `tpbt1_…` token that replays it exactly. Inferay uses its two Rust layers. Both are pinned to the same Tear revision: the `rev` on `tear-pbt` and `tear-host` in the Cargo manifests, and the `@anomaly/tear` version in `package.json`, which supplies the `tear` command. Move the three together.

| A rule that | Layer | Lives | Runs in |
|---|---|---|---|
| holds for every input to one function | property test, `tear-pbt` | beside the crate's other tests | `cargo test` |
| holds after every sequence of actions on something stateful | model test, `tear-host` | `native/tear` | `bun run test:tear` |

`bun run check` runs both. A single fixed example stays an ordinary `#[test]`.

## Property tests

A crate takes `tear-pbt` as a dev-dependency and marks the test `#[tear_pbt::test]`. These crates use the 2024 edition, where `gen` is a keyword, so import the generators as `use tear_pbt::prelude::{r#gen as g, *};`.

| Test | Rule |
|---|---|
| `incremental_patches_match_full_parsing_for_any_chunking` in `native/server/src/markdown.rs` | Applying a streamed chat's Markdown patches gives the same blocks as parsing the whole text, for any text and any chunk size |
| `resolved_paths_never_leave_their_allowed_roots` in `native/core/tests/path_policy.rs` | An allowed path resolves to a normalized path inside the project or home root; a detour through `src/..` never changes the answer; an allowed child path stays inside its directory |
| `every_chat_message_reaches_the_provider_once_for_any_retry_pattern` in `native/server/src/project_runtime/tests.rs` | Through the chat runtime and provider runner with a stand-in provider process: for any pattern of sends, retries and overlapping sends across two chats, each message reaches the provider exactly once |
| `each_run_request_executes_at_most_once_for_any_order_of_retries_ticks_and_stops` in the same file | For any order of run requests, retries, scheduler ticks and stops on an automation: a request key always names one run, every run ends succeeded or cancelled, each success keeps exactly one artifact, and all capacity is released |

A failure prints the minimal input and a replay line, and saves the case under the crate's `.tear-failures/` (ignored by Git) so the next `cargo test` runs it first:

```sh
PBT_REPLAY=tpbt1_… cargo test -p inferay-server --lib incremental_patches_match
PBT_MAX_RUNS=20000 cargo test -p inferay-server --lib incremental_patches_match
```

The second line is a deeper search than the default 100 cases. The two `project_runtime` properties launch real processes for every case, so they run a handful of cases in the gate and turn off the slow-case health check; raise `PBT_MAX_RUNS` for a hunt. Once a bug is fixed, pin its input on the property with `.example(…)`.

## Model tests

`native/tear` is one binary that serves every model test to the `tear` command. Each test is a module with a host, which wraps the real model (`open`, `act`, `observe`), and a test, which lists the actions possible now (`choices`) and the rules checked after every step (`check`). Register a new test in `native/tear/src/main.rs`.

| Test | Drives | Rules |
|---|---|---|
| `dock` | `inferay_presentation::dock::project` through opening, closing, narrowing, moving, inserting and resizing panes and reading a legacy layout, feeding each saved layout into the next call | The saved and shown trees hold exactly the open panes, once each; the shown tree fits the visible columns; every split ratio keeps both sides visible; projecting the saved layout again changes nothing; a legacy layout is kept as saved; `project` neither fails nor panics |
| `workspace` | `inferay_core::agent_state::Workspace` through workspace, chat, repository and staged-directory actions, including stale targets, validating and saving after each as the server's store does | An applied action validates; the saved workspace reads back unchanged; the selected workspace exists; each workspace's selected chat is one of its chats; the repository order lists each open repository once |
| `queue` | `inferay_server::chat_persistence::ChatPersistence` on a real SQLite file, two actions at a time: enqueue, claim, finish, recover, remove and submission claims | No queued message is duplicated or lost; a claim returns an enqueued message and takes it out of the queue; two claims never both succeed without a finish or recovery between them; a submission ID is claimed once |

The `queue` test runs rounds of two overlapping actions (`concurrency: 2`) on separate threads. Within a round the order is not fixed, so its rules are ones that hold for either order.

### Known finding

`workspace` reports `selected-workspace-has-no-chat` as a known bug, so runs pass and keep exploring; `--masks run` shows it. Adding a workspace, removing the only chat of the other workspace, then selecting that workspace leaves the selected workspace with no chat. Deleting the selected workspace's last chat creates a new one; deleting a background workspace's last chat does not. Once that is decided and fixed, turn the known bug back into an assertion.

```sh
bun run test:tear
cargo build -p inferay-tear && bunx tear test native/tear --no-build --runs 3000 --max-steps 30
bunx tear test native/tear/Cargo.toml --no-build --test dock --replay tpbt1_… --twice
bunx tear test native/tear --no-build --test workspace --masks run
```

Build with Cargo and pass `--no-build`: left to build the crate itself, `tear` only rebuilds when `native/tear` changes, so it would run a stale binary after a change to the model under test.

Name every assertion; the name is the failure's identity in the report. Keep `check` free of work beyond reading the app and calling pure functions. Track state in the test only for facts the real model cannot report. Actions and snapshots must be the same on every run of a seed: refer to generated identifiers such as pane UUIDs by position, never by value. The models under test take no test-only switches, so prove a new test can fail by breaking one line of the model, running it, and reverting.

## Not yet covered

Tear-scheduled async tasks and multi-process systems are **planned**, not in use: the server's async owners are driven with real threads and processes, so a race found there replays its inputs but not its exact interleaving. Tear's own guide for agents ships at `node_modules/@anomaly/tear/skills/tear/SKILL.md`.
