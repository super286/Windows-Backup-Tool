use super::*;
use pc_transfer::printers::PrinterChoice;
use windows_sys::Win32::UI::Controls::*;

pub(super) const LIST: i32 = 620;
pub(super) const LABEL: i32 = 621;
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
    unsafe {
        let list = GetDlgItem(window, LIST);
        let style = LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_LABELTIP;
        SendMessageW(
            list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            style as usize,
            style as isize,
        );
        for (index, title) in ["印表機名稱", "還原範圍", "驅動程式", "連接埠"]
            .iter()
            .enumerate()
        {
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
        for id in [LIST, LABEL] {
            ShowWindow(GetDlgItem(window, id), SW_HIDE);
        }
    }
    Ok(())
}

pub(super) fn widths(list: HWND, width: i32) {
    unsafe {
        // Leave space for the native vertical scrollbar.
        let content = (width - GetSystemMetrics(SM_CXVSCROLL) - 4).max(530);
        for (index, size) in [
            content * 29 / 100,
            content * 34 / 100,
            content * 22 / 100,
            content * 15 / 100,
        ]
        .into_iter()
        .enumerate()
        {
            SendMessageW(list, LVM_SETCOLUMNWIDTH, index, size as isize);
        }
    }
}

pub(super) fn fill(window: HWND, choices: &[PrinterChoice]) -> Result<(), String> {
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
            for (column, value) in [&choice.detail, &choice.driver, &choice.port]
                .into_iter()
                .enumerate()
            {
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
    Ok(())
}

fn checked_rows(list: HWND) -> impl Iterator<Item = usize> {
    unsafe {
        (0..SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) as usize).filter(move |&row| {
            SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_STATEIMAGEMASK as isize) as u32
                == CHECKED
        })
    }
}

pub(super) fn checked_count(window: HWND) -> usize {
    checked_rows(unsafe { GetDlgItem(window, LIST) }).count()
}

pub(super) fn selected(window: HWND) -> Vec<String> {
    unsafe {
        let list = GetDlgItem(window, LIST);
        checked_rows(list)
            .map(|row| {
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
                        break String::from_utf16_lossy(&buf[..len]);
                    }
                    buf.resize(buf.len() * 2, 0);
                }
            })
            .collect()
    }
}

pub(super) fn count(window: HWND) -> usize {
    unsafe { SendMessageW(GetDlgItem(window, LIST), LVM_GETITEMCOUNT, 0, 0) as usize }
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
            fill(w, &rows).unwrap();
            assert_eq!(count(w), 81);
            assert_eq!(selected(w).len(), 81);
            let unchecked = LVITEMW {
                state: 1 << 12,
                stateMask: LVIS_STATEIMAGEMASK,
                ..zeroed()
            };
            for index in 0..80 {
                SendMessageW(
                    list,
                    LVM_SETITEMSTATE,
                    index,
                    &unchecked as *const _ as isize,
                );
            }
            assert_eq!(selected(w), ["事務機 80"]);
            fill(w, &rows[..2]).unwrap();
            assert_eq!(selected(w), ["事務機 0", "事務機 1"]);
            fill(w, &[]).unwrap();
            assert!(selected(w).is_empty());
            DestroyWindow(w);
        }
    }
}
