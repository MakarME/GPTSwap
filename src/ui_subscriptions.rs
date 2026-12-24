use super::{
    AMBER, App, CORAL, Card, Color, Draw, FIVE, MUTED, TRACK, WEEK, WHITE, c, local_format,
    paint_cards, tr,
};
use crate::{
    model::{self, Account},
    subscription::{Billing, Date, Plan, local_time},
};
use raven::*;
use std::{cell::RefCell, collections::BTreeMap, ffi::c_void};

#[derive(Default)]
pub(super) struct Panel {
    cards: [Card; 3],
    mix: Vec<(&'static str, usize, Color)>,
    run: Option<Run>,
    rows: Vec<Row>,
    individual: bool,
}

struct Run {
    from: u64,
    paid_to: u64,
    free: Option<u64>,
    expected: Option<u64>,
}

struct Row {
    name: String,
    plan: Option<Plan>,
    duration: String,
    date: String,
    billing: Option<Billing>,
    unavailable: bool,
    status: &'static str,
    tint: Color,
}

impl App {
    pub(super) fn bind_subscription_stats(&self) {
        let state = std::ptr::from_ref(self.stats.plan_view.as_ref())
            .cast_mut()
            .cast::<c_void>();
        let widgets: [(&str, RPaintCallback); 3] = [
            ("planSummary", Some(summary)),
            ("planTimeline", Some(timeline)),
            ("planRows", Some(rows)),
        ];
        for (name, callback) in widgets {
            unsafe { Rcustom_set_paint_callback(self.widget(name), callback, state) };
        }
    }

