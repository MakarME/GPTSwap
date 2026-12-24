use super::{App, c};
use crate::{
    crypto,
    i18n::{local_format, tr},
    model::{self, Account, Usage},
    store,
    usage_history::{self, Bucket, DAY, History},
};
use raven::*;
use std::{cell::RefCell, ffi::c_void, io, path::Path, ptr::null_mut};

#[path = "ui_subscriptions.rs"]
mod subscriptions;
use subscriptions::Panel as PlanPanel;
#[path = "ui_expenses.rs"]
mod expenses;
use expenses::ExpensePanel;
pub(super) use expenses::PurchaseFx;
#[path = "ui_tokens.rs"]
mod tokens;
use tokens::TokenPanel;

const FIVE: Color = (0.37, 0.90, 0.62);
const WEEK: Color = (0.50, 0.74, 1.0);
const WHITE: Color = (0.91, 0.96, 0.93);
const MUTED: Color = (0.64, 0.72, 0.68);
const GRID: Color = (0.20, 0.31, 0.26);
const TRACK: Color = (0.14, 0.21, 0.18);
const AMBER: Color = (0.98, 0.68, 0.40);
const CORAL: Color = (0.95, 0.38, 0.36);
type Color = (f32, f32, f32);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Range {
    Day,
    Week,
    Month,
}

impl Range {
    const ALL: [(Self, &'static str); 3] = [
        (Self::Day, "statsDay"),
        (Self::Week, "statsWeek"),
        (Self::Month, "statsMonth"),
    ];

    fn days(self) -> u64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
        }
    }

    fn bins(self) -> usize {
        match self {
            Self::Day => 48,
            Self::Week => 56,
            Self::Month => 60,
        }
    }

    fn heat_hours(self) -> u64 {
        if self == Self::Day { 2 } else { 24 }
    }

    fn axis(self) -> &'static [&'static str] {
        match self {
            Self::Day => tr(
                &["−24 h", "−18 h", "−12 h", "−6 h", "Now"],
                &["−24 ч", "−18 ч", "−12 ч", "−6 ч", "Сейчас"],
            ),
            Self::Week => tr(
                &[
                    "−7 d", "−6 d", "−5 d", "−4 d", "−3 d", "−2 d", "−1 d", "Now",
                ],
                &[
                    "−7 д",
                    "−6 д",
                    "−5 д",
                    "−4 д",
                    "−3 д",
                    "−2 д",
                    "−1 д",
                    "Сейчас",
                ],
            ),
            Self::Month => tr(
                &["−30 d", "−25 d", "−20 d", "−15 d", "−10 d", "−5 d", "Now"],
                &[
                    "−30 д",
                    "−25 д",
                    "−20 д",
                    "−15 д",
                    "−10 д",
                    "−5 д",
                    "Сейчас",
                ],
            ),
        }
    }
}

pub(super) struct Stats {
    history: History,
    load_error: Option<io::Error>,
    save_error: Option<io::Error>,
    history_dirty: bool,
    prune_day: u64,
    range: Range,
    account: Option<String>,
    account_choices: Vec<(String, String)>,
    view: Box<RefCell<Dashboard>>,
    plan_view: Box<RefCell<PlanPanel>>,
    expense_view: Box<RefCell<ExpensePanel>>,
    pub(super) token_view: Box<RefCell<TokenPanel>>,
    page: StatsView,
    refresh: bool,
    last_minute: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StatsView {
    Limits,
    Plans,
    Expenses,
    Tokens,
}

#[derive(Default)]
struct Dashboard {
    cards: [Card; 3],
    points: Vec<Bucket>,
    axes: &'static [&'static str],
    heat: Vec<Option<u8>>,
    rows: Vec<Row>,
    period: u64,
    hover: Option<usize>,
    heat_hover: Option<usize>,
    average: bool,
}

#[derive(Default)]
struct Card {
    title: &'static str,
    value: String,
    detail: String,
    fraction: Option<f32>,
}

struct Row {
    name: String,
    active: bool,
    remaining: [Option<u8>; 2],
    expired: [bool; 2],
}

