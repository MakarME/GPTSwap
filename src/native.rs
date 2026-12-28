use crate::diagnostics as log;
use crate::i18n::local_format;
use crate::i18n::tr;
use crate::store::wide;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::Packaging::Appx::GetPackageFamilyName,
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW,
            SetClipboardData,
        },
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        Pipes::CreatePipe,
        RemoteDesktop::ProcessIdToSessionId,
        Threading::*,
    },
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::*},
};
use windows_sys::{
    Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
        REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
        RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    },
    core::w,
};

const RUN_KEY: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_NAME: *const u16 = w!("GPTSwap");

/// Copies a login field while opting out of Windows clipboard history and sync.
pub fn copy_login_field(owner: HWND, text: &str) -> io::Result<()> {
    const UNICODE_TEXT: u32 = 13; // CF_UNICODETEXT

    struct Memory(HGLOBAL);
    impl Memory {
        fn new(data: &[u16]) -> io::Result<Self> {
            let bytes = std::mem::size_of_val(data);
            let memory = Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) });
            if memory.0.is_null() {
                return Err(io::Error::last_os_error());
            }
            let target = unsafe { GlobalLock(memory.0) };
            if target.is_null() {
                return Err(io::Error::last_os_error());
            }
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), target.cast(), bytes);
                GlobalUnlock(memory.0);
            }
            Ok(memory)
        }

        fn publish(mut self, format: u32) -> io::Result<()> {
            if unsafe { SetClipboardData(format, self.0) }.is_null() {
                return Err(io::Error::last_os_error());
            }
            self.0 = null_mut();
            Ok(())
        }
    }
    impl Drop for Memory {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { GlobalFree(self.0) };
            }
        }
    }

    struct Clipboard;
    impl Drop for Clipboard {
        fn drop(&mut self) {
            unsafe { CloseClipboard() };
        }
    }

    let exclude =
        unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    if exclude == 0 {
        return Err(io::Error::last_os_error());
    }
    let exclusion = Memory::new(&[0])?;
    let mut encoded = wide(OsStr::new(text));
    let data = Memory::new(&encoded);
    encoded.fill(0);
    let data = data?;
    ok(unsafe { OpenClipboard(owner) })?;
    let _clipboard = Clipboard;
    ok(unsafe { EmptyClipboard() })?;
    exclusion.publish(exclude)?;
    data.publish(UNICODE_TEXT)
}

pub fn starts_with_windows() -> io::Result<bool> {
    let mut size = 0;
    match unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_NAME,
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut size,
        )
    } {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

pub fn set_start_with_windows(enabled: bool) -> io::Result<()> {
    let mut command = OsString::new();
    if enabled {
        command.push("\"");
        command.push(std::env::current_exe()?);
        command.push("\" --startup");
    }
    let command = wide(&command);
    if enabled && command.len() > 260 {
        return Err(io::Error::other(tr(
            "The GPTSwap path is too long for startup.",
            "Слишком длинный путь к GPTSwap для автозапуска.",
        )));
    }
    let mut key: HKEY = null_mut();
    let opened = unsafe {
        if enabled {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut key,
                null_mut(),
            )
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut key)
        }
    };
    if !enabled && opened == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if opened != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(opened as i32));
    }
    let result = unsafe {
        let result = if enabled {
            RegSetValueExW(
                key,
                RUN_NAME,
                0,
                REG_SZ,
                command.as_ptr().cast(),
                std::mem::size_of_val(command.as_slice()) as u32,
            )
        } else {
            RegDeleteValueW(key, RUN_NAME)
        };
        RegCloseKey(key);
        result
    };
    match result {
        ERROR_SUCCESS => Ok(()),
        ERROR_FILE_NOT_FOUND if !enabled => Ok(()),
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

fn owned(handle: HANDLE) -> OwnedHandle {
    unsafe { OwnedHandle::from_raw_handle(handle) }
}
fn ok(value: i32) -> io::Result<()> {
    if value != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn single_instance() -> io::Result<Option<OwnedHandle>> {
    let (handle, already) = instance_marker()?;
    Ok((!already).then_some(handle))
}

pub fn instance_marker() -> io::Result<(OwnedHandle, bool)> {
    let handle = unsafe { CreateMutexW(null(), 0, wide(OsStr::new(r"Local\GPTSwap")).as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    Ok((owned(handle), already))
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read = null_mut();
    let mut write = null_mut();
    ok(unsafe { CreatePipe(&mut read, &mut write, null(), 0) })?;
    Ok((owned(read), owned(write)))
}

struct Attributes(Vec<usize>);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast());
        }
    }
}

