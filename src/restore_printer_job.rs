//! A single-use UAC operation. The original UI retains the operator's token and
//! passes only the existing backup location and the checked printer names.
#[path = "restore_printer_job/pipe.rs"]
mod pipe;
use pc_transfer::RestoreCompletion;
use pipe::{Pipe, TICK, handle, wide};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io,
    os::windows::io::{AsRawHandle, OwnedHandle},
    path::{Component, Path, PathBuf, Prefix},
    process::ExitCode,
    ptr::null,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        Threading::{GetExitCodeProcess, GetProcessId, WaitForSingleObject},
    },
    UI::{
        Shell::{
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            ShellExecuteExW,
        },
        WindowsAndMessaging::SW_HIDE,
    },
};

const MODE: &str = "--restore-printer-worker";
const START_TIMEOUT: Duration = Duration::from_secs(40);
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Request {
    Start {
        package: PathBuf,
        names: Vec<String>,
    },
    Cancel,
    Ack,
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Ready,
    Progress(String),
    Heartbeat,
    Done { complete: bool, message: String },
    Failed(String),
}

fn validate(package: &Path, names: &[String]) -> Result<(), String> {
    let mut parts = package.components();
    if !package.is_absolute()
        || !matches!(parts.next(),Some(Component::Prefix(p)) if matches!(
        p.kind(),Prefix::Disk(_)|Prefix::UNC(_,_)|Prefix::VerbatimDisk(_)|Prefix::VerbatimUNC(_,_)))
    {
        return Err("請以本機磁碟或 UNC 絕對路徑選擇備份資料夾".into());
    }
    for p in parts {
        match p {
            Component::RootDir => {}
            Component::Normal(n)
                if n.to_str().is_some_and(|s| {
                    !s.is_empty()
                        && !s.ends_with(['.', ' '])
                        && !s.contains([':', '*', '?', '<', '>', '|', '"'])
                        && !s.chars().any(char::is_control)
                }) => {}
            _ => return Err("印表機來源路徑含有無法辨認的元件".into()),
        }
    }
    if names.is_empty()
        || names.len() > 512
        || names.iter().any(|s| {
            s.trim().is_empty() || s.encode_utf16().count() > 512 || s.chars().any(char::is_control)
        })
    {
        return Err("選取的印表機名稱或數量無效".into());
    }
    Ok(())
}
fn valid_token(id: &str) -> bool {
    id.len() == 48 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
fn launch(id: &str) -> Result<OwnedHandle, String> {
    let app = wide(std::env::current_exe().map_err(|e| e.to_string())?);
    let verb = wide("runas");
    let args = wide(format!("{MODE} {} {id}", std::process::id()));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: app.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_HIDE,
        ..unsafe { std::mem::zeroed() }
    };
    let hr = unsafe {
        CoInitializeEx(
            null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if hr < 0 {
        return Err(format!("無法初始化 Windows 授權視窗（{hr:#010x}）"));
    }
    let launched = unsafe { ShellExecuteExW(&mut info) } != 0;
    let err = io::Error::last_os_error();
    unsafe { CoUninitialize() };
    if !launched {
        return Err(if err.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            "已取消 Windows 印表機管理員授權".into()
        } else {
            format!("無法啟動印表機管理員授權：{err}")
        });
    }
    handle(info.hProcess)
        .map_err(|_| "Windows 沒有提供本次工作程序控制代碼；未傳送印表機要求".into())
}
fn exited(process: &OwnedHandle, ms: u32) -> Result<bool, String> {
    match unsafe { WaitForSingleObject(process.as_raw_handle(), ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(format!(
            "無法確認工作程序是否已結束：{}",
            io::Error::last_os_error()
        )),
    }
}
fn elapsed(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("印表機程序交接逾時".into())
    } else {
        Ok(())
    }
}
fn exchange(
    pipe: &mut Pipe,
    child: &OwnedHandle,
    package: &Path,
    names: &[String],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    let pid = unsafe { GetProcessId(child.as_raw_handle()) };
    if pid == 0 {
        return Err(format!(
            "無法核對 Windows 啟動的程序：{}",
            io::Error::last_os_error()
        ));
    }
    let deadline = Instant::now() + START_TIMEOUT;
    while !pipe.connected_to(pid)? {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消，未傳送印表機要求".into());
        }
        if exited(child, 0)? {
            return Err("管理員工作程序在交接前已結束".into());
        }
        elapsed(deadline)?;
        thread::sleep(TICK)
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消，未傳送印表機要求".into());
        }
        match pipe.receive::<Reply>()? {
            Some(Reply::Ready) => break,
            Some(_) => return Err("交接順序錯誤".into()),
            None => {
                elapsed(deadline)?;
                thread::sleep(TICK)
            }
        }
    }
    pipe.send(&Request::Start {
        package: package.to_path_buf(),
        names: names.to_vec(),
    })?;
    let mut stopped = false;
    let mut activity = Instant::now();
    loop {
        if !stopped && cancel.load(Ordering::Relaxed) {
            pipe.send(&Request::Cancel)?;
            stopped = true
        }
        match pipe.receive::<Reply>()? {
            Some(r) => {
                activity = Instant::now();
                match r {
                    Reply::Progress(s) => progress(s),
                    Reply::Heartbeat => {}
                    Reply::Done { complete, message } => {
                        pipe.send(&Request::Ack)?;
                        return Ok(RestoreCompletion { complete, message });
                    }
                    Reply::Failed(e) => {
                        pipe.send(&Request::Ack)?;
                        return Err(e);
                    }
                    Reply::Ready => return Err("重複的交接通知".into()),
                }
            }
            None => {
                if exited(child, 0)? {
                    return Err("管理員工作程序未回報完整結果便已結束".into());
                }
                if activity.elapsed() > Duration::from_secs(45) {
                    return Err("管理員工作程序未回報狀態，正在結束交接".into());
                }
                thread::sleep(TICK)
            }
        }
    }
}

