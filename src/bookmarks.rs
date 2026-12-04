//! Read-only Chrome/Edge bookmark export. The HTML follows Chromium's native
//! local, then account ordering within the toolbar, other and mobile roots.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::NamedTempFile;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

const STORES: [&str; 2] = ["Bookmarks", "AccountBookmarks"];
const ENCRYPTED: [[&str; 2]; 2] = [
    ["EncryptedBookmarks2", "EncryptedBookmarks"],
    ["EncryptedAccountBookmarks2", "EncryptedAccountBookmarks"],
];
// Dual writes are sequential and some Windows filesystems have two-second
// timestamp precision. Larger gaps can indicate a stale plaintext companion.
const TIMESTAMP_TOLERANCE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Serialize, Deserialize)]
pub struct BookmarkExport {
    pub browser: String,
    pub profile: String,
    pub profile_dir: String,
    pub path: Option<String>,
    pub count: u64,
    pub status: String,
    pub detail: String,
}

impl BookmarkExport {
    fn new(browser: &str, id: &str, name: &str) -> Self {
        Self {
            browser: browser.into(),
            profile_dir: id.into(),
            profile: name.into(),
            path: None,
            count: 0,
            status: "failed".into(),
            detail: String::new(),
        }
    }
    fn problem(mut self, status: &str, message: impl ToString) -> Self {
        self.status = status.into();
        self.detail = message.to_string();
        self
    }
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "已取消書籤匯出"))
    } else {
        Ok(())
    }
}

// Pin directory names during discovery/read. Open the object itself, disallow
// replacing it while open, and refuse junctions and filesystem links.
fn pin_dir(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("設定檔目錄為連結或非一般目錄"));
    }
    Ok(file)
}

fn pin_root(path: &Path) -> io::Result<Vec<File>> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(io::Error::other("瀏覽器資料位置無效"));
    }
    let mut ancestors: Vec<_> = path.ancestors().collect();
    ancestors.reverse();
    ancestors.into_iter().map(pin_dir).collect()
}

fn safe_profile_id(id: &str) -> bool {
    id != "." && id != ".." && crate::transfer::validate_name(id.as_ref()).is_ok()
}

fn read_file(path: &Path, cancel: &AtomicBool) -> io::Result<Option<Vec<u8>>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let m = file.metadata()?;
    if !m.is_file() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("資料檔為連結或非一般檔案"));
    }
    let mut buf = vec![0; 64 * 1024];
    let mut bytes = Vec::new();
    loop {
        check_cancel(cancel)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        bytes
            .try_reserve(n)
            .map_err(|_| io::Error::other("讀取書籤的可用記憶體不足"))?;
        bytes.extend_from_slice(&buf[..n]);
    }
    Ok(Some(bytes))
}

fn stable_file(path: &Path, cancel: &AtomicBool) -> io::Result<Option<Vec<u8>>> {
    let mut previous = read_file(path, cancel)?;
    for _ in 0..2 {
        let next = read_file(path, cancel)?;
        if previous == next {
            return Ok(next);
        }
        previous = next;
    }
    Err(io::Error::other("資料檔正在變動，請稍後再試"))
}

#[derive(Deserialize)]
struct LocalState {
    profile: Profiles,
}
#[derive(Deserialize)]
struct Profiles {
    info_cache: BTreeMap<String, ProfileInfo>,
}
#[derive(Deserialize)]
struct ProfileInfo {
    #[serde(default)]
    name: String,
}

