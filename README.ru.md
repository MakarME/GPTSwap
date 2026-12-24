# GPTSwap

[English](README.md) · [Скачать](https://github.com/MakarME/GPTSwap/releases/latest) · [MCP](docs/MCP.md)

Переключение аккаунтов ChatGPT Desktop на Windows.

- Лимиты за 5 часов и неделю. Уведомления о сбросе в трее.
- История лимитов по аккаунтам за 24 часа, 7 дней или 30 дней.
- Тарифы, наблюдаемый срок подписки и переходы на Free.
- Отключение аккаунтов для свапа, проверок лимитов и MCP. Деактивированные аккаунты отмечаются отдельно.
- Цены покупки аккаунтов в разных валютах и статистика расходов в долларах.
- Токены из локальной истории Codex в реальном времени, даже в трее. Разбивка по моделям и effort и сравнение [стоимости API](https://developers.openai.com/api/docs/pricing) с ценой покупки аккаунтов.
- Подтверждение телефона в браузере с сохранением текущего аккаунта Desktop.
- Смена аккаунта из трея или при низком лимите. Продолжение задач Codex после смены.
- Импорт CSV и зашифрованные копии.

Распакуйте архив и откройте `GPTSwap.exe`. Нужны Windows x64, ChatGPT Desktop, Codex CLI, Edge и драйвер Vulkan. Язык и обновления доступны в настройках.

![Список аккаунтов](docs/screenshots/accounts.png)
![Статистика лимитов](docs/screenshots/statistics.png)
![Обзор подписок](docs/screenshots/subscriptions.png)
![Лента подписки](docs/screenshots/subscription-timeline.png)
![Статистика расходов](docs/screenshots/expenses.png)
![Статистика токенов](docs/screenshots/tokens-overview.png)
![Токены отдельного аккаунта](docs/screenshots/tokens-account.png)
![Цена покупки аккаунта](docs/screenshots/purchase-price.png)
![Настройки](docs/screenshots/settings.png)

В корне репозитория запустите `cargo build --release`. Готовый файл будет в `target\release\gptswap.exe`. При первом запуске Cargo соберёт [Raven](https://github.com/oscar-soirey/Raven). Нужны Rust, Git, CMake и Visual Studio 2022 Build Tools с Windows SDK.

[GNU GPLv3](LICENSE)
