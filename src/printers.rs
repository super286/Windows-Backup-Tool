use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
mod command;
mod default;
pub use default::{current_default_printer, preserve_default_printer};
mod drivers;
mod package;
mod restore;
pub use restore::{PrinterChoice, printer_choices, restore_selected};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrinterBackup {
    pub status: String,
    pub printer_count: usize,
    pub inventory: Option<String>,
    pub detail: String,
}
impl PrinterBackup {
    pub fn summary(&self) -> String {
        let state = match self.status.as_str() {
            "complete" => "完成",
            "partial" => "有缺漏",
            "cancelled" => "已取消",
            _ => "未完成",
        };
        format!(
            "印表機：{state}　{} 台　{}",
            self.printer_count, self.detail
        )
    }
}
type Row = BTreeMap<String, String>;
fn field<'a>(row: &'a Row, key: &str) -> &'a str {
    row.get(key).map(String::as_str).unwrap_or_default()
}

#[derive(Serialize, Deserialize)]
struct Inventory {
    queues: Vec<Row>,
    ports: Vec<Row>,
    drivers: Vec<Row>,
    default_printer: String,
    warnings: Vec<String>,
}
fn query(system: &Path, cancel: &AtomicBool) -> Result<Inventory, String> {
    let ps_home = system.join("WindowsPowerShell/v1.0");
    let mut cmd = Command::new(ps_home.join("powershell.exe"));
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        include_str!("printers/inventory.ps1"),
    ])
    .env("PSModulePath", ps_home.join("Modules"));
    let data = command::command_output(cmd, system, Duration::from_secs(90), cancel, true)?;
    serde_json::from_slice(&data).map_err(|e| format!("無法解析 Windows 印表機清單：{e}"))
}

