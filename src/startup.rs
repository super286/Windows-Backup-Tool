//! Backup's initial UAC prompt and handoff. No backup package exists at this point.
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_CANCELLED, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, GetExitCodeProcess, OpenEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONWARNING, MB_YESNO, MessageBoxW, SW_SHOWNORMAL,
};

const HANDOFF: &str = "--backup-uac=";
const WRONG_ACCOUNT: u8 = 20;
const STARTUP_FAILED: u8 = 21;

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

fn event_name(id: &str) -> Vec<u16> {
    wide(format!(r"Local\WindowsBackupTool-UAC-{id}"))
}

fn handoff_id(arg: &str) -> Option<&str> {
    let id = arg.strip_prefix(HANDOFF)?;
    (id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

fn handle(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
}

fn message(text: &str, flags: u32) -> i32 {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide("換機備份工具").as_ptr(),
            flags,
        )
    }
}

fn child(id: &str) -> ExitCode {
    if pc_transfer::check_interactive_identity().is_err() {
        return ExitCode::from(WRONG_ACCOUNT);
    }
    if !matches!(pc_transfer::current_process_elevated(), Ok(true)) {
        return ExitCode::from(STARTUP_FAILED);
    }
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, event_name(id).as_ptr()) };
    let Ok(event) = handle(event) else {
        return ExitCode::from(STARTUP_FAILED);
    };
    if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
        return ExitCode::from(STARTUP_FAILED);
    }
    drop(event);
    crate::ui::run(false);
    ExitCode::SUCCESS
}

enum Launch {
    ChildReady,
    CanContinue(String),
}

fn launch_error(error: &io::Error) -> Launch {
    Launch::CanContinue(if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
        "已取消 Windows 管理員授權。".into()
    } else {
        format!("Windows 未能以管理員權限開啟備份工具：{error}")
    })
}

fn launch() -> Result<Launch, String> {
    let exe = std::env::current_exe().map_err(|e| format!("無法取得程式位置：{e}"))?;
    let exe = wide(exe);
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|e| format!("無法準備提權交接：{e}"))?;
    let id = format!("{:032x}", u128::from_be_bytes(random));
    let name = event_name(&id);
    let event = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
    let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let event = handle(event).map_err(|e| format!("無法建立提權交接通知：{e}"))?;
    if existing {
        return Err("建立提權交接通知時發生命名衝突，請重新開啟程式。".into());
    }
    let verb = wide("runas");
    let args = wide(format!("{HANDOFF}{id}"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..unsafe { std::mem::zeroed() }
    };
    let hr = unsafe {
        CoInitializeEx(
            null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if hr < 0 {
        return Err(format!("無法初始化 Windows 授權視窗（{hr:#010x}）。"));
    }
    let launched = unsafe { ShellExecuteExW(&mut info) } != 0;
    let error = io::Error::last_os_error();
    unsafe { CoUninitialize() };
    if !launched {
        return Ok(launch_error(&error));
    }
    // Shell accepted the request. Only offer a fallback if this child has exited;
    // an unresponsive child could still start later and must not cause a second UI.
    let process =
        handle(info.hProcess).map_err(|_| "已送出授權要求，無法追蹤新視窗。".to_owned())?;
    wait_for_child(&event, &process, 60_000)
}

fn wait_for_child(
    event: &OwnedHandle,
    process: &impl AsRawHandle,
    timeout_ms: u32,
) -> Result<Launch, String> {
    let handles = [event.as_raw_handle(), process.as_raw_handle()];
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) } {
        WAIT_OBJECT_0 => Ok(Launch::ChildReady),
        result if result == WAIT_OBJECT_0 + 1 => {
            let mut code = 0;
            let known = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } != 0;
            Ok(Launch::CanContinue(
                if known && code == WRONG_ACCOUNT as u32 {
                    "無法確認提升後的帳號就是桌面登入帳號。".into()
                } else {
                    "提升權限的備份工具未能完成啟動。".into()
                },
            ))
        }
        WAIT_TIMEOUT => {
            Err("提升權限的程式逾時未回報。請檢查是否有備份視窗，再決定是否重新開啟。".into())
        }
        _ => Err(format!("無法確認提權結果：{}", io::Error::last_os_error())),
    }
}

