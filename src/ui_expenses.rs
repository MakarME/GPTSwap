use super::{
    AMBER, App, Card, Color, Draw, FIVE, GRID, MUTED, TRACK, WEEK, WHITE, c, local_format,
    paint_cards, tr,
};
use crate::{
    model::{self, Account},
    purchase::{self, CURRENCIES, Pair, Purchase, Quote},
    store,
    subscription::Date,
};
use raven::*;
use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::c_void,
    thread,
};

const COLORS: [Color; 5] = [FIVE, WEEK, AMBER, (0.73, 0.63, 0.98), (0.94, 0.53, 0.65)];
const MONTHS: usize = 6;

#[derive(Default)]
pub(in crate::ui) struct PurchaseFx {
    quotes: HashMap<Pair, Option<Quote>>,
    pending: HashSet<Pair>,
    save_error: Option<String>,
}

#[derive(Default)]
pub(super) struct ExpensePanel {
    cards: [Card; 3],
    month_index: u32,
    months: [u64; MONTHS],
    mix: Vec<(String, u64)>,
    rows: Vec<ExpenseRow>,
    total: u64,
    pending: usize,
}

struct ExpenseRow {
    label: String,
    original: String,
    converted: Option<u64>,
    date: Date,
}

impl App {
    pub(in crate::ui) fn init_purchase_editor(&mut self, purchase: Option<&Purchase>) {
        let picker = self.widget("purchaseCurrency");
        let currency = purchase.map_or("USD", |price| price.pair.currency.as_str());
        unsafe {
            if Rcombo_box_get_item_count(picker) == 0 {
                for code in CURRENCIES {
                    Rcombo_box_add_item(picker, c(code).as_ptr());
                }
            }
            Rcombo_box_set_selected(
                picker,
                CURRENCIES
                    .iter()
                    .position(|&code| code == currency)
                    .unwrap_or(0) as i32,
            );
        }
        self.set_field(
            "purchaseAmount",
            &purchase.map_or_else(String::new, |p| purchase::amount(p.amount)),
        );
        self.set_field(
            "purchaseDate",
            &purchase
                .map(|p| p.pair.purchase_day)
                .or_else(|| Date::from_local_unix(model::now()))
                .map_or_else(String::new, |date| date.to_string()),
        );
        self.render_purchase_editor(false);
    }

