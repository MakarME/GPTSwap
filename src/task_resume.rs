use crate::i18n::tr;
use crate::native;
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION},
    System::Threading::CREATE_NO_WINDOW,
};

const CONTINUE: [&str; 2] = ["Continue", "Продолжи"];
pub const RECENT_QUOTA_SECONDS: u64 = 15 * 60;
const ACTIVE: &[u8] = b"
SELECT t.thread_id, t.turn_id, t.status, t.error_json
FROM thread_turns t JOIN metadata.threads s ON s.id = t.thread_id
WHERE (t.status IN ('inProgress', 'interrupted')
    OR (?1 > 0 AND t.status = 'failed'
        AND t.completed_at BETWEEN ?1 AND CAST(strftime('%s', 'now') AS INTEGER)))
  AND s.archived = 0
  AND s.source = 'vscode' AND s.originator = 'Codex Desktop'
  AND NOT EXISTS (
    SELECT 1 FROM thread_turns newer WHERE newer.thread_id = t.thread_id
      AND newer.rollout_ordinal > t.rollout_ordinal
  )
ORDER BY t.started_at DESC\0";

#[link(name = "winsqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        name: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        callback: *mut c_void,
        data: *mut c_void,
        message: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        len: c_int,
        statement: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(statement: *mut c_void) -> c_int;
    fn sqlite3_bind_int64(statement: *mut c_void, index: c_int, value: i64) -> c_int;
    fn sqlite3_column_text(statement: *mut c_void, column: c_int) -> *const c_char;
    fn sqlite3_finalize(statement: *mut c_void) -> c_int;
}

struct Database(*mut c_void);

impl Database {
    fn open(path: &Path) -> io::Result<Self> {
        let filename = CString::new(readonly_uri(path)).map_err(|_| database_error())?;
        let mut db = Self(null_mut());
        if unsafe { sqlite3_open_v2(filename.as_ptr(), &mut db.0, 0x01 | 0x40, null()) } != 0 {
            return Err(database_error());
        }
        Ok(db)
    }

    fn query(&self, sql: &CStr) -> io::Result<Statement<'_>> {
        let mut raw = null_mut();
        if unsafe { sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut raw, null_mut()) } != 0 {
            return Err(database_error());
        }
        Ok(Statement { raw, _db: self })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { sqlite3_close(self.0) };
        }
    }
}

struct Statement<'a> {
    raw: *mut c_void,
    _db: &'a Database,
}

impl Statement<'_> {
    fn step(&mut self) -> io::Result<bool> {
        match unsafe { sqlite3_step(self.raw) } {
            100 => Ok(true),
            101 => Ok(false),
            _ => Err(database_error()),
        }
    }

    fn text(&self, column: c_int) -> String {
        let value = unsafe { sqlite3_column_text(self.raw, column) };
        if value.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(value) }
                .to_string_lossy()
                .into_owned()
        }
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe { sqlite3_finalize(self.raw) };
    }
}

fn database_error() -> io::Error {
    io::Error::other(tr(
        "Could not read local Codex tasks.",
        "Не удалось прочитать состояние локальных задач Codex.",
    ))
}

fn readonly_uri(path: &Path) -> String {
    use std::fmt::Write;
    let mut uri = String::from("file:///");
    for byte in path.to_string_lossy().replace('\\', "/").bytes() {
        if byte.is_ascii_alphanumeric() || b"/:-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?mode=ro");
    uri
}

