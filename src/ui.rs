use std::ffi::{OsStr, OsString};
use std::mem::zeroed;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;
#[path = "ui/printer_list.rs"]
mod printer_list;
use pc_transfer::printers::PrinterChoice;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::{Com::*, LibraryLoader::GetModuleHandleW};
use windows_sys::Win32::UI::Controls::{
    BST_CHECKED, EM_SETMARGINS, ICC_PROGRESS_CLASS, INITCOMMONCONTROLSEX, InitCommonControlsEx,
    PBM_SETMARQUEE, PBS_MARQUEE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const PACKAGE: i32 = 101;
const MANUAL_C: i32 = 102;
const MANUAL_D: i32 = 103;
const BROWSE: i32 = 201;
const BROWSE_C: i32 = 202;
const BROWSE_D: i32 = 203;
const ADJUST: i32 = 301;
const SELECTION: i32 = 403;
const PREVIEW_TIMER: usize = 2;
const SELECTION_TIMER: usize = 3;
const START: i32 = 302;
const CANCEL: i32 = 303;
const OPEN_FOLDER: i32 = 304;
const AUTO_CLOSE: i32 = 305;
const FINISH: i32 = 306;
const OPEN_MANUAL: i32 = 307;
const OUTPUT: i32 = 401;
const STATUS: i32 = 402;
const CAPTION: i32 = 501;
const C_LABEL: i32 = 502;
const D_LABEL: i32 = 503;
const HEADING: i32 = 504;
const SCOPE: i32 = 505;
const PROGRESS: i32 = 506;
const FOLDER_LABEL: i32 = 507;
const NAME_LABEL: i32 = 508;
const FOLDERS: [(i32, &str, &str); 6] = [
    (601, "desktop", "桌面"),
    (602, "documents", "文件"),
    (603, "downloads", "下載"),
    (604, "pictures", "圖片"),
    (605, "videos", "影片"),
    (606, "favorites", "我的最愛"),
];
const KEEP_NAME: i32 = 610;
const NAME_SETTINGS: i32 = 611;
const ACTION: u32 = WM_APP + 1;
const CLOSE_REQUEST: usize = 0xffff;

type PrinterJob = fn(
    &Path,
    &[String],
    &AtomicBool,
    &mut dyn FnMut(String),
) -> Result<pc_transfer::RestoreCompletion, String>;

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn set_text(window: HWND, value: impl AsRef<OsStr>) {
    unsafe { SetWindowTextW(window, wide(value).as_ptr()) };
}

fn edit_path(window: HWND, id: i32) -> Option<PathBuf> {
    unsafe {
        let edit = GetDlgItem(window, id);
        let mut buf = vec![0; GetWindowTextLengthW(edit) as usize + 1];
        let len = GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32);
        (len > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    }
}

fn checked(window: HWND, id: i32) -> bool {
    unsafe { SendMessageW(GetDlgItem(window, id), BM_GETCHECK, 0, 0) == BST_CHECKED as isize }
}

fn check(window: HWND, id: i32, on: bool) {
    unsafe {
        SendMessageW(GetDlgItem(window, id), BM_SETCHECK, usize::from(on), 0);
    }
}

fn display_text(output: &str) -> String {
    output.replace("\r\n", "\n").replace('\n', "\r\n")
}

struct UiFont(HFONT);
impl UiFont {
    fn new(height: i32, weight: u32) -> Self {
        Self(unsafe {
            CreateFontW(
                -height,
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.into(),
                OUT_DEFAULT_PRECIS.into(),
                CLIP_DEFAULT_PRECIS.into(),
                CLEARTYPE_QUALITY.into(),
                0,
                wide("Microsoft JhengHei UI").as_ptr(),
            )
        })
    }
    fn apply(&self, window: HWND, id: i32) {
        if !self.0.is_null() {
            unsafe {
                SendMessageW(GetDlgItem(window, id), WM_SETFONT, self.0 as usize, 1);
            }
        }
    }
}
impl Drop for UiFont {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteObject(self.0);
            }
        }
    }
}

fn dialog(window: HWND, title: &str, text: &str, style: u32) -> i32 {
    unsafe { MessageBoxW(window, wide(text).as_ptr(), wide(title).as_ptr(), style) }
}

