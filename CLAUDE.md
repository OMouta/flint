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
```

## Hard constraints

These hold regardless of which libraries get swapped later. Breaking one is a design error, not
a tradeoff:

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
- Performance targets are acceptance criteria, not aspirations — palette visible under 100 ms,
  local search under 10 ms, negligible idle CPU.
- Do not verify by synthesising keyboard or mouse input. It hijacks the developer's machine.
  Test the pieces directly and leave hotkey delivery to manual checks.

## Development

`dev.ps1` runs the core and the palette together, with interleaved output, against an isolated
profile under `.dev/` so it never collides with an installed Flint.

```powershell
./dev.ps1                 # build both, run both, Ctrl+C stops the pair
./dev.ps1 -NoBuild        # skip the build
./dev.ps1 -Release        # release binaries, for looking at latency
./dev.ps1 -Clean          # wipe the dev profile first
./dev.ps1 -LogLevel trace # FLINT_LOG for the core
```

Dev hotkey defaults to `Ctrl+Alt+Space`, not the real `Ctrl+Space`, so a dev session does not
fight an installed Flint or your editor for the shortcut.

Only the core prints: `Flint.App` is a `WinExe` with no console attached, so UI-side diagnostics
go through the core (see `palette.report_latency`).
