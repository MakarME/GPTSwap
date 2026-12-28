use crate::i18n::local_format;
use crate::i18n::tr;
use crate::{
    billing, crypto, diagnostics as log,
    model::{self, Account, Usage},
    native, store,
    subscription::{Billing, Observation, Plan},
    task_resume,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::HWND, System::Threading::CREATE_NO_WINDOW};

const LOGIN_SCRIPT: &str = include_str!("../login.js");
pub const PHONE_REQUIRED: [&str; 2] = [
    "Enter a phone number and confirm the SMS code.",
    "Введите номер телефона и подтвердите код из SMS.",
];
pub const CHECKING_LIMITS: [&str; 2] = ["Checking limits…", "Обновляю лимиты…"];

#[derive(Debug)]
pub struct AccountDeactivated;

impl std::fmt::Display for AccountDeactivated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr(
            "OpenAI account deleted or deactivated.",
            "OpenAI сообщил, что аккаунт удалён или деактивирован.",
        ))
    }
}

impl std::error::Error for AccountDeactivated {}

pub fn is_account_deactivated(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<AccountDeactivated>())
}

fn deactivation_error(value: &Value) -> bool {
    [
        Some(value),
        value.get("code"),
        value.get("error_code"),
        value.get("message"),
        value.pointer("/data/code"),
        value.pointer("/data/error/code"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .any(|detail| {
        let detail = detail
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        detail
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .any(|code| matches!(code, "account_deactivated" | "account_deleted"))
            || detail.contains("account has been deleted or deactivated")
            || detail.contains("account because it has been deleted or deactivated")
            || detail.contains("нет аккаунта, потому что он был удалён или деактивирован")
            || detail.contains("нет аккаунта, потому что он был удален или деактивирован")
    })
}

#[derive(Default)]
pub struct Cancellation(AtomicU8);

impl Cancellation {
    const READY: u8 = 0;
    const CANCELLED: u8 = 1;
    const COMMITTED: u8 = 2;

    pub fn can_cancel(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::READY
    }

    pub fn request(&self) -> bool {
        self.0
            .compare_exchange(
                Self::READY,
                Self::CANCELLED,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::CANCELLED
    }

    fn check(&self) -> io::Result<()> {
        if self.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                tr("Sign-in cancelled.", "Вход отменён."),
            ));
        }
        Ok(())
    }

    fn commit(&self) -> io::Result<()> {
        self.0
            .compare_exchange(
                Self::READY,
                Self::COMMITTED,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .map(|_| ())
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::Interrupted,
                    tr("Sign-in cancelled.", "Вход отменён."),
                )
            })
    }
}