pub struct EdgeProcess {
    process: OwnedHandle,
    job: OwnedHandle,
    startup_log: Option<StartupLog>,
    pub pid: u32,
}

// Drain the pipe even after the handshake, so Edge never blocks on a full stderr.
// Only the first 16 KiB of startup output are retained, in memory, until the handshake.
struct StartupLog {
    buffer: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

fn capture_startup(mut reader: File) -> io::Result<StartupLog> {
    let (finished, done) = mpsc::channel();
    let output = Arc::new(Mutex::new(Vec::new()));
    let buffer = output.clone();
    thread::Builder::new()
        .name("gptswap-edge-stderr".into())
        .spawn(move || {
            let mut chunk = [0u8; 2048];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if Arc::strong_count(&buffer) > 1 {
                    let mut bytes = buffer.lock().unwrap();
                    let remaining = (16usize * 1024).saturating_sub(bytes.len());
                    bytes.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
            let _ = finished.send(());
        })?;
    Ok(StartupLog {
        buffer: output,
        done,
    })
}

fn log_edge_policy() {
    for (scope, hive) in [("machine", HKEY_LOCAL_MACHINE), ("user", HKEY_CURRENT_USER)] {
        let mut value = 0u32;
        let mut size = 4u32;
        let result = unsafe {
            RegGetValueW(
                hive,
                w!("SOFTWARE\\Policies\\Microsoft\\Edge"),
                w!("RemoteDebuggingAllowed"),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&mut value as *mut u32).cast(),
                &mut size,
            )
        };
        match result {
            ERROR_SUCCESS => log::record(format_args!(
                "edge policy scope={scope} RemoteDebuggingAllowed={value}"
            )),
            ERROR_FILE_NOT_FOUND => log::record(format_args!(
                "edge policy scope={scope} RemoteDebuggingAllowed=unset"
            )),
            _ => log::record(format_args!(
                "edge policy scope={scope} read_error={result}"
            )),
        }
    }
}

impl EdgeProcess {
    pub fn start(exe: &Path, cache: &Path) -> io::Result<(Self, File, File)> {
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = owned(job);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        ok(unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        })?;