fn discover(
    root: &Path,
    cancel: &AtomicBool,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, (String, String)> {
    let mut profiles = BTreeMap::new();
    match stable_file(&root.join("Local State"), cancel).and_then(|bytes| {
        bytes
            .map(|raw| serde_json::from_slice::<LocalState>(&raw).map_err(io::Error::other))
            .transpose()
    }) {
        Ok(Some(state)) => {
            for (id, info) in state.profile.info_cache {
                if safe_profile_id(&id) {
                    let name = if info.name.trim().is_empty() {
                        id.clone()
                    } else {
                        info.name
                    };
                    profiles.insert(id.to_lowercase(), (id, name));
                } else {
                    warnings.push("Local State 含無效的設定檔名稱".into());
                }
            }
        }
        Ok(None) => {}
        Err(e) => warnings.push(format!("無法讀取 Local State 的設定檔清單：{e}")),
    }
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            warnings.push(format!("無法列出設定檔：{e}"));
            return profiles;
        }
    };
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warnings.push(format!("設定檔盤點失敗：{e}"));
                continue;
            }
        };
        let id = entry.file_name().to_string_lossy().into_owned();
        if (id.eq_ignore_ascii_case("Default") || id.to_ascii_lowercase().starts_with("profile "))
            && safe_profile_id(&id)
        {
            profiles
                .entry(id.to_lowercase())
                .or_insert_with(|| (id.clone(), id));
        }
    }
    profiles
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            _ => out.push(ch),
        }
    }
    out
}

#[derive(Default)]
struct Html {
    toolbar: String,
    other: String,
    mobile: String,
    count: u64,
    skipped: usize,
    valid_stores: usize,
    toolbar_name: Option<String>,
    toolbar_dates: String,
}

// Chromium JSON stores microseconds from 1601, Netscape HTML uses Unix seconds.
fn date_attribute(item: &Value, field: &str, attribute: &str) -> String {
    let Some(micros) = item[field].as_str().and_then(|s| s.parse::<u64>().ok()) else {
        return String::new();
    };
    let Some(unix) = (micros / 1_000_000).checked_sub(11_644_473_600) else {
        return String::new();
    };
    format!(" {attribute}=\"{unix}\"")
}

fn folder_dates(item: &Value) -> String {
    date_attribute(item, "date_added", "ADD_DATE")
        + &date_attribute(item, "date_modified", "LAST_MODIFIED")
}

fn nodes(
    children: &[Value],
    out: &mut String,
    count: &mut u64,
    skipped: &mut usize,
    cancel: &AtomicBool,
) -> io::Result<()> {
    use std::fmt::Write as _;
    for item in children {
        check_cancel(cancel)?;
        let Some(name) = item["name"].as_str() else {
            *skipped += 1;
            continue;
        };
        match item["type"].as_str() {
            Some("url") => {
                let Some(url) = item["url"].as_str().filter(|url| !url.is_empty()) else {
                    *skipped += 1;
                    continue;
                };
                let _ = writeln!(
                    out,
                    "<DT><A HREF=\"{}\"{}>{}</A>",
                    escape(url),
                    date_attribute(item, "date_added", "ADD_DATE"),
                    escape(name)
                );
                *count += 1;
            }
            Some("folder") => {
                let Some(items) = item["children"].as_array() else {
                    *skipped += 1;
                    continue;
                };
                let _ = writeln!(
                    out,
                    "<DT><H3{}>{}</H3>\n<DL><p>",
                    folder_dates(item),
                    escape(name)
                );
                nodes(items, out, count, skipped, cancel)?;
                out.push_str("</DL><p>\n");
            }
            _ => *skipped += 1,
        }
    }
    Ok(())
}

