//! Portable Windows PC migration packages. Format 1 maps only top-level folders.
pub mod bookmarks;
mod migration;
mod naming;
pub use migration::{MigrationSelection, default_restore_source, restore_migration};
mod platform;
pub mod printers;
pub use platform::{check_interactive_identity, current_process_elevated};
pub mod transfer;

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;
use transfer::{TransferReport, check_separate};

const MANIFEST: &str = "backup-manifest.json";
const BACKUP_RESULT: &str = "backup-result.txt";
const IDS: &[(&str, &str)] = &[
    ("desktop", "桌面"),
    ("documents", "文件"),
    ("downloads", "下載"),
    ("pictures", "圖片"),
    ("videos", "影片"),
    ("favorites", "我的最愛"),
];

#[derive(Serialize, Deserialize)]
struct Folder {
    id: String,
    directory: String,
    source: Option<PathBuf>,
    status: String,
    files: u64,
    bytes: u64,
    exceptions: u64,
}
#[derive(Serialize, Deserialize)]
struct Manifest {
    format_version: u32,
    // Older SMB backups may have marked every copied file hidden.
    #[serde(default)]
    preserves_hidden_files: bool,
    computer: String,
    status: String,
    folders: Vec<Folder>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bookmarks: Vec<bookmarks::BookmarkExport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    printers: Option<printers::PrinterBackup>,
}

impl Manifest {
    fn printer_inventory(&self) -> Option<&printers::PrinterBackup> {
        self.printers.as_ref().filter(|p| {
            p.printer_count > 0 && p.inventory.as_deref() == Some("Printers/inventory.json")
        })
    }
}

fn label(id: &str) -> Result<&'static str, String> {
    IDS.iter()
        .find(|(k, _)| *k == id)
        .map(|(_, v)| *v)
        .ok_or_else(|| format!("未知的資料項目：{id}"))
}
fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
fn system_folders() -> Vec<(String, Result<PathBuf, String>)> {
    IDS.iter()
        .map(|(id, _)| (id.to_string(), platform::known_folder(id)))
        .collect()
}
fn check_ids<T>(items: &[(String, T)]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (id, _) in items {
        label(id)?;
        if !seen.insert(id) {
            return Err(format!("資料項目重複：{id}"));
        }
    }
    if items.is_empty() {
        return Err("未選取任何資料項目".into());
    }
    Ok(())
}
fn write_manifest(package: &Path, m: &Manifest) -> Result<(), String> {
    let action = || -> std::io::Result<()> {
        let mut f = NamedTempFile::new_in(package)?;
        serde_json::to_writer_pretty(&mut f, m)?;
        f.as_file().sync_all()?;
        f.persist(package.join(MANIFEST))?;
        Ok(())
    };
    action().map_err(|e| format!("無法保存還原清單 {}：{e}", package.display()))
}
fn read_manifest(package: &Path) -> Result<Manifest, String> {
    let f = File::open(package.join(MANIFEST)).map_err(|e| format!("無法開啟還原清單：{e}"))?;
    if f.metadata().map_err(|e| e.to_string())?.len() > 1024 * 1024 {
        return Err("還原清單超過格式大小上限".into());
    }
    let m: Manifest =
        serde_json::from_reader(f.take(1024 * 1024)).map_err(|e| format!("無效的還原清單：{e}"))?;
    if m.format_version != 1 {
        return Err(format!("不支援的備份格式版本 {}", m.format_version));
    }
    if !matches!(
        m.status.as_str(),
        "complete" | "partial" | "cancelled" | "running"
    ) {
        return Err("無法辨識備份狀態".into());
    }
    if m.status == "running" {
        // The producing process holds this handle without file sharing. After
        // an interruption only previously checkpointed items can be restored.
        File::open(package.join("backup-session.lock"))
            .map_err(|e| format!("備份仍在執行或無法確認其狀態：{e}"))?;
    }
    let mut seen = HashSet::new();
    for item in &m.folders {
        label(&item.id)?;
        if item.directory != format!("Data/{}", item.id)
            || !seen.insert(&item.id)
            || (m.status == "complete" && (item.status != "complete" || item.exceptions != 0))
            || !matches!(
                item.status.as_str(),
                "pending" | "partial" | "complete" | "cancelled"
            )
        {
            return Err("還原清單的目錄或項目無效".into());
        }
    }
    if m.folders.is_empty() && m.printer_inventory().is_none() {
        return Err("備份清單沒有資料項目".into());
    }
    Ok(m)
}
fn status_zh(status: &str) -> &str {
    match status {
        "complete" => "完成",
        "partial" => "有缺漏",
        "cancelled" => "已取消",
        "running" => "中斷，僅可還原上次已記錄的項目",
        _ => "未完成",
    }
}
fn new_package(
    destination: &Path,
    roots: &[(String, Result<PathBuf, String>)],
    computer: &str,
) -> Result<PathBuf, String> {
    transfer::check_root(destination)?;
    let names = naming::RunName::new(computer);
    for seq in 0..1000 {
        let p = destination.join(names.next_name()?);
        for (_, source) in roots {
            if let Ok(source) = source {
                transfer::check_backup_package(source, destination, &p)?;
            }
        }
        if seq == 0 {
            fs::create_dir_all(destination).map_err(|e| format!("建立目的地失敗：{e}"))?;
        }
        match fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("建立備份資料夾失敗：{e}")),
        }
    }
    Err("無法建立獨立的備份資料夾".into())
}
type PrinterExporter = fn(&Path, &AtomicBool, &mut dyn FnMut(String)) -> printers::PrinterBackup;

