# GPTSwap

[Русский](README.ru.md) · [Download](https://github.com/MakarME/GPTSwap/releases/latest) · [MCP](docs/MCP.md)

Switch ChatGPT Desktop accounts on Windows.

- Track 5-hour and weekly limits. Get a tray alert when an account is ready.
- Switch from the tray or automatically when quota is low. Resume Codex tasks after a switch.
- Import CSV and keep encrypted backups.

Unzip the release and open `GPTSwap.exe`. Requires Windows x64, ChatGPT Desktop, Codex CLI, Edge, and a Vulkan driver. Change the language or install updates in Settings.

![Account list](docs/screenshots/accounts.jpg)
![Settings](docs/screenshots/settings.jpg)

In Command Prompt, run `build.cmd`. The result is `dist\GPTSwap.exe`. Use `build.cmd --test` to run tests too. Requires Rust, Git, CMake, and Visual Studio 2022 Build Tools with the Windows SDK. UI by [Raven](https://github.com/oscar-soirey/Raven).

[GNU GPLv3](LICENSE)