struct Wire {
    tx: Box<dyn Write>,
    rx: mpsc::Receiver<io::Result<Value>>,
    delimiter: u8,
    next_id: u64,
    login: Option<(String, LoginResult)>,
    peer: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginResult {
    Success,
    Rejected,
    Deactivated,
}

#[derive(Debug)]
struct ConnectionFailure {
    peer: &'static str,
    method: &'static str,
    timed_out: bool,
    os_code: Option<i32>,
    edge_exit_code: Option<u32>,
}

impl std::fmt::Display for ConnectionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            peer,
            method,
            timed_out,
            os_code,
            edge_exit_code,
        } = self;
        let message = if *timed_out {
            local_format!(
                "No response from {peer} during {method}.",
                "{peer} не ответил на шаге {method}."
            )
        } else {
            local_format!(
                "{peer} closed the connection during {method}.",
                "{peer} закрыл соединение на шаге {method}."
            )
        };
        formatter.write_str(&message)?;
        if let Some(code) = edge_exit_code {
            write!(formatter, " · exit 0x{code:08X}")?;
        }
        if let Some(code) = os_code {
            write!(formatter, " · Windows {code}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConnectionFailure {}

pub fn connection_detail(error: &io::Error) -> Option<String> {
    error
        .get_ref()?
        .downcast_ref::<ConnectionFailure>()
        .map(|failure| {
            let status = if failure.timed_out {
                "did not respond"
            } else {
                "disconnected"
            };
            let mut message = format!("{} {} during {}.", failure.peer, status, failure.method);
            if let Some(code) = failure.edge_exit_code {
                message.push_str(&format!(" Browser exit code: 0x{code:08X}."));
            }
            if let Some(code) = failure.os_code {
                message.push_str(&format!(" Windows error: {code}."));
            }
            message
        })
}

fn retry_connection<T>(
    cancel: &Cancellation,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    cancel.check()?;
    match operation() {
        Err(error) if connection_detail(&error).is_some() => {
            log::record(format_args!("connection retry"));
            thread::sleep(Duration::from_millis(250));
            cancel.check()?;
            operation()
        }
        result => result,
    }
}

impl Wire {
    fn new(
        reader: impl Read + Send + 'static,
        writer: impl Write + 'static,
        delimiter: u8,
        peer: &'static str,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut buffer = Vec::new();
            loop {
                match reader.read_until(delimiter, &mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) => {
                        let _ = tx.send(Err(error));
                        break;
                    }
                }
                if buffer.last() == Some(&delimiter) {
                    buffer.pop();
                }
                if let Ok(value) = serde_json::from_slice(&buffer)
                    && tx.send(Ok(value)).is_err()
                {
                    break;
                }
                buffer.clear();
            }
        });
        Self {
            tx: Box::new(writer),
            rx,
            delimiter,
            next_id: 1,
            login: None,
            peer,
        }
    }

    fn send(&mut self, message: &Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(message)?;
        bytes.push(self.delimiter);
        self.tx.write_all(&bytes)?;
        self.tx.flush()
    }

    fn notify_initialized(&mut self) -> io::Result<()> {
        self.send(&json!({"method":"initialized"}))
            .map_err(|error| self.connection_error("initialized", error))
    }

    fn observe(&mut self, message: &Value) {
        if message["method"] == "account/login/completed" {
            let event = &message["params"];
            if let Some(id) = event["loginId"].as_str() {
                let outcome = if event["success"] == true {
                    LoginResult::Success
                } else if deactivation_error(&event["error"]) {
                    LoginResult::Deactivated
                } else {
                    LoginResult::Rejected
                };
                self.login = Some((id.into(), outcome));
            }
        }
    }

    fn call(
        &mut self,
        method: &'static str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> io::Result<Value> {
        let started = Instant::now();
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"id": id, "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        self.send(&message)
            .map_err(|error| self.connection_error(method, error))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.connection_error(method, io::ErrorKind::TimedOut.into()));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(Ok(reply)) => {
                    self.observe(&reply);
                    if reply["id"] == id {
                        if let Some(error) = reply.get("error") {
                            log::rpc_message(self.peer, method, error);
                            log::record(format_args!(
                                "rpc peer={} method={method} error_code={:?} elapsed_ms={}",
                                self.peer,
                                error["code"].as_i64(),
                                started.elapsed().as_millis()
                            ));
                            if matches!(
                                method,
                                "account/login/start" | "account/read" | "account/rateLimits/read"
                            ) && deactivation_error(error)
                            {
                                return Err(io::Error::other(AccountDeactivated));
                            }
                            return Err(io::Error::other(local_format!(
                                "Request {method} failed.",
                                "Ошибка запроса {method}."
                            )));
                        }
                        if method != "Runtime.evaluate" {
                            log::record(format_args!(
                                "rpc peer={} method={method} ok elapsed_ms={}",
                                self.peer,
                                started.elapsed().as_millis()
                            ));
                        }
                        return Ok(reply["result"].clone());
                    }
                }
                Ok(Err(error)) => return Err(self.connection_error(method, error)),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(self.connection_error(method, io::ErrorKind::TimedOut.into()));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(self.connection_error(method, io::ErrorKind::UnexpectedEof.into()));
                }
            }
        }
    }

    fn connection_error(&self, method: &'static str, error: io::Error) -> io::Error {
        log::record(format_args!(
            "rpc peer={} method={method} disconnected kind={:?} os={:?}",
            self.peer,
            error.kind(),
            error.raw_os_error()
        ));
        let kind = error.kind();
        io::Error::new(
            kind,
            ConnectionFailure {
                peer: self.peer,
                method,
                timed_out: kind == io::ErrorKind::TimedOut,
                os_code: error.raw_os_error(),
                edge_exit_code: None,
            },
        )
    }

    fn login_result(&mut self, id: &str) -> Option<LoginResult> {
        while let Ok(Ok(message)) = self.rx.try_recv() {
            self.observe(&message);
        }
        self.login
            .as_ref()
            .filter(|(done, _)| done == id)
            .map(|(_, result)| *result)
    }

    fn cancel_login(&mut self, id: &str) {
        if self.login_result(id).is_none() {
            let _ = self.call(
                "account/login/cancel",
                json!({"loginId":id}),
                None,
                Duration::from_secs(1),
            );
        }
    }
}

