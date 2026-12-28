//! Opt-in support log. Never write RPC payloads, page text or raw external errors.
use crate::{model::Account, store};
use serde_json::Value;
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const LIMIT: u64 = 1024 * 1024;
const NAME: &str = "diagnostics.log";
const PREVIOUS: &str = "diagnostics.previous.log";
static LOG: Mutex<Option<Log>> = Mutex::new(None);

struct Log {
    root: PathBuf,
    file: File,
    size: u64,
    start: Instant,
    failed: bool,
}

fn open(root: &Path) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(root.join(NAME))?;
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

pub fn enable(root: &Path) -> io::Result<()> {
    *LOG.lock().unwrap() = Some(Log::new(root)?);
    record(format_args!(
        "start GPTSwap={} platform=windows arch={} ui={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        crate::i18n::tr("en", "ru")
    ));
    Ok(())
}

impl Log {
    fn new(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let file = open(root)?;
        let size = file.metadata()?.len();
        Ok(Self {
            root: root.to_owned(),
            file,
            size,
            start: Instant::now(),
            failed: false,
        })
    }
}

pub fn disable() {
    record(format_args!("stop"));
    *LOG.lock().unwrap() = None;
}

pub fn enabled() -> bool {
    LOG.lock().unwrap().is_some()
}

pub fn failed() -> bool {
    LOG.lock().unwrap().as_ref().is_some_and(|log| log.failed)
}

impl Log {
    fn append(&mut self, line: &str) -> io::Result<()> {
        if self.size + line.len() as u64 > LIMIT {
            let mut previous = Vec::new();
            File::open(self.root.join(NAME))?
                .take(LIMIT)
                .read_to_end(&mut previous)?;
            store::write_atomic(&self.root.join(PREVIOUS), &previous)?;
            self.file.set_len(0)?;
            self.file.seek(SeekFrom::Start(0))?;
            self.size = 0;
        }
        self.file.write_all(line.as_bytes())?;
        self.size += line.len() as u64;
        Ok(())
    }
}

pub fn record(event: fmt::Arguments<'_>) {
    let mut guard = LOG.lock().unwrap();
    let Some(log) = guard.as_mut() else { return };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let line = format!(
        "{}:{:02}.{:03} +{}ms {event}\r\n",
        crate::subscription::local_time(now.as_secs()),
        now.as_secs() % 60,
        now.subsec_millis(),
        log.start.elapsed().as_millis()
    );
    log.failed = log.append(&line).is_err();
}

