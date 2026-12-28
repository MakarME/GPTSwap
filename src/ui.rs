use crate::i18n::local_format;
use crate::{
    crypto,
    i18n::{self, Language, tr},
    mcp::{self, Lease, LeaseState, Tool},
    mcp_pipe,
    model::{self, Account, Usage},
    native,
    purchase::{Pair, Quote},
    session::{self, AccountCheck, Cancellation},
    store::{self, Preferences},
    subscription::Date,
    task_resume, update,
};
use raven::*;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::{HashMap, HashSet},
    ffi::{CStr, CString, OsStr, c_char, c_void},
    io,
    mem::MaybeUninit,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{IsIconic, MB_ICONERROR, MB_OK, MessageBoxW},
};

#[path = "ui_mcp.rs"]
mod automation;
#[path = "ui_copy.rs"]
mod copy;
#[path = "ui_email.rs"]
mod email;
#[path = "ui_settings.rs"]
mod settings;
#[path = "ui_stats.rs"]
mod statistics;
use settings::UpdateState;
use statistics::{Range as StatsRange, Stats, StatsView};

const MAIN_XML: &str = include_str!("window.xml");
const LIQUID_INTERVAL: f64 = 1.0 / 30.0;
const ACCOUNT_NOTICE_TAG: &str = "account:";
type Expired = [Option<u64>; 2];
struct CellRow {
    values: [CString; 6],
    active: bool,
    deactivated: bool,
    disabled: bool,
}
type TableRows = RefCell<Vec<CellRow>>;

fn account_headers() -> [&'static str; 6] {
    [
        tr("Account", "Аккаунт"),
        tr("Plan", "Тариф"),
        tr("5 hours", "5 часов"),
        tr("Week", "Неделя"),
        tr("Resets", "Сбросы"),
        tr("Last checked", "Проверено"),
    ]
}

#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Accounts,
    Stats,
    Editor,
    Settings,
}