struct Server {
    wire: Option<Wire>,
    child: Child,
}
impl Server {
    fn start(ephemeral: bool) -> io::Result<Self> {
        log::record(format_args!("codex start isolated={ephemeral}"));
        let mut command = Command::new(native::codex_path()?);
        if ephemeral {
            command.args(["-c", "cli_auth_credentials_store=\"ephemeral\""]);
        }
        let mut child = command
            .args(["app-server", "--listen", "stdio://"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .inspect_err(|error| log::error("codex spawn", error))?;
        log::record(format_args!("codex started pid={}", child.id()));
        let wire = Wire::new(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            b'\n',
            "Codex CLI",
        );
        let mut server = Self {
            wire: Some(wire),
            child,
        };
        let initialized = server.call(
            "initialize",
            json!({"clientInfo": {"name": "gptswap", "title": "GPTSwap", "version": env!("CARGO_PKG_VERSION")}}),
        )?;
        log::version("codex", &initialized["userAgent"]);
        server.wire.as_mut().unwrap().notify_initialized()?;
        if ephemeral
            && server
                .call("config/read", json!({"includeLayers":false}))?
                .pointer("/config/cli_auth_credentials_store")
                .and_then(Value::as_str)
                != Some("ephemeral")
        {
            return Err(io::Error::other(tr(
                "Codex did not confirm an isolated background session.",
                "Codex не подтвердил изоляцию фонового сеанса.",
            )));
        }
        Ok(server)
    }

    fn call(&mut self, method: &'static str, params: Value) -> io::Result<Value> {
        self.wire
            .as_mut()
            .unwrap()
            .call(method, params, None, Duration::from_secs(15))
    }

    fn identity(&mut self) -> io::Result<Identity> {
        let value = self.call("account/read", json!({"refreshToken": false}))?;
        let account = &value["account"];
        let email = account["type"]
            .as_str()
            .filter(|t| *t == "chatgpt")
            .and_then(|_| account["email"].as_str())
            .map(str::to_lowercase);
        log::record(format_args!(
            "account/read signed_in={} chatgpt={} email_available={}",
            !account.is_null(),
            account["type"] == "chatgpt",
            email.is_some()
        ));
        Ok(Identity {
            plan: email
                .as_ref()
                .and_then(|_| Plan::parse(&account["planType"])),
            email,
        })
    }

    fn check(
        &mut self,
        key: &str,
        login: Option<Identity>,
        refresh_identity: bool,
    ) -> AccountCheck {
        let fresh_login = login.is_some();
        let mut plan = login.and_then(|identity| identity.plan);
        let limits = self
            .call("account/rateLimits/read", Value::Null)
            .and_then(|reply| {
                let quota = model::codex_quota(&reply);
                if quota["limitId"].as_str().is_none_or(|id| id == "codex") {
                    plan = Plan::parse(&quota["planType"]).or(plan);
                }
                Usage::from_rpc(&reply, model::now()).ok_or_else(|| {
                    io::Error::other(tr(
                        "Codex did not return quota details.",
                        "Codex не вернул лимиты.",
                    ))
                })
            });
        let deactivated = limits.as_ref().is_err_and(is_account_deactivated);
        let billing_due = !deactivated && billing::due(key);
        let auth = if !deactivated && (billing_due || fresh_login || refresh_identity) {
            self.call(
                "getAuthStatus",
                json!({"includeToken": true, "refreshToken": false}),
            )
            .ok()
        } else {
            None
        };
        let usage_id = auth.as_ref().and_then(billing::usage_id);
        let billing = auth
            .filter(|_| billing_due && plan != Some(Plan::Free))
            .and_then(|auth| billing::read(&auth, plan));
        log::record(format_args!(
            "account check limits={} plan={} billing={} identity_link={}",
            limits.is_ok(),
            plan.is_some(),
            billing.is_some(),
            usage_id.is_some()
        ));
        AccountCheck {
            fresh_login,
            subscription: plan.map(|plan| Observation {
                plan,
                at: model::now(),
            }),
            limits,
            billing,
            usage_id,
        }
    }
}

struct Identity {
    email: Option<String>,
    plan: Option<Plan>,
}

pub struct AccountCheck {
    pub fresh_login: bool,
    pub subscription: Option<Observation>,
    pub limits: io::Result<Usage>,
    pub billing: Option<Billing>,
    pub usage_id: Option<String>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.wire.take();
        for _ in 0..20 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Browser {
    wire: Wire,
    process: native::EdgeProcess,
    cache: PathBuf,
    session: String,
    verification_window: Option<HWND>,
}
impl Browser {
    fn open(url: &str, can_show_window: bool) -> io::Result<Self> {
        log::record(format_args!("edge start interactive={can_show_window}"));
        let cache = std::env::temp_dir().join(format!(
            "gptswap-edge-{}-{}",
            std::process::id(),
            crypto::lease_id()?,
        ));
        fs::create_dir(&cache).map_err(|error| {
            io::Error::new(
                error.kind(),
                local_format!(
                    "Could not create a temporary Edge folder. {error}",
                    "Не удалось создать временную папку Edge. {error}",
                ),
            )
        })?;
        let started =
            native::edge_path().and_then(|edge| native::EdgeProcess::start(&edge, &cache));
        let (process, read, write) = match started {
            Ok(started) => started,
            Err(error) => {
                log::error("edge process startup", &error);
                let _ = fs::remove_dir(&cache);
                return Err(error);
            }
        };
        let mut browser = Self {
            wire: Wire::new(read, write, 0, "Microsoft Edge"),
            process,
            cache,
            session: String::new(),
            verification_window: None,
        };
        let version =
            browser.browser_call("Browser.getVersion", Value::Null, Duration::from_secs(12))?;
        browser.process.handshake_complete();
        log::version("edge", &version["product"]);
        let target_options = if can_show_window {
            json!({"url":"about:blank","newWindow":true,"windowState":"minimized","focus":false})
        } else {
            json!({"url":"about:blank","hidden":true,"background":true})
        };
        let target = browser.browser_call(
            "Target.createTarget",
            target_options,
            Duration::from_secs(6),
        )?;
        if can_show_window {
            let _ = native::edge_visibility(browser.process.pid, false);
        }
        let target = target["targetId"].as_str().ok_or_else(|| {
            io::Error::other(tr("Edge did not open a tab.", "Edge не открыл вкладку."))
        })?;
        browser.session = browser.browser_call(
            "Target.attachToTarget",
            json!({"targetId":target,"flatten":true}),
            Duration::from_secs(6),
        )?["sessionId"]
            .as_str()
            .ok_or_else(|| {
                io::Error::other(tr(
                    "Could not start an Edge session.",
                    "Не удалось открыть сеанс Edge.",
                ))
            })?
            .to_owned();
        browser.call("Page.navigate", json!({"url":url}))?;
        Ok(browser)
    }

    fn show_verification_window(&mut self) -> io::Result<()> {
        log::record(format_args!("show verification window"));
        self.verification_window = Some(
            native::edge_visibility(self.process.pid, true).ok_or_else(|| {
                io::Error::other(tr(
                    "Could not show the verification window.",
                    "Не удалось показать окно подтверждения.",
                ))
            })?,
        );
        Ok(())
    }

    fn verification_window_closed(&self) -> bool {
        self.verification_window
            .is_some_and(|window| !native::edge_window_open(window, self.process.pid))
    }

    fn browser_call(
        &mut self,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> io::Result<Value> {
        self.wire
            .call(method, params, None, timeout)
            .map_err(|error| self.with_exit_code(error))
    }

    fn with_exit_code(&self, mut error: io::Error) -> io::Error {
        if let Some(failure) = error
            .get_mut()
            .and_then(|cause| cause.downcast_mut::<ConnectionFailure>())
        {
            let wait = if failure.timed_out { 0 } else { 250 };
            failure.edge_exit_code = self.process.exit_code(wait);
            self.process.log_state();
            log::record(format_args!("edge exit_code={:?}", failure.edge_exit_code));
        }
        error
    }

    fn call(&mut self, method: &'static str, params: Value) -> io::Result<Value> {
        self.wire
            .call(method, params, Some(&self.session), Duration::from_secs(6))
            .map_err(|error| self.with_exit_code(error))
    }

    fn inspect(&mut self, operation: &str, value: Option<&str>) -> io::Result<Value> {
        let expression = format!(
            "({LOGIN_SCRIPT})({}, {}, {})",
            json!(operation),
            json!(value),
            log::enabled()
        );
        let result = self.call(
            "Runtime.evaluate",
            json!({"expression": expression, "returnByValue":true, "awaitPromise":true}),
        )?;
        if result.get("exceptionDetails").is_some() {
            log::record(format_args!("page script exception"));
        }
        Ok(result.pointer("/result/value").cloned().unwrap_or_default())
    }
}
impl Drop for Browser {
    fn drop(&mut self) {
        let graceful = !self.verification_window_closed()
            && self.process.exit_code(0).is_none()
            && self
                .wire
                .send(&json!({"id":0,"method":"Browser.close"}))
                .is_ok();
        self.process.close(graceful);
        self.process.log_startup_failure();
        // This path is created exclusively by this Browser instance.
        let _ = fs::remove_dir_all(&self.cache);
    }
}

pub fn check_edge(can_show_window: bool) -> io::Result<()> {
    let mut browser = Browser::open("about:blank", can_show_window)?;
    let reply = browser.call(
        "Runtime.evaluate",
        json!({"expression":"1+1","returnByValue":true}),
    )?;
    if reply.pointer("/result/value").and_then(Value::as_u64) != Some(2) {
        return Err(io::Error::other("Edge did not evaluate a blank page."));
    }
    let state = native::edge_window_visible(browser.process.pid);
    if state != can_show_window.then_some(false) {
        return Err(io::Error::other(format!(
            "Unexpected Edge window state: {state:?} (manual sign-in: {can_show_window})."
        )));
    }
    println!("Edge DevTools connected and the browser window state matched the sign-in mode.");
    Ok(())
}

fn auth_url(url: &str) -> bool {
    let Some((path, query)) = url.split_once('?') else {
        return false;
    };
    if !path.starts_with("https://auth.openai.com/") && !path.starts_with("https://chatgpt.com/") {
        return false;
    }
    let mut callbacks = query
        .split('&')
        .filter_map(|part| part.strip_prefix("redirect_uri="));
    let callback = callbacks.next().and_then(store::percent_decode);
    callbacks.next().is_none()
        && callback.is_some_and(|callback| {
            let Some(addr) = callback
                .strip_prefix("http://localhost:")
                .or_else(|| callback.strip_prefix("http://127.0.0.1:"))
            else {
                return false;
            };
            addr.strip_suffix("/auth/callback")
                .is_some_and(|port| port.parse::<u16>().is_ok_and(|p| p > 0))
        })
}

#[derive(Clone, Copy, Default)]
pub struct Interaction<'a> {
    pub report: Option<&'a dyn Fn(&str)>,
    pub ask_email: Option<&'a dyn Fn() -> bool>,
}

impl Interaction<'_> {
    fn confirm_email(&self) -> io::Result<()> {
        let ask = self.ask_email.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr(
                    "OpenAI requires an email code. Switch manually to enter it.",
                    "OpenAI требует код из письма. Переключитесь вручную, чтобы ввести его.",
                ),
            )
        })?;
        if !ask() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                tr("Sign-in cancelled.", "Вход отменён."),
            ));
        }
        Ok(())
    }
}

