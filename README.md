# GPTSwap

[Русский](README.ru.md) · [Download](https://github.com/MakarME/GPTSwap/releases/latest) · [MCP](docs/MCP.md)

Switch ChatGPT Desktop accounts on Windows.

- Track 5-hour and weekly limits. Get a tray alert when an account is ready.
- See quota history by account for 24 hours, 7 days, or 30 days.
- Track subscription plans, observed duration, and when an account returns to Free.
- Disable accounts to skip them in swaps, quota checks, and MCP. GPTSwap also marks deactivated accounts.
- Track account purchases by currency and see spending in USD.
- Track local Codex tokens live, even in the tray. See usage by model and reasoning effort and compare [API cost](https://developers.openai.com/api/docs/pricing) with account purchase prices.
- Verify a phone number in the browser while keeping the current Desktop account.
- Switch from the tray or automatically when quota is low. Resume Codex tasks after a switch.
- Import CSV and keep encrypted backups.

Unzip the release and open `GPTSwap.exe`. Requires Windows x64, ChatGPT Desktop, Codex CLI, Edge, and a Vulkan driver. Change the language or install updates in Settings.

![Account list](docs/screenshots/accounts.png)
![Quota statistics](docs/screenshots/statistics.png)
![Subscription overview](docs/screenshots/subscriptions.png)
![Subscription timeline](docs/screenshots/subscription-timeline.png)
![Expense statistics](docs/screenshots/expenses.png)
![Token statistics](docs/screenshots/tokens-overview.png)
![Account token statistics](docs/screenshots/tokens-account.png)
![Account purchase price](docs/screenshots/purchase-price.png)
![Settings](docs/screenshots/settings.png)

Run `cargo build --release` from the repo root. The result is `target\release\gptswap.exe`. Cargo builds [Raven](https://github.com/oscar-soirey/Raven) on the first run. Requires Rust, Git, CMake, and Visual Studio 2022 Build Tools with the Windows SDK.

[GNU GPLv3](LICENSE)
