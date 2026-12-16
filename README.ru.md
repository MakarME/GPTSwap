# GPTSwap

[English](README.md) · [Скачать](https://github.com/MakarME/GPTSwap/releases/latest) · [MCP](docs/MCP.md)

Переключение аккаунтов ChatGPT Desktop на Windows.

- Лимиты за 5 часов и неделю. Уведомления о сбросе в трее.
- Смена аккаунта из трея или при низком лимите. Продолжение задач Codex после смены.
- Импорт CSV и зашифрованные копии.

Распакуйте архив и откройте `GPTSwap.exe`. Нужны Windows x64, ChatGPT Desktop, Codex CLI, Edge и драйвер Vulkan. Язык и обновления доступны в настройках.

![Список аккаунтов](docs/screenshots/accounts.jpg)
![Настройки](docs/screenshots/settings.jpg)

В командной строке Windows запустите `build.cmd`. Готовый файл будет в `dist\GPTSwap.exe`. Для сборки с тестами используйте `build.cmd --test`. Нужны Rust, Git, CMake и Visual Studio 2022 Build Tools с Windows SDK. Интерфейс на [Raven](https://github.com/oscar-soirey/Raven).

[GNU GPLv3](LICENSE)
