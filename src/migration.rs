use super::{
    MANIFEST, RestoreCompletion, append_name_choice, check_interactive_identity,
    default_backup_destination, read_manifest, restore_system_data, save_user_report, transfer,
};
use std::{
    collections::HashSet,
    fmt::Write,
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

/// Find the package next to the executable. On a shared drive the operator chooses
/// when two or more runs exist, even if one run is incomplete.
pub fn default_restore_source() -> Result<Option<PathBuf>, String> {
    discover(&default_backup_destination()?)
        .map_err(|e| format!("無法搜尋程式所在的備份資料夾：{e}"))
}

fn discover(root: &Path) -> io::Result<Option<PathBuf>> {
    let has_manifest = |path: &Path| match fs::symlink_metadata(path.join(MANIFEST)) {
        Ok(m) => Ok(m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    if has_manifest(root)? {
        return Ok(Some(root.to_path_buf()));
    }
    let mut found = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let m = entry.metadata()?;
        if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let path = entry.path();
        if has_manifest(&path)? {
            if found.is_some() {
                return Ok(None);
            }
            found = Some(path);
        }
    }
    Ok(found)
}

#[derive(Clone, Debug, Default)]
pub struct MigrationSelection {
    pub folders: Vec<String>,
    pub printers: Vec<String>,
    pub manual_c: Option<PathBuf>,
    pub manual_d: Option<PathBuf>,
    pub open_name_settings: bool,
    pub printer_warning: Option<String>,
}

/// Machine-wide printer changes are authorized first. User data stays in the
/// interactive user's process, including when UAC uses another account.
pub fn restore_migration(
    package: &Path,
    selection: &MigrationSelection,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    install: impl FnOnce(
        &Path,
        &[String],
        &AtomicBool,
        &mut dyn FnMut(String),
    ) -> Result<RestoreCompletion, String>,
) -> Result<RestoreCompletion, String> {
    check_interactive_identity()?;
    let manifest = read_manifest(package)?;
    let data = !selection.folders.is_empty()
        || selection.manual_c.is_some()
        || selection.manual_d.is_some();
    if !data && selection.printers.is_empty() {
        return Err("這份備份沒有已選取的還原項目。".into());
    }
    let mut seen = HashSet::new();
    for id in &selection.folders {
        if !seen.insert(id) || !manifest.folders.iter().any(|f| &f.id == id) {
            return Err(format!("資料夾不在本次備份中或已重複選取：{id}"));
        }
    }
    for target in [&selection.manual_c, &selection.manual_d]
        .into_iter()
        .flatten()
    {
        transfer::check_manual_target(package, target)?;
    }
    let mut result = RestoreCompletion {
        complete: true,
        message: format!(
            "來源電腦：{}\r\n備份資料夾：{}\r\n",
            manifest.computer,
            package.display()
        ),
    };
    if let Some(reason) = &selection.printer_warning {
        result.complete = false;
        let _ = write!(result.message, "印表機清單有缺漏：{reason}\r\n");
    }
    if !selection.printers.is_empty() && !cancel.load(Ordering::Relaxed) {
        progress("正在準備所選印表機及管理員授權".into());
        let printers = install(package, &selection.printers, cancel, progress);
        append_stage(&mut result, "印表機", printers);
    }
    if data && !cancel.load(Ordering::Relaxed) {
        progress("正在還原到目前登入帳號的個人資料夾".into());
        let files = restore_system_data(
            package,
            Some(&selection.folders),
            selection.manual_c.as_deref(),
            selection.manual_d.as_deref(),
            cancel,
            progress,
        );
        append_stage(&mut result, "個人資料與人工補件", files);
    }
    if manifest.status != "complete" {
        result.complete = false;
        let _ = write!(
            result.message,
            "舊機備份狀態：{}，請核對來源 backup-result.txt。\r\n",
            super::status_zh(&manifest.status)
        );
    }
    let heading = if cancel.load(Ordering::Relaxed) {
        result.complete = false;
        "已停止還原。請核對本次已經完成的項目。"
    } else if result.complete {
        "還原完成。"
    } else {
        "還原已結束，部分項目需要核對。"
    };
    append_name_choice(&mut result, selection.open_name_settings);
    result.message = format!("{heading}\r\n{}", result.message);
    save_user_report(&mut result, "migration-");
    Ok(result)
}

fn append_stage(
    result: &mut RestoreCompletion,
    name: &str,
    stage: Result<RestoreCompletion, String>,
) {
    match stage {
        Ok(done) => {
            result.complete &= done.complete;
            let _ = write!(
                result.message,
                "\r\n【{name}】\r\n{}\r\n",
                done.message.trim_end()
            );
        }
        Err(e) => {
            result.complete = false;
            let _ = write!(result.message, "\r\n【{name}】未完成：{e}\r\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_package_itself_or_only_child_and_never_guesses_between_machines() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert_eq!(discover(root).unwrap(), None);
        let a = root.join("old-pc");
        fs::create_dir(&a).unwrap();
        fs::write(a.join(MANIFEST), b"{}").unwrap();
        assert_eq!(discover(root).unwrap().as_deref(), Some(a.as_path()));
        let b = root.join("another-pc");
        fs::create_dir(&b).unwrap();
        fs::write(b.join(MANIFEST), b"{}").unwrap();
        assert_eq!(discover(root).unwrap(), None);
        assert_eq!(discover(&a).unwrap().as_deref(), Some(a.as_path()));
    }

    #[test]
    #[ignore = "requires the signed-in Windows desktop; copies only a synthetic manual fixture"]
    fn printer_authorization_declined_still_restores_files_but_stop_cancels_remaining_work() {
        let disk = tempfile::tempdir().unwrap();
        let package = disk.path().join("old");
        fs::create_dir_all(package.join("drive_C")).unwrap();
        fs::write(package.join("drive_C/note.txt"), b"only a test").unwrap();
        let m = serde_json::json!({
            "format_version": 1, "computer": "Old", "status": "complete", "folders": [],
            "printers": {"status": "complete", "printer_count": 1,
                         "inventory": "Printers/inventory.json", "detail": "test"}
        });
        fs::write(package.join(MANIFEST), serde_json::to_vec(&m).unwrap()).unwrap();
        for stop_all in [false, true] {
            let target = disk
                .path()
                .join(if stop_all { "cancel" } else { "continue" });
            let selection = MigrationSelection {
                manual_c: Some(target.clone()),
                printers: vec!["Test".into()],
                ..Default::default()
            };
            let result = restore_migration(
                &package,
                &selection,
                &AtomicBool::new(false),
                &mut |_| {},
                |path, names, cancel, _| {
                    assert_eq!(path, package);
                    assert_eq!(names, ["Test"]);
                    cancel.store(stop_all, Ordering::Relaxed);
                    Err("已拒絕印表機授權".into())
                },
            )
            .unwrap();
            assert!(!result.complete);
            assert!(result.message.contains("已拒絕印表機授權"));
            if stop_all {
                assert!(!target.join("note.txt").exists());
                assert!(result.message.contains("已停止還原"));
            } else {
                assert_eq!(fs::read(target.join("note.txt")).unwrap(), b"only a test");
                assert!(result.message.contains("個人資料與人工補件"));
            }
        }
    }
}