impl Stats {
    pub(super) fn invalidate(&mut self) {
        self.refresh = true;
    }
    pub(super) fn load(dir: &Path, accounts: &[Account], now: u64) -> Self {
        let (mut history, load_error) = match store::load_usage_history(dir) {
            Ok(history) => (history, None),
            Err(error) => (History::default(), Some(error)),
        };
        let mut history_dirty = history.prune(now);
        for account in accounts {
            if let (Some(usage), Ok(id)) = (&account.usage, crypto::account_id(&account.key()))
                && history.since(&id, 0).is_empty()
            {
                history_dirty |= history.record(&id, usage, now);
            }
        }
        Self {
            history,
            load_error,
            save_error: None,
            history_dirty,
            prune_day: now / DAY,
            range: Range::Week,
            account: None,
            account_choices: Vec::new(),
            view: Box::default(),
            plan_view: Box::default(),
            expense_view: Box::default(),
            token_view: Box::default(),
            page: StatsView::Limits,
            refresh: true,
            last_minute: None,
        }
    }

    pub(super) fn observe(&mut self, dir: &Path, key: &str, usage: &Usage) {
        let now = model::now();
        if self.prune_day != now / DAY {
            self.prune_day = now / DAY;
            self.history_dirty |= self.history.prune(now);
        }
        if let Ok(id) = crypto::account_id(key) {
            self.history_dirty |= self.history.record(&id, usage, now);
        }
        self.refresh = true;
        if self.history_dirty && self.load_error.is_none() {
            self.save_error = store::save_usage_history(dir, &self.history).err();
            self.history_dirty = self.save_error.is_some();
        }
    }
}

impl App {
    pub(super) fn stats_view_changed(&mut self, view: StatsView) {
        self.stats.page = view;
        self.stats.invalidate();
        for (page, button, body) in [
            (StatsView::Limits, "statsLimitsTab", "quotaStatsBody"),
            (StatsView::Plans, "statsPlansTab", "planStatsBody"),
            (StatsView::Expenses, "statsExpensesTab", "expenseStatsBody"),
            (StatsView::Tokens, "statsTokensTab", "tokenStatsBody"),
        ] {
            let active = view == page;
            unsafe {
                Rbutton_set_style(
                    self.widget(button),
                    if active {
                        R_BUTTON_PRIMARY
                    } else {
                        R_BUTTON_DEFAULT
                    },
                );
                Rwidget_set_visibility(
                    self.widget(body),
                    if active { R_VISIBLE } else { R_COLLAPSED },
                );
            }
        }
        unsafe {
            Rwidget_set_visibility(
                self.widget("statsPeriods"),
                if view == StatsView::Limits {
                    R_VISIBLE
                } else {
                    R_COLLAPSED
                },
            )
        };
        if view == StatsView::Tokens {
            self.request_token_scan(false);
        }
    }

    pub(super) fn bind_stats(&self) {
        self.bind_subscription_stats();
        self.bind_expense_stats();
        self.bind_token_stats();
        let state = std::ptr::from_ref(self.stats.view.as_ref())
            .cast_mut()
            .cast::<c_void>();
        let callbacks: [(&str, RPaintCallback); 4] = [
            ("statsSummary", Some(summary)),
            ("statsTrend", Some(plot)),
            ("statsBreakdown", Some(breakdown)),
            ("statsHeat", Some(heat)),
        ];
        for (name, draw) in callbacks {
            unsafe { Rcustom_set_paint_callback(self.widget(name), draw, state) };
        }
        unsafe {
            Rwidget_set_event_callback(self.widget("statsTrend"), Some(plot_hover), state);
            Rwidget_set_event_callback(self.widget("statsHeat"), Some(heat_hover), state);
            for (name, (r, g, b)) in [("statsLegendFive", FIVE), ("statsLegendWeek", WEEK)] {
                Rlabel_set_color(self.widget(name), r, g, b, 1.0);
            }
        }
    }

    pub(super) fn stats_account_changed(&mut self) {
        let index = unsafe { Rcombo_box_get_selected(self.widget("statsAccount")) };
        let key = usize::try_from(index - 1)
            .ok()
            .and_then(|index| self.stats.account_choices.get(index))
            .map(|(key, _)| key.clone());
        if key != self.stats.account {
            self.stats.account = key;
            self.stats.refresh = true;
        }
    }

    pub(super) fn stats_range_changed(&mut self, range: Range) {
        if self.stats.range != range {
            self.stats.range = range;
            self.stats.refresh = true;
        }
    }

    pub(super) fn stats_metric_changed(&mut self) {
        self.stats.refresh = true;
    }