enum Action {
    Accounts,
    Stats,
    StatsAccount,
    StatsMetric,
    StatsView(StatsView),
    PurchaseChanged,
    PurchaseRateRetry,
    ExpenseRates,
    TokenRefresh,
    StatsRange(StatsRange),
    Settings,
    TraySetting,
    StartupSetting,
    SwapWarningSetting,
    AutoSwitchSetting,
    AutoThresholdSetting,
    ReopenChatsSetting,
    RetryQuotaSetting,
    WaitSetting,
    BalanceSetting,
    McpSetting,
    Diagnostics,
    ExportLog,
    ClearLog,
    Language,
    Update,
    Close,
    ShowWindow,
    ShowAccount(String),
    Exit,
    Add,
    Edit,
    Save,
    Import,
    Export,
    Restore,
    Sort(SortColumn, bool),
    Switch,
    AutoSwitch,
    ForceSwitch,
    ReleaseMcpLease,
    Ping(bool),
    VerifyPhone,
    CopyLogin,
    CopyField(copy::Field),
    ToggleAccount,
    SelectionChanged,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
enum SortColumn {
    Account,
    Plan,
    FiveHour,
    Weekly,
    Resets,
    Checked,
}

impl SortColumn {
    fn from_index(column: i32) -> Option<Self> {
        [
            Self::Account,
            Self::Plan,
            Self::FiveHour,
            Self::Weekly,
            Self::Resets,
            Self::Checked,
        ]
        .get(column as usize)
        .copied()
    }
}

fn optional_sort_key(value: Option<u64>, descending: bool) -> (bool, u64) {
    value.map_or((true, 0), |value| {
        (false, if descending { u64::MAX - value } else { value })
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchSource {
    Manual,
    Tray,
    Automatic,
    Mcp,
}

enum Request {
    Switch {
        key: String,
        force: bool,
        source: SwitchSource,
    },
    AutoSwitch {
        force: bool,
    },
    Ping(Vec<String>),
    VerifyPhone(String),
}

impl Request {
    fn waits_for_tasks(&self) -> bool {
        matches!(
            self,
            Self::Switch { force: false, .. } | Self::AutoSwitch { force: false }
        )
    }

    fn force(&mut self) {
        if let Self::Switch { force, .. } | Self::AutoSwitch { force } = self {
            *force = true;
        }
    }
}

enum Event {
    EmailAccess(String, mpsc::Sender<bool>),
    EmailAnswer(Rid, bool),
    Action(Action),
    Progress(String),
    Snapshot(String, AccountCheck),
    Active(io::Result<(Option<String>, Option<AccountCheck>)>),
    Inactive(String, Expired, io::Result<AccountCheck>),
    Switched(String, bool, io::Result<session::SwitchOutcome>),
    PingResult(String, io::Result<AccountCheck>),
    PingFinished(String),
    PhoneVerificationFinished(String, io::Result<()>),
    PurchaseRate(Pair, Option<Quote>),
    TokenScan,
    Mcp(Value, mpsc::SyncSender<Value>, Instant),
    UpdateChecked(io::Result<Option<update::Release>>),
    UpdateReady(update::Release, io::Result<update::Staged>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Background,
    Switch,
    Ping,
    VerifyPhone,
}

struct Running {
    cancel: Arc<Cancellation>,
    handle: JoinHandle<()>,
    kind: Job,
}

struct Recheck {
    expired: Expired,
    next: Instant,
    note: &'static str,
}

#[derive(Default)]
struct AutoSwitchEpisode {
    source: Option<String>,
    tried: HashSet<String>,
    cancelled: bool,
    running: bool,
}

struct App {
    root: Rid,
    table: Rid,
    dir: PathBuf,
    accounts: Vec<Account>,
    stats: Stats,
    purchase_fx: statistics::PurchaseFx,
    active: Option<String>,
    selection: Option<String>,
    order: Vec<String>,
    cells: Box<TableRows>,
    sort: SortColumn,
    descending: bool,
    pane: Pane,
    editing: Option<String>,
    next_active: Instant,
    active_checked: bool,
    clock: u64,
    retries: HashMap<String, Recheck>,
    plan_retries: HashMap<String, Instant>,
    next_plan_job: Instant,
    job: Option<Running>,
    email_prompt: Option<email::Prompt>,
    copy_menu: Option<copy::Menu>,
    queued: Option<Request>,
    retry_switch_at: Instant,
    tx: mpsc::Sender<Event>,
    callback_tx: Box<mpsc::Sender<Event>>,
    prefs: Preferences,
    tray: Rid,
    tray_items: [Rid; 5],
    tray_tooltip: String,
    tray_hidden: bool,
    lease: Option<Lease>,
    refresh_finished_at: Option<u64>,
    update: UpdateState,
    auto_switch: AutoSwitchEpisode,
}

fn c(s: &str) -> CString {
    CString::new(s.replace('\0', "�")).expect("no interior NUL")
}

fn text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }
}

pub fn native_error(error: &str) {
    let error = store::wide(OsStr::new(error));
    let title = store::wide(OsStr::new("GPTSwap"));
    unsafe {
        MessageBoxW(
            null_mut(),
            error.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn tint(role: RColorRole, rgb: u32) {
    let [_, red, green, blue] = rgb.to_be_bytes();
    unsafe {
        Rtheme_set_color(
            role,
            f32::from(red) / 255.0,
            f32::from(green) / 255.0,
            f32::from(blue) / 255.0,
            1.0,
        );
    }
}

const ICON_SIDE: i32 = 48;
const ICON_RGBA: &[u8; (ICON_SIDE * ICON_SIDE * 4) as usize] =
    include_bytes!("../assets/terminal.rgba");

pub fn run(
    dir: PathBuf,
    accounts: Vec<Account>,
    restored: bool,
    at_startup: bool,
    mcp_host: bool,
    startup: Option<crate::update_install::Startup>,
) -> io::Result<()> {
    let (prefs, prefs_error) = match store::load_preferences(&dir) {
        Ok(prefs) => (prefs, None),
        Err(error) => (Preferences::default(), Some(error.to_string())),
    };
    let title = c("GPTSwap");
    let settings = RInitDesc {
        backend: R_BACKEND_DEFAULT,
        app_name: title.as_ptr(),
        worker_threads: -1,
        disable_render_thread: 1,
        disable_vsync: 0,
        enable_validation: 0,
        headless: 0,
        ui_scale: 1.0,
    };
    if unsafe {
        Rset_allocator(Rallocator_get_system());
        Rinit_ex(&settings)
    } == 0
    {
        return Err(io::Error::other(tr(
            "Raven could not start Vulkan. Check your graphics driver.",
            "Raven не запустил Vulkan. Проверьте драйвер видеокарты.",
        )));
    }
    unsafe {
        Rtheme_apply(R_THEME_DARK);
    }
    i18n::init(prefs.language);
    for (role, rgb) in [
        (R_COLOR_WINDOW, 0x121413),
        (R_COLOR_PANEL, 0x1d1e1e),
        (R_COLOR_BORDER, 0x353936),
        (R_COLOR_TEXT, 0xe9ede9),
        (R_COLOR_TEXT_DISABLED, 0x818a84),
        (R_COLOR_TEXT_PLACEHOLDER, 0x9ea7a0),
        (R_COLOR_CONTROL, 0x252826),
        (R_COLOR_CONTROL_HOVERED, 0x303631),
        (R_COLOR_CONTROL_PRESSED, 0x37483b),
        (R_COLOR_CONTROL_BORDER, 0x373d38),
        (R_COLOR_INPUT, 0x181b19),
        (R_COLOR_HEADER, 0x222624),
        (R_COLOR_ACCENT, 0x2e8b57),
        (R_COLOR_ACCENT_HOVERED, 0x3ba06a),
        (R_COLOR_ACCENT_PRESSED, 0x267448),
        (R_COLOR_ACCENT_TEXT, 0xffffff),
        (R_COLOR_FOCUS, 0x61bf83),
        (R_COLOR_SELECTION, 0x234731),
        (R_COLOR_ROW_HOVERED, 0x263029),
        (R_COLOR_SEPARATOR, 0x393e3a),
    ] {
        tint(role, rgb);
    }
    unsafe {
        Rtheme_set_metric(R_METRIC_CORNER_RADIUS, 7.0);
        Rtheme_set_metric(R_METRIC_ROW_HEIGHT, 34.0);
        Rtheme_set_metric(R_METRIC_FONT_SIZE, 14.0);
        if let Some(windir) = std::env::var_os("WINDIR") {
            let font_path = PathBuf::from(windir).join("Fonts/segoeui.ttf");
            let font = Rfont_create_from_file(c(&font_path.to_string_lossy()).as_ptr());
            if font != 0 {
                Rtheme_set_font(font);
            }
        }
    }
    let start_hidden = mcp_host || (at_startup && prefs.minimize_to_tray);
    let hidden_xml;
    let xml = if start_hidden {
        hidden_xml = MAIN_XML.replacen("<Window ", "<Window Hidden=\"true\" ", 1);
        &hidden_xml
    } else {
        MAIN_XML
    };
    let root = unsafe { Rwindow_create_from_xml(xml.as_ptr().cast(), xml.len()) };
    if root == 0 {
        unsafe {
            Rshutdown();
        }
        return Err(io::Error::other(tr(
            "Raven could not create the main window.",
            "Raven не смог построить главное окно.",
        )));
    }
    let table = widget_find(root, "table");
    if table == 0 {
        unsafe {
            Rshutdown();
        }
        return Err(io::Error::other(tr(
            "The accounts table is missing.",
            "Не найдена таблица аккаунтов.",
        )));
    }
    let (tx, rx) = mpsc::channel();
    email::bind(&tx);
    for (name, factory) in [
        ("accounts", (|| Action::Accounts) as fn() -> Action),
        ("stats", || Action::Stats),
        ("stats-account", || Action::StatsAccount),
        ("stats-metric", || Action::StatsMetric),
        ("stats-limits", || Action::StatsView(StatsView::Limits)),
        ("stats-plans", || Action::StatsView(StatsView::Plans)),
        ("stats-expenses", || Action::StatsView(StatsView::Expenses)),
        ("stats-tokens", || Action::StatsView(StatsView::Tokens)),
        ("token-refresh", || Action::TokenRefresh),
        ("purchase-change", || Action::PurchaseChanged),
        ("purchase-retry", || Action::PurchaseRateRetry),
        ("expense-rates", || Action::ExpenseRates),
        ("stats-day", || Action::StatsRange(StatsRange::Day)),
        ("stats-week", || Action::StatsRange(StatsRange::Week)),
        ("stats-month", || Action::StatsRange(StatsRange::Month)),
        ("settings", || Action::Settings),
        ("tray-setting", || Action::TraySetting),
        ("startup-setting", || Action::StartupSetting),
        ("swap-warning-setting", || Action::SwapWarningSetting),
        ("auto-switch-setting", || Action::AutoSwitchSetting),
        ("auto-threshold-setting", || Action::AutoThresholdSetting),
        ("reopen-chats", || Action::ReopenChatsSetting),
        ("retry-quota", || Action::RetryQuotaSetting),
        ("wait-for-tasks", || Action::WaitSetting),
        ("balance-limits", || Action::BalanceSetting),
        ("mcp-setting", || Action::McpSetting),
        ("diagnostics", || Action::Diagnostics),
        ("export-log", || Action::ExportLog),
        ("clear-log", || Action::ClearLog),
        ("language", || Action::Language),
        ("update", || Action::Update),
        ("show-window", || Action::ShowWindow),
        ("auto-switch", || Action::AutoSwitch),
        ("force-switch", || Action::ForceSwitch),
        ("release-mcp-lease", || Action::ReleaseMcpLease),
        ("exit-app", || Action::Exit),
        ("add", || Action::Add),
        ("edit", || Action::Edit),
        ("save", || Action::Save),
        ("import", || Action::Import),
        ("export", || Action::Export),
        ("restore", || Action::Restore),
        ("switch", || Action::Switch),
        ("ping", || Action::Ping(false)),
        ("ping-all", || Action::Ping(true)),
        ("verify-phone", || Action::VerifyPhone),
        ("copy-login", || Action::CopyLogin),
        ("copy-email", || Action::CopyField(copy::Field::Email)),
        ("copy-password", || Action::CopyField(copy::Field::Password)),
        ("copy-totp", || Action::CopyField(copy::Field::Code)),
        ("copy-totp-key", || Action::CopyField(copy::Field::Key)),
        ("toggle-account", || Action::ToggleAccount),
        ("cancel", || Action::Cancel),
    ] {
        let tx = tx.clone();
        action_bind(name, move |_, _| {
            let _ = tx.send(Event::Action(factory()));
        });
    }
    unsafe extern "C" fn activate(_: Rid, _: i32, user_data: *mut c_void) {
        let tx = unsafe { &*(user_data.cast::<mpsc::Sender<Event>>()) };
        let _ = tx.send(Event::Action(Action::Switch));
    }
    unsafe extern "C" fn selection_changed(_: Rid, _: i32, user_data: *mut c_void) {
        let tx = unsafe { &*user_data.cast::<mpsc::Sender<Event>>() };
        post(tx, Event::Action(Action::SelectionChanged));
    }
    unsafe extern "C" fn close_window(_: Rid, data: *mut c_void) -> i32 {
        let tx = unsafe { &*data.cast::<mpsc::Sender<Event>>() };
        post(tx, Event::Action(Action::Close));
        0
    }
    unsafe extern "C" fn header_sort(_: Rid, column: i32, descending: i32, user_data: *mut c_void) {
        let tx = unsafe { &*(user_data.cast::<mpsc::Sender<Event>>()) };
        if let Some(column) = SortColumn::from_index(column) {
            let _ = tx.send(Event::Action(Action::Sort(column, descending != 0)));
        }
    }
    let mut activate_tx = Box::new(tx.clone());
    unsafe {
        let events = (&mut *activate_tx as *mut mpsc::Sender<Event>).cast();
        Rwindow_set_close_callback(root, Some(close_window), events);
        Rnotification_set_bring_to_front(0);
        Rnotification_set_callback(Some(notification_clicked), events);
        Rtable_set_activated_callback(table, Some(activate), events);
        Rtable_set_selection_changed_callback(table, Some(selection_changed), events);
        Rtable_set_sort_callback(table, Some(header_sort), events);
        for (index, (name, width)) in account_headers()
            .into_iter()
            .zip([185., 94., 115., 115., 63., 108.])
            .enumerate()
        {
            Rtable_add_column(table, c(name).as_ptr(), width);
            if index != 0 {
                Rtable_set_column_align(table, index as i32, 0.5);
            }
        }
        Rtable_set_column_fill(table, 0, 1.0);
    }
    let mut app = App {
        root,
        table,
        stats: Stats::load(&dir, &accounts, model::now()),
        purchase_fx: statistics::PurchaseFx::default(),
        dir,
        accounts,
        active: None,
        selection: None,
        order: Vec::new(),
        cells: Box::default(),
        sort: SortColumn::FiveHour,
        descending: true,
        pane: Pane::Accounts,
        editing: None,
        next_active: Instant::now(),
        active_checked: false,
        clock: 0,
        retries: HashMap::new(),
        plan_retries: HashMap::new(),
        next_plan_job: Instant::now() + Duration::from_secs(5 * 60),
        job: None,
        email_prompt: None,
        copy_menu: None,
        queued: None,
        retry_switch_at: Instant::now(),
        tx,
        callback_tx: activate_tx,
        prefs,
        tray: 0,
        tray_items: [0; 5],
        tray_tooltip: String::new(),
        tray_hidden: false,
        lease: None,
        refresh_finished_at: None,
        update: UpdateState::Unchecked,
        auto_switch: AutoSwitchEpisode::default(),
    };
    app.bind_stats();
    unsafe {
        Rtable_set_virtual_rows(table, 0, Some(cell_text), app.cells_pointer());
        Rtable_set_cell_color_callback(table, Some(cell_color), app.cells_pointer());
        Rtable_sort(table, app.sort as i32, 1);
    }
    app.pane(Pane::Accounts);
    unsafe {
        Rwindow_set_icon(root, ICON_RGBA.as_ptr(), ICON_SIDE, ICON_SIDE);
    }
    app.init_settings(prefs_error);
    if app.prefs.diagnostics
        && let Err(error) = crate::diagnostics::enable(&app.dir)
    {
        app.label("settingsStatus", &error.to_string());
    }
    app.start_token_monitor();
    match app.create_tray() {
        Ok(()) => app.tray_hidden = start_hidden,
        Err(error) => {
            app.set_checked("minimizeToTray", false);
            app.enabled("minimizeToTray", false);
            app.label("settingsStatus", &error.to_string());
            if start_hidden {
                app.show_window();
            }
        }
    }
    app.status(if restored {
        tr(
            "Accounts restored from the previous local copy.",
            "Аккаунты загружены из предыдущей локальной копии.",
        )
    } else if app.accounts.is_empty() {
        tr(
            "Add an account or import a CSV.",
            "Добавьте аккаунт или импортируйте CSV.",
        )
    } else {
        tr("Select an account.", "Выберите аккаунт.")
    });
    let broker = mcp_pipe::Endpoint::current().and_then(|endpoint| {
        let tx = app.tx.clone();
        mcp_pipe::Listener::start(&endpoint, move |request| {
            let (reply, rx) = mpsc::sync_channel(1);
            let timeout = Duration::from_secs(3);
            post(&tx, Event::Mcp(request, reply, Instant::now() + timeout));
            rx.recv_timeout(timeout).unwrap_or_else(|_| {
                mcp::failure("host_busy", "GPTSwap is busy. Try the request again.")
            })
        })
    });
    if broker.is_err() {
        app.label(
            "settingsStatus",
            tr(
                "The local MCP server is unavailable.",
                "Локальный MCP-сервер недоступен.",
            ),
        );
    }
    app.render();
    app.update_tray_tooltip();
    app.poll();
    crate::update_install::cleanup(startup);

    let hwnd = window_handle(root);
    let liquid = app.widget("liquid");
    let mut animation = 0;
    let now = Instant::now();
    let wall = model::now();
    let mut next_poll = app.poll_deadline(wall, now);
    let mut next_table = app.table_deadline(wall, now);
    let mut redraw = true;
    loop {
        let visible = !app.tray_hidden && unsafe { IsIconic(hwnd) == 0 };
        let token_visible = app.sync_token_monitor_visibility(visible);
        let animate = visible && unsafe { Rget_animations_enabled() != 0 };
        if animate && animation == 0 {
            animation = unsafe {
                Rtimer_create(
                    LIQUID_INTERVAL,
                    1,
                    Some(liquid_tick),
                    std::ptr::from_ref(&liquid).cast_mut().cast(),
                )
            };
        } else if !animate && animation != 0 {
            unsafe { Rtimer_destroy(animation) };
            animation = 0;
        }
        let now = Instant::now();
        let table_clock = if visible && app.pane == Pane::Accounts {
            next_table
        } else {
            None
        };
        let deadline = next_poll.into_iter().chain(table_clock).min();
        let timeout = if redraw || token_visible {
            0.0
        } else {
            deadline.map_or(-1.0, |at| at.saturating_duration_since(now).as_secs_f64())
        };
        if unsafe { Rwait_frame(timeout) } == 0 {
            break;
        }
        let mut changed = false;
        while let Ok(event) = rx.try_recv() {
            app.event(event);
            changed = true;
            if unsafe { Ris_running() } == 0 {
                break;
            }
        }
        if unsafe { Ris_running() } == 0 {
            break;
        }
        let minimized = unsafe { IsIconic(hwnd) != 0 };
        if app.prefs.minimize_to_tray && app.tray != 0 && !app.tray_hidden && minimized {
            app.hide_to_tray();
        }
        let now = Instant::now();
        let poll_due = next_poll.is_some_and(|at| at <= now);
        if changed || poll_due {
            app.poll();
            app.update_tray_tooltip();
            next_poll = app.poll_deadline(model::now(), now);
        }
        redraw = !app.tray_hidden
            && !minimized
            && (changed || poll_due || token_visible || table_clock.is_some_and(|at| at <= now));
        if redraw {
            app.sync_token_monitor_visibility(true);
            app.render();
            next_table = app.table_deadline(model::now(), now);
        }
    }
    app.stop_token_monitor();
    app.dismiss_email_prompt();
    drop(broker);
    if let Some(job) = app.job.take() {
        job.cancel.request();
        let _ = job.handle.join();
    }
    crate::diagnostics::disable();
    unsafe {
        if animation != 0 {
            Rtimer_destroy(animation);
        }
        Rshutdown();
    }
    Ok(())
}

fn window_handle(root: Rid) -> HWND {
    let mut window = MaybeUninit::<RNativeWindow>::uninit();
    if unsafe { Rwindow_get_native_handle(root, window.as_mut_ptr()) } != 0 {
        unsafe { window.assume_init().window as HWND }
    } else {
        null_mut()
    }
}

fn ask_email_access(tx: &mpsc::Sender<Event>, cancel: &Cancellation, email: &str) -> bool {
    let (reply, answer) = mpsc::channel();
    post(tx, Event::EmailAccess(email.to_owned(), reply));
    let deadline = Instant::now() + Duration::from_secs(90);
    while !cancel.is_cancelled() && Instant::now() < deadline {
        match answer.recv_timeout(Duration::from_millis(200)) {
            Ok(accepted) => return accepted,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    false
}

fn post(tx: &mpsc::Sender<Event>, event: Event) {
    if tx.send(event).is_ok() {
        unsafe {
            Rwake_up();
        }
    }
}

unsafe extern "C" fn tray_click(_: Rid, button: RMouseButton, data: *mut c_void) {
    if button == R_MOUSE_LEFT {
        let tx = unsafe { &*data.cast::<mpsc::Sender<Event>>() };
        post(tx, Event::Action(Action::ShowWindow));
    }
}

unsafe extern "C" fn liquid_tick(_: Rid, data: *mut c_void) {
    // Raven runs timers during the Win32 move/resize loop as well.
    unsafe { Rwidget_invalidate(*data.cast::<Rid>()) };
}

unsafe extern "C" fn notification_clicked(
    tag: *const c_char,
    event: RNotificationEvent,
    _: *const c_char,
    data: *mut c_void,
) {
    if event == R_NOTIFICATION_ACTIVATED
        && let Some(key) = text(tag).strip_prefix(ACCOUNT_NOTICE_TAG)
    {
        let tx = unsafe { &*data.cast::<mpsc::Sender<Event>>() };
        post(tx, Event::Action(Action::ShowAccount(key.to_owned())));
    }
}

unsafe extern "C" fn cell_text(_: Rid, row: i32, column: i32, data: *mut c_void) -> *const c_char {
    // Raven reads these pointers on the UI thread. Each CString lives in the
    // row cache until the next repaint updates that row.
    let rows = unsafe { &*data.cast::<TableRows>() }.borrow();
    rows.get(row as usize)
        .and_then(|row| row.values.get(column as usize))
        .map_or(null(), |value| value.as_ptr())
}

unsafe extern "C" fn cell_color(
    _: Rid,
    row: i32,
    column: i32,
    r: *mut f32,
    g: *mut f32,
    b: *mut f32,
    a: *mut f32,
    data: *mut c_void,
) -> i32 {
    let rows = unsafe { &*data.cast::<TableRows>() }.borrow();
    let Some(row) = rows.get(row as usize) else {
        return 0;
    };
    let color = match (row.disabled, row.deactivated, row.active, column) {
        (true, _, _, _) => (0.56, 0.60, 0.57, 1.0),
        (false, true, _, 0 | 5) => (0.97, 0.52, 0.48, 1.0),
        (false, false, true, 0) => (0.42, 0.84, 0.57, 1.0),
        _ => return 0,
    };
    unsafe {
        (*r, *g, *b, *a) = color;
    }
    1
}

fn run_ping(accounts: &[Account], cancel: &Cancellation, tx: &mpsc::Sender<Event>) {
    let (active, mut active_check) = if cancel.is_cancelled() {
        (None, None)
    } else {
        let keys = accounts
            .iter()
            .filter(|a| a.eligible())
            .map(Account::key)
            .collect::<Vec<_>>();
        session::active_limits(&keys, true).unwrap_or_default()
    };
    check_accounts(
        accounts,
        cancel,
        |account, key| {
            if active.as_deref() == Some(key) && account.deactivated_at().is_none() {
                active_check.take().ok_or_else(|| {
                    io::Error::other(tr(
                        "Codex did not return the active account's limits.",
                        "Codex не вернул лимиты активного аккаунта.",
                    ))
                })
            } else {
                session::inactive_limits(account, cancel)
            }
        },
        |event| post(tx, event),
    );
}

fn check_accounts(
    accounts: &[Account],
    cancel: &Cancellation,
    mut check: impl FnMut(&Account, &str) -> io::Result<AccountCheck>,
    mut report: impl FnMut(Event),
) {
    let mut succeeded = 0;
    let mut failed = 0;
    let mut first_error = None;
    let total = accounts.len();
    for (index, account) in accounts.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        report(Event::Progress(local_format!(
            "Checking {} of {total} · {}",
            "Проверяю {} из {total} · {}",
            index + 1,
            account.name()
        )));
        let key = account.key();
        let result = check(account, &key);
        match result.as_ref().and_then(|check| check.limits.as_ref()) {
            Ok(_) => succeeded += 1,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => break,
            Err(error) => {
                failed += 1;
                first_error.get_or_insert_with(|| error.to_string());
            }
        }
        report(Event::PingResult(key, result));
    }
    crate::diagnostics::record(format_args!(
        "ping total={total} succeeded={succeeded} failed={failed} cancelled={}",
        cancel.is_cancelled()
    ));
    let message = if succeeded + failed < total {
        local_format!(
            "Check cancelled · updated {succeeded} of {total}",
            "Проверка отменена · обновлено {succeeded} из {total}"
        )
    } else if total == 1 {
        first_error.unwrap_or_else(|| tr("Limits updated.", "Лимиты обновлены.").to_owned())
    } else {
        local_format!(
            "Updated {succeeded} of {total} · {failed} failed",
            "Обновлено {succeeded} из {total} · ошибок {failed}"
        )
    };
    report(Event::PingFinished(message));
}

impl App {
    fn init_settings(&self, error: Option<String>) {
        self.set_checked("minimizeToTray", self.prefs.minimize_to_tray);
        self.set_checked("reopenChats", self.prefs.reopen_interrupted_chats);
        self.set_checked("retryQuotaChats", self.prefs.retry_quota_chats);
        self.set_checked("waitForTasks", self.prefs.wait_for_tasks);
        self.set_checked("balanceLimits", self.prefs.balance_limits);
        self.set_checked("mcpEnabled", self.prefs.mcp_enabled);
        self.set_checked("diagnostics", self.prefs.diagnostics);
        self.set_checked("autoSwitch", self.prefs.auto_switch);
        self.refresh_language_choices();
        self.render_update();
        unsafe {
            Rspin_box_set_value(
                self.widget("swapWarning"),
                f64::from(self.prefs.swap_warning_percent.min(100)),
            );
            Rspin_box_set_value(
                self.widget("autoThreshold"),
                f64::from(self.prefs.auto_switch_percent.clamp(1, 100)),
            );
        }
        let startup = native::starts_with_windows();
        self.set_checked(
            "startWithWindows",
            startup.as_ref().copied().unwrap_or(false),
        );
        if let Some(error) = error.or_else(|| startup.err().map(|e| e.to_string())) {
            self.label("settingsStatus", &error);
        }
    }

    fn set_checked(&self, name: &str, checked: bool) {
        unsafe {
            Rcheckbox_set_checked(self.widget(name), checked.into());
        }
    }

    fn checked(&self, name: &str) -> bool {
        unsafe { Rcheckbox_is_checked(self.widget(name)) != 0 }
    }

    fn save_task_setting(&mut self, name: &str, previous: bool, set: fn(&mut Preferences, bool)) {
        let enabled = self.checked(name);
        if enabled == previous {
            return;
        }
        let mut prefs = self.prefs;
        set(&mut prefs, enabled);
        match store::save_preferences(&self.dir, prefs) {
            Ok(()) => {
                self.prefs = prefs;
                self.retry_switch_at = Instant::now();
                self.label("settingsStatus", "");
            }
            Err(error) => {
                self.set_checked(name, previous);
                self.label("settingsStatus", &error.to_string());
            }
        }
    }

    fn create_tray(&mut self) -> io::Result<()> {
        unsafe {
            self.tray = Rtray_create();
            if self.tray == 0 {
                return Err(io::Error::other(tr(
                    "Could not add the tray icon.",
                    "Не удалось добавить значок в трей.",
                )));
            }
            let menu = Rwidget_create(R_WIDGET_MENU);
            for (item, action) in self.tray_items.iter_mut().zip([
                "show-window",
                "auto-switch",
                "force-switch",
                "release-mcp-lease",
                "exit-app",
            ]) {
                *item = Rmenu_add_item(menu, c" ".as_ptr());
                Rwidget_set_action(*item, c(action).as_ptr());
            }
            self.refresh_tray_menu();
            Rtray_set_menu(self.tray, menu);
            Rtray_set_tooltip(self.tray, c("GPTSwap").as_ptr());
            Rtray_set_clicked_callback(
                self.tray,
                Some(tray_click),
                std::ptr::from_mut(self.callback_tx.as_mut()).cast(),
            );
            Rtray_set_icon(self.tray, ICON_RGBA.as_ptr(), ICON_SIDE, ICON_SIDE);
        }
        Ok(())
    }

    fn refresh_tray_menu(&self) {
        if self.tray == 0 {
            return;
        }
        for (item, label) in self.tray_items.into_iter().zip([
            tr("Open GPTSwap", "Открыть GPTSwap"),
            tr("Switch to best account", "Переключить на лучший аккаунт"),
            tr("Switch now", "Переключить сейчас"),
            tr("Release MCP reservation", "Снять бронь MCP"),
            tr("Exit", "Выход"),
        ]) {
            unsafe { Rmenu_item_set_text(item, c(label).as_ptr()) };
        }
    }

    fn update_tray_tooltip(&mut self) {
        if self.tray == 0 {
            return;
        }
        let now = model::now();
        let available = self
            .accounts
            .iter()
            .filter(|account| {
                account
                    .current_usage()
                    .and_then(|usage| usage.available(now))
                    .is_some()
            })
            .count();
        let reset = self
            .accounts
            .iter()
            .filter_map(Account::current_usage)
            .flat_map(Usage::reset_times)
            .filter(|&at| at > now)
            .min();
        let mut tooltip = local_format!(
            "GPTSwap · {available} of {} available",
            "GPTSwap · доступно {available} из {}",
            self.accounts.len()
        );
        if let Some((account, _)) = self.best_for_swap(now) {
            let name: String = account.name().chars().take(24).collect();
            tooltip.push_str(&local_format!("\nNext: {name}", "\nСледующий: {name}"));
        }
        if let Some(at) = reset {
            let delta = if at - now < 60 {
                tr("< 1 min", "< 1 мин").into()
            } else {
                model::countdown(at - now)
            };
            tooltip.push_str(&local_format!(
                "\nResets in {delta}",
                "\nСброс через {delta}"
            ));
        }
        if tooltip != self.tray_tooltip {
            unsafe { Rtray_set_tooltip(self.tray, c(&tooltip).as_ptr()) };
            self.tray_tooltip = tooltip;
        }
    }

    fn best_for_swap(&self, now: u64) -> Option<(&Account, u8)> {
        model::best_for_swap(
            &self.accounts,
            self.active.as_deref(),
            now,
            self.prefs.balance_limits,
        )
    }

    fn hide_to_tray(&mut self) {
        self.tray_hidden = true;
        unsafe {
            Rwindow_hide(self.root);
        }
    }

    fn show_window(&mut self) {
        self.tray_hidden = false;
        unsafe { Rwindow_focus(self.root) };
    }

    fn show_account(&mut self, key: &str) {
        self.show_window();
        self.pane(Pane::Accounts);
        self.render();
        if let Some(row) = self.order.iter().position(|email| email == key) {
            self.selection = Some(key.to_owned());
            unsafe {
                Rtable_set_selected(self.table, row as i32);
                Rtable_scroll_to_row(self.table, row as i32);
            }
        }
    }

    fn notify(&self, key: Option<&str>, title: &str, body: &str) {
        let tag = key.map_or_else(
            || c("gptswap.notice"),
            |key| c(&format!("{ACCOUNT_NOTICE_TAG}{key}")),
        );
        let title = c(title);
        let body = c(body);
        unsafe {
            Rnotification_show_desc(&RNotificationDesc {
                size: std::mem::size_of::<RNotificationDesc>() as u32,
                tag: tag.as_ptr(),
                title: title.as_ptr(),
                body: body.as_ptr(),
                urgency: R_NOTIFICATION_NORMAL,
                icon: null(),
                actions: null(),
                action_count: 0,
                window: self.root,
            });
        }
    }

    fn cells_pointer(&self) -> *mut c_void {
        std::ptr::from_ref(self.cells.as_ref()).cast_mut().cast()
    }

    fn widget(&self, name: &str) -> Rid {
        widget_find(self.root, name)
    }
    fn label(&self, name: &str, value: &str) {
        unsafe {
            Rlabel_set_text(self.widget(name), c(value).as_ptr());
        }
    }
    fn status(&self, value: &str) {
        self.label("status", value);
    }
    fn field(&self, name: &str) -> String {
        text(unsafe { Rtext_input_get_text(self.widget(name)) })
    }
    fn set_field(&self, name: &str, value: &str) {
        unsafe {
            Rtext_input_set_text(self.widget(name), c(value).as_ptr());
        }
    }
    fn enabled(&self, name: &str, enabled: bool) {
        unsafe {
            Rwidget_set_enabled(self.widget(name), enabled.into());
        }
    }

    fn pane(&mut self, pane: Pane) {
        if self.pane == Pane::Editor && pane != Pane::Editor {
            for field in [
                "email",
                "password",
                "secret",
                "expectedPlanEnd",
                "purchaseAmount",
                "purchaseDate",
            ] {
                self.set_field(field, "");
            }
        }
        if self.pane == Pane::Settings && pane != Pane::Settings {
            self.set_field("backupPassword", "");
            self.set_field("backupConfirm", "");
        }
        self.pane = pane;
        if pane == Pane::Stats {
            self.show_stats();
        }
        for (mode, name) in [
            (Pane::Accounts, "accountsPane"),
            (Pane::Stats, "statsPane"),
            (Pane::Editor, "editor"),
            (Pane::Settings, "settingsPane"),
        ] {
            unsafe {
                Rwidget_set_visibility(
                    self.widget(name),
                    if pane == mode { R_VISIBLE } else { R_COLLAPSED },
                );
            }
        }
        for (mode, name) in [
            (Pane::Accounts, "accountsTab"),
            (Pane::Stats, "statsTab"),
            (Pane::Settings, "settingsTab"),
        ] {
            unsafe {
                Rbutton_set_style(
                    self.widget(name),
                    if pane == mode {
                        R_BUTTON_PRIMARY
                    } else {
                        R_BUTTON_DEFAULT
                    },
                );
            }
        }
    }

    fn selected_key(&self) -> Option<String> {
        let row = unsafe { Rtable_get_selected(self.table) };
        self.order
            .get(row as usize)
            .cloned()
            .or_else(|| self.selection.clone())
    }

    fn render(&mut self) {
        if self.pane == Pane::Settings && crate::diagnostics::failed() {
            self.label(
                "settingsStatus",
                tr(
                    "Could not write the diagnostic log.",
                    "Не удалось записать журнал диагностики.",
                ),
            );
        }
        let now = model::now();
        if self.pane == Pane::Stats {
            self.render_stats(now);
            return;
        }
        self.selection = self.selected_key();
        let mut accounts: Vec<_> = self.accounts.iter().collect();
        match self.sort {
            SortColumn::FiveHour | SortColumn::Weekly => accounts.sort_by_key(|a| {
                (
                    a.deactivated_at().is_some(),
                    model::rank(
                        a.current_usage(),
                        now,
                        self.sort == SortColumn::Weekly,
                        self.descending,
                    ),
                )
            }),
            SortColumn::Account if self.descending => {
                accounts.sort_by_cached_key(|a| Reverse(a.name().to_lowercase()))
            }
            SortColumn::Account => accounts.sort_by_cached_key(|a| a.name().to_lowercase()),
            SortColumn::Plan => accounts.sort_by_cached_key(|a| {
                let plan = a.subscription.current().map(|p| p.plan.name());
                let rank = plan.unwrap_or_default();
                (
                    plan.is_none(),
                    (!self.descending).then_some(rank),
                    self.descending.then_some(Reverse(rank)),
                )
            }),
            SortColumn::Resets => accounts.sort_by_key(|a| {
                optional_sort_key(
                    a.current_usage()
                        .and_then(|u| u.saved_resets)
                        .map(u64::from),
                    self.descending,
                )
            }),
            SortColumn::Checked => accounts.sort_by_key(|a| {
                optional_sort_key(
                    a.deactivated_at()
                        .or_else(|| a.current_usage().map(|u| u.checked_at)),
                    self.descending,
                )
            }),
        }
        accounts.sort_by_key(|account| account.is_disabled());
        let order: Vec<_> = accounts.iter().map(|a| a.key()).collect();
        let reordered = order != self.order;
        let mut cache = self.cells.borrow_mut();
        let count_changed = cache.len() != order.len();
        let mut changed = reordered;
        cache.truncate(order.len());
        for (row, account) in accounts.into_iter().enumerate() {
            let key = account.key();
            let usage = account.current_usage();
            let deactivated = account.deactivated_at().is_some();
            let disabled = account.is_disabled();
            let name = if account.name() == account.email {
                account.email.clone()
            } else {
                format!("{} · {}", account.name(), account.email)
            };
            let active = self.active.as_ref() == Some(&key);
            let note = self.retries.get(&key).map_or("", |r| r.note);
            let checked = if disabled {
                tr("Disabled", "Отключён").to_owned()
            } else if deactivated {
                tr("Deactivated", "Деактивирован").to_owned()
            } else if !note.is_empty() {
                note.to_owned()
            } else {
                usage.map_or("—".to_owned(), |u| {
                    let age = now.saturating_sub(u.checked_at);
                    if age < 60 {
                        tr("Just now", "Только что").to_owned()
                    } else {
                        local_format!("{} ago", "{} назад", model::countdown(age))
                    }
                })
            };
            let cells = [
                if active { format!("●  {name}") } else { name },
                account
                    .subscription
                    .current()
                    .map_or("—", |p| p.plan.name())
                    .to_owned(),
                model::describe(usage.and_then(|u| u.five_hour), now),
                model::describe(usage.and_then(|u| u.weekly), now),
                usage
                    .and_then(|u| u.saved_resets)
                    .map_or("—".to_owned(), |n| n.to_string()),
                checked,
            ];
            if !cache.get(row).is_some_and(|old| {
                old.active == active
                    && old.deactivated == deactivated
                    && old.disabled == disabled
                    && old
                        .values
                        .iter()
                        .zip(&cells)
                        .all(|(old, value)| old.as_bytes() == value.as_bytes())
            }) {
                let row_data = CellRow {
                    active,
                    deactivated,
                    disabled,
                    values: cells.map(|s| c(&s)),
                };
                if let Some(old) = cache.get_mut(row) {
                    *old = row_data;
                } else {
                    cache.push(row_data);
                }
                changed = true;
            }
        }
        drop(cache);
        if reordered {
            let selected = self
                .selection
                .as_ref()
                .and_then(|key| order.iter().position(|email| email == key))
                .or_else(|| (!order.is_empty()).then_some(0));
            self.selection = selected.map(|row| order[row].clone());
            self.order = order;
            unsafe {
                if count_changed {
                    Rtable_set_virtual_rows(
                        self.table,
                        self.order.len() as i32,
                        Some(cell_text),
                        self.cells_pointer(),
                    );
                }
                Rtable_set_selected(self.table, selected.map_or(-1, |row| row as i32));
            }
        }
        if changed {
            unsafe {
                Rwidget_invalidate(self.table);
            }
        }
        let busy = self.interactive() || self.update.installing();
        let reserved = self.mcp_reserved();
        let selected = self
            .selection
            .as_ref()
            .and_then(|key| self.accounts.iter().find(|a| a.key() == *key));
        let can_switch = selected.is_some_and(Account::eligible);
        let can_check = selected.is_some_and(|a| !a.is_disabled());
        let disabled = selected.is_some_and(Account::is_disabled);
        let busy_lease = selected.is_some_and(|a| {
            self.lease
                .as_ref()
                .is_some_and(|lease| lease.key == a.key() && lease.blocks_switch())
        });
        unsafe {
            Rbutton_set_text(
                self.widget("toggleAccount"),
                c(if disabled {
                    tr("Enable", "Включить")
                } else {
                    tr("Disable", "Отключить")
                })
                .as_ptr(),
            );
        }
        self.enabled("toggleAccount", !busy && !busy_lease && selected.is_some());
        self.enabled("switch", !busy && !reserved && can_switch);
        self.enabled("ping", !busy && can_check);
        self.enabled(
            "pingAll",
            !busy && self.accounts.iter().any(Account::eligible),
        );
        self.enabled("verifyPhone", !busy && can_check);
        self.enabled("copyLogin", selected.is_some());
        self.enabled("edit", !busy && !reserved && !self.order.is_empty());
        let cancellable = self.queued.is_some()
            || self
                .job
                .as_ref()
                .is_some_and(|job| job.kind != Job::Background && job.cancel.can_cancel());
        self.enabled("cancel", cancellable);
        unsafe {
            Rbutton_set_style(
                self.widget("cancel"),
                if cancellable {
                    R_BUTTON_PRIMARY
                } else {
                    R_BUTTON_DEFAULT
                },
            );
        }
        self.enabled("add", !busy && !reserved);
        self.enabled("import", !busy && !reserved);
        self.enabled("restore", !busy && !reserved);
    }

    fn interactive(&self) -> bool {
        self.queued.is_some()
            || self
                .job
                .as_ref()
                .is_some_and(|job| job.kind != Job::Background)
    }

    fn enqueue(&mut self, request: Request, message: &str) {
        if let Some(job) = &self.job {
            job.cancel.request();
        }
        self.queued = Some(request);
        self.retry_switch_at = Instant::now();
        self.status(message);
    }

    fn start(
        &mut self,
        kind: Job,
        work: impl FnOnce(Arc<Cancellation>, mpsc::Sender<Event>) + Send + 'static,
    ) {
        let cancel = Arc::new(Cancellation::default());
        let thread_cancel = cancel.clone();
        let tx = self.tx.clone();
        let handle = thread::spawn(move || {
            crate::diagnostics::record(format_args!("job {kind:?} start"));
            work(thread_cancel, tx);
            crate::diagnostics::record(format_args!("job {kind:?} end"));
        });
        self.job = Some(Running {
            cancel,
            handle,
            kind,
        });
    }

    fn finish(&mut self) {
        self.dismiss_email_prompt();
        if let Some(job) = self.job.take() {
            let _ = job.handle.join();
        }
    }

    fn inactive_deadline(
        &self,
        key: &str,
        usage: &Usage,
        wall: u64,
        now: Instant,
    ) -> Option<Instant> {
        if self.active.as_deref() == Some(key) {
            return None;
        }
        let reset = usage
            .reset_times()
            .filter(|&at| at > wall)
            .min()
            .and_then(|at| now.checked_add(Duration::from_secs(at - wall)));
        let expired = usage.expired(wall);
        let retry = (expired != [None; 2]).then(|| {
            self.retries
                .get(key)
                .filter(|r| r.expired == expired)
                .map_or(now, |r| r.next)
        });
        reset.into_iter().chain(retry).min()
    }

    fn plan_deadline(
        &self,
        account: &Account,
        key: &str,
        wall: u64,
        now: Instant,
    ) -> Option<Instant> {
        if !self.active_checked {
            return None;
        }
        let due = account.subscription.next_check();
        let due = now.checked_add(Duration::from_secs(due.saturating_sub(wall)))?;
        Some(
            due.max(self.next_plan_job)
                .max(self.plan_retries.get(key).copied().unwrap_or(now)),
        )
    }

    fn poll_deadline(&self, wall: u64, now: Instant) -> Option<Instant> {
        if self.update.installing() {
            return None;
        }
        let lease = self.lease_deadline();
        if self.job.is_some() {
            return lease;
        }
        let queued_at = self.queued.as_ref().map(|_| self.retry_switch_at);
        if self.accounts.iter().all(Account::is_disabled) {
            return queued_at.into_iter().chain(lease).min();
        }
        let mut deadline = queued_at.map_or(self.next_active, |at| at.min(self.next_active));
        for account in self.accounts.iter().filter(|a| a.eligible()) {
            let key = account.key();
            let next = if self.active.as_ref() == Some(&key) {
                account
                    .current_usage()
                    .into_iter()
                    .flat_map(Usage::reset_times)
                    .filter(|&at| at > self.clock)
                    .min()
                    .and_then(|at| now.checked_add(Duration::from_secs(at.saturating_sub(wall))))
            } else {
                account
                    .current_usage()
                    .and_then(|usage| self.inactive_deadline(&key, usage, wall, now))
                    .into_iter()
                    .chain(self.plan_deadline(account, &key, wall, now))
                    .min()
            };
            if let Some(next) = next {
                deadline = deadline.min(next);
            }
        }
        Some(lease.map_or(deadline, |at| at.min(deadline)))
    }

    fn table_deadline(&self, wall: u64, now: Instant) -> Option<Instant> {
        self.accounts
            .iter()
            .filter_map(Account::current_usage)
            .map(|usage| usage.display_update_after(wall))
            .min()
            .map(|seconds| now + Duration::from_secs(seconds))
    }

    fn refresh_active(&mut self) {
        let registered: Vec<_> = self
            .accounts
            .iter()
            .filter(|a| a.eligible())
            .map(Account::key)
            .collect();
        self.start(Job::Background, move |_, tx| {
            post(
                &tx,
                Event::Active(session::active_limits(&registered, false)),
            )
        });
    }

    fn start_switch(&mut self, account: Account, source: SwitchSource) {
        crate::diagnostics::record(format_args!("switch source={source:?}"));
        let automatic = source == SwitchSource::Automatic;
        self.auto_switch.running = automatic;
        let key = account.key();
        let reopen_interrupted_chats = self.prefs.reopen_interrupted_chats;
        let retry_quota_chats = self.prefs.retry_quota_chats;
        self.status(&local_format!(
            "Signing in to {}…",
            "Вход в {}…",
            account.name()
        ));
        self.start(Job::Switch, move |cancel, tx| {
            let ask = || ask_email_access(&tx, &cancel, &account.email);
            let progress = |message: &str| post(&tx, Event::Progress(message.to_owned()));
            let result = session::switch(
                &account,
                &cancel,
                reopen_interrupted_chats,
                retry_quota_chats,
                session::Interaction {
                    report: (!automatic).then_some(&progress),
                    ask_email: (source == SwitchSource::Manual).then_some(&ask),
                },
                &progress,
                &|usage| post(&tx, Event::Snapshot(key.clone(), usage)),
            );
            post(&tx, Event::Switched(key, automatic, result));
        });
    }

    fn start_auto_switch(&mut self, now: u64) {
        let Some((account, remaining)) = self.best_for_swap(now) else {
            let message = tr(
                "No other accounts have verified quota available.",
                "Нет другого аккаунта с доступными подтверждёнными лимитами.",
            );
            self.status(message);
            self.notify(None, tr("Tray switch", "Автосвап"), message);
            return;
        };
        let account = account.clone();
        if remaining < self.prefs.swap_warning_percent {
            let next_reset = self
                .accounts
                .iter()
                .filter_map(Account::current_usage)
                .flat_map(Usage::reset_times)
                .filter(|&at| at > now)
                .min();
            let next_reset = next_reset.map_or_else(
                || {
                    tr(
                        "Next reset time is unknown.",
                        "Время ближайшего сброса неизвестно.",
                    )
                    .to_owned()
                },
                |at| {
                    local_format!(
                        "Next reset in {}.",
                        "Ближайший сброс через {}.",
                        model::countdown(at - now)
                    )
                },
            );
            self.notify(
                Some(&account.key()),
                tr("Tray switch · low quota", "Автосвап · мало лимита"),
                &local_format!(
                    "{} · {remaining}% of the 5-hour limit left. {next_reset}",
                    "{} · осталось {remaining}% за 5 часов. {next_reset}",
                    account.name()
                ),
            );
        }
        self.start_switch(account, SwitchSource::Tray);
    }

    fn prepare_queued_switch(&mut self, now: Instant) -> bool {
        if self.retry_switch_at > now {
            return false;
        }
        if self.prefs.wait_for_tasks && self.queued.as_ref().is_some_and(Request::waits_for_tasks) {
            let message = match task_resume::active() {
                Ok(tasks) if tasks.is_empty() => return true,
                Ok(tasks) => local_format!(
                    "Waiting for {} Codex tasks",
                    "Жду завершения задач Codex · выполняется {}",
                    tasks.len()
                ),
                Err(_) => tr(
                    "Task status unavailable. Use “Switch now” in the tray.",
                    "Состояние задач недоступно · в трее есть «Переключить сейчас»",
                )
                .into(),
            };
            self.retry_switch_at = now + Duration::from_secs(5);
            if let Some(lease) = self
                .lease
                .as_mut()
                .filter(|lease| lease.state == LeaseState::Switching)
            {
                lease.state = LeaseState::Waiting;
            }
            self.status(&message);
            return false;
        }
        true
    }

    fn active_low_limit(&self, now: u64) -> Option<u8> {
        let active = self.active.as_deref().filter(|_| self.active_checked)?;
        let usage = self
            .accounts
            .iter()
            .find(|a| a.key() == active)?
            .current_usage()?;
        model::low_limit(usage, now, self.prefs.auto_switch_percent.clamp(1, 100))
    }

    fn can_auto_switch_to(&self, account: &Account, now: u64) -> bool {
        self.prefs.auto_switch
            && !self.mcp_reserved()
            && self.auto_switch.source == self.active
            && Some(account.key().as_str()) != self.active.as_deref()
            && self
                .active_low_limit(now)
                .is_some_and(|low| model::better_quota(account.current_usage(), now, low).is_some())
    }

    fn queue_threshold_switch(&mut self, now: u64) -> bool {
        if !self.prefs.auto_switch || self.mcp_reserved() {
            return false;
        }
        if self.auto_switch.source != self.active {
            self.auto_switch = AutoSwitchEpisode {
                source: self.active.clone(),
                ..AutoSwitchEpisode::default()
            };
        }
        let Some(low) = self.active_low_limit(now) else {
            if self
                .active
                .as_ref()
                .and_then(|key| self.accounts.iter().find(|a| a.key() == *key))
                .and_then(Account::current_usage)
                .and_then(|usage| usage.available(now))
                .is_some_and(|(five, week)| five.min(week) >= self.prefs.auto_switch_percent)
            {
                self.auto_switch.tried.clear();
                self.auto_switch.cancelled = false;
            }
            return false;
        };
        if self.auto_switch.cancelled {
            return false;
        }
        let Some(key) = self
            .accounts
            .iter()
            .filter_map(|account| {
                let key = account.key();
                if Some(key.as_str()) == self.active.as_deref()
                    || self.auto_switch.tried.contains(&key)
                {
                    return None;
                }
                model::better_quota(account.current_usage(), now, low).map(|score| (score, key))
            })
            .max_by_key(|(score, _)| *score)
            .map(|(_, key)| key)
        else {
            return false;
        };
        self.auto_switch.tried.insert(key.clone());
        self.enqueue(
            Request::Switch {
                key,
                force: false,
                source: SwitchSource::Automatic,
            },
            tr("Preparing automatic switch…", "Готовлю автосвап…"),
        );
        true
    }

    fn poll(&mut self) {
        if self.update.installing() {
            return;
        }
        self.expire_lease();
        let now = model::now();
        let timer = Instant::now();
        if self
            .accounts
            .iter()
            .filter(|a| self.active.as_deref() == Some(a.key().as_str()))
            .filter_map(Account::current_usage)
            .any(|usage| usage.expired(now) != usage.expired(self.clock))
        {
            self.next_active = timer;
        }
        self.clock = now;
        if self.job.is_some() {
            return;
        }
        if self.queued.is_some()
            && self.prepare_queued_switch(timer)
            && let Some(request) = self.queued.take()
        {
            match request {
                Request::Switch { key, source, .. } => {
                    if let Some(account) = self.accounts.iter().find(|a| a.key() == key).cloned() {
                        if account.is_disabled() {
                            self.status(tr("Account is disabled.", "Аккаунт отключён."));
                            if let Some(lease) =
                                self.lease.as_mut().filter(|lease| lease.key == key)
                            {
                                lease.state = LeaseState::Failed;
                                lease.error = Some("account_disabled");
                            }
                            return;
                        }
                        if account.deactivated_at().is_some() {
                            self.status(&session::AccountDeactivated.to_string());
                            self.mcp_switch_finished(
                                &key,
                                &Err(io::Error::other(session::AccountDeactivated)),
                            );
                            return;
                        }
                        if source == SwitchSource::Automatic
                            && !self.can_auto_switch_to(&account, now)
                        {
                            self.auto_switch.tried.remove(&key);
                            return;
                        }
                        if let Some(lease) = self.lease.as_mut().filter(|lease| lease.key == key) {
                            lease.state = LeaseState::Switching;
                        }
                        self.start_switch(account, source);
                    } else if let Some(lease) = self.lease.as_mut().filter(|lease| lease.key == key)
                    {
                        lease.state = LeaseState::Failed;
                        lease.error = Some("account_removed");
                    }
                }
                Request::AutoSwitch { force } if !self.active_checked => {
                    self.queued = Some(Request::AutoSwitch { force });
                    self.refresh_active();
                }
                Request::AutoSwitch { .. } => self.start_auto_switch(now),
                Request::Ping(keys) => {
                    let accounts = self
                        .accounts
                        .iter()
                        .filter(|a| !a.is_disabled() && keys.contains(&a.key()))
                        .cloned()
                        .collect::<Vec<_>>();
                    self.start(Job::Ping, move |cancel, tx| {
                        run_ping(&accounts, &cancel, &tx)
                    });
                }
                Request::VerifyPhone(key) => {
                    if let Some(account) = self
                        .accounts
                        .iter()
                        .find(|a| a.key() == key && !a.is_disabled())
                        .cloned()
                    {
                        self.start(Job::VerifyPhone, move |cancel, tx| {
                            let result = session::verify_phone(&account, &cancel, &|message| {
                                post(&tx, Event::Progress(message.to_owned()));
                            });
                            post(&tx, Event::PhoneVerificationFinished(key, result));
                        });
                    }
                }
            }
            return;
        }
        if self.accounts.iter().all(Account::is_disabled) {
            return;
        }
        if timer >= self.next_active {
            self.refresh_active();
            return;
        }
        if self.queued.is_none() && self.queue_threshold_switch(now) {
            return;
        }
        for account in self.accounts.iter().filter(|a| a.eligible()) {
            let key = account.key();
            if self.active.as_deref() == Some(&key) {
                continue;
            }
            let quota_due = account
                .current_usage()
                .and_then(|usage| self.inactive_deadline(&key, usage, now, timer))
                .is_some_and(|at| at <= timer);
            let plan_due = self
                .plan_deadline(account, &key, now, timer)
                .is_some_and(|at| at <= timer);
            if !quota_due && !plan_due {
                continue;
            }
            let expired = account
                .current_usage()
                .map_or([None; 2], |usage| usage.expired(now));
            self.next_plan_job = timer + Duration::from_secs(60);
            let account = account.clone();
            self.start(Job::Background, move |cancel, tx| {
                post(
                    &tx,
                    Event::Inactive(key, expired, session::inactive_limits(&account, &cancel)),
                )
            });
            break;
        }
    }

    fn record_check(
        &mut self,
        key: &str,
        mut check: AccountCheck,
        background: bool,
    ) -> io::Result<()> {
        if self
            .accounts
            .iter()
            .any(|a| a.key() == key && a.is_disabled())
        {
            return Ok(());
        }
        if check
            .limits
            .as_ref()
            .is_err_and(session::is_account_deactivated)
        {
            self.record_access(key, true);
            return check.limits.map(drop);
        }
        let Some(account) = self.accounts.iter_mut().find(|a| a.key() == key) else {
            return check.limits.map(drop);
        };
        let mut ended = false;
        let checked_at = check
            .limits
            .as_ref()
            .map_or_else(|_| model::now(), |usage| usage.checked_at);
        let mut changed = (check.fresh_login || check.limits.is_ok())
            && account.observe_access(false, checked_at);
        if let Some(id) = check.usage_id
            && !account.codex_usage_ids.contains(&id)
        {
            account.codex_usage_ids.push(id);
            changed = true;
        }
        if changed {
            self.retries.remove(key);
            self.plan_retries.remove(key);
        }
        if let Some(observation) = check.subscription {
            self.plan_retries.remove(key);
            let old = account.subscription.current();
            if old.is_none_or(|period| period.last < observation.at) {
                ended = account.subscription.observe(observation);
                changed = true;
                if old.is_some_and(|period| period.plan != observation.plan) {
                    account.usage = None;
                }
            }
        }
        if let Some(billing) = check.billing.filter(|_| {
            account
                .subscription
                .current()
                .is_none_or(|period| period.plan.paid())
        }) && account.subscription.billing != Some(billing)
        {
            account.subscription.billing = Some(billing);
            changed = true;
        }
        let mut recovered = false;
        if let Ok(usage) = &mut check.limits {
            self.stats.observe(&self.dir, key, usage);
            if let Some(old) = account.current_usage() {
                usage.five_hour = usage.five_hour.or(old.five_hour);
                usage.weekly = usage.weekly.or(old.weekly);
            }
            if account
                .usage
                .as_ref()
                .is_none_or(|old| old != usage && old.checked_at <= usage.checked_at)
            {
                recovered =
                    background && usage.recovered_from(account.usage.as_ref(), model::now());
                account.usage = Some(usage.clone());
                self.retries.remove(key);
                changed = true;
            }
        }
        if changed {
            let name = (ended || recovered).then(|| account.name().to_owned());
            self.save_observations();
            if let Some(name) = name {
                if ended {
                    self.notify(
                        Some(key),
                        tr("Subscription ended", "Подписка завершилась"),
                        &local_format!(
                            "{name} · OpenAI reports Free.",
                            "{name} · OpenAI сообщает тариф Free."
                        ),
                    );
                } else {
                    self.notify(
                        Some(key),
                        tr(
                            "5-hour quota is available again",
                            "Лимит на 5 часов снова доступен",
                        ),
                        &local_format!(
                            "{name} · Codex quota is available again.",
                            "{name} · снова можно работать в Codex."
                        ),
                    );
                }
            }
        }
        check.limits.map(drop)
    }

    fn save_observations(&mut self) {
        self.stats.invalidate();
        if let Err(error) = store::save(&self.dir, &self.accounts, false) {
            self.status(&local_format!(
                "Could not save account data. {error}",
                "Не удалось сохранить данные аккаунта. {error}"
            ));
        }
    }

    fn record_access(&mut self, key: &str, deactivated: bool) {
        if let Some(account) = self.accounts.iter_mut().find(|a| a.key() == key)
            && account.observe_access(deactivated, model::now())
        {
            self.retries.remove(key);
            self.plan_retries.remove(key);
            self.save_observations();
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::EmailAccess(email, reply) => self.prompt_email_access(&email, reply),
            Event::EmailAnswer(sender, accepted) => self.answer_email_prompt(sender, accepted),
            Event::Action(action) => self.action(action),
            Event::PurchaseRate(pair, rate) => self.purchase_rate_received(pair, rate),
            Event::TokenScan => self.token_scan_received(),
            Event::Progress(message) => {
                if self.job.as_ref().is_some_and(|job| job.kind == Job::Switch)
                    && let Some(lease) = self.lease.as_mut()
                    && matches!(
                        lease.state,
                        LeaseState::Switching | LeaseState::Verification
                    )
                {
                    if session::PHONE_REQUIRED.contains(&message.as_str()) {
                        lease.state = LeaseState::Verification;
                    } else if session::CHECKING_LIMITS.contains(&message.as_str()) {
                        lease.state = LeaseState::Switching;
                    }
                }
                self.status(&message);
            }
            Event::Snapshot(key, check) => {
                let _ = self.record_check(&key, check, false);
            }
            Event::PingResult(key, result) => {
                if let Err(error) = &result {
                    crate::diagnostics::error("ping", error);
                }
                match result.and_then(|check| self.record_check(&key, check, false)) {
                    Ok(()) => {}
                    Err(error) if session::is_account_deactivated(&error) => {
                        self.record_access(&key, true)
                    }
                    Err(error) => {
                        let expired = self
                            .accounts
                            .iter()
                            .find(|a| a.key() == key)
                            .and_then(|a| a.usage.as_ref())
                            .map_or([None; 2], |u| u.expired(model::now()));
                        let (seconds, note) = if error.kind() == io::ErrorKind::PermissionDenied {
                            (1800, tr("Sign-in blocked", "Вход ограничен"))
                        } else {
                            (300, tr("Check failed", "Ошибка проверки"))
                        };
                        self.retries.insert(
                            key,
                            Recheck {
                                expired,
                                next: Instant::now() + Duration::from_secs(seconds),
                                note,
                            },
                        );
                    }
                }
            }
            Event::PingFinished(message) => {
                self.finish();
                self.request_token_scan();
                self.refresh_finished_at = Some(model::now());
                self.next_active = Instant::now() + Duration::from_secs(60);
                self.status(&message);
            }
            Event::PhoneVerificationFinished(key, result) => {
                if let Err(error) = &result {
                    crate::diagnostics::error("verify_phone", error);
                }
                self.finish();
                match result {
                    Ok(()) => {
                        self.record_access(&key, false);
                        self.status(tr(
                            "Verification sign-in complete.",
                            "Вход для проверки телефона завершён.",
                        ));
                    }
                    Err(error) => {
                        if session::is_account_deactivated(&error) {
                            self.record_access(&key, true);
                        }
                        self.status(&error.to_string());
                    }
                }
            }
            Event::Active(result) => {
                self.finish();
                self.active_checked = true;
                match result {
                    Ok((email, check)) => {
                        let mut retry = false;
                        if let (Some(key), Some(check)) = (&email, check) {
                            retry = self.record_check(key, check, true).is_err();
                        }
                        self.next_active =
                            Instant::now() + Duration::from_secs(if retry { 15 } else { 60 });
                        if self.active != email {
                            self.stats.invalidate();
                        }
                        self.active = email;
                        self.mcp_verify_account();
                    }
                    Err(error) => {
                        crate::diagnostics::error("active check", &error);
                        self.next_active = Instant::now() + Duration::from_secs(15);
                    }
                }
            }
            Event::Inactive(key, expired, result) => {
                if let Err(error) = &result {
                    crate::diagnostics::error("inactive check", error);
                }
                self.finish();
                if self
                    .accounts
                    .iter()
                    .any(|a| a.key() == key && a.is_disabled())
                {
                    return;
                }
                if result.as_ref().is_err_and(session::is_account_deactivated) {
                    self.record_access(&key, true);
                    return;
                }
                let has_plan = result
                    .as_ref()
                    .is_ok_and(|check| check.subscription.is_some());
                if !has_plan {
                    let delay = if result
                        .as_ref()
                        .is_err_and(|e| e.kind() == io::ErrorKind::Interrupted)
                    {
                        60
                    } else {
                        6 * 3600
                    };
                    self.plan_retries
                        .insert(key.clone(), Instant::now() + Duration::from_secs(delay));
                }
                let (seconds, note) =
                    match result.and_then(|check| self.record_check(&key, check, true)) {
                        Ok(()) => (300, ""),
                        Err(e) if session::is_account_deactivated(&e) => return,
                        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                            (1800, tr("Sign-in blocked", "Вход ограничен"))
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => (15, ""),
                        Err(_) => (300, tr("Retry later", "Повтор позже")),
                    };
                crate::diagnostics::record(format_args!(
                    "inactive check next_retry_seconds={seconds} quota_expired={} plan_available={has_plan}",
                    expired.iter().any(Option::is_some)
                ));
                self.retries.insert(
                    key,
                    Recheck {
                        expired,
                        next: Instant::now() + Duration::from_secs(seconds),
                        note,
                    },
                );
            }
            Event::Switched(key, automatic, result) => {
                if let Err(error) = &result {
                    crate::diagnostics::error("switch", error);
                }
                self.auto_switch.running = false;
                self.finish();
                self.next_active = Instant::now();
                let managed = self.lease.as_ref().is_some_and(|lease| lease.key == key);
                if result.is_ok() {
                    self.active = Some(key.clone());
                } else if result.as_ref().is_err_and(session::is_account_deactivated) {
                    self.record_access(&key, true);
                }
                self.mcp_switch_finished(&key, &result);
                match result {
                    Ok(outcome) => {
                        self.retries.remove(&key);
                        if automatic
                            && let Some(account) = self.accounts.iter().find(|a| a.key() == key)
                        {
                            self.notify(
                                Some(&key),
                                tr(
                                    "Account switched automatically",
                                    "Аккаунт переключён автоматически",
                                ),
                                account.name(),
                            );
                        }
                        if let Some(continuation) = outcome.reopened {
                            let (message, needs_attention) = match continuation {
                                session::ChatContinuation::Checked {
                                    opened,
                                    queued,
                                    started,
                                    total,
                                } => (
                                    local_format!(
                                        "Opened {opened}/{total} · {} in queue · {started} started",
                                        "Открыто {opened}/{total} · «Продолжи» в очереди {} · запущено {started}",
                                        queued - started
                                    ),
                                    started < total,
                                ),
                                session::ChatContinuation::Unavailable => (
                                    tr(
                                        "Account switched. Could not check the running tasks.",
                                        "Свап выполнен · не удалось проверить активные задачи",
                                    )
                                    .into(),
                                    true,
                                ),
                            };
                            self.status(&message);
                            if needs_attention {
                                self.notify(
                                    Some(&key),
                                    tr("Interrupted chats", "Прерванные чаты"),
                                    &message,
                                );
                            }
                        } else {
                            self.status(if outcome.checked {
                                tr(
                                    "ChatGPT Desktop open · limits updated",
                                    "ChatGPT Desktop открыт · лимиты обновлены",
                                )
                            } else {
                                tr(
                                    "ChatGPT Desktop open · checking limits in the background",
                                    "ChatGPT Desktop открыт · перепроверю лимиты в фоне",
                                )
                            });
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        self.status(tr("Sign-in cancelled.", "Вход отменён."))
                    }
                    Err(error) => {
                        let message = error.to_string();
                        self.status(&message);
                        if automatic {
                            self.notify(
                                Some(&key),
                                tr("Automatic switch failed", "Не удалось выполнить автосвап"),
                                &message,
                            );
                        } else if !managed {
                            unsafe {
                                Rmessage_box(
                                    self.root,
                                    c(tr(
                                        "Could not switch accounts",
                                        "Не удалось завершить переключение",
                                    ))
                                    .as_ptr(),
                                    c(&message).as_ptr(),
                                    R_MESSAGE_OK,
                                );
                            }
                        }
                    }
                }
            }
            Event::Mcp(request, reply, deadline) => {
                if Instant::now() < deadline {
                    let _ = reply.send(self.mcp_request(request));
                }
            }
            Event::UpdateChecked(result) => self.update_checked(result),
            Event::UpdateReady(release, result) => self.update_ready(release, result),
        }
    }

    fn action(&mut self, action: Action) {
        match action {
            Action::Switch
            | Action::AutoSwitch
            | Action::ForceSwitch
            | Action::Ping(_)
            | Action::VerifyPhone
            | Action::ToggleAccount
                if self.update.installing() =>
            {
                self.status(tr("Installing the update…", "Устанавливаю обновление…"));
            }
            Action::ReleaseMcpLease => {
                let result = self.release_lease();
                if result["ok"] != true {
                    self.status(if result["code"] == "switch_committed" {
                        tr(
                            "Restart in progress. Release the reservation after switching.",
                            "Перезапуск уже начался. Снимите бронь после переключения.",
                        )
                    } else {
                        tr("No active MCP reservation.", "Активной брони MCP нет.")
                    });
                }
            }
            Action::Switch | Action::AutoSwitch if self.mcp_reserved() => {
                self.status(tr(
                    "Desktop has an MCP reservation. Release it from the tray.",
                    "Desktop зарезервирован через MCP. Бронь можно снять в трее.",
                ));
            }
            Action::ForceSwitch
                if self.mcp_reserved()
                    && !matches!(self.queued, Some(Request::Switch { force: false, .. })) =>
            {
                self.status(tr(
                    "Desktop has an MCP reservation. Release it from the tray.",
                    "Desktop зарезервирован через MCP. Бронь можно снять в трее.",
                ));
            }
            Action::Save | Action::Restore | Action::Import | Action::Edit | Action::Add
                if self.mcp_reserved() =>
            {
                self.status(tr(
                    "Release the MCP reservation before editing accounts.",
                    "Снимите бронь MCP перед изменением аккаунтов.",
                ));
            }
            Action::Accounts => self.pane(Pane::Accounts),
            Action::Stats => self.pane(Pane::Stats),
            Action::StatsAccount => self.stats_account_changed(),
            Action::StatsMetric => self.stats_metric_changed(),
            Action::StatsView(view) => self.stats_view_changed(view),
            Action::PurchaseChanged => self.render_purchase_editor(false),
            Action::PurchaseRateRetry => self.render_purchase_editor(true),
            Action::ExpenseRates => self.fill_expense_rates(),
            Action::TokenRefresh => self.request_token_scan(),
            Action::StatsRange(range) => self.stats_range_changed(range),
            Action::Settings => {
                self.pane(Pane::Settings);
                if matches!(self.update, UpdateState::Unchecked) {
                    self.update_action();
                }
            }
            Action::Language => self.choose_language(),
            Action::Update => self.update_action(),
            Action::TraySetting => {
                let enabled = self.checked("minimizeToTray");
                if enabled == self.prefs.minimize_to_tray {
                    return;
                }
                let prefs = Preferences {
                    minimize_to_tray: enabled,
                    ..self.prefs
                };
                match store::save_preferences(&self.dir, prefs) {
                    Ok(()) => {
                        self.prefs = prefs;
                        self.label("settingsStatus", "");
                    }
                    Err(error) => {
                        self.set_checked("minimizeToTray", self.prefs.minimize_to_tray);
                        self.label("settingsStatus", &error.to_string());
                    }
                }
            }
            Action::StartupSetting => {
                let enabled = self.checked("startWithWindows");
                match native::set_start_with_windows(enabled) {
                    Ok(()) => self.label("settingsStatus", ""),
                    Err(error) => {
                        self.set_checked(
                            "startWithWindows",
                            native::starts_with_windows().unwrap_or(!enabled),
                        );
                        self.label("settingsStatus", &error.to_string());
                    }
                }
            }
            Action::SwapWarningSetting => {
                let widget = self.widget("swapWarning");
                let current = self.prefs.swap_warning_percent.min(100);
                let percent = unsafe { Rspin_box_get_value(widget) }
                    .round()
                    .clamp(0.0, 100.0) as u8;
                if percent == current {
                    return;
                }
                let prefs = Preferences {
                    swap_warning_percent: percent,
                    ..self.prefs
                };
                match store::save_preferences(&self.dir, prefs) {
                    Ok(()) => {
                        self.prefs = prefs;
                        self.label("settingsStatus", "");
                    }
                    Err(error) => {
                        unsafe { Rspin_box_set_value(widget, f64::from(current)) };
                        self.label("settingsStatus", &error.to_string());
                    }
                }
            }
            Action::AutoSwitchSetting => {
                let old = self.prefs.auto_switch;
                self.save_task_setting("autoSwitch", old, |p, value| p.auto_switch = value);
                if old != self.prefs.auto_switch {
                    self.reset_threshold_switch();
                }
            }
            Action::AutoThresholdSetting => self.save_auto_threshold(),
            Action::ReopenChatsSetting => self.save_task_setting(
                "reopenChats",
                self.prefs.reopen_interrupted_chats,
                |p, enabled| p.reopen_interrupted_chats = enabled,
            ),
            Action::RetryQuotaSetting => self.save_task_setting(
                "retryQuotaChats",
                self.prefs.retry_quota_chats,
                |p, enabled| p.retry_quota_chats = enabled,
            ),
            Action::WaitSetting => {
                self.save_task_setting("waitForTasks", self.prefs.wait_for_tasks, |p, enabled| {
                    p.wait_for_tasks = enabled
                })
            }
            Action::BalanceSetting => {
                self.save_task_setting("balanceLimits", self.prefs.balance_limits, |p, enabled| {
                    p.balance_limits = enabled
                })
            }
            Action::Diagnostics => self.toggle_diagnostics(),
            Action::ExportLog => self.export_diagnostics(),
            Action::ClearLog => self.clear_diagnostics(),
            Action::McpSetting => {
                let was_enabled = self.prefs.mcp_enabled;
                self.save_task_setting("mcpEnabled", was_enabled, |p, enabled| {
                    p.mcp_enabled = enabled
                });
                if was_enabled != self.prefs.mcp_enabled {
                    if !self.prefs.mcp_enabled {
                        self.revoke_lease();
                    }
                    self.label(
                        "settingsStatus",
                        if self.prefs.mcp_enabled {
                            tr("MCP enabled.", "MCP включён.")
                        } else {
                            tr("MCP disabled.", "MCP выключен.")
                        },
                    );
                }
            }
            Action::Close if self.prefs.minimize_to_tray && self.tray != 0 => self.hide_to_tray(),
            Action::ShowWindow => self.show_window(),
            Action::ShowAccount(key) => self.show_account(&key),
            Action::Close | Action::Exit => unsafe {
                Rquit(0);
            },
            Action::Sort(column, descending) => {
                self.sort = column;
                self.descending = descending;
            }
            Action::SelectionChanged => {}
            Action::CopyLogin => self.open_copy_menu(),
            Action::CopyField(field) => self.copy_login_field(field),
            Action::ToggleAccount => self.toggle_selected_account(),
            Action::Add => self.edit(None),
            Action::Edit => {
                if let Some(key) = self.selected_key() {
                    self.edit(Some(key));
                }
            }
            Action::Save => self.save_editor(),
            Action::Import => {
                if let Some(path) = self.file_dialog(false, false, false) {
                    match store::import_csv(&path).and_then(|accounts| self.import(accounts)) {
                        Ok(count) => {
                            self.pane(Pane::Accounts);
                            self.status(&local_format!(
                                "Accounts imported: {count}",
                                "Импортировано аккаунтов: {count}"
                            ));
                        }
                        Err(error) => self.label("settingsStatus", &error.to_string()),
                    }
                }
            }
            Action::Export => self.backup(true),
            Action::Restore => self.backup(false),
            Action::Switch => {
                if self.interactive() {
                    return;
                }
                if let Some(key) = self.selected_key() {
                    if self
                        .accounts
                        .iter()
                        .any(|a| a.key() == key && a.is_disabled())
                    {
                        self.status(tr("Account is disabled.", "Аккаунт отключён."));
                        return;
                    }
                    if self
                        .accounts
                        .iter()
                        .any(|a| a.key() == key && a.deactivated_at().is_some())
                    {
                        self.status(&session::AccountDeactivated.to_string());
                        return;
                    }
                    self.enqueue(
                        Request::Switch {
                            key,
                            force: false,
                            source: SwitchSource::Manual,
                        },
                        tr("Preparing to switch…", "Готовлю переключение…"),
                    );
                }
            }
            Action::AutoSwitch | Action::ForceSwitch => {
                let force = matches!(action, Action::ForceSwitch);
                if force
                    && let Some(request) = self
                        .queued
                        .as_mut()
                        .filter(|request| request.waits_for_tasks())
                {
                    request.force();
                    self.retry_switch_at = Instant::now();
                    if let Some(job) = &self.job {
                        job.cancel.request();
                    }
                    self.status(tr(
                        "Preparing to force-switch…",
                        "Готовлю принудительное переключение…",
                    ));
                } else if self.interactive() {
                    self.notify(
                        None,
                        tr("Tray switch", "Автосвап"),
                        tr(
                            "Wait for the current operation to finish.",
                            "Дождитесь завершения текущей операции.",
                        ),
                    );
                } else if self.accounts.is_empty() {
                    self.start_auto_switch(model::now());
                } else {
                    self.enqueue(
                        Request::AutoSwitch { force },
                        tr(
                            "Choosing an account by quota…",
                            "Выбираю аккаунт по лимитам…",
                        ),
                    );
                }
            }
            Action::Ping(all) => {
                if self.interactive() {
                    return;
                }
                let keys: Vec<_> = if all {
                    self.order
                        .iter()
                        .filter(|key| {
                            self.accounts
                                .iter()
                                .any(|a| a.key() == **key && a.eligible())
                        })
                        .cloned()
                        .collect()
                } else {
                    self.selected_key()
                        .filter(|key| {
                            self.accounts
                                .iter()
                                .any(|a| a.key() == *key && !a.is_disabled())
                        })
                        .into_iter()
                        .collect()
                };
                if !keys.is_empty() {
                    self.enqueue(
                        Request::Ping(keys),
                        tr("Preparing to check limits…", "Готовлю проверку лимитов…"),
                    );
                }
            }
            Action::VerifyPhone => {
                if !self.interactive()
                    && let Some(key) = self.selected_key()
                    && self
                        .accounts
                        .iter()
                        .any(|a| a.key() == key && !a.is_disabled())
                {
                    self.enqueue(
                        Request::VerifyPhone(key),
                        tr(
                            "Signing in for phone verification…",
                            "Вхожу для проверки телефона…",
                        ),
                    );
                }
            }
            Action::Cancel => {
                if self.auto_switch.running
                    || matches!(
                        self.queued,
                        Some(Request::Switch {
                            source: SwitchSource::Automatic,
                            ..
                        })
                    )
                {
                    self.auto_switch.cancelled = true;
                }
                if self.lease.as_ref().is_some_and(|lease| {
                    matches!(
                        lease.state,
                        LeaseState::Waiting | LeaseState::Switching | LeaseState::Verification
                    )
                }) {
                    let _ = self.release_lease();
                    return;
                }
                let queued = self.queued.take();
                if let Some(job) = &self.job
                    && job.kind != Job::Background
                    && job.cancel.request()
                {
                    self.status(if job.kind == Job::Ping {
                        tr("Cancelling the check…", "Отменяю проверку…")
                    } else {
                        tr("Cancelling sign-in…", "Отменяю вход…")
                    });
                } else if queued.is_some() {
                    self.status(tr("Cancelled.", "Отменено."));
                }
            }
        }
    }

    fn edit(&mut self, key: Option<String>) {
        let account = key
            .as_ref()
            .and_then(|key| self.accounts.iter().find(|a| a.key() == *key))
            .cloned()
            .unwrap_or_default();
        self.editing = key;
        self.pane(Pane::Editor);
        self.label(
            "editTitle",
            if self.editing.is_some() {
                tr("Edit account", "Изменить аккаунт")
            } else {
                tr("New account", "Новый аккаунт")
            },
        );
        self.label("editStatus", "");
        self.init_purchase_editor(account.purchase.as_ref());
        self.set_field(
            "expectedPlanEnd",
            &account
                .subscription
                .expected_end
                .map_or_else(String::new, |day| day.to_string()),
        );
        for (field, value) in [
            ("email", account.email),
            ("password", account.password),
            ("secret", account.secret),
        ] {
            self.set_field(field, &value);
        }
    }

    fn toggle_selected_account(&mut self) {
        if self.interactive() || self.update.installing() {
            return;
        }
        let Some(key) = self.selected_key() else {
            return;
        };
        if self
            .lease
            .as_ref()
            .is_some_and(|lease| lease.key == key && lease.blocks_switch())
        {
            self.status(tr(
                "Release this account's MCP reservation first.",
                "Сначала снимите бронь MCP этого аккаунта.",
            ));
            return;
        }
        let mut accounts = self.accounts.clone();
        let Some(account) = accounts.iter_mut().find(|a| a.key() == key) else {
            return;
        };
        let disabled = !account.is_disabled();
        account.disabled = Some(disabled);
        if let Err(error) = store::save(&self.dir, &accounts, true) {
            self.status(&error.to_string());
            return;
        }
        self.accounts = accounts;
        self.retries.remove(&key);
        self.plan_retries.remove(&key);
        self.stats.invalidate();
        if disabled && let Some(job) = &self.job {
            job.cancel.request();
        }
        self.next_active = Instant::now();
        self.status(
            if disabled && self.active.as_deref() == Some(key.as_str()) {
                tr(
                    "Disabled · still signed in to Desktop.",
                    "Отключён · пока активен в Desktop.",
                )
            } else if disabled {
                tr("Account disabled.", "Аккаунт отключён.")
            } else {
                tr("Account enabled.", "Аккаунт включён.")
            },
        );
    }

    fn save_editor(&mut self) {
        let purchase = match self.purchase_from_editor() {
            Ok(purchase) => purchase,
            Err(error) => {
                self.label("editStatus", error);
                return;
            }
        };
        let field = self.field("expectedPlanEnd");
        let expected = match (!field.trim().is_empty())
            .then(|| field.trim().parse::<Date>())
            .transpose()
        {
            Ok(date) => date,
            Err(error) => {
                self.label("editStatus", error);
                return;
            }
        };
        let account = Account {
            email: self.field("email"),
            password: self.field("password"),
            secret: self.field("secret"),
            purchase,
            ..Account::default()
        };
        let result = store::validate(account).and_then(|mut account| {
            let key = account.key();
            if self
                .accounts
                .iter()
                .any(|a| a.key() == key && Some(&key) != self.editing.as_ref())
            {
                return Err(io::Error::other(tr(
                    "This email is already in the list.",
                    "Этот адрес уже есть в списке.",
                )));
            }
            let mut accounts = self.accounts.clone();
            if let Some(old) = accounts
                .iter_mut()
                .find(|a| Some(a.key().as_str()) == self.editing.as_deref())
            {
                if old.key() == key {
                    account.usage = old.usage.take();
                    account.access = old.access;
                    account.disabled = old.disabled;
                    account.codex_usage_ids = std::mem::take(&mut old.codex_usage_ids);
                    account.subscription = std::mem::take(&mut old.subscription);
                }
                account.subscription.expected_end = expected;
                account.label = std::mem::take(&mut old.label);
                account.thread = std::mem::take(&mut old.thread);
                *old = account;
            } else {
                account.subscription.expected_end = expected;
                accounts.push(account);
            }
            store::save(&self.dir, &accounts, true)?;
            self.accounts = accounts;
            self.retries.remove(&key);
            self.plan_retries.remove(&key);
            self.next_active = Instant::now();
            Ok(())
        });
        match result {
            Ok(()) => {
                self.pane(Pane::Accounts);
                self.status(tr("Account saved.", "Аккаунт сохранён."));
            }
            Err(e) => self.label("editStatus", &e.to_string()),
        }
    }

    fn import(&mut self, incoming: Vec<Account>) -> io::Result<usize> {
        let count = incoming.len();
        let changed: Vec<_> = incoming.iter().map(Account::key).collect();
        let mut accounts = self.accounts.clone();
        store::merge(&mut accounts, incoming);
        store::save(&self.dir, &accounts, true)?;
        self.accounts = accounts;
        for key in changed {
            self.retries.remove(&key);
            self.plan_retries.remove(&key);
        }
        self.next_active = Instant::now();
        Ok(count)
    }

    fn file_dialog(&self, save: bool, backup: bool, log: bool) -> Option<PathBuf> {
        let title = c(if log {
            tr("Save diagnostic log", "Сохранить журнал диагностики")
        } else if save {
            tr("Save backup", "Сохранить копию")
        } else if backup {
            tr("Open backup", "Открыть резервную копию")
        } else {
            tr("Import CSV", "Импорт CSV")
        });
        let name = c(if log {
            tr("Text log", "Текстовый журнал")
        } else if backup {
            tr("GPTSwap backups", "Копии GPTSwap")
        } else {
            tr("CSV files", "Таблицы CSV")
        });
        let pattern = c(if log {
            "*.log"
        } else if backup {
            "*.gptsbackup"
        } else {
            "*.csv"
        });
        let filename = c(if log {
            "GPTSwap.log"
        } else {
            "GPTSwap.gptsbackup"
        });
        let extension = c(if log { "log" } else { "gptsbackup" });
        let filter = RFileFilter {
            name: name.as_ptr(),
            patterns: pattern.as_ptr(),
        };
        let dialog = RFileDialogDesc {
            parent: self.root,
            title: title.as_ptr(),
            directory: null(),
            file_name: if save { filename.as_ptr() } else { null() },
            filters: &filter,
            filter_count: 1,
            default_extension: if save { extension.as_ptr() } else { null() },
            flags: 0,
        };
        let path = text(unsafe {
            if save {
                Rfile_dialog_save(&dialog)
            } else {
                Rfile_dialog_open(&dialog)
            }
        });
        (!path.is_empty()).then(|| PathBuf::from(path))
    }

    fn backup(&mut self, export: bool) {
        let password = self.field("backupPassword");
        if password.is_empty()
            || (export
                && (password.chars().count() < 12 || password != self.field("backupConfirm")))
        {
            self.label(
                "settingsStatus",
                if export {
                    tr(
                        "Enter and confirm a password of at least 12 characters.",
                        "Укажите и повторите пароль длиной от 12 символов.",
                    )
                } else {
                    tr("Enter the backup password.", "Введите пароль копии.")
                },
            );
            return;
        }
        let Some(path) = self.file_dialog(export, true, false) else {
            return;
        };
        let result = if export {
            store::export(&path, &self.accounts, &password)
                .map(|()| tr("Backup saved.", "Резервная копия сохранена.").to_owned())
        } else {
            store::restore(&path, &password)
                .and_then(|accounts| self.import(accounts))
                .map(|count| {
                    local_format!(
                        "Accounts restored: {count}",
                        "Восстановлено аккаунтов: {count}"
                    )
                })
        };
        match result {
            Ok(message) => {
                self.set_field("backupPassword", "");
                self.set_field("backupConfirm", "");
                self.label("settingsStatus", &message);
            }
            Err(error) => self.label("settingsStatus", &error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_and_notification_clicks_route_to_the_right_window_action() {
        let (mut tx, rx) = mpsc::channel();
        let data = std::ptr::from_mut(&mut tx).cast();
        let tag = c("account:fixture@example.test");
        unsafe {
            tray_click(0, R_MOUSE_LEFT, data);
            notification_clicked(tag.as_ptr(), R_NOTIFICATION_ACTIVATED, null(), data);
            notification_clicked(tag.as_ptr(), R_NOTIFICATION_DISMISSED, null(), data);
        }
        assert!(matches!(
            rx.try_recv().unwrap(),
            Event::Action(Action::ShowWindow)
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            Event::Action(Action::ShowAccount(key)) if key == "fixture@example.test"
        ));
        assert_eq!(rx.try_recv().err(), Some(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn batch_reports_each_result_and_keeps_checking_after_failure() {
        let accounts = ["blocked@example.test", "available@example.test"].map(|email| Account {
            email: email.into(),
            ..Default::default()
        });
        let mut results = Vec::new();
        let mut message = String::new();
        check_accounts(
            &accounts,
            &Cancellation::default(),
            |_, key| {
                if key.starts_with("blocked") {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Проверка входа",
                    ))
                } else {
                    Ok(AccountCheck {
                        fresh_login: false,
                        subscription: None,
                        billing: None,
                        usage_id: None,
                        limits: Ok(Usage::default()),
                    })
                }
            },
            |event| match event {
                Event::PingResult(key, result) => results.push((key, result.is_ok())),
                Event::PingFinished(summary) => message = summary,
                _ => {}
            },
        );
        assert_eq!(
            results,
            [
                ("blocked@example.test".into(), false),
                ("available@example.test".into(), true)
            ]
        );
        assert_eq!(message, "Updated 1 of 2 · 1 failed");
    }

    #[test]
    fn cancellation_keeps_finished_results_and_skips_other_accounts() {
        let accounts = [Account::default(), Account::default()];
        let cancel = Cancellation::default();
        let mut checked = 0;
        let mut message = String::new();
        check_accounts(
            &accounts,
            &cancel,
            |_, _| {
                Ok(AccountCheck {
                    fresh_login: false,
                    subscription: None,
                    billing: None,
                    usage_id: None,
                    limits: Ok(Usage::default()),
                })
            },
            |event| match event {
                Event::PingResult(_, Ok(_)) => {
                    checked += 1;
                    cancel.request();
                }
                Event::PingFinished(summary) => message = summary,
                _ => {}
            },
        );
        assert_eq!(checked, 1);
        assert_eq!(message, "Check cancelled · updated 1 of 2");
    }
}
