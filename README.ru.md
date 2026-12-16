# GPTSwap

[English](README.md) · [Скачать](https://github.com/MakarME/GPTSwap/releases/latest) · [MCP](docs/MCP.md)

Переключение аккаунтов ChatGPT Desktop на Windows.

- Лимиты за 5 часов и неделю. Уведомления о сбросе в трее.
- Смена аккаунта из трея или при низком лимите. Продолжение задач Codex после смены.
- Импорт CSV и зашифрованные копии.

Распакуйте архив и откройте `GPTSwap.exe`. Нужны Windows x64, ChatGPT Desktop, Codex CLI, Edge и драйвер Vulkan. Язык и обновления доступны в настройках.

![Список аккаунтов](docs/screenshots/accounts.jpg)
![Настройки](docs/screenshots/settings.jpg)

В корне репозитория запустите `cargo build --release`. Готовый файл будет в `target\release\gptswap.exe`. При первом запуске Cargo соберёт [Raven](https://github.com/oscar-soirey/Raven). Нужны Rust, Git, CMake и Visual Studio 2022 Build Tools с Windows SDK.

[GNU GPLv3](LICENSE)
