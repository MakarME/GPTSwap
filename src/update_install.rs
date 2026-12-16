use crate::{crypto, native, store::wide};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::null,
    thread,
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
    },
    System::Threading::{
        CreateEventW, EVENT_MODIFY_STATE, OpenEventW, OpenProcess, PROCESS_SYNCHRONIZE, SetEvent,
        WaitForMultipleObjects, WaitForSingleObject,
    },
};

pub const STAGE_PREFIX: &str = ".gptswap-update-";
const HELPER: &str = "updater.exe";
const NEXT: &str = "next.exe";
const BACKUP: &str = "previous.exe";

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Invalid GPTSwap update handoff.",
    )
}

fn stage_name(stage: &Path, target: &Path) -> io::Result<OsString> {
    let name = stage
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(invalid)?;
    if !target.is_absolute()
        || stage.parent() != target.parent()
        || !name
            .strip_prefix(STAGE_PREFIX)
            .is_some_and(|id| id.len() == 48 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(invalid());
    }
    Ok(name.into())
}

fn handle(value: HANDLE) -> io::Result<OwnedHandle> {
    if value.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(value) })
}

fn event(name: &OsStr, phase: &str, create: bool) -> io::Result<OwnedHandle> {
    let mut full_name = OsString::from(r"Local\GPTSwap-");
    full_name.push(name);
    full_name.push(phase);
    let name = wide(&full_name);
    if !create {
        return handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) });
    }
    let value = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let event = handle(value)?;
    if already_exists {
        return Err(invalid());
    }
    Ok(event)
}

fn process(pid: &OsStr) -> io::Result<OwnedHandle> {
    let pid = pid
        .to_str()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|&pid| pid != 0 && pid != std::process::id())
        .ok_or_else(invalid)?;
    handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) })
}

fn wait_ready(signal: &OwnedHandle, child: &Child, timeout: u32) -> io::Result<()> {
    let handles = [signal.as_raw_handle(), child.as_raw_handle()];
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "GPTSwap update timed out.",
        )),
        state if state == WAIT_OBJECT_0 + 1 => {
            Err(io::Error::other("GPTSwap exited before it was ready."))
        }
        _ => Err(io::Error::last_os_error()),
    }
}

