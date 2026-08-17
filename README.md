# Flint

A native Windows command palette for gamers, streamers, and power users.

One shortcut, one search field, everything you launch. Flint finds your games across every
launcher you use — Steam, Epic, Riot, Battle.net, GOG and the rest — alongside your apps,
websites, and commands, and puts them all behind a single keystroke.

## Why

Games live in a different launcher every time. Streaming means the same five-app ritual before
every session. Flint sits above all of it as one control layer, so launching a game or starting
a stream is one command instead of a hunt.

- **Instant.** The palette is already running before you press the key. No scans, no loading.
- **Keyboard first.** Every action works without touching the mouse.
- **Native.** Real Windows UI, not a browser in a window. Light enough to leave running all day
  on a gaming PC.
- **Profiles.** Turn "launch OBS, set the scene, switch my audio device, start the game" into a
  single entry you can search for.
- **Extensible.** A TypeScript SDK and an extension marketplace, with extensions rendering as
  native UI rather than embedded web pages.

## Status

Early development. Not yet ready for daily use — the palette opens on a global shortcut, but
game discovery, search, and launching are still being built.

Default shortcut is `Ctrl+Space`.

## Requirements

Windows 10 (build 19041) or later.

## Building

Requires the [Rust toolchain](https://rustup.rs), the
[.NET 10 SDK](https://dotnet.microsoft.com/download), and [pnpm](https://pnpm.io).

```powershell
pnpm install
./build.ps1
```

`./build.ps1 -Task all` also runs the linters and tests.

## License

Not yet licensed for redistribution.
