# Blockfield Launcher

<img src="assets/icon.png" alt="Blockfield" width="64" height="64" />

[Русская версия](README.ru.md)

Launcher for installing, updating, and launching Blockfield on Windows and Linux.

[Download](https://github.com/Blockfield/Blockfield-Launcher/releases/latest) ·
[Website](https://blockfield.pro) · [Report a bug](https://github.com/Blockfield/Blockfield-Launcher/issues)

## Quick start

1. Download the installer for your OS from the [latest release](https://github.com/Blockfield/Blockfield-Launcher/releases/latest).
2. Install and open the launcher. Sign in to your Blockfield account or register.
3. Wait for the modpack installation to finish and click **Play**.

The launcher automatically downloads Java 21, Minecraft, Fabric, and the modpack. Server address: `play.blockfield.pro`.

| OS      | Architecture | Release files       |
| :------ | :----------- | :------------------ |
| Windows | x86_64       | `.exe` or `.msi`    |
| Linux   | x86_64       | `.AppImage`, `.deb` |

## Features

|                         |                                                                         |
| :---------------------- | :---------------------------------------------------------------------- |
| **Install & update**    | Downloads required files, verifies integrity, and repairs the pack.     |
| **Game launch**         | Prepares Java and Fabric, launches the client, and connects to server.  |
| **Settings**            | Game memory allocation, language, window behavior, and launch commands. |
| **Signed self-updates** | Verifies the digital signature before installing a new launcher build.  |

Prefer your own launcher? [Standalone client distributions](https://github.com/Blockfield/blockfield-releases) are published separately.

## For developers

**Rust · Slint · wgpu**

```sh
git clone https://github.com/Blockfield/Blockfield-Launcher.git
cd Blockfield-Launcher
just setup
just dev
```

Install Python 3.12.15+, Just 1.58.0, Rust 1.99.0, and Linux system dependencies (`libfontconfig-dev`, `libxkbcommon-x11-0`) first. Full setup instructions, project layout, and release rules are in the [development guide](docs/DEVELOPMENT.md).

The game testbed, direct Minecraft launch, and testbot live in the [workspace](https://github.com/Blockfield/blockfield-workspace/blob/main/docs/DEVELOPING.md). Relationships between the launcher, website, Drasl, and game repositories are documented in the [architecture overview](https://github.com/Blockfield/blockfield-workspace/blob/main/docs/ARCHITECTURE.md).

[Pre-release smoke checks](docs/LAUNCHER_SMOKE.md) · [Rooms & Discord](docs/ROOMS-AND-DISCORD.md) · [Changelog](https://github.com/Blockfield/Blockfield-Launcher/releases)

## Feedback and license

Found a bug? [Open an issue](https://github.com/Blockfield/Blockfield-Launcher/issues) with your launcher version, OS, and reproduction steps. Remove personal data and tokens before attaching logs.

The launcher's own source code is licensed under **[GPL-3.0-only](LICENSE)**. Third-party code and assets retain their respective licenses; the launcher license does not cover third-party game content or trademarks.