fn browser_login(
    server: &mut Server,
    account: &Account,
    id: &str,
    url: &str,
    cancel: &Cancellation,
    interaction: Interaction<'_>,
) -> io::Result<()> {
    cancel.check()?;
    let mut browser = Browser::open(url, interaction.report.is_some())?;
    let mut attempted = Vec::with_capacity(5);
    let mut deadline = Instant::now() + Duration::from_secs(45);
    let mut progress = Instant::now();
    let mut last_page = String::new();
    let mut last_observation = Instant::now();
    while Instant::now() < deadline {
        cancel.check()?;
        if let Some(result) = server.wire.as_mut().unwrap().login_result(id) {
            return match result {
                LoginResult::Success => Ok(()),
                LoginResult::Deactivated => Err(io::Error::other(AccountDeactivated)),
                LoginResult::Rejected => Err(io::Error::other(tr(
                    "OpenAI rejected the sign-in.",
                    "OpenAI отклонил вход.",
                ))),
            };
        }
        let closed = || {
            io::Error::new(
                io::ErrorKind::Interrupted,
                tr(
                    "Verification cancelled: the browser window was closed.",
                    "Подтверждение отменено: окно браузера закрыто.",
                ),
            )
        };
        let state = match if browser.verification_window_closed() {
            Err(closed())
        } else {
            let inspect = if attempted.iter().any(|s| s == "emailCode")
                || (attempted.iter().any(|s| s == "choosePassword")
                    && progress.elapsed() > Duration::from_secs(5))
            {
                "inspectEmailCode"
            } else {
                "inspect"
            };
            browser.inspect(inspect, Some(&account.email))
        } {
            Ok(value) => value,
            Err(error) => {
                thread::sleep(Duration::from_millis(500));
                match server.wire.as_mut().unwrap().login_result(id) {
                    Some(LoginResult::Success) => return Ok(()),
                    Some(LoginResult::Deactivated) => {
                        return Err(io::Error::other(AccountDeactivated));
                    }
                    _ => {}
                }
                return Err(if browser.verification_window_closed() {
                    closed()
                } else {
                    error
                });
            }
        };
        let window_open = browser.verification_window.is_some();
        let stage = state["stage"].as_str().unwrap_or_default();
        if log::enabled() {
            let page = log::page(&state);
            if page != last_page || last_observation.elapsed() >= Duration::from_secs(5) {
                log::record(format_args!(
                    "page {page} window={window_open} elapsed_since_action_ms={}",
                    progress.elapsed().as_millis()
                ));
                last_page = page;
                last_observation = Instant::now();
            }
        }
        if stage == "deactivated" {
            return Err(io::Error::other(AccountDeactivated));
        }
        if stage == "invalidTotp" && attempted.last().is_some_and(|s| s == "totp") {
            log::record(format_args!("stop totp_rejected"));
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr(
                    "OpenAI rejected the 2FA code. Check this account’s 2FA key and sync your PC clock.",
                    "OpenAI отклонил код 2FA. Проверьте ключ 2FA этого аккаунта и синхронизируйте время на ПК.",
                ),
            ));
        }
        if stage == "emailCode" && !attempted.iter().any(|s| s == stage) {
            log::record(format_args!(
                "email verification prompt_allowed={}",
                interaction.ask_email.is_some()
            ));
            interaction.confirm_email()?;
            log::record(format_args!("email verification accepted"));
            cancel.check()?;
            browser.show_verification_window()?;
            attempted.push(stage.to_owned());
            if let Some(report) = interaction.report {
                report(tr(
                    "Enter the email code in the OpenAI window.",
                    "Введите код из письма в окне OpenAI.",
                ));
            }
            deadline = Instant::now() + Duration::from_secs(900);
        } else if stage == "phone" && !window_open {
            log::record(format_args!(
                "phone verification interactive={}",
                interaction.report.is_some()
            ));
            let Some(report) = interaction.report else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    tr(
                        "OpenAI requested phone verification.",
                        "OpenAI запросил номер телефона.",
                    ),
                ));
            };
            browser.show_verification_window()?;
            report(tr(PHONE_REQUIRED[0], PHONE_REQUIRED[1]));
            deadline = Instant::now() + Duration::from_secs(900);
        } else if stage == "challenge" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr(
                    "An OpenAI security check stopped the sign-in.",
                    "OpenAI остановил вход на проверке безопасности.",
                ),
            ));
        } else if matches!(
            stage,
            "email" | "password" | "totp" | "choosePassword" | "chooseAccount"
        ) && !attempted.iter().any(|s| s == stage)
        {
            let otp;
            let value = match stage {
                "email" | "chooseAccount" => Some(account.email.as_str()),
                "password" if account.password.is_empty() => {
                    return Err(io::Error::other(tr(
                        "The account has no password.",
                        "У аккаунта не указан пароль.",
                    )));
                }
                "password" => Some(account.password.as_str()),
                "totp" if model::now() % 30 > 27 => {
                    thread::sleep(Duration::from_millis(400));
                    continue;
                }
                "totp" => {
                    let now = model::now();
                    log::record(format_args!(
                        "generating TOTP seconds_remaining={}",
                        30 - now % 30
                    ));
                    otp = crypto::totp(&account.secret, now)?;
                    Some(otp.as_str())
                }
                _ => None,
            };
            let action = browser.inspect(stage, value)?;
            if log::enabled() {
                log::record(format_args!(
                    "action {stage} submitted={} {}",
                    action["acted"] == true,
                    log::page(&action)
                ));
            }
            if action["acted"] == true {
                attempted.push(stage.to_owned());
                progress = Instant::now();
            } else if action["stage"] == "manual"
                && !window_open
                && progress.elapsed() > Duration::from_secs(5)
            {
                log::record(format_args!("stop form_submit_failed"));
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    tr(
                        "Could not fill in the OpenAI sign-in form.",
                        "Не удалось заполнить форму входа OpenAI.",
                    ),
                ));
            }
        } else if matches!(stage, "manual" | "invalidTotp")
            && !window_open
            && progress.elapsed() > Duration::from_secs(5)
        {
            log::record(format_args!(
                "stop extra_verification timeout_after_action_ms={}",
                progress.elapsed().as_millis()
            ));
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr(
                    "OpenAI requested extra verification.",
                    "OpenAI запросил дополнительную проверку.",
                ),
            ));
        }
        thread::sleep(Duration::from_millis(550));
    }
    log::record(format_args!("stop login_timeout"));
    Err(io::Error::other(tr(
        "Sign-in timed out.",
        "Время ожидания входа истекло.",
    )))
}