pub fn export(root: &Path, destination: &Path) -> io::Result<()> {
    let mut bytes = Vec::new();
    {
        let _guard = LOG.lock().unwrap();
        for name in [PREVIOUS, NAME] {
            match File::open(root.join(name)) {
                Ok(file) => {
                    file.take(LIMIT).read_to_end(&mut bytes)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    if bytes.is_empty() {
        return Err(io::Error::other(crate::i18n::tr(
            "No log yet.",
            "Журнал пока пуст.",
        )));
    }
    if destination.parent().and_then(|p| p.canonicalize().ok()) == root.canonicalize().ok() {
        return Err(io::Error::other(crate::i18n::tr(
            "Choose a folder outside GPTSwap.",
            "Выберите папку вне каталога GPTSwap.",
        )));
    }
    store::write_atomic(destination, &bytes)
}

pub fn clear(root: &Path) -> io::Result<()> {
    let mut guard = LOG.lock().unwrap();
    for name in [PREVIOUS, NAME] {
        if name == NAME
            && let Some(log) = guard.as_mut()
        {
            log.file.set_len(0)?;
            log.file.seek(SeekFrom::Start(0))?;
            log.size = 0;
            log.failed = false;
        } else if let Err(error) = fs::remove_file(root.join(name))
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    Ok(())
}

fn prefix(email: &str) -> String {
    let local = email.split_once('@').map_or("", |(local, _)| local);
    if local.chars().count() <= 3 || !local.bytes().take(3).all(|b| b.is_ascii_alphanumeric()) {
        return "***".into();
    }
    format!("{}***", &local[..3])
}

pub fn account(account: &Account) {
    if enabled() {
        record(format_args!(
            "account={} password_present={} totp_key_present={}",
            prefix(&account.email),
            !account.password.is_empty(),
            !account.secret.is_empty()
        ));
    }
}

pub fn error(context: &'static str, error: &io::Error) {
    record(format_args!(
        "{context} failed kind={:?} os={:?}",
        error.kind(),
        error.raw_os_error()
    ));
}

// Only diagnostic messages pass through here, never the full response or its data.
// Preserve ordinary error text and OS codes, but omit credentials and identifiers.
fn redact(message: &str) -> String {
    let mut output = String::new();
    let mut sensitive = false;
    let mut path = false;
    for word in message.split_whitespace() {
        let clean = word.trim_matches(|ch: char| {
            matches!(
                ch,
                '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ':' | ';' | '.'
            )
        });
        let lower = clean.to_ascii_lowercase();
        let key = lower
            .split([':', '='])
            .next()
            .unwrap_or_default()
            .trim_matches(['"', '\'']);
        let secret = matches!(
            key,
            "password"
                | "passwd"
                | "secret"
                | "token"
                | "access_token"
                | "refresh_token"
                | "id_token"
                | "api_key"
                | "apikey"
                | "authorization"
                | "bearer"
                | "cookie"
                | "session"
                | "email"
                | "username"
                | "user"
                | "account_id"
                | "code_verifier"
                | "otp"
                | "totp"
                | "key"
                | "authorization_code"
                | "auth_token"
                | "session_id"
                | "phone"
                | "accesskey"
                | "api-key"
                | "access-token"
                | "refresh-token"
                | "sessionid"
                | "client_secret"
                | "code"
        );
        let location = clean.contains(['\\', '@', '?', '#', '%'])
            || clean.contains("://")
            || clean.starts_with('/')
            || clean.contains('/') && clean != "account/read"
            || lower.starts_with("www.")
            || lower.contains("localhost");
        let diagnostic_code = matches!(
            clean,
            "refresh_token_reused"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "invalid_grant"
                | "invalid_token"
                | "unauthorized"
        );
        let hidden = sensitive && !diagnostic_code
            || path
            || location
            || clean.contains(['=', '{', '}', '<', '>'])
            || clean.chars().any(|ch| {
                ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
            || clean.len() >= 24
                && clean.is_ascii()
                && !clean.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                && !clean.starts_with("RemoteDebuggingAllowed")
            || clean.starts_with("sk-")
            || clean.starts_with("eyJ")
            || clean.len() >= 12
                && clean
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && clean.bytes().any(|b| b.is_ascii_digit())
            || clean.len() >= 6 && clean.bytes().all(|b| b.is_ascii_digit());
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(if hidden { "[redacted]" } else { word });
        path = (path || location)
            && !word.ends_with(['"', '\'', ')', ']', ',', ';'])
            && (path || word.starts_with(['"', '\'']));
        sensitive = secret && !clean.contains(['=', ':']) || lower == "bearer";
        if output.len() >= 2048 {
            output.truncate(output.floor_char_boundary(2048));
            output.push_str("…");
            break;
        }
    }
    output
}

pub fn rpc_message(peer: &'static str, method: &'static str, error: &Value) {
    if enabled() {
        let message = error["message"].as_str().map(redact).unwrap_or_default();
        record(format_args!(
            "rpc peer={peer} method={method} message={message:?}"
        ));
    }
}

pub fn edge_startup(bytes: &[u8]) {
    if !enabled() {
        return;
    }
    let text = String::from_utf8_lossy(bytes);
    if text.trim().is_empty() {
        record(format_args!("edge startup stderr=empty"));
    }
    for line in text.lines().filter(|line| !line.is_empty()).take(32) {
        record(format_args!("edge startup stderr={:?}", redact(line)));
    }
}

pub fn version(component: &'static str, value: &Value) {
    let Some(version) = value
        .as_str()
        .and_then(|s| s.split_once('/'))
        .map(|(_, v)| v.split_whitespace().next().unwrap_or(""))
    else {
        return;
    };
    if version.len() <= 24
        && version.contains('.')
        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        record(format_args!("{component} version={version}"));
    }
}

// The browser is untrusted. Accept only known labels and bounded numbers, even
// if a page replaces the injected script's return value with arbitrary strings.
fn label<'a>(value: &'a Value, allowed: &[&str]) -> &'a str {
    value
        .as_str()
        .filter(|v| allowed.contains(v))
        .unwrap_or("unknown")
}

pub fn page(state: &Value) -> String {
    let info = &state["diagnostics"];
    let stage = label(
        &state["stage"],
        &[
            "waiting",
            "manual",
            "email",
            "password",
            "choosePassword",
            "chooseAccount",
            "totp",
            "invalidTotp",
            "phone",
            "emailCode",
            "challenge",
            "deactivated",
        ],
    );
    let site = label(&info["site"], &["auth", "chat", "callback", "other"]);
    let route = label(
        &info["route"],
        &[
            "login",
            "password",
            "email",
            "phone",
            "mfa",
            "consent",
            "challenge",
            "verify",
            "account",
            "callback",
            "error",
            "other",
        ],
    );
    let reason = label(
        &state["reason"],
        &[
            "no_form",
            "missing_value",
            "no_submit",
            "ambiguous_submit",
            "cross_origin",
            "disabled",
            "invalid_code",
            "factor_conflict",
            "unknown_otp",
            "unknown_verification",
        ],
    );
    let mut result = format!("stage={stage} site={site} route={route}");
    if state.get("reason").is_some() {
        result.push_str(&format!(" reason={reason}"));
    }
    if let Some(lang) = info["lang"].as_str().filter(|s| {
        matches!(
            *s,
            "en" | "ru"
                | "uk"
                | "es"
                | "fr"
                | "de"
                | "zh"
                | "ja"
                | "pt"
                | "it"
                | "ko"
                | "pl"
                | "tr"
                | "other"
        )
    }) {
        result.push_str(&format!(" lang={lang}"));
    }
    for key in [
        "forms",
        "inputs",
        "buttons",
        "frames",
        "code_boxes",
        "submit",
    ] {
        if let Some(n) = info[key].as_u64().filter(|n| *n <= 1000) {
            result.push_str(&format!(" {key}={n}"));
        }
    }
    for key in [
        "email",
        "password",
        "otp",
        "phone",
        "auth_app",
        "totp_field",
        "totp_route",
        "app_message",
        "email_field",
        "factor_conflict",
        "email_route",
        "email_message",
        "password_choice",
        "sms",
        "bad_code",
        "challenge",
        "cloudflare",
        "captcha",
        "passkey",
        "consent",
        "resend",
        "code_text",
        "error",
        "disabled",
        "hidden",
        "account_choice",
        "loading",
        "numeric_input",
        "text_input",
        "one_time_code",
        "otp_name",
        "email_hint",
        "password_hint",
        "security_hint",
        "login_error",
        "rate_limited",
    ] {
        if info[key] == true {
            result.push(' ');
            result.push_str(key);
        }
    }
    if let Some(matches) = state["matched"].as_bool() {
        result.push_str(if matches {
            " field_match=true"
        } else {
            " field_match=false"
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostic_messages_keep_the_cause_without_credentials() {
        let error = "Failed to refresh access token: refresh_token_reused (HTTP 401)";
        assert_eq!(redact(error), error);
        let error = r#"read "C:\Users\Private Name\auth.json" for a@example.test failed: password=private token: private Bearer private https://example.test/?code=private"#;
        let line = redact(error);
        assert!(line.contains("failed:"));
        assert!(!line.to_lowercase().contains("private"));
        assert!(!line.contains("example.test"));
        assert!(!line.contains("Name"));
        assert!(!redact("code 123456").contains("123456"));
    }
    #[test]
    fn export_includes_both_segments_and_clear_removes_history() -> io::Result<()> {
        let temp =
            std::env::temp_dir().join(format!("gptswap-diag-{}", crate::crypto::lease_id()?));
        let root = temp.join("data");
        let output = temp.join("support.log");
        let mut log = Log::new(&root)?;
        log.append("old\r\n")?;
        log.size = LIMIT;
        log.append("new\r\n")?;
        drop(log);
        export(&root, &output)?;
        assert_eq!(fs::read_to_string(&output)?, "old\r\nnew\r\n");
        assert!(export(&root, &root.join("settings.json")).is_err());
        clear(&root)?;
        assert!(export(&root, &output).is_err());
        fs::remove_dir_all(temp)
    }
    #[test]
    fn only_allowlisted_page_metadata_can_reach_the_log() {
        let state = serde_json::json!({
            "stage":"manual", "reason":"secret", "diagnostics":{
                "site":"auth", "route":"secret", "inputs":2, "email":true,
                "title":"secret", "url":"https://example.test/?code=secret", "otp":"secret"
            }
        });
        let line = page(&state);
        assert!(line.contains("stage=manual site=auth"));
        assert!(line.contains("inputs=2 email"));
        assert!(!line.contains("secret"));
        assert_eq!(prefix("abcdef@example.test"), "abc***");
        assert_eq!(prefix("abc@example.test"), "***");
        assert_eq!(prefix("яabc@example.test"), "***");
    }
}
