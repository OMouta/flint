<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/flint_logo.png">
    <img src="assets/flint_logo.png" alt="Flint" width="128">
  </picture>
</p>

<h1 align="center">Flint</h1>

<p align="center">A native Windows command palette for gamers, streamers, and power users.</p>

---

Your games are spread across Steam, Epic, Riot, Battle.net, GOG and whatever else you installed
last year. Flint puts all of them behind one shortcut, along with your apps, websites and
commands.

It also handles profiles, so "start OBS, set the scene, switch my audio device, launch the game"
becomes one thing you can search for.

Flint doesn't replace Steam or OBS or Discord. It sits above them.

## Status

Early development. Not usable yet.

The palette opens on a shortcut and that's about it. Game discovery, search and launching are
still being built.

Default shortcut is `Ctrl+Space`.

## Requirements

Windows 10 build 19041 or newer.

## Building

You'll need [Rust](https://rustup.rs), the [.NET 10 SDK](https://dotnet.microsoft.com/download)
and [pnpm](https://pnpm.io).

```powershell
pnpm install
./build.ps1
```

`./build.ps1 -Task all` runs the linters and tests too.

## License

Not licensed for redistribution yet.
