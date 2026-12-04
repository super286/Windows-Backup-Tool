use std::{env, io};

fn main() -> io::Result<()> {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    for (binary, icon, description) in [
        ("Backup", "assets/backup.ico", "Windows 換機備份"),
        ("Restore", "assets/restore.ico", "Windows 換機還原"),
    ] {
        println!("cargo:rerun-if-changed={icon}");
        winresource::WindowsResource::new()
            .set_icon(icon)
            .set("FileDescription", description)
            .set("OriginalFilename", &format!("{binary}.exe"))
            .set("ProductName", "Windows 換機工具")
            .compile_for(binary)?;
    }
    Ok(())
}