fn authenticate(
    server: &mut Server,
    account: &Account,
    cancel: &Cancellation,
    interaction: Interaction<'_>,
) -> io::Result<Identity> {
    cancel.check()?;
    log::account(account);
    let response = server.call(
        "account/login/start",
        json!({"type":"chatgpt","appBrand":"chatgpt"}),
    )?;
    let id = response["loginId"].as_str().ok_or_else(|| {
        io::Error::other(tr(
            "Codex did not create a sign-in session.",
            "Codex не создал сеанс входа.",
        ))
    })?;
    let result = match response["authUrl"].as_str().filter(|url| auth_url(url)) {
        Some(url) => browser_login(server, account, id, url, cancel, interaction),
        None => {
            log::record(format_args!("stop invalid_auth_url"));
            Err(io::Error::other(tr(
                "Codex returned an unexpected sign-in address.",
                "Codex вернул неожиданный адрес входа.",
            )))
        }
    };
    if let Err(error) = result {
        log::error("login", &error);
        log::record(format_args!("cancel pending callback"));
        server.wire.as_mut().unwrap().cancel_login(id);
        return Err(error);
    }
    let identity = server.identity()?;
    log::record(format_args!(
        "callback success identity_match={}",
        identity.email.as_deref() == Some(account.key().as_str())
    ));
    if identity.email.as_deref() != Some(account.key().as_str()) {
        return Err(io::Error::other(tr(
            "OpenAI signed in to a different account.",
            "OpenAI вернул другой аккаунт.",
        )));
    }
    Ok(identity)
}