    pub(in crate::ui) fn purchase_from_editor(&self) -> Result<Option<Purchase>, &'static str> {
        let Some(amount) = purchase::parse_amount(&self.field("purchaseAmount"))? else {
            return Ok(None);
        };
        let index = unsafe { Rcombo_box_get_selected(self.widget("purchaseCurrency")) };
        let currency = CURRENCIES
            .get(index as usize)
            .ok_or(tr("Choose a currency.", "Выберите валюту."))?;
        let date_text = self.field("purchaseDate");
        let today = Date::from_local_unix(model::now())
            .ok_or(tr("System date unavailable.", "Системная дата недоступна."))?;
        let purchase_day = if date_text.trim().is_empty() {
            today
        } else {
            date_text.trim().parse::<Date>()?
        };
        if purchase_day > today {
            return Err(tr(
                "Purchase date cannot be in the future.",
                "Дата покупки не может быть в будущем.",
            ));
        }
        let pair = Pair {
            currency: (*currency).to_owned(),
            purchase_day,
        };
        let quote = self
            .accounts
            .iter()
            .filter_map(|account| account.purchase.as_ref())
            .find_map(|price| {
                if price.pair == pair {
                    price.quote
                } else {
                    None
                }
            })
            .or_else(|| self.purchase_fx.quotes.get(&pair).copied().flatten());
        Ok(Some(Purchase {
            amount,
            pair,
            quote,
        }))
    }

    pub(in crate::ui) fn render_purchase_editor(&mut self, retry: bool) {
        if self.pane != crate::ui::Pane::Editor {
            return;
        }
        let mut retry_visible = false;
        let (usd, hint) = match self.purchase_from_editor() {
            Ok(None) => (
                "—".into(),
                tr(
                    "Enter a price to see the USD estimate.",
                    "Введите цену, чтобы увидеть сумму в долларах.",
                )
                .into(),
            ),
            Err(error) => ("—".into(), error.to_owned()),
            Ok(Some(price)) => {
                if let Some(usd) = price.usd_cents() {
                    let hint = price.quote.map_or_else(
                        || {
                            tr(
                                "Amount saved with the purchase.",
                                "Сумма сохранится вместе с покупкой.",
                            )
                            .to_owned()
                        },
                        |quote| {
                            let code = &price.pair.currency;
                            let rate = quote.rate_text();
                            local_format!(
                                "1 {code} ≈ ${rate} · Frankfurter · {}",
                                "1 {code} ≈ ${rate} · Frankfurter · {}",
                                quote.day
                            )
                        },
                    );
                    (purchase::dollars(usd), hint)
                } else {
                    let queued = self.purchase_fx.pending.contains(&price.pair);
                    let failed = self.purchase_fx.quotes.get(&price.pair) == Some(&None);
                    if !queued && self.purchase_fx.pending.is_empty() && (!failed || retry) {
                        self.request_purchase_rates(vec![price.pair]);
                    }
                    retry_visible = failed && self.purchase_fx.pending.is_empty();
                    let hint = if retry_visible {
                        tr(
                            "Rate unavailable. You can save the original price.",
                            "Курс недоступен. Можно сохранить цену в исходной валюте.",
                        )
                    } else {
                        tr("Loading the reference rate…", "Загружаю справочный курс…")
                    };
                    ("—".into(), hint.to_owned())
                }
            }
        };
        self.label("purchaseUsd", &usd);
        self.label("purchaseHint", &hint);
        unsafe {
            Rwidget_set_visibility(
                self.widget("purchaseRetry"),
                if retry_visible {
                    R_VISIBLE
                } else {
                    R_COLLAPSED
                },
            )
        };
    }

    fn request_purchase_rates(&mut self, pairs: Vec<Pair>) {
        self.purchase_fx.pending.extend(pairs.iter().cloned());
        self.stats.invalidate();
        if pairs.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        thread::spawn(move || {
            for pair in pairs {
                let quote = purchase::rate(&pair).ok();
                if tx
                    .send(crate::ui::Event::PurchaseRate(pair, quote))
                    .is_err()
                {
                    break;
                }
                unsafe { Rwake_up() };
            }
        });
    }

    pub(in crate::ui) fn fill_expense_rates(&mut self) {
        if !self.purchase_fx.pending.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        let pairs = self
            .accounts
            .iter()
            .filter(|a| {
                self.stats
                    .account
                    .as_ref()
                    .is_none_or(|key| a.key() == *key)
            })
            .filter_map(|a| a.purchase.as_ref())
            .filter(|p| p.usd_cents().is_none() && seen.insert(p.pair.clone()))
            .map(|p| p.pair.clone())
            .collect();
        self.request_purchase_rates(pairs);
    }

    pub(in crate::ui) fn purchase_rate_received(&mut self, pair: Pair, quote: Option<Quote>) {
        self.purchase_fx.pending.remove(&pair);
        self.purchase_fx.quotes.insert(pair.clone(), quote);
        if let Some(quote) = quote
            && self.accounts.iter().any(|a| {
                a.purchase
                    .as_ref()
                    .is_some_and(|p| p.pair == pair && p.quote.is_none())
            })
        {
            let mut accounts = self.accounts.clone();
            for price in accounts
                .iter_mut()
                .filter_map(|a| a.purchase.as_mut())
                .filter(|p| p.pair == pair && p.quote.is_none())
            {
                price.quote = Some(quote);
            }
            match store::save(&self.dir, &accounts, false) {
                Ok(()) => {
                    self.accounts = accounts;
                    self.purchase_fx.save_error = None;
                }
                Err(error) => self.purchase_fx.save_error = Some(error.to_string()),
            }
        }
        self.stats.invalidate();
        self.render_purchase_editor(false);
    }

    pub(super) fn bind_expense_stats(&self) {
        let state = std::ptr::from_ref(self.stats.expense_view.as_ref())
            .cast_mut()
            .cast::<c_void>();
        let widgets: [(&str, RPaintCallback); 4] = [
            ("expenseSummary", Some(summary)),
            ("expenseChart", Some(chart)),
            ("expenseMix", Some(mix)),
            ("expenseRows", Some(rows)),
        ];
        for (name, callback) in widgets {
            unsafe { Rcustom_set_paint_callback(self.widget(name), callback, state) };
        }
    }

    pub(super) fn render_expense_stats(&self, accounts: &[&Account], now: u64) {
        let panel = ExpensePanel::build(accounts, now);
        let busy = !self.purchase_fx.pending.is_empty();
        self.enabled("expenseRates", panel.pending > 0 && !busy);
        let note = if let Some(error) = &self.purchase_fx.save_error {
            local_format!(
                "Could not save exchange rates · {error}",
                "Не удалось сохранить курсы · {error}"
            )
        } else if busy {
            tr("Loading exchange rates…", "Загружаю курсы валют…").into()
        } else if panel.pending > 0 {
            local_format!(
                "One-time purchases · {} awaiting a rate and excluded from the USD totals",
                "Разовые покупки · без курса, вне суммы USD: {}",
                panel.pending
            )
        } else {
            tr(
                "One-time purchases · USD totals use the saved reference rates",
                "Разовые покупки · суммы в USD по сохранённым справочным курсам",
            )
            .into()
        };
        self.label("expenseNote", &note);
        let desc = panel
            .cards
            .iter()
            .map(|card| format!("{} {}", card.title, card.value))
            .collect::<Vec<_>>()
            .join(" · ");
        unsafe {
            Rwidget_set_visibility(
                self.widget("expenseRates"),
                if panel.pending > 0 {
                    R_VISIBLE
                } else {
                    R_COLLAPSED
                },
            );
            Rwidget_set_accessible_description(self.widget("expenseSummary"), c(&desc).as_ptr());
            Rwidget_set_size(
                self.widget("expenseRows"),
                0.0,
                20.0 + 29.0 * panel.rows.len().max(1) as f32,
            );
        }
        *self.stats.expense_view.borrow_mut() = panel;
        for name in [
            "expenseSummary",
            "expenseChart",
            "expenseMix",
            "expenseRows",
        ] {
            unsafe { Rwidget_invalidate(self.widget(name)) };
        }
    }
}

