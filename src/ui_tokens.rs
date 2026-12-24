use super::{
    AMBER, App, Card, Color, Draw, FIVE, GRID, MUTED, TRACK, WEEK, WHITE, paint_cards, tr,
};
use crate::{
    model::Account,
    subscription::Date,
    token_monitor::Monitor,
    token_pricing,
    token_usage::{Snapshot, Tokens},
    ui::{Event, Pane, StatsView, post},
};
use raven::*;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ffi::c_void,
};

const UNCACHED: Color = WEEK;
const CACHED: Color = (0.38, 0.57, 0.81);
const OUTPUT: Color = FIVE;

#[derive(Default)]
pub(in crate::ui) struct TokenPanel {
    monitor: Option<Monitor>,
    data: Dashboard,
}

#[derive(Clone, Default)]
struct Sum {
    tokens: Tokens,
    cost: f64,
    priced: u64,
}

impl Sum {
    fn add(&mut self, tokens: Tokens, cost: Option<f64>) {
        self.tokens.add(tokens);
        if let Some(cost) = cost {
            self.cost += cost;
            self.priced = self.priced.saturating_add(tokens.total());
        }
    }
    fn money(&self) -> String {
        if self.priced == 0 {
            "—".into()
        } else {
            dollars(self.cost)
        }
    }
}

#[derive(Default)]
struct AccountValue {
    name: String,
    total: Sum,
    purchased: Option<f64>,
    post_purchase: Sum,
}

#[derive(Default)]
struct Dashboard {
    cards: [Card; 3],
    total: Sum,
    models: Vec<(String, Sum)>,
    rows: Vec<(String, String, Sum)>,
    accounts: Vec<AccountValue>,
    unassigned: u64,
    paired_purchase: f64,
    paired_api: f64,
    paired_tokens: u64,
    paired_accounts: usize,
}

fn dollars(value: f64) -> String {
    format!("${value:.2}")
}

fn count(value: u64) -> String {
    if value >= 1_000_000_000 {
        format!("{:.2}B", value as f64 / 1e9)
    } else if value >= 1_000_000 {
        format!("{:.2}M", value as f64 / 1e6)
    } else if value >= 1_000 {
        format!("{:.1}K", value as f64 / 1e3)
    } else {
        value.to_string()
    }
}

fn savings(api: f64, purchase: f64) -> Option<f64> {
    (api > 0.0 && purchase > 0.0).then(|| (1.0 - purchase / api) * 100.0)
}

