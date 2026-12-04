use std::{
    ffi::OsString,
    io, mem,
    net::Ipv4Addr,
    os::windows::ffi::OsStringExt,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    ptr, slice,
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_BUFFER_OVERFLOW, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_DATA, ERROR_SUCCESS, HANDLE,
        SYSTEMTIME,
    },
    NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
    Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS},
    Security::{GetLengthSid, GetTokenInformation, IsValidSid, TOKEN_QUERY, TOKEN_USER, TokenUser},
    System::{
        Com::CoTaskMemFree,
        SystemInformation::{ComputerNamePhysicalDnsHostname, GetComputerNameExW, GetLocalTime},
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
        WindowsProgramming::GetUserNameW,
    },
    UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Favorites,
        FOLDERID_LocalAppData, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Videos,
        KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
    },
    UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId},
};

fn process_token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut raw_token = ptr::null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw_token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw_token) })
}

/// True when this process has an elevated token, including a prior Run as administrator.
pub fn current_process_elevated() -> Result<bool, String> {
    use windows_sys::Win32::Security::{TOKEN_ELEVATION, TokenElevation};
    let token = process_token(unsafe { GetCurrentProcess() }).map_err(|e| e.to_string())?;
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut bytes = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(elevation.TokenIsElevated != 0)
}

fn process_user_sid(process: HANDLE) -> io::Result<Vec<u8>> {
    let token = process_token(process)?;
    let mut bytes = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut bytes,
        )
    };
    let sizing_error = io::Error::last_os_error();
    if sizing_error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || bytes == 0 {
        return Err(sizing_error);
    }
    // TOKEN_USER contains a pointer and must use pointer-aligned storage.
    let mut storage = vec![0usize; (bytes as usize).div_ceil(mem::size_of::<usize>())];
    let user = storage.as_mut_ptr().cast::<TOKEN_USER>();
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { (*user).User.Sid };
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "使用者識別碼無效",
        ));
    }
    let size = unsafe { GetLengthSid(sid) } as usize;
    Ok(unsafe { slice::from_raw_parts(sid.cast::<u8>(), size) }.to_vec())
}

pub fn check_interactive_identity() -> Result<(), String> {
    // The shell window belongs to this interactive desktop (including an RDP desktop).
    // Use its primary token, not the owner of the physical console session.
    let shell = unsafe { GetShellWindow() };
    let mut pid = 0;
    if shell.is_null() || unsafe { GetWindowThreadProcessId(shell, &mut pid) } == 0 || pid == 0 {
        return Err(
            "無法確認互動桌面的登入帳號。請登入要處理資料的 Windows 帳號，再從該桌面開啟程式。"
                .into(),
        );
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(format!(
            "無法核對目前桌面的使用者。請從該帳號的桌面啟動程式。（{}）",
            io::Error::last_os_error()
        ));
    }
    let shell_process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let desktop_sid = process_user_sid(shell_process.as_raw_handle())
        .map_err(|e| format!("無法讀取桌面登入身分。請從要處理資料的帳號直接啟動程式。（{e}）"))?;
    let process_sid = process_user_sid(unsafe { GetCurrentProcess() })
        .map_err(|e| format!("無法確認程式的執行身分。（{e}）"))?;
    if desktop_sid != process_sid {
        return Err(
            "程式的執行帳號與桌面登入帳號不同。請從要備份或還原資料的帳號直接啟動程式。".into(),
        );
    }
    Ok(())
}

// Input is a Windows API-owned, NUL-terminated UTF-16 string, alive for this call.
unsafe fn copy_wide(value: *const u16) -> OsString {
    if value.is_null() {
        return OsString::new();
    }
    unsafe {
        let mut length = 0;
        while *value.add(length) != 0 {
            length += 1;
        }
        OsString::from_wide(slice::from_raw_parts(value, length))
    }
}

