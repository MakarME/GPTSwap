use crate::i18n::local_format;
use crate::i18n::tr;
use crate::{crypto, i18n::Language, model::Account, usage_history::History};
use std::{
    env, fs,
    io::{self, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub language: Language,
    pub minimize_to_tray: bool,
    pub swap_warning_percent: u8,
    pub auto_switch: bool,
    pub auto_switch_percent: u8,
    #[serde(alias = "resume_tasks")]
    pub reopen_interrupted_chats: bool,
    pub retry_quota_chats: bool,
    pub wait_for_tasks: bool,
    pub balance_limits: bool,
    pub mcp_enabled: bool,
    pub diagnostics: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            language: Language::System,
            minimize_to_tray: false,
            swap_warning_percent: 20,
            auto_switch: false,
            auto_switch_percent: 15,
            reopen_interrupted_chats: false,
            retry_quota_chats: false,
            wait_for_tasks: false,
            balance_limits: false,
            mcp_enabled: true,
            diagnostics: false,
        }
    }
}

pub fn load_preferences(root: &Path) -> io::Result<Preferences> {
    match read(&root.join("settings.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Preferences::default()),
        Err(error) => Err(error),
    }
}

pub fn save_preferences(root: &Path, preferences: Preferences) -> io::Result<()> {
    fs::create_dir_all(root)?;
    write_atomic(
        &root.join("settings.json"),
        &serde_json::to_vec(&preferences)?,
    )
}

pub fn load_usage_history(root: &Path) -> io::Result<History> {
    match read(&root.join("usage-history.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(History::default()),
        Err(error) => Err(error),
    }
}

pub fn save_usage_history(root: &Path, history: &History) -> io::Result<()> {
    fs::create_dir_all(root)?;
    write_atomic(
        &root.join("usage-history.json"),
        &serde_json::to_vec(history)?,
    )
}

pub fn directory() -> io::Result<PathBuf> {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("GPTSwap"))
        .ok_or_else(|| {
            io::Error::other(tr(
                "LocalAppData folder not found.",
                "Не найдена папка LocalAppData.",
            ))
        })
}

pub fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    if fs::metadata(path)?.len() > 16 * 1024 * 1024 {
        return Err(io::Error::other(tr(
            "The file is too large.",
            "Файл слишком большой.",
        )));
    }
    fs::read(path)
}

fn decode_vault(path: &Path) -> io::Result<Vec<Account>> {
    let mut data = crypto::dpapi(&read(path)?, false)?;
    let result = serde_json::from_slice(&data).map_err(io::Error::other);
    data.fill(0);
    result
}

pub fn load(root: &Path) -> io::Result<(Vec<Account>, bool)> {
    match decode_vault(&root.join("accounts.dat")) {
        Ok(accounts) => Ok((accounts, false)),
        Err(original) => match decode_vault(&root.join("accounts.previous.dat")) {
            Ok(accounts) => Ok((accounts, true)),
            Err(backup)
                if original.kind() == io::ErrorKind::NotFound
                    && backup.kind() == io::ErrorKind::NotFound =>
            {
                Ok((Vec::new(), false))
            }
            Err(_) => Err(io::Error::other(local_format!(
                "Could not open the account vault: {original}",
                "Не удалось открыть хранилище аккаунтов: {original}"
            ))),
        },
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::other(tr("Enter a file name.", "Укажите имя файла.")))?;
    let mut temp_name = file_name.to_os_string();
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp = path.with_file_name(temp_name);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        let moved = unsafe {
            MoveFileExW(
                wide(temp.as_os_str()).as_ptr(),
                wide(path.as_os_str()).as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub fn save(root: &Path, accounts: &[Account], snapshot: bool) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let path = root.join("accounts.dat");
    let previous = root.join("accounts.previous.dat");
    let mut plain = serde_json::to_vec(accounts)?;
    let protected = crypto::dpapi(&plain, true);
    plain.fill(0);
    let protected = protected?;
    if (snapshot || !previous.exists()) && decode_vault(&path).is_ok() {
        write_atomic(&previous, &read(&path)?)?;
    }
    write_atomic(&path, &protected)?;
    if snapshot && !previous.exists() {
        write_atomic(&previous, &protected)?;
    }
    Ok(())
}

pub fn export(path: &Path, accounts: &[Account], password: &str) -> io::Result<()> {
    if !path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("gptsbackup"))
    {
        return Err(io::Error::other(tr(
            "Use the .gptsbackup extension for backups.",
            "Для резервной копии используйте расширение .gptsbackup.",
        )));
    }
    let mut data = serde_json::to_vec(accounts)?;
    let encrypted = crypto::seal(&data, password);
    data.fill(0);
    write_atomic(path, &encrypted?)
}

pub fn restore(path: &Path, password: &str) -> io::Result<Vec<Account>> {
    let mut data = crypto::unseal(&read(path)?, password)?;
    let result = serde_json::from_slice::<Vec<Account>>(&data).map_err(io::Error::other);
    data.fill(0);
    result?.into_iter().map(validate).collect()
}

pub fn percent_decode(text: &str) -> Option<String> {
    let mut output = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        output.push(if b == b'%' {
            let hi = (bytes.next()? as char).to_digit(16)? as u8;
            let lo = (bytes.next()? as char).to_digit(16)? as u8;
            hi * 16 + lo
        } else {
            b
        });
    }
    String::from_utf8(output).ok()
}