impl ExpensePanel {
    fn build(accounts: &[&Account], now: u64) -> Self {
        let mut panel = Self {
            month_index: Date::from_local_unix(now).map_or(0, Date::month_index),
            ..Self::default()
        };
        let mut groups = BTreeMap::<String, u64>::new();
        for account in accounts {
            let Some(price) = &account.purchase else {
                continue;
            };
            let converted = price.usd_cents();
            if let Some(value) = converted {
                panel.total = panel.total.saturating_add(value);
                let sum = groups.entry(price.pair.currency.clone()).or_default();
                *sum = sum.saturating_add(value);
                if let Some(back) = panel
                    .month_index
                    .checked_sub(price.pair.purchase_day.month_index())
                    .filter(|&back| back < MONTHS as u32)
                {
                    let sum = &mut panel.months[MONTHS - 1 - back as usize];
                    *sum = sum.saturating_add(value);
                }
            } else {
                panel.pending += 1;
            }
            panel.rows.push(ExpenseRow {
                label: account.name().to_owned(),
                original: format!("{} {}", purchase::amount(price.amount), price.pair.currency),
                converted,
                date: price.pair.purchase_day,
            });
        }
        panel
            .rows
            .sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.label.cmp(&b.label)));
        panel.mix = groups.into_iter().filter(|(_, value)| *value > 0).collect();
        panel.mix.sort_by_key(|(_, value)| Reverse(*value));
        if panel.mix.len() > COLORS.len() {
            let other = panel
                .mix
                .drain(COLORS.len() - 1..)
                .fold(0_u64, |sum, (_, value)| sum.saturating_add(value));
            panel.mix.push((tr("Other", "Остальные").into(), other));
        }
        let covered = panel.rows.len() - panel.pending;
        let show_usd = |value| {
            if covered == 0 {
                "—".into()
            } else {
                purchase::dollars(value)
            }
        };
        panel.cards = [
            Card {
                title: tr("Total spent", "Всего потрачено"),
                value: show_usd(panel.total),
                detail: tr("All recorded purchases · USD", "Все учтённые покупки · USD").into(),
                fraction: None,
            },
            Card {
                title: tr("Average purchase", "Средняя цена покупки"),
                value: show_usd(
                    panel
                        .total
                        .saturating_add(covered as u64 / 2)
                        .checked_div(covered as u64)
                        .unwrap_or_default(),
                ),
                detail: tr("Per converted purchase", "На покупку с известным курсом").into(),
                fraction: None,
            },
            Card {
                title: tr("Purchases tracked", "Покупок записано"),
                value: panel.rows.len().to_string(),
                detail: local_format!(
                    "{covered} with a USD equivalent",
                    "Сумма в долларах есть у {covered}"
                ),
                fraction: (!panel.rows.is_empty())
                    .then(|| covered as f32 / panel.rows.len() as f32),
            },
        ];
        panel
    }
}