impl Dashboard {
    fn build(
        snapshot: &Snapshot,
        accounts: &[&Account],
        registered: &[Account],
        all: bool,
    ) -> Self {
        let mut data = Self::default();
        let mut registry = HashMap::new();
        for account in registered {
            for id in &account.codex_usage_ids {
                registry
                    .entry(id.as_str())
                    .and_modify(|owner: &mut Option<&Account>| {
                        if owner.is_some_and(|old| !std::ptr::eq(old, account)) {
                            *owner = None;
                        }
                    })
                    .or_insert(Some(account));
            }
        }
        let mut identities = HashMap::new();
        for (i, account) in accounts.iter().enumerate() {
            for id in &account.codex_usage_ids {
                if registry
                    .get(id.as_str())
                    .is_some_and(|owner| owner.is_some())
                {
                    identities.insert(id.as_str(), i);
                }
            }
            data.accounts.push(AccountValue {
                name: account.name().to_owned(),
                purchased: account
                    .purchase
                    .as_ref()
                    .and_then(|p| p.usd_cents())
                    .map(|c| c as f64 / 100.0),
                ..AccountValue::default()
            });
        }
        let mut rows = BTreeMap::<(String, String), Sum>::new();
        let mut models = BTreeMap::<String, Sum>::new();
        for row in &snapshot.rows {
            let index = row
                .owner
                .as_deref()
                .and_then(|id| identities.get(id))
                .copied();
            if let Some(index) = index {
                let value = &mut data.accounts[index];
                value.total.add(row.tokens, row.cost);
                if accounts[index].purchase.as_ref().is_some_and(|p| {
                    Date::from_local_unix(row.at).is_some_and(|date| date >= p.pair.purchase_day)
                }) {
                    value.post_purchase.add(row.tokens, row.cost);
                }
            } else if all {
                data.unassigned = data.unassigned.saturating_add(row.tokens.total());
            } else {
                continue;
            }
            data.total.add(row.tokens, row.cost);
            models
                .entry(row.model.clone())
                .or_default()
                .add(row.tokens, row.cost);
            rows.entry((row.model.clone(), row.effort.clone()))
                .or_default()
                .add(row.tokens, row.cost);
        }
        for value in &data.accounts {
            if let Some(paid) = value.purchased.filter(|paid| *paid > 0.0)
                && value.post_purchase.priced > 0
            {
                data.paired_purchase += paid;
                data.paired_api += value.post_purchase.cost;
                data.paired_tokens = data
                    .paired_tokens
                    .saturating_add(value.post_purchase.priced);
                data.paired_accounts += 1;
            }
        }
        data.models = models.into_iter().collect();
        data.models
            .sort_by_key(|(_, sum)| std::cmp::Reverse(sum.tokens.total()));
        data.rows = rows
            .into_iter()
            .map(|((model, effort), sum)| (model, effort, sum))
            .collect();
        data.rows
            .sort_by_key(|(_, _, sum)| std::cmp::Reverse(sum.tokens.total()));
        data.accounts
            .sort_by(|a, b| b.total.cost.total_cmp(&a.total.cost));
        let total = data.total.tokens.total();
        let priced = data.total.priced;
        let coverage = if total > 0 {
            priced as f32 / total as f32
        } else {
            0.0
        };
        let ratio = savings(data.paired_api, data.paired_purchase);
        data.cards = [
            Card {
                title: tr("Total tokens", "Всего токенов"),
                value: count(total),
                detail: format!(
                    "{} {} · {} {}",
                    count(data.total.tokens.input),
                    tr("in", "вход"),
                    count(data.total.tokens.output),
                    tr("out", "выход")
                ),
                fraction: None,
            },
            Card {
                title: tr("Estimated API cost", "Оценка по API"),
                value: data.total.money(),
                detail: format!(
                    "{:.0}% {}",
                    coverage * 100.0,
                    tr("of tokens priced", "токенов оценено")
                ),
                fraction: Some(coverage),
            },
            Card {
                title: tr("Savings vs API", "Экономия относительно API"),
                value: ratio.map_or("—".into(), |p| format!("{p:.1}%")),
                detail: format!(
                    "{} {}",
                    data.paired_accounts,
                    tr("accounts compared", "аккаунтов в расчёте")
                ),
                fraction: ratio.map(|p| (p as f32 / 100.0).clamp(0.0, 1.0)),
            },
        ];
        data
    }
}

impl App {
    pub(in crate::ui) fn start_token_monitor(&self) {
        let tx = self.tx.clone();
        self.stats.token_view.borrow_mut().monitor = crate::task_resume::home()
            .and_then(|home| Monitor::start(home, move || post(&tx, Event::TokenScan)))
            .ok();
    }

    pub(in crate::ui) fn stop_token_monitor(&self) {
        self.stats.token_view.borrow_mut().monitor.take();
    }

    pub(in crate::ui) fn sync_token_monitor_visibility(&mut self, visible: bool) -> bool {
        let new_view = self
            .stats
            .token_view
            .borrow()
            .monitor
            .as_ref()
            .is_some_and(|monitor| {
                monitor.visible(
                    visible && self.pane == Pane::Stats && self.stats.page == StatsView::Tokens,
                )
            });
        if new_view {
            self.stats.invalidate();
        }
        new_view
    }

    pub(in crate::ui) fn request_token_scan(&mut self) {
        let requested = self
            .stats
            .token_view
            .borrow()
            .monitor
            .as_ref()
            .is_some_and(|monitor| {
                monitor.refresh();
                true
            });
        if !requested {
            self.start_token_monitor();
        }
        self.stats.invalidate();
    }