pub fn validate(mut account: Account) -> io::Result<Account> {
    account.email = account.email.trim().into();
    account.label = account.label.trim().into();
    account.thread = account.thread.trim().into();
    let (name, domain) = account.email.split_once('@').unwrap_or_default();
    if name.is_empty()
        || !domain.contains('.')
        || domain.contains('@')
        || account
            .email
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(io::Error::other(tr(
            "Check the email address.",
            "Проверьте адрес электронной почты.",
        )));
    }
    if !account.thread.is_empty()
        && !account
            .thread
            .strip_prefix("codex://threads/")
            .is_some_and(|id| {
                id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
            })
    {
        return Err(io::Error::other(tr(
            "Enter a local chat link like codex://threads/…",
            "Ссылка должна вести в локальный чат codex://threads/…",
        )));
    }
    if let Some(uri) = account.secret.trim().strip_prefix("otpauth://totp/") {
        let query = uri.split_once('?').map_or("", |(_, query)| query);
        let mut secret = None;
        for (key, value) in query.split('&').filter_map(|part| part.split_once('=')) {
            let value = percent_decode(value).unwrap_or_default();
            match key {
                "secret" => secret = Some(value),
                "algorithm" if !value.eq_ignore_ascii_case("sha1") => {
                    return Err(io::Error::other(tr(
                        "TOTP must use SHA-1.",
                        "Поддерживается TOTP с SHA-1.",
                    )));
                }
                "period" if value != "30" => {
                    return Err(io::Error::other(tr(
                        "The TOTP interval must be 30 seconds.",
                        "Период TOTP должен быть 30 секунд.",
                    )));
                }
                "digits" if value != "6" => {
                    return Err(io::Error::other(tr(
                        "The TOTP code must have 6 digits.",
                        "Код TOTP должен состоять из 6 цифр.",
                    )));
                }
                _ => {}
            }
        }
        account.secret = secret.filter(|value| !value.is_empty()).ok_or_else(|| {
            io::Error::other(tr("The link has no TOTP key.", "В ссылке нет ключа TOTP."))
        })?;
    }
    account.secret = account
        .secret
        .split_whitespace()
        .collect::<String>()
        .to_ascii_uppercase();
    if !account.secret.is_empty() {
        crypto::decode_base32(&account.secret)?;
    }
    Ok(account)
}

