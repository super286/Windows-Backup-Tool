//! Windows may select a newly added printer even when Add-Printer never sets a default.
use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    thread,
    time::{Duration, Instant},
};
#[link(name = "winspool")]
unsafe extern "system" {
    fn GetDefaultPrinterW(name: *mut u16, length: *mut u32) -> i32;
    fn SetDefaultPrinterW(name: *const u16) -> i32;
}
pub fn current_default_printer() -> Result<Option<OsString>, String> {
    let mut buf = vec![0u16; 32768];
    let mut length = buf.len() as u32;
    if unsafe { GetDefaultPrinterW(buf.as_mut_ptr(), &mut length) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(2) {
            return Ok(None);
        }
        return Err(format!("無法讀取目前帳戶預設印表機：{e}"));
    }
    let end = buf
        .iter()
        .position(|c| *c == 0)
        .ok_or("Windows 回報無效的預設印表機名稱")?;
    Ok((end > 0).then(|| OsString::from_wide(&buf[..end])))
}
fn same(a: &OsStr, b: &OsStr) -> bool {
    let lhs: Vec<_> = a.encode_wide().collect();
    let rhs: Vec<_> = b.encode_wide().collect();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            a: *const u16,
            alen: i32,
            b: *const u16,
            blen: i32,
            ignore_case: i32,
        ) -> i32;
    }
    unsafe {
        CompareStringOrdinal(
            lhs.as_ptr(),
            lhs.len() as i32,
            rhs.as_ptr(),
            rhs.len() as i32,
            1,
        ) == 2
    }
}
fn needs_reset(before: &OsStr, current: Option<&OsStr>, added: &[String]) -> bool {
    current.is_some_and(|c| !same(before, c) && added.iter().any(|s| same(c, OsStr::new(s))))
}
/// Run under the affected account. A concurrent selection of an unrelated printer wins.
/// No default is ever assigned for a user who had none before the operation.
pub fn preserve_default_printer(before: Option<&OsStr>, added: &[String]) -> Result<bool, String> {
    let Some(before) = before else {
        return Ok(false);
    };
    if added.is_empty() {
        return Ok(false);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let current = current_default_printer()?;
        if needs_reset(before, current.as_deref(), added) {
            if !needs_reset(before, current_default_printer()?.as_deref(), added) {
                return Ok(false);
            }
            let old: Vec<_> = before.encode_wide().chain(Some(0)).collect();
            if unsafe { SetDefaultPrinterW(old.as_ptr()) } == 0 {
                return Err(format!(
                    "無法恢復原預設印表機「{}」：{}",
                    before.to_string_lossy(),
                    io::Error::last_os_error()
                ));
            }
            if current_default_printer()?
                .as_deref()
                .is_some_and(|s| same(s, before))
            {
                return Ok(true);
            }
            return Err(format!(
                "變更後無法核對原預設印表機「{}」",
                before.to_string_lossy()
            ));
        }
        if !current.as_deref().is_some_and(|s| same(s, before)) || Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(150))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resets_only_a_newly_created_queue_that_replaced_a_prior_default() {
        let added = vec!["Brother".into()];
        let old = OsStr::new("Original");
        assert!(needs_reset(old, Some(OsStr::new("BROTHER")), &added));
        for current in [None, Some(old), Some(OsStr::new("Unrelated"))] {
            assert!(!needs_reset(old, current, &added))
        }
    }
}