fn open_local_ui(
    identity: Result<(), String>,
    elevated: Result<bool, String>,
    launch: impl FnOnce() -> Result<Launch, String>,
    confirm_fallback: impl FnOnce(&str) -> bool,
) -> Result<bool, String> {
    identity?;
    if elevated? {
        return Ok(true);
    }
    match launch()? {
        Launch::ChildReady => Ok(false),
        Launch::CanContinue(reason) => Ok(confirm_fallback(&reason)),
    }
}

pub fn run() -> ExitCode {
    if let Some(arg) = std::env::args_os().nth(1)
        && let Some(id) = arg.to_str().and_then(handoff_id)
    {
        return child(id);
    }
    match open_local_ui(
        pc_transfer::check_interactive_identity(),
        pc_transfer::current_process_elevated(),
        launch,
        |reason| {
            let prompt = format!(
                "{reason}\n\n要改用目前登入帳號的一般權限繼續嗎？部分檔案或印表機驅動可能無法匯出。選「否」會結束程式。"
            );
            message(&prompt, MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING) == IDYES
        },
    ) {
        Ok(open) => {
            if open {
                crate::ui::run(false);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            message(&error, MB_ICONERROR);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_child_exit_without_acknowledgement_offers_fallback() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let ready = handle(unsafe { CreateEventW(null(), 1, 0, null()) }).unwrap();
        let pending = handle(unsafe { CreateEventW(null(), 1, 0, null()) }).unwrap();
        assert!(wait_for_child(&ready, &pending, 0).is_err());

        let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe");
        let cwd = tempfile::tempdir().unwrap();
        let mut process = Command::new(cmd)
            .raw_arg("/d /c exit /b 20")
            .current_dir(cwd.path())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        assert!(matches!(
            wait_for_child(&ready, &process, 5000),
            Ok(Launch::CanContinue(reason)) if reason.contains("桌面登入帳號")
        ));
        process.wait().unwrap();
        // If a ready child immediately closed its own UI, its acknowledgement wins.
        assert_ne!(unsafe { SetEvent(ready.as_raw_handle()) }, 0);
        assert!(matches!(
            wait_for_child(&ready, &process, 0),
            Ok(Launch::ChildReady)
        ));
    }

    #[test]
    fn uac_cancellation_requires_explicit_consent_to_stay_in_original_process() {
        for approve in [true, false] {
            let decision = open_local_ui(
                Ok(()),
                Ok(false),
                || {
                    Ok(launch_error(&io::Error::from_raw_os_error(
                        ERROR_CANCELLED as i32,
                    )))
                },
                |reason| {
                    assert!(reason.contains("取消"));
                    approve
                },
            );
            assert_eq!(decision, Ok(approve));
        }
    }

    #[test]
    fn elevation_and_identity_fail_closed_without_launching_a_duplicate() {
        let never_launch = || panic!("must not launch another process");
        let no_fallback = |_: &str| panic!("must not offer a second UI");
        assert!(
            open_local_ui(Err("identity".into()), Ok(true), never_launch, no_fallback).is_err()
        );
        assert!(open_local_ui(Ok(()), Err("token".into()), never_launch, no_fallback).is_err());
        assert_eq!(
            open_local_ui(Ok(()), Ok(true), never_launch, no_fallback),
            Ok(true)
        );
        assert_eq!(
            open_local_ui(Ok(()), Ok(false), || Ok(Launch::ChildReady), no_fallback),
            Ok(false)
        );
        assert!(open_local_ui(Ok(()), Ok(false), || Err("timeout".into()), no_fallback).is_err());
    }

    #[test]
    fn handoff_accepts_only_a_fixed_size_hex_id() {
        let good = "00112233445566778899aabbccddeeff";
        assert_eq!(handoff_id(&format!("{HANDOFF}{good}")), Some(good));
        for bad in [
            "",
            "A",
            r"Local\event",
            "00112233445566778899aabbccddeeff extra",
        ] {
            assert!(handoff_id(&format!("{HANDOFF}{bad}")).is_none());
        }
    }
}
