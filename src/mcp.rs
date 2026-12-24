use crate::{
    crypto,
    mcp_pipe::Endpoint,
    model::{Account, Usage, Window},
    store,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Command, Stdio},
    ptr::null,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, HANDLE, WAIT_OBJECT_0},
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    System::{
        Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Threading::{
            CreateEventW, DETACHED_PROCESS, INFINITE, SetEvent, WaitForMultipleObjects,
            WaitForSingleObject,
        },
    },
};

const VERSION: &str = "2025-11-25";
const VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", VERSION];
const INSTRUCTIONS: &str = "GPTSwap manages one local ChatGPT Desktop/Codex session. Call list_accounts for all saved accounts. Use acquire_account to choose by confirmed quota or select_account to activate an exact account ID. Poll get_status with the returned lease_id until ready. Use renew_lease for long work and release_account when done. Never start work while waiting for login or verification. Lease IDs must stay with the task that acquired them.";
const MAX_TTL: u64 = 43_200;
const MIN_TTL: u64 = 60;
const DEFAULT_TTL: u64 = 1800;
const ACTIVE_MAX_AGE: u64 = 120;

pub fn has_stdio_transport() -> bool {
    [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE]
        .into_iter()
        .all(|stream| unsafe { GetFileType(GetStdHandle(stream)) } == FILE_TYPE_PIPE)
}

pub fn run() -> io::Result<()> {
    let endpoint = Endpoint::current()?;
    let stop = endpoint.update_signal()?;
    if unsafe { WaitForSingleObject(stop.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
        return Ok(());
    }
    let client_id = crypto::lease_id()?;
    let mut protocol = Protocol::default();
    let mut output = io::stdout().lock();
    let (input, ready) = read_stdio()?;
    let signals = [stop.as_raw_handle(), ready.as_raw_handle()];
    loop {
        let Some(line) = next_input(&input, &signals)? else {
            return Ok(());
        };
        let response = match serde_json::from_slice(&line) {
            Ok(value) => protocol.request(value, |name, args| {
                let request = json!({"tool": name, "args": args, "client_id": client_id});
                invoke(&endpoint, &stop, &request).unwrap_or_else(|_| {
                    failure(
                        "host_unavailable",
                        "GPTSwap did not answer. Open GPTSwap locally and retry.",
                    )
                })
            }),
            Err(_) => Some(rpc_error(Value::Null, -32700, "Parse error")),
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            writeln!(output)?;
            output.flush()?;
        }
    }
}

type StdioInput = mpsc::Receiver<io::Result<Option<Vec<u8>>>>;

fn read_stdio() -> io::Result<(StdioInput, Arc<OwnedHandle>)> {
    let event = unsafe { CreateEventW(null(), 0, 0, null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let ready = Arc::new(unsafe { OwnedHandle::from_raw_handle(event) });
    let wake = ready.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new().spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let mut line = Vec::new();
            let result = (&mut input)
                .take((crate::mcp_pipe::MAX_MESSAGE + 1) as u64)
                .read_until(b'\n', &mut line)
                .and_then(|length| match length {
                    0 => Ok(None),
                    length if length <= crate::mcp_pipe::MAX_MESSAGE => Ok(Some(line)),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "MCP request exceeds size limit",
                    )),
                });
            let finished = !matches!(result, Ok(Some(_)));
            if sender.send(result).is_err()
                || unsafe { SetEvent(wake.as_raw_handle()) } == 0
                || finished
            {
                return;
            }
        }
    })?;
    Ok((receiver, ready))
}

fn next_input(input: &StdioInput, signals: &[HANDLE; 2]) -> io::Result<Option<Vec<u8>>> {
    match unsafe { WaitForMultipleObjects(signals.len() as u32, signals.as_ptr(), 0, INFINITE) } {
        WAIT_OBJECT_0 => Ok(None),
        state if state == WAIT_OBJECT_0 + 1 => input.recv().unwrap_or(Ok(None)),
        _ => Err(io::Error::last_os_error()),
    }
}

