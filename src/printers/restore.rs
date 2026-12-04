use super::*;
use std::{collections::BTreeSet, net::IpAddr};

#[derive(Clone, Debug)]
pub struct PrinterChoice {
    pub name: String,
    pub driver: String,
    pub port: String,
    pub available: bool,
    pub detail: String,
}
#[derive(Serialize)]
struct Request<'a> {
    name: &'a str,
    driver: &'a str,
    port: &'a str,
    monitor: &'a str,
    kind: &'static str,
    host: &'a str,
    number: u16,
    lpr: &'a str,
    byte_counting: bool,
    inf_name: &'a str,
    provider: &'a str,
    version: &'a str,
}
fn label(s: &str) -> bool {
    driver_model(s) && !s.contains('/')
}

// Windows treats model names as display strings. Inbox models include "Generic / Text Only".
fn driver_model(s: &str) -> bool {
    !s.trim().is_empty()
        && s.trim() == s
        && s.encode_utf16().count() <= 255
        && !s.chars().any(char::is_control)
        && !s.contains(['\\', '*', '?', '[', ']'])
}
fn builtin(s: &str) -> bool {
    let n = s.to_ascii_uppercase();
    if matches!(n.as_str(), "PORTPROMPT:" | "FILE:") {
        return true;
    }
    if let Some(num) = n.strip_prefix("USB") {
        return num.len() == 3 && num.bytes().all(|c| c.is_ascii_digit());
    }
    if let Some(num) = n
        .strip_suffix(':')
        .and_then(|v| v.strip_prefix("LPT").or_else(|| v.strip_prefix("COM")))
    {
        return num.parse::<u16>().is_ok_and(|i| i > 0 && i < 257);
    }
    false
}
fn valid_host(s: &str) -> bool {
    s.parse::<IpAddr>().is_ok()
        || (s.len() <= 253
            && s.trim_end_matches('.').split('.').all(|part| {
                !part.is_empty()
                    && part.len() <= 63
                    && part.as_bytes()[0].is_ascii_alphanumeric()
                    && part
                        .as_bytes()
                        .last()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }))
}
fn request<'a>(inv: &'a Inventory, q: &'a Row) -> Result<Request<'a>, String> {
    let name = field(q, "Name");
    let driver = field(q, "DriverName");
    let port = field(q, "PortName");
    if !label(name)
        || name.contains(',')
        || !driver_model(driver)
        || !label(port)
        || !field(q, "ComputerName").is_empty()
        || field(q, "Type").eq_ignore_ascii_case("Connection")
    {
        return Err("僅支援具明確名稱、驅動及單一連接埠的本機佇列".into());
    }
    let mut ports = inv
        .ports
        .iter()
        .filter(|p| field(p, "Name").eq_ignore_ascii_case(port));
    let p = ports.next();
    if ports.next().is_some() {
        return Err("備份中有重複的連接埠紀錄".into());
    }
    let mut r = Request {
        name,
        driver,
        port,
        monitor: p.map_or("", |p| field(p, "PortMonitor")),
        kind: "existing",
        host: "",
        number: 0,
        lpr: "",
        byte_counting: false,
        inf_name: "",
        provider: "",
        version: "",
    };
    if builtin(port) {
        return Ok(r);
    }
    let p = p.ok_or("備份缺少此連接埠的設定，或使用多埠集區")?;
    if !field(p, "PortMonitor").eq_ignore_ascii_case("Standard TCP/IP Port")
        && !field(p, "PortClass").eq_ignore_ascii_case("MSFT_TcpIpPrinterPort")
    {
        return Err("此連接埠需要廠商工具或手動設定".into());
    }
    if port.contains(',') {
        return Err("不支援多埠集區".into());
    }
    r.host = field(p, "PrinterHostAddress");
    if !valid_host(r.host) {
        return Err("TCP/IP 連接埠缺少有效的主機位址".into());
    }
    match field(p, "Protocol").to_ascii_lowercase().as_str() {
        "1" | "raw" => {
            r.kind = "raw";
            r.number = field(p, "PortNumber")
                .parse::<u16>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("RAW 連接埠號無效")?;
        }
        "2" | "lpr" => {
            r.kind = "lpr";
            r.lpr = field(p, "LprQueueName");
            if !label(r.lpr) {
                return Err("LPR 佇列名稱無效".into());
            }
            r.byte_counting = match field(p, "LprByteCounting").to_ascii_lowercase().as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => return Err("LPR 位元組計數設定不明".into()),
            };
        }
        _ => return Err("無法辨識 TCP/IP 通訊協定".into()),
    }
    Ok(r)
}
fn backup_driver<'a>(inv: &'a Inventory, name: &str) -> Result<&'a Row, String> {
    let mut found = inv
        .drivers
        .iter()
        .filter(|d| field(d, "Name").eq_ignore_ascii_case(name));
    let row = found.next().ok_or("備份缺少此驅動的對照紀錄")?;
    if found.next().is_some() {
        return Err("備份中有重複的同名驅動".into());
    }
    Ok(row)
}
fn plan<'a>(
    inv: &'a Inventory,
    q: &'a Row,
) -> Result<(Request<'a>, Option<String>, &'a Row), String> {
    let name = field(q, "Name");
    let driver = field(q, "DriverName");
    if name.trim().is_empty()
        || name.encode_utf16().count() > 512
        || name.chars().any(char::is_control)
        || !driver_model(driver)
    {
        return Err("無效的印表機或驅動名稱".into());
    }
    let d = backup_driver(inv, driver)?;
    if inv
        .queues
        .iter()
        .filter(|p| field(p, "Name").eq_ignore_ascii_case(name))
        .count()
        != 1
    {
        return Err("備份有重複的佇列名稱".into());
    }
    let (mut r, reason) = match request(inv, q) {
        Ok(r) => (r, None),
        Err(e) => (
            Request {
                name: "",
                driver,
                port: "",
                monitor: "",
                kind: "driver_only",
                host: "",
                number: 0,
                lpr: "",
                byte_counting: false,
                inf_name: "",
                provider: "",
                version: "",
            },
            Some(e),
        ),
    };
    r.inf_name = Path::new(field(d, "InfPath"))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    r.provider = field(d, "Provider");
    r.version = field(d, "DriverVersion");
    if r.inf_name.is_empty() || r.provider.is_empty() || r.version.parse::<u64>().is_err() {
        return Err("備份缺少原始 INF、驅動提供者或版本，無法核對新機驅動".into());
    }
    Ok((r, reason, d))
}
pub fn printer_choices(package: &Path) -> Result<Vec<PrinterChoice>, String> {
    let inv = package::inventory(package)?;
    Ok(inv
        .queues
        .iter()
        .map(|q| {
            let (available, detail) = match plan(&inv, q) {
                Err(e) => (false, e),
                Ok((_, reason, d)) => {
                    let detail = match package::available(package, d) {
                        Ok(()) => "安裝時核對新機的驅動與原始套件".into(),
                        Err(e) => format!("{e}；僅能沿用新機已登錄且相符的驅動"),
                    };
                    (
                        true,
                        if let Some(e) = reason {
                            format!("僅驅動；佇列需人工處理（{e}）。{detail}")
                        } else {
                            detail
                        },
                    )
                }
            };
            PrinterChoice {
                name: field(q, "Name").into(),
                driver: field(q, "DriverName").into(),
                port: field(q, "PortName").into(),
                available,
                detail,
            }
        })
        .collect())
}

