//! Watch Codex rollouts without opening or attaching to any Codex session.
use crate::{
    store,
    token_usage::{Index, Snapshot},
};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::null,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FindCloseChangeNotification, FindFirstChangeNotificationW,
        FindNextChangeNotification,
    },
    System::Threading::{
        CreateEventW, GetCurrentThread, SetEvent, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        WaitForMultipleObjects, WaitForSingleObject,
    },
};

const SETTLE_MS: u32 = 750;
const PROBE_MS: u32 = 1_500;
const RECONCILE_MS: u32 = 30_000;

fn event(manual_reset: bool) -> io::Result<OwnedHandle> {
    let raw = unsafe { CreateEventW(null(), i32::from(manual_reset), 0, null()) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

struct Change(HANDLE);

impl Change {
    fn watch(path: &Path, subtree: bool, filter: u32) -> Option<Self> {
        let path = store::wide(path.as_os_str());
        let handle =
            unsafe { FindFirstChangeNotificationW(path.as_ptr(), i32::from(subtree), filter) };
        (handle != INVALID_HANDLE_VALUE && !handle.is_null()).then(|| Self(handle))
    }

    fn rearm(&self) -> bool {
        unsafe { FindNextChangeNotification(self.0) != 0 }
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        unsafe { FindCloseChangeNotification(self.0) };
    }
}

struct Shared {
    stop: OwnedHandle,
    refresh: OwnedHandle,
    stopping: AtomicBool,
    refreshing: AtomicBool,
    visible: AtomicBool,
    latest: Mutex<Option<Arc<Snapshot>>>,
}

pub struct Monitor {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    pub fn start(root: PathBuf, updated: impl Fn() + Send + 'static) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: event(true)?,
            refresh: event(false)?,
            stopping: AtomicBool::new(false),
            refreshing: AtomicBool::new(true),
            visible: AtomicBool::new(false),
            latest: Mutex::new(None),
        });
        let worker = shared.clone();
        let thread = thread::Builder::new()
            .name("gptswap-tokens".into())
            .spawn(move || watch(&root, &worker, &updated))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn refresh(&self) {
        self.shared.refreshing.store(true, Ordering::Release);
        unsafe { SetEvent(self.shared.refresh.as_raw_handle()) };
    }

    pub fn visible(&self, visible: bool) -> bool {
        let previous = self.shared.visible.swap(visible, Ordering::AcqRel);
        visible && !previous
    }

    pub fn latest(&self) -> (Option<Arc<Snapshot>>, bool) {
        let latest = self
            .shared
            .latest
            .lock()
            .ok()
            .and_then(|snapshot| snapshot.clone());
        (latest, self.shared.refreshing.load(Ordering::Acquire))
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        unsafe { SetEvent(self.shared.stop.as_raw_handle()) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn watch(root: &Path, shared: &Shared, updated: &impl Fn()) {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let mut index = Index::default();
    let dirs = [
        root.to_owned(),
        root.join("sessions"),
        root.join("archived_sessions"),
    ];
    let mut watches: [Option<Change>; 3] = [None, None, None];
    let stop = shared.stop.as_raw_handle();
    let refresh = shared.refresh.as_raw_handle();
    let mut scan = true;
    let mut last_scan = Instant::now();
    loop {
        if shared.stopping.load(Ordering::Acquire) {
            break;
        }
        for (i, watcher) in watches.iter_mut().enumerate() {
            if watcher.is_none() {
                let filter = if i == 0 {
                    FILE_NOTIFY_CHANGE_DIR_NAME
                } else {
                    FILE_NOTIFY_CHANGE_FILE_NAME
                        | FILE_NOTIFY_CHANGE_DIR_NAME
                        | FILE_NOTIFY_CHANGE_SIZE
                        | FILE_NOTIFY_CHANGE_LAST_WRITE
                };
                *watcher = Change::watch(&dirs[i], i != 0, filter);
            }
        }
        if scan {
            let snapshot = index.scan(root, &shared.stopping);
            last_scan = Instant::now();
            let changed = snapshot.is_some();
            if let Some(snapshot) = snapshot
                && let Ok(mut latest) = shared.latest.lock()
            {
                *latest = Some(Arc::new(snapshot));
            }
            let requested = shared.refreshing.swap(false, Ordering::AcqRel);
            if !shared.stopping.load(Ordering::Acquire)
                && shared.visible.load(Ordering::Acquire)
                && (changed || requested)
            {
                updated();
            }
        }

        let mut handles = [
            stop,
            refresh,
            INVALID_HANDLE_VALUE,
            INVALID_HANDLE_VALUE,
            INVALID_HANDLE_VALUE,
        ];
        let mut positions = [0_usize; 3];
        let mut count = 2;
        for (i, watcher) in watches.iter().enumerate() {
            if let Some(watcher) = watcher {
                positions[count - 2] = i;
                handles[count] = watcher.0;
                count += 1;
            }
        }
        let wait = unsafe { WaitForMultipleObjects(count as u32, handles.as_ptr(), 0, PROBE_MS) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if wait == WAIT_TIMEOUT {
            scan = last_scan.elapsed() >= Duration::from_millis(RECONCILE_MS.into())
                || index.live_changed(root, &shared.stopping);
            continue;
        }
        scan = true;
        if wait == WAIT_OBJECT_0 + 1 {
            continue;
        }
        if wait >= WAIT_OBJECT_0 + 2 && wait < WAIT_OBJECT_0 + count as u32 {
            let i = positions[(wait - WAIT_OBJECT_0 - 2) as usize];
            if !watches[i].as_ref().is_some_and(Change::rearm) {
                watches[i] = None;
            }
            if i == 0 {
                // The session directories themselves may have been created, replaced or moved.
                watches[1] = None;
                watches[2] = None;
            }
            // Batch the many writes from one model response. The rearmed handles retain
            // notifications that arrive during this delay and the subsequent scan.
            if unsafe { WaitForSingleObject(stop, SETTLE_MS) } == WAIT_OBJECT_0 {
                break;
            }
        } else {
            // Recover from an invalid directory handle at a bounded rate.
            watches = [None, None, None];
            if unsafe { WaitForSingleObject(stop, RECONCILE_MS) } == WAIT_OBJECT_0 {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        sync::mpsc,
        time::{Duration, Instant},
    };

    fn wait_for_total(monitor: &Monitor, total: u64) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if monitor.latest().0.as_ref().is_some_and(|snapshot| {
                snapshot.rows.iter().map(|r| r.tokens.total()).sum::<u64>() == total
            }) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(25));
        }
        Err(io::Error::other(
            "Token monitor did not observe the append within five seconds",
        ))
    }

    #[test]
    fn collects_in_background_and_notifies_an_open_view() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "gptswap-token-watch-{}",
            crate::crypto::lease_id()?
        ));
        let path = root.join("sessions/rollout-test.jsonl");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::create_dir_all(root.join("archived_sessions"))?;
        fs::write(
            &path,
            concat!(
                r#"{"timestamp":"2026-12-24T10:00:00Z","type":"session_meta","payload":{"id":"a","model_provider":"openai"}}"#,
                "\n",
                r#"{"timestamp":"2026-12-24T10:00:01Z","type":"turn_context","payload":{"turn_id":"t","model":"gpt-6.2-sol","effort":"high"}}"#,
                "\n"
            ),
        )?;
        let (tx, rx) = mpsc::channel();
        let monitor = Monitor::start(root.clone(), move || {
            let _ = tx.send(());
        })?;
        wait_for_total(&monitor, 0)?;
        let mut file = fs::OpenOptions::new().append(true).open(&path)?;
        writeln!(
            file,
            "{}",
            r#"{"timestamp":"2026-12-24T10:00:02Z","type":"token_usage_record","payload":{"response_id":"one","thread_id":"a","turn_id":"t","usage":{"input_tokens":1000,"output_tokens":100}}}"#
        )?;
        file.flush()?;
        wait_for_total(&monitor, 1100)?;
        assert!(rx.try_recv().is_err());
        assert!(monitor.visible(true));
        writeln!(
            file,
            "{}",
            r#"{"timestamp":"2026-12-24T10:00:03Z","type":"token_usage_record","payload":{"response_id":"two","thread_id":"a","turn_id":"t","usage":{"input_tokens":2000,"output_tokens":200}}}"#
        )?;
        file.flush()?;
        wait_for_total(&monitor, 3300)?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        drop(file);
        drop(monitor);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