unsafe extern "C" fn summary(_: Rid, painter: *mut RPainter, w: f32, h: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<ExpensePanel>>() }.borrow();
    paint_cards(&Draw(painter), w, h, &panel.cards, [FIVE, WEEK, AMBER]);
}

unsafe extern "C" fn chart(_: Rid, painter: *mut RPainter, w: f32, h: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<ExpensePanel>>() }.borrow();
    let draw = Draw(painter);
    let labels = tr(
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ],
        [
            "Янв", "Фев", "Мар", "Апр", "Май", "Июн", "Июл", "Авг", "Сен", "Окт", "Ноя", "Дек",
        ],
    );
    let peak = panel.months.iter().copied().max().unwrap_or(0).max(1);
    let bottom = h - 24.0;
    let span = bottom - 23.0;
    let step = w / MONTHS as f32;
    for i in 0..4 {
        let y = bottom - i as f32 * span / 3.0;
        draw.line([2.0, y], [w - 2.0, y], 1.0, GRID, 0.65);
    }
    for (i, &value) in panel.months.iter().enumerate() {
        let x = step * (i as f32 + 0.5);
        let height = span * value as f32 / peak as f32;
        let width = (step * 0.54).min(52.0);
        let color = if i == MONTHS - 1 { FIVE } else { WEEK };
        draw.rect(
            [x - width * 0.5, bottom - height.max(2.0)],
            [width, height.max(2.0)],
            4.0,
            if value == 0 { TRACK } else { color },
            0.85,
        );
        if value > 0 {
            let label = purchase::dollars(value);
            draw.text(
                (x - label.len() as f32 * 2.7).max(1.0),
                bottom - height - 17.0,
                10.0,
                &label,
                WHITE,
            );
        }
        let index = panel.month_index.saturating_sub((MONTHS - 1 - i) as u32);
        let label = labels[(index % 12) as usize];
        draw.text(
            x - 9.0,
            bottom + 6.0,
            11.0,
            label,
            if i == MONTHS - 1 { WHITE } else { MUTED },
        );
    }
    if panel.total == 0 {
        draw.text(
            12.0,
            25.0,
            12.0,
            tr(
                "No USD spending to chart yet",
                "Пока нет расходов в USD для графика",
            ),
            MUTED,
        );
    }
}