    pub(super) fn render_subscription_stats(&self, accounts: &[&Account], now: u64) {
        let individual = self.stats.account.is_some();
        let panel = Panel::build(accounts, now, individual);
        let detail = if individual {
            tr("Subscription timeline", "Лента подписки")
        } else {
            tr("Plan distribution", "Распределение по тарифам")
        };
        self.label("planDetailTitle", detail);
        let hint = accounts.first().filter(|_| individual).map_or_else(
            || tr("Dates come from ChatGPT Billing. Select an account to see its timeline.", "Даты загружаются из раздела оплаты ChatGPT. Выберите аккаунт для просмотра ленты.").to_owned(),
            |account| detail_hint(account, now),
        );
        self.label("planDetailHint", &hint);
        let previous = accounts.first().filter(|_| individual).and_then(|account| {
            let sub = &account.subscription;
            sub.current().filter(|period| period.plan.paid())?;
            let (paid, free) = sub.last_loss()?;
            Some(local_format!(
                "Previous ending · Paid at {} · Free at {}",
                "Предыдущее завершение · Платный тариф {} · Free {}",
                local_time(paid.last),
                local_time(free.first)
            ))
        });
        self.label("planPreviousLoss", previous.as_deref().unwrap_or_default());
        unsafe {
            Rwidget_set_visibility(
                self.widget("planPreviousLoss"),
                if previous.is_some() {
                    R_VISIBLE
                } else {
                    R_COLLAPSED
                },
            );
            Rwidget_set_size(
                self.widget("planTimeline"),
                0.0,
                if individual {
                    84.0
                } else {
                    55.0 + 16.0 * panel.mix.len().saturating_sub(1).div_euclid(4) as f32
                },
            );
            Rwidget_set_size(
                self.widget("planRows"),
                0.0,
                21.0 + 29.0 * panel.rows.len().max(1) as f32,
            );
            Rwidget_set_accessible_description(self.widget("planTimeline"), c(&hint).as_ptr());
            let summary = panel
                .cards
                .iter()
                .map(|card| format!("{} {}", card.title, card.value))
                .collect::<Vec<_>>()
                .join(" · ");
            Rwidget_set_accessible_description(self.widget("planSummary"), c(&summary).as_ptr());
        }
        *self.stats.plan_view.borrow_mut() = panel;
        for name in ["planSummary", "planTimeline", "planRows"] {
            unsafe { Rwidget_invalidate(self.widget(name)) };
        }
    }
}

impl Panel {
    fn build(accounts: &[&Account], now: u64, individual: bool) -> Self {
        let mut mix = BTreeMap::new();
        let mut active = 0;
        let mut deactivated = 0;
        let mut disabled = 0;
        let mut past_date = 0;
        let mut losses = 0;
        let mut run = None;
        let mut rows = Vec::with_capacity(accounts.len());
        for account in accounts {
            let sub = &account.subscription;
            let current = sub.current();
            let plan = current.map(|p| p.plan);
            let blocked = account.deactivated_at().is_some();
            let paused = account.is_disabled();
            if blocked {
                deactivated += 1;
            } else if paused {
                disabled += 1;
            } else {
                if let Some(plan) = plan {
                    *mix.entry(plan).or_insert(0) += 1;
                }
                active += usize::from(plan.is_some_and(Plan::paid));
                past_date += usize::from(sub.is_past_date());
            }
            losses += sub
                .periods
                .windows(2)
                .filter(|p| p[0].plan.paid() && !p[1].plan.paid())
                .count();
            let ended = current
                .is_some_and(|p| !p.plan.paid())
                .then(|| sub.last_loss())
                .flatten();
            let date = sub
                .expected_end
                .or_else(|| ended.and_then(|(_, free)| free.expected_end));
            let billing = sub
                .billing
                .or_else(|| ended.and_then(|(_, free)| free.billing));
            let expected_at = billing
                .map(|billing| billing.until)
                .or_else(|| date.and_then(Date::end_at));
            let (status, tint) = if blocked {
                (
                    tr("Deleted or deactivated", "Удалён или деактивирован"),
                    CORAL,
                )
            } else if paused {
                (tr("Disabled", "Отключён"), MUTED)
            } else if ended.is_some() {
                (tr("Ended", "Завершилась"), CORAL)
            } else if sub.is_past_date() {
                (tr("Past listed date", "Дольше даты на сайте"), AMBER)
            } else if current.is_some_and(|p| p.plan.paid())
                && expected_at.is_some_and(|at| at <= now)
            {
                (tr("Awaiting recheck", "Ждёт проверки"), AMBER)
            } else if current.is_some_and(|p| p.plan.paid()) {
                (tr("Confirmed", "Подтверждена"), FIVE)
            } else if plan == Some(Plan::Free) {
                ("Free", MUTED)
            } else {
                (tr("Awaiting first check", "Ждёт первой проверки"), MUTED)
            };
            let observed = sub.last_paid_run();
            if individual {
                run = observed.map(|(from, paid_to)| Run {
                    from,
                    paid_to,
                    free: ended.map(|(_, free)| free.first),
                    expected: expected_at,
                });
            }
            rows.push(Row {
                name: account.name().to_owned(),
                plan,
                date: billing.map_or_else(
                    || date.map_or_else(|| "—".into(), |date| date.to_string()),
                    |billing| local_time(billing.until),
                ),
                billing,
                unavailable: blocked || paused,
                duration: observed
                    .map_or_else(|| "—".into(), |(from, to)| observed_duration(to - from)),
                status,
                tint,
            });
        }
        rows.sort_by_cached_key(|row| row.name.to_lowercase());
        let count = accounts.len();
        let fraction = |n| (count != 0).then(|| n as f32 / count as f32);
        let cards = if let Some(row) = rows.first().filter(|_| individual) {
            [
                Card {
                    title: if row.unavailable {
                        tr("Last known plan", "Последний известный тариф")
                    } else {
                        tr("Current plan", "Текущий тариф")
                    },
                    value: row.plan.map_or("—", Plan::name).into(),
                    detail: row.status.into(),
                    fraction: row
                        .plan
                        .filter(|_| !row.unavailable)
                        .map(|plan| f32::from(plan.paid())),
                },
                Card {
                    title: tr("Observed duration", "Наблюдаемый срок"),
                    value: row.duration.clone(),
                    detail: tr(
                        "First to last paid check",
                        "Между проверками платного тарифа",
                    )
                    .into(),
                    fraction: None,
                },
                Card {
                    title: match row.billing.and_then(|billing| billing.renews) {
                        Some(true) => tr("Next renewal", "Дата продления"),
                        Some(false) => tr("Billing period ends", "Конец оплаченного периода"),
                        None => tr("Billing date", "Дата из раздела оплаты"),
                    },
                    value: row.date.clone(),
                    detail: if row.billing.is_some() {
                        tr(
                            "ChatGPT Billing · local time",
                            "ChatGPT Billing · местное время",
                        )
                    } else if row.date != "—" {
                        tr("Entered manually", "Указана вручную")
                    } else {
                        tr("Date unavailable", "Дата пока недоступна")
                    }
                    .into(),
                    fraction: None,
                },
            ]
        } else {
            [
                Card {
                    title: tr("Confirmed paid plans", "Подтверждённые подписки"),
                    value: active.to_string(),
                    detail: local_format!(
                        "{} plans checked",
                        "Проверено тарифов {}",
                        mix.values().sum::<usize>()
                    ),
                    fraction: fraction(active),
                },
                Card {
                    title: tr("Active past listed date", "Работают дольше даты на сайте"),
                    value: past_date.to_string(),
                    detail: tr(
                        "Confirmed after the listed end",
                        "Проверено после указанного срока",
                    )
                    .into(),
                    fraction: fraction(past_date),
                },
                Card {
                    title: tr("Recorded endings", "Завершения подписок"),
                    value: losses.to_string(),
                    detail: tr("Transitions to Free", "Переходы на Free").into(),
                    fraction: None,
                },
            ]
        };
        let unchecked = count - deactivated - disabled - mix.values().sum::<usize>();
        let palette = [FIVE, WEEK, AMBER, (0.72, 0.64, 0.96)];
        let mix = mix
            .into_iter()
            .enumerate()
            .map(|(i, (plan, n))| {
                let color = if plan == Plan::Free {
                    MUTED
                } else {
                    palette[i % palette.len()]
                };
                (plan.name(), n, color)
            })
            .chain((deactivated > 0).then_some((
                tr("Deactivated", "Деактивированы"),
                deactivated,
                CORAL,
            )))
            .chain((disabled > 0).then_some((
                tr("Disabled", "Отключены"),
                disabled,
                (0.45, 0.48, 0.52),
            )))
            .chain((unchecked > 0).then_some((tr("Unchecked", "Не проверены"), unchecked, MUTED)))
            .collect();
        Self {
            cards,
            mix,
            run,
            rows,
            individual,
        }
    }
}

fn observed_duration(seconds: u64) -> String {
    if seconds < 60 {
        tr("< 1 min", "< 1 мин").into()
    } else {
        model::countdown(seconds)
    }
}

fn detail_hint(account: &Account, now: u64) -> String {
    if let Some(at) = account.deactivated_at() {
        return local_format!(
            "OpenAI reported the account was deleted or deactivated on {}.",
            "Статус «Удалён или деактивирован» обнаружен {}.",
            local_time(at)
        );
    }
    if account.is_disabled() {
        return tr(
            "Account disabled. Showing the last recorded subscription details.",
            "Аккаунт отключён. Показаны последние сохранённые данные подписки.",
        )
        .into();
    }
    let sub = &account.subscription;
    let Some(current) = sub.current() else {
        return tr(
            "Plan data appears after a successful account check.",
            "Тариф появится после успешной проверки аккаунта.",
        )
        .into();
    };
    if let Some((paid, free)) = sub.last_loss().filter(|_| !current.plan.paid()) {
        let mut detail = local_format!(
            "Last paid check {} · First seen on Free {}",
            "Платный тариф {} · Free обнаружен {}",
            local_time(paid.last),
            local_time(free.first)
        );
        if let Some(end) = free
            .billing
            .map(|billing| billing.until)
            .or_else(|| free.expected_end.and_then(Date::end_at))
            .filter(|&end| end < paid.last)
        {
            detail.push_str(&local_format!(
                " · Access lasted at least {} past the listed date",
                " · Подписка продержалась дольше указанного срока минимум на {}",
                observed_duration(paid.last - end)
            ));
        }
        return detail;
    }
    let checked = local_time(current.last);
    if sub.is_past_date()
        && let Some(end) = sub.end_at()
    {
        return local_format!(
            "Last paid check {checked} · At least {} past the listed date",
            "Платный тариф подтверждён {checked} · Дольше даты на сайте минимум на {}",
            observed_duration(current.last.saturating_sub(end))
        );
    }
    if current.plan.paid() && sub.end_at().is_some_and(|end| now >= end) {
        return local_format!(
            "Listed date passed · Last confirmed {checked} · Awaiting recheck",
            "Дата на сайте прошла · Последняя проверка {checked} · Ждём перепроверки"
        );
    }
    if current.plan.paid()
        && let Some((first, _)) = sub.last_paid_run()
    {
        return local_format!(
            "First seen on a paid plan {} · Last confirmed {checked}",
            "Впервые замечена {} · Подтверждена {checked}",
            local_time(first)
        );
    }
    local_format!("Free confirmed {checked}", "Free подтверждён {checked}")
}

unsafe extern "C" fn summary(_: Rid, painter: *mut RPainter, w: f32, h: f32, data: *mut c_void) {
    let panel = unsafe { &*data.cast::<RefCell<Panel>>() }.borrow();
    paint_cards(&Draw(painter), w, h, &panel.cards, [FIVE, AMBER, CORAL]);
}

unsafe extern "C" fn timeline(_: Rid, painter: *mut RPainter, w: f32, _: f32, data: *mut c_void) {
    let panel = unsafe { &*data.cast::<RefCell<Panel>>() }.borrow();
    let draw = Draw(painter);
    if panel.individual {
        if let Some(run) = &panel.run {
            draw_run(&draw, w, run);
        } else {
            draw.text(
                0.0,
                15.0,
                13.0,
                tr("No paid plan observed", "Платный тариф пока не наблюдался"),
                MUTED,
            );
        }
    } else {
        draw_mix(&draw, w, &panel);
    }
}

fn draw_run(draw: &Draw, w: f32, run: &Run) {
    let start = run.expected.map_or(run.from, |end| end.min(run.from));
    let end = run
        .paid_to
        .max(run.free.unwrap_or(0))
        .max(run.expected.unwrap_or(0));
    let w = w.max(100.0);
    let position = |t| 8.0 + (w - 16.0) * (t - start) as f32 / (end - start).max(1) as f32;
    let from = position(run.from);
    let last = position(run.paid_to);
    draw.rect([8.0, 29.0], [w - 16.0, 7.0], 3.5, TRACK, 1.0);
    draw.line([from, 32.5], [last, 32.5], 6.0, FIVE, 1.0);
    draw.dot([from, 32.5], 4.0, FIVE, 1.0);
    draw.dot([last, 32.5], 4.0, FIVE, 1.0);
    draw.text(
        8.0,
        49.0,
        11.0,
        tr("● Paid plan observed", "● Платный тариф наблюдался"),
        FIVE,
    );
    if let Some(date) = run.expected {
        let x = position(date);
        draw.line([x, 9.0], [x, 43.0], 1.5, AMBER, 1.0);
        draw.text(
            (x - 35.0).clamp(0.0, w - 100.0),
            0.0,
            10.0,
            tr("Listed end", "Дата на сайте"),
            AMBER,
        );
    }
    if let Some(free) = run.free {
        let x = position(free);
        for i in 0..(((x - last) / 8.0) as usize).min(150) {
            draw.rect([last + i as f32 * 8.0, 30.5], [4.0, 4.0], 2.0, CORAL, 0.85);
        }
        draw.dot([x, 32.5], 4.0, CORAL, 1.0);
        draw.text(
            w * 0.49,
            49.0,
            11.0,
            tr(
                "● Free detected · access ended between checks",
                "● Free обнаружен · доступ исчез между проверками",
            ),
            CORAL,
        );
    }
}

fn draw_mix(draw: &Draw, w: f32, panel: &Panel) {
    let count = panel.rows.len();
    let available = (w - 2.0).max(1.0);
    draw.rect([0.0, 7.0], [available, 12.0], 5.0, TRACK, 1.0);
    let mut left = 0.0;
    let gap = 3.0;
    for (i, &(label, n, color)) in panel.mix.iter().enumerate() {
        let width = n as f32 / count as f32 * available;
        draw.rect([left, 7.0], [(width - gap).max(1.0), 12.0], 3.0, color, 0.9);
        left += width;
        draw.text(
            (i % 4) as f32 * w / 4.0,
            28.0 + (i / 4) as f32 * 16.0,
            11.0,
            &format!("● {label} · {n}"),
            color,
        );
    }
    if count == 0 {
        draw.text(
            0.0,
            28.0,
            11.0,
            tr("No saved accounts", "Нет сохранённых аккаунтов"),
            MUTED,
        );
    }
}

unsafe extern "C" fn rows(_: Rid, painter: *mut RPainter, w: f32, _: f32, data: *mut c_void) {
    let panel = unsafe { &*data.cast::<RefCell<Panel>>() }.borrow();
    let draw = Draw(painter);
    let columns = [3.0, w * 0.29, w * 0.43, w * 0.59, w * 0.76, w];
    let headers = [
        tr("Account", "Аккаунт"),
        tr("Plan", "Тариф"),
        tr("Observed", "Наблюдалась"),
        tr("Listed end", "Дата на сайте"),
        tr("Status", "Статус"),
    ];
    for (i, title) in headers.into_iter().enumerate() {
        draw.text(columns[i] + 4.0, 0.0, 11.0, title, MUTED);
    }
    if panel.rows.is_empty() {
        draw.text(
            7.0,
            22.0,
            12.0,
            tr(
                "Add an account to start tracking.",
                "Добавьте аккаунт для отслеживания.",
            ),
            MUTED,
        );
    }
    for (index, row) in panel.rows.iter().enumerate() {
        let y = 18.0 + index as f32 * 29.0;
        draw.rect([0.0, y], [w, 25.0], 5.0, row.tint, 0.075);
        draw.line([1.0, y + 6.0], [1.0, y + 19.0], 1.5, row.tint, 0.85);
        let plan = row.plan.map_or("—", Plan::name);
        for (i, (label, tint)) in [
            (&*row.name, WHITE),
            (plan, row.tint),
            (&*row.duration, WHITE),
            (&*row.date, MUTED),
            (row.status, row.tint),
        ]
        .into_iter()
        .enumerate()
        {
            let x = columns[i] + 4.0;
            draw.clip(x, y, columns[i + 1] - x - 5.0, 26.0, || {
                draw.text(x, y + 5.0, 12.0, label, tint)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription::Observation;

    #[test]
    fn a_deactivated_paid_account_keeps_its_plan_history_and_leaves_the_active_mix() {
        let mut paid = Account::default();
        paid.subscription.observe(Observation {
            plan: Plan::Plus,
            at: 100,
        });
        let mut blocked = paid.clone();
        blocked.observe_access(true, 120);
        let panel = Panel::build(&[&paid, &blocked], 130, false);

        assert_eq!(panel.cards[0].value, "1");
        assert!(
            panel
                .mix
                .iter()
                .any(|&(label, n, _)| label == "Plus" && n == 1)
        );
        assert!(
            panel
                .mix
                .iter()
                .any(|&(_, n, color)| n == 1 && color == CORAL)
        );
        assert!(
            panel
                .rows
                .iter()
                .any(|row| row.unavailable && row.plan == Some(Plan::Plus))
        );
    }
}
