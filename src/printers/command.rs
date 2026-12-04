//! Bound slow spooler queries and exports on old machines, without showing a console.
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::{
    SystemInformation::GetSystemDirectoryW, Threading::CREATE_NO_WINDOW,
};

pub(super) fn system_directory() -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 32768];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return Err("無法辨識 Windows 系統目錄".into());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

fn text(file: &mut File, limit: u64) -> Result<Vec<u8>, String> {
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > limit {
        return Err("系統工具輸出超過上限".into());
    }
    Ok(data)
}

pub(super) fn command_output(
    mut cmd: Command,
    system: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
    capture: bool,
) -> Result<Vec<u8>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    // Unnamed local files avoid pipe-buffer deadlock or inherited pipe handles.
    let mut stdout = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut stderr = tempfile::tempfile().map_err(|e| e.to_string())?;
    cmd.current_dir(system)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null());
    cmd.stdout(if capture {
        stdout
            .try_clone()
            .map(Stdio::from)
            .map_err(|e| e.to_string())?
    } else {
        Stdio::null()
    });
    cmd.stderr(stderr.try_clone().map_err(|e| e.to_string())?);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => {
                return if capture {
                    text(&mut stdout, 16 * 1024 * 1024)
                } else {
                    Ok(vec![])
                };
            }
            Ok(Some(exit)) => {
                let bytes = text(&mut stderr, 8192).unwrap_or_default();
                return Err(format!(
                    "系統工具結束碼 {} {}",
                    exit.code().unwrap_or(-1),
                    String::from_utf8_lossy(&bytes).trim()
                ));
            }
            Ok(None) if !cancel.load(Ordering::Relaxed) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match other {
                    Err(e) => e.to_string(),
                    _ if cancel.load(Ordering::Relaxed) => "已取消".into(),
                    _ => format!("系統工具逾時（{} 秒）", timeout.as_secs()),
                });
            }
        }
    }
}