unsafe extern "C" fn mix(_: Rid, painter: *mut RPainter, w: f32, h: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<ExpensePanel>>() }.borrow();
    let draw = Draw(painter);
    let radius = (w * 0.17).clamp(26.0, 43.0);
    let center = [radius + 8.0, h * 0.47];
    draw.dot(center, radius + 4.0, TRACK, 1.0);
    draw.dot(center, radius - 6.0, (0.063, 0.098, 0.078), 1.0);
    draw.text(center[0] - 11.0, center[1] - 8.0, 11.0, "USD", MUTED);
    let ring = |at: f32| {
        let angle = std::f32::consts::TAU * at - std::f32::consts::FRAC_PI_2;
        [
            center[0] + (radius - 1.0) * angle.cos(),
            center[1] + (radius - 1.0) * angle.sin(),
        ]
    };
    let legend = radius * 2.0 + 23.0;
    let mut start = 0.0;
    for (i, ((code, value), color)) in panel.mix.iter().zip(COLORS).enumerate() {
        let share = *value as f32 / panel.total as f32;
        let arc = (share * 96.0).ceil().max(1.0) as usize;
        let gap = (share * 0.25).min(0.008);
        let point = |j| ring(start + gap + (share - 2.0 * gap) * j as f32 / arc as f32);
        for j in 0..arc {
            draw.line(point(j), point(j + 1), 6.0, color, 0.94);
        }
        let y = 8.0 + i as f32 * 22.0;
        draw.dot([legend, y + 7.0], 2.7, color, 1.0);
        draw.text(legend + 8.0, y, 11.0, code, WHITE);
        let label = format!("{:.0}%", share * 100.0);
        draw.text(w - 25.0, y, 11.0, &label, color);
        start += share;
    }
    if panel.mix.is_empty() {
        draw.text(
            legend,
            center[1] - 8.0,
            11.0,
            tr("No costs yet", "Пока без расходов"),
            MUTED,
        );
    }
}

unsafe extern "C" fn rows(_: Rid, painter: *mut RPainter, w: f32, _: f32, state: *mut c_void) {
    let panel = unsafe { &*state.cast::<RefCell<ExpensePanel>>() }.borrow();
    let draw = Draw(painter);
    let columns = [4.0, w * 0.43, w * 0.62, w * 0.82, w];
    for (i, title) in [
        tr("Account", "Аккаунт"),
        tr("Date", "Дата"),
        tr("Price paid", "Цена покупки"),
        "USD",
    ]
    .into_iter()
    .enumerate()
    {
        draw.text(columns[i] + 5.0, 0.0, 11.0, title, MUTED);
    }
    for (i, row) in panel.rows.iter().enumerate() {
        let y = 18.0 + i as f32 * 29.0;
        let usd = row
            .converted
            .map_or_else(|| tr("No rate", "Нет курса").to_owned(), purchase::dollars);
        let date = row.date.to_string();
        draw.rect(
            [0.0, y],
            [w, 25.0],
            5.0,
            if i % 2 == 0 { FIVE } else { WEEK },
            0.065,
        );
        for (index, (text, color)) in [
            (&*row.label, WHITE),
            (&*date, MUTED),
            (&*row.original, WHITE),
            (&*usd, if row.converted.is_some() { FIVE } else { AMBER }),
        ]
        .into_iter()
        .enumerate()
        {
            let x = columns[index] + 5.0;
            draw.clip(x, y, columns[index + 1] - x - 4.0, 25.0, || {
                draw.text(x, y + 4.0, 12.0, text, color)
            });
        }
    }
    if panel.rows.is_empty() {
        draw.text(
            9.0,
            20.0,
            12.0,
            tr(
                "Add a purchase price in the account editor.",
                "Укажите цену покупки при редактировании аккаунта.",
            ),
            MUTED,
        );
    }
}