#[derive(Clone)]
struct DriverResult {
    status: &'static str,
    published: String,
    path: String,
    detail: String,
}
impl DriverResult {
    fn failed(detail: String) -> Self {
        Self {
            status: "failed",
            published: String::new(),
            path: String::new(),
            detail,
        }
    }
    fn apply(&self, row: &mut Row) {
        for (key, value) in [
            ("PackageStatus", self.status),
            ("PublishedInf", &self.published),
            ("PackagePath", &self.path),
            ("PackageDetail", &self.detail),
        ] {
            row.insert(key.into(), value.into());
        }
    }
}
fn resolve_driver(
    driver: &Row,
    system: &Path,
    printers: &Path,
    cache: &mut BTreeMap<String, DriverResult>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> DriverResult {
    let original = Path::new(field(driver, "InfPath"));
    let inf = match drivers::published_inf(system, original) {
        Ok(inf) => inf,
        Err(e) => return DriverResult::failed(e),
    };
    if let Some(known) = cache.get(&inf) {
        return known.clone();
    }
    let mut result = DriverResult {
        status: "windows_inbox",
        published: inf.clone(),
        path: String::new(),
        detail: "Windows 隨附 INF；已記錄名稱，還原時須確認新機提供對應驅動。".into(),
    };
    if drivers::is_oem(&inf) {
        progress(format!("匯出印表機驅動 {inf}"));
        match drivers::export(system, printers, &inf, original, cancel, progress) {
            Ok(()) => {
                result.status = "exported";
                result.path = format!("Printers/Drivers/{inf}");
                result.detail = "已匯出並核對 INF".into();
            }
            Err(e) => {
                result.status = if cancel.load(Ordering::Relaxed) {
                    "cancelled"
                } else {
                    "failed"
                };
                result.detail = e;
            }
        }
    }
    cache.insert(inf, result.clone());
    result
}

fn ports_for<'a, 'b>(name: &'a str, ports: &'b [Row]) -> Vec<(&'a str, Option<&'b Row>)> {
    let lookup = |n: &str| {
        ports
            .iter()
            .find(|p| field(p, "Name").eq_ignore_ascii_case(n))
    };
    if let Some(exact) = lookup(name) {
        return vec![(name, Some(exact))];
    }
    name.split(',')
        .map(str::trim)
        .map(|n| (n, lookup(n)))
        .collect()
}

const QUEUE_FIELDS: &[&str] = &[
    "Name",
    "DriverName",
    "PortName",
    "Default",
    "Shared",
    "Published",
    "ShareName",
    "ComputerName",
    "Location",
    "Comment",
    "PrintProcessor",
];
const PORT_FIELDS: &[&str] = &[
    "Name",
    "Description",
    "PortMonitor",
    "PrinterHostAddress",
    "PortNumber",
    "Protocol",
    "LprQueueName",
    "LprByteCounting",
    "SNMPEnabled",
    "SNMPIndex",
];
const PACKAGE_FIELDS: &[&str] = &[
    "Name",
    "Manufacturer",
    "Provider",
    "DriverVersion",
    "PrinterEnvironment",
    "HardwareID",
    "MajorVersion",
    "InfPath",
    "PublishedInf",
    "PackageStatus",
    "PackagePath",
    "PackageDetail",
];
const MAP_FIELDS: &[&str] = &[
    "PrinterName",
    "DriverName",
    "PortName",
    "PortDescription",
    "PortDetail",
    "PrinterHostAddress",
    "PortNumber",
    "Protocol",
    "LprQueueName",
    "LprByteCounting",
    "SNMPEnabled",
    "SNMPIndex",
    "Default",
    "Shared",
    "Published",
    "ShareName",
    "PublishedInf",
    "PackageStatus",
    "PackagePath",
    "PackageDetail",
];

fn csv_cell(s: &str) -> String {
    // Preserve the original values in JSON. The CSV may be opened in a spreadsheet.
    let protect =
        s.trim_start().starts_with(['=', '+', '-', '@']) || s.starts_with(['\t', '\r', '\n']);
    format!(
        "\"{}{}\"",
        if protect { "'" } else { "" },
        s.replace('"', "\"\"")
    )
}
fn csv(fields: &[&str], rows: &[Row]) -> Vec<u8> {
    let mut data = format!("\u{feff}{}\r\n", fields.join(","));
    for row in rows {
        let values = fields
            .iter()
            .map(|f| csv_cell(field(row, f)))
            .collect::<Vec<_>>()
            .join(",");
        data.push_str(&values);
        data.push_str("\r\n");
    }
    data.into_bytes()
}
fn save(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    file.write_all(bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    file.persist_noclobber(dir.join(name))
        .map_err(|e| format!("{name}：{e}"))?;
    Ok(())
}
fn backup(
    package: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    out: &mut PrinterBackup,
) -> Result<(), String> {
    let system = command::system_directory()?;
    let _package = crate::transfer::pin_output_directory(package).map_err(|e| e.to_string())?;
    let dir = package.join("Printers");
    fs::create_dir(&dir).map_err(|e| format!("無法建立印表機目錄：{e}"))?;
    let _dir = crate::transfer::pin_output_directory(&dir).map_err(|e| e.to_string())?;
    progress("讀取印表機、連接埠及 Windows x64 驅動清單".into());
    let mut inv = query(&system, cancel)?;
    out.printer_count = inv.queues.len();
    let mut cache = BTreeMap::new();
    let mut used_drivers = BTreeMap::new();
    let mut deployment = Vec::new();
    let mut problem_queues = Vec::new();
    for queue in &mut inv.queues {
        let name = field(queue, "Name").to_string();
        let is_default = !name.is_empty() && name.eq_ignore_ascii_case(&inv.default_printer);
        queue.insert("Default".into(), is_default.to_string());
        let driver = field(queue, "DriverName").to_string();
        let key = driver.to_lowercase();
        let row = used_drivers.entry(key).or_insert_with(|| {
            let mut matches = inv
                .drivers
                .iter()
                .filter(|d| field(d, "Name").eq_ignore_ascii_case(&driver));
            let first = matches.next();
            let mut row = first
                .cloned()
                .unwrap_or_else(|| Row::from([("Name".into(), driver.clone())]));
            let result = if cancel.load(Ordering::Relaxed) {
                DriverResult {
                    status: "cancelled",
                    published: String::new(),
                    path: String::new(),
                    detail: "已取消".into(),
                }
            } else if first.is_none() || matches.next().is_some() {
                DriverResult::failed("找不到唯一匹配的本機 x64 列印驅動紀錄".into())
            } else {
                resolve_driver(&row, &system, &dir, &mut cache, cancel, progress)
            };
            result.apply(&mut row);
            row
        });
        for key in [
            "PackageStatus",
            "PublishedInf",
            "PackagePath",
            "PackageDetail",
        ] {
            queue.insert(key.into(), field(row, key).into());
        }
        let port_name = field(queue, "PortName").to_string();
        for (part, port) in ports_for(&port_name, &inv.ports) {
            let mut map = queue.clone();
            map.insert("PrinterName".into(), name.clone());
            map.insert("PortName".into(), part.into());
            if let Some(port) = port {
                map.insert("PortDescription".into(), field(port, "Description").into());
                for &f in &PORT_FIELDS[2..] {
                    map.insert(f.into(), field(port, f).into());
                }
            } else {
                let warning = format!("Windows 未回傳連接埠設定（{part}）");
                map.insert("PortDetail".into(), warning.clone());
                inv.warnings.push(format!("{name}：{warning}"));
            }
            deployment.push(map);
        }
        if !matches!(field(row, "PackageStatus"), "exported" | "windows_inbox") {
            problem_queues.push(name)
        }
    }
    inv.drivers = used_drivers.into_values().collect();
    for (name, fields, rows) in [
        ("InstalledPrinters.csv", QUEUE_FIELDS, &inv.queues),
        ("PrinterPorts.csv", PORT_FIELDS, &inv.ports),
        ("PrinterDeploymentMap.csv", MAP_FIELDS, &deployment),
        ("PrinterDriverPackages.csv", PACKAGE_FIELDS, &inv.drivers),
    ] {
        if let Err(e) = save(&dir, name, &csv(fields, rows)) {
            inv.warnings.push(format!("寫入 {name}：{e}"))
        }
    }
    let bytes = serde_json::to_vec_pretty(&inv).map_err(|e| e.to_string())?;
    save(&dir, "inventory.json", &bytes)?;
    out.inventory = Some("Printers/inventory.json".into());
    out.status = if cancel.load(Ordering::Relaxed) {
        "cancelled"
    } else if !problem_queues.is_empty() || !inv.warnings.is_empty() {
        "partial"
    } else {
        "complete"
    }
    .into();
    let exported = cache.values().filter(|r| r.status == "exported").count();
    let inbox = cache
        .values()
        .filter(|r| r.status == "windows_inbox")
        .count();
    out.detail = format!(
        "OEM 套件已匯出 {exported} 組，Windows 隨附 INF {inbox} 組。詳見 Printers/inventory.json 及 PrinterDeploymentMap.csv。"
    );
    for name in problem_queues.iter().take(5) {
        if let Some(q) = inv.queues.iter().find(|q| field(q, "Name") == name) {
            out.detail
                .push_str(&format!(" {name}：{}。", field(q, "PackageDetail")));
        }
    }
    if let Some(w) = inv.warnings.first() {
        out.detail
            .push_str(&format!(" 清單警示 {} 項：{w}。", inv.warnings.len()))
    }
    Ok(())
}

pub fn backup_printers(
    package: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> PrinterBackup {
    let mut out = PrinterBackup {
        status: "failed".into(),
        printer_count: 0,
        inventory: None,
        detail: String::new(),
    };
    if let Err(e) = backup(package, cancel, progress, &mut out) {
        out.detail = e;
        if cancel.load(Ordering::Relaxed) {
            out.status = "cancelled".into()
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recognizes_only_numbered_oem_infs() {
        assert!(drivers::is_oem("OEM007.INF"));
        for s in [
            "oem.inf",
            "oem1.inf.exe",
            "oem*.inf",
            "../oem1.inf",
            "prnms009.inf",
        ] {
            assert!(!drivers::is_oem(s))
        }
    }
    #[test]
    fn preserves_comma_in_an_exact_port_name_before_splitting_pool() {
        let ports = ["A", "B", "A,B"].map(|name| Row::from([("Name".into(), name.into())]));
        assert_eq!(ports_for("A,B", &ports).len(), 1);
        assert_eq!(ports_for("A,B", &ports[..2]).len(), 2);
        let mixed = ports_for("A,missing", &ports[..2]);
        assert!(mixed[0].1.is_some());
        assert_eq!(mixed[1], ("missing", None));
    }
    #[test]
    fn csv_escapes_source_strings_and_keeps_json_values_intact() {
        assert_eq!(csv_cell("a,\"b"), "\"a,\"\"b\"");
        assert_eq!(csv_cell("=1+1"), "\"'=1+1\"");
    }
    #[test]
    #[ignore = "read-only inspection of installed Windows printers; no drivers are installed or modified"]
    fn local_windows_printer_inventory() {
        let sys = command::system_directory().unwrap();
        let inv = query(&sys, &AtomicBool::new(false)).unwrap();
        assert!(inv.warnings.is_empty(), "{:?}", inv.warnings);
        for q in &inv.queues {
            let d = inv
                .drivers
                .iter()
                .find(|d| field(q, "DriverName") == field(d, "Name"))
                .unwrap();
            println!(
                "{} -> {}",
                field(d, "Name"),
                drivers::published_inf(&sys, Path::new(field(d, "InfPath"))).unwrap()
            );
        }
    }
}