fn csv_rows(text: &str, separator: char) -> io::Result<Vec<Vec<String>>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut after_quote = false;
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                    after_quote = true;
                }
            } else {
                field.push(ch);
            }
        } else if ch == separator {
            row.push(std::mem::take(&mut field));
            after_quote = false;
        } else if ch == '\n' || ch == '\r' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
            after_quote = false;
        } else if ch == '"' && field.is_empty() && !after_quote {
            quoted = true;
        } else if after_quote {
            if ch != ' ' {
                return Err(io::Error::other(tr(
                    "Invalid quoting in the CSV.",
                    "Некорректные кавычки в CSV.",
                )));
            }
        } else {
            field.push(ch);
        }
    }
    if quoted {
        return Err(io::Error::other(tr(
            "The CSV has an unclosed quote.",
            "В CSV есть незакрытая кавычка.",
        )));
    }
    if !field.is_empty() || !row.is_empty() || after_quote {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

pub fn import_csv(path: &Path) -> io::Result<Vec<Account>> {
    let text = String::from_utf8(read(path)?).map_err(|_| {
        io::Error::other(tr(
            "Save the CSV as UTF-8.",
            "Сохраните CSV в кодировке UTF-8.",
        ))
    })?;
    parse_csv(&text)
}

fn parse_csv(text: &str) -> io::Result<Vec<Account>> {
    let headers = [
        &["email", "e-mail", "mail", "почта"][..],
        &["label", "название"],
        &["password", "pass", "пароль"],
        &[
            "totp",
            "secret",
            "2fa",
            "2farawcode",
            "ключ (2fa)",
            "ключ 2fa",
        ],
    ];
    for separator in [',', ';', '\t'] {
        let Ok(rows) = csv_rows(text, separator) else {
            continue;
        };
        let mut rows = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.iter().any(|s| !s.trim().is_empty()))
            .peekable();
        let Some((_, first)) = rows.peek() else {
            continue;
        };
        let with_header = !(first.len() == 3 && first[0].contains('@'));
        let indexes = if with_header {
            let header: Vec<_> = first
                .iter()
                .map(|field| field.trim().to_lowercase())
                .collect();
            let indexes =
                headers.map(|names| header.iter().position(|h| names.contains(&h.as_str())));
            if indexes[0].is_none() {
                continue;
            }
            rows.next();
            indexes
        } else {
            [Some(0), None, Some(1), Some(2)]
        };
        let mut accounts = Vec::new();
        for (index, row) in rows {
            if !with_header && row.len() != 3 {
                return Err(io::Error::other(local_format!(
                    "Row {}. Expected three columns.",
                    "Строка {}. Ожидается три столбца.",
                    index + 1
                )));
            }
            let [email, label, password, secret] =
                indexes.map(|i| i.and_then(|i| row.get(i)).cloned().unwrap_or_default());
            if [&email, &label, &password, &secret]
                .iter()
                .all(|s| s.trim().is_empty())
            {
                continue;
            }
            accounts.push(
                validate(Account {
                    email,
                    label,
                    password,
                    secret,
                    ..Default::default()
                })
                .map_err(|e| {
                    io::Error::other(local_format!("Row {}. {e}", "Строка {}. {e}", index + 1))
                })?,
            );
        }
        if accounts.is_empty() {
            return Err(io::Error::other(tr(
                "The CSV has no accounts.",
                "В CSV нет аккаунтов.",
            )));
        }
        return Ok(accounts);
    }
    Err(io::Error::other(tr(
        "Expected a CSV with mail;pass;2faRAWcode columns.",
        "Ожидается CSV с колонками mail;pass;2faRAWcode.",
    )))
}

