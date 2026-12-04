use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, FileTimes, ReadDir},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

/// Counts refer to successfully verified file entries; bytes counts newly copied data.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TransferReport {
    pub copied: u64,
    pub identical: u64,
    pub bytes: u64,
    pub verified_bytes: u64,
    pub errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_document_links: Vec<String>,
    pub cancelled: bool,
    pub destination_failed: bool,
    pub conflicts: u64,
}

/// Preserve the origin of device-wide errors; a read failure on the old computer
/// should not prevent later readable source files from being rescued.
#[derive(Debug)]
struct DestinationFailure(io::Error);

impl std::fmt::Display for DestinationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "目的磁碟無法繼續寫入：{}", self.0)
    }
}
impl std::error::Error for DestinationFailure {}

fn destination_error(error: io::Error) -> io::Error {
    let kind = error.kind();
    let unavailable = matches!(
        kind,
        io::ErrorKind::StorageFull
            | io::ErrorKind::QuotaExceeded
            | io::ErrorKind::ReadOnlyFilesystem
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NotConnected
    ) || (cfg!(windows)
        && matches!(
            error.raw_os_error(),
            Some(
                19 | 21
                    | 29
                    | 39
                    | 53
                    | 55
                    | 59
                    | 64
                    | 67
                    | 112
                    | 121
                    | 1005
                    | 1117
                    | 1167
                    | 1201
                    | 1231
                    | 1232
                    | 1295
            )
        ));
    if unavailable {
        io::Error::new(kind, DestinationFailure(error))
    } else {
        error
    }
}
fn destination_unavailable(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<DestinationFailure>())
}
#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FileAttributeTagInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            a: *const u16,
            a_len: i32,
            b: *const u16,
            b_len: i32,
            ignore_case: i32,
        ) -> i32;
    }
    pub(super) fn equal(a: &OsStr, b: &OsStr) -> bool {
        let a: Vec<u16> = a.encode_wide().collect();
        let b: Vec<u16> = b.encode_wide().collect();
        unsafe {
            CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) == 2
        }
    }

    // Keep ancestors open while traversing. Directory handles prohibit replacement;
    // inspecting the object itself avoids following a junction before validating it.
    pub(super) fn inspect(path: &Path, directory: bool) -> io::Result<File> {
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
            .share_mode(if directory {
                FILE_SHARE_READ | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE
            } else {
                FILE_SHARE_READ
            })
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let attr = attributes(&file)?;
        // Only Cloud Files family tags are admitted. They don't redirect the pathname.
        if attr.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && attr.ReparseTag & !0xf000 != 0x9000_001a
        {
            return Err(io::Error::other("無法安全處理這個重新分析點或連結"));
        }
        if (attr.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory {
            return Err(io::Error::other("檔案或資料夾類型不符"));
        }
        Ok(file)
    }

    fn attributes(file: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
        let mut attr = std::mem::MaybeUninit::<FILE_ATTRIBUTE_TAG_INFO>::uninit();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                attr.as_mut_ptr().cast(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { attr.assume_init() })
    }

    // Windows deliberately denies LIST_DIRECTORY on the old Documents junctions.
    // Inspect the link itself, keeping it pinned while reading the stored target.
    fn matches_shell_junction(link: &Path, expected: &Path) -> io::Result<bool> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
        };
        const SHELL_FLAGS: u32 = FILE_ATTRIBUTE_HIDDEN
            | FILE_ATTRIBUTE_SYSTEM
            | FILE_ATTRIBUTE_DIRECTORY
            | FILE_ATTRIBUTE_REPARSE_POINT;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa000_0003;
        let guard = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)?;
        let attr = attributes(&guard)?;
        if attr.FileAttributes & SHELL_FLAGS != SHELL_FLAGS
            || attr.ReparseTag != IO_REPARSE_TAG_MOUNT_POINT
        {
            return Ok(false);
        }
        let target = fs::read_link(link)?;
        Ok(target == expected || fs::canonicalize(expected).is_ok_and(|p| target == p))
    }

    pub(super) fn is_document_alias(link: &Path) -> bool {
        let Some(name) = link.file_name() else {
            return false;
        };
        let Some((_, id)) = [
            ("My Music", "music"),
            ("My Pictures", "pictures"),
            ("My Videos", "videos"),
        ]
        .into_iter()
        .find(|(alias, _)| name == *alias) else {
            return false;
        };
        let Ok(documents) = crate::platform::known_folder("documents") else {
            return false;
        };
        link.parent() == Some(documents.as_path())
            && crate::platform::known_folder(id)
                .is_ok_and(|expected| matches_shell_junction(link, &expected).unwrap_or(false))
    }

    pub(super) fn identity(file: &File) -> io::Result<Option<(u64, u64)>> {
        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let info = unsafe { info.assume_init() };
        let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
        Ok((index != 0).then_some((info.dwVolumeSerialNumber as u64, index)))
    }

    pub(super) fn apply_visibility(
        file: &File,
        source: &fs::Metadata,
        preserve_hidden: bool,
    ) -> io::Result<()> {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO, FileBasicInfo,
            SetFileInformationByHandle,
        };
        let original = file.metadata()?.file_attributes();
        let hidden = preserve_hidden && source.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
        if (original & FILE_ATTRIBUTE_HIDDEN != 0) == hidden {
            return Ok(());
        }
        let mut desired = original & !(FILE_ATTRIBUTE_NORMAL | FILE_ATTRIBUTE_HIDDEN);
        if hidden {
            desired |= FILE_ATTRIBUTE_HIDDEN;
        } else if desired == 0 {
            desired = FILE_ATTRIBUTE_NORMAL;
        }
        let basic = FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: desired,
        };
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_ref(&basic).cast(),
                std::mem::size_of_val(&basic) as u32,
            )
        };
        if ok == 0 {
            Err(io::Error::other(format!(
                "無法設定目的檔案的隱藏屬性：{}",
                io::Error::last_os_error()
            )))
        } else {
            Ok(())
        }
    }

    pub(super) fn verified_local_size(file: &File, size: u64) -> io::Result<()> {
        use std::os::windows::fs::MetadataExt;
        let meta = file.metadata()?;
        let attr = meta.file_attributes();
        if meta.len() != size
            || attr & FILE_ATTRIBUTE_OFFLINE != 0
            || (attr & FILE_ATTRIBUTE_REPARSE_POINT != 0
                && attr & (FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
                    != 0)
        {
            return Err(io::Error::other("目的檔案長度不符或資料仍需從雲端取得"));
        }
        Ok(())
    }

    #[cfg(test)]
    mod document_alias_tests {
        use super::*;
        use std::process::Command;

        #[test]
        fn requires_hidden_system_junction_and_expected_target_under_real_documents() {
            let disk = tempfile::tempdir().unwrap();
            let expected = disk.path().join("Music");
            fs::create_dir(&expected).unwrap();
            let link = disk.path().join("My Music");
            fs::create_dir(&link).unwrap();
            assert!(!matches_shell_junction(&link, &expected).unwrap());
            fs::remove_dir(&link).unwrap();
            let make_link = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command",
                    "New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_TARGET -ErrorAction Stop | Out-Null"])
                .env("TEST_LINK", &link).env("TEST_TARGET", &expected)
                .output().unwrap();
            assert!(
                make_link.status.success(),
                "{}",
                String::from_utf8_lossy(&make_link.stderr)
            );
            assert!(!matches_shell_junction(&link, &expected).unwrap());
            assert!(
                Command::new("attrib.exe")
                    .args(["+h", "+s", "/l"])
                    .arg(&link)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(matches_shell_junction(&link, &expected).unwrap());
            assert!(!matches_shell_junction(&link, &disk.path().join("elsewhere")).unwrap());
            assert!(
                !is_document_alias(&link),
                "an unrelated Documents tree must not be excluded"
            );
        }

        #[test]
        #[ignore = "read-only check on Windows profiles with all three legacy Documents junctions"]
        fn recognizes_installed_windows_document_aliases() {
            let folder = crate::platform::known_folder("documents").unwrap();
            for name in ["My Music", "My Pictures", "My Videos"] {
                assert!(is_document_alias(&folder.join(name)), "{name}");
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    pub(super) fn apply_visibility(_: &File, _: &fs::Metadata, _: bool) -> io::Result<()> {
        Ok(())
    }
    pub(super) fn verified_local_size(file: &File, size: u64) -> io::Result<()> {
        if file.metadata()?.len() != size {
            return Err(io::Error::other("目的檔案長度不符"));
        }
        Ok(())
    }

    pub(super) fn equal(a: &OsStr, b: &OsStr) -> bool {
        a == b
    }
    pub(super) fn inspect(path: &Path, directory: bool) -> io::Result<File> {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink()
            || (directory && !meta.is_dir())
            || (!directory && !meta.is_file())
        {
            return Err(io::Error::other("不支援的連結或檔案類型"));
        }
        File::open(path)
    }
    pub(super) fn identity(file: &File) -> io::Result<Option<(u64, u64)>> {
        let meta = file.metadata()?;
        Ok(Some((meta.dev(), meta.ino())))
    }
}

fn validate(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|x| matches!(x, Component::ParentDir)) {
        return Err(io::Error::other("請使用不含上層跳轉的完整路徑"));
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(),
            Prefix::Disk(_) | Prefix::UNC(_, _) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)))
        {
            return Err(io::Error::other("不支援裝置路徑"));
        }
        for part in path.components() {
            if let Component::Normal(name) = part {
                validate_name(name)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_name(name: &OsStr) -> io::Result<()> {
    let text = name.to_string_lossy();
    let base = text
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let numbered_device = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if text.is_empty()
        || text.ends_with(['.', ' '])
        || text.contains([':', '<', '>', '|', '"', '*', '?', '/', '\\'])
        || text.chars().any(char::is_control)
        || numbered_device
        || matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
    {
        return Err(io::Error::other("Windows 無法安全辨識此名稱"));
    }
    Ok(())
}

struct Ancestor {
    path: PathBuf,
    id: Option<(u64, u64)>,
    _guard: File,
}

pub(crate) fn pin_output_directory(path: &Path) -> io::Result<impl Drop> {
    directory_chain(path, true)
}

fn directory_chain(path: &Path, create: bool) -> io::Result<Vec<Ancestor>> {
    validate(path)?;
    let paths: Vec<_> = path.ancestors().collect();
    let mut result = Vec::new();
    for p in paths.into_iter().rev() {
        let guard = match platform::inspect(p, true) {
            Ok(guard) => guard,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                match fs::create_dir(p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                platform::inspect(p, true)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        };
        result.push(Ancestor {
            path: p.to_owned(),
            id: platform::identity(&guard)?,
            _guard: guard,
        });
    }
    Ok(result)
}

fn prefix_of(a: &Path, b: &Path) -> bool {
    let mut b = b.components();
    a.components().all(|a| {
        b.next()
            .is_some_and(|b| platform::equal(a.as_os_str(), b.as_os_str()))
    })
}

fn contains(a: &Path, aa: &[Ancestor], b: &Path, bb: &[Ancestor]) -> bool {
    if prefix_of(a, b) {
        return true;
    }
    // Compare suffixes from matching physical ancestors, including paths entered
    // through a mapped drive or short filename with a not-yet-created final path.
    aa.iter().any(|x| {
        x.id.is_some()
            && bb.iter().any(|y| {
                x.id == y.id
                    && prefix_of(
                        a.strip_prefix(&x.path).unwrap(),
                        b.strip_prefix(&y.path).unwrap(),
                    )
            })
    })
}

fn separate(a: &Path, aa: &[Ancestor], b: &Path, bb: &[Ancestor]) -> io::Result<()> {
    if contains(a, aa, b, bb) || contains(b, bb, a, aa) {
        return Err(io::Error::other("來源與目的地重疊"));
    }
    Ok(())
}

fn manual_destination(
    package: &Path,
    pkg: &[Ancestor],
    destination: &Path,
    dest: &[Ancestor],
) -> io::Result<()> {
    if pkg.last().is_none_or(|p| p.path != package) {
        return Err(io::Error::other("找不到備份資料夾"));
    }
    if contains(package, pkg, destination, dest) {
        return Err(io::Error::other("人工資料不得寫入備份資料夾"));
    }
    // Without physical directory identities a second spelling or drive mapping
    // could conceal that the destination is within the package.
    if pkg.iter().chain(dest).any(|a| a.id.is_none()) {
        return Err(io::Error::other(
            "無法核對目錄實體身分，請改選可驗證的目的地",
        ));
    }
    Ok(())
}

/// For manual areas, the destination may be an ancestor of the package (drive root).
/// Each top-level entry on this route is checked again before traversal.
pub fn check_manual_target(package: &Path, destination: &Path) -> Result<(), String> {
    let check = || -> io::Result<()> {
        let pkg = directory_chain(package, false)?;
        let dest = directory_chain(destination, false)?;
        manual_destination(package, &pkg, destination, &dest)
    };
    check().map_err(|e| format!("{} → {}：{e}", package.display(), destination.display()))
}
/// Check the existing directory chain without creating a missing suffix.
pub fn check_root(path: &Path) -> Result<(), String> {
    directory_chain(path, false)
        .map(|_| ())
        .map_err(|e| format!("{}：{e}", path.display()))
}

/// Read-only preflight. Both paths may have nonexistent trailing directories.
pub fn check_separate(source: &Path, destination: &Path) -> Result<(), String> {
    let check = || -> io::Result<()> {
        let a = directory_chain(source, false)?;
        let b = directory_chain(destination, false)?;
        separate(source, &a, destination, &b)
    };
    check().map_err(|e| format!("{} → {}：{e}", source.display(), destination.display()))
}

fn is_run_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if crate::naming::is_modern_run_name(name) {
        return true;
    }
    let Some((time, sequence)) = name
        .strip_prefix("PC-Backup-")
        .and_then(|s| s.split_once('-'))
    else {
        return false;
    };
    !time.is_empty()
        && time.bytes().all(|c| c.is_ascii_digit())
        && sequence.len() == 3
        && sequence.bytes().all(|c| c.is_ascii_digit())
}

fn validate_package_location(root: &Path, package: &Path) -> io::Result<()> {
    if package.parent() != Some(root) || !package.file_name().is_some_and(is_run_name) {
        return Err(io::Error::other("備份必須使用目的地內獨立的新執行目錄"));
    }
    Ok(())
}

/// Unlike a plain recursive copy, backing up into a source is allowed because
/// traversal explicitly excludes this run. A source within the run is invalid.
pub fn check_backup_package(
    source: &Path,
    output_root: &Path,
    package: &Path,
) -> Result<(), String> {
    let check = || {
        validate_package_location(output_root, package)?;
        let sources = directory_chain(source, false)?;
        let packages = directory_chain(package, false)?;
        if contains(package, &packages, source, &sources) {
            return Err(io::Error::other("來源位於本次備份目錄內"));
        }
        Ok(())
    };
    check().map_err(|e| format!("{} → {}：{e}", source.display(), package.display()))
}

#[derive(Clone, Copy)]
enum Operation<'a> {
    Ordinary,
    Manual(&'a Path),
    Backup { root: &'a Path, package: &'a Path },
}

fn existing_run(path: &Path) -> bool {
    // Require both marker files and a parseable format-1 manifest. A user's
    // ordinary folder with a similar name must still be backed up.
    let Ok(_directory) = platform::inspect(path, true) else {
        return false;
    };
    if !fs::symlink_metadata(path.join("backup-session.lock")).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let manifest = path.join(crate::MANIFEST);
    let Ok(handle) = platform::inspect(&manifest, false) else {
        return false;
    };
    if !handle.metadata().is_ok_and(|m| m.len() <= 1024 * 1024) {
        return false;
    }
    serde_json::from_reader::<_, crate::Manifest>(handle.take(1024 * 1024))
        .is_ok_and(|m| m.format_version == 1 && !m.folders.is_empty())
}

struct Frame {
    entries: ReadDir,
    source: PathBuf,
    destination: PathBuf,
    _source: File,
    _destination: File,
}

impl Frame {
    fn open(source: PathBuf, destination: PathBuf) -> io::Result<Self> {
        let source_guard = platform::inspect(&source, true)?;
        let destination_guard =
            match platform::inspect(&destination, true).map_err(destination_error) {
                Ok(handle) => handle,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match fs::create_dir(&destination).map_err(destination_error) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                    platform::inspect(&destination, true).map_err(destination_error)?
                }
                Err(e) => return Err(e),
            };
        Ok(Self {
            entries: fs::read_dir(&source)?,
            source,
            destination,
            _source: source_guard,
            _destination: destination_guard,
        })
    }
}

struct Copier<'a> {
    preserve_hidden: bool,
    cancel: &'a AtomicBool,
    report: &'a mut dyn FnMut(String),
    last: Option<Instant>,
    a: Vec<u8>,
    b: Vec<u8>,
    result: TransferReport,
}

