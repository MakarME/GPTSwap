use crate::store::wide;
use serde_json::Value;
use std::{
    ffi::{OsStr, c_void},
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::Arc,
    thread::{self, JoinHandle},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::*,
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{
            CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, SetEvent, WaitForMultipleObjects,
        },
    },
};

pub const MAX_MESSAGE: usize = 256 * 1024;

fn handle(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

pub(crate) fn user_sid(process: HANDLE) -> io::Result<String> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = handle(token)?;
    let mut length = 0;
    unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut length) };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut user = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut sid = null_mut();
    if unsafe { ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    let _allocation = Local(sid.cast());
    let length = (0..).take_while(|&at| unsafe { *sid.add(at) != 0 }).count();
    Ok(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(sid, length)
    }))
}

pub struct Endpoint {
    name: Vec<u16>,
    sid: String,
    session: u32,
}

impl Endpoint {
    pub fn current() -> io::Result<Self> {
        let sid = user_sid(unsafe { GetCurrentProcess() })?;
        let mut session = 0;
        if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            name: wide(OsStr::new(&format!(
                r"\\.\pipe\GPTSwap-mcp-v1-{sid}-{session}"
            ))),
            sid,
            session,
        })
    }

    pub(crate) fn update_signal(&self) -> io::Result<OwnedHandle> {
        let name = wide(OsStr::new(&format!(
            r"Local\GPTSwap-update-{}-{}",
            self.sid, self.session
        )));
        handle(unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) })
    }

    pub fn call(&self, request: &Value) -> io::Result<Value> {
        let request = serde_json::to_vec(request)?;
        if request.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "GPTSwap request too large",
            ));
        }
        let open = || {
            handle(unsafe {
                CreateFileW(
                    self.name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            })
        };
        let pipe = match open() {
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                if unsafe { WaitNamedPipeW(self.name.as_ptr(), 3000) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                open()?
            }
            result => result?,
        };
        let pipe = pipe.as_raw_handle();
        let mut pid = 0;
        let mut session = 0;
        if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) } == 0
            || unsafe { ProcessIdToSessionId(pid, &mut session) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let server = handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
        if session != self.session || user_sid(server.as_raw_handle())? != self.sid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "GPTSwap pipe belongs to another Windows session",
            ));
        }
        if unsafe { SetNamedPipeHandleState(pipe, &PIPE_READMODE_MESSAGE, null(), null()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let stop = handle(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let completed = handle(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let mut response = vec![0u8; MAX_MESSAGE];
        let read = overlapped(
            pipe,
            stop.as_raw_handle(),
            completed.as_raw_handle(),
            5000,
            |op, len| unsafe {
                TransactNamedPipe(
                    pipe,
                    request.as_ptr().cast(),
                    request.len() as u32,
                    response.as_mut_ptr().cast(),
                    response.len() as u32,
                    len,
                    op,
                )
            },
        )?;
        serde_json::from_slice(&response[..read as usize]).map_err(io::Error::other)
    }

    fn listen(&self) -> io::Result<OwnedHandle> {
        // A private local pipe for this Windows user and interactive session.
        let sddl = wide(OsStr::new(&format!("D:P(A;;GA;;;{})", self.sid)));
        let mut descriptor = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let descriptor = Local(descriptor);
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        handle(unsafe {
            CreateNamedPipeW(
                self.name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                MAX_MESSAGE as u32,
                MAX_MESSAGE as u32,
                2000,
                &attrs,
            )
        })
    }
}

pub struct Listener {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub fn start(
        endpoint: &Endpoint,
        request: impl FnMut(Value) -> Value + Send + 'static,
    ) -> io::Result<Self> {
        let pipe = endpoint.listen()?;
        let stop = Arc::new(handle(unsafe { CreateEventW(null(), 1, 0, null()) })?);
        let completed = handle(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let signal = stop.clone();
        let thread = thread::Builder::new()
            .name("gptswap-mcp".into())
            .spawn(move || {
                serve(pipe, &signal, &completed, request);
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        unsafe { SetEvent(self.stop.as_raw_handle()) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(
    pipe: OwnedHandle,
    stop: &OwnedHandle,
    completed: &OwnedHandle,
    mut request: impl FnMut(Value) -> Value,
) {
    let pipe = pipe.as_raw_handle();
    let stop = stop.as_raw_handle();
    let completed = completed.as_raw_handle();
    let mut buffer = vec![0u8; MAX_MESSAGE];
    loop {
        let connected = overlapped(pipe, stop, completed, INFINITE, |op, _| unsafe {
            ConnectNamedPipe(pipe, op)
        });
        if let Err(error) = connected
            && error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
        {
            return;
        }
        let read = overlapped(pipe, stop, completed, 2000, |op, len| unsafe {
            ReadFile(pipe, buffer.as_mut_ptr(), buffer.len() as u32, len, op)
        });
        if let Ok(read) = read
            && let Ok(value) = serde_json::from_slice(&buffer[..read as usize])
        {
            let response = serde_json::to_vec(&request(value)).unwrap_or_default();
            if response.len() <= MAX_MESSAGE {
                let _ = overlapped(pipe, stop, completed, 2000, |op, len| unsafe {
                    WriteFile(pipe, response.as_ptr(), response.len() as u32, len, op)
                });
                // The client closes its handle after reading the reply. Unlike flushing
                // indefinitely, this waits only briefly if a client abandons the transaction.
                let _ = overlapped(pipe, stop, completed, 2000, |op, len| unsafe {
                    ReadFile(pipe, buffer.as_mut_ptr(), 1, len, op)
                });
            }
        }
        unsafe { DisconnectNamedPipe(pipe) };
        if unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(stop, 0) }
            == WAIT_OBJECT_0
        {
            return;
        }
    }
}

fn overlapped(
    pipe: HANDLE,
    stop: HANDLE,
    event: HANDLE,
    timeout: u32,
    start: impl FnOnce(*mut OVERLAPPED, *mut u32) -> i32,
) -> io::Result<u32> {
    unsafe { ResetEvent(event) };
    let mut operation = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut size = 0;
    if start(&mut operation, &mut size) != 0 {
        return Ok(size);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
        return Err(err);
    }
    let wait = unsafe { WaitForMultipleObjects(2, [stop, event].as_ptr(), 0, timeout) };
    if wait != WAIT_OBJECT_0 + 1 {
        unsafe {
            CancelIoEx(pipe, &operation);
            // Windows can still use the stack OVERLAPPED and buffer until cancellation completes.
            GetOverlappedResult(pipe, &operation, &mut size, 1);
        }
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "GPTSwap pipe operation timed out",
        ));
    }
    if unsafe { GetOverlappedResult(pipe, &operation, &mut size, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn local_pipe_round_trips_two_clients_and_stops() -> io::Result<()> {
        let mut endpoint = Endpoint::current()?;
        endpoint.name.pop();
        endpoint.name.extend(wide(OsStr::new(&format!(
            "-test-{}",
            crate::crypto::lease_id()?
        ))));
        let listener = Listener::start(&endpoint, |request| json!({"received":request["number"]}))?;
        thread::scope(|scope| {
            let one = scope.spawn(|| endpoint.call(&json!({"number":1})));
            let two = scope.spawn(|| endpoint.call(&json!({"number":2})));
            assert_eq!(one.join().unwrap()?["received"], 1);
            assert_eq!(two.join().unwrap()?["received"], 2);
            Ok::<_, io::Error>(())
        })?;
        drop(listener);
        assert!(endpoint.call(&json!({})).is_err());
        Ok(())
    }
}