    pub(super) fn show_stats(&mut self) {
        self.stats.refresh = true;
        self.stats_view_changed(self.stats.page);
        let mut choices: Vec<_> = self
            .accounts
            .iter()
            .map(|a| (a.key(), a.name().to_owned()))
            .collect();
        choices.sort_by_cached_key(|(_, label)| label.to_lowercase());
        let picker = self.widget("statsAccount");
        let selected = self
            .stats
            .account
            .as_ref()
            .and_then(|key| choices.iter().position(|(item, _)| item == key));
        if selected.is_none() {
            self.stats.account = None;
        }
        self.stats.account_choices = choices;
        unsafe {
            Rcombo_box_clear_items(picker);
            Rcombo_box_add_item(picker, c(tr("All accounts", "Все аккаунты")).as_ptr());
            for (_, label) in &self.stats.account_choices {
                Rcombo_box_add_item(picker, c(label).as_ptr());
            }
            Rcombo_box_set_selected(picker, selected.map_or(0, |i| i as i32 + 1));
        }
    }

    pub(super) fn render_stats(&mut self, now: u64) {
        if self.stats.page == StatsView::Tokens {
            self.request_token_scan(false);
        }
        if !self.stats.refresh && self.stats.last_minute == Some(now / 60) {
            return;
        }
        self.stats.refresh = false;
        self.stats.last_minute = Some(now / 60);
        let accounts: Vec<_> = self
            .accounts
            .iter()
            .filter(|a| {
                self.stats
                    .account
                    .as_ref()
                    .is_none_or(|key| *key == a.key())
            })
            .collect();
        match self.stats.page {
            StatsView::Plans => return self.render_subscription_stats(&accounts, now),
            StatsView::Expenses => return self.render_expense_stats(&accounts, now),
            StatsView::Tokens => return self.render_token_stats(&accounts),
            StatsView::Limits => {}
        }
        let used = self.checked("statsUsed");
        let mut dash = Dashboard::build(&accounts, self.active.as_deref(), &self.stats, now);
        if used {
            for (percent, _) in dash.points.iter_mut().flatten().flatten() {
                *percent = 100 - *percent;
            }
        }
        let summary = dash
            .cards
            .iter()
            .map(|card| format!("{}: {}", card.title, card.value))
            .collect::<Vec<_>>()
            .join(" · ");
        let reset = accounts
            .iter()
            .filter_map(|a| a.current_usage())
            .flat_map(Usage::reset_times)
            .filter(|&at| at > now)
            .min();
        let note = if dash.average {
            tr(
                "Average of checked accounts · dashed lines mark gaps in measurements",
                "Среднее по проверенным аккаунтам · пунктир там, где нет замеров",
            )
        } else {
            tr(
                "Latest check per interval · dashed lines mark gaps in measurements",
                "Последняя проверка за интервал · пунктир там, где нет замеров",
            )
        };
        let metric = if used {
            tr("Used", "Потрачено")
        } else {
            tr("Remaining", "Осталось")
        };
        self.label("statsTrendNote", &format!("{metric} · {note}"));
        let hours = self.stats.range.heat_hours();
        self.label(
            "statsHeatNote",
            &local_format!(
                "{hours} h per tile · gray means no data",
                "{hours} ч на ячейку · серый цвет — нет данных"
            ),
        );
        self.label(
            "statsReset",
            &reset.map_or_else(
                || tr("No upcoming reset reported", "Нет ожидаемых сбросов").to_owned(),
                |at| {
                    local_format!(
                        "Next expected reset in {}",
                        "Ближайший сброс через {}",
                        model::countdown(at - now)
                    )
                },
            ),
        );
        let problem = self
            .stats
            .load_error
            .as_ref()
            .or(self.stats.save_error.as_ref());
        self.label(
            "statsStorage",
            &problem.map_or_else(String::new, |error| {
                local_format!(
                    "Quota history could not be saved or loaded. {error}",
                    "Не удалось открыть или сохранить историю лимитов. {error}"
                )
            }),
        );
        let height = 26.0 * dash.rows.len().max(1) as f32 + 21.0;
        *self.stats.view.borrow_mut() = dash;
        unsafe {
            Rwidget_set_visibility(
                self.widget("statsStorage"),
                if problem.is_some() {
                    R_VISIBLE
                } else {
                    R_COLLAPSED
                },
            );
            Rwidget_set_accessible_description(self.widget("statsSummary"), c(&summary).as_ptr());
            Rwidget_set_size(self.widget("statsBreakdown"), 0.0, height);
            for name in ["statsSummary", "statsTrend", "statsBreakdown", "statsHeat"] {
                Rwidget_invalidate(self.widget(name));
            }
            for (range, name) in Range::ALL {
                Rbutton_set_style(
                    self.widget(name),
                    if range == self.stats.range {
                        R_BUTTON_PRIMARY
                    } else {
                        R_BUTTON_DEFAULT
                    },
                );
            }
        }
    }
}