#[derive(PartialEq, Eq)]
pub struct Task {
    thread: String,
    turn: String,
    status: String,
    quota_failure: bool,
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn usage_limit_failure(json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .is_ok_and(|error| error["codexErrorInfo"] == "usageLimitExceeded")
}

fn read_tasks(root: &Path, quota_since: Option<u64>) -> io::Result<Vec<Task>> {
    let db = Database::open(&root.join("thread_history_1.sqlite"))?;
    let attach = CString::new(format!(
        "ATTACH DATABASE '{}' AS metadata",
        readonly_uri(&root.join("state_5.sqlite"))
    ))
    .map_err(|_| database_error())?;
    if unsafe { sqlite3_exec(db.0, attach.as_ptr(), null_mut(), null_mut(), null_mut()) } != 0 {
        return Err(database_error());
    }
    let mut query = db.query(CStr::from_bytes_with_nul(ACTIVE).expect("SQL literal"))?;
    if unsafe { sqlite3_bind_int64(query.raw, 1, quota_since.unwrap_or(0) as i64) } != 0 {
        return Err(database_error());
    }
    let mut tasks = Vec::new();
    while query.step()? {
        let thread = query.text(0);
        let status = query.text(2);
        let quota_failure = status == "failed" && usage_limit_failure(&query.text(3));
        if valid_id(&thread) && (status != "failed" || quota_failure) {
            tasks.push(Task {
                thread,
                turn: query.text(1),
                status,
                quota_failure,
            });
        }
    }
    Ok(tasks)
}

pub(crate) fn home() -> io::Result<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|path| PathBuf::from(path).join(".codex")))
        .ok_or_else(database_error)
}

fn owns_thread(root: &Path, id: &str) -> bool {
    use std::fs::TryLockError;
    let path = root.join("thread-writer-locks").join(format!("{id}.lock"));
    match File::open(path) {
        Ok(file) => matches!(file.try_lock(), Err(TryLockError::WouldBlock)),
        Err(error) => error.raw_os_error().is_some_and(|code| {
            code == ERROR_SHARING_VIOLATION as i32 || code == ERROR_LOCK_VIOLATION as i32
        }),
    }
}

pub fn active() -> io::Result<Vec<Task>> {
    before_switch(true, None)
}

pub fn before_switch(resume_running: bool, quota_since: Option<u64>) -> io::Result<Vec<Task>> {
    let root = home()?;
    Ok(read_tasks(&root, quota_since)?
        .into_iter()
        .filter(|task| {
            task.quota_failure
                || (resume_running
                    && task.status == "inProgress"
                    && owns_thread(&root, &task.thread))
        })
        .collect())
}

pub fn interrupted_chats(tasks: &[Task], quota_since: Option<u64>) -> io::Result<Vec<Chat>> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    Ok(chats_to_reopen(tasks, &read_tasks(&home()?, quota_since)?))
}

fn chats_to_reopen(before: &[Task], after: &[Task]) -> Vec<Chat> {
    before
        .iter()
        .filter_map(|task| {
            after
                .iter()
                .find(|latest| latest.thread == task.thread && latest.turn == task.turn)
                .map(|latest| Chat {
                    id: task.thread.clone(),
                    previous_turn: task.turn.clone(),
                    // Codex resumes a killed in-progress turn and drains its queue.
                    // A recorded interruption leaves that queue paused.
                    can_continue: latest.status == "inProgress" || latest.quota_failure,
                    queued: None,
                })
        })
        .collect()
}

pub struct Chat {
    id: String,
    previous_turn: String,
    can_continue: bool,
    queued: Option<String>,
}

impl Chat {
    pub fn url(&self) -> String {
        format!("codex://threads/{}", self.id)
    }