impl Html {
    fn append(&mut self, raw: &[u8], cancel: &AtomicBool) -> io::Result<()> {
        let store: Value = serde_json::from_slice(raw).map_err(io::Error::other)?;
        if store["version"].as_u64() != Some(1) {
            return Err(io::Error::other("無法辨識書籤資料版本"));
        }
        let roots = store["roots"]
            .as_object()
            .ok_or_else(|| io::Error::other("缺少書籤根目錄"))?;
        let mut readable = false;
        for (key, root) in roots {
            let out = match key.as_str() {
                "bookmark_bar" => &mut self.toolbar,
                "other" => &mut self.other,
                "synced" => &mut self.mobile,
                // Edge creates this permanent root even in a fresh personal profile.
                "workspaces_v2"
                    if root["type"] == "folder"
                        && root["children"].as_array().is_some_and(Vec::is_empty) =>
                {
                    continue;
                }
                _ => {
                    self.skipped += 1;
                    continue;
                }
            };
            if root["type"].as_str() != Some("folder") {
                self.skipped += 1;
                continue;
            }
            let Some(items) = root["children"].as_array() else {
                self.skipped += 1;
                continue;
            };
            if key == "bookmark_bar" && self.toolbar_name.is_none() {
                self.toolbar_name = root["name"].as_str().map(String::from);
                self.toolbar_dates = folder_dates(root);
            }
            nodes(items, out, &mut self.count, &mut self.skipped, cancel)?;
            readable = true;
        }
        if !readable {
            return Err(io::Error::other("無可辨識的書籤根目錄"));
        }
        for required in ["bookmark_bar", "other"] {
            if !roots.contains_key(required) {
                self.skipped += 1;
            }
        }
        self.valid_stores += 1;
        Ok(())
    }
    fn write(self, package: &Path, browser: &str, id: &str) -> io::Result<String> {
        let relative = format!("Bookmarks/{browser}/{id}.html");
        let path = package.join(&relative);
        let parent = path.parent().expect("export path has a parent");
        let _destination = crate::transfer::pin_output_directory(parent)?;
        let mut temp = NamedTempFile::new_in(parent)?;
        write!(
            temp,
            "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n<TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n<DT><H3{} PERSONAL_TOOLBAR_FOLDER=\"true\">{}</H3>\n<DL><p>\n{}</DL><p>\n{}{}</DL><p>\n",
            self.toolbar_dates,
            escape(self.toolbar_name.as_deref().unwrap_or("書籤列")),
            self.toolbar,
            self.other,
            self.mobile
        )?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&path)?;
        Ok(relative)
    }
}

#[derive(PartialEq)]
struct StoreSnapshot {
    plain: Result<Option<Vec<u8>>, String>,
    plain_time: Result<Option<std::time::SystemTime>, String>,
    encrypted_times: [Result<Option<std::time::SystemTime>, String>; 2],
}