impl Dashboard {
    fn build(accounts: &[&Account], active: Option<&str>, state: &Stats, now: u64) -> Self {
        let days = state.range.days();
        let period = DAY * days;
        let start = now.saturating_sub(period);
        let series: Vec<_> = accounts
            .iter()
            .filter_map(|a| crypto::account_id(&a.key()).ok())
            .map(|id| state.history.since(&id, start))
            .collect();
        let points = usage_history::trend(series.iter().copied(), start, now, state.range.bins());
        let heat_span = 3600 * state.range.heat_hours();
        let bins = period / heat_span;
        let mut heat = vec![None; bins as usize];
        for point in series.into_iter().flat_map(|points| points.iter()) {
            if let Some(value) = point.lowest_five_hour().filter(|_| point.0 <= now) {
                let day = ((point.0 - start) / heat_span).min(bins - 1) as usize;
                heat[day] = Some(heat[day].map_or(value, |old: u8| old.min(value)));
            }
        }
        let mut available = 0;
        let mut deactivated = 0;
        let mut disabled = 0;
        let mut totals = [(0_u64, 0_usize); 2];
        let mut rows = Vec::with_capacity(accounts.len());
        for account in accounts {
            deactivated += usize::from(account.deactivated_at().is_some());
            disabled += usize::from(account.is_disabled());
            let (remaining, expired) =
                account
                    .current_usage()
                    .map_or(([None; 2], [false; 2]), |usage| {
                        available += usize::from(usage.available(now).is_some());
                        (
                            [usage.five_hour, usage.weekly]
                                .map(|window| window.map(|w| w.remaining.min(100))),
                            usage.expired(now).map(|at| at.is_some()),
                        )
                    });
            for ((sum, checked), (value, expired)) in
                totals.iter_mut().zip(remaining.into_iter().zip(expired))
            {
                if let Some(value) = value.filter(|_| !expired) {
                    *sum += u64::from(value);
                    *checked += 1;
                }
            }
            rows.push(Row {
                name: if account.is_disabled() {
                    local_format!("{} · Disabled", "{} · Отключён", account.name())
                } else {
                    account.name().to_owned()
                },
                active: active == Some(account.key().as_str()),
                remaining,
                expired,
            });
        }
        rows.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.name.cmp(&b.name)));
        let card = |index: usize, title| {
            let (sum, count) = totals[index];
            let fraction = (count > 0).then(|| sum as f32 / count as f32 / 100.0);
            Card {
                title,
                value: fraction.map_or_else(|| "—".into(), |f| format!("{:.0}%", f * 100.0)),
                detail: if state.account.is_none() {
                    local_format!(
                        "{count} / {} checked",
                        "Проверено {count} / {}",
                        accounts.len()
                    )
                } else if count > 0 {
                    tr("Latest check", "Последняя проверка").into()
                } else {
                    tr("Awaiting a check", "Ждёт проверки").into()
                },
                fraction,
            }
        };
        let cards = [
            card(0, tr("5-hour balance", "Остаток за 5 часов")),
            card(1, tr("Weekly balance", "Остаток за неделю")),
            Card {
                title: tr("Ready to use", "Готовы к работе"),
                value: if accounts.is_empty() {
                    "—".into()
                } else {
                    format!("{available} / {}", accounts.len())
                },
                detail: if disabled > 0 && deactivated > 0 {
                    local_format!(
                        "Disabled · {disabled} / Deactivated · {deactivated}",
                        "Отключены · {disabled} / Деактивированы · {deactivated}"
                    )
                } else if disabled > 0 {
                    local_format!("Disabled · {disabled}", "Отключены · {disabled}")
                } else if deactivated > 0 {
                    local_format!(
                        "Deleted or deactivated · {deactivated}",
                        "Удалены или деактивированы · {deactivated}"
                    )
                } else {
                    tr("Both windows have quota", "Есть остаток по обоим лимитам").to_owned()
                },
                fraction: (!accounts.is_empty()).then(|| available as f32 / accounts.len() as f32),
            },
        ];
        Self {
            cards,
            points,
            axes: state.range.axis(),
            heat,
            rows,
            period,
            hover: None,
            heat_hover: None,
            average: state.account.is_none(),
        }
    }
}

