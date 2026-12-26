<p align="center">
  <img src="assets/icons/launcher-256.png" alt="OpenAC" width="96" height="96">
</p>

<h1 align="center">OpenAC</h1>

<p align="center">
  An open-source Asheron's Call client in Rust.<br>
  <strong>The original game's behavior, in modern code.</strong>
</p>

<p align="center">
  <a href="https://github.com/eriknihlen/OpenAC/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/eriknihlen/OpenAC/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/eriknihlen/OpenAC/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/eriknihlen/OpenAC?display_name=tag"></a>
  <a href="https://github.com/eriknihlen/OpenAC/releases"><img alt="Downloads" src="https://img.shields.io/github/downloads/eriknihlen/OpenAC/total"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/github/license/eriknihlen/OpenAC"></a>
  <a href="https://discord.gg/C8cNvGq7Vd"><img alt="Join Discord" src="https://img.shields.io/badge/Discord-Join%20the%20community-5865F2?logo=discord&logoColor=white"></a>
</p>

<p align="center">
  <a href="https://github.com/eriknihlen/OpenAC/releases/latest"><strong>Download</strong></a> ·
  <a href="https://eriknihlen.github.io/OpenAC/docs/getting-started/"><strong>Getting started</strong></a> ·
  <a href="https://eriknihlen.github.io/OpenAC/docs/"><strong>Documentation</strong></a> ·
  <a href="https://eriknihlen.github.io/OpenAC/docs/whats-new/"><strong>What's new</strong></a> ·
  <a href="https://discord.gg/C8cNvGq7Vd"><strong>Discord</strong></a>
</p>

<p align="center">
  <img src="static/img/hero.webp" alt="A robed character under a purple night sky with two moons, in OpenAC">
</p>

## What it does

- **Plays like the original.** Movement, combat, magic and the game's own
  interface behave as they did, on Windows, Linux and macOS.
- **Runs many characters at once,** each with or without a window. Open a
  window onto a running character and close it again; it plays on.
- **Comes with a launcher** that keeps your accounts and servers, imports them
  from the Thwarg launcher, restarts clients that crash, and keeps everything
  up to date.
- **Has plugins,** sandboxed in WebAssembly and installed from the launcher:
  [MossTank](https://github.com/eriknihlen/openac-mosstank) (a VTank-compatible
  bot), [GoArrow](https://github.com/johanlundberg/OpenAC-GoArrow) (routes and
  a map), [MudSort](https://github.com/eriknihlen/openac-mudsort) (inventory
  sorting) and [DoThingsBot](https://github.com/eriknihlen/openac-dothingsbot)
  (a tinker, buff, craft and portal bot).

OpenAC covers nearly all of the game and is under active development. Expect
bugs, and please [report them](https://github.com/eriknihlen/OpenAC/issues).

## Play

1. **Download the launcher** from the
   [latest release](https://github.com/eriknihlen/OpenAC/releases/latest),
   unzip it and run it. It fetches the game client.

   | Platform | File |
   |---|---|
   | Windows | `launcher-win-x64.zip` |
   | Linux | `launcher-linux-x64.zip` |
   | macOS 14 or later (Apple silicon) | `OpenAC-<version>-osx-arm64.zip` |
   | macOS 14 or later (Intel, untested) | `OpenAC-<version>-osx-x64.zip` |

2. **Point it at your own Asheron's Call data files.** OpenAC ships no game
   data.
3. **Add a server and play.** OpenAC connects to
   [ACEmulator](https://github.com/ACEmulator/ACE) servers.

You need a graphics card with Direct3D 12 or Vulkan; on a Mac, Metal.
[Getting started](https://eriknihlen.github.io/OpenAC/docs/getting-started/)
has the details, including how to open the app on macOS.

## Build

With [Rust](https://rustup.rs) and a C compiler installed:

```bash
git clone https://github.com/eriknihlen/OpenAC.git
cd OpenAC
cargo build --release
```

[Building and running](content/docs/building-and-running.md) lists what each
platform needs and how to run the client on its own.
[Writing a plugin](content/docs/plugin-development.md) takes you from an empty
crate to the launcher's plugin list.

## Contribute

Pull requests, bug reports and plugins are all welcome: see
[CONTRIBUTING.md](CONTRIBUTING.md). Most of the code is written by AI tools
under the maintainer's direction. AI-assisted changes are welcome on the same
terms as any other: they pass the check, and you understand and can explain
them.

## Thanks

OpenAC stands on the work of the Asheron's Call preservation community:
[ACEmulator](https://github.com/ACEmulator/ACE),
[ACViewer](https://github.com/ACEmulator/ACViewer),
[Chorizite](https://github.com/Chorizite) with
[DatReaderWriter](https://github.com/Chorizite/DatReaderWriter) and
[WorldBuilder](https://github.com/Chorizite/WorldBuilder),
[holtburger](https://github.com/merklejerk/holtburger), and Virindi, whose
VirindiTank defined what an Asheron's Call automation plugin should be.

## License

[MIT](LICENSE); third-party notices are in [NOTICE.md](NOTICE.md). The retired
C# client is on the
[`deprecated` branch](https://github.com/eriknihlen/OpenAC/tree/deprecated).

Asheron's Call and all associated names, art, and data files are the property
of their respective owners. This project distributes no game assets and is not
affiliated with Microsoft, Turbine, or Warner Bros. Entertainment.

<p align="center">From Sweden with love 🇸🇪</p>