    pub(in crate::ui) fn token_scan_received(&mut self) {
        self.stats.invalidate();
    }

    pub(super) fn bind_token_stats(&self) {
        let state = std::ptr::from_ref(self.stats.token_view.as_ref())
            .cast_mut()
            .cast::<c_void>();
        let callbacks: [(&str, RPaintCallback); 5] = [
            ("tokenSummary", Some(summary)),
            ("tokenModels", Some(models)),
            ("tokenValue", Some(value)),
            ("tokenRows", Some(rows)),
            ("tokenAccounts", Some(accounts)),
        ];
        for (name, draw) in callbacks {
            unsafe { Rcustom_set_paint_callback(self.widget(name), draw, state) };
        }
    }

    pub(super) fn render_token_stats(&self, accounts: &[&Account]) {
        let mut panel = self.stats.token_view.borrow_mut();
        let all = self.stats.account.is_none();
        let (snapshot, pending) = panel
            .monitor
            .as_ref()
            .map(Monitor::latest)
            .unwrap_or_default();
        self.enabled("tokenRefresh", !pending);
        let note = if panel.monitor.is_none() {
            tr(
                "Codex journal monitor unavailable.",
                "Мониторинг журналов Codex недоступен.",
            )
            .to_owned()
        } else if pending {
            tr(
                "Reading local Codex usage…",
                "Читаю локальную историю Codex…",
            )
            .to_owned()
        } else if let Some(snapshot) = &snapshot {
            format!(
                "{}  ·  {} {}  ·  {} {}  ·  {} {}",
                tr("Live", "В реальном времени"),
                snapshot.files,
                tr("local logs", "локальных журналов"),
                snapshot.unreadable,
                tr("unreadable", "не прочитано"),
                token_pricing::DATE,
                tr("API rates", "тарифы API")
            )
        } else {
            tr(
                "Local Codex history · all time",
                "Локальная история Codex · за всё время",
            )
            .to_owned()
        };
        self.label("tokenScanNote", &note);
        panel.data = Dashboard::build(
            snapshot.as_deref().unwrap_or(&Snapshot::default()),
            accounts,
            &self.accounts,
            all,
        );
        let data = &panel.data;
        let footnote = format!(
            "{} {}. {}",
            count(data.unassigned),
            tr(
                "tokens without a verified account",
                "токенов без подтверждённого аккаунта"
            ),
            tr(
                "Local Codex only. Standard API token rates, cache writes estimated at 30 min; tool fees excluded. Unknown rates excluded from cost. Savings compare priced usage since the purchase date of linked accounts. Account links are learned during normal successful checks.",
                "Только локальный Codex. Стандартные тарифы API, запись кэша по ставке 30 мин; без платы за инструменты. Неизвестные тарифы исключены из стоимости. Экономия считается по оценённым токенам с даты покупки связанных аккаунтов. Связь определяется при успешной проверке аккаунта."
            )
        );
        self.label("tokenFootnote", &footnote);
        unsafe {
            Rwidget_set_size(
                self.widget("tokenRows"),
                0.0,
                25.0 + 27.0 * data.rows.len().max(1) as f32,
            );
            Rwidget_set_size(
                self.widget("tokenAccounts"),
                0.0,
                25.0 + 27.0 * data.accounts.len().max(1) as f32,
            );
        }
        drop(panel);
        for name in [
            "tokenSummary",
            "tokenModels",
            "tokenValue",
            "tokenRows",
            "tokenAccounts",
        ] {
            unsafe { Rwidget_invalidate(self.widget(name)) };
        }
    }
}

unsafe extern "C" fn summary(_: Rid, painter: *mut RPainter, w: f32, h: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<TokenPanel>>() }.borrow();
    paint_cards(&Draw(painter), w, h, &panel.data.cards, [FIVE, WEEK, AMBER]);
}

fn model_name(name: &str) -> &str {
    if name.is_empty() {
        tr("Unknown model", "Неизвестная модель")
    } else {
        name
    }
}

fn effort_name(effort: &str) -> &str {
    if effort.is_empty() { "—" } else { effort }
}