struct Draw(*mut RPainter);

impl Draw {
    fn rect(&self, xy: [f32; 2], size: [f32; 2], radius: f32, (r, g, b): Color, a: f32) {
        if size[0] > 0.0 && size[1] > 0.0 {
            unsafe { Rdraw_rect(self.0, xy[0], xy[1], size[0], size[1], radius, r, g, b, a) };
        }
    }

    fn line(&self, [x, y]: [f32; 2], [xx, yy]: [f32; 2], thickness: f32, (r, g, b): Color, a: f32) {
        unsafe { Rdraw_line(self.0, x, y, xx, yy, thickness, r, g, b, a) };
    }

    fn quota_gap(&self, from: [f32; 2], to: [f32; 2], color: Color) {
        let dx = to[0] - from[0];
        let dy = to[1] - from[1];
        let length = dx.hypot(dy);
        let count = ((length / 10.0).round() as usize).clamp(2, 160);
        let point = |at| [from[0] + dx * at, from[1] + dy * at];
        for dash in 0..count {
            let start = (dash as f32 + 0.24) / count as f32;
            let end = (dash as f32 + 0.76) / count as f32;
            self.line(point(start), point(end), 1.5, color, 0.65);
        }
    }

    fn dot(&self, [x, y]: [f32; 2], radius: f32, (r, g, b): Color, a: f32) {
        unsafe { Rdraw_circle(self.0, x, y, radius, r, g, b, a) };
    }

    fn text(&self, x: f32, y: f32, size: f32, text: &str, (r, g, b): Color) {
        unsafe { Rdraw_text(self.0, 0, size, x, y, c(text).as_ptr(), r, g, b, 1.0) };
    }

    fn clip(&self, x: f32, y: f32, width: f32, height: f32, paint: impl FnOnce()) {
        unsafe { Rdraw_push_clip_rect(self.0, x, y, width, height) };
        paint();
        unsafe { Rdraw_pop_clip_rect(self.0) };
    }
}

unsafe extern "C" fn summary(_: Rid, painter: *mut RPainter, w: f32, h: f32, data: *mut c_void) {
    let state = unsafe { &*data.cast::<RefCell<Dashboard>>() }.borrow();
    paint_cards(
        &Draw(painter),
        w,
        h,
        &state.cards,
        [FIVE, WEEK, (0.63, 0.90, 0.69)],
    );
}

fn paint_cards(draw: &Draw, w: f32, h: f32, cards: &[Card; 3], colors: [Color; 3]) {
    let width = (w - 20.0) / 3.0;
    for (i, (card, color)) in cards.iter().zip(colors).enumerate() {
        let x = i as f32 * (width + 10.0);
        draw.rect([x, 0.0], [width, h], 12.0, GRID, 1.0);
        draw.rect(
            [x + 1.0, 1.0],
            [width - 2.0, h - 2.0],
            11.0,
            (0.057, 0.095, 0.075),
            1.0,
        );
        draw.rect([x + 13.0, 14.0], [5.0, 5.0], 2.0, color, 1.0);
        draw.text(x + 25.0, 9.0, 12.0, card.title, MUTED);
        let font_size = if card.value.chars().count() > 13 {
            17.0
        } else {
            26.0
        };
        let text_width = width - if card.fraction.is_some() { 63.0 } else { 26.0 };
        draw.clip(x + 13.0, 25.0, text_width, 30.0, || {
            draw.text(x + 13.0, 25.0, font_size, &card.value, WHITE);
        });
        draw.clip(x + 13.0, 55.0, text_width, 22.0, || {
            draw.text(x + 13.0, 58.0, 11.0, &card.detail, MUTED)
        });
        let Some(fraction) = card.fraction else {
            continue;
        };
        let center = [x + width - 29.0, h * 0.5];
        let ring = |i: usize| {
            let angle = i as f32 / 48.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
            [
                center[0] + 16.0 * angle.cos(),
                center[1] + 16.0 * angle.sin(),
            ]
        };
        draw.dot(center, 18.0, TRACK, 1.0);
        draw.dot(center, 14.0, (0.057, 0.095, 0.075), 1.0);
        let fill = (fraction * 48.0).round() as usize;
        for segment in 0..fill {
            draw.line(ring(segment), ring(segment + 1), 3.5, color, 1.0);
        }
    }
}