pub fn run_selected(
    package: &Path,
    names: &[String],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    validate(package, names)?;
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消印表機還原".into());
    }
    if pc_transfer::current_process_elevated()? {
        return pc_transfer::restore_printers(package, names, cancel, progress);
    }
    let mut nonce = [0; 24];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    let id = nonce.iter().map(|v| format!("{v:02x}")).collect::<String>();
    let mut ipc = Pipe::server(&id)?;
    progress("正在等待 Windows 印表機管理員授權".into());
    let child = launch(&id)?;
    let result = exchange(&mut ipc, &child, package, names, cancel, progress);
    // Disconnect even on protocol failure: the worker cancels and joins its engine.
    // Do not let the user's migration continue while privileged work is still running.
    drop(ipc);
    let mut tick = Instant::now();
    while !exited(&child, 250)? {
        if tick.elapsed() > Duration::from_secs(5) {
            progress("正在等待印表機工作程序完成清理並結束".into());
            tick = Instant::now();
        }
    }
    let mut code = 0;
    if unsafe { GetExitCodeProcess(child.as_raw_handle(), &mut code) } == 0 {
        return Err("無法核對印表機工作程序的結束碼".into());
    }
    match result {
        Ok(_) if code != 0 => Err(format!("印表機工作程序異常結束（{code}）")),
        other => other,
    }
}
fn limited(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut n = max;
        while !s.is_char_boundary(n) {
            n -= 1
        }
        s.truncate(n);
        s.push_str("…（訊息已截短）");
    }
    s
}
fn handle_job(pipe: &mut Pipe, package: &Path, names: &[String]) -> Result<(), String> {
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(128);
        let token = &cancel;
        let engine = scope.spawn(move || {
            let result = pc_transfer::restore_printers(package, names, token, &mut |s| {
                let _ = tx.send(Reply::Progress(limited(s, 8192)));
            });
            let done = match result {
                Ok(r) => Reply::Done {
                    complete: r.complete,
                    message: limited(r.message, 1024 * 1024),
                },
                Err(e) => Reply::Failed(limited(e, 8192)),
            };
            let _ = tx.send(done);
        });
        let mut heartbeat = Instant::now();
        let result = (|| loop {
            if let Some(r) = pipe.receive::<Request>()? {
                if matches!(r, Request::Cancel) {
                    cancel.store(true, Ordering::Relaxed)
                } else {
                    return Err("工作階段收到無效的命令".into());
                }
            }
            match rx.recv_timeout(TICK) {
                Ok(reply) => {
                    let finished = matches!(reply, Reply::Done { .. } | Reply::Failed(_));
                    pipe.send(&reply)?;
                    heartbeat = Instant::now();
                    if finished {
                        let deadline = Instant::now() + Duration::from_secs(15);
                        loop {
                            match pipe.receive::<Request>()? {
                                Some(Request::Ack) => return Ok(()),
                                Some(Request::Cancel) => {}
                                Some(_) => return Err("無效的結束通知".into()),
                                None => {}
                            }
                            elapsed(deadline)?;
                            thread::sleep(TICK)
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if heartbeat.elapsed() > Duration::from_secs(3) {
                        pipe.send(&Reply::Heartbeat)?;
                        heartbeat = Instant::now()
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("印表機工作引擎中斷".into());
                }
            }
        })();
        cancel.store(true, Ordering::Relaxed);
        drop(rx);
        engine.join().map_err(|_| "印表機工作引擎異常結束")?;
        result
    })
}
fn worker(parent: u32, id: &str) -> Result<(), String> {
    if parent == 0 || !valid_token(id) || !pc_transfer::current_process_elevated()? {
        return Err("無效的印表機授權工作階段".into());
    }
    let mut pipe = Pipe::client(id, parent)?;
    pipe.send(&Reply::Ready)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match pipe.receive::<Request>()? {
            Some(Request::Start { package, names }) => {
                validate(&package, &names)?;
                return handle_job(&mut pipe, &package, &names);
            }
            Some(_) => return Err("未收到本次印表機工作資料".into()),
            None => {
                elapsed(deadline)?;
                thread::sleep(TICK)
            }
        }
    }
}
pub fn worker_entry() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(MODE)) {
        return None;
    }
    let parsed = args
        .next()
        .and_then(|p| p.to_str()?.parse::<u32>().ok())
        .zip(args.next().and_then(|s: OsString| s.into_string().ok()));
    let result = match parsed {
        Some((pid, id)) if args.next().is_none() => worker(pid, &id),
        _ => Err("無效的工作參數".into()),
    };
    Some(if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(72)
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn id() -> String {
        let mut random = [0; 24];
        getrandom::fill(&mut random).unwrap();
        random.iter().map(|v| format!("{v:02x}")).collect()
    }
    #[test]
    fn local_pipe_transfers_a_large_frame_a_cancel_and_a_completion() {
        let id = id();
        let mut server = Pipe::server(&id).unwrap();
        let pid = std::process::id();
        let test_deadline = Instant::now() + Duration::from_secs(8);
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                let mut client = Pipe::client(&id, pid).unwrap();
                client.send(&Reply::Ready).unwrap();
                let mut received = false;
                loop {
                    elapsed(test_deadline).unwrap();
                    match client.receive::<Request>().unwrap() {
                        Some(Request::Start { names, .. }) => {
                            assert_eq!(names.len(), 200);
                            received = true
                        }
                        Some(Request::Cancel) => {
                            assert!(received);
                            client
                                .send(&Reply::Done {
                                    complete: false,
                                    message: "已取消".into(),
                                })
                                .unwrap();
                        }
                        Some(Request::Ack) => break,
                        None => thread::sleep(TICK),
                    }
                }
            });
            while !server.connected_to(pid).unwrap() {
                elapsed(test_deadline).unwrap();
                thread::sleep(TICK)
            }
            loop {
                elapsed(test_deadline).unwrap();
                if matches!(server.receive::<Reply>().unwrap(), Some(Reply::Ready)) {
                    break;
                }
                thread::sleep(TICK)
            }
            server
                .send(&Request::Start {
                    package: PathBuf::from(r"C:\Example"),
                    names: vec!["型".repeat(240); 200],
                })
                .unwrap();
            server.send(&Request::Cancel).unwrap();
            loop {
                elapsed(test_deadline).unwrap();
                if let Some(Reply::Done { complete, message }) = server.receive().unwrap() {
                    assert!(!complete);
                    assert_eq!(message, "已取消");
                    server.send(&Request::Ack).unwrap();
                    break;
                }
                thread::sleep(TICK)
            }
            client.join().unwrap();
        })
    }
    #[test]
    fn request_is_limited_to_explicit_printer_names_and_backup_directories() {
        let names = vec!["Generic / Text Only".into()];
        assert!(validate(Path::new(r"\\NAS\share\資料夾"), &names).is_ok());
        for p in [
            r"relative",
            r"C:\backup\..\Windows",
            r"\\.\pipe\anything",
            r"C:\x:stream",
        ] {
            assert!(validate(Path::new(p), &names).is_err());
        }
        assert!(validate(Path::new(r"C:\Backup"), &[]).is_err());
        assert!(!valid_token("../pipe"));
    }
}
