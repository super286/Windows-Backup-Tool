use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};

// Leave room in the Windows filename component for the timestamp and suffix.
const HOST_LIMIT: usize = 63;
const RANDOM_RANGE: u32 = 1_000_000;

pub(crate) struct RunName {
    host: String,
    started: String,
}

impl RunName {
    pub(crate) fn new(host: &str) -> Self {
        // SYSTEMTIME contains only integers. GetLocalTime fills it with local calendar fields.
        let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut time) };
        let started = format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
        );
        Self {
            host: safe_host(host),
            started,
        }
    }

    pub(crate) fn next_name(&self) -> Result<String, String> {
        if self.started.len() != 15 {
            return Err("本機日期超出備份目錄名稱可表示的範圍".into());
        }
        // Discard the incomplete range so all six-digit suffixes are equally likely.
        const LIMIT: u32 = u32::MAX - u32::MAX % RANDOM_RANGE;
        loop {
            let random =
                getrandom::u32().map_err(|e| format!("無法產生備份目錄的隨機編號：{e}"))?;
            if random < LIMIT {
                let suffix = random % RANDOM_RANGE;
                return Ok(format!("{}_{}_{suffix:06}", self.host, self.started));
            }
        }
    }
}

fn is_host_character(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_')
}

fn safe_host(host: &str) -> String {
    let mut result = String::new();
    let mut units = 0;
    for c in host.trim_matches(|c: char| !c.is_alphanumeric()).chars() {
        let c = if is_host_character(c) { c } else { '-' };
        units += c.len_utf16();
        if units > HOST_LIMIT {
            break;
        }
        result.push(c);
    }
    // Truncation can leave separators at the end.
    let result = result.trim_end_matches(['-', '_']);
    if result.is_empty() {
        "PC".into()
    } else {
        result.into()
    }
}

pub(crate) fn is_modern_run_name(name: &str) -> bool {
    let Some((prefix, suffix)) = name.rsplit_once('_') else {
        return false;
    };
    let Some((host, stamp)) = prefix.rsplit_once('_') else {
        return false;
    };
    let Some((date, time)) = stamp.split_once('-') else {
        return false;
    };
    host.chars().any(char::is_alphanumeric)
        && host.chars().all(is_host_character)
        && ascii_digits(date, 8)
        && ascii_digits(time, 6)
        && ascii_digits(suffix, 6)
}

fn ascii_digits(value: &str, width: usize) -> bool {
    value.len() == width && value.bytes().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn generated_names_preserve_chinese_and_use_one_local_timestamp() {
        let run = RunName::new("  財務_電腦<東>/組.  ");
        assert_eq!(run.host, "財務_電腦-東--組");
        let dir = tempdir().unwrap();
        for _ in 0..2 {
            let name = run.next_name().unwrap();
            let (prefix, _) = name.rsplit_once('_').unwrap();
            assert_eq!(prefix, format!("{}_{}", run.host, run.started));
            assert!(is_modern_run_name(&name), "{name}");
            assert_eq!(dir.path().join(&name).file_name().unwrap(), name.as_str());
        }
        fs::create_dir(dir.path().join(run.next_name().unwrap())).unwrap();
    }

    #[test]
    fn unusable_hosts_fall_back_and_long_hosts_fit_without_splitting_unicode() {
        for host in ["", "  ", " . :/\\\0\n?* ", "---___", "🖥"] {
            assert_eq!(safe_host(host), "PC", "{host:?}");
        }
        let long = format!("電{}", "𠀀".repeat(80));
        let short = safe_host(&long);
        assert_eq!(short, format!("電{}", "𠀀".repeat(31)));
        assert_eq!(short.encode_utf16().count(), HOST_LIMIT);
        assert_eq!(safe_host(&format!("{}主機", "?".repeat(80))), "主機");
        // Embedded dots in device names cannot introduce a reserved DOS basename.
        let dir = tempdir().unwrap();
        let run = RunName::new("CON.txt");
        assert_eq!(run.host, "CON-txt");
        fs::create_dir(dir.path().join(run.next_name().unwrap())).unwrap();
    }

    #[test]
    fn recognizer_checks_the_fixed_width_ascii_fields() {
        for valid in [
            "PC_20261204-000001_000000",
            "我的_電腦-甲_20261204-235959_999999",
        ] {
            assert!(is_modern_run_name(valid), "{valid}");
        }
        for invalid in [
            "PC-Backup-1000000000000-000",
            "_20261204-000001_000000",
            ".._20261204-000001_000000",
            "PC/Group_20261204-000001_000000",
            "PC_2026124-000001_000000",
            "PC_20261204-00001_000000",
            "PC_20261204-000001_00000",
            "PC_20261204-000001_0000000",
            "PC_20261204-000001_00000１",
            "PC_20261204-000001_000000.txt",
        ] {
            assert!(!is_modern_run_name(invalid), "{invalid}");
        }
    }
}