const PLOT_LEFT: f32 = 42.0;
const PLOT_RIGHT: f32 = 16.0;
const PLOT_TOP: f32 = 10.0;
const PLOT_BOTTOM: f32 = 21.0;

unsafe extern "C" fn plot(_: Rid, painter: *mut RPainter, w: f32, h: f32, data: *mut c_void) {
    let state = unsafe { &*data.cast::<RefCell<Dashboard>>() }.borrow();
    let draw = Draw(painter);
    let width = (w - PLOT_LEFT - PLOT_RIGHT).max(1.0);
    let height = (h - PLOT_TOP - PLOT_BOTTOM).max(1.0);
    let bottom = PLOT_TOP + height;
    let x = |i: usize| PLOT_LEFT + width * (i as f32 + 0.5) / state.points.len() as f32;
    let y = |value: u8| bottom - height * f32::from(value) / 100.0;
    for (i, label) in ["100%", "75%", "50%", "25%", "0%"].into_iter().enumerate() {
        let y = PLOT_TOP + height * i as f32 / 4.0;
        draw.line([PLOT_LEFT, y], [PLOT_LEFT + width, y], 1.0, GRID, 0.73);
        draw.text(1.0, y - 7.0, 10.0, label, MUTED);
    }
    for (i, label) in state.axes.iter().enumerate() {
        let last = state.axes.len() - 1;
        let x = PLOT_LEFT + width * i as f32 / last as f32;
        draw.line([x, PLOT_TOP], [x, bottom], 1.0, GRID, 0.4);
        let left = if i == 0 {
            x
        } else if i == last {
            x - 30.0
        } else {
            x - 12.0
        };
        draw.text(left, bottom + 4.0, 10.0, label, MUTED);
    }
    let mut any = false;
    for (series, color) in [FIVE, WEEK].into_iter().enumerate() {
        let mut prev: Option<(usize, [f32; 2])> = None;
        for (i, bucket) in state.points.iter().enumerate() {
            if let Some((value, _)) = bucket[series] {
                any = true;
                let next = [x(i), y(value)];
                let adjacent = prev.is_some_and(|(previous, _)| previous + 1 == i);
                if let Some((_, [px, py])) = prev {
                    if adjacent {
                        let (r, g, b) = color;
                        unsafe {
                            Rdraw_triangle(
                                painter, px, py, next[0], next[1], next[0], bottom, r, g, b, 0.07,
                            );
                            Rdraw_triangle(
                                painter, px, py, next[0], bottom, px, bottom, r, g, b, 0.07,
                            );
                        }
                        draw.line([px, py], next, 2.0, color, 0.92);
                    } else {
                        draw.quota_gap([px, py], next, color);
                    }
                }
                if !adjacent
                    || state
                        .points
                        .get(i + 1)
                        .is_none_or(|next| next[series].is_none())
                {
                    draw.dot(next, 2.8, color, 1.0);
                }
                prev = Some((i, next));
            }
        }
    }
    if !any {
        draw.rect(
            [PLOT_LEFT + 12.0, PLOT_TOP + 27.0],
            [width - 24.0, 51.0],
            9.0,
            (0.075, 0.13, 0.103),
            1.0,
        );
        draw.text(
            PLOT_LEFT + 24.0,
            PLOT_TOP + 32.0,
            15.0,
            tr(
                "No quota history for this period",
                "За этот период нет истории лимитов",
            ),
            WHITE,
        );
        draw.text(
            PLOT_LEFT + 24.0,
            PLOT_TOP + 55.0,
            11.0,
            tr(
                "Successful quota checks appear here automatically.",
                "Успешные проверки лимитов появятся здесь автоматически.",
            ),
            MUTED,
        );
    }
    if let Some(i) = state.hover.filter(|_| any) {
        let x = x(i);
        draw.line([x, PLOT_TOP], [x, bottom], 1.0, MUTED, 0.9);
        let values = state.points[i];
        let pane = (x + 9.0).min(w - 165.0);
        let age = state.period * (state.points.len() - i) as u64 / state.points.len() as u64;
        let when = local_format!(
            "Interval from {} ago",
            "Интервал с {} назад",
            model::countdown(age)
        );
        draw.rect([pane, 13.0], [154.0, 58.0], 6.0, GRID, 1.0);
        draw.rect(
            [pane + 1.0, 14.0],
            [152.0, 56.0],
            5.0,
            (0.060, 0.10, 0.078),
            1.0,
        );
        draw.text(pane + 8.0, 17.0, 10.0, &when, MUTED);
        for (index, (value, color)) in values.into_iter().zip([FIVE, WEEK]).enumerate() {
            let detail = value.map_or_else(
                || tr("No measurement", "Нет замера").into(),
                |(v, n)| {
                    if state.average {
                        local_format!("{v}%  ·  {n} checked", "{v}%  ·  проверено {n}")
                    } else {
                        format!("{v}%")
                    }
                },
            );
            if let Some((value, _)) = value {
                draw.dot([x, y(value)], 4.0, color, 1.0);
            }
            let name = [tr("5 h", "5 ч"), tr("Week", "Неделя")][index];
            draw.text(
                pane + 8.0,
                32.0 + 15.0 * index as f32,
                11.0,
                &format!("{name}   {detail}"),
                color,
            );
        }
    }
}