pub fn known_folder(id: &str) -> Result<PathBuf, String> {
    let guid = match id {
        "local_app_data" => FOLDERID_LocalAppData,
        "desktop" => FOLDERID_Desktop,
        "documents" => FOLDERID_Documents,
        "downloads" => FOLDERID_Downloads,
        "music" => FOLDERID_Music,
        "pictures" => FOLDERID_Pictures,
        "videos" => FOLDERID_Videos,
        "favorites" => FOLDERID_Favorites,
        _ => return Err(format!("無法辨識的個人資料夾：{id}")),
    };
    // Resolve the configured path even when it is offline or has not yet been created.
    let mut value = ptr::null_mut();
    let status = unsafe {
        SHGetKnownFolderPath(
            &guid,
            KF_FLAG_DONT_VERIFY as u32,
            ptr::null_mut(),
            &mut value,
        )
    };
    let path = if status >= 0 && !value.is_null() {
        PathBuf::from(unsafe { copy_wide(value) })
    } else {
        PathBuf::new()
    };
    unsafe { CoTaskMemFree(value.cast()) };
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(format!("無法取得 {id} 的路徑（HRESULT 0x{status:08X}）"))
    }
}

pub fn computer_name() -> Result<String, String> {
    let mut buffer = [0; 256];
    let mut length = buffer.len() as u32;
    let ok = unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            buffer.as_mut_ptr(),
            &mut length,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(String::from_utf16_lossy(&buffer[..length as usize]))
}

fn account_name() -> Result<String, String> {
    // UNLEN is 256; the reported length includes the terminating NUL.
    let mut buffer = [0; 257];
    let mut length = buffer.len() as u32;
    if unsafe { GetUserNameW(buffer.as_mut_ptr(), &mut length) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(String::from_utf16_lossy(
        &buffer[..length.saturating_sub(1) as usize],
    ))
}

fn local_timestamp() -> String {
    let mut time: SYSTEMTIME = unsafe { mem::zeroed() };
    unsafe { GetLocalTime(&mut time) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
    )
}

fn subnet_mask(prefix: u8) -> Option<Ipv4Addr> {
    match prefix {
        0 => Some(Ipv4Addr::UNSPECIFIED),
        1..=32 => Some(Ipv4Addr::from(u32::MAX << (32 - prefix))),
        _ => None,
    }
}

// The caller holds the containing GetAdaptersAddresses buffer for the whole traversal.
unsafe fn ipv4(address: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
    if address.lpSockaddr.is_null()
        || address.iSockaddrLength < mem::size_of::<SOCKADDR_IN>() as i32
    {
        return None;
    }
    let socket = unsafe { &*address.lpSockaddr.cast::<SOCKADDR_IN>() };
    if socket.sin_family != AF_INET {
        return None;
    }
    let octets = unsafe { socket.sin_addr.S_un.S_addr.to_ne_bytes() };
    Some(Ipv4Addr::from(octets))
}

struct Adapter {
    name: String,
    dhcp: bool,
    addresses: Vec<(Ipv4Addr, u8)>,
    gateways: Vec<Ipv4Addr>,
    dns: Vec<Ipv4Addr>,
}

unsafe fn read_adapter(raw: &IP_ADAPTER_ADDRESSES_LH) -> Option<Adapter> {
    if raw.OperStatus != IfOperStatusUp || raw.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
        return None;
    }
    let mut addresses = Vec::new();
    let mut current = raw.FirstUnicastAddress;
    while let Some(item) = unsafe { current.as_ref() } {
        if let Some(ip) = unsafe { ipv4(&item.Address) } {
            addresses.push((ip, item.OnLinkPrefixLength));
        }
        current = item.Next;
    }
    if addresses.is_empty() {
        return None;
    }
    let mut gateways = Vec::new();
    let mut current = raw.FirstGatewayAddress;
    while let Some(item) = unsafe { current.as_ref() } {
        if let Some(ip) = unsafe { ipv4(&item.Address) } {
            gateways.push(ip);
        }
        current = item.Next;
    }
    let mut dns = Vec::new();
    let mut current = raw.FirstDnsServerAddress;
    while let Some(item) = unsafe { current.as_ref() } {
        if let Some(ip) = unsafe { ipv4(&item.Address) } {
            dns.push(ip);
        }
        current = item.Next;
    }
    Some(Adapter {
        name: unsafe { copy_wide(raw.FriendlyName) }
            .to_string_lossy()
            .into_owned(),
        dhcp: unsafe { raw.Anonymous2.Flags } & IP_ADAPTER_DHCP_ENABLED != 0,
        addresses,
        gateways,
        dns,
    })
}

