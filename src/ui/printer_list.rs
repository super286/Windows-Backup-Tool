use super::*;
use pc_transfer::printers::PrinterChoice;
use windows_sys::Win32::UI::Controls::*;

pub(super) const LIST: i32 = 620;
pub(super) const LABEL: i32 = 621;
pub(super) const INSTALL: i32 = 308;
const PREVIEW_ARG: &str = "--printer-preview";
const CHECKED: u32 = 2 << 12;

pub(super) fn create(window: HWND) -> Result<(), String> {
    control(window, LABEL, "STATIC", "可還原的印表機（逐台勾選）", 0)?;
    control(
        window,
        LIST,
        "SysListView32",
        "",
        WS_BORDER | WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL,
    )?;
    control(
        window,
        INSTALL,
        "BUTTON",
        "還原所選印表機…",
        WS_TABSTOP | BS_PUSHBUTTON as u32,
    )?;
    unsafe {
        let list = GetDlgItem(window, LIST);
        let style = LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_LABELTIP;
        SendMessageW(
            list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            style as usize,
            style as isize,
        );
        for (index, title) in ["印表機名稱", "驅動程式", "連接埠"].iter().enumerate() {
            let mut title = wide(title);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH,
                pszText: title.as_mut_ptr(),
                cx: 160,
                ..zeroed()
            };
            if SendMessageW(list, LVM_INSERTCOLUMNW, index, &column as *const _ as isize) < 0 {
                return Err("建立印表機清單欄位失敗。".into());
            }
        }
        for id in [LIST, LABEL, INSTALL] {
            ShowWindow(GetDlgItem(window, id), SW_HIDE);
        }
    }
    Ok(())
}

pub(super) fn widths(list: HWND, width: i32) {
    unsafe {
        // Leave space for the native vertical scrollbar.
        let content = (width - GetSystemMetrics(SM_CXVSCROLL) - 4).max(300);
        for (index, size) in [content * 42 / 100, content * 34 / 100, content * 24 / 100]
            .into_iter()
            .enumerate()
        {
            SendMessageW(list, LVM_SETCOLUMNWIDTH, index, size as isize);
        }
    }
}

pub(super) fn fill(
    window: HWND,
    choices: &[PrinterChoice],
    requested: &[String],
) -> Result<(), String> {
    unsafe {
        let list = GetDlgItem(window, LIST);
        SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
        for (index, choice) in choices.iter().filter(|c| c.available).enumerate() {
            let mut name = wide(&choice.name);
            let mut item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: index as i32,
                pszText: name.as_mut_ptr(),
                ..zeroed()
            };
            let row = SendMessageW(list, LVM_INSERTITEMW, 0, &item as *const _ as isize);
            if row < 0 {
                return Err("無法顯示全部可還原的印表機。".into());
            }
            for (column, value) in [&choice.driver, &choice.port].into_iter().enumerate() {
                let mut value = wide(value);
                item.iSubItem = column as i32 + 1;
                item.pszText = value.as_mut_ptr();
                SendMessageW(
                    list,
                    LVM_SETITEMTEXTW,
                    row as usize,
                    &item as *const _ as isize,
                );
            }
            if requested.contains(&choice.name) {
                let state = LVITEMW {
                    state: CHECKED,
                    stateMask: LVIS_STATEIMAGEMASK,
                    ..zeroed()
                };
                SendMessageW(
                    list,
                    LVM_SETITEMSTATE,
                    row as usize,
                    &state as *const _ as isize,
                );
            }
        }
        let show = if SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) > 0 {
            SW_SHOWNA
        } else {
            SW_HIDE
        };
        for id in [LIST, LABEL, INSTALL] {
            ShowWindow(GetDlgItem(window, id), show);
        }
    }
    layout(window);
    Ok(())
}

pub(super) fn selected(window: HWND) -> Vec<String> {
    unsafe {
        let list = GetDlgItem(window, LIST);
        let mut names = Vec::new();
        for row in 0..SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) as usize {
            if SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_STATEIMAGEMASK as isize) as u32
                == CHECKED
            {
                let mut buf = vec![0u16; 256];
                loop {
                    let item = LVITEMW {
                        pszText: buf.as_mut_ptr(),
                        cchTextMax: buf.len() as i32,
                        ..zeroed()
                    };
                    let len = SendMessageW(list, LVM_GETITEMTEXTW, row, &item as *const _ as isize)
                        as usize;
                    if len + 1 < buf.len() {
                        names.push(String::from_utf16_lossy(&buf[..len]));
                        break;
                    }
                    buf.resize(buf.len() * 2, 0);
                }
            }
        }
        names
    }
}