        let (edge_read, client_write) = pipe()?;
        let (client_read, edge_write) = pipe()?;
        let mut handles = vec![edge_read.as_raw_handle(), edge_write.as_raw_handle()];
        let stderr = if log::enabled() {
            log_edge_policy();
            let (read, write) = pipe()?;
            let null = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("NUL")?;
            handles.push(write.as_raw_handle());
            handles.push(null.as_raw_handle());
            Some((capture_startup(read.into())?, write, null))
        } else {
            None
        };
        for &handle in &handles {
            ok(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
        }

        let mut size = 0;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size);
        }
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut memory = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        ok(unsafe {
            InitializeProcThreadAttributeList(memory.as_mut_ptr().cast(), 2, 0, &mut size)
        })?;
        let mut attributes = Attributes(memory);
        let list = attributes.0.as_mut_ptr().cast();
        let jobs = [job.as_raw_handle()];
        ok(unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                jobs.as_ptr().cast(),
                std::mem::size_of_val(&jobs),
                null_mut(),
                null_mut(),
            )
        })?;
        ok(unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles.as_slice()),
                null_mut(),
                null_mut(),
            )
        })?;
        let mut startup = STARTUPINFOEXW {
            lpAttributeList: list,
            ..Default::default()
        };
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESHOWWINDOW;
        startup.StartupInfo.wShowWindow = SW_HIDE as u16;
        let mut pi = PROCESS_INFORMATION::default();
        let mut line = OsString::from("\"");
        line.push(exe);
        line.push("\" \"--user-data-dir=");
        line.push(cache);
        line.push("\" --no-first-run --lang=en-US --accept-lang=en-US,en --no-default-browser-check --disable-background-mode --no-startup-window --remote-debugging-pipe");
        // A compatibility relaunch loses the inherited DevTools pipe handles.
        line.push(" --edge-skip-compat-layer-relaunch");
        if let Some((_, write, null)) = &stderr {
            startup.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = null.as_raw_handle();
            startup.StartupInfo.hStdOutput = null.as_raw_handle();
            startup.StartupInfo.hStdError = write.as_raw_handle();
            line.push(" --enable-logging=stderr --log-level=1");
        }
        line.push(format!(
            " --remote-debugging-io-pipes={},{}",
            handles[0] as usize, handles[1] as usize
        ));
        ok(unsafe {
            CreateProcessW(
                wide(exe.as_os_str()).as_ptr(),
                wide(&line).as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &startup.StartupInfo,
                &mut pi,
            )
        })?;
        drop(owned(pi.hThread));
        log::record(format_args!(
            "edge started pid={} stderr_capture={} devtools=pipe",
            pi.dwProcessId,
            stderr.is_some()
        ));
        Ok((
            Self {
                process: owned(pi.hProcess),
                job,
                startup_log: stderr.map(|(capture, _, _)| capture),
                pid: pi.dwProcessId,
            },
            client_read.into(),
            client_write.into(),
        ))
    }

    pub fn handshake_complete(&mut self) {
        self.startup_log = None;
    }

    pub fn log_startup_failure(&mut self) {
        if let Some(capture) = self.startup_log.take() {
            let complete = capture
                .done
                .recv_timeout(Duration::from_millis(250))
                .is_ok();
            log::record(format_args!(
                "edge handshake failed stderr_complete={complete}"
            ));
            let bytes = capture.buffer.lock().unwrap();
            log::edge_startup(&bytes);
        }
    }

    pub fn log_state(&self) {
        if !log::enabled() {
            return;
        }
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let result = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
                null_mut(),
            )
        };
        if result != 0 {
            log::record(format_args!(
                "edge job pid={} processes_total={} active={} terminated={}",
                self.pid, info.TotalProcesses, info.ActiveProcesses, info.TotalTerminatedProcesses
            ));
        } else {
            log::error("edge job query", &io::Error::last_os_error());
        }
    }

    pub fn exit_code(&self, wait_ms: u32) -> Option<u32> {
        let handle = self.process.as_raw_handle();
        if unsafe { WaitForSingleObject(handle, wait_ms) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0;
        (unsafe { GetExitCodeProcess(handle, &mut code) } != 0).then_some(code)
    }

    pub fn close(&self, graceful: bool) {
        let handle = self.process.as_raw_handle();
        unsafe {
            if graceful {
                WaitForSingleObject(handle, 1500);
            }
            TerminateJobObject(self.job.as_raw_handle(), 1);
            WaitForSingleObject(handle, 1500);
        }
    }
}

fn windows() -> Vec<(HWND, u32)> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> i32 {
        let windows = unsafe { &mut *(data as *mut Vec<(HWND, u32)>) };
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        windows.push((hwnd, pid));
        1
    }
    let mut entries = Vec::new();
    unsafe {
        EnumWindows(Some(collect), &mut entries as *mut _ as LPARAM);
    }
    entries
}

pub fn edge_visibility(pid: u32, visible: bool) -> Option<HWND> {
    let window = edge_window(pid)?;
    unsafe {
        ShowWindowAsync(window, if visible { SW_RESTORE } else { SW_HIDE });
        if visible {
            SetForegroundWindow(window);
        }
    }
    Some(window)
}

pub fn edge_window_visible(pid: u32) -> Option<bool> {
    edge_window(pid).map(|window| unsafe { IsWindowVisible(window) != 0 })
}

pub fn edge_window_open(window: HWND, pid: u32) -> bool {
    let mut owner = 0;
    (unsafe { GetWindowThreadProcessId(window, &mut owner) }) != 0 && owner == pid
}

fn edge_window(pid: u32) -> Option<HWND> {
    windows()
        .into_iter()
        .find_map(|(window, owner)| (owner == pid && browser_window(window)).then_some(window))
}

fn browser_window(window: HWND) -> bool {
    let mut class = [0u16; 64];
    let len = unsafe { GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) };
    class.get(..len as usize).is_some_and(|units| {
        units
            .iter()
            .copied()
            .eq("Chrome_WidgetWin_1".encode_utf16())
    })
}

pub fn edge_path() -> io::Result<PathBuf> {
    ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|root| PathBuf::from(root).join("Microsoft/Edge/Application/msedge.exe"))
        .find(|file| file.is_file())
        .ok_or_else(|| {
            io::Error::other(tr("Microsoft Edge not found.", "Microsoft Edge не найден."))
        })
}