#[derive(Deserialize)]
struct Reply {
    will_create: bool,
    state: String,
    detail: String,
}
fn run(
    system: &Path,
    r: &Request<'_>,
    action: &str,
    inf: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<Reply, String> {
    let ps = system.join("WindowsPowerShell/v1.0");
    let mut cmd = Command::new(ps.join("powershell.exe"));
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        include_str!("restore.ps1"),
    ])
    .env("PSModulePath", ps.join("Modules"))
    .env(
        "PC_TRANSFER_PRINTER_DATA",
        serde_json::to_string(r).map_err(|e| e.to_string())?,
    )
    .env("PC_TRANSFER_PRINTER_ACTION", action)
    .env("PC_TRANSFER_PRINTER_INF", inf.unwrap_or(Path::new("")));
    if let Some(windows) = system.parent() {
        cmd.env("SystemRoot", windows).env("windir", windows);
    }
    let b = command::command_output(cmd, system, Duration::from_secs(120), cancel, true)?;
    serde_json::from_slice(&b).map_err(|e| format!("無法讀取 Windows 的列印結果：{e}"))
}
fn restore_one(
    package: &Path,
    system: &Path,
    inv: &Inventory,
    name: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<(bool, String), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    let mut qs = inv
        .queues
        .iter()
        .filter(|q| field(q, "Name").eq_ignore_ascii_case(name));
    let q = qs.next().ok_or("備份清單沒有選取的印表機")?;
    if qs.next().is_some() {
        return Err("備份內有多個同名佇列".into());
    }
    let (mut r, mut driver_only, d) = plan(inv, q)?;
    progress(format!("印表機「{name}」正在核對新機現況"));
    let mut inspect = run(system, &r, "inspect", None, cancel)?;
    if inspect.state == "manual" {
        driver_only = Some(inspect.detail);
        r.kind = "driver_only";
        r.name = "";
        r.port = "";
        inspect = run(system, &r, "inspect", None, cancel)?;
    }
    let complete = driver_only.is_none();
    let note = driver_only
        .map(|e| format!("；驅動已就緒，佇列需人工處理（{e}）"))
        .unwrap_or_default();
    let inf = match inspect.state.as_str() {
        "existing" => return Ok((complete, inspect.detail + &note)),
        "ready" => None,
        "driver" => {
            progress(format!("印表機「{name}」正在驗證與匯入驅動套件"));
            let path = package::prepare(package, d, system, cancel)?;
            progress(format!(
                "印表機「{name}」已核對 Windows 驅動程式存放區中的套件，準備登錄列印驅動"
            ));
            Some(path)
        }
        _ => return Err("無法辨認新機的印表機狀態".into()),
    };
    // Check the actual operator's per-user default before Add-Printer. Keep cleanup
    // outside the cancellable child so timeout, cancellation and partial errors run it.
    let before = if inspect.will_create {
        current_default_printer()?
    } else {
        None
    };
    let applied = run(system, &r, "apply", inf.as_deref(), cancel);
    let restored =
        preserve_default_printer(before.as_deref(), std::slice::from_ref(&name.to_owned()));
    let (reply, reset) = match (applied, restored) {
        (Ok(reply), Ok(reset)) => (reply, reset),
        (Err(cmd), Err(def)) => return Err(format!("{cmd}；{def}")),
        (Err(e), _) | (_, Err(e)) => return Err(e),
    };
    let note = if reset {
        format!("；已恢復原預設印表機{note}")
    } else {
        note
    };
    if !matches!(reply.state.as_str(), "existing" | "complete") {
        return Err("Windows 沒有回報已完成".into());
    }
    Ok((complete, reply.detail + &note))
}
pub fn restore_selected(
    package: &Path,
    names: &[String],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<bool, String> {
    if names.is_empty() {
        return Ok(true);
    }
    if !crate::current_process_elevated()? {
        return Err("還原印表機需要系統管理員權限".into());
    }
    let inv = package::inventory(package)?;
    let system = command::system_directory()?;
    let mut seen = BTreeSet::new();
    let mut ok = true;
    for name in names {
        if !seen.insert(name.to_lowercase()) {
            continue;
        }
        match restore_one(package, &system, &inv, name, cancel, progress) {
            Ok((true, message)) => progress(format!("印表機「{name}」完成：{message}")),
            Ok((false, message)) => {
                ok = false;
                progress(format!("印表機「{name}」部分完成：{message}"));
            }
            Err(e) => {
                ok = false;
                progress(format!("印表機「{name}」未完成：{e}"));
            }
        }
    }
    Ok(ok)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generic_text_only_is_a_valid_driver_for_local_and_manual_queues() {
        let model = "Generic / Text Only";
        let mut inv: Inventory = serde_json::from_value(serde_json::json!({
            "queues": [{"Name": "Text printer", "DriverName": model, "PortName": "PORTPROMPT:"}],
            "drivers": [{"Name": model, "InfPath": "prnge001.inf", "Provider": "Microsoft", "DriverVersion": "1"}],
            "ports": [],
            "default_printer": "",
            "warnings": []
        }))
        .unwrap();
        let (local, reason, _) = plan(&inv, &inv.queues[0]).unwrap();
        assert_eq!(local.kind, "existing");
        assert_eq!(local.driver, model);
        assert!(reason.is_none());
        inv.queues[0].insert("PortName".into(), "Vendor port".into());
        let (manual, reason, _) = plan(&inv, &inv.queues[0]).unwrap();
        assert_eq!(manual.kind, "driver_only");
        assert_eq!(manual.driver, model);
        assert!(reason.is_some());
    }
}
