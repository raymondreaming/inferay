# Inferay documentation

Start high and go lower only as far as the task needs.

| Level | Read | For |
|---|---|---|
| Product | [README](../README.md) | What Inferay is and does |
| Concepts | [concepts.md](concepts.md) | Projects, repositories, resources, skills, tools, plugins, automations, runs, and how they differ; current status of each |
| Architecture | [architecture.md](architecture.md) | How the app is built: processes, crates, renderer, provider runner, chat, storage, environment variables |
| Decisions | [adr/](adr/) | Why things are shaped this way: [0001](adr/0001-rust-models-solid-views.md) original Rust/Solid decision (superseded by the native desktop app); [0002](adr/0002-automation-kernel.md) the automation kernel |
| Storage | [storage.md](storage.md) | Where everything lives, the databases and their tables, how data is written and how chats, automations and the interface read it |
| API | [api.md](api.md), [OpenAPI](reference/openapi.json) | Database API contracts, generated schemas/types and HTTP route coverage |
| MCP | [mcp.md](mcp.md), [tool catalogue](reference/mcp-tools.json) | Native tool scopes, provider transports and external connections |
| Memory | [memory.md](memory.md) | Project memory: notes, files and records, the memory tool, and how it makes skills and automations better over time |
| Connections | [connections.md](connections.md) | Project key management, Keychain storage and the remaining execution boundary |
| Effects | [effects.md](effects.md) | Captured proposals, review, and the planned generic delivery and recovery contract |
| Reference | [reference/project-files.md](reference/project-files.md) | Exact definition file formats, limits, validation and local state |
| Working on the code | [CODING_GUIDELINES](../CODING_GUIDELINES.md), [CONTRIBUTING](../CONTRIBUTING.md) | Rules, boundaries, setup, checks, releases |
| Generated tests | [tear.md](tear.md) | Property and model tests with Tear: where they live, how to run, replay and add them |
| Desktop UI | [native/rune](../native/rune/README.md) | Run commands, current capabilities, layout rules and remaining gaps |
| Performance | [performance-notes.md](performance-notes.md) | Current measurements, approaches that do not help, chat-surface rules |
| Origin comparison | [origin-comparison.md](origin-comparison.md) | Every Origin feature next to Inferay: kept, rebuilt, left in Origin or dropped |
| Roadmap | [roadmap.md](roadmap.md) | What works, what is being built, what comes next, known gaps |

## Keeping docs current

- Each topic has one canonical page. Rewrite it when the code changes; do not append correction histories. Git keeps old versions.
- Mark anything not built as **planned**. Never describe intended behavior as shipped.
- Concepts and decisions stay free of source paths and line numbers; architecture and reference cite the owning code.
- Dated measurements and incident reports do not get their own pages. Fold the lasting lesson into the owning doc.