// Use the Windows command-line quoting rules. ShellExecute receives the executable
// path separately; neither the package nor a printer name is interpreted by a shell.
fn quoted(text: &OsStr) -> Vec<u16> {
    let slash = b'\\' as u16;
    let quote = b'"' as u16;
    let mut result = vec![quote];
    let mut pending = 0;
    for c in text.encode_wide() {
        if c == slash {
            pending += 1;
        } else {
            result.extend(std::iter::repeat_n(
                slash,
                if c == quote { 2 * pending + 1 } else { pending },
            ));
            result.push(c);
            pending = 0;
        }
    }
    result.extend(std::iter::repeat_n(slash, 2 * pending));
    result.push(quote);
    result
}

pub(super) fn elevated_preview(
    window: HWND,
    package: &Path,
    names: &[String],
) -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut args: Vec<u16> = format!("{PREVIEW_ARG} ").encode_utf16().collect();
    args.extend(quoted(package.as_os_str()));
    let encoded = serde_json::to_string(names).map_err(|e| e.to_string())?;
    let selection = quoted(OsStr::new(&encoded));
    let limit = 32_767usize.saturating_sub(exe.as_os_str().encode_wide().count() + 6);
    if args.len() >= limit {
        return Err("備份路徑過長。請以系統管理員身分開啟 Restore.exe，再選取此備份。".into());
    }
    let sent = args.len() + selection.len() + 2 < limit;
    if sent {
        args.push(b' ' as u16);
        args.extend(selection);
    }
    args.push(0);
    let code = unsafe {
        ShellExecuteW(
            window,
            wide("runas").as_ptr(),
            wide(exe).as_ptr(),
            args.as_ptr(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if code <= 32 {
        return Err("Windows 未開啟管理員視窗。仍可在此視窗還原個人檔案，或稍後再試。".into());
    }
    Ok(sent)
}

pub(super) fn requested_preview() -> Option<(PathBuf, Vec<String>)> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != PREVIEW_ARG {
        return None;
    }
    let path = PathBuf::from(args.next()?);
    if !path.is_absolute() {
        return None;
    }
    let names = args
        .next()
        .and_then(|s| serde_json::from_str(&s.to_string_lossy()).ok())
        .unwrap_or_default();
    Some((path, names))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_one_queue_can_be_checked_and_new_preview_drops_previous_checks() {
        unsafe {
            let init = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES,
            };
            assert_ne!(InitCommonControlsEx(&init), 0);
            let w = CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                wide("Restore test").as_ptr(),
                WS_POPUP,
                0,
                0,
                800,
                600,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!w.is_null());
            control(w, MANUAL_C, "EDIT", "", 0).unwrap();
            create(w).unwrap();
            let rows = (0..82)
                .map(|i| PrinterChoice {
                    name: format!("事務機 {i}"),
                    driver: "測試驅動".into(),
                    port: "USB001".into(),
                    available: i != 81,
                    detail: String::new(),
                })
                .collect::<Vec<_>>();
            let list = GetDlgItem(w, LIST);
            fill(w, &rows, &[]).unwrap();
            assert_eq!(SendMessageW(list, LVM_GETITEMCOUNT, 0, 0), 81);
            assert!(selected(w).is_empty());
            let checked = LVITEMW {
                state: CHECKED,
                stateMask: LVIS_STATEIMAGEMASK,
                ..zeroed()
            };
            SendMessageW(list, LVM_SETITEMSTATE, 80, &checked as *const _ as isize);
            assert_eq!(selected(w), ["事務機 80"]);
            fill(w, &rows, &["事務機 2".into(), "事務機 81".into()]).unwrap();
            assert_eq!(selected(w), ["事務機 2"]);
            fill(w, &[], &[]).unwrap();
            assert!(selected(w).is_empty());
            DestroyWindow(w);
        }
    }

    #[test]
    fn preview_arguments_round_trip_unicode_spaces_unc_and_quotes() {
        use windows_sys::Win32::Foundation::LocalFree;
        let path = OsStr::new(r"\\NAS\部門 共用\套件\");
        let names = ["一樓 \"A\"", "研發\\設計", "A & B"];
        let json = serde_json::to_string(&names).unwrap();
        let mut command: Vec<u16> = "Restore.exe --printer-preview ".encode_utf16().collect();
        command.extend(quoted(path));
        command.push(32);
        command.extend(quoted(OsStr::new(&json)));
        command.push(0);
        unsafe {
            let mut argc = 0;
            let argv = CommandLineToArgvW(command.as_ptr(), &mut argc);
            assert!(!argv.is_null());
            assert_eq!(argc, 4);
            for (i, expected) in [(2, path), (3, OsStr::new(&json))] {
                let ptr = *argv.add(i);
                let mut length = 0;
                while *ptr.add(length) != 0 {
                    length += 1;
                }
                assert_eq!(
                    std::slice::from_raw_parts(ptr, length),
                    expected.encode_wide().collect::<Vec<_>>()
                );
            }
            LocalFree(argv.cast());
        }
    }
}
