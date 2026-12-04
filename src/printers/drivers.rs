use super::command::command_output;
use std::{
    ffi::OsString,
    fs,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::Command,
    ptr,
    sync::atomic::AtomicBool,
    time::Duration,
};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupGetInfDriverStoreLocationW, SetupGetInfPublishedNameW,
};

pub(super) fn setup_path(input: &Path, published: bool) -> Result<PathBuf, String> {
    let input = input
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mut buf = vec![0u16; 32768];
    let mut used = 0;
    let ok = unsafe {
        if published {
            SetupGetInfPublishedNameW(
                input.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut used,
            )
        } else {
            SetupGetInfDriverStoreLocationW(
                input.as_ptr(),
                ptr::null(),
                ptr::null(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut used,
            )
        }
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let end = buf
        .iter()
        .position(|v| *v == 0)
        .ok_or("Windows 回傳無效 INF 路徑")?;
    Ok(PathBuf::from(OsString::from_wide(&buf[..end])))
}

pub(super) fn is_oem(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.strip_prefix("oem")
        .and_then(|n| n.strip_suffix(".inf"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

pub(super) fn published_inf(system: &Path, store: &Path) -> Result<String, String> {
    if !store.is_absolute() {
        return Err("Windows 未提供驅動存放區的完整 INF 路徑".into());
    }
    let actual = fs::canonicalize(store).map_err(|e| format!("INF 路徑無效：{e}"))?;
    let repo =
        fs::canonicalize(system.join("DriverStore/FileRepository")).map_err(|e| e.to_string())?;
    if !actual
        .ancestors()
        .any(|p| p.as_os_str().eq_ignore_ascii_case(repo.as_os_str()))
    {
        return Err("INF 不在 Windows 驅動程式存放區".into());
    }
    let published =
        setup_path(store, true).map_err(|e| format!("SetupAPI 無法對應已發行的 INF：{e}"))?;
    let name = published
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("已發行的 INF 名稱無效")?;
    if !name.to_ascii_lowercase().ends_with(".inf") {
        return Err("已發行的檔案不是 INF".into());
    }
    let reverse =
        setup_path(&published, false).map_err(|e| format!("SetupAPI 無法核對驅動套件：{e}"))?;
    let reverse = fs::canonicalize(reverse).map_err(|e| e.to_string())?;
    if !actual.as_os_str().eq_ignore_ascii_case(reverse.as_os_str()) {
        return Err("已發行的 INF 與佇列驅動來源不一致".into());
    }
    Ok(name.to_ascii_lowercase())
}

fn contains_original_inf(dir: &Path, original: &Path) -> Result<bool, String> {
    let expected = fs::read(original).map_err(|e| e.to_string())?;
    let name = original.file_name().ok_or("無原始 INF 名稱")?;
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(folder) = dirs.pop() {
        for entry in fs::read_dir(folder).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() {
                dirs.push(entry.path())
            } else if kind.is_file()
                && name.eq_ignore_ascii_case(entry.file_name())
                && fs::read(entry.path()).map_err(|e| e.to_string())? == expected
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn export(
    system: &Path,
    printers: &Path,
    inf: &str,
    original: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<(), String> {
    if !crate::current_process_elevated()? {
        return Err("匯出 OEM 驅動需要以系統管理員身分執行；佇列資訊已保留".into());
    }
    // Stage exclusively under Windows, which ordinary users cannot populate or redirect.
    // The privileged system utility never writes directly into a shared NAS directory.
    let windows = system.parent().ok_or("找不到 Windows 目錄")?;
    let stage = tempfile::Builder::new()
        .prefix("PCTransfer-Printer-")
        .tempdir_in(windows)
        .map_err(|e| format!("無法建立本機驅動暫存區：{e}"))?;
    let mut cmd = Command::new(system.join("pnputil.exe"));
    cmd.arg("/export-driver").arg(inf).arg(stage.path());
    command_output(cmd, system, Duration::from_secs(180), cancel, false)?;
    if !contains_original_inf(stage.path(), original)? {
        return Err("匯出結果缺少與來源相符的 INF".into());
    }
    let parent = printers.join("Drivers");
    let _guard = crate::transfer::pin_output_directory(&parent).map_err(|e| e.to_string())?;
    let dest = parent.join(inf);
    fs::create_dir(&dest).map_err(|e| format!("建立套件目錄失敗：{e}"))?;
    let report = crate::transfer::transfer(stage.path(), &dest, cancel, progress);
    if report.cancelled {
        return Err("已取消；驅動套件未完整寫入".into());
    }
    if !report.errors.is_empty() || report.conflicts != 0 || report.copied == 0 {
        return Err(format!("套件未完整寫入：{}", report.errors.join("；")));
    }
    Ok(())
}