pub fn codex_path() -> io::Result<PathBuf> {
    let installed = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .and_then(|root| std::fs::read_dir(root.join("OpenAI/Codex/bin")).ok())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|dir| dir.path().join("codex.exe"))
        .filter(|path| path.is_file())
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
    installed
        .or_else(|| {
            std::env::var_os("PATH")
                .into_iter()
                .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                .map(|dir| dir.join("codex.exe"))
                .find(|path| path.is_file())
        })
        .ok_or_else(|| io::Error::other(tr("Codex CLI not found.", "Не найден Codex CLI.")))
}

struct ProcessEntry {
    pid: u32,
    parent: u32,
    name: String,
}

fn process_entries() -> io::Result<Vec<ProcessEntry>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = owned(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    ok(unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) })?;
    let mut entries = Vec::new();
    loop {
        entries.push(ProcessEntry {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(
                &entry.szExeFile[..entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len())],
            )
            .to_ascii_lowercase(),
        });
        if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return if unsafe { GetLastError() } == ERROR_NO_MORE_FILES {
                Ok(entries)
            } else {
                Err(io::Error::last_os_error())
            };
        }
    }
}

fn process_path(handle: HANDLE) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    ok(unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) })?;
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

fn process_image(handle: HANDLE) -> io::Result<String> {
    Ok(process_path(handle)?.to_string_lossy().to_ascii_lowercase())
}

fn is_gptswap_image(path: &Path) -> bool {
    // Older MCP adapters had no shutdown event. Identify their binaries before stopping them.
    const LIMIT: u64 = 32 * 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
        .is_ok()
        && bytes.len() as u64 <= LIMIT
        && bytes.starts_with(b"MZ")
        && [
            b"MakarME/GPTSwap".as_slice(),
            b"GPTSwap-mcp-v1-",
            b"--mcp-host",
        ]
        .into_iter()
        .all(|marker| bytes.windows(marker.len()).any(|part| part == marker))
}

pub fn drain_update_peers(target: &Path) -> io::Result<()> {
    let target = std::fs::canonicalize(target)?;
    let name = target
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let sid = crate::mcp_pipe::user_sid(unsafe { GetCurrentProcess() })?;
    let mut session = 0;
    ok(unsafe { ProcessIdToSessionId(std::process::id(), &mut session) })?;
    let started = Instant::now();
    let mut quiet = None;
    loop {
        let mut running = false;
        for entry in process_entries()?.into_iter().filter(|entry| {
            entry.pid != std::process::id()
                && (entry.name == name
                    || entry.name.starts_with("gptswap")
                    || entry.name == "updater.exe")
        }) {
            let handle = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    entry.pid,
                )
            };
            if handle.is_null() {
                continue;
            }
            let process = owned(handle);
            let mut candidate_session = 0;
            if unsafe { ProcessIdToSessionId(entry.pid, &mut candidate_session) } == 0
                || candidate_session != session
                || crate::mcp_pipe::user_sid(handle).as_deref().ok() != Some(sid.as_str())
            {
                continue;
            }
            let Ok(path) = process_path(handle).and_then(std::fs::canonicalize) else {
                continue;
            };
            if path != target && !is_gptswap_image(&path) {
                continue;
            }
            if unsafe { WaitForSingleObject(handle, 0) } != WAIT_TIMEOUT {
                continue;
            }
            running = true;
            if started.elapsed() >= Duration::from_secs(1) {
                terminate_verified_process(entry.pid, &process)?;
            }
        }
        if running {
            quiet = None;
        } else if quiet.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(200) {
            return Ok(());
        }
        if started.elapsed() >= Duration::from_secs(6) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                tr(
                    "The previous GPTSwap processes did not stop.",
                    "Предыдущие процессы GPTSwap не завершились.",
                ),
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn desktop_package(handle: HANDLE) -> bool {
    let mut family = [0u16; 96];
    let mut len = family.len() as u32;
    if unsafe { GetPackageFamilyName(handle, &mut len, family.as_mut_ptr()) } == ERROR_SUCCESS {
        return String::from_utf16_lossy(&family[..len.saturating_sub(1) as usize])
            .eq_ignore_ascii_case("OpenAI.Codex_2p2nqsd0c76g0");
    }
    false
}

struct DesktopProcess {
    pid: u32,
    handle: OwnedHandle,
    packaged: bool,
}