impl Copier<'_> {
    fn check_cancel(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(io::Error::new(io::ErrorKind::Interrupted, "已取消"))
        } else {
            Ok(())
        }
    }

    fn activity(&mut self, op: &str, path: &Path, processed: u64, total: u64) {
        if self
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(300))
        {
            (self.report)(format!(
                "{op}　{}　{processed} / {total} 位元組　已完成 {} 個檔案",
                path.display(),
                self.result.copied + self.result.identical
            ));
            self.last = Some(Instant::now());
        }
    }

    fn equivalent(&mut self, source: &mut File, other: &Path, len: u64) -> io::Result<bool> {
        use std::io::Seek;
        let _guard = platform::inspect(other, false).map_err(destination_error)?;
        let mut dst = File::open(other).map_err(destination_error)?;
        if dst.metadata().map_err(destination_error)?.len() != len {
            return Ok(false);
        }
        source.rewind()?;
        let mut done = 0;
        while done < len {
            self.check_cancel()?;
            let take = (len - done).min(self.a.len() as u64) as usize;
            source.read_exact(&mut self.a[..take])?;
            dst.read_exact(&mut self.b[..take])
                .map_err(destination_error)?;
            if self.a[..take] != self.b[..take] {
                return Ok(false);
            }
            done += take as u64;
            self.activity("比對已有檔案", other, done, len);
        }
        platform::verified_local_size(&dst, len).map_err(destination_error)?;
        Ok(true)
    }

    fn copy_file(&mut self, source: &Path, target: &Path) -> io::Result<()> {
        use std::io::Seek;
        let _source_guard = platform::inspect(source, false)?;
        let mut input = File::open(source)?;
        let metadata = input.metadata()?;
        let len = metadata.len();
        let mut candidate = target.to_path_buf();
        let mut index = 0u64;
        let mut temp: Option<NamedTempFile> = None;
        loop {
            self.check_cancel()?;
            match fs::symlink_metadata(&candidate).map_err(destination_error) {
                Ok(meta) => {
                    self.activity("比對目的地", &candidate, 0, len);
                    if !meta.is_dir() && self.equivalent(&mut input, &candidate, len)? {
                        self.result.identical += 1;
                        self.result.verified_bytes += len;
                        self.result.conflicts += u64::from(index != 0);
                        return Ok(());
                    }
                    index += 1;
                    candidate = conflict_path(target, index);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            if temp.is_none() {
                input.rewind()?;
                self.activity("複製", source, 0, len);
                // Some SMB servers retain the hidden attribute of dot-prefixed temporary
                // names after the atomic rename. Use a visible name for file copies.
                let mut out = tempfile::Builder::new()
                    .prefix("pc-transfer-")
                    .suffix(".tmp")
                    .tempfile_in(target.parent().unwrap())
                    .map_err(destination_error)?;
                let mut done = 0u64;
                loop {
                    self.check_cancel()?;
                    let read = input.read(&mut self.a)?;
                    if read == 0 {
                        break;
                    }
                    out.write_all(&self.a[..read]).map_err(destination_error)?;
                    done += read as u64;
                    self.activity("複製", source, done, len);
                }
                out.flush().map_err(destination_error)?;
                let after = input.metadata()?;
                if done != len
                    || out.as_file().metadata().map_err(destination_error)?.len() != len
                    || metadata.modified().ok() != after.modified().ok()
                {
                    return Err(io::Error::other("來源變動或複製長度不符"));
                }
                if let Ok(time) = metadata.modified() {
                    out.as_file()
                        .set_times(FileTimes::new().set_modified(time))
                        .map_err(destination_error)?;
                }
                temp = Some(out);
            }
            self.check_cancel()?;
            match temp.take().unwrap().persist_noclobber(&candidate) {
                Ok(published) => {
                    platform::apply_visibility(&published, &metadata, self.preserve_hidden)
                        .map_err(destination_error)?;
                    platform::verified_local_size(&published, len).map_err(destination_error)?;
                    self.result.copied += 1;
                    self.result.bytes += len;
                    self.result.verified_bytes += len;
                    self.result.conflicts += u64::from(index != 0);
                    return Ok(());
                }
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => temp = Some(e.file),
                Err(e) => return Err(destination_error(e.error)),
            }
        }
    }

    fn run(
        &mut self,
        source: &Path,
        destination: &Path,
        operation: Operation<'_>,
    ) -> io::Result<()> {
        self.check_cancel()?;
        let sources = directory_chain(source, false)?;
        if sources.last().is_none_or(|x| x.path != source) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "來源資料夾不存在"));
        }
        let previous = directory_chain(destination, false).map_err(destination_error)?;
        // In manual mode the source is exactly one known child of the package;
        // its retained ancestor handles pin both the package and its parent chain.
        let package_roots = &sources[..sources.len() - 1];
        let check = |dirs: &[Ancestor]| match operation {
            Operation::Manual(pkg) => manual_destination(pkg, package_roots, destination, dirs),
            Operation::Ordinary => separate(source, &sources, destination, dirs),
            Operation::Backup { root, package } => {
                validate_package_location(root, package)?;
                let index = dirs
                    .iter()
                    .position(|a| a.path == package)
                    .ok_or_else(|| io::Error::other("找不到本次備份目錄"))?;
                if contains(package, &dirs[..=index], source, &sources) {
                    return Err(io::Error::other("來源位於本次備份內"));
                }
                Ok(())
            }
        };
        check(&previous)?;
        let destinations = directory_chain(destination, true).map_err(destination_error)?;
        check(&destinations)?;
        let mut stack = vec![Frame::open(source.into(), destination.into())?];
        while let Some(frame) = stack.last_mut() {
            self.check_cancel()?;
            let entry = match frame.entries.next() {
                Some(Ok(e)) => e,
                Some(Err(e)) => {
                    self.result
                        .errors
                        .push(format!("{}：{e}", frame.source.display()));
                    continue;
                }
                None => {
                    stack.pop();
                    continue;
                }
            };
            let src = entry.path();
            let name = entry.file_name();
            let dst = frame.destination.join(&name);
            self.activity("盤點", &src, 0, 0);
            let top = frame.source == source;
            #[cfg(windows)]
            if top
                && matches!(operation, Operation::Backup { .. })
                && platform::is_document_alias(&src)
            {
                (self.report)(format!("已略過 Windows 文件相容性連結：{}", src.display()));
                self.result
                    .skipped_document_links
                    .push(name.to_string_lossy().into_owned());
                continue;
            }
            let processed = validate_name(&name).and_then(|()| {
                if top && let Operation::Manual(pkg) = operation {
                    // A top-level source directory may map to an ancestor of the package.
                    // Compare actual child identity as well as its spelling (8.3 aliases).
                    separate(pkg, package_roots, &dst, &destinations)?;
                    match fs::symlink_metadata(&dst).map_err(destination_error) {
                        Ok(m) if m.is_dir() => {
                            let guard = platform::inspect(&dst, true).map_err(destination_error)?;
                            let id = platform::identity(&guard).map_err(destination_error)?;
                            if id.is_none() || package_roots.iter().any(|p| p.id == id) {
                                return Err(io::Error::other("目的項目包含備份資料夾，已略過"));
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                        _ => {}
                    }
                }
                if entry.file_type()?.is_dir() {
                    if let Operation::Backup { root, package } = operation
                        && is_run_name(&name)
                    {
                        let output = destinations
                            .iter()
                            .find(|a| a.path == root)
                            .ok_or_else(|| io::Error::other("找不到目的地目錄"))?;
                        let frame_id = platform::identity(&frame._source)?;
                        let same_root = match (frame_id, output.id) {
                            (Some(a), Some(b)) => a == b,
                            _ => fs::canonicalize(&frame.source)? == fs::canonicalize(root)?,
                        };
                        let active_name = package
                            .file_name()
                            .is_some_and(|n| platform::equal(n, &name));
                        if same_root && (active_name || existing_run(&src)) {
                            return Ok(None);
                        }
                        // An SMB provider with no stable file IDs may expose the
                        // same share via two non-equivalent canonical names.
                        if active_name && !same_root && (frame_id.is_none() || output.id.is_none())
                        {
                            return Err(io::Error::other("無法辨識同名目錄是否為本次備份，已略過"));
                        }
                    }
                    Frame::open(src.clone(), dst.clone()).map(Some)
                } else {
                    self.copy_file(&src, &dst).map(|()| None)
                }
            });
            match processed {
                Ok(Some(child)) => stack.push(child),
                Ok(None) => {}
                Err(e) if destination_unavailable(&e) => return Err(e),
                Err(e) => {
                    self.check_cancel()?;
                    self.result
                        .errors
                        .push(format!("{} → {}：{e}", src.display(), dst.display()));
                }
            }
        }
        self.check_cancel()
    }
}