unsafe extern "C" fn plot_hover(widget: Rid, event: *const REvent, data: *mut c_void) -> i32 {
    let event = unsafe { &*event };
    if matches!(
        event.type_,
        R_EVENT_MOUSE_MOVE | R_EVENT_MOUSE_ENTER | R_EVENT_MOUSE_LEAVE
    ) {
        let mut state = unsafe { &*data.cast::<RefCell<Dashboard>>() }.borrow_mut();
        let mut width = 0.0;
        let mut height = 0.0;
        unsafe { Rwidget_get_rect(widget, null_mut(), null_mut(), &mut width, &mut height) };
        let span = (width - PLOT_LEFT - PLOT_RIGHT).max(1.0);
        let near = (event.local_x - PLOT_LEFT) / span;
        let hover = (event.type_ != R_EVENT_MOUSE_LEAVE
            && (0.0..1.0).contains(&near)
            && (PLOT_TOP..height - PLOT_BOTTOM).contains(&event.local_y)
            && !state.points.is_empty())
        .then(|| ((near * state.points.len() as f32) as usize).min(state.points.len() - 1));
        if state.hover != hover {
            state.hover = hover;
            unsafe { Rwidget_invalidate(widget) };
        }
    }
    0
}

unsafe extern "C" fn breakdown(_: Rid, painter: *mut RPainter, w: f32, _: f32, data: *mut c_void) {
    let state = unsafe { &*data.cast::<RefCell<Dashboard>>() }.borrow();
    let draw = Draw(painter);
    let name_width = w * 0.47;
    let column = (w - name_width) * 0.5;
    for (index, (title, color)) in [tr("5 hours", "5 часов"), tr("Week", "Неделя")]
        .into_iter()
        .zip([FIVE, WEEK])
        .enumerate()
    {
        draw.text(name_width + column * index as f32, 0.0, 10.0, title, color);
    }
    if state.rows.is_empty() {
        draw.text(
            0.0,
            18.0,
            12.0,
            tr(
                "Add an account to see its quota.",
                "Добавьте аккаунт, чтобы видеть его лимиты.",
            ),
            MUTED,
        );
    }
    for (i, row) in state.rows.iter().enumerate() {
        let y = 18.0 + i as f32 * 26.0;
        if row.active {
            draw.rect([0.0, y], [w, 23.0], 5.0, FIVE, 0.10);
            draw.dot([6.0, y + 11.0], 2.3, FIVE, 1.0);
        }
        draw.clip(12.0, y, name_width - 19.0, 24.0, || {
            draw.text(
                12.0,
                y + 4.0,
                11.0,
                &row.name,
                if row.active { FIVE } else { WHITE },
            )
        });
        for (index, color) in [FIVE, WEEK].into_iter().enumerate() {
            let x = name_width + column * index as f32;
            let bar = (column - 39.0).max(0.0);
            draw.rect([x, y + 9.0], [bar, 5.0], 2.5, TRACK, 1.0);
            let v = row.remaining[index];
            let stale = row.expired[index];
            if let Some(v) = v {
                draw.rect(
                    [x, y + 9.0],
                    [bar * f32::from(v) / 100.0, 5.0],
                    2.5,
                    color,
                    if stale { 0.30 } else { 0.82 },
                );
            }
            let label = v.map_or_else(|| "—".into(), |v| format!("{v}%"));
            let tint = if !stale && v == Some(0) {
                CORAL
            } else if stale {
                MUTED
            } else {
                WHITE
            };
            draw.text(x + bar + 5.0, y + 4.0, 10.0, &label, tint);
        }
    }
}