unsafe extern "C" fn models(_: Rid, painter: *mut RPainter, w: f32, _: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<TokenPanel>>() }.borrow();
    let draw = Draw(painter);
    let models = &panel.data.models;
    let max = models
        .first()
        .map_or(1, |(_, sum)| sum.tokens.total().max(1)) as f32;
    if models.is_empty() {
        draw.text(
            0.0,
            42.0,
            13.0,
            tr("No local usage yet", "Нет истории использования"),
            MUTED,
        );
    }
    for (i, (model, sum)) in models.iter().take(4).enumerate() {
        let y = 2.0 + i as f32 * 27.0;
        let label_width = (w * 0.38).max(105.0);
        draw.clip(0.0, y, label_width - 3.0, 21.0, || {
            draw.text(0.0, y, 12.0, model_name(model), WHITE)
        });
        let bar_width = (w - label_width - 65.0).max(1.0);
        draw.rect([label_width, y + 4.0], [bar_width, 11.0], 4.0, TRACK, 1.0);
        let cached = sum.tokens.cached.min(sum.tokens.input);
        let mut left = label_width;
        for (amount, color) in [
            (sum.tokens.input - cached, UNCACHED),
            (cached, CACHED),
            (sum.tokens.output, OUTPUT),
        ] {
            let length = bar_width * amount as f32 / max;
            draw.rect([left, y + 4.0], [length, 11.0], 2.0, color, 1.0);
            left += length;
        }
        draw.text(w - 59.0, y, 12.0, &count(sum.tokens.total()), WHITE);
    }
    let mut x = 0.0;
    for (label, color) in [
        (tr("Input", "Вход"), UNCACHED),
        (tr("Cached", "Кэш"), CACHED),
        (tr("Output", "Выход"), OUTPUT),
    ] {
        draw.dot([x + 4.0, 128.0], 3.0, color, 1.0);
        draw.text(x + 11.0, 121.0, 11.0, label, MUTED);
        x += 75.0;
    }
    if models.len() > 4 {
        draw.text(
            w - 54.0,
            121.0,
            11.0,
            &format!("+{}", models.len() - 4),
            MUTED,
        );
    }
}

unsafe extern "C" fn value(_: Rid, painter: *mut RPainter, w: f32, _: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<TokenPanel>>() }.borrow();
    let data = &panel.data;
    let draw = Draw(painter);
    if data.paired_accounts == 0 {
        draw.text(
            0.0,
            21.0,
            13.0,
            tr("Linked purchase data needed", "Нужны данные о покупках"),
            MUTED,
        );
        return;
    }
    let maximum = data.paired_api.max(data.paired_purchase).max(0.01);
    for (i, (title, amount, color)) in [
        (tr("API equivalent", "Стоимость API"), data.paired_api, FIVE),
        (
            tr("Paid for accounts", "Цена аккаунтов"),
            data.paired_purchase,
            AMBER,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let y = i as f32 * 36.0;
        draw.text(0.0, y, 12.0, title, MUTED);
        draw.text((w - 88.0).max(0.0), y, 13.0, &dollars(amount), WHITE);
        draw.rect([0.0, y + 19.0], [w, 8.0], 4.0, TRACK, 1.0);
        draw.rect(
            [0.0, y + 19.0],
            [w * (amount / maximum) as f32, 8.0],
            4.0,
            color,
            1.0,
        );
    }
    let multiplier = data.paired_api / data.paired_purchase;
    let token_budget = if multiplier > 0.0 {
        (data.paired_tokens as f64 / multiplier) as u64
    } else {
        0
    };
    draw.text(0.0, 77.0, 24.0, &format!("{multiplier:.2}×"), FIVE);
    draw.text(
        0.0,
        108.0,
        12.0,
        tr(
            "Tokens per dollar · same mix",
            "Токенов на доллар · тот же состав",
        ),
        MUTED,
    );
    draw.text(
        0.0,
        125.0,
        11.0,
        &format!(
            "{} {} / {} API",
            count(data.paired_tokens),
            tr("actual", "получено"),
            count(token_budget)
        ),
        WHITE,
    );
}