fn conflict_path(path: &Path, index: u64) -> PathBuf {
    let mut name = OsString::from(path.file_stem().unwrap_or_default());
    name.push(format!(" (還原 {index})"));
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    if name.to_string_lossy().encode_utf16().count() > 255 {
        let original = path.file_name().unwrap_or_default();
        // Stable FNV-1a suffix for long names. File equality is always bytewise.
        let fingerprint = original
            .as_encoded_bytes()
            .iter()
            .fold(2166136261u32, |h, b| {
                (h ^ u32::from(*b)).wrapping_mul(16777619)
            });
        let stem: String = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .take(60)
            .collect();
        let short = format!("{stem} (還原 {index}-{fingerprint:08x})");
        name = short.into();
        if let Some(ext) = path.extension() {
            name.push(".");
            name.push(ext.to_string_lossy().chars().take(24).collect::<String>());
        }
    }
    path.with_file_name(name)
}

/// Copies directory contents (including empty directories). Existing files are
/// byte-compared; differing files retain both versions with stable collision names.
pub fn transfer(
    source: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(String),
) -> TransferReport {
    restore_transfer(source, destination, true, cancel, report)
}

pub(crate) fn restore_transfer(
    source: &Path,
    destination: &Path,
    preserve_hidden: bool,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(String),
) -> TransferReport {
    transfer_checked(
        source,
        destination,
        Operation::Ordinary,
        preserve_hidden,
        cancel,
        report,
    )
}