fn desktop_processes() -> io::Result<Vec<DesktopProcess>> {
    let mut session = 0;
    ok(unsafe { ProcessIdToSessionId(std::process::id(), &mut session) })?;
    let candidates = process_entries()?;
    let mut result = Vec::new();
    let mut codex = Vec::new();
    for entry in candidates
        .iter()
        .filter(|entry| matches!(entry.name.as_str(), "chatgpt.exe" | "codex.exe"))
    {
        let mut candidate_session = 0;
        if unsafe { ProcessIdToSessionId(entry.pid, &mut candidate_session) } == 0
            || candidate_session != session
        {
            continue;
        }
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                entry.pid,
            )
        };
        if handle.is_null() {
            if entry.name == "chatgpt.exe" && unsafe { GetLastError() } != ERROR_INVALID_PARAMETER {
                return Err(io::Error::other(tr(
                    "Windows could not verify the running ChatGPT Desktop.",
                    "Windows не дал проверить запущенный ChatGPT Desktop.",
                )));
            }
            continue;
        }
        let handle = owned(handle);
        let image = process_image(handle.as_raw_handle());
        let packaged = desktop_package(handle.as_raw_handle())
            || image.as_ref().is_ok_and(|path| {
                path.split('\\').any(|part| {
                    part.starts_with("openai.codex_") && part.ends_with("_2p2nqsd0c76g0")
                })
            });
        let process = DesktopProcess {
            pid: entry.pid,
            handle,
            packaged,
        };
        if packaged {
            result.push(process);
        } else if entry.name == "chatgpt.exe"
            && image.is_err()
            && unsafe { WaitForSingleObject(process.handle.as_raw_handle(), 0) } == WAIT_TIMEOUT
        {
            return Err(io::Error::other(tr(
                "Windows could not identify the ChatGPT Desktop instance.",
                "Windows не дал определить экземпляр ChatGPT Desktop.",
            )));
        } else if entry.name == "codex.exe"
            && image.is_ok_and(|path| path.contains("\\openai\\codex\\bin\\"))
        {
            codex.push((entry.parent, process));
        }
    }
    // The app server may run outside WindowsApps. Follow the process tree to distinguish
    // the Desktop-owned server from standalone Codex CLI and GPTSwap's own requests.
    let parents: std::collections::HashMap<_, _> = candidates
        .iter()
        .map(|entry| (entry.pid, entry.parent))
        .collect();
    let leaders: std::collections::HashSet<_> = result.iter().map(|process| process.pid).collect();
    for (parent, process) in codex {
        let mut cursor = parent;
        for _ in 0..64 {
            if leaders.contains(&cursor) {
                result.push(process);
                break;
            }
            let Some(&next) = parents.get(&cursor) else {
                break;
            };
            if next == cursor {
                break;
            }
            cursor = next;
        }
    }
    Ok(result)
}

pub fn desktop_inventory() -> io::Result<(usize, usize)> {
    let processes = desktop_processes()?;
    let count = windows()
        .iter()
        .filter(|(window, pid)| {
            browser_window(*window)
                && unsafe { GetWindow(*window, GW_OWNER) }.is_null()
                && processes.iter().any(|p| p.packaged && p.pid == *pid)
        })
        .count();
    Ok((processes.len(), count))
}

fn terminate_verified_process(pid: u32, process: &OwnedHandle) -> io::Result<()> {
    let verified = process.as_raw_handle();
    if unsafe { WaitForSingleObject(verified, 0) } == WAIT_OBJECT_0 {
        return Ok(());
    }
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    let result = if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        let handle = owned(handle);
        // Never terminate a different process if Windows has reused the PID.
        if unsafe { CompareObjectHandles(verified, handle.as_raw_handle()) } == 0 {
            Err(io::Error::other(tr(
                "The process ID changed.",
                "Идентификатор процесса изменился.",
            )))
        } else {
            ok(unsafe { TerminateProcess(handle.as_raw_handle(), 1) })
        }
    };
    if result.is_err() && unsafe { WaitForSingleObject(verified, 0) } == WAIT_OBJECT_0 {
        return Ok(());
    }
    result
}