fn start(target: &Path, args: &[&OsStr]) -> io::Result<Child> {
    Command::new(target)
        .current_dir(target.parent().ok_or_else(invalid)?)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

pub fn handoff(target: &Path, stage: &Path, sha256: &str) -> io::Result<()> {
    let name = stage_name(stage, target)?;
    let ready = event(&name, "-handoff", true)?;
    let helper = stage.join(HELPER);
    fs::copy(target, &helper)?;
    let pid = std::process::id().to_string();
    let mut child = start(
        &helper,
        &[
            OsStr::new("--apply-update"),
            target.as_os_str(),
            OsStr::new(&pid),
            OsStr::new(sha256),
        ],
    )?;
    let result = wait_ready(&ready, &child, 5_000);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub struct Startup {
    ready: OwnedHandle,
    installer: OwnedHandle,
    stage: PathBuf,
}

impl Startup {
    pub fn open(args: &[OsString]) -> io::Result<Self> {
        let [stage, pid] = args else {
            return Err(invalid());
        };
        let stage = PathBuf::from(stage);
        let name = stage_name(&stage, &env::current_exe()?)?;
        Ok(Self {
            ready: event(&name, "-startup", false)?,
            installer: process(pid)?,
            stage,
        })
    }

    pub fn ready(self) {
        if unsafe { SetEvent(self.ready.as_raw_handle()) } == 0 {
            return;
        }
        thread::spawn(move || {
            if unsafe { WaitForSingleObject(self.installer.as_raw_handle(), 60_000) }
                == WAIT_OBJECT_0
            {
                for name in [HELPER, NEXT, BACKUP] {
                    let _ = fs::remove_file(self.stage.join(name));
                }
                let _ = fs::remove_dir(&self.stage);
            }
        });
    }
}

fn launch(target: &Path, stage: &Path, name: &OsStr) -> io::Result<()> {
    let ready = event(name, "-startup", true)?;
    let pid = std::process::id().to_string();
    let mut child = start(
        target,
        &[
            OsStr::new("--update-launch"),
            stage.as_os_str(),
            OsStr::new(&pid),
        ],
    )?;
    let result = wait_ready(&ready, &child, 20_000);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn verify_next(path: &Path, sha256: &OsStr) -> io::Result<()> {
    const LIMIT: u64 = 32 * 1024 * 1024;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT || sha256 != OsStr::new(&crypto::hex(&crypto::sha256(&bytes)?)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The new GPTSwap executable failed SHA-256 verification.",
        ));
    }
    Ok(())
}

fn restore(previous: &Path, target: &Path) -> io::Result<()> {
    let previous = wide(previous.as_os_str());
    let target = wide(target.as_os_str());
    if unsafe {
        MoveFileExW(
            previous.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn replace(next: &Path, target: &Path) -> io::Result<()> {
    let next = wide(next.as_os_str());
    let target = wide(target.as_os_str());
    if unsafe {
        ReplaceFileW(
            target.as_ptr(),
            next.as_ptr(),
            null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            null(),
            null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn apply(args: &[OsString]) -> io::Result<()> {
    let [target, pid, digest] = args else {
        return Err(invalid());
    };
    let helper = env::current_exe()?;
    if helper.file_name() != Some(OsStr::new(HELPER)) {
        return Err(invalid());
    }
    let stage = helper.parent().ok_or_else(invalid)?;
    let target = Path::new(target);
    let name = stage_name(stage, target)?;
    let parent = process(pid)?;
    let ready = event(&name, "-handoff", false)?;
    let (_guard, running) = native::instance_marker()?;
    if !running || unsafe { SetEvent(ready.as_raw_handle()) } == 0 {
        return Err(invalid());
    }
    match unsafe { WaitForSingleObject(parent.as_raw_handle(), 60_000) } {
        WAIT_OBJECT_0 => {}
        WAIT_TIMEOUT => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "GPTSwap did not exit for the update.",
            ));
        }
        _ => return Err(io::Error::last_os_error()),
    }

    let next = stage.join(NEXT);
    let previous = stage.join(BACKUP);
    let mut backed_up = false;
    let result = (|| {
        verify_next(&next, digest)?;
        fs::copy(target, &previous)?;
        backed_up = true;
        replace(&next, target)?;
        launch(target, stage, &name)
    })();
    if let Err(error) = result {
        if backed_up && let Err(restore_error) = restore(&previous, target) {
            return Err(io::Error::other(format!(
                "{error}\nCould not restore GPTSwap: {restore_error}\nBackup: {}",
                previous.display(),
            )));
        }
        if let Err(restart_error) = launch(target, stage, &name) {
            return Err(io::Error::other(format!(
                "{error}\nCould not restart GPTSwap: {restart_error}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_executable_hash_and_can_restore_the_previous_file() -> io::Result<()> {
        let root = env::temp_dir().join(format!("{STAGE_PREFIX}{}", crypto::lease_id()?));
        fs::create_dir(&root)?;
        let result = (|| {
            let target = root.join("GPTSwap.exe");
            let next = root.join(NEXT);
            let previous = root.join(BACKUP);
            fs::write(&target, b"previous")?;
            fs::write(&next, b"replacement")?;
            let digest = crypto::hex(&crypto::sha256(b"replacement")?);
            assert!(verify_next(&next, OsStr::new("bad digest")).is_err());
            verify_next(&next, OsStr::new(&digest))?;
            fs::copy(&target, &previous)?;
            replace(&next, &target)?;
            assert_eq!(fs::read(&target)?, b"replacement");
            restore(&previous, &target)?;
            assert_eq!(fs::read(&target)?, b"previous");
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
}