fn open_backup_folder(window: HWND, path: &Path) -> Result<(), String> {
    let code = unsafe {
        ShellExecuteW(
            window,
            wide("open").as_ptr(),
            wide(path).as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if code <= 32 {
        return Err(format!(
            "無法開啟備份資料夾（Windows 代碼 {code}）：{}",
            path.display()
        ));
    }
    Ok(())
}

fn browse_folder(window: HWND, label: &str) -> Option<PathBuf> {
    unsafe {
        let title = wide(label);
        let options = BROWSEINFOW {
            hwndOwner: window,
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_NEWDIALOGSTYLE | BIF_RETURNONLYFSDIRS | BIF_EDITBOX,
            ..zeroed()
        };
        let item = SHBrowseForFolderW(&options);
        if item.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let ok = SHGetPathFromIDListEx(item, buf.as_mut_ptr(), buf.len() as u32, GPFIDL_DEFAULT);
        CoTaskMemFree(item.cast());
        if ok == 0 {
            dialog(
                window,
                "選擇資料夾",
                "請選擇可存取的檔案系統資料夾。",
                MB_ICONWARNING,
            );
            return None;
        }
        let len = buf.iter().position(|v| *v == 0)?;
        Some(PathBuf::from(OsString::from_wide(&buf[..len])))
    }
}

fn control(window: HWND, id: i32, kind: &str, name: &str, styles: u32) -> Result<(), String> {
    unsafe {
        let edit = kind == "EDIT";
        let child = CreateWindowExW(
            if edit { WS_EX_CLIENTEDGE } else { 0 },
            wide(kind).as_ptr(),
            wide(name).as_ptr(),
            WS_CHILD | WS_VISIBLE | styles,
            0,
            0,
            1,
            1,
            window,
            id as usize as HMENU,
            GetModuleHandleW(null()),
            null(),
        );
        if child.is_null() {
            return Err(format!("建立控制項失敗，代碼 {}", GetLastError()));
        }
        SendMessageW(
            child,
            WM_SETFONT,
            GetStockObject(DEFAULT_GUI_FONT) as usize,
            1,
        );
        Ok(())
    }
}

fn layout(window: HWND) {
    unsafe {
        let mut rect: RECT = zeroed();
        GetClientRect(window, &mut rect);
        let w = rect.right;
        let h = rect.bottom;
        let restore = !GetDlgItem(window, ADJUST).is_null();
        let move_to = |id, x, y, width, height| {
            let child = GetDlgItem(window, id);
            if !child.is_null() {
                MoveWindow(child, x, y, width, height, 1);
            }
        };
        if !restore {
            move_to(HEADING, 20, 15, w - 40, 36);
            move_to(SCOPE, 20, 56, w - 40, 25);
            move_to(CAPTION, 20, 94, 98, 24);
            move_to(PACKAGE, 120, 87, w - 235, 32);
            move_to(BROWSE, w - 104, 87, 84, 32);
            move_to(OUTPUT, 20, 133, w - 40, (h - 268).max(65));
            move_to(PROGRESS, 20, h - 125, w - 40, 8);
            move_to(AUTO_CLOSE, 20, h - 106, w - 204, 24);
            move_to(OPEN_FOLDER, 20, h - 79, w - 204, 24);
            move_to(OPEN_MANUAL, w - 172, h - 87, 152, 32);
            move_to(STATUS, 20, h - 41, (w - 298).max(145), 25);
            move_to(CANCEL, w - 258, h - 49, 108, 34);
            let finish = GetDlgItem(window, FINISH);
            let reviewing = GetWindowLongW(finish, GWL_STYLE) as u32 & WS_VISIBLE != 0;
            move_to(
                START,
                if reviewing { w - 268 } else { w - 140 },
                h - 49,
                120,
                34,
            );
            move_to(FINISH, w - 140, h - 49, 120, 34);
            return;
        }
        move_to(CAPTION, 16, 14, w - 32, 22);
        move_to(PACKAGE, 16, 39, w - 125, 29);
        move_to(BROWSE, w - 101, 38, 85, 31);
        let expanded = checked(window, ADJUST);
        let has_printers = expanded && printer_list::count(window) != 0;
        let show = |id, on| {
            ShowWindow(GetDlgItem(window, id), if on { SW_SHOWNA } else { SW_HIDE });
        };
        for id in [
            C_LABEL,
            D_LABEL,
            MANUAL_C,
            MANUAL_D,
            BROWSE_C,
            BROWSE_D,
            FOLDER_LABEL,
            NAME_LABEL,
            KEEP_NAME,
            NAME_SETTINGS,
        ]
        .into_iter()
        .chain(FOLDERS.iter().map(|t| t.0))
        {
            show(id, expanded);
        }
        show(printer_list::LABEL, has_printers);
        show(printer_list::LIST, has_printers);
        move_to(SELECTION, 16, 80, w - 32, 24);
        let mut y = 112;
        if expanded {
            move_to(FOLDER_LABEL, 16, y, 132, 22);
            let cell = (w - 158) / 6;
            for (i, (id, _, _)) in FOLDERS.iter().enumerate() {
                move_to(*id, 146 + i as i32 * cell, y - 2, cell, 25);
            }
            y += 31;
            for (label, edit, button) in
                [(C_LABEL, MANUAL_C, BROWSE_C), (D_LABEL, MANUAL_D, BROWSE_D)]
            {
                move_to(label, 16, y + 3, 145, 24);
                move_to(edit, 162, y, w - 280, 26);
                move_to(button, w - 101, y - 1, 85, 28);
                y += 32;
            }
            move_to(NAME_LABEL, 16, y + 2, 80, 23);
            move_to(KEEP_NAME, 106, y, 185, 25);
            move_to(NAME_SETTINGS, 296, y, w - 312, 25);
            y += 30;
            if has_printers {
                let height = ((h - 360) / 2).clamp(55, 155);
                move_to(printer_list::LABEL, 16, y, w - 32, 21);
                move_to(printer_list::LIST, 16, y + 22, w - 32, height);
                printer_list::widths(GetDlgItem(window, printer_list::LIST), w - 32);
                y += 28 + height;
            }
        }
        move_to(STATUS, 16, y, w - 32, 24);
        move_to(OUTPUT, 16, y + 25, w - 32, (h - y - 82).max(32));
        move_to(ADJUST, 16, h - 45, 150, 32);
        move_to(CANCEL, w - 248, h - 45, 108, 32);
        move_to(START, w - 128, h - 45, 112, 32);
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (w & 0xffff) as i32;
                let notification = (w >> 16) as u32;
                // Queue commands so nested native dialog messages never alias Rust UI state.
                if notification == BN_CLICKED
                    && (matches!(
                        id,
                        BROWSE
                            | BROWSE_C
                            | BROWSE_D
                            | ADJUST
                            | START
                            | CANCEL
                            | FINISH
                            | OPEN_MANUAL
                            | KEEP_NAME
                            | NAME_SETTINGS
                    ) || FOLDERS.iter().any(|(ctrl, _, _)| *ctrl == id))
                    || matches!(id, PACKAGE | MANUAL_C | MANUAL_D) && notification == EN_CHANGE
                {
                    PostMessageW(window, ACTION, id as usize, 0);
                }
                0
            }
            WM_CLOSE => {
                PostMessageW(window, ACTION, CLOSE_REQUEST, 0);
                0
            }
            WM_NOTIFY if l != 0 => {
                use windows_sys::Win32::UI::Controls::{LVN_ITEMCHANGED, NMHDR};
                let header = &*(l as *const NMHDR);
                if header.idFrom == printer_list::LIST as usize && header.code == LVN_ITEMCHANGED {
                    SetTimer(window, SELECTION_TIMER, 30, None);
                }
                0
            }
            WM_SIZE => {
                layout(window);
                0
            }
            WM_GETMINMAXINFO => {
                let limits = &mut *(l as *mut MINMAXINFO);
                limits.ptMinTrackSize = if GetDlgItem(window, HEADING).is_null() {
                    POINT { x: 660, y: 490 }
                } else {
                    POINT { x: 700, y: 490 }
                };
                0
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC if !GetDlgItem(window, HEADING).is_null() => {
                let dc = w as HDC;
                SetBkColor(dc, GetSysColor(COLOR_WINDOW));
                SetTextColor(dc, GetSysColor(COLOR_WINDOWTEXT));
                GetSysColorBrush(COLOR_WINDOW) as LRESULT
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(window, msg, w, l),
        }
    }
}

enum Operation {
    Preview(PathBuf),
    Backup(PathBuf),
    Restore(PathBuf, pc_transfer::MigrationSelection),
}

enum Finished {
    Preview(
        pc_transfer::RestorePreview,
        Result<Vec<PrinterChoice>, String>,
    ),
    Restore(pc_transfer::RestoreCompletion),
    Backup(pc_transfer::BackupCompletion),
}

struct Job {
    ready: mpsc::Receiver<PathBuf>,
    manual_directory: Option<PathBuf>,
    cancel: Arc<AtomicBool>,
    activity: Arc<Mutex<Option<String>>>,
    result: mpsc::Receiver<Result<Finished, String>>,
    preview: Option<PathBuf>,
    name_settings: bool,
    started: Instant,
    last_activity: Instant,
    displayed_seconds: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackupEnd {
    Complete,
    Retryable,
}

struct App {
    window: HWND,
    restore: bool,
    previewed: Option<PathBuf>,
    available: Vec<String>,
    job: Option<Job>,
    backup_end: Option<BackupEnd>,
    printer_job: Option<PrinterJob>,
    printer_warning: Option<String>,
}

impl App {
    fn text(&self, id: i32, text: impl AsRef<OsStr>) {
        unsafe {
            set_text(GetDlgItem(self.window, id), text);
        }
    }
    fn enable(&self, id: i32, on: bool) {
        unsafe {
            let child = GetDlgItem(self.window, id);
            if !child.is_null() {
                EnableWindow(child, on as i32);
            }
        }
    }
    fn refresh(&self) {
        let idle = self.job.is_none();
        for id in [
            PACKAGE,
            BROWSE,
            MANUAL_C,
            MANUAL_D,
            BROWSE_C,
            BROWSE_D,
            OPEN_FOLDER,
            AUTO_CLOSE,
        ] {
            self.enable(id, idle && self.backup_end != Some(BackupEnd::Complete));
        }
        let path = edit_path(self.window, PACKAGE);
        let preview_valid = path.is_some() && self.previewed == path;
        let can_start = if self.restore {
            let reading = self.job.as_ref().is_some_and(|j| j.preview.is_some());
            self.enable(PACKAGE, idle || reading);
            self.enable(BROWSE, idle || reading);
            self.enable(ADJUST, idle && preview_valid);
            self.enable(printer_list::LIST, idle && preview_valid);
            let printer_count = printer_list::checked_count(self.window);
            let folders = self.selected_folders().len();
            let manual = [MANUAL_C, MANUAL_D]
                .iter()
                .filter(|id| edit_path(self.window, **id).is_some())
                .count();
            let selected = folders + printer_count + manual;
            if preview_valid {
                let summary = if selected == 0 {
                    "目前未選取項目。可在「調整還原項目」勾選內容或指定人工補件目的地。".into()
                } else {
                    format!(
                        "已選個人資料夾 {folders} 項　印表機 {printer_count} 台　人工補件 {manual} 區"
                    )
                };
                self.text(SELECTION, summary);
            }
            for (ctrl, id, _) in FOLDERS {
                self.enable(
                    ctrl,
                    idle && preview_valid && self.available.iter().any(|s| s == id),
                );
            }
            for id in [KEEP_NAME, NAME_SETTINGS] {
                self.enable(id, idle && preview_valid);
            }
            preview_valid && selected != 0
        } else {
            path.is_some() && self.backup_end != Some(BackupEnd::Complete)
        };
        self.enable(START, idle && can_start);
        self.enable(
            CANCEL,
            self.job
                .as_ref()
                .is_some_and(|j| j.preview.is_none() && !j.cancel.load(Ordering::Relaxed)),
        );
        if self.restore {
            unsafe {
                ShowWindow(
                    GetDlgItem(self.window, CANCEL),
                    if self.job.as_ref().is_some_and(|j| j.preview.is_none()) {
                        SW_SHOWNA
                    } else {
                        SW_HIDE
                    },
                );
            }
        }
        if !self.restore {
            self.enable(
                OPEN_MANUAL,
                self.job
                    .as_ref()
                    .is_some_and(|j| j.manual_directory.is_some()),
            );
            unsafe {
                ShowWindow(
                    GetDlgItem(self.window, OPEN_MANUAL),
                    if idle { SW_HIDE } else { SW_SHOWNA },
                );
                ShowWindow(
                    GetDlgItem(self.window, CANCEL),
                    if idle { SW_HIDE } else { SW_SHOWNA },
                );
                let bar = GetDlgItem(self.window, PROGRESS);
                if (IsWindowVisible(bar) != 0) == idle {
                    ShowWindow(bar, if idle { SW_HIDE } else { SW_SHOWNA });
                    SendMessageW(bar, PBM_SETMARQUEE, usize::from(!idle), 45);
                }
            }
        }
    }
    fn selected_folders(&self) -> Vec<String> {
        FOLDERS
            .iter()
            .filter(|(ctrl, id, _)| {
                self.available.iter().any(|s| s == id) && checked(self.window, *ctrl)
            })
            .map(|(_, id, _)| (*id).into())
            .collect()
    }
    fn apply_folders(&mut self, folders: Vec<String>) {
        self.available = folders;
        for (ctrl, id, _) in FOLDERS {
            check(self.window, ctrl, self.available.iter().any(|s| s == id));
        }
        check(self.window, KEEP_NAME, true);
        check(self.window, NAME_SETTINGS, false);
    }
    fn start(&mut self, operation: Operation) {
        let cancel = Arc::new(AtomicBool::new(false));
        let activity = Arc::new(Mutex::new(None));
        let token = Arc::clone(&cancel);
        let updates = Arc::clone(&activity);
        let (send, result) = mpsc::channel();
        let (notify_ready, ready) = mpsc::channel();
        let preview = match &operation {
            Operation::Preview(p) => Some(p.clone()),
            _ => None,
        };
        let name_settings = matches!(&operation, Operation::Restore(_, s) if s.open_name_settings);
        let printer_job = self.printer_job;
        let launched = std::thread::Builder::new()
            .name("transfer-worker".into())
            .spawn(move || {
                let mut progress = |s| {
                    if let Ok(mut slot) = updates.lock() {
                        *slot = Some(s);
                    }
                };
                let outcome = match operation {
                    Operation::Preview(p) => pc_transfer::preview_options(&p).map(|details| {
                        let printers = if details.has_printer_inventory {
                            pc_transfer::printers::printer_choices(&p)
                        } else {
                            Ok(Vec::new())
                        };
                        Finished::Preview(details, printers)
                    }),
                    Operation::Backup(p) => pc_transfer::backup_outcome_with_ready(
                        &p,
                        &token,
                        &mut progress,
                        &mut |directory| {
                            let _ = notify_ready.send(directory.to_path_buf());
                        },
                    )
                    .map(Finished::Backup),
                    Operation::Restore(package, selection) => pc_transfer::restore_migration(
                        &package,
                        &selection,
                        &token,
                        &mut progress,
                        |path, names, cancel, progress| {
                            let install = printer_job.ok_or("無法啟動印表機還原工作")?;
                            install(path, names, cancel, progress)
                        },
                    )
                    .map(Finished::Restore),
                };
                let _ = send.send(outcome);
            });
        if let Err(e) = launched {
            dialog(self.window, "無法啟動工作", &e.to_string(), MB_ICONERROR);
            return;
        }
        let now = Instant::now();
        if !self.restore {
            self.backup_end = None;
            self.text(HEADING, "正在備份");
            self.text(SCOPE, "正在準備本次備份與人工補件目錄…");
            self.text(START, "開始備份");
            unsafe {
                ShowWindow(GetDlgItem(self.window, FINISH), SW_HIDE);
            }
            layout(self.window);
        }
        self.text(
            OUTPUT,
            if preview.is_some() {
                "正在讀取備份清單…"
            } else {
                "正在啟動，請稍候…"
            },
        );
        self.job = Some(Job {
            ready,
            manual_directory: None,
            cancel,
            activity,
            result,
            preview,
            name_settings,
            started: now,
            last_activity: now,
            displayed_seconds: None,
        });
        self.refresh();
        self.poll();
    }
    fn show_backup_end(&mut self, end: BackupEnd, title: &str, instruction: &str) {
        self.backup_end = Some(end);
        self.text(HEADING, title);
        self.text(SCOPE, instruction);
        let retry = end == BackupEnd::Retryable;
        self.text(START, "重試備份…");
        unsafe {
            ShowWindow(
                GetDlgItem(self.window, START),
                if retry { SW_SHOWNA } else { SW_HIDE },
            );
            let finish = GetDlgItem(self.window, FINISH);
            ShowWindow(finish, SW_SHOWNA);
            SetFocus(finish);
        }
        layout(self.window);
    }
    fn poll(&mut self) {
        if let Some(job) = self.job.as_mut()
            && let Ok(directory) = job.ready.try_recv()
        {
            job.manual_directory = Some(directory);
            self.text(
                SCOPE,
                "drive_C、drive_D 已就緒。按「開啟補件目錄」即可同時手工複製檔案。",
            );
            self.enable(OPEN_MANUAL, true);
        }
        let Some(job) = self.job.as_mut() else {
            return;
        };
        let result = match job.result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("背景工作意外中止，請檢查備份結果後再繼續。".to_owned()))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        };
        if let Some(result) = result {
            let preview = job.preview.clone();
            let name_settings = job.name_settings;
            let cancelled = job.cancel.load(Ordering::Relaxed);
            self.job = None;
            if preview.is_some() && preview != edit_path(self.window, PACKAGE) {
                self.refresh();
                return;
            }
            let (status, detail) = match result {
                Ok(Finished::Backup(done)) => {
                    use pc_transfer::BackupStatus::*;
                    let title = done.status.heading();
                    let (end, instruction) = match done.status {
                        Complete => (
                            BackupEnd::Complete,
                            "自動備份已完成，可以關閉視窗。若仍在手工複製，請等複製完成後再移走備份。",
                        ),
                        Partial => (
                            BackupEnd::Retryable,
                            "已備份的資料已保留。請先核對下方缺漏，必要時再重試。",
                        ),
                        Cancelled => (
                            BackupEnd::Retryable,
                            "本次作業已停止。可查看已備份的項目，或選擇重試。",
                        ),
                    };
                    self.show_backup_end(end, title, instruction);
                    let mut detail = done.message;
                    let checked = |id| unsafe {
                        SendMessageW(GetDlgItem(self.window, id), BM_GETCHECK, 0, 0)
                            == BST_CHECKED as isize
                    };
                    let mut open_failed = false;
                    if checked(OPEN_FOLDER)
                        && let Err(error) = open_backup_folder(self.window, &done.directory)
                    {
                        detail.push_str("\r\n");
                        detail.push_str(&error);
                        open_failed = true;
                    }
                    if checked(AUTO_CLOSE) && done.complete && !open_failed {
                        unsafe {
                            PostMessageW(self.window, WM_CLOSE, 0, 0);
                        }
                    }
                    (title, detail)
                }
                Ok(Finished::Preview(mut details, printers)) => {
                    self.previewed = preview;
                    self.apply_folders(details.folder_ids);
                    let mut warnings = Vec::new();
                    match printers {
                        Ok(rows) => {
                            for row in rows.iter().filter(|p| !p.available) {
                                warnings.push(format!("略過印表機 {}：{}", row.name, row.detail));
                            }
                            if rows.is_empty() && details.has_printer_inventory {
                                warnings.push("備份所記錄的印表機沒有可還原的清單項目。".into());
                            }
                            if let Err(error) = printer_list::fill(self.window, &rows) {
                                let _ = printer_list::fill(self.window, &[]);
                                warnings.push(error);
                            }
                        }
                        Err(error) => warnings.push(format!("無法讀取印表機清單：{error}")),
                    }
                    self.printer_warning = (!warnings.is_empty()).then(|| warnings.join("\r\n"));
                    if let Some(warning) = &self.printer_warning {
                        details.text.push_str("\r\n");
                        details.text.push_str(warning);
                    }
                    layout(self.window);
                    ("備份內容", details.text)
                }
                Ok(Finished::Restore(done)) => {
                    let mut detail = done.message;
                    if name_settings && done.complete && !cancelled {
                        let code = unsafe {
                            ShellExecuteW(
                                self.window,
                                wide("open").as_ptr(),
                                wide("ms-settings:about").as_ptr(),
                                null(),
                                null(),
                                SW_SHOWNORMAL,
                            )
                        } as isize;
                        if code <= 32 {
                            detail.push_str(&format!("\r\n無法開啟 Windows 名稱設定（代碼 {code}）。可到「設定 → 系統 → 關於」自行命名。"));
                        } else {
                            detail.push_str(
                                "\r\n已開啟 Windows 名稱設定。請在 Windows 中決定是否重新命名。",
                            );
                        }
                    } else if name_settings {
                        detail.push_str("\r\n還原有未完成項目或已取消，Windows 名稱設定未開啟。");
                    }
                    (
                        if cancelled {
                            "還原已取消"
                        } else if done.complete {
                            "還原完成"
                        } else {
                            "還原結束，有項目需要核對"
                        },
                        detail,
                    )
                }
                Err(detail) if name_settings => {
                    ("無法完成", format!("{detail}\r\nWindows 名稱設定未開啟。"))
                }
                Err(detail) if !self.restore => {
                    self.show_backup_end(
                        BackupEnd::Retryable,
                        "備份失敗",
                        "請查看下方原因，排除問題後可重試。",
                    );
                    ("備份失敗", detail)
                }
                Err(detail) => ("無法完成", detail),
            };
            self.text(STATUS, status);
            self.text(OUTPUT, display_text(&detail));
            self.refresh();
            return;
        }
        let activity = job.activity.lock().ok().and_then(|mut s| s.take());
        if activity.is_some() {
            job.last_activity = Instant::now();
        }
        let seconds = job.started.elapsed().as_secs();
        let since = job.last_activity.elapsed().as_secs();
        let changed = job.displayed_seconds != Some(seconds) || activity.is_some();
        job.displayed_seconds = Some(seconds);
        let on_cancel = job.cancel.load(Ordering::Relaxed);
        if changed {
            let phase = if on_cancel {
                "已收到取消要求，正在收尾"
            } else if job.preview.is_some() {
                "讀取預覽"
            } else {
                "執行中"
            };
            self.text(
                STATUS,
                format!("{phase}　經過 {seconds} 秒　距上次工作回報 {since} 秒"),
            );
        }
        if let Some(s) = activity {
            self.text(OUTPUT, display_text(&s));
        }
    }
    fn cancel(&mut self) {
        let Some(job) = self.job.as_ref() else {
            return;
        };
        if job.preview.is_none() {
            if !job.cancel.swap(true, Ordering::Relaxed) {
                self.text(STATUS, "已收到取消要求，正在等待目前工作安全收尾。");
            }
        } else {
            self.text(STATUS, "預覽仍在讀取，請等候結果。");
        }
        self.refresh();
    }
    fn reset_source(&mut self) {
        self.previewed = None;
        self.printer_warning = None;
        self.apply_folders(Vec::new());
        let _ = printer_list::fill(self.window, &[]);
        self.text(MANUAL_C, "");
        self.text(MANUAL_D, "");
        check(self.window, ADJUST, false);
        self.text(ADJUST, "調整還原項目");
        self.text(SELECTION, "");
        self.text(OUTPUT, "");
        self.text(STATUS, "選擇備份資料夾後會自動讀取內容。");
        layout(self.window);
        self.refresh();
    }

    fn read_source(&mut self) {
        // Keep the latest edit queued while an older SMB preview finishes.
        if self.job.is_some() {
            return;
        }
        unsafe {
            KillTimer(self.window, PREVIEW_TIMER);
        }
        if let Some(path) = edit_path(self.window, PACKAGE) {
            if !path.is_absolute() {
                self.text(STATUS, "請輸入完整的備份路徑，或按「瀏覽」選取資料夾。");
            } else if self.previewed.as_ref() != Some(&path) {
                self.start(Operation::Preview(path));
            }
        }
    }

    fn choose_source(&mut self, path: &Path) {
        self.reset_source();
        self.text(PACKAGE, path.as_os_str());
        self.read_source();
    }

    fn action(&mut self, id: usize) {
        if id == CLOSE_REQUEST {
            if self.job.as_ref().is_some_and(|j| j.preview.is_none()) {
                self.cancel();
            } else {
                unsafe {
                    DestroyWindow(self.window);
                }
            }
            return;
        }
        let id = id as i32;
        let reading = self.job.as_ref().is_some_and(|j| j.preview.is_some());
        if self.restore && (self.job.is_none() || reading) {
            match id {
                PACKAGE => {
                    let path = edit_path(self.window, PACKAGE);
                    // A successful browser selection also posts EN_CHANGE.
                    if self.previewed == path && path.is_some()
                        || reading
                            && self.job.as_ref().and_then(|j| j.preview.as_ref()) == path.as_ref()
                    {
                        return;
                    }
                    self.reset_source();
                    unsafe {
                        SetTimer(self.window, PREVIEW_TIMER, 420, None);
                    }
                    return;
                }
                BROWSE => {
                    if let Some(path) = browse_folder(self.window, "選擇備份資料夾") {
                        self.choose_source(&path);
                    }
                    return;
                }
                _ => {}
            }
        }
        if let Some(job) = self.job.as_ref() {
            if id == CANCEL {
                self.cancel();
            } else if id == OPEN_MANUAL
                && let Some(path) = job.manual_directory.as_deref()
                && let Err(error) = open_backup_folder(self.window, path)
            {
                dialog(self.window, "開啟補件目錄", &error, MB_ICONWARNING);
            }
            return;
        }
        if !self.restore {
            if id == FINISH && self.backup_end.is_some() {
                unsafe {
                    DestroyWindow(self.window);
                }
                return;
            }
            if self.backup_end == Some(BackupEnd::Complete) {
                return;
            }
        }
        let path = edit_path(self.window, PACKAGE);
        match id {
            ADJUST if self.restore => {
                self.text(
                    ADJUST,
                    if checked(self.window, ADJUST) {
                        "收合還原項目"
                    } else {
                        "調整還原項目"
                    },
                );
                layout(self.window);
            }
            BROWSE | BROWSE_C | BROWSE_D => {
                let (edit, label) = match id {
                    BROWSE_C => (MANUAL_C, "選擇人工 C 區內容要放回的位置"),
                    BROWSE_D => (MANUAL_D, "選擇人工 D 區內容要放回的位置"),
                    _ => (
                        PACKAGE,
                        if self.restore {
                            "選擇要還原的備份資料夾"
                        } else {
                            "選擇儲存備份的位置"
                        },
                    ),
                };
                if let Some(p) = browse_folder(self.window, label) {
                    self.text(edit, p.as_os_str());
                }
            }
            START => {
                let Some(p) = path else {
                    return;
                };
                if !p.is_absolute() {
                    dialog(
                        self.window,
                        "資料夾位置",
                        "請輸入完整路徑或使用「瀏覽」。",
                        MB_ICONWARNING,
                    );
                    return;
                }
                if self.restore {
                    if self.previewed.as_ref() != Some(&p) {
                        return;
                    }
                    let printers = printer_list::selected(self.window);
                    let skipped_all_printers =
                        printers.is_empty() && printer_list::count(self.window) > 0;
                    let selection = pc_transfer::MigrationSelection {
                        folders: self.selected_folders(),
                        printers,
                        manual_c: edit_path(self.window, MANUAL_C),
                        manual_d: edit_path(self.window, MANUAL_D),
                        open_name_settings: checked(self.window, NAME_SETTINGS),
                        printer_warning: if skipped_all_printers {
                            None
                        } else {
                            self.printer_warning.clone()
                        },
                    };
                    if selection.folders.is_empty()
                        && selection.printers.is_empty()
                        && selection.manual_c.is_none()
                        && selection.manual_d.is_none()
                    {
                        return;
                    }
                    if [selection.manual_c.as_deref(), selection.manual_d.as_deref()]
                        .into_iter()
                        .flatten()
                        .any(|v| !v.is_absolute())
                    {
                        dialog(
                            self.window,
                            "人工補件目的地",
                            "請指定完整的資料夾路徑，或清空欄位以略過。",
                            MB_ICONWARNING,
                        );
                        return;
                    }
                    self.start(Operation::Restore(p, selection));
                } else {
                    if self.backup_end == Some(BackupEnd::Retryable)
                        && dialog(
                            self.window,
                            "確認重試備份",
                            "要重新執行一次完整備份嗎？程式會建立新的備份資料夾，保留上一次的結果。",
                            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
                        ) != IDYES
                    {
                        return;
                    }
                    self.start(Operation::Backup(p));
                }
            }
            _ => {}
        }
        self.refresh();
    }
}

fn open(restore: bool, printer_job: Option<PrinterJob>) -> Result<(), String> {
    unsafe {
        {
            let init = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: if restore {
                    windows_sys::Win32::UI::Controls::ICC_LISTVIEW_CLASSES
                } else {
                    ICC_PROGRESS_CLASS
                },
            };
            if InitCommonControlsEx(&init) == 0 {
                return Err("無法初始化 Windows 進度控制項。".into());
            }
        }
        let instance = GetModuleHandleW(null());
        let class = wide("WesPcTransferWindow");
        // Each binary embeds its own multi-size application icon at resource ID 1.
        let icon = |width, height| {
            LoadImageW(
                instance,
                std::ptr::without_provenance(1),
                IMAGE_ICON,
                GetSystemMetrics(width),
                GetSystemMetrics(height),
                LR_SHARED,
            )
        };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hIcon: icon(SM_CXICON, SM_CYICON),
            hIconSm: icon(SM_CXSMICON, SM_CYSMICON),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetSysColorBrush(if restore { COLOR_BTNFACE } else { COLOR_WINDOW }),
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(format!("註冊視窗失敗，代碼 {}", GetLastError()));
        }
        let (mut x, mut y) = (CW_USEDEFAULT, CW_USEDEFAULT);
        let (mut width, mut height) = if restore { (860, 690) } else { (900, 650) };
        let mut area: RECT = zeroed();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0) != 0 {
            width = width.min(area.right - area.left);
            height = height.min(area.bottom - area.top);
            x = area.left + (area.right - area.left - width) / 2;
            y = area.top + (area.bottom - area.top - height) / 2;
        }
        let window = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            class.as_ptr(),
            wide(if restore {
                concat!("換機還原 ", env!("CARGO_PKG_VERSION"))
            } else {
                concat!("通用 Windows 備份工具 ", env!("CARGO_PKG_VERSION"))
            })
            .as_ptr(),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return Err(format!("建立視窗失敗，代碼 {}", GetLastError()));
        }
        let edit = WS_TABSTOP | ES_AUTOHSCROLL as u32;
        let button = WS_TABSTOP | BS_PUSHBUTTON as u32;
        if !restore {
            control(window, HEADING, "STATIC", "通用 Windows 備份工具", 0)?;
            let access = match pc_transfer::current_process_elevated() {
                Ok(true) => "系統管理員",
                Ok(false) => "一般使用者",
                Err(_) => "權限未確認",
            };
            control(
                window,
                SCOPE,
                "STATIC",
                &format!("執行身分：{access}。備份書籤、個人檔案及印表機；開始後可同步補件。"),
                0,
            )?;
        }
        control(
            window,
            CAPTION,
            "STATIC",
            if restore {
                "備份資料夾"
            } else {
                "目的地根目錄"
            },
            0,
        )?;
        control(window, PACKAGE, "EDIT", "", edit)?;
        control(window, BROWSE, "BUTTON", "瀏覽…", button)?;
        if restore {
            for (label, id, browse, title) in [
                (C_LABEL, MANUAL_C, BROWSE_C, "人工 C 區（選填）"),
                (D_LABEL, MANUAL_D, BROWSE_D, "人工 D 區（選填）"),
            ] {
                control(window, label, "STATIC", title, 0)?;
                control(window, id, "EDIT", "", edit)?;
                control(window, browse, "BUTTON", "瀏覽…", button)?;
            }
            control(window, FOLDER_LABEL, "STATIC", "個人資料夾", 0)?;
            for (id, _, title) in FOLDERS {
                control(
                    window,
                    id,
                    "BUTTON",
                    title,
                    WS_TABSTOP | BS_AUTOCHECKBOX as u32,
                )?;
            }
            control(window, NAME_LABEL, "STATIC", "電腦名稱", 0)?;
            control(
                window,
                KEEP_NAME,
                "BUTTON",
                "保留新電腦目前的名稱",
                WS_TABSTOP | WS_GROUP | BS_AUTORADIOBUTTON as u32,
            )?;
            control(
                window,
                NAME_SETTINGS,
                "BUTTON",
                "還原後開啟 Windows 名稱設定，由我命名",
                BS_AUTORADIOBUTTON as u32,
            )?;
            check(window, KEEP_NAME, true);
        }
        control(
            window,
            STATUS,
            "STATIC",
            if restore {
                "請選擇要還原的備份資料夾。"
            } else {
                "按下開始，在目的地建立本次備份資料夾。"
            },
            WS_GROUP,
        )?;
        control(
            window,
            OUTPUT,
            "EDIT",
            "",
            WS_VSCROLL | WS_TABSTOP | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
        )?;
        if restore {
            printer_list::create(window)?;
            control(window, SELECTION, "STATIC", "", 0)?;
            control(
                window,
                ADJUST,
                "BUTTON",
                "調整還原項目",
                WS_TABSTOP | (BS_AUTOCHECKBOX | BS_PUSHLIKE) as u32,
            )?;
        } else {
            control(window, FINISH, "BUTTON", "關閉", button)?;
            ShowWindow(GetDlgItem(window, FINISH), SW_HIDE);
            control(window, OPEN_MANUAL, "BUTTON", "開啟補件目錄", button)?;
            ShowWindow(GetDlgItem(window, OPEN_MANUAL), SW_HIDE);
            control(window, PROGRESS, "msctls_progress32", "", PBS_MARQUEE)?;
            ShowWindow(GetDlgItem(window, PROGRESS), SW_HIDE);
            let check = WS_TABSTOP | BS_AUTOCHECKBOX as u32;
            control(
                window,
                AUTO_CLOSE,
                "BUTTON",
                "備份成功後自動關閉程式",
                check,
            )?;
            control(
                window,
                OPEN_FOLDER,
                "BUTTON",
                "完成後開啟本次備份資料夾",
                check,
            )?;
            SendMessageW(
                GetDlgItem(window, OPEN_FOLDER),
                BM_SETCHECK,
                BST_CHECKED as usize,
                0,
            );
            match pc_transfer::default_backup_destination() {
                Ok(p) => set_text(GetDlgItem(window, PACKAGE), p.as_os_str()),
                Err(e) => set_text(
                    GetDlgItem(window, STATUS),
                    format!("無法取得程式位置，請選擇目的地。{e}"),
                ),
            }
        }
        control(
            window,
            START,
            "BUTTON",
            if restore {
                "開始還原"
            } else {
                "開始備份"
            },
            WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
        )?;
        control(window, CANCEL, "BUTTON", "取消工作", button)?;
        let body_font = UiFont::new(16, FW_NORMAL);
        let heading_font = UiFont::new(27, FW_SEMIBOLD);
        if restore {
            for id in [
                CAPTION,
                PACKAGE,
                BROWSE,
                C_LABEL,
                D_LABEL,
                MANUAL_C,
                MANUAL_D,
                BROWSE_C,
                BROWSE_D,
                FOLDER_LABEL,
                NAME_LABEL,
                KEEP_NAME,
                NAME_SETTINGS,
                printer_list::LABEL,
                printer_list::LIST,
                SELECTION,
                STATUS,
                OUTPUT,
                ADJUST,
                START,
                CANCEL,
            ]
            .into_iter()
            .chain(FOLDERS.iter().map(|(ctrl, _, _)| *ctrl))
            {
                body_font.apply(window, id);
            }
        } else {
            for id in [
                SCOPE,
                CAPTION,
                PACKAGE,
                BROWSE,
                OUTPUT,
                AUTO_CLOSE,
                OPEN_FOLDER,
                STATUS,
                START,
                CANCEL,
                FINISH,
                OPEN_MANUAL,
            ] {
                body_font.apply(window, id);
            }
            heading_font.apply(window, HEADING);
            for id in [PACKAGE, OUTPUT] {
                SendMessageW(
                    GetDlgItem(window, id),
                    EM_SETMARGINS,
                    (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
                    (8 << 16) | 8,
                );
            }
        }
        layout(window);
        let mut app = App {
            window,
            restore,
            previewed: None,
            available: Vec::new(),
            job: None,
            backup_end: None,
            printer_job,
            printer_warning: None,
        };
        app.refresh();
        let mut source_scan = None;
        if restore {
            DragAcceptFiles(window, 1);
            if let Some(path) = std::env::args_os()
                .nth(1)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                app.choose_source(&path);
            } else {
                let (send, receive) = mpsc::channel();
                if std::thread::Builder::new()
                    .name("locate-backup".into())
                    .spawn(move || {
                        let _ = send.send(pc_transfer::default_restore_source());
                    })
                    .is_ok()
                {
                    source_scan = Some(receive);
                }
            }
        }
        if SetTimer(window, 1, 200, None) == 0 {
            return Err("無法建立進度更新計時器。".into());
        }
        ShowWindow(window, SW_SHOW);
        SetFocus(GetDlgItem(
            window,
            if !restore && IsWindowEnabled(GetDlgItem(window, START)) != 0 {
                START
            } else {
                PACKAGE
            },
        ));
        let mut msg: MSG = zeroed();
        loop {
            let received = GetMessageW(&mut msg, null_mut(), 0, 0);
            if received == 0 {
                return Ok(());
            }
            if received < 0 {
                return Err(format!("無法讀取視窗訊息，代碼 {}", GetLastError()));
            }
            if msg.hwnd == window && msg.message == ACTION {
                if matches!(msg.wParam as i32, PACKAGE | BROWSE) {
                    source_scan = None;
                }
                app.action(msg.wParam);
                continue;
            }
            if msg.hwnd == window && msg.message == WM_DROPFILES && restore {
                let drop = msg.wParam as HDROP;
                let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
                if count == 1 && app.job.as_ref().is_none_or(|j| j.preview.is_some()) {
                    let len = DragQueryFileW(drop, 0, null_mut(), 0);
                    let mut buf = vec![0; len as usize + 1];
                    if DragQueryFileW(drop, 0, buf.as_mut_ptr(), len + 1) == len && len != 0 {
                        source_scan = None;
                        app.choose_source(Path::new(&OsString::from_wide(&buf[..len as usize])));
                    }
                }
                DragFinish(drop);
                continue;
            }
            if msg.hwnd == window && msg.message == WM_TIMER {
                if msg.wParam == SELECTION_TIMER {
                    KillTimer(window, SELECTION_TIMER);
                    app.refresh();
                    continue;
                }
                if msg.wParam == PREVIEW_TIMER {
                    app.read_source();
                    continue;
                }
                if let Some(result) = source_scan.as_ref().and_then(|rx| rx.try_recv().ok()) {
                    source_scan = None;
                    if edit_path(window, PACKAGE).is_none() {
                        match result {
                            Ok(Some(path)) => app.choose_source(&path),
                            Ok(None) => {}
                            Err(error) => {
                                app.text(STATUS, format!("未能自動找出備份，請按「瀏覽」。{error}"))
                            }
                        }
                    }
                }
                app.poll();
                continue;
            }
            if IsDialogMessageW(window, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

// Backup and Restore share this native window implementation, with separate entry points.
#[allow(dead_code)]
pub fn run(restore: bool) {
    run_app(restore, None);
}

#[allow(dead_code)]
pub fn run_restore_with_printer_job(printer_job: PrinterJob) {
    run_app(true, Some(printer_job));
}

fn run_app(restore: bool, printer_job: Option<PrinterJob>) {
    let hr = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
    if hr < 0 {
        dialog(
            null_mut(),
            "換機工具",
            &format!("資料夾選擇器無法初始化（{hr:#010x}）。"),
            MB_ICONERROR,
        );
        return;
    }
    if let Err(e) = open(restore, printer_job) {
        dialog(null_mut(), "換機工具", &e, MB_ICONERROR);
    }
    unsafe {
        CoUninitialize();
    }
}