pub fn active_limits(
    registered: &[String],
    refresh_identity: bool,
) -> io::Result<(Option<String>, Option<AccountCheck>)> {
    let mut server = Server::start(false)?;
    let email = server.identity()?.email;
    let check = email
        .as_ref()
        .filter(|email| registered.contains(email))
        .map(|key| {
            // Account metadata may be cached in Desktop's credentials. Only record
            // a plan from the live response unless we just authenticated this account.
            server.check(key, None, refresh_identity)
        });
    Ok((email, check))
}

pub fn inactive_limits(account: &Account, cancel: &Cancellation) -> io::Result<AccountCheck> {
    require_enabled(account)?;
    let mut server = retry_connection(cancel, || Server::start(true))?;
    let login = authenticate(&mut server, account, cancel, Interaction::default())?;
    cancel.check()?;
    Ok(server.check(&account.key(), Some(login), false))
}

pub fn verify_phone(
    account: &Account,
    cancel: &Cancellation,
    status: &dyn Fn(&str),
) -> io::Result<()> {
    require_enabled(account)?;
    // OpenAI completes the callback in this temporary server's memory only.
    let mut server = retry_connection(cancel, || Server::start(true))?;
    authenticate(
        &mut server,
        account,
        cancel,
        Interaction {
            report: Some(status),
            ask_email: None,
        },
    )?;
    Ok(())
}