    pub fn queue_continuation(&mut self) -> io::Result<()> {
        if !self.can_continue {
            return Ok(());
        }
        let root = home()?;
        self.queued = pending_continuation(&root, &self.id)?;
        if self.queued.is_some() {
            return Ok(());
        }
        let mut child = Command::new(native::codex_path()?)
            .env("CODEX_HOME", &root)
            .args([
                "queue",
                "--thread",
                &self.id,
                "--message",
                crate::i18n::tr(CONTINUE[0], CONTINUE[1]),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::other(tr(
                        "Codex did not confirm the queued message.",
                        "Codex не подтвердил запись в очередь.",
                    )));
                }
            }
        };
        if !exit.success() {
            return Err(io::Error::other(tr(
                "Codex did not accept the chat message.",
                "Codex не принял сообщение для чата.",
            )));
        }
        self.queued = pending_continuation(&root, &self.id)?;
        Ok(())
    }

    pub fn was_queued(&self) -> bool {
        self.queued.is_some()
    }

    pub fn wait_until_dispatched(&self, timeout: Duration) -> bool {
        let (Some(client_id), Ok(root)) = (&self.queued, home()) else {
            return false;
        };
        if !valid_id(&self.previous_turn) {
            return false;
        }
        let sql = CString::new(format!(
            "SELECT i.item_json FROM thread_turns old JOIN thread_turns t ON t.thread_id = old.thread_id
             JOIN thread_items i ON i.thread_id = t.thread_id AND i.turn_id = t.turn_id
             WHERE old.thread_id = '{}' AND old.turn_id = '{}'
               AND t.rollout_ordinal > old.rollout_ordinal AND i.item_type = 'userMessage'",
            self.id, self.previous_turn
        )).expect("validated thread and turn IDs");
        let history = root.join("thread_history_1.sqlite");
        let find_message = || -> io::Result<bool> {
            let db = Database::open(&history)?;
            let mut query = db.query(&sql)?;
            while query.step()? {
                if serde_json::from_str::<serde_json::Value>(&query.text(0))
                    .is_ok_and(|item| item["clientId"].as_str() == Some(client_id.as_str()))
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let deadline = Instant::now() + timeout;
        loop {
            if find_message().unwrap_or(false) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(150));
        }
    }

    pub fn wait_until_loaded(&self, timeout: Duration) -> bool {
        let Ok(root) = home() else { return false };
        let deadline = Instant::now() + timeout;
        loop {
            if owns_thread(&root, &self.id) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn pending_continuation(root: &Path, thread_id: &str) -> io::Result<Option<String>> {
    let file = root.join("queue_1.sqlite");
    if !file.try_exists()? {
        return Ok(None);
    }
    let sql = CString::new(format!(
        "SELECT payload_json FROM queued_items WHERE thread_id = '{thread_id}' ORDER BY queue_order"
    ))
    .expect("validated thread ID");
    let db = Database::open(&file)?;
    let mut query = db.query(&sql)?;
    while query.step()? {
        if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&query.text(0))
            && payload
                .pointer("/UserInput/content")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|items| {
                    items.len() == 1
                        && items[0]["text"]
                            .as_str()
                            .is_some_and(|text| CONTINUE.contains(&text))
                })
            && let Some(client_id) = payload
                .pointer("/UserInput/client_id")
                .and_then(serde_json::Value::as_str)
            && valid_id(client_id)
        {
            return Ok(Some(client_id.to_owned()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn selects_only_recent_latest_quota_failures_and_identical_turns() -> io::Result<()> {
        fn fixture(path: &Path, sql: &str) -> io::Result<()> {
            let uri = readonly_uri(path).replace("?mode=ro", "?mode=rwc");
            let uri = CString::new(uri).unwrap();
            let mut db = Database(null_mut());
            let query = CString::new(sql).unwrap();
            if unsafe { sqlite3_open_v2(uri.as_ptr(), &mut db.0, 0x46, null()) } != 0
                || unsafe { sqlite3_exec(db.0, query.as_ptr(), null_mut(), null_mut(), null_mut()) }
                    != 0
            {
                return Err(database_error());
            }
            Ok(())
        }

        let root =
            std::env::temp_dir().join(format!("gptswap-quota-test-{}", crate::crypto::lease_id()?));
        fs::create_dir(&root)?;
        let test = (|| {
            let active = "00000000-0000-0000-0000-000000000001";
            let old = "00000000-0000-0000-0000-000000000002";
            let other = "00000000-0000-0000-0000-000000000003";
            let newer = "00000000-0000-0000-0000-000000000004";
            let now = crate::model::now();
            fixture(
                &root.join("state_5.sqlite"),
                &format!(
                    "CREATE TABLE threads(id TEXT, archived INTEGER, source TEXT, originator TEXT);
                 INSERT INTO threads VALUES
                 ('{active}',0,'vscode','Codex Desktop'), ('{old}',0,'vscode','Codex Desktop'),
                 ('{other}',0,'vscode','Codex Desktop'), ('{newer}',0,'vscode','Codex Desktop');"
                ),
            )?;
            let quota = r#"{"codexErrorInfo":"usageLimitExceeded"}"#;
            let overloaded = r#"{"codexErrorInfo":"serverOverloaded"}"#;
            fixture(&root.join("thread_history_1.sqlite"), &format!(
                "CREATE TABLE thread_turns(thread_id,turn_id,status,error_json,rollout_ordinal,started_at,completed_at);
                 INSERT INTO thread_turns VALUES
                 ('{active}','recent','failed','{quota}',1,0,{now}),
                 ('{old}','old','failed','{quota}',1,0,{}),
                 ('{other}','other','failed','{overloaded}',1,0,{now}),
                 ('{newer}','quota','failed','{quota}',1,0,{now}),
                 ('{newer}','completed','completed',NULL,2,0,{now});",
                now - RECENT_QUOTA_SECONDS - 1
            ))?;
            assert!(read_tasks(&root, None)?.is_empty());
            let tasks = read_tasks(&root, Some(now - RECENT_QUOTA_SECONDS))?;
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].thread, active);
            assert!(chats_to_reopen(&tasks, &tasks)[0].can_continue);
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        test
    }

    #[test]
    fn reopens_only_the_same_unfinished_turns() {
        let task = |id: u8, turn: &str, status: &str| Task {
            thread: format!("00000000-0000-0000-0000-{id:012}"),
            turn: turn.into(),
            status: status.into(),
            quota_failure: false,
        };
        let before = [
            task(1, "a", "inProgress"),
            task(2, "b", "inProgress"),
            task(3, "c", "inProgress"),
        ];
        let after = [
            task(1, "a", "interrupted"),
            task(3, "new-turn", "inProgress"),
            task(4, "d", "interrupted"),
        ];
        let urls: Vec<_> = chats_to_reopen(&before, &after)
            .iter()
            .map(Chat::url)
            .collect();
        assert_eq!(
            urls,
            ["codex://threads/00000000-0000-0000-0000-000000000001"]
        );
    }

    #[test]
    fn queues_only_turns_that_still_look_running_after_the_kill() {
        let before = Task {
            thread: "01234567-0123-0123-0123-012345678901".into(),
            turn: "01834567-0123-0123-0123-012345678901".into(),
            status: "inProgress".into(),
            quota_failure: false,
        };
        let after = Task {
            thread: before.thread.clone(),
            turn: before.turn.clone(),
            status: "interrupted".into(),
            quota_failure: false,
        };
        assert!(
            chats_to_reopen(std::slice::from_ref(&before), std::slice::from_ref(&before))[0]
                .can_continue
        );
        assert!(!chats_to_reopen(&[before], &[after])[0].can_continue);
    }

    #[test]
    fn only_held_thread_locks_report_live_tasks() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("gptswap-lock-test-{}", std::process::id()));
        let dir = root.join("thread-writer-locks");
        fs::create_dir_all(&dir)?;
        let id = "01234567-0123-0123-0123-012345678901";
        let path = dir.join(format!("{id}.lock"));
        let file = File::create(&path)?;
        file.lock()?;
        assert!(owns_thread(&root, id));
        file.unlock()?;
        assert!(!owns_thread(&root, id));
        drop(file);
        fs::remove_file(path)?;
        fs::remove_dir(dir)?;
        fs::remove_dir(root)?;
        Ok(())
    }
}