pub fn backup_transfer(
    source: &Path,
    output_root: &Path,
    package: &Path,
    relative_target: &Path,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(String),
) -> TransferReport {
    if !crate::IDS
        .iter()
        .any(|(id, _)| relative_target == Path::new("Data").join(id))
    {
        return TransferReport {
            errors: vec!["未知的備份資料目錄".into()],
            ..Default::default()
        };
    }
    transfer_checked(
        source,
        &package.join(relative_target),
        Operation::Backup {
            root: output_root,
            package,
        },
        true,
        cancel,
        report,
    )
}

pub fn transfer_manual(
    package: &Path,
    area: &str,
    destination: &Path,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(String),
) -> TransferReport {
    if !matches!(area, "drive_C" | "drive_D") {
        return TransferReport {
            errors: vec!["未知的人工備份項目".into()],
            ..Default::default()
        };
    }
    transfer_checked(
        &package.join(area),
        destination,
        Operation::Manual(package),
        true,
        cancel,
        report,
    )
}

fn transfer_checked(
    source: &Path,
    destination: &Path,
    operation: Operation<'_>,
    preserve_hidden: bool,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(String),
) -> TransferReport {
    let mut copier = Copier {
        preserve_hidden,
        cancel,
        report,
        last: None,
        a: vec![0; 256 * 1024],
        b: vec![0; 256 * 1024],
        result: TransferReport::default(),
    };
    (copier.report)(format!("開始處理　{}", source.display()));
    if let Err(e) = copier.run(source, destination, operation) {
        if cancel.load(Ordering::Relaxed) {
            copier.result.cancelled = true;
        } else {
            copier.result.destination_failed = destination_unavailable(&e);
            copier.result.errors.push(format!(
                "{} → {}：{e}",
                source.display(),
                destination.display()
            ));
        }
    }
    copier.result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    fn copy(a: &Path, b: &Path) -> TransferReport {
        transfer(a, b, &AtomicBool::new(false), &mut |_| {})
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "requires PC_TRANSFER_NAS_QA_FOLDER pointing to a writable SMB test share"]
    fn source_visibility_round_trips_through_smb_and_legacy_restore_ignores_hidden() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        let root = std::env::var_os("PC_TRANSFER_NAS_QA_FOLDER").expect("SMB test share");
        let share = tempfile::Builder::new()
            .prefix("visibility-")
            .tempdir_in(root)
            .unwrap();
        let local = tempdir().unwrap();
        let source = local.path().join("source");
        let restored = local.path().join("restored");
        let legacy = local.path().join("legacy");
        let existing = local.path().join("existing");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&existing).unwrap();
        let visible = "普通檔案.txt";
        let hidden = "隱藏檔案.txt";
        let contents = b"sample file";
        fs::write(source.join(visible), contents).unwrap();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .open(source.join(hidden))
            .unwrap();
        file.write_all(contents).unwrap();
        drop(file);
        let flags =
            |dir: &Path, name: &str| fs::metadata(dir.join(name)).unwrap().file_attributes();
        let check = |dir: &Path, expect_hidden: bool| {
            assert_eq!(fs::read(dir.join(visible)).unwrap(), contents);
            assert_eq!(fs::read(dir.join(hidden)).unwrap(), contents);
            let checked = [flags(dir, visible), flags(dir, hidden)];
            println!("{}: attributes {checked:x?}", dir.display());
            assert_eq!(checked[0] & FILE_ATTRIBUTE_HIDDEN, 0);
            assert_eq!(checked[1] & FILE_ATTRIBUTE_HIDDEN != 0, expect_hidden);
        };
        check(&source, true);
        let result = copy(&source, share.path());
        assert!(result.errors.is_empty(), "{result:?}");
        check(share.path(), true);

        for (target, preserve_hidden) in [(&restored, true), (&legacy, false)] {
            let result = restore_transfer(
                share.path(),
                target,
                preserve_hidden,
                &AtomicBool::new(false),
                &mut |_| {},
            );
            assert!(result.errors.is_empty(), "{result:?}");
            check(target, preserve_hidden);
        }

        fs::write(existing.join(hidden), contents).unwrap();
        let result = copy(share.path(), &existing);
        assert!(result.errors.is_empty(), "{result:?}");
        assert_eq!(result.identical, 1);
        check(&existing, false);
    }

    fn write_run_markers(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("backup-session.lock"), b"").unwrap();
        fs::write(path.join(crate::MANIFEST),r#"{"format_version":1,"computer":"test","status":"complete","folders":[{"id":"desktop","directory":"Data/desktop","source":null,"status":"complete","files":1,"bytes":4,"exceptions":0}]}"#).unwrap();
    }
    #[test]
    fn nested_backup_keeps_ordinary_files_and_omits_only_runs_in_selected_root() {
        for directly_on_desktop in [true, false] {
            let temp = tempdir().unwrap();
            let src = temp.path().join("Desktop");
            let root = if directly_on_desktop {
                src.clone()
            } else {
                src.join("換機工具")
            };
            let package = root.join("測試_主機_20261204-160002_000123");
            let old = root.join("測試_主機_20261204-160001_456789");
            let legacy = root.join("PC-Backup-1000000000001-000");
            let similar = root.join("測試_主機_20261204-160000_012345");
            let elsewhere = src.join("案件/測試_主機_20261204-160001_456789");
            write_run_markers(&package);
            write_run_markers(&old);
            write_run_markers(&legacy);
            write_run_markers(&elsewhere);
            fs::create_dir_all(&similar).unwrap();
            fs::write(similar.join("普通文件"), b"keep").unwrap();
            fs::write(root.join("工具說明.txt"), b"keep").unwrap();
            let result = backup_transfer(
                &src,
                &root,
                &package,
                Path::new("Data/desktop"),
                &AtomicBool::new(false),
                &mut |_| {},
            );
            assert!(result.errors.is_empty(), "{result:?}");
            let copied = package.join("Data/desktop");
            for path in [
                similar.join("普通文件"),
                root.join("工具說明.txt"),
                elsewhere.join(crate::MANIFEST),
            ] {
                assert!(
                    copied.join(path.strip_prefix(&src).unwrap()).is_file(),
                    "{path:?}"
                );
            }
            for path in [&old, &legacy, &package] {
                assert!(!copied.join(path.strip_prefix(&src).unwrap()).exists());
            }
        }
    }

    #[test]
    fn repeat_backup_excludes_previous_package_inside_source() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("桌面");
        let destination = source.join("備份工具");
        fs::create_dir_all(&destination).unwrap();
        let document = source.join("合成文件.txt");
        fs::write(&document, b"first version").unwrap();
        let folders = [("desktop".to_owned(), source)];
        let backup = || {
            crate::backup_folders(&destination, &folders, &AtomicBool::new(false), &mut |_| {})
                .unwrap()
        };

        let first = backup();
        fs::write(&document, b"second version").unwrap();
        let second = backup();
        assert_ne!(first, second);
        for (package, expected) in [
            (&first, &b"first version"[..]),
            (&second, &b"second version"[..]),
        ] {
            assert_eq!(package.parent(), Some(destination.as_path()));
            assert!(crate::naming::is_modern_run_name(
                package.file_name().unwrap().to_str().unwrap()
            ));
            assert_eq!(crate::read_manifest(package).unwrap().status, "complete");
            assert_eq!(
                fs::read(package.join("Data/desktop/合成文件.txt")).unwrap(),
                expected
            );
        }
        let copied = second.join("Data/desktop/備份工具");
        assert!(!copied.join(first.file_name().unwrap()).exists());
        assert!(!copied.join(second.file_name().unwrap()).exists());
    }

    #[test]
    fn backup_preflight_rejects_sources_within_output_run_and_destination_escape() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let package = root.join("PC-Backup-1000000000002-000");
        assert!(check_backup_package(root, root, &package).is_ok());
        assert!(check_backup_package(&package, root, &package).is_err());
        assert!(check_backup_package(&package.join("Data"), root, &package).is_err());
        assert!(check_backup_package(root, root, &root.join("user-files")).is_err());
        write_run_markers(&package);
        for invalid in ["../outside", "Data/../outside", "Data/unknown"] {
            let result = backup_transfer(
                root,
                root,
                &package,
                Path::new(invalid),
                &AtomicBool::new(false),
                &mut |_| {},
            );
            assert!(!result.errors.is_empty());
        }
        assert!(!root.join("outside").exists());
    }
    #[test]
    fn conflict_same_size_preserves_original_and_reuses_copy() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("舊");
        let b = dir.path().join("新");
        fs::create_dir_all(a.join("空資料夾")).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("文件.txt"), b"abc").unwrap();
        fs::write(b.join("文件.txt"), b"def").unwrap();
        fs::write(b.join("文件 (還原 1).txt"), b"ghi").unwrap();
        let first = copy(&a, &b);
        assert!(first.errors.is_empty(), "{first:?}");
        assert_eq!(
            (first.copied, first.conflicts, first.verified_bytes),
            (1, 1, 3)
        );
        assert!(b.join("空資料夾").is_dir());
        assert_eq!(fs::read(b.join("文件.txt")).unwrap(), b"def");
        assert_eq!(fs::read(b.join("文件 (還原 2).txt")).unwrap(), b"abc");
        let second = copy(&a, &b);
        assert!(second.errors.is_empty(), "{second:?}");
        assert_eq!(
            (
                second.copied,
                second.identical,
                second.conflicts,
                second.verified_bytes
            ),
            (0, 1, 1, 3)
        );
        assert_eq!(fs::read_dir(&b).unwrap().count(), 4);
    }
    #[test]
    fn refuses_overlap_and_parent_traversal_without_creating_anything() {
        let dir = tempdir().unwrap();
        let nested = dir.path().join("nested");
        assert!(check_separate(dir.path(), &nested).is_err());
        assert!(check_separate(&nested, dir.path()).is_err());
        assert!(check_separate(&dir.path().join("a"), &nested.join("..").join("b")).is_err());
        assert!(!copy(dir.path(), &nested).errors.is_empty());
        assert!(!nested.exists());
    }
    #[test]
    fn only_destination_device_errors_stop_the_entire_transfer() {
        assert!(!destination_unavailable(&io::Error::from_raw_os_error(112)));
        assert!(destination_unavailable(&destination_error(io::Error::new(
            io::ErrorKind::StorageFull,
            "full"
        ))));
        assert!(!destination_unavailable(&destination_error(
            io::Error::from(io::ErrorKind::PermissionDenied)
        )));
    }
    #[cfg(windows)]
    #[test]
    fn rejects_destination_junction_without_writing_into_its_target() {
        use std::process::Command;
        let dir = tempdir().unwrap();
        let a = dir.path().join("source");
        let b = dir.path().join("out");
        let elsewhere = dir.path().join("outside");
        fs::create_dir_all(a.join("nested")).unwrap();
        fs::create_dir(&b).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        fs::write(a.join("nested/probe"), "must not leave target").unwrap();
        fs::write(a.join("good"), "still copied").unwrap();
        let link = b.join("nested");
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                   "New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_OUTSIDE -ErrorAction Stop | Out-Null"])
            .env("TEST_LINK",&link)
            .env("TEST_OUTSIDE",&elsewhere)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert!(check_root(&link.join("inner")).is_err());
        let result = copy(&a, &b);
        assert!(!result.errors.is_empty(), "{result:?}");
        assert!(!elsewhere.join("probe").exists());
        assert_eq!(fs::read(b.join("good")).unwrap(), b"still copied");
    }
    #[test]
    fn long_conflict_name_preserves_extension_and_is_reusable() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("source");
        let b = dir.path().join("out");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let name = format!("{}.txt", "a".repeat(249));
        fs::write(a.join(&name), b"source").unwrap();
        fs::write(b.join(&name), b"target").unwrap();
        let first = copy(&a, &b);
        assert!(first.errors.is_empty(), "{first:?}");
        let second = copy(&a, &b);
        assert!(second.errors.is_empty(), "{second:?}");
        assert_eq!((first.copied, second.identical), (1, 1));
        assert_eq!(fs::read_dir(&b).unwrap().count(), 2);
    }
    #[test]
    fn manual_root_restores_siblings_and_protects_package_subtree() {
        let disk = tempdir().unwrap();
        let pkg = disk.path().join("incoming/pkg");
        let area = pkg.join("drive_C");
        fs::create_dir_all(area.join("Business")).unwrap();
        fs::write(area.join("Business/data"), "data").unwrap();
        fs::write(area.join("file"), "file").unwrap();
        fs::create_dir_all(area.join("incoming/pkg")).unwrap();
        fs::write(area.join("incoming/pkg/manifest"), "wrong").unwrap();
        fs::write(pkg.join("manifest"), "original").unwrap();
        assert!(check_manual_target(&pkg, disk.path()).is_ok());
        let r = transfer_manual(
            &pkg,
            "drive_C",
            disk.path(),
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert_eq!(r.copied, 2, "{r:?}");
        assert_eq!(r.errors.len(), 1, "{r:?}");
        assert_eq!(
            fs::read(disk.path().join("Business/data")).unwrap(),
            b"data"
        );
        assert_eq!(fs::read(disk.path().join("file")).unwrap(), b"file");
        assert_eq!(fs::read(pkg.join("manifest")).unwrap(), b"original");
        assert_eq!(fs::read_dir(&pkg).unwrap().count(), 2);
        let again = transfer_manual(
            &pkg,
            "drive_C",
            disk.path(),
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert_eq!(
            (again.copied, again.identical, again.errors.len()),
            (0, 2, 1)
        );
    }
    #[test]
    fn manual_refuses_package_destinations_and_unknown_area_before_writes() {
        let disk = tempdir().unwrap();
        let pkg = disk.path().join("pkg");
        fs::create_dir_all(pkg.join("drive_D")).unwrap();
        fs::write(pkg.join("drive_D/file"), "x").unwrap();
        for dest in [&pkg, &pkg.join("drive_D"), &pkg.join("new/subdir")] {
            assert!(check_manual_target(&pkg, dest).is_err());
            assert!(
                !transfer_manual(&pkg, "drive_D", dest, &AtomicBool::new(false), &mut |_| {})
                    .errors
                    .is_empty()
            );
        }
        assert!(!pkg.join("new").exists());
        assert!(!pkg.join("file").exists());
        assert!(
            !transfer_manual(
                &pkg,
                "../",
                disk.path(),
                &AtomicBool::new(false),
                &mut |_| {}
            )
            .errors
            .is_empty()
        );
    }
    #[test]
    fn simple_byte_copy() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("source");
        let b = dir.path().join("out");
        fs::create_dir(&a).unwrap();
        fs::write(a.join("test"), b"Hello").unwrap();
        let result = copy(&a, &b);
        assert!(result.errors.is_empty(), "{result:?}");
        assert_eq!(fs::read(b.join("test")).unwrap(), b"Hello");
    }
    #[test]
    fn cancellation_at_start_leaves_no_destination() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        let stop = AtomicBool::new(false);
        let result = transfer(&a, &b, &stop, &mut |_| stop.store(true, Ordering::Relaxed));
        assert!(result.cancelled);
        assert!(!b.exists());
    }
}