pub fn merge(target: &mut Vec<Account>, accounts: Vec<Account>) {
    for mut account in accounts {
        if let Some(old) = target.iter_mut().find(|a| a.key() == account.key()) {
            if account.label.is_empty() {
                account.label = std::mem::take(&mut old.label);
            }
            if account.password.is_empty() {
                account.password = std::mem::take(&mut old.password);
            }
            if account.secret.is_empty() {
                account.secret = std::mem::take(&mut old.secret);
            }
            if account.thread.is_empty() {
                account.thread = std::mem::take(&mut old.thread);
            }
            account.purchase = account.purchase.or_else(|| old.purchase.take());
            account.codex_usage_ids.append(&mut old.codex_usage_ids);
            account.codex_usage_ids.sort_unstable();
            account.codex_usage_ids.dedup();
            account.disabled = account.disabled.or(old.disabled);
            if old.access.map(|status| status.at) >= account.access.map(|status| status.at) {
                account.access = old.access;
            }
            if old.usage.as_ref().map(|u| u.checked_at)
                >= account.usage.as_ref().map(|u| u.checked_at)
            {
                account.usage = old.usage.take();
            }
            if old.subscription.current().map(|p| p.last)
                >= account.subscription.current().map(|p| p.last)
            {
                let expected = account.subscription.expected_end;
                account.subscription = std::mem::take(&mut old.subscription);
                account.subscription.expected_end = account.subscription.expected_end.or(expected);
            }
            *old = account;
        } else {
            target.push(account);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_previous_task_setting_as_reopen_chats() {
        let old: Preferences = serde_json::from_str(r#"{"resume_tasks":true}"#).unwrap();
        assert!(old.reopen_interrupted_chats);
        assert!(old.mcp_enabled);
        assert!(!Preferences::default().reopen_interrupted_chats);
    }

    #[test]
    fn reads_an_explicitly_disabled_mcp_setting() {
        let prefs: Preferences = serde_json::from_str(r#"{"mcp_enabled":false}"#).unwrap();
        assert!(!prefs.mcp_enabled);
    }

    #[test]
    fn csv_preserves_quoted_values() {
        let rows = csv_rows(
            "\u{feff}Email;Пароль\r\nname@example.test;\"x;y\"\"z\"\r\n",
            ';',
        )
        .unwrap();
        assert_eq!(rows[1], ["name@example.test", "x;y\"z"]);
        assert!(csv_rows("\"broken", ',').is_err());
    }

    #[test]
    fn csv_imports_gptswap_columns_with_or_without_header() {
        let header = "\u{feff}mail;pass;2faRAWcode\r\n";
        let data = "one@example.test;\"password;with separator\";JBSWY3DPEHPK3PXP\r\n";
        for csv in [format!("{header}{data}"), data.to_owned()] {
            let accounts = parse_csv(&csv).unwrap();
            assert_eq!(accounts.len(), 1);
            assert_eq!(accounts[0].email, "one@example.test");
            assert_eq!(accounts[0].password, "password;with separator");
            assert_eq!(accounts[0].secret, "JBSWY3DPEHPK3PXP");
        }
        assert_eq!(
            parse_csv("one@example.test;mail;").unwrap()[0].password,
            "mail"
        );
        assert!(parse_csv("one@example.test;mail;\ntwo@example.test;pass").is_err());
    }

    #[test]
    fn csv_imports_existing_headers_in_any_order() {
        let accounts =
            parse_csv("Название,Ключ (2FA),Email,Пароль\nExample,,one@example.test,pass").unwrap();
        assert_eq!(accounts[0].label, "Example");
        assert_eq!(accounts[0].email, "one@example.test");
        assert_eq!(accounts[0].password, "pass");
    }

    #[test]
    fn importing_existing_credentials_keeps_account_deactivation() {
        let csv = "one@example.test;password;";
        let mut accounts = parse_csv(csv).unwrap();
        accounts[0].observe_access(true, 120);
        let stored = serde_json::to_vec(&accounts).unwrap();
        let mut restored: Vec<Account> = serde_json::from_slice(&stored).unwrap();
        merge(&mut restored, parse_csv(csv).unwrap());
        assert_eq!(restored[0].deactivated_at(), Some(120));
    }

    #[test]
    fn disabled_account_survives_storage_and_csv_reimport() {
        let csv = "one@example.test;password;";
        let mut accounts = parse_csv(csv).unwrap();
        assert!(!accounts[0].is_disabled());
        accounts[0].disabled = Some(true);
        let stored = serde_json::to_vec(&accounts).unwrap();
        let mut restored: Vec<Account> = serde_json::from_slice(&stored).unwrap();
        merge(&mut restored, parse_csv(csv).unwrap());
        assert!(restored[0].is_disabled());
        let mut enabled = parse_csv(csv).unwrap();
        enabled[0].disabled = Some(false);
        merge(&mut restored, enabled);
        assert!(!restored[0].is_disabled());
    }

    #[test]
    fn dpapi_snapshot_recovers_after_invalid_primary() {
        use crate::purchase::{Pair, Purchase, Quote};
        use crate::subscription::{Observation, Plan};
        let root = std::env::temp_dir().join(format!("gptswap-store-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut original = Account {
            email: "example@example.test".to_owned(),
            password: "local test secret".to_owned(),
            ..Default::default()
        };
        let date = "2026-12-16".parse().unwrap();
        original.purchase = Some(Purchase {
            amount: 2450,
            pair: Pair {
                currency: "EUR".into(),
                purchase_day: date,
            },
            quote: Some(Quote {
                rate: 1_072_200_000,
                day: date,
            }),
        });
        original.subscription.expected_end = Some("2026-12-10".parse().unwrap());
        original.subscription.observe(Observation {
            plan: Plan::Plus,
            at: 100,
        });
        original.subscription.observe(Observation {
            plan: Plan::Free,
            at: 200,
        });
        let result = (|| -> io::Result<()> {
            save(&root, &[original], true)?;
            assert!(!load(&root)?.1);
            fs::write(root.join("accounts.dat"), b"invalid")?;
            let (mut accounts, recovered) = load(&root)?;
            assert!(recovered);
            assert_eq!(accounts[0].password, "local test secret");
            let (paid, free) = accounts[0].subscription.last_loss().unwrap();
            assert_eq!((paid.last, free.first), (100, 200));
            assert_eq!(free.expected_end.unwrap().to_string(), "2026-12-10");
            merge(
                &mut accounts,
                vec![Account {
                    email: "example@example.test".into(),
                    ..Default::default()
                }],
            );
            assert_eq!(
                accounts[0].purchase.as_ref().unwrap().usd_cents(),
                Some(2627)
            );
            Ok(())
        })();
        fs::remove_dir_all(root).unwrap();
        result.unwrap();
    }
}