fn row_cells(draw: &Draw, w: f32, y: f32, columns: &[f32], values: &[(&str, Color)], font: f32) {
    for (i, (value, color)) in values.iter().enumerate() {
        let x = columns[i] * w + 5.0;
        let right = columns.get(i + 1).copied().unwrap_or(1.0) * w;
        draw.clip(x, y, (right - x - 3.0).max(0.0), 21.0, || {
            draw.text(x, y, font, value, *color)
        });
    }
}

unsafe extern "C" fn rows(_: Rid, painter: *mut RPainter, w: f32, _: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<TokenPanel>>() }.borrow();
    let draw = Draw(painter);
    let cols = [0.0, 0.24, 0.36, 0.48, 0.60, 0.71, 0.82, 0.92];
    let headers = [
        tr("Model", "Модель"),
        "Effort",
        tr("Input", "Вход"),
        tr("Cached", "Кэш"),
        tr("Output", "Выход"),
        tr("Reasoning", "Мышление"),
        tr("Total", "Всего"),
        "API",
    ];
    let headers = headers.map(|text| (text, MUTED));
    row_cells(&draw, w, 0.0, &cols, &headers, 11.0);
    if panel.data.rows.is_empty() {
        draw.text(
            5.0,
            28.0,
            12.0,
            tr("No matching usage", "Нет подходящей истории"),
            MUTED,
        );
    }
    for (i, (model, effort, sum)) in panel.data.rows.iter().enumerate() {
        let y = 22.0 + i as f32 * 27.0;
        draw.rect(
            [0.0, y],
            [w, 24.0],
            5.0,
            if i % 2 == 0 { TRACK } else { GRID },
            0.55,
        );
        let t = sum.tokens;
        row_cells(
            &draw,
            w,
            y + 4.0,
            &cols,
            &[
                (model_name(model), WHITE),
                (effort_name(effort), WEEK),
                (&count(t.input), WHITE),
                (&count(t.cached), CACHED),
                (&count(t.output), FIVE),
                (&count(t.reasoning), MUTED),
                (&count(t.total()), WHITE),
                (&sum.money(), FIVE),
            ],
            12.0,
        );
    }
}

unsafe extern "C" fn accounts(_: Rid, painter: *mut RPainter, w: f32, _: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<TokenPanel>>() }.borrow();
    let draw = Draw(painter);
    let cols = [0.0, 0.36, 0.50, 0.66, 0.80, 0.91];
    let headers = [
        tr("Account", "Аккаунт"),
        tr("All tokens", "Все токены"),
        tr("API since buy", "API с покупки"),
        tr("Purchase", "Цена"),
        tr("Savings", "Экономия"),
        "×",
    ]
    .map(|text| (text, MUTED));
    row_cells(&draw, w, 0.0, &cols, &headers, 11.0);
    for (i, value) in panel.data.accounts.iter().enumerate() {
        let y = 22.0 + i as f32 * 27.0;
        draw.rect([0.0, y], [w, 24.0], 5.0, TRACK, 0.58);
        let comparison = value
            .purchased
            .filter(|p| *p > 0.0 && value.post_purchase.priced > 0);
        let saved = comparison.and_then(|p| savings(value.post_purchase.cost, p));
        let benefit = saved.map_or("—".into(), |p| format!("{p:.1}%"));
        let multiple = comparison.map_or("—".into(), |p| {
            format!("{:.2}×", value.post_purchase.cost / p)
        });
        row_cells(
            &draw,
            w,
            y + 4.0,
            &cols,
            &[
                (&value.name, WHITE),
                (&count(value.total.tokens.total()), WEEK),
                (&value.post_purchase.money(), WHITE),
                (&value.purchased.map_or("—".into(), dollars), AMBER),
                (
                    &benefit,
                    if saved.is_some_and(|s| s >= 0.0) {
                        FIVE
                    } else {
                        MUTED
                    },
                ),
                (&multiple, FIVE),
            ],
            12.0,
        );
    }
}