fn run_backup(
    destination: &Path,
    roots: &[(String, Result<PathBuf, String>)],
    browser_roots: Result<&[(String, PathBuf)], String>,
    printer_exporter: Option<PrinterExporter>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    manual_ready: &mut dyn FnMut(&Path),
) -> Result<BackupCompletion, String> {
    check_ids(roots)?;
    let roots = roots
        .iter()
        .map(|(id, root)| {
            let path = root.clone().and_then(|p| {
                transfer::check_root(&p).map_err(|e| format!("{}：{e}", p.display()))?;
                Ok(p)
            });
            (id.clone(), path)
        })
        .collect::<Vec<_>>();
    let computer = platform::computer_name().unwrap_or_else(|_| "PC".into());
    let package = new_package(destination, &roots, &computer)?;
    let action = || -> Result<BackupCompletion, String> {
        let _session = File::options()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(package.join("backup-session.lock"))
            .map_err(|e| e.to_string())?;
        let mut m = Manifest {
            format_version: 1,
            preserves_hidden_files: true,
            computer,
            bookmarks: Vec::new(),
            printers: None,
            status: "running".into(),
            folders: roots
                .iter()
                .map(|(id, source)| Folder {
                    id: id.clone(),
                    directory: format!("Data/{id}"),
                    source: source.as_ref().ok().cloned(),
                    status: "pending".into(),
                    files: 0,
                    bytes: 0,
                    exceptions: 0,
                })
                .collect(),
        };
        write_manifest(&package, &m)?;
        let ioerr = |e: std::io::Error| e.to_string();
        for d in ["drive_C", "drive_D", "Data"] {
            fs::create_dir(package.join(d)).map_err(ioerr)?
        }
        manual_ready(&package);
        progress("擷取來源電腦名稱與網路資訊".into());
        fs::write(
            package.join("SOURCE_MACHINE_INFO.txt"),
            platform::machine_summary(),
        )
        .map_err(ioerr)?;
        let mut log = File::create(package.join(BACKUP_RESULT)).map_err(ioerr)?;
        m.bookmarks = match browser_roots {
            Ok(browsers) => bookmarks::export_bookmarks(&package, browsers, cancel, progress),
            Err(error) => ["Chrome", "Edge"]
                .iter()
                .map(|name| bookmarks::BookmarkExport {
                    browser: (*name).into(),
                    profile: String::new(),
                    profile_dir: String::new(),
                    path: None,
                    count: 0,
                    status: "failed".into(),
                    detail: error.clone(),
                })
                .collect(),
        };
        for item in &m.bookmarks {
            writeln!(log, "{}", bookmark_summary(item)).map_err(ioerr)?;
        }
        log.flush().map_err(ioerr)?;
        write_manifest(&package, &m)?;
        let mut skipped_by_cancel = false;
        let mut destination_failed = false;
        for (i, (_, root)) in roots.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                skipped_by_cancel = true;
                break;
            }
            let item = &mut m.folders[i];
            let name = label(&item.id)?;
            progress(format!("備份 {}/{}　{name}", i + 1, roots.len()));
            let mut last_saved = None::<Instant>;
            let result = match root {
                Ok(source) => transfer::backup_transfer(
                    source,
                    destination,
                    &package,
                    Path::new(&item.directory),
                    cancel,
                    &mut |activity| {
                        if last_saved.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                            let _ = fs::write(
                                package.join("last-activity.txt"),
                                format!("{}　{name}\r\n{activity}", timestamp()),
                            );
                            last_saved = Some(Instant::now());
                        }
                        progress(activity);
                    },
                ),
                Err(msg) => TransferReport {
                    errors: vec![msg.clone()],
                    ..Default::default()
                },
            };
            item.status = if result.cancelled {
                "cancelled"
            } else if result.errors.is_empty() {
                "complete"
            } else {
                "partial"
            }
            .into();
            item.files = result.copied + result.identical;
            item.bytes = result.verified_bytes;
            item.exceptions = result.errors.len() as u64;
            writeln!(
                log,
                "{name}　{}　{} 個檔案　{} bytes",
                status_zh(&item.status),
                item.files,
                item.bytes
            )
            .map_err(ioerr)?;
            for link in result.skipped_document_links {
                writeln!(log, "  已略過 Windows 文件相容性連結：{link}").map_err(ioerr)?;
            }
            for error in result.errors {
                writeln!(log, "  {error}").map_err(ioerr)?
            }
            log.flush().map_err(ioerr)?;
            write_manifest(&package, &m)?;
            if result.destination_failed {
                destination_failed = true;
                break;
            }
        }
        if let Some(export) = printer_exporter {
            let report = if destination_failed || cancel.load(Ordering::Relaxed) {
                let (status, detail) = if destination_failed {
                    ("failed", "目的地無法繼續寫入，印表機階段未執行。")
                } else {
                    ("cancelled", "已取消，印表機階段未執行。")
                };
                printers::PrinterBackup {
                    status: status.into(),
                    printer_count: 0,
                    inventory: None,
                    detail: detail.into(),
                }
            } else {
                progress("備份印表機設定與驅動程式".into());
                export(&package, cancel, progress)
            };
            m.printers = Some(report);
        }
        m.status = if skipped_by_cancel
            || m.folders.iter().any(|x| x.status == "cancelled")
            || m.bookmarks.iter().any(|b| b.status == "cancelled")
            || m.printers.as_ref().is_some_and(|p| p.status == "cancelled")
        {
            "cancelled"
        } else if m.folders.iter().all(|x| x.status == "complete")
            && m.bookmarks.iter().all(bookmark_completed)
            && m.printers.as_ref().is_none_or(|p| p.status == "complete")
        {
            "complete"
        } else {
            "partial"
        }
        .into();
        // Publish the final manifest before the log can announce its outcome.
        write_manifest(&package, &m)?;
        let completion = backup_completion(&package, &read_manifest(&package)?)?;
        write!(log, "\r\n{}\r\n", completion.message).map_err(ioerr)?;
        log.sync_all().map_err(ioerr)?;
        Ok(completion)
    };
    action().map_err(|e| format!("{}\n備份位置：{}", e, package.display()))
}
pub fn backup_folders(
    destination: &Path,
    folders: &[(String, PathBuf)],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<PathBuf, String> {
    let roots = folders
        .iter()
        .map(|(id, p)| (id.clone(), Ok(p.clone())))
        .collect::<Vec<_>>();
    run_backup(
        destination,
        &roots,
        Ok(&[]),
        None,
        cancel,
        progress,
        &mut |_| {},
    )
    .map(|result| result.directory)
}

fn bookmark_completed(item: &bookmarks::BookmarkExport) -> bool {
    matches!(item.status.as_str(), "complete" | "empty" | "absent")
}

fn bookmark_summary(item: &bookmarks::BookmarkExport) -> String {
    let state = match item.status.as_str() {
        "complete" => format!("已匯出 {} 筆", item.count),
        "empty" => "已確認 0 筆".into(),
        "absent" => "未找到本機瀏覽器資料".into(),
        "partial" => format!("部分匯出，已寫入 {} 筆", item.count),
        "cancelled" => "已取消".into(),
        _ => "未能匯出".into(),
    };
    let profile = if item.profile.is_empty() {
        String::new()
    } else {
        format!("／{}", item.profile)
    };
    let file = item
        .path
        .as_ref()
        .map(|p| format!("　{p}"))
        .unwrap_or_default();
    format!(
        "{}{} 書籤：{}{}　{}",
        item.browser, profile, state, file, item.detail
    )
}
pub fn default_backup_destination() -> Result<PathBuf, String> {
    let executable = std::env::current_exe().map_err(|e| format!("無法取得程式位置：{e}"))?;
    executable
        .parent()
        .filter(|p| p.is_absolute())
        .map(Path::to_path_buf)
        .ok_or_else(|| "無法取得程式所在的資料夾，請選擇備份目的地。".to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupStatus {
    Complete,
    Partial,
    Cancelled,
}

impl BackupStatus {
    pub fn heading(self) -> &'static str {
        match self {
            Self::Complete => "備份完成",
            Self::Partial => "備份已結束，部分項目未完成",
            Self::Cancelled => "備份已取消",
        }
    }
}

pub struct BackupCompletion {
    pub directory: PathBuf,
    pub status: BackupStatus,
    pub complete: bool,
    pub message: String,
}

fn backup_completion(package: &Path, m: &Manifest) -> Result<BackupCompletion, String> {
    let status = match m.status.as_str() {
        "complete" => BackupStatus::Complete,
        "partial" => BackupStatus::Partial,
        "cancelled" => BackupStatus::Cancelled,
        _ => return Err("備份清單尚未記錄最終狀態".into()),
    };
    let absolute =
        std::path::absolute(package).map_err(|e| format!("無法取得備份資料夾的完整路徑：{e}"))?;
    let incomplete = m
        .folders
        .iter()
        .filter(|item| item.status != "complete")
        .collect::<Vec<_>>();
    let bookmark_issues = m
        .bookmarks
        .iter()
        .filter(|b| !bookmark_completed(b))
        .count();
    let heading = match status {
        BackupStatus::Complete => "自動備份完成",
        _ => status.heading(),
    };
    let mut message = format!(
        "{heading}\r\n未完成的資料夾：{} 個（共 {} 個）",
        incomplete.len(),
        m.folders.len()
    );
    for item in incomplete {
        let name = label(&item.id)?;
        let state = if item.status == "pending" {
            "未執行"
        } else {
            status_zh(&item.status)
        };
        write!(
            message,
            "\r\n  {name}：{state}，已備份 {} 個檔案，{} 筆例外",
            item.files, item.exceptions
        )
        .unwrap();
    }
    write!(message, "\r\n書籤問題：{bookmark_issues} 項").unwrap();
    for b in &m.bookmarks {
        write!(message, "\r\n  {}", bookmark_summary(b)).unwrap();
    }
    if let Some(report) = &m.printers {
        write!(message, "\r\n{}", report.summary()).unwrap();
    }
    write!(
        message,
        "\r\n備份資料夾：{}\r\n結果紀錄：{}\r\ndrive_C、drive_D 的人工複製可獨立進行。完成狀態和統計僅涵蓋自動備份。",
        absolute.display(),
        absolute.join(BACKUP_RESULT).display()
    )
    .unwrap();
    Ok(BackupCompletion {
        directory: package.to_path_buf(),
        status,
        complete: status == BackupStatus::Complete,
        message,
    })
}

pub fn backup_outcome(
    destination: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<BackupCompletion, String> {
    backup_outcome_with_ready(destination, cancel, progress, &mut |_| {})
}

/// Runs the automatic backup and calls `manual_ready` with the package path
/// once both manual directories exist and the running session is protected.
/// Manual copies can proceed independently of the automatic backup.
pub fn backup_outcome_with_ready(
    destination: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    manual_ready: &mut dyn FnMut(&Path),
) -> Result<BackupCompletion, String> {
    platform::check_interactive_identity()?;
    let browsers = platform::known_folder("local_app_data").map(|p| {
        vec![
            ("Chrome".into(), p.join("Google/Chrome/User Data")),
            ("Edge".into(), p.join("Microsoft/Edge/User Data")),
        ]
    });
    run_backup(
        destination,
        &system_folders(),
        browsers.as_deref().map_err(Clone::clone),
        Some(printers::backup_printers),
        cancel,
        progress,
        manual_ready,
    )
}

pub fn backup(
    destination: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<String, String> {
    backup_outcome(destination, cancel, progress).map(|result| result.message)
}
pub struct RestorePreview {
    pub text: String,
    pub folder_ids: Vec<String>,
    pub has_printer_inventory: bool,
}

pub fn preview_options(package: &Path) -> Result<RestorePreview, String> {
    platform::check_interactive_identity()?;
    let m = read_manifest(package)?;
    let has_printer_inventory = m.printer_inventory().is_some();
    let mut text = format!(
        "舊機：{}　新機：{}　來源備份：{}\r\n",
        m.computer,
        platform::computer_name().unwrap_or_default(),
        status_zh(&m.status)
    );
    let mut folder_ids = Vec::with_capacity(m.folders.len());
    for f in m.folders {
        let target = platform::known_folder(&f.id)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|e| e);
        let _ = write!(
            text,
            "{} → {}　{} 個檔案　{}\r\n",
            label(&f.id)?,
            target,
            f.files,
            status_zh(&f.status)
        );
        if f.status != "pending" {
            folder_ids.push(f.id);
        }
    }
    text.push_str("舊機 IP 詳見 SOURCE_MACHINE_INFO.txt。人工 C、D 可指定目錄或自行處理。");
    if let Some(report) = &m.printers {
        write!(text, "\r\n{}", report.summary()).unwrap();
        if report.inventory.is_some() && report.printer_count > 0 {
            text.push_str("\r\n可勾選要裝回的印表機，依 Printers 的對照資料還原。");
        }
    }
    Ok(RestorePreview {
        text,
        folder_ids,
        has_printer_inventory,
    })
}

pub fn preview(package: &Path) -> Result<String, String> {
    preview_options(package).map(|result| result.text)
}

/// An administrator may install machine-wide printers for another signed-in user.
/// This preview does not resolve or offer either account's personal folders.
pub fn preview_printer_package(package: &Path) -> Result<RestorePreview, String> {
    let m = read_manifest(package)?;
    let report = m
        .printer_inventory()
        .ok_or("這份備份沒有可用的印表機清單。")?;
    Ok(RestorePreview {
        text: format!("來源電腦：{}\r\n{}", m.computer, report.summary()),
        folder_ids: Vec::new(),
        has_printer_inventory: true,
    })
}

pub struct RestoreCompletion {
    pub message: String,
    pub complete: bool,
}

/// Printer restore can run by itself, without touching the user's files or computer name.
pub fn restore_printers(
    package: &Path,
    names: &[String],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    let manifest = read_manifest(package)?;
    if manifest.printer_inventory().is_none() {
        return Err("這份備份沒有可用的印表機清單。".into());
    }
    if names.is_empty() {
        return Err("請先勾選要還原的印表機。".into());
    }
    let mut log = format!(
        "印表機還原\r\n備份目錄：{}\r\n來源電腦：{}\r\n選取：{}\r\n",
        package.display(),
        manifest.computer,
        names.join("、")
    );
    let mut report_progress = |message: String| {
        let _ = write!(log, "{message}\r\n");
        progress(message);
    };
    let run = printers::restore_selected(package, names, cancel, &mut report_progress);
    let complete = matches!(run, Ok(true)) && !cancel.load(Ordering::Relaxed);
    if let Err(error) = run {
        let _ = write!(log, "{error}\r\n");
    }
    let heading = if cancel.load(Ordering::Relaxed) {
        "已停止印表機還原，請核對已完成的項目。"
    } else if complete {
        "所選印表機已還原。"
    } else {
        "印表機還原有未完成的項目。"
    };
    let mut result = RestoreCompletion {
        complete,
        message: format!("{heading}\r\n{log}"),
    };
    // Resolve the account's Windows known folder in the privileged process.
    let record = platform::known_folder("local_app_data").and_then(|base| {
        save_restore_report(&base, "printers-", &result.message).map_err(|e| e.to_string())
    });
    attach_report_path(&mut result, record);
    Ok(result)
}

fn save_restore_report(base: &Path, prefix: &str, message: &str) -> std::io::Result<PathBuf> {
    let dir = base.join("PC-Transfer").join("Reports");
    let _guard = transfer::pin_output_directory(&dir)?;
    let mut file = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".txt")
        .tempfile_in(&dir)?;
    file.write_all(message.as_bytes())?;
    let (_, path) = file.keep()?;
    Ok(path)
}

fn attach_report_path(result: &mut RestoreCompletion, record: Result<PathBuf, String>) {
    let note = match record {
        Ok(path) => format!("結果紀錄：{}", path.display()),
        Err(e) => format!("無法保存結果紀錄：{e}"),
    };
    result.message = format!("{note}\r\n{}", result.message);
}

fn run_restore(
    package: &Path,
    targets: &[(String, Result<PathBuf, String>)],
    selected_ids: Option<&[String]>,
    manual_c: Option<&Path>,
    manual_d: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    let m = read_manifest(package)?;
    if !targets.is_empty() || selected_ids.is_none() {
        check_ids(targets)?;
    }
    if let Some(ids) = selected_ids {
        if ids.is_empty() && manual_c.is_none() && manual_d.is_none() {
            return Err("請勾選要還原的資料夾，或指定人工區目的地。".into());
        }
        let mut seen = HashSet::new();
        for id in ids {
            let name = label(id)?;
            if !seen.insert(id) {
                return Err(format!("還原項目重複：{name}"));
            }
            if !m.folders.iter().any(|f| f.id == *id) {
                return Err(format!("備份清單沒有此還原項目：{name}"));
            }
            if !targets.iter().any(|(target_id, _)| target_id == id) {
                return Err(format!("尚未指定還原目的地：{name}"));
            }
        }
    }
    let selected = |id: &str| selected_ids.is_none_or(|ids| ids.iter().any(|s| s == id));
    // Validate all selected destinations before creating anything.
    for (id, path) in targets {
        if selected(id)
            && m.folders.iter().any(|f| &f.id == id)
            && let Ok(target) = path
        {
            check_separate(package, target)?;
        }
    }
    for target in [manual_c, manual_d].into_iter().flatten() {
        transfer::check_manual_target(package, target)?;
    }
    let mut summary = String::new();
    let mut partial = false;
    let _ = writeln!(
        summary,
        "舊機備份：{}。來源缺漏請查閱備份內 backup-result.txt。",
        status_zh(&m.status)
    );
    for folder in &m.folders {
        if !selected(&folder.id) {
            let _ = writeln!(summary, "{}：未勾選，略過。", label(&folder.id)?);
        }
    }
    let mut destination_failed = false;
    let mut record =
        |name: &str, target: &Path, r: TransferReport, expected: Option<(u64, u64)>| -> bool {
            let count = r.copied + r.identical;
            let mismatch = expected.is_some_and(|(n, b)| n != count || b != r.verified_bytes);
            partial |= mismatch || !r.errors.is_empty() || r.cancelled;
            let _ = writeln!(
                summary,
                "{name} → {}：複製 {}，已相同 {}，衝突保留 {}。",
                target.display(),
                r.copied,
                r.identical,
                r.conflicts
            );
            if mismatch {
                let _ = writeln!(summary, "  檔案數或位元組與備份紀錄不符。");
            }
            for e in r.errors {
                let _ = writeln!(summary, "  {e}");
            }
            r.destination_failed
        };
    let mut omitted = Vec::new();
    for item in &m.folders {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !selected(&item.id) {
            continue;
        }
        let name = label(&item.id)?;
        if item.status == "pending" {
            omitted.push(format!("{name}：舊機未執行備份"));
            continue;
        }
        match targets
            .iter()
            .find(|(id, _)| id == &item.id)
            .map(|(_, p)| p)
        {
            Some(Ok(p)) => {
                progress(format!("還原 {name} → {}", p.display()));
                let r = transfer::restore_transfer(
                    &package.join(&item.directory),
                    p,
                    m.preserves_hidden_files,
                    cancel,
                    progress,
                );
                if record(name, p, r, Some((item.files, item.bytes))) {
                    destination_failed = true;
                    break;
                }
            }
            Some(Err(e)) => omitted.push(format!("{name}：{e}")),
            None => omitted.push(format!("{name}：未指定目的地")),
        }
    }
    for (dir, target) in [("drive_C", manual_c), ("drive_D", manual_d)] {
        if cancel.load(Ordering::Relaxed) || destination_failed {
            break;
        }
        if let Some(target) = target {
            progress(format!("還原 {dir} → {}", target.display()));
            let r = transfer::transfer_manual(package, dir, target, cancel, progress);
            destination_failed = record(dir, target, r, None);
        }
    }
    partial |= !omitted.is_empty();
    if destination_failed {
        partial = true;
        let _ = writeln!(summary, "目的地無法繼續寫入，已停止剩餘工作。");
    }
    for line in omitted {
        let _ = writeln!(summary, "{line}");
    }
    let cancelled = cancel.load(Ordering::Relaxed);
    let selected_state = if cancelled {
        "已取消"
    } else if partial {
        "有缺漏"
    } else {
        "完成"
    };
    let _ = writeln!(summary, "本次選取項目：{selected_state}。");
    let state = if !cancelled && m.status != "complete" {
        "有缺漏"
    } else {
        selected_state
    };
    Ok(RestoreCompletion {
        message: format!("還原{state}\r\n{}", summary.replace('\n', "\r\n")),
        complete: !cancelled && !partial && m.status == "complete",
    })
}
pub fn restore_folders(
    package: &Path,
    targets: &[(String, PathBuf)],
    manual_c: Option<&Path>,
    manual_d: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<String, String> {
    let roots = targets
        .iter()
        .map(|(id, p)| (id.clone(), Ok(p.clone())))
        .collect::<Vec<_>>();
    run_restore(package, &roots, None, manual_c, manual_d, cancel, progress)
        .map(|result| result.message)
}

pub fn restore_folders_selected(
    package: &Path,
    targets: &[(String, PathBuf)],
    ids: &[String],
    manual_c: Option<&Path>,
    manual_d: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    let roots = targets
        .iter()
        .map(|(id, p)| (id.clone(), Ok(p.clone())))
        .collect::<Vec<_>>();
    run_restore(
        package,
        &roots,
        Some(ids),
        manual_c,
        manual_d,
        cancel,
        progress,
    )
}
pub fn restore(
    package: &Path,
    manual_c: Option<&Path>,
    manual_d: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<String, String> {
    restore_system(package, None, manual_c, manual_d, false, cancel, progress)
        .map(|result| result.message)
}

pub fn restore_selected(
    package: &Path,
    ids: &[String],
    manual_c: Option<&Path>,
    manual_d: Option<&Path>,
    open_name_settings: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    restore_system(
        package,
        Some(ids),
        manual_c,
        manual_d,
        open_name_settings,
        cancel,
        progress,
    )
}

fn restore_system(
    package: &Path,
    ids: Option<&[String]>,
    manual_c: Option<&Path>,
    manual_d: Option<&Path>,
    open_name_settings: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    let mut result = restore_system_data(package, ids, manual_c, manual_d, cancel, progress)?;
    append_name_choice(&mut result, open_name_settings);
    save_user_report(&mut result, "restore-");
    Ok(result)
}

fn restore_system_data(
    package: &Path,
    ids: Option<&[String]>,
    manual_c: Option<&Path>,
    manual_d: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<RestoreCompletion, String> {
    platform::check_interactive_identity()?;
    let targets = IDS
        .iter()
        .filter(|(id, _)| ids.is_none_or(|sel| sel.iter().any(|v| v == id)))
        .map(|(id, _)| (id.to_string(), platform::known_folder(id)))
        .collect::<Vec<_>>();
    run_restore(package, &targets, ids, manual_c, manual_d, cancel, progress)
}

fn append_name_choice(result: &mut RestoreCompletion, open_name_settings: bool) {
    result.message.push_str(if !open_name_settings {
        "電腦名稱：保留新機目前的名稱。\r\n"
    } else if result.complete {
        "電腦名稱：已選擇在 Windows 設定中自行命名。\r\n"
    } else {
        "電腦名稱：本次還原未完整完成，保留新機名稱。\r\n"
    });
}

fn save_user_report(result: &mut RestoreCompletion, prefix: &str) {
    let record = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "找不到本機應用程式資料夾".to_string())
        .and_then(|base| {
            save_restore_report(Path::new(&base), prefix, &result.message)
                .map_err(|e| e.to_string())
        });
    attach_report_path(result, record);
}

#[cfg(test)]
mod backup_workflow_tests {
    use super::*;

    #[test]
    fn printer_only_preview_accepts_the_backed_up_inventory_before_any_installation() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = serde_json::json!({
            "format_version":1,"computer":"OLD-PC","folders":[],"status":"partial",
            "printers":{"status":"partial","printer_count":1,"inventory":"Printers/inventory.json","detail":"一台"}
        });
        let manifest = dir.path().join(MANIFEST);
        fs::write(&manifest, serde_json::to_vec(&record).unwrap()).unwrap();
        let preview = preview_printer_package(dir.path()).unwrap();
        assert!(preview.has_printer_inventory && preview.folder_ids.is_empty());
        assert!(preview.text.contains("OLD-PC"));
        assert!(restore_printers(dir.path(), &[], &AtomicBool::new(false), &mut |_| {}).is_err());
        record["printers"]["inventory"] = "../other.json".into();
        fs::write(&manifest, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(preview_printer_package(dir.path()).is_err());
    }

    fn assert_backup_ending(
        done: &BackupCompletion,
        status: BackupStatus,
        heading: &str,
    ) -> String {
        assert_eq!(done.status, status);
        assert_eq!(done.complete, status == BackupStatus::Complete);
        assert_eq!(done.message.lines().next(), Some(heading));
        let log_path = done.directory.join(BACKUP_RESULT);
        assert!(done.directory.is_absolute());
        assert!(
            done.message
                .contains(&format!("備份資料夾：{}", done.directory.display()))
        );
        assert!(
            done.message
                .contains(&format!("結果紀錄：{}", log_path.display()))
        );
        let log = fs::read_to_string(log_path).unwrap();
        assert!(log.ends_with(&format!("\r\n{}\r\n", done.message)));
        log
    }

    #[test]
    fn only_backups_that_record_hidden_files_restore_their_hidden_attribute() {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        let disk = tempfile::tempdir().unwrap();
        let docs = disk.path().join("documents");
        fs::create_dir(&docs).unwrap();
        File::options()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .open(docs.join("example.txt"))
            .unwrap()
            .write_all(b"example")
            .unwrap();
        let cancel = AtomicBool::new(false);
        let done = run_backup(
            &disk.path().join("backup"),
            &[("documents".into(), Ok(docs))],
            Ok(&[]),
            None,
            &cancel,
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap();
        let manifest = done.directory.join(MANIFEST);
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(json["preserves_hidden_files"], true);
        for (target, hidden) in [("new", true), ("legacy", false)] {
            if !hidden {
                json.as_object_mut()
                    .unwrap()
                    .remove("preserves_hidden_files");
                fs::write(&manifest, serde_json::to_vec(&json).unwrap()).unwrap();
            }
            let restored = disk.path().join(target);
            let summary = restore_folders(
                &done.directory,
                &[("documents".into(), restored.clone())],
                None,
                None,
                &cancel,
                &mut |_| {},
            )
            .unwrap();
            assert!(summary.contains("本次選取項目：完成"));
            let file = restored.join("example.txt");
            assert_eq!(fs::read(&file).unwrap(), b"example");
            assert_eq!(
                fs::metadata(&file).unwrap().file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0,
                hidden
            );
        }
    }

    #[test]
    fn printer_failure_is_reported_and_completed_documents_can_be_restored() {
        let disk = tempfile::tempdir().unwrap();
        let docs = disk.path().join("documents");
        fs::create_dir(&docs).unwrap();
        fs::write(docs.join("file.txt"), b"kept").unwrap();
        let result = run_backup(
            &disk.path().join("backup"),
            &[("documents".into(), Ok(docs))],
            Ok(&[]),
            Some(|_, _, _| printers::PrinterBackup {
                status: "partial".into(),
                printer_count: 1,
                inventory: Some("Printers/inventory.json".into()),
                detail: "測試驅動套件無法匯出".into(),
            }),
            &AtomicBool::new(false),
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap();
        let log =
            assert_backup_ending(&result, BackupStatus::Partial, "備份已結束，部分項目未完成");
        assert!(log.contains("測試驅動套件無法匯出"));
        let m = read_manifest(&result.directory).unwrap();
        assert_eq!(m.printers.unwrap().status, "partial");
        assert_eq!(m.folders[0].status, "complete");
        let target = disk.path().join("new-profile");
        let summary = restore_folders(
            &result.directory,
            &[("documents".into(), target.clone())],
            None,
            None,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert!(summary.contains("本次選取項目：完成"));
        assert_eq!(fs::read(target.join("file.txt")).unwrap(), b"kept");
    }

    #[test]
    fn completed_backup_reports_the_committed_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let documents = tmp.path().join("documents");
        fs::create_dir(&documents).unwrap();
        fs::write(documents.join("note"), b"complete").unwrap();
        let done = run_backup(
            &tmp.path().join("out"),
            &[("documents".into(), Ok(documents))],
            Ok(&[]),
            None,
            &AtomicBool::new(false),
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(read_manifest(&done.directory).unwrap().status, "complete");
        let log = assert_backup_ending(&done, BackupStatus::Complete, "自動備份完成");
        assert!(log.contains("文件　完成　1 個檔案"));
        assert!(done.message.contains("未完成的資料夾：0 個（共 1 個）"));
        assert!(done.message.contains("書籤問題：0 項"));
        assert!(
            done.message
                .contains("drive_C、drive_D 的人工複製可獨立進行")
        );
    }

    #[test]
    fn manual_copies_during_automatic_backup_are_preserved_and_restorable() {
        use std::sync::mpsc::channel;

        let tmp = tempfile::tempdir().unwrap();
        let documents = tmp.path().join("documents");
        fs::create_dir(&documents).unwrap();
        let automatic_bytes = b"automatic";
        fs::write(documents.join("note"), automatic_bytes).unwrap();
        // Exercise exclusion of the active package even when it lies under the source.
        let destination = documents.join("out");
        let restore_c = tmp.path().join("restore-c");
        let restore_d = tmp.path().join("restore-d");
        let manual_files = [
            ("drive_C", b"manual C".as_slice(), restore_c.as_path()),
            (
                "drive_D",
                b"different manual D".as_slice(),
                restore_d.as_path(),
            ),
        ];
        let relative_file = Path::new("nested/deeper/note");
        let cancel = AtomicBool::new(false);
        let timeout = Duration::from_secs(10);
        let (ready_tx, ready_rx) = channel::<PathBuf>();
        let (copy_tx, copy_rx) = channel();
        let (written_tx, written_rx) = channel();
        let mut ready_calls = 0;

        let done = std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                let package = ready_rx.recv_timeout(timeout).unwrap();
                copy_rx.recv_timeout(timeout).unwrap();
                for (drive, bytes, _) in manual_files {
                    let file = package.join(drive).join(relative_file);
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    fs::write(file, bytes).unwrap();
                }
                let early = restore_folders_selected(
                    &package,
                    &[],
                    &[],
                    Some(manual_files[0].2),
                    Some(manual_files[1].2),
                    &AtomicBool::new(false),
                    &mut |_| {},
                );
                assert!(matches!(early, Err(error) if error.contains("備份仍在執行")));
                assert!(manual_files.iter().all(|(_, _, target)| !target.exists()));
                written_tx.send(()).unwrap();
            });

            let done = run_backup(
                &destination,
                &[("documents".into(), Ok(documents))],
                Ok(&[]),
                None,
                &cancel,
                &mut |event| {
                    if event.starts_with("開始處理") {
                        copy_tx.send(()).unwrap();
                        written_rx.recv_timeout(timeout).unwrap();
                    }
                },
                &mut |package| {
                    ready_calls += 1;
                    assert_eq!(ready_calls, 1);
                    assert!(manual_files.iter().all(|(drive, _, _)| package.join(drive).is_dir()));
                    assert!(!package.join("SOURCE_MACHINE_INFO.txt").exists());
                    assert!(matches!(read_manifest(package), Err(error) if error.contains("備份仍在執行")));
                    ready_tx.send(package.to_owned()).unwrap();
                },
            )
            .unwrap();
            writer.join().unwrap();
            done
        });

        assert_eq!(ready_calls, 1);
        assert!(done.complete);
        let m = read_manifest(&done.directory).unwrap();
        assert_eq!(m.folders[0].files, 1);
        assert_eq!(m.folders[0].bytes, automatic_bytes.len() as u64);
        assert_eq!(
            fs::read(done.directory.join("Data/documents/note")).unwrap(),
            automatic_bytes
        );
        for (drive, bytes, _) in manual_files {
            assert_eq!(
                fs::read(done.directory.join(drive).join(relative_file)).unwrap(),
                bytes
            );
        }

        let restored = restore_folders_selected(
            &done.directory,
            &[],
            &[],
            Some(&restore_c),
            Some(&restore_d),
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert!(restored.complete, "{}", restored.message);
        for (_, bytes, target) in manual_files {
            assert_eq!(fs::read(target.join(relative_file)).unwrap(), bytes);
        }
    }

    #[test]
    fn late_cancel_does_not_reclassify_a_folder_error() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let done = run_backup(
            &tmp.path().join("out"),
            &[("documents".into(), Err("來源無法讀取".into()))],
            Ok(&[]),
            None,
            &cancel,
            &mut |event| {
                if event.starts_with("備份 1/1") {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &mut |_| {},
        )
        .unwrap();

        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(read_manifest(&done.directory).unwrap().status, "partial");
        let log = assert_backup_ending(&done, BackupStatus::Partial, "備份已結束，部分項目未完成");
        assert!(log.contains("來源無法讀取"));
        assert!(done.message.contains("未完成的資料夾：1 個（共 1 個）"));
        assert!(
            done.message
                .contains("文件：有缺漏，已備份 0 個檔案，1 筆例外")
        );
    }

    #[test]
    fn cancelled_backup_lists_unstarted_folders_and_cancelled_bookmarks() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ready_package = None;
        let done = run_backup(
            &tmp.path().join("out"),
            &[
                ("documents".into(), Ok(tmp.path().join("documents"))),
                ("desktop".into(), Ok(tmp.path().join("desktop"))),
            ],
            Ok(&[("Chrome".into(), tmp.path().join("chrome"))]),
            None,
            &AtomicBool::new(true),
            &mut |_| {},
            &mut |package| {
                assert!(ready_package.replace(package.to_owned()).is_none());
                assert!(package.join("drive_C").is_dir());
                assert!(package.join("drive_D").is_dir());
            },
        )
        .unwrap();

        assert_eq!(ready_package.as_deref(), Some(done.directory.as_path()));
        let m = read_manifest(&done.directory).unwrap();
        assert_eq!(m.status, "cancelled");
        assert!(m.folders.iter().all(|item| item.status == "pending"));
        assert_backup_ending(&done, BackupStatus::Cancelled, "備份已取消");
        assert!(done.message.contains("未完成的資料夾：2 個（共 2 個）"));
        assert!(done.message.contains("文件：未執行"));
        assert!(done.message.contains("桌面：未執行"));
        assert!(done.message.contains("書籤問題：1 項"));
        assert!(done.message.contains("Chrome 書籤：已取消"));
    }

    #[test]
    fn result_log_creation_failure_remains_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let destination = tmp.path().join("out");
        let result = run_backup(
            &destination,
            &[("documents".into(), Ok(tmp.path().join("documents")))],
            Ok(&[]),
            None,
            &AtomicBool::new(false),
            &mut |_| {
                let package = fs::read_dir(&destination).unwrap().next().unwrap().unwrap();
                fs::create_dir(package.path().join(BACKUP_RESULT)).unwrap();
            },
            &mut |_| {},
        );

        assert!(result.is_err());
        let package = fs::read_dir(destination).unwrap().next().unwrap().unwrap();
        assert_eq!(read_manifest(&package.path()).unwrap().status, "running");
    }

    #[test]
    fn concurrent_runs_from_one_host_create_distinct_directories() {
        use std::collections::HashSet;
        use std::sync::Barrier;
        let tmp = tempfile::tempdir().unwrap();
        let destination = tmp.path().join("shared");
        let barrier = Barrier::new(12);
        let paths = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..12)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        new_package(&destination, &[], "同一台電腦").unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<HashSet<_>>()
        });
        assert_eq!(paths.len(), 12);
        assert!(paths.iter().all(|path| path.is_dir()));
    }

    #[test]
    fn a_failed_profile_is_reported_without_losing_other_bookmarks_or_documents() {
        let tmp = tempfile::tempdir().unwrap();
        let chrome = tmp.path().join("User Data");
        let documents = tmp.path().join("documents");
        for path in [
            chrome.join("Default"),
            chrome.join("Profile 2"),
            documents.clone(),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        let roots = serde_json::json!({
            "bookmark_bar":{"type":"folder","name":"Bookmarks bar","children":[
                {"type":"url","name":"公務網站","url":"https://example.test/office"}
            ]},
            "other":{"type":"folder","name":"Other bookmarks","children":[]},
            "synced":{"type":"folder","name":"Mobile bookmarks","children":[]}
        });
        fs::write(
            chrome.join("Local State"),
            r#"{"profile":{"info_cache":{"Default":{"name":"工作"},"Profile 2":{"name":"其他"}}}}"#,
        )
        .unwrap();
        fs::write(
            chrome.join("Default/Bookmarks"),
            serde_json::to_vec(&serde_json::json!({"version":1,"roots":roots})).unwrap(),
        )
        .unwrap();
        fs::write(chrome.join("Profile 2/Bookmarks"), b"broken json").unwrap();
        fs::write(documents.join("note"), b"documents continue").unwrap();
        let browsers = [
            ("Chrome".into(), chrome),
            ("Edge".into(), tmp.path().join("absent")),
        ];
        let local = [("documents".into(), Ok(documents))];
        let mut checkpoint = false;
        let done = run_backup(
            &tmp.path().join("out"),
            &local,
            Ok(&browsers),
            None,
            &AtomicBool::new(false),
            &mut |event| {
                if event.starts_with("備份 1/1") {
                    let directory = fs::read_dir(tmp.path().join("out"))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    let bytes = fs::read(directory.join(MANIFEST)).unwrap();
                    let m: Manifest = serde_json::from_slice(&bytes).unwrap();
                    checkpoint = m.bookmarks.iter().any(|b| {
                        b.count == 1 && b.path.as_ref().is_some_and(|f| directory.join(f).is_file())
                    });
                }
            },
            &mut |_| {},
        )
        .unwrap();
        assert!(
            checkpoint,
            "bookmarks must already be saved when file copying starts"
        );
        let p = &done.directory;
        assert_eq!(
            fs::read(p.join("Data/documents/note")).unwrap(),
            b"documents continue"
        );
        let m = read_manifest(p).unwrap();
        assert_eq!(m.status, "partial");
        assert!(
            m.bookmarks.iter().any(|b| b.profile_dir == "Profile 2"
                && matches!(b.status.as_str(), "failed" | "partial"))
        );
        let log = assert_backup_ending(&done, BackupStatus::Partial, "備份已結束，部分項目未完成");
        assert!(done.message.contains("未完成的資料夾：0 個（共 1 個）"));
        assert!(done.message.contains("書籤問題：1 項"));
        assert!(done.message.contains("Chrome／其他 書籤："));
        assert!(log.contains("已匯出 1 筆"));
        assert!(log.contains("未能匯出") || log.contains("部分匯出"));
    }
}
