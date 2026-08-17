# Flint

A native Windows command palette and launcher for gamers, streamers, and power users. One
searchable place for every game across every launcher, with profiles that turn repeated
multi-application setup into a single command.

Three toolchains in one repo: a **Rust** core, a **C# / WinUI 3** UI, and a **TypeScript** SDK
and CLI for extensions.

## Commands

`build.ps1` is the single entry point. CI runs exactly this, so a green local run means a green CI run.

```powershell
./build.ps1              # build every toolchain (default)
./build.ps1 -Task lint   # fmt, clippy, prettier, eslint, typecheck
./build.ps1 -Task test   # unit tests
./build.ps1 -Task all    # lint, build, test
```

Per-toolchain, when iterating on one piece:

```powershell
cargo build --workspace                  # Rust core
dotnet build desktop/Flint.slnx          # WinUI app
pnpm -r build                            # SDK + CLI
pnpm install                             # after changing any package.json
```

The WinUI app builds unpackaged and self-contained to `desktop/Flint.App/bin/`. Run the produced
`Flint.App.exe` directly.

## Layout

```
crates/flint-core     background process: hotkey, index, discovery, launching
crates/flint-proto    IPC wire contract + domain types shared with the UI
desktop/Flint.App     palette window + configuration application
desktop/Flint.Ipc     typed client for the core; BCL only, no WinUI dependency
packages/sdk          @flint/sdk, the public extension authoring surface
packages/cli          flint CLI: create / dev / build / publish
.plan/                spec, task list, layout rationale (untracked, local only)
```

`.plan/spec.md` is the product specification and `.plan/tasks.md` is the ordered task list. Both
are gitignored, so they exist only in a local working copy. When they are present, work the
lowest-numbered unchecked task and keep changes traceable to a spec section.

## Hard constraints

These come from spec §35 and hold regardless of which libraries get swapped later. Breaking one
is a design error, not a tradeoff:

1. The command palette must not require an embedded Chromium renderer.
2. The palette hot path must not initialize the application from scratch — the window is
   pre-created and shown, never constructed on hotkey.
3. Extension code must not execute in the main UI process.
4. Extension UI must use native platform-controlled components, not HTML.
5. Local search must work offline.
6. Game and application discovery must be separated from presentation.
7. Launcher-specific integrations must be replaceable independently, behind a common interface.
8. Marketplace availability must not affect installed local functionality.
9. Extensions must have explicit capabilities and permissions, enforced by the host rather than
   documented by convention.
10. The application must remain useful without an account.
11. A single broken extension or integration must not crash the product.
12. No code may assume the directory layout above — it is a convention, not an API.

## Conventions

- Only `crates/flint-proto` defines wire types. If the contract needs something from core
  internals, that is a design smell, not a reason to reach across.
- The UI talks to the core over IPC only. It never reads the SQLite file or shells out to core
  internals.
- Warnings are errors in C#, and `clippy -D warnings` gates Rust. Fix them rather than
  suppressing, unless the warning targets generated code.
- `unwrap`/`expect` are lint-warned in Rust on purpose: the core calls a lot of Windows API
  surface where those hide real failure modes.
- Performance targets in spec §15 are acceptance criteria, not aspirations — palette visible
  under 100 ms, local search under 10 ms, negligible idle CPU.
