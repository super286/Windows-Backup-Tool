//! Read a selected backup without following links. Only a private copy under Windows
//! is ever passed to SetupAPI or PnPUtil.
use super::*;
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, Read},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, PathBuf, Prefix},
};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SP_INF_SIGNER_INFO_V2_W, SetupDiGetINFClassW, SetupVerifyInfFileW,
};
use windows_sys::Win32::{
    Foundation::GENERIC_READ,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
};
fn msg(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn plain(path: &Path, dir: bool) -> Result<File, String> {
    let f = OpenOptions::new()
        .access_mode(if dir {
            FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY
        } else {
            GENERIC_READ
        })
        .share_mode(if dir {
            FILE_SHARE_READ | FILE_SHARE_WRITE
        } else {
            FILE_SHARE_READ
        })
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| format!("{}：{e}", path.display()))?;
    let m = f.metadata().map_err(msg)?;
    if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (dir && !m.is_dir())
        || (!dir && !m.is_file())
    {
        return Err(format!(
            "拒絕重新分析點、連結或類型不符的路徑：{}",
            path.display()
        ));
    }
    Ok(f)
}
fn pin(path: &Path) -> Result<Vec<File>, String> {
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::UNC(_,_)|Prefix::VerbatimDisk(_)|Prefix::VerbatimUNC(_,_)))
    {
        return Err("備份需要本機或 UNC 完整路徑".into());
    }
    for part in path.components() {
        match part {
            Component::Normal(s) => crate::transfer::validate_name(s).map_err(msg)?,
            Component::CurDir | Component::ParentDir => return Err("不接受相對路徑元件".into()),
            _ => {}
        }
    }
    path.ancestors()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|p| plain(p, true))
        .collect()
}
pub(super) fn inventory(package: &Path) -> Result<Inventory, String> {
    let dir = package.join("Printers");
    let _guards = pin(&dir)?;
    let mut b = vec![];
    plain(&dir.join("inventory.json"), false)?
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut b)
        .map_err(msg)?;
    if b.len() > 16 * 1024 * 1024 {
        return Err("印表機清單過大".into());
    }
    serde_json::from_slice(&b).map_err(|e| format!("無法讀取印表機清單：{e}"))
}
fn inf_leaf(driver: &Row) -> Result<&OsStr, String> {
    let leaf = Path::new(field(driver, "InfPath"))
        .file_name()
        .ok_or("缺少原始 INF 名稱")?;
    crate::transfer::validate_name(leaf).map_err(msg)?;
    if !Path::new(leaf)
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("inf"))
    {
        return Err("原始 INF 名稱不符".into());
    }
    Ok(leaf)
}
fn source_dir(package: &Path, driver: &Row) -> Result<PathBuf, String> {
    let published = field(driver, "PublishedInf");
    if !drivers::is_oem(published)
        || !field(driver, "PackagePath")
            .eq_ignore_ascii_case(&format!("Printers/Drivers/{published}"))
    {
        return Err("套件路徑與 OEM 發行名稱不符".into());
    }
    Ok(package.join("Printers").join("Drivers").join(published))
}
pub(super) fn available(package: &Path, driver: &Row) -> Result<(), String> {
    let leaf = inf_leaf(driver)?;
    match field(driver, "PackageStatus") {
        "windows_inbox" => {
            if leaf.eq_ignore_ascii_case(field(driver, "PublishedInf"))
                && !drivers::is_oem(field(driver, "PublishedInf"))
            {
                Ok(())
            } else {
                Err("Windows 隨附 INF 名稱不一致".into())
            }
        }
        "exported" => {
            pin(&source_dir(package, driver)?)?;
            Ok(())
        }
        _ => Err("備份未含可用驅動套件".into()),
    }
}
struct StageCopy<'a> {
    cancel: &'a AtomicBool,
    inf: &'a OsStr,
    matches: Vec<PathBuf>,
    count: usize,
    bytes: u64,
}
impl StageCopy<'_> {
    fn copy(&mut self, src: &Path, dst: &Path, depth: usize) -> Result<(), String> {
        if depth > 24 {
            return Err("套件目錄深度過大".into());
        }
        let _guard = plain(src, true)?;
        for entry in fs::read_dir(src).map_err(msg)? {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("已取消".into());
            }
            let entry = entry.map_err(msg)?;
            let name = entry.file_name();
            crate::transfer::validate_name(&name).map_err(msg)?;
            self.count += 1;
            if self.count > 32768 {
                return Err("套件檔案數量過多".into());
            }
            let dest = dst.join(&name);
            if entry.file_type().map_err(msg)?.is_dir() {
                fs::create_dir(&dest).map_err(msg)?;
                self.copy(&entry.path(), &dest, depth + 1)?;
            } else {
                let mut input = plain(&entry.path(), false)?;
                let length = input.metadata().map_err(msg)?.len();
                self.bytes = self.bytes.checked_add(length).ok_or("套件過大")?;
                if self.bytes > 4 * 1024 * 1024 * 1024 {
                    return Err("套件超過 4 GiB".into());
                }
                let mut out = File::create_new(&dest).map_err(msg)?;
                let mut left = length;
                while left > 0 {
                    if self.cancel.load(Ordering::Relaxed) {
                        return Err("已取消".into());
                    }
                    let n = io::copy(&mut (&mut input).take(left.min(256 * 1024)), &mut out)
                        .map_err(msg)?;
                    if n == 0 {
                        return Err("套件內容變動".into());
                    }
                    left -= n;
                }
                if input.read(&mut [0]).map_err(msg)? != 0 {
                    return Err("套件長度變動".into());
                }
                if name.eq_ignore_ascii_case(self.inf) {
                    self.matches.push(dest)
                }
            }
        }
        Ok(())
    }
}
fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}
// Create the staging payload with an explicit protected DACL. An unelevated process
// running under the operator's own account must not replace checked package bytes.
fn private_payload(path: &Path) -> Result<File, String> {
    use windows_sys::Win32::{
        Foundation::LocalFree, Security::SECURITY_ATTRIBUTES, Storage::FileSystem::CreateDirectoryW,
    };
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            sd: *mut *mut std::ffi::c_void,
            size: *mut u32,
        ) -> i32;
    }
    let sddl: Vec<_> = "O:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut sd = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut sd,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(format!(
            "無法建立驅動暫存區權限：{}",
            io::Error::last_os_error()
        ));
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let ok = unsafe { CreateDirectoryW(wide(path).as_ptr(), &sa) };
    let error = io::Error::last_os_error();
    unsafe { LocalFree(sd) };
    if ok == 0 {
        return Err(format!("無法建立受保護的驅動暫存區：{error}"));
    }
    plain(path, true)
}
fn printer_class(inf: &Path) -> Result<(), String> {
    let mut guid = windows_sys::core::GUID::from_u128(0);
    let mut name = [0u16; 256];
    let ok = unsafe {
        SetupDiGetINFClassW(
            wide(inf).as_ptr(),
            &mut guid,
            name.as_mut_ptr(),
            name.len() as u32,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(format!(
            "無法辨認 INF 裝置類別：{}",
            io::Error::last_os_error()
        ));
    }
    // GUID_DEVCLASS_PRINTER, as distinct from ports, devices or other driver classes.
    if guid.data1 != 0x4d36e979
        || guid.data2 != 0xe325
        || guid.data3 != 0x11ce
        || guid.data4 != [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18]
    {
        return Err("INF 並非印表機裝置類別".into());
    }
    Ok(())
}
fn verify_signature(inf: &Path) -> Result<(), String> {
    let mut info: SP_INF_SIGNER_INFO_V2_W = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of_val(&info) as u32;
    if unsafe { SetupVerifyInfFileW(wide(inf).as_ptr(), std::ptr::null(), &mut info) } == 0 {
        return Err(format!(
            "Windows 未通過 INF 簽章或目錄檔驗證：{}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}
pub(super) fn prepare(
    package: &Path,
    driver: &Row,
    sys: &Path,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    available(package, driver)?;
    let windows = sys.parent().ok_or("找不到 Windows 目錄")?;
    let leaf = inf_leaf(driver)?;
    if field(driver, "PackageStatus") == "windows_inbox" {
        let published = windows.join("INF").join(leaf);
        let store = drivers::setup_path(&published, false)?;
        drivers::published_inf(sys, &store)?;
        printer_class(&store)?;
        return Ok(store);
    }
    let src = source_dir(package, driver)?;
    let _guards = pin(&src)?;
    let stage = tempfile::Builder::new()
        .prefix("PCTransfer-Driver-")
        .tempdir_in(windows)
        .map_err(msg)?;
    let _outer = plain(stage.path(), true)?;
    let payload = stage.path().join("payload");
    let _protected = private_payload(&payload)?;
    let mut copy = StageCopy {
        cancel,
        inf: leaf,
        matches: vec![],
        count: 0,
        bytes: 0,
    };
    copy.copy(&src, &payload, 0)?;
    let [inf] = copy.matches.as_slice() else {
        return Err("套件缺少唯一且符合備份紀錄的 INF".into());
    };
    if fs::metadata(inf).map_err(msg)?.len() > 16 * 1024 * 1024 {
        return Err("印表機 INF 過大".into());
    }
    printer_class(inf)?;
    verify_signature(inf)?;
    // Stage exactly one package without updating devices. Windows checks package file hashes
    // against its catalog before accepting the driver into its protected store.
    let mut cmd = Command::new(sys.join("pnputil.exe"));
    cmd.arg("/add-driver").arg(inf);
    command::command_output(cmd, sys, Duration::from_secs(180), cancel, false)?;
    // OEM numbers are assigned independently on each machine. Match the protected driver's
    // original file name and bytes plus its catalog, rather than the old PC's OEM number.
    let candidates = fs::read_dir(windows.join("INF")).map_err(msg)?;
    let expected = fs::read(inf).map_err(msg)?;
    let src_dir = inf.parent().ok_or("INF 位置無效")?;
    let catalogs = fs::read_dir(src_dir)
        .map_err(msg)?
        .filter_map(Result::ok)
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("cat"))
        })
        .collect::<Vec<_>>();
    if catalogs.is_empty() {
        return Err("找不到匯出 INF 的簽章目錄檔".into());
    }
    let mut matched = None;
    for ent in candidates {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let ent = ent.map_err(msg)?;
        if !drivers::is_oem(&ent.file_name().to_string_lossy())
            || ent.metadata().map_err(msg)?.len() != expected.len() as u64
            || fs::read(ent.path()).map_err(msg)? != expected
        {
            continue;
        }
        let store = drivers::setup_path(&ent.path(), false)?;
        if !store
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case(leaf))
        {
            continue;
        }
        drivers::published_inf(sys, &store)?;
        let parent = store.parent().ok_or("驅動存放區位置無效")?;
        let mut same = true;
        for cat in &catalogs {
            let size = cat.metadata().map_err(msg)?.len();
            if size > 128 * 1024 * 1024 {
                return Err("簽章目錄檔過大".into());
            }
            if !fs::metadata(parent.join(cat.file_name())).is_ok_and(|m| m.len() == size) {
                same = false;
                break;
            }
            let b = fs::read(cat.path()).map_err(msg)?;
            if !fs::read(parent.join(cat.file_name())).is_ok_and(|other| other == b) {
                same = false;
                break;
            }
        }
        if same && matched.replace(store).is_some() {
            return Err("新機中有多個符合來源的驅動套件".into());
        }
    }
    matched.ok_or("Windows 已處理套件，但無法核對新機的 INF 與簽章目錄檔".into())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "uses a supplied local test package, verifies the signature without installing it"]
    fn supplied_signed_printer_inf() {
        let p = std::env::var_os("PC_TRANSFER_QA_INF").expect("signed test INF");
        let p = Path::new(&p);
        printer_class(p).unwrap();
        verify_signature(p).unwrap();
    }
    #[test]
    fn rejects_unsigned_printer_inf_and_redirected_package_paths() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("unsigned.inf");
        fs::write(&path,"[Version]\r\nSignature=\"$Windows NT$\"\r\nClass=Printer\r\nClassGuid={4d36e979-e325-11ce-bfc1-08002be10318}\r\n").unwrap();
        assert!(verify_signature(&path).is_err());
        let row = Row::from([
            ("PublishedInf".into(), "oem1.inf".into()),
            ("PackagePath".into(), "../Printers/Drivers/oem1.inf".into()),
        ]);
        assert!(source_dir(base.path(), &row).is_err());
    }
}