fn invoke(endpoint: &Endpoint, stop: &OwnedHandle, request: &Value) -> io::Result<Value> {
    match endpoint.call(request) {
        Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {}
        result => return result,
    }
    if !store::load_preferences(&store::directory()?)?.mcp_enabled {
        return Ok(disabled());
    }
    if unsafe { WaitForSingleObject(stop.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
        return Ok(updating());
    }
    let mut host = Command::new(std::env::current_exe()?)
        .arg("--mcp-host")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .spawn()?;
    let end = Instant::now() + Duration::from_secs(6);
    loop {
        if unsafe { WaitForSingleObject(stop.as_raw_handle(), 100) } == WAIT_OBJECT_0 {
            return Ok(updating());
        }
        match endpoint.call(request) {
            Err(error)
                if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)
                    && Instant::now() < end =>
            {
                // Another MCP client may have won the single-instance race.
                let _ = host.try_wait();
            }
            result => return result,
        }
    }
}

#[derive(Default)]
struct Protocol {
    version: Option<String>,
    ready: bool,
}

impl Protocol {
    fn request(
        &mut self,
        request: Value,
        call: impl FnOnce(&str, Value) -> Value,
    ) -> Option<Value> {
        let id = request.get("id");
        let method = request["method"].as_str();
        if request["jsonrpc"] != "2.0"
            || method.is_none()
            || id.is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
        {
            // Responses to server requests are not requests themselves.
            if method.is_none()
                && (request.get("result").is_some() || request.get("error").is_some())
            {
                return None;
            }
            return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
        }
        let method = method.unwrap();
        if method == "notifications/initialized" && id.is_none() {
            self.ready = self.version.is_some();
            return None;
        }
        let id = id?.clone();
        let params = &request["params"];
        let result = match method {
            "initialize" => {
                let Some(requested) = params["protocolVersion"].as_str() else {
                    return Some(rpc_error(id, -32602, "Missing protocolVersion"));
                };
                if self.version.is_some() {
                    return Some(rpc_error(id, -32600, "Already initialized"));
                }
                let selected = if VERSIONS.contains(&requested) {
                    requested
                } else {
                    VERSION
                };
                self.version = Some(selected.to_owned());
                json!({"protocolVersion":selected, "capabilities":{"tools":{"listChanged":false}},
                    "serverInfo":{"name":"gptswap","version":env!("CARGO_PKG_VERSION")}, "instructions":INSTRUCTIONS})
            }
            "ping" => json!({}),
            "server/discover" => return Some(rpc_error(id, -32601, "Method not found")),
            _ if !self.ready => {
                return Some(rpc_error(id, -32002, "MCP session is not initialized"));
            }
            "tools/list" => json!({"tools":tools()}),
            "tools/call" => {
                let Some(name) = params["name"].as_str() else {
                    return Some(rpc_error(id, -32602, "Missing tool name"));
                };
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !args.is_object() {
                    return Some(rpc_error(id, -32602, "arguments must be an object"));
                }
                let reply = match parse(name, args.clone()) {
                    Ok(_) => call(name, args),
                    Err(error) => error,
                };
                let mut result = json!({"content":[{"type":"text","text":reply.to_string()}],
                    "isError":reply["ok"] != true});
                if self.version.as_deref().is_some_and(|v| v >= "2025-06-18") {
                    result["structuredContent"] = reply;
                }
                result
            }
            _ => return Some(rpc_error(id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub fn failure(code: &str, message: &str) -> Value {
    json!({"ok":false,"code":code,"message":message})
}

pub fn disabled() -> Value {
    failure("mcp_disabled", "MCP is disabled in GPTSwap Settings.")
}

pub fn updating() -> Value {
    failure(
        "update_in_progress",
        "GPTSwap is installing an update. Reconnect after it restarts.",
    )
}

fn tool(
    name: &str,
    title: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read: bool,
) -> Value {
    json!({"name":name,"title":title,"description":description,"inputSchema":{
        "type":"object","properties":properties,"required":required,"additionalProperties":false},
        "annotations":{"readOnlyHint":read,"openWorldHint":false}})
}

fn tools() -> [Value; 7] {
    let account =
        json!({"type":"string","description":"Opaque account_id returned by list_accounts"});
    let lease = json!({"type":"string","description":"Lease ID returned by acquire_account or select_account. Keep it with the task."});
    let ttl = json!({"type":"integer","minimum":MIN_TTL,"maximum":MAX_TTL,"default":DEFAULT_TTL});
    let percent = json!({"type":"integer","minimum":1,"maximum":100,"default":1});
    [
        tool(
            "list_accounts",
            "List GPTSwap accounts",
            "List every saved account, including accounts with exhausted or unknown quota. Each row has an opaque account ID, an active flag, quota and reset times in Unix seconds. Does not refresh or switch.",
            json!({}),
            &[],
            true,
        ),
        tool(
            "acquire_account",
            "Reserve and activate an account",
            "Reserve the single local Desktop for a task and switch if needed. Omit account_id to choose the best confirmed account under GPTSwap's quota policy. Wait for ready via get_status. This can restart Desktop and interrupt work unless configured to wait.",
            json!({"task_id":{"type":"string","minLength":1,"maxLength":120,"description":"Unique identifier or short label for your task"},
                "account_id":account,"ttl_seconds":ttl,"min_five_hour_percent":percent,"min_weekly_percent":percent}),
            &["task_id"],
            false,
        ),
        tool(
            "select_account",
            "Activate a specific account",
            "Activate exactly the supplied account_id and reserve Desktop. This works even when its Codex quota is exhausted or unconfirmed. No other account is selected. Wait for ready via get_status before using Desktop.",
            json!({"account_id":account,"task_id":{"type":"string","minLength":1,"maxLength":120,
                "description":"Optional task label for the reservation"},"ttl_seconds":ttl}),
            &["account_id"],
            false,
        ),
        tool(
            "get_status",
            "Check the GPTSwap session",
            "Check Desktop activity, refresh progress and lease state. Pass lease_id to verify your task is ready or needs phone confirmation.",
            json!({"lease_id":lease}),
            &[],
            true,
        ),
        tool(
            "renew_lease",
            "Extend a reservation",
            "Reset the expiry timer for your lease. Use during long-running work.",
            json!({"lease_id":lease,"ttl_seconds":ttl}),
            &["lease_id"],
            false,
        ),
        tool(
            "release_account",
            "Release the task's reservation",
            "Release your lease so another task can switch. If a switch is pending, cancel it when possible. Does not sign out.",
            json!({"lease_id":lease}),
            &["lease_id"],
            false,
        ),
        tool(
            "refresh_limits",
            "Refresh GPTSwap limits",
            "Start a quota refresh for one saved account, or all saved accounts if account_id is omitted. A background check does not switch Desktop. Poll get_status, then list_accounts.",
            json!({"account_id":account}),
            &[],
            false,
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acquire {
    pub task_id: String,
    pub account_id: Option<String>,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: u64,
    #[serde(default = "one")]
    pub min_five_hour_percent: u8,
    #[serde(default = "one")]
    pub min_weekly_percent: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Select {
    account_id: String,
    task_id: Option<String>,
    #[serde(default = "default_ttl")]
    ttl_seconds: u64,
}

fn valid_task_id(id: &str) -> bool {
    !id.trim().is_empty() && id.chars().count() <= 120 && !id.chars().any(char::is_control)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    lease_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshArgs {
    account_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewArgs {
    lease_id: String,
    #[serde(default = "default_ttl")]
    ttl_seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseArgs {
    lease_id: String,
}

fn default_ttl() -> u64 {
    DEFAULT_TTL
}
fn one() -> u8 {
    1
}
fn valid_ttl(seconds: u64) -> bool {
    (MIN_TTL..=MAX_TTL).contains(&seconds)
}

pub enum Tool {
    List,
    Acquire(Acquire),
    Select(Acquire),
    Status(Option<String>),
    Renew(String, u64),
    Release(String),
    Refresh(Option<String>),
}

pub fn parse(name: &str, args: Value) -> Result<Tool, Value> {
    let invalid = || failure("invalid_arguments", "Check the tool's input schema.");
    let tool = match name {
        "list_accounts" => {
            let _: Empty = serde_json::from_value(args).map_err(|_| invalid())?;
            Tool::List
        }
        "acquire_account" => {
            let args: Acquire = serde_json::from_value(args).map_err(|_| invalid())?;
            if !valid_task_id(&args.task_id)
                || !valid_ttl(args.ttl_seconds)
                || !(1..=100).contains(&args.min_five_hour_percent)
                || !(1..=100).contains(&args.min_weekly_percent)
            {
                return Err(invalid());
            }
            Tool::Acquire(args)
        }
        "select_account" => {
            let args: Select = serde_json::from_value(args).map_err(|_| invalid())?;
            if args.account_id.len() != 32
                || !args.account_id.bytes().all(|b| b.is_ascii_hexdigit())
                || args.task_id.as_deref().is_some_and(|id| !valid_task_id(id))
                || !valid_ttl(args.ttl_seconds)
            {
                return Err(invalid());
            }
            Tool::Select(Acquire {
                task_id: args
                    .task_id
                    .unwrap_or_else(|| format!("Select {}", &args.account_id[..8])),
                account_id: Some(args.account_id.to_ascii_lowercase()),
                ttl_seconds: args.ttl_seconds,
                min_five_hour_percent: 1,
                min_weekly_percent: 1,
            })
        }
        "get_status" => Tool::Status(
            serde_json::from_value::<StatusArgs>(args)
                .map_err(|_| invalid())?
                .lease_id,
        ),
        "renew_lease" => {
            let args: RenewArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if !valid_ttl(args.ttl_seconds) {
                return Err(invalid());
            }
            Tool::Renew(args.lease_id, args.ttl_seconds)
        }
        "release_account" => Tool::Release(
            serde_json::from_value::<ReleaseArgs>(args)
                .map_err(|_| invalid())?
                .lease_id,
        ),
        "refresh_limits" => Tool::Refresh(
            serde_json::from_value::<RefreshArgs>(args)
                .map_err(|_| invalid())?
                .account_id,
        ),
        _ => {
            return Err(failure(
                "unknown_tool",
                "Use tools/list to discover GPTSwap tools.",
            ));
        }
    };
    Ok(tool)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LeaseState {
    Waiting,
    Switching,
    Verification,
    Checking,
    Ready,
    Cancelling,
    Failed,
}

impl LeaseState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Waiting => "waiting_for_tasks",
            Self::Switching => "switching",
            Self::Verification => "phone_verification_required",
            Self::Checking => "checking_account",
            Self::Ready => "ready",
            Self::Cancelling => "cancelling",
            Self::Failed => "failed",
        }
    }
}

pub struct Lease {
    pub id: String,
    pub owner: String,
    pub task_id: String,
    pub key: String,
    pub account_id: String,
    pub expires: Instant,
    pub min_five_hour_percent: u8,
    pub min_weekly_percent: u8,
    pub requires_quota: bool,
    pub state: LeaseState,
    pub error: Option<&'static str>,
    pub error_detail: Option<String>,
}

impl Lease {
    pub fn status(&self, include_id: bool) -> Value {
        let mut data = json!({"task_id":self.task_id,"account_id":self.account_id,"state": self.state.name(),
            "remaining_seconds":self.expires.saturating_duration_since(Instant::now()).as_secs(),"error":self.error});
        if include_id {
            data["lease_id"] = json!(self.id);
        }
        if let Some(detail) = &self.error_detail {
            data["error_detail"] = json!(detail);
        }
        if self.state == LeaseState::Verification {
            data["action"] =
                json!("Confirm the phone number and SMS in the OpenAI window on this PC.");
        }
        data
    }

    pub fn blocks_switch(&self) -> bool {
        self.state != LeaseState::Failed
    }

    pub fn accepts_quota(&self, five: u8, week: u8) -> bool {
        five >= self.min_five_hour_percent && week >= self.min_weekly_percent
    }
}

pub fn public_account(account: &Account, active: bool, now: u64) -> io::Result<Value> {
    fn window(window: Option<Window>, now: u64) -> Option<Value> {
        window.map(|w| {
            let reset = w.resets_at.filter(|_| w.remaining < 100);
            json!({"remaining_percent":w.remaining,"reset_at_unix":reset,
                "reset_in_seconds":reset.map(|at| at.saturating_sub(now)),
                "awaiting_recheck":reset.is_some_and(|at| at <= now)})
        })
    }
    let usage = account.current_usage();
    let id = crypto::account_id(&account.key())?;
    let label = if account.label.is_empty() {
        format!("Account {}", &id[..8])
    } else {
        account.label.clone()
    };
    Ok(json!({"account_id":id,"label":label,"active":active,
        "disabled":account.is_disabled(),
        "deactivated":account.deactivated_at().is_some(),
        "deactivated_at_unix":account.deactivated_at(),
        "available": usage.and_then(|u| u.available(now)).is_some(),
        "checked_at_unix":usage.map(|u| u.checked_at),
        "checked_seconds_ago":usage.map(|u| now.saturating_sub(u.checked_at)),
        "five_hour":window(usage.and_then(|u| u.five_hour),now),
        "weekly":window(usage.and_then(|u| u.weekly),now)}))
}

pub fn select<'a>(
    accounts: &'a [Account],
    args: &Acquire,
    active: Option<&str>,
    balance: bool,
    now: u64,
) -> io::Result<Option<&'a Account>> {
    let mut eligible = Vec::new();
    for account in accounts {
        let key = account.key();
        if let Some(id) = &args.account_id
            && *id != crypto::account_id(&key)?
        {
            continue;
        }
        if let Some((five, week)) = account.current_usage().and_then(|u| u.available(now))
            && five >= args.min_five_hour_percent
            && week >= args.min_weekly_percent
        {
            eligible.push((
                account,
                (
                    if balance { five.min(week) } else { five },
                    five,
                    week,
                    Some(key.as_str()) == active,
                ),
            ));
        }
    }
    Ok(eligible
        .into_iter()
        .max_by_key(|(_, score)| *score)
        .map(|(account, _)| account))
}

pub fn account_by_id<'a>(accounts: &'a [Account], id: &str) -> io::Result<Option<&'a Account>> {
    for account in accounts {
        if crypto::account_id(&account.key())? == id {
            return Ok(Some(account));
        }
    }
    Ok(None)
}

pub fn fresh_active_usage(usage: Option<&Usage>, now: u64) -> bool {
    usage.is_some_and(|usage| now.saturating_sub(usage.checked_at) <= ACTIVE_MAX_AGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_shutdown_takes_priority_over_pending_mcp_input() -> io::Result<()> {
        let make_event = || {
            let event = unsafe { CreateEventW(null(), 0, 0, null()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { OwnedHandle::from_raw_handle(event) })
        };
        let stop = make_event()?;
        let ready = make_event()?;
        let signals = [stop.as_raw_handle(), ready.as_raw_handle()];
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(Ok(Some(b"queued request".to_vec()))).unwrap();
        assert_ne!(unsafe { SetEvent(ready.as_raw_handle()) }, 0);
        assert_ne!(unsafe { SetEvent(stop.as_raw_handle()) }, 0);
        assert_eq!(next_input(&receiver, &signals)?, None);
        assert_eq!(
            next_input(&receiver, &signals)?,
            Some(b"queued request".to_vec())
        );
        Ok(())
    }

    #[test]
    fn negotiates_stdio_and_displays_machine_readable_tool_results() {
        let mut protocol = Protocol::default();
        let dispatch = |value: Value, protocol: &mut Protocol| {
            protocol.request(value, |_, _| json!({"ok":true,"accounts":[]}))
        };
        assert_eq!(dispatch(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":VERSION}}), &mut protocol)
            .unwrap()["result"]["protocolVersion"], VERSION);
        assert!(
            dispatch(
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                &mut protocol
            )
            .is_none()
        );
        assert_eq!(
            dispatch(
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
                &mut protocol
            )
            .unwrap()["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            7
        );
        let result = dispatch(
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_accounts"}}),
            &mut protocol,
        )
        .unwrap();
        assert_eq!(result["result"]["structuredContent"]["accounts"], json!([]));
        assert_eq!(result["result"]["isError"], false);
    }

    #[test]
    fn selects_verified_accounts_and_never_exports_credentials() -> io::Result<()> {
        let current = Account {
            email: "current@example.test".into(),
            password: "sample-secret".into(),
            secret: "TOTPSECRET".into(),
            usage: Some(Usage {
                checked_at: 100,
                five_hour: Some(Window {
                    remaining: 65,
                    resets_at: None,
                }),
                weekly: Some(Window {
                    remaining: 80,
                    resets_at: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let blocked = Account {
            email: "blocked@example.test".into(),
            usage: Some(Usage {
                checked_at: 100,
                five_hour: Some(Window {
                    remaining: 100,
                    resets_at: None,
                }),
                weekly: Some(Window {
                    remaining: 0,
                    resets_at: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let args = serde_json::from_value(
            json!({"task_id":"unit","min_five_hour_percent":50,"min_weekly_percent":20}),
        )
        .unwrap();
        let accounts = [current, blocked];
        assert_eq!(
            select(&accounts, &args, Some("current@example.test"), false, 100)?
                .unwrap()
                .email,
            "current@example.test"
        );
        let json = public_account(&accounts[0], true, 100)?.to_string();
        for private in ["current@example.test", "sample-secret", "TOTPSECRET"] {
            assert!(!json.contains(private));
        }
        let mut accounts = accounts;
        accounts[0].disabled = Some(true);
        assert!(select(&accounts, &args, None, false, 100)?.is_none());
        let row = public_account(&accounts[0], true, 100)?;
        assert_eq!(row["disabled"], true);
        assert_eq!(row["available"], false);
        assert_eq!(row["active"], true);
        accounts[0].disabled = Some(false);
        assert!(select(&accounts, &args, None, false, 100)?.is_some());
        Ok(())
    }

    #[test]
    fn rejects_invalid_tool_arguments_before_dispatch() {
        assert!(parse("acquire_account", json!({"task_id":" ","ttl_seconds":0})).is_err());
        assert!(parse("list_accounts", json!({"include_passwords":true})).is_err());
        assert!(parse("release_account", json!({})).is_err());
        assert!(parse("select_account", json!({})).is_err());
    }

    #[test]
    fn explicit_selection_targets_the_saved_id_even_without_quotas() -> io::Result<()> {
        let accounts = [
            Account {
                email: "first@example.test".into(),
                ..Default::default()
            },
            Account {
                email: "second@example.test".into(),
                ..Default::default()
            },
        ];
        let id = crypto::account_id(&accounts[1].key())?;
        let request = parse("select_account", json!({"account_id":id}))
            .expect("valid select_account request");
        let Tool::Select(args) = request else {
            panic!("expected exact selection")
        };
        let account = account_by_id(&accounts, args.account_id.as_deref().unwrap())?.unwrap();
        assert_eq!(account.email, "second@example.test");
        assert!(select(&accounts, &args, None, false, 100)?.is_none());
        assert!(account_by_id(&accounts, "00000000000000000000000000000000")?.is_none());
        Ok(())
    }
}
