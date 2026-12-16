# GPTSwap

[Русский](README.ru.md) · [Download](https://github.com/MakarME/GPTSwap/releases/latest) · [MCP](docs/MCP.md)

Switch ChatGPT Desktop accounts on Windows.

- Track 5-hour and weekly limits. Get a tray alert when an account is ready.
- Pick an account from the tray. Resume interrupted Codex tasks.
- Import CSV and keep encrypted backups.

Unzip the release and open `GPTSwap.exe`. Requires Windows x64, ChatGPT Desktop, Codex CLI, Edge, and a Vulkan driver. The app UI is in Russian.

![Account list](docs/screenshots/accounts.jpg)
![Settings](docs/screenshots/settings.jpg)

Build with `pwsh -File build.ps1 -Test`. Requires Rust, Git, CMake, and Visual Studio 2022 Build Tools with the Windows SDK. UI by [Raven](https://github.com/oscar-soirey/Raven).

[GNU GPLv3](LICENSE)