fn terminate_desktop() -> io::Result<()> {
    log::record(format_args!("desktop stopping"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut processes: Vec<DesktopProcess> = Vec::new();
    let mut quiet_since = None;
    loop {
        processes.retain(|process|
            unsafe { WaitForSingleObject(process.handle.as_raw_handle(), 0) } != WAIT_OBJECT_0);
        let current = desktop_processes()?;
        if current.is_empty() && processes.is_empty() {
            if quiet_since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(500)
            {
                log::record(format_args!("desktop stopped"));
                return Ok(());
            }
        } else {
            quiet_since = None;
            for process in current {
                if processes.iter().any(|p| {
                    p.pid == process.pid
                        && unsafe {
                            CompareObjectHandles(
                                p.handle.as_raw_handle(),
                                process.handle.as_raw_handle(),
                            )
                        } != 0
                }) {
                    continue;
                }
                log::record(format_args!(
                    "desktop terminate pid={} packaged={}",
                    process.pid, process.packaged
                ));
                terminate_verified_process(process.pid, &process.handle).map_err(|error| {
                    log::error("desktop terminate", &error);
                    io::Error::other(local_format!(
                        "Could not stop the ChatGPT Desktop process (PID {}). {error}",
                        "Не удалось завершить процесс ChatGPT Desktop (PID {}). {error}",
                        process.pid
                    ))
                })?;
                processes.push(process);
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(tr(
                "Windows did not confirm the previous ChatGPT Desktop stopped.",
                "Windows не подтвердил завершение предыдущего ChatGPT Desktop.",
            )));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

pub fn reopen_desktop(chat: &str, after_stop: impl FnOnce() -> Option<String>) -> io::Result<()> {
    let exe = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("Microsoft/WindowsApps/chatgpt-desktop.exe"));
    let default_target = || {
        exe.as_deref()
            .filter(|p| p.is_file())
            .map(Path::as_os_str)
            .ok_or_else(|| {
                io::Error::other(tr(
                    "The ChatGPT Desktop shortcut was not found.",
                    "Не найден ярлык ChatGPT Desktop.",
                ))
            })
    };
    let target = if chat.is_empty() {
        default_target()?
    } else {
        OsStr::new(chat)
    };
    terminate_desktop()?;
    let preferred = after_stop();
    log::record(format_args!(
        "desktop launching preferred_chat={} saved_chat={}",
        preferred.is_some(),
        !chat.is_empty()
    ));
    if !preferred
        .as_deref()
        .is_some_and(|url| open_chat(url).is_ok())
    {
        open_target(target)?;
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if desktop_processes()?.iter().any(|p| p.packaged) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(tr(
                "Windows started ChatGPT Desktop, but its process has not appeared yet.",
                "Windows принял запуск, но ChatGPT Desktop пока не появился.",
            )));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

pub fn open_chat(chat: &str) -> io::Result<()> {
    open_target(OsStr::new(chat))
}

fn open_target(target: &OsStr) -> io::Result<()> {
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            null(),
            wide(target).as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) <= 32 {
        log::record(format_args!(
            "desktop ShellExecuteW failed code={}",
            result as isize
        ));
        return Err(io::Error::other(tr(
            "Could not open ChatGPT Desktop.",
            "Не удалось открыть ChatGPT Desktop.",
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn captures_bounded_edge_startup_output_until_eof() -> io::Result<()> {
        use std::io::Write;
        let (reader, writer) = pipe()?;
        let capture = capture_startup(reader.into())?;
        let mut writer = File::from(writer);
        writer.write_all(b"Remote debugging is disabled by policy\n")?;
        writer.write_all(&[b'x'; 32 * 1024])?;
        drop(writer);
        capture
            .done
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        let bytes = capture.buffer.lock().unwrap();
        assert_eq!(bytes.len(), 16 * 1024);
        assert!(bytes.starts_with(b"Remote debugging is disabled by policy"));
        Ok(())
    }
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };

    #[test]
    fn forcibly_terminates_and_waits_for_verified_process() {
        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, child.id()) };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            panic!("Could not open the test process: {error}");
        }
        let process = owned(handle);
        let mismatch = terminate_verified_process(std::process::id(), &process);
        let stopped = terminate_verified_process(child.id(), &process);
        let state = unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
        if state != WAIT_OBJECT_0 {
            let _ = child.kill();
        }
        let result = child.wait().unwrap();
        assert!(mismatch.is_err());
        assert!(stopped.is_ok());
        assert_eq!(state, WAIT_OBJECT_0);
        assert_eq!(result.code(), Some(1));
        assert!(terminate_verified_process(child.id(), &process).is_ok());
    }
}