pub fn switch(
    account: &Account,
    cancel: &Cancellation,
    reopen_interrupted_chats: bool,
    retry_quota_chats: bool,
    interaction: Interaction<'_>,
    status: &dyn Fn(&str),
    save: &dyn Fn(AccountCheck),
) -> io::Result<SwitchOutcome> {
    require_enabled(account)?;
    cancel.check()?;
    let quota_since = retry_quota_chats
        .then(|| crate::model::now().saturating_sub(task_resume::RECENT_QUOTA_SECONDS));
    let (mut server, email) = retry_connection(cancel, || {
        let mut server = Server::start(false)?;
        let email = server.identity()?.email;
        Ok((server, email))
    })?;
    let changed = email.as_deref() != Some(account.key().as_str());
    log::record(format_args!(
        "switch login_needed={changed} reopen={reopen_interrupted_chats} retry_quota={retry_quota_chats}"
    ));
    let login = if changed {
        Some(authenticate(&mut server, account, cancel, interaction)?)
    } else {
        None
    };
    cancel.check()?;
    status(tr(CHECKING_LIMITS[0], CHECKING_LIMITS[1]));
    let check = server.check(&account.key(), login, true);
    if check.limits.as_ref().is_err_and(is_account_deactivated) {
        return Err(io::Error::other(AccountDeactivated));
    }
    let checked = check.limits.is_ok();
    if let Err(error) = &check.limits {
        log::error("switch quota", error);
    }
    save(check);
    drop(server);
    let tasks = if reopen_interrupted_chats || retry_quota_chats {
        task_resume::before_switch(reopen_interrupted_chats, quota_since).map(Some)
    } else {
        Ok(None)
    };
    cancel.commit()?;
    log::record(format_args!("desktop restart committed"));
    status(tr(
        "Stopping the previous ChatGPT Desktop processes…",
        "Завершаю процессы предыдущего ChatGPT Desktop…",
    ));
    let mut chats = Ok(Vec::new());
    native::reopen_desktop(&account.thread, || {
        chats = match tasks {
            Ok(Some(tasks)) => task_resume::interrupted_chats(&tasks, quota_since),
            Ok(None) => Ok(Vec::new()),
            Err(error) => Err(error),
        };
        if let Ok(chats) = &mut chats
            && !chats.is_empty()
        {
            status(tr(
                "Queuing “Continue” in interrupted chats…",
                "Ставлю «Продолжи» в очередь прерванных чатов…",
            ));
            for chat in chats {
                let _ = chat.queue_continuation();
            }
        }
        chats
            .as_ref()
            .ok()
            .and_then(|chats| chats.first().map(task_resume::Chat::url))
    })?;
    let reopened = match chats {
        Ok(chats) if !chats.is_empty() => {
            status(tr(
                "Opening interrupted chats in ChatGPT Desktop…",
                "Открываю прерванные чаты в ChatGPT Desktop…",
            ));
            let total = chats.len();
            let queued = chats.iter().filter(|chat| chat.was_queued()).count();
            let mut opened = 0;
            let mut started = 0;
            for (index, chat) in chats.iter().enumerate() {
                if index == 0 && chat.wait_until_loaded(Duration::from_secs(5))
                    || native::open_chat(&chat.url()).is_ok()
                        && chat.wait_until_loaded(Duration::from_secs(4))
                {
                    opened += 1;
                }
                if chat.was_queued() && chat.wait_until_dispatched(Duration::from_secs(3)) {
                    started += 1;
                }
            }
            Some(ChatContinuation::Checked {
                opened,
                queued,
                started,
                total,
            })
        }
        Ok(_) => None,
        Err(_) => Some(ChatContinuation::Unavailable),
    };
    if let Some(ChatContinuation::Checked {
        opened,
        queued,
        started,
        total,
    }) = &reopened
    {
        log::record(format_args!(
            "desktop chats total={total} opened={opened} queued={queued} started={started}"
        ));
    }
    log::record(format_args!("desktop restarted limits_checked={checked}"));
    Ok(SwitchOutcome { checked, reopened })
}

fn require_enabled(account: &Account) -> io::Result<()> {
    if account.is_disabled() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            tr("Account is disabled.", "Аккаунт отключён."),
        ));
    }
    Ok(())
}

pub struct SwitchOutcome {
    pub checked: bool,
    pub reopened: Option<ChatContinuation>,
}

