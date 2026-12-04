use serde::{Serialize, de::DeserializeOwned};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_NO_DATA, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, ERROR_PIPE_NOT_CONNECTED,
        HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_ANONYMOUS,
        SECURITY_SQOS_PRESENT,
    },
    System::{
        Pipes::*,
        Threading::{
            GetCurrentProcess, OpenProcess, PROCESS_NAME_NATIVE, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    },
};
pub(super) const TICK: Duration = Duration::from_millis(35);
const FRAME_LIMIT: usize = 4 * 1024 * 1024;
pub(super) fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}
pub(super) fn handle(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
}
fn pipe_name(id: &str) -> String {
    format!(r"\\.\pipe\PCTransfer-Printer-v1-{id}")
}
pub(super) struct Pipe {
    file: File,
    pending: Vec<u8>,
}
impl Pipe {
    pub fn server(id: &str) -> Result<Self, String> {
        // OW grants the creating user access, BA admits an administrator using alternate
        // credentials. No other local user or remote named-pipe client is admitted.
        let dacl = wide("D:P(A;;GA;;;OW)(A;;GA;;;BA)(A;;GA;;;SY)");
        let mut sd = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                dacl.as_ptr(),
                1,
                &mut sd,
                null_mut(),
            )
        } == 0
        {
            return Err(format!("無法設定交接權限：{}", io::Error::last_os_error()));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let h = unsafe {
            CreateNamedPipeW(
                wide(pipe_name(id)).as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 * 1024,
                64 * 1024,
                0,
                &sa,
            )
        };
        let owned = handle(h);
        unsafe { LocalFree(sd) };
        let file = File::from(owned.map_err(|e| format!("無法建立本機交接管道：{e}"))?);
        Ok(Self {
            file,
            pending: vec![],
        })
    }
    pub fn connected_to(&self, expected: u32) -> Result<bool, String> {
        let raw = self.file.as_raw_handle();
        if unsafe { ConnectNamedPipe(raw, null_mut()) } == 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|v| v as u32) {
                Some(ERROR_PIPE_LISTENING) => return Ok(false),
                Some(ERROR_PIPE_CONNECTED) => {}
                _ => return Err(format!("交接連線失敗：{e}")),
            }
        }
        let mut pid = 0;
        if unsafe { GetNamedPipeClientProcessId(raw, &mut pid) } == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_PIPE_NOT_CONNECTED as i32) {
                return Ok(false);
            }
            return Err(format!("無法核對提權子程序：{e}"));
        }
        if pid != expected {
            return Err("連線者與本次 Windows 提權程序不符".into());
        }
        Ok(true)
    }
    pub fn client(id: &str, parent_pid: u32) -> Result<Self, String> {
        // Prevent the lower-privilege server from impersonating this elevated client.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS)
            .open(pipe_name(id))
            .map_err(|e| format!("無法連回原還原視窗：{e}"))?;
        let mut actual = 0;
        if unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut actual) } == 0
            || actual != parent_pid
        {
            return Err("工作程序無法核對原還原視窗的程序身分".into());
        }
        let parent = handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, actual) })
            .map_err(|e| format!("無法核對原程式映像：{e}"))?;
        if image(parent.as_raw_handle())? != image(unsafe { GetCurrentProcess() })? {
            return Err("提權工作程序及控制視窗的可執行檔不相同".into());
        }
        if unsafe { SetNamedPipeHandleState(file.as_raw_handle(), &PIPE_NOWAIT, null(), null()) }
            == 0
        {
            return Err(format!("無法設定本機管道：{}", io::Error::last_os_error()));
        }
        Ok(Self {
            file,
            pending: vec![],
        })
    }
    pub fn send(&self, value: &impl Serialize) -> Result<(), String> {
        let mut b = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        if b.len() > FRAME_LIMIT {
            return Err("交接訊息過長".into());
        }
        b.push(b'\n');
        let mut bytes = b.as_slice();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !bytes.is_empty() {
            if Instant::now() >= deadline {
                return Err("本機交接傳送逾時".into());
            }
            match (&self.file).write(&bytes[..bytes.len().min(16384)]) {
                Ok(0) => thread::sleep(TICK),
                Ok(n) => bytes = &bytes[n..],
                Err(e) => return Err(format!("本機交接中斷：{e}")),
            }
        }
        Ok(())
    }
    pub fn receive<T: DeserializeOwned>(&mut self) -> Result<Option<T>, String> {
        loop {
            if let Some(end) = self.pending.iter().position(|c| *c == b'\n') {
                if end > FRAME_LIMIT {
                    return Err("交接訊息超出長度上限".into());
                }
                let value = serde_json::from_slice(&self.pending[..end])
                    .map_err(|e| format!("無法辨認交接訊息：{e}"))?;
                self.pending.drain(..=end);
                return Ok(Some(value));
            }
            if self.pending.len() > FRAME_LIMIT {
                return Err("交接訊息超出長度上限".into());
            }
            // Rust File::read maps a Windows empty nonblocking pipe to zero.
            // Peek distinguishes an idle live peer from a disconnected endpoint.
            let mut waiting = 0;
            if unsafe {
                PeekNamedPipe(
                    self.file.as_raw_handle(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut waiting,
                    null_mut(),
                )
            } == 0
            {
                return Err(format!("本機交接中斷：{}", io::Error::last_os_error()));
            }
            if waiting == 0 {
                return Ok(None);
            }
            let mut buf = [0u8; 16384];
            match (&self.file).read(&mut buf) {
                Ok(0) => return Err("本機交接已關閉".into()),
                Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA as i32) => return Ok(None),
                Err(e) => return Err(format!("本機交接中斷：{e}")),
            }
        }
    }
}
fn image(process: HANDLE) -> Result<OsString, String> {
    let mut buf = vec![0; 32768];
    let mut n = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_NATIVE, buf.as_mut_ptr(), &mut n) }
        == 0
    {
        return Err(format!(
            "無法取得已啟動程式的核心映像路徑：{}",
            io::Error::last_os_error()
        ));
    }
    Ok(OsString::from_wide(&buf[..n as usize]))
}