fn modified(path: &Path) -> Result<Option<std::time::SystemTime>, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => {
            m.modified().map(Some).map_err(|e| e.to_string())
        }
        Ok(_) => Err("書籤檔為連結或非一般檔案".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn snapshot(path: &Path, cancel: &AtomicBool) -> io::Result<[StoreSnapshot; 2]> {
    let capture = || {
        std::array::from_fn(|i| {
            let plain_path = path.join(STORES[i]);
            StoreSnapshot {
                plain: read_file(&plain_path, cancel).map_err(|e| e.to_string()),
                plain_time: modified(&plain_path),
                encrypted_times: ENCRYPTED[i].map(|name| modified(&path.join(name))),
            }
        })
    };
    let mut previous = capture();
    for _ in 0..2 {
        check_cancel(cancel)?;
        let next = capture();
        check_cancel(cancel)?;
        if previous == next {
            return Ok(next);
        }
        previous = next;
    }
    Err(io::Error::other("書籤資料仍在變動，請稍後再執行備份"))
}

fn profile_export(
    package: &Path,
    browser: &str,
    root: &Path,
    id: &str,
    name: &str,
    cancel: &AtomicBool,
) -> BookmarkExport {
    let mut result = BookmarkExport::new(browser, id, name);
    let operation = || -> io::Result<(Html, Vec<String>)> {
        let path = root.join(id);
        let _profile = pin_dir(&path)?;
        let mut html = Html::default();
        let mut problems = Vec::new();
        let mut previous = None;
        for (index, store) in snapshot(&path, cancel)?.into_iter().enumerate() {
            let file = STORES[index];
            for (encrypted, mtime) in ENCRYPTED[index].into_iter().zip(store.encrypted_times) {
                match mtime {
                    Ok(Some(time)) => {
                        let stale = match store.plain_time {
                            Ok(Some(plain)) => time
                                .duration_since(plain)
                                .is_ok_and(|gap| gap > TIMESTAMP_TOLERANCE),
                            _ => true,
                        };
                        if stale || !matches!(store.plain, Ok(Some(_))) {
                            problems.push(format!(
                                "{encrypted} 缺少可核對的現行明文版本；請在此設定檔中手動匯出 HTML"
                            ));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => problems.push(format!("無法核對 {encrypted}：{e}")),
                }
            }
            let bytes = match store.plain {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(e) => {
                    problems.push(format!("{file}：{e}"));
                    continue;
                }
            };
            // An exact mirror (seen after migrations) is one logical source.
            // Equal URLs in genuinely distinct folders/stores are retained.
            if previous.as_ref() == Some(&bytes) {
                continue;
            }
            match html.append(&bytes, cancel) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
                Err(e) => problems.push(format!("{file}：{e}；請在此設定檔中手動匯出 HTML")),
            }
            previous = Some(bytes);
        }
        check_cancel(cancel)?;
        if html.skipped > 0 {
            problems.push(format!(
                "{} 個節點或根目錄無法辨識，請在此設定檔中核對並手動匯出",
                html.skipped
            ));
        }
        if html.valid_stores == 0 && problems.is_empty() {
            problems.push("找不到可確認內容的書籤來源；請在此設定檔中核對是否有書籤".into());
        }
        Ok((html, problems))
    };
    match operation() {
        Err(e) => result.problem(
            if e.kind() == io::ErrorKind::Interrupted {
                "cancelled"
            } else {
                "failed"
            },
            e,
        ),
        Ok((html, problems)) => {
            if html.valid_stores == 0 {
                return result.problem("failed", problems.join("；"));
            }
            let count = html.count;
            let status = if !problems.is_empty() {
                "partial"
            } else if count == 0 {
                "empty"
            } else {
                "complete"
            };
            match html.write(package, browser, id) {
                Err(e) => result.problem("failed", format!("寫入 HTML 失敗：{e}")),
                Ok(path) => {
                    result.count = count;
                    result.status = status.into();
                    result.path = Some(path);
                    result.detail = problems.join("；");
                    result
                }
            }
        }
    }
}

pub fn export_bookmarks(
    package: &Path,
    browsers: &[(String, PathBuf)],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Vec<BookmarkExport> {
    let mut results = Vec::new();
    for (browser, root) in browsers {
        let entry = || BookmarkExport::new(browser, "", "");
        if !matches!(browser.as_str(), "Chrome" | "Edge") {
            results.push(entry().problem("failed", "無法辨識的瀏覽器"));
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            results.push(entry().problem("cancelled", "已取消書籤匯出"));
            break;
        }
        let _root = match pin_root(root) {
            Ok(guards) => guards,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                results.push(entry().problem("absent", "找不到此瀏覽器的使用者資料目錄"));
                continue;
            }
            Err(e) => {
                results.push(entry().problem("failed", format!("無法開啟瀏覽器資料位置：{e}")));
                continue;
            }
        };
        let mut warnings = Vec::new();
        let profiles = discover(root, cancel, &mut warnings);
        if cancel.load(Ordering::Relaxed) {
            results.push(entry().problem("cancelled", "已取消書籤匯出"));
            break;
        }
        if !warnings.is_empty() {
            results.push(entry().problem("partial", warnings.join("；")));
        }
        if profiles.is_empty() {
            results.push(entry().problem("failed", "資料目錄中找不到可辨識的設定檔"));
            continue;
        }
        for (_, (id, name)) in profiles {
            progress(format!("匯出 {browser} 書籤：{name}（{id}）"));
            let result = profile_export(package, browser, root, &id, &name, cancel);
            let stop = result.status == "cancelled";
            results.push(result);
            if stop {
                return results;
            }
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn folder(name: &str, children: Value) -> Value {
        json!({"name":name,"type":"folder","children":children})
    }
    fn url(name: &str) -> Value {
        json!({"type":"url","name":name,"url":"https://example.test/?a=1&b=2"})
    }
    fn model(toolbar: Value, other: Value) -> Value {
        json!({"version":1,"roots":{"bookmark_bar":folder("我的最愛列",toolbar),
          "other":folder("其他",other),"synced":folder("行動",json!([]))}})
    }
    fn export(tmp: &Path) -> Vec<BookmarkExport> {
        export_bookmarks(
            &tmp.join("export"),
            &[("Chrome".into(), tmp.join("User Data"))],
            &AtomicBool::new(false),
            &mut |_| {},
        )
    }
    fn profile(tmp: &Path, id: &str) -> PathBuf {
        let dir = tmp.join("User Data").join(id);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn save(dir: &Path, file: &str, contents: &Value) {
        fs::write(dir.join(file), serde_json::to_vec(contents).unwrap()).unwrap();
    }

    #[test]
    fn localized_profile_merges_stores_and_preserves_duplicate_urls_order_and_escaping() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path();
        let dir = profile(top, "Office");
        save(
            dir.parent().unwrap(),
            "Local State",
            &json!({"profile":{"info_cache":{"Office":{"name":"公務"}}}}),
        );
        let first = folder(
            "A & B",
            json!([url("<公務>"), url("<公務>"), folder("空", json!([]))]),
        );
        save(
            &dir,
            "Bookmarks",
            &model(json!([first]), json!([url("本機")])),
        );
        save(
            &dir,
            "AccountBookmarks",
            &model(json!([url("帳戶列")]), json!([url("帳戶其他")])),
        );
        fs::write(dir.join("Login Data"), b"synthetic-unrelated").unwrap();
        let rows = export(top);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (&*row.profile, &*row.profile_dir, &*row.status, row.count),
            ("公務", "Office", "complete", 5)
        );
        let file = top.join("export").join(row.path.as_ref().unwrap());
        let html = fs::read_to_string(file).unwrap();
        assert!(html.contains("PERSONAL_TOOLBAR_FOLDER=\"true\">我的最愛列"));
        assert!(html.contains("A &amp; B"));
        assert_eq!(
            date_attribute(
                &json!({"date_added":"11644473601000000"}),
                "date_added",
                "ADD_DATE"
            ),
            " ADD_DATE=\"1\""
        );
        assert_eq!(html.matches("&lt;公務&gt;").count(), 2);
        assert!(html.contains("空</H3>\n<DL><p>\n</DL>"));
        let i = |s: &str| html.find(s).unwrap();
        assert!(
            i("&lt;公務&gt;") < i("帳戶列") && i("帳戶列") < i("本機") && i("本機") < i("帳戶其他")
        );
        assert!(!html.contains("synthetic-unrelated"));
        assert_eq!(
            fs::read_dir(top.join("export/Bookmarks/Chrome"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn dual_written_encryption_and_identical_mirror_do_not_duplicate_stored_links() {
        let temp = tempfile::tempdir().unwrap();
        let dir = profile(temp.path(), "Default");
        let source = model(json!([url("一次")]), json!([]));
        save(&dir, "Bookmarks", &source);
        save(&dir, "AccountBookmarks", &source);
        fs::write(dir.join("EncryptedBookmarks2"), b"synthetic ciphertext").unwrap();
        let row = export(temp.path()).remove(0);
        assert_eq!((&*row.status, row.count), ("complete", 1));
    }

    #[test]
    fn absent_unknown_empty_and_encrypted_only_are_distinct() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(export(temp.path())[0].status, "absent");
        profile(temp.path(), "Default");
        let empty = profile(temp.path(), "Profile 1");
        save(&empty, "Bookmarks", &model(json!([]), json!([])));
        let encrypted = profile(temp.path(), "Profile 2");
        fs::write(encrypted.join("EncryptedBookmarks2"), b"encrypted").unwrap();
        let mixed = profile(temp.path(), "Profile 3");
        save(&mixed, "Bookmarks", &model(json!([url("本機")]), json!([])));
        fs::write(mixed.join("EncryptedAccountBookmarks2"), b"encrypted").unwrap();
        let rows = export(temp.path());
        assert_eq!(
            rows.iter().map(|r| r.status.as_str()).collect::<Vec<_>>(),
            ["failed", "empty", "failed", "partial"]
        );
        assert!(rows[1].path.is_some());
        assert!(rows[2].detail.contains("手動匯出 HTML"));
        assert_eq!(rows[3].count, 1);
    }

    #[test]
    fn significantly_newer_encrypted_source_requires_manual_review() {
        let temp = tempfile::tempdir().unwrap();
        let dir = profile(temp.path(), "Default");
        save(&dir, "Bookmarks", &model(json!([url("資料")]), json!([])));
        fs::write(dir.join("EncryptedBookmarks2"), b"encrypted").unwrap();
        File::options()
            .write(true)
            .open(dir.join("Bookmarks"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(20))
            .unwrap();
        let row = export(temp.path()).remove(0);
        assert_eq!((&*row.status, row.count), ("partial", 1));
        assert!(row.detail.contains("手動匯出 HTML"));
    }

    #[test]
    fn unsafe_profile_entries_corrupt_store_locked_sources_and_unknown_nodes_are_reported() {
        let temp = tempfile::tempdir().unwrap();
        let dir = profile(temp.path(), "Default");
        let other = profile(temp.path(), "Profile 1");
        let locked = profile(temp.path(), "Profile 2");
        fs::write(locked.join("Bookmarks"), b"locked").unwrap();
        let _exclusive = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(locked.join("Bookmarks"))
            .unwrap();
        fs::write(other.join("Bookmarks"), b"{").unwrap();
        save(
            dir.parent().unwrap(),
            "Local State",
            &json!({"profile":{"info_cache":{"../outside":{"name":"outside"}}}}),
        );
        let mut data = model(
            json!([url("完整"),{"type":"unknown","name":"未知"}]),
            json!([]),
        );
        data["roots"]["special"] = folder("特殊", json!([url("未知位置")]));
        save(&dir, "Bookmarks", &data);
        let rows = export(temp.path());
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].status, "partial");
        assert_eq!((&*rows[1].status, rows[1].count), ("partial", 1));
        assert!(rows[1].detail.contains("2 個"));
        assert_eq!(rows[2].status, "failed");
        assert_eq!(rows[3].status, "failed");
    }

    #[test]
    fn empty_edge_workspace_root_is_complete_and_populated_root_requires_review() {
        let temp = tempfile::tempdir().unwrap();
        let mut data = model(json!([url("工作")]), json!([]));
        data["roots"]["workspaces_v2"] = folder("工作區", json!([]));
        save(&profile(temp.path(), "Default"), "Bookmarks", &data);
        data["roots"]["workspaces_v2"] = folder("工作區", json!([url("工作區項目")]));
        save(&profile(temp.path(), "Profile 1"), "Bookmarks", &data);
        let rows = export(temp.path());
        assert_eq!((&*rows[0].status, rows[0].count), ("complete", 1));
        assert_eq!((&*rows[1].status, rows[1].count), ("partial", 1));
    }

    #[test]
    fn cancelled_run_does_not_publish_a_partial_html() {
        let temp = tempfile::tempdir().unwrap();
        let dir = profile(temp.path(), "Default");
        save(&dir, "Bookmarks", &model(json!([url("資料")]), json!([])));
        let stop = AtomicBool::new(false);
        let rows = export_bookmarks(
            &temp.path().join("out"),
            &[("Edge".into(), dir.parent().unwrap().into())],
            &stop,
            &mut |_| stop.store(true, Ordering::Relaxed),
        );
        assert_eq!(rows[0].status, "cancelled");
        assert!(rows[0].path.is_none());
        assert!(!temp.path().join("out").exists());
    }
}