pub enum ChatContinuation {
    Checked {
        opened: usize,
        queued: usize,
        started: usize,
        total: usize,
    },
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, ErrorKind};

    #[test]
    fn email_verification_requires_explicit_consent() {
        let silent = Interaction::default();
        assert_eq!(
            silent.confirm_email().unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        let declined = Interaction {
            report: None,
            ask_email: Some(&|| false),
        };
        assert_eq!(
            declined.confirm_email().unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        let accepted = Interaction {
            report: None,
            ask_email: Some(&|| true),
        };
        assert!(accepted.confirm_email().is_ok());
    }

    #[test]
    fn codex_deactivation_is_distinct_from_a_generic_rejection() {
        assert!(deactivation_error(
            &json!({"data":{"error":{"code":"account_deactivated"}}})
        ));
        assert!(!deactivation_error(
            &json!({"code":"access_denied","message":"Incorrect password"})
        ));
        let mut wire = Wire::new(
            Cursor::new(Vec::<u8>::new()),
            io::sink(),
            b'\n',
            "Mock Codex",
        );
        wire.observe(&json!({"method":"account/login/completed","params":{
            "loginId":"blocked","success":false,"error":"Sign-in failed: account_deactivated"
        }}));
        assert!(wire.login_result("blocked") == Some(LoginResult::Deactivated));
        assert!(wire.login_result("unrelated").is_none());
    }

    #[test]
    fn an_abandoned_login_sends_cancel_for_its_callback() -> io::Result<()> {
        use std::net::{Ipv4Addr, TcpListener};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let (requests, request) = io::pipe()?;
        let (responses, mut response) = io::pipe()?;
        let worker = thread::spawn(move || -> io::Result<()> {
            let mut request = String::new();
            BufReader::new(requests).read_line(&mut request)?;
            let request: Value = serde_json::from_str(&request)?;
            assert_eq!(request["method"], "account/login/cancel");
            assert_eq!(request["params"]["loginId"], "closed-window");
            drop(listener);
            writeln!(response, "{}", json!({"id":request["id"],"result":{}}))
        });
        let mut codex = Wire::new(responses, request, b'\n', "Mock Codex");
        codex.cancel_login("closed-window");
        drop(codex);
        worker.join().unwrap()?;
        TcpListener::bind(address)?;
        Ok(())
    }

    #[test]
    #[ignore = "Starts two disposable Edge sessions, one at a time"]
    fn closing_phone_window_releases_edge_for_the_next_login() -> io::Result<()> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
            UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE},
        };

        let mut browser = Browser::open("about:blank", true)?;
        let evaluate = |browser: &mut Browser, attempt: &str| -> io::Result<()> {
            let result = browser
                .call(
                    "Runtime.evaluate",
                    json!({"expression":"1+1","returnByValue":true}),
                )
                .map_err(|error| io::Error::other(format!("{attempt}: {error}")))?;
            assert_eq!(
                result.pointer("/result/value").and_then(Value::as_u64),
                Some(2)
            );
            Ok(())
        };
        evaluate(&mut browser, "First isolated Edge")?;
        let cache = browser.cache.clone();
        let pid = browser.process.pid;
        let window = native::edge_visibility(pid, false)
            .ok_or_else(|| io::Error::other("No window on the test browser"))?;
        browser.verification_window = Some(window);
        assert!(!browser.verification_window_closed());
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        if unsafe { PostMessageW(window, WM_CLOSE, 0, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !browser.verification_window_closed() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(browser.verification_window_closed());
        drop(browser);
        assert_eq!(
            unsafe { WaitForSingleObject(process.as_raw_handle(), 0) },
            WAIT_OBJECT_0
        );
        assert!(!cache.exists());

        let mut next = Browser::open("about:blank", true)?;
        assert_ne!(next.cache, cache);
        evaluate(&mut next, "Second isolated Edge")
    }

    #[test]
    fn cancellation_and_desktop_restart_are_mutually_exclusive() {
        let cancelled = Cancellation::default();
        assert!(cancelled.request());
        assert_eq!(
            cancelled.commit().unwrap_err().kind(),
            ErrorKind::Interrupted
        );

        let restarting = Cancellation::default();
        assert!(restarting.commit().is_ok());
        assert!(!restarting.can_cancel());
        assert!(!restarting.request());
        assert!(!restarting.is_cancelled());
    }

    #[test]
    fn connection_drop_identifies_the_component_and_can_retry_startup() {
        let cancel = Cancellation::default();
        let mut attempts = 0;
        let result = retry_connection(&cancel, || {
            attempts += 1;
            let input = if attempts == 1 {
                b"".as_slice()
            } else {
                b"{\"id\":1,\"result\":true}\0".as_slice()
            };
            let result = Wire::new(Cursor::new(input), io::sink(), 0, "Microsoft Edge").call(
                "Target.getTargets",
                Value::Null,
                None,
                Duration::from_secs(2),
            );
            if attempts == 1 {
                assert_eq!(
                    connection_detail(result.as_ref().unwrap_err()).as_deref(),
                    Some("Microsoft Edge disconnected during Target.getTargets.")
                );
            }
            result
        });
        assert_eq!(attempts, 2);
        assert_eq!(result.unwrap(), true);
    }

    #[test]
    fn login_restrictions_are_not_retried() {
        let mut attempts = 0;
        let error = retry_connection(&Cancellation::default(), || {
            attempts += 1;
            Err::<(), _>(io::Error::new(
                ErrorKind::PermissionDenied,
                "Verification required",
            ))
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    }
}