unsafe extern "C" fn heat(_: Rid, painter: *mut RPainter, w: f32, _: f32, data: *mut c_void) {
    let state = unsafe { &*data.cast::<RefCell<Dashboard>>() }.borrow();
    let draw = Draw(painter);
    let (width, gap) = heat_tile(w, state.heat.len());
    for (index, value) in state.heat.iter().enumerate() {
        let color = match value {
            None => TRACK,
            Some(0..=10) => CORAL,
            Some(11..=35) => AMBER,
            Some(36..=65) => (0.63, 0.72, 0.36),
            Some(_) => FIVE,
        };
        let x = (width + gap) * index as f32;
        draw.rect(
            [x, 4.0],
            [width, 19.0],
            3.0,
            color,
            if value.is_some() { 0.82 } else { 1.0 },
        );
        if state.heat_hover == Some(index) {
            let (r, g, b) = WHITE;
            unsafe { Rdraw_rect_outline(painter, x, 4.0, width, 19.0, 3.0, 1.0, r, g, b, 1.0) };
        }
        if let Some(value) = value.filter(|_| width >= 28.0) {
            draw.text(x + 4.0, 5.0, 9.0, &format!("{value}%"), (0.04, 0.11, 0.08));
        }
    }
    if let Some(index) = state.heat_hover {
        let span = state.period / state.heat.len() as u64;
        let from = model::countdown((state.heat.len() - index) as u64 * span);
        let value = state.heat[index].map_or_else(
            || tr("No checks", "Нет проверок").into(),
            |value| format!("{value}%"),
        );
        draw.text(
            0.0,
            27.0,
            10.0,
            &local_format!("From {from} ago · {value}", "С {from} назад · {value}"),
            WHITE,
        );
    } else if !state.heat.is_empty() {
        let right = ((width + gap) * state.heat.len() as f32 - gap - 27.0).max(44.0);
        draw.text(0.0, 27.0, 10.0, state.axes[0], MUTED);
        draw.text(right, 27.0, 10.0, tr("Now", "Сейчас"), MUTED);
    }
}

fn heat_tile(width: f32, count: usize) -> (f32, f32) {
    let gap = if count > 10 { 2.5 } else { 5.0 };
    (
        ((width + gap) / count.max(1) as f32 - gap).clamp(2.0, 48.0),
        gap,
    )
}

unsafe extern "C" fn heat_hover(widget: Rid, event: *const REvent, data: *mut c_void) -> i32 {
    let event = unsafe { &*event };
    if matches!(
        event.type_,
        R_EVENT_MOUSE_MOVE | R_EVENT_MOUSE_ENTER | R_EVENT_MOUSE_LEAVE
    ) {
        let mut dashboard = unsafe { &*data.cast::<RefCell<Dashboard>>() }.borrow_mut();
        let mut width = 0.0;
        unsafe { Rwidget_get_rect(widget, null_mut(), null_mut(), &mut width, null_mut()) };
        let (tile, gap) = heat_tile(width, dashboard.heat.len());
        let unit = event.local_x / (tile + gap);
        let index = unit as usize;
        let next = (event.type_ != R_EVENT_MOUSE_LEAVE
            && event.local_x >= 0.0
            && index < dashboard.heat.len()
            && (4.0..23.0).contains(&event.local_y)
            && unit.fract() * (tile + gap) < tile)
            .then_some(index);
        if dashboard.heat_hover != next {
            dashboard.heat_hover = next;
            unsafe { Rwidget_invalidate(widget) };
        }
    }
    0
}