fn network_snapshot() -> Result<Vec<Adapter>, String> {
    let mut bytes = 15_000u32;
    for _ in 0..4 {
        // u64 storage supplies the alignment required by Windows' adapter structures.
        let mut buffer = vec![0u64; (bytes as usize).div_ceil(mem::size_of::<u64>())];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
        let result =
            unsafe { GetAdaptersAddresses(AF_INET.into(), flags, ptr::null(), first, &mut bytes) };
        match result {
            ERROR_NO_DATA => return Ok(Vec::new()),
            ERROR_BUFFER_OVERFLOW => continue,
            ERROR_SUCCESS => (),
            _ => return Err(io::Error::from_raw_os_error(result as i32).to_string()),
        }
        let mut adapters = Vec::new();
        let mut current = first;
        while let Some(raw) = unsafe { current.as_ref() } {
            if let Some(adapter) = unsafe { read_adapter(raw) } {
                adapters.push(adapter);
            }
            current = raw.Next;
        }
        adapters.sort_by(|a, b| {
            (a.gateways.is_empty(), &a.name).cmp(&(b.gateways.is_empty(), &b.name))
        });
        return Ok(adapters);
    }
    Err("網路介面配置持續變動，無法完成盤點".into())
}

fn address_list(addresses: &[Ipv4Addr]) -> String {
    if addresses.is_empty() {
        return "未設定".into();
    }
    addresses
        .iter()
        .map(Ipv4Addr::to_string)
        .collect::<Vec<_>>()
        .join("、")
}

pub fn machine_summary() -> String {
    let unavailable = |e| format!("無法取得（{e}）");
    let mut lines = vec![
        format!("電腦名稱：{}", computer_name().unwrap_or_else(unavailable)),
        format!("使用者帳號：{}", account_name().unwrap_or_else(unavailable)),
        format!(
            "執行權限：{}",
            match current_process_elevated() {
                Ok(true) => "系統管理員".into(),
                Ok(false) => "一般使用者".into(),
                Err(error) => unavailable(error),
            }
        ),
        format!("擷取時間（來源電腦當地時間）：{}", local_timestamp()),
    ];
    match network_snapshot() {
        Ok(adapters) if adapters.is_empty() => {
            lines.push("沒有啟用且具有 IPv4 位址的網路介面。".into())
        }
        Err(error) => lines.push(format!("IPv4 網路資訊：無法取得（{error}）")),
        Ok(adapters) => {
            for adapter in adapters {
                lines.push(String::new());
                lines.push(format!("網路介面：{}", adapter.name));
                lines.push(format!(
                    "IPv4 設定：{}",
                    if adapter.dhcp {
                        "DHCP 自動取得"
                    } else {
                        "手動指定"
                    }
                ));
                for (address, prefix) in adapter.addresses {
                    let mask = subnet_mask(prefix)
                        .map(|ip| ip.to_string())
                        .unwrap_or_else(|| "無法取得".into());
                    lines.push(format!("IPv4 位址：{address}　子網路遮罩：{mask}"));
                }
                lines.push(format!("預設閘道：{}", address_list(&adapter.gateways)));
                lines.push(format!("DNS：{}", address_list(&adapter.dns)));
            }
        }
    }
    lines.push(String::new());
    lines.join("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_mask_including_extreme_prefixes() {
        assert_eq!(subnet_mask(0), Some(Ipv4Addr::UNSPECIFIED));
        assert_eq!(subnet_mask(23), Some(Ipv4Addr::new(255, 255, 254, 0)));
        assert_eq!(subnet_mask(32), Some(Ipv4Addr::BROADCAST));
        assert_eq!(subnet_mask(255), None);
    }

    #[test]
    fn unknown_folder_and_empty_network_field() {
        assert!(known_folder("other").is_err());
        assert_eq!(address_list(&[]), "未設定");
    }
}
