use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use pc_transfer::{backup_folders, default_backup_destination};
use tempfile::{Builder, tempdir_in};

const EXE_DIR_ENV: &str = "PC_TRANSFER_PROOF_EXE_DIR";
const WORK_DIR_ENV: &str = "PC_TRANSFER_PROOF_WORK_DIR";
const PROOF_PASSED: &str = "Verified backup beside the staged executable";

fn directory_entries(dir: &Path) -> Vec<OsString> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
        .map(|entry| entry.expect("read directory entry").file_name())
        .collect();
    entries.sort();
    entries
}

#[test]
fn default_backup_goes_beside_the_executable() {
    let workspace = Builder::new()
        .prefix("PC Transfer 測試 ")
        .tempdir()
        .unwrap();
    let exe_dir = workspace.path().join("備份程式 Backup Program");
    let work_dir = workspace.path().join("工作目錄 Working Directory");
    fs::create_dir(&exe_dir).unwrap();
    fs::create_dir(&work_dir).unwrap();
    let exe = exe_dir.join("program_location.exe");
    fs::copy(env::current_exe().unwrap(), &exe).expect("stage the test executable");

    let output = Command::new(&exe)
        .args([
            "--ignored",
            "--exact",
            "staged_executable_backup",
            "--nocapture",
        ])
        .current_dir(&work_dir)
        .env(EXE_DIR_ENV, &exe_dir)
        .env(WORK_DIR_ENV, &work_dir)
        .output()
        .expect("run the staged test executable");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains(PROOF_PASSED),
        "staged test exited with {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}

#[test]
#[ignore = "run by the parent test or explicitly from an isolated staging directory"]
fn staged_executable_backup() {
    let expected_exe_dir = PathBuf::from(env::var_os(EXE_DIR_ENV).expect(EXE_DIR_ENV));
    let expected_work_dir = PathBuf::from(env::var_os(WORK_DIR_ENV).expect(WORK_DIR_ENV));
    assert!(expected_exe_dir.is_absolute() && expected_work_dir.is_absolute());

    let exe = fs::canonicalize(env::current_exe().unwrap()).expect("resolve the staged executable");
    let exe_dir = exe.parent().unwrap();
    let work_dir = env::current_dir().unwrap();
    let resolved_work_dir = fs::canonicalize(&work_dir).unwrap();
    assert_eq!(exe_dir, fs::canonicalize(expected_exe_dir).unwrap());
    assert_eq!(
        resolved_work_dir,
        fs::canonicalize(expected_work_dir).unwrap()
    );
    assert_ne!(exe_dir, resolved_work_dir);
    assert!(
        directory_entries(&work_dir).is_empty(),
        "use an empty working directory"
    );

    let destination = default_backup_destination().expect("resolve the default backup destination");
    assert_eq!(fs::canonicalize(&destination).unwrap(), exe_dir);

    let fixture = tempdir_in(&work_dir).unwrap();
    let documents = fixture.path().join("Documents");
    fs::create_dir(&documents).unwrap();
    let fixture_name = "合成資料.bin";
    let fixture_bytes = b"synthetic Documents input\x00\xff\r\n";
    fs::write(documents.join(fixture_name), fixture_bytes).unwrap();
    let exe_entries_before = directory_entries(exe_dir);
    let work_entries_before = directory_entries(&work_dir);

    let package = backup_folders(
        &destination,
        &[("documents".into(), documents)],
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .expect("back up the synthetic Documents folder");

    let package = fs::canonicalize(package).expect("resolve the new package");
    assert_eq!(package.parent(), Some(exe_dir));
    let package_name = package.file_name().unwrap();
    let (prefix, suffix) = package_name.to_str().unwrap().rsplit_once('_').unwrap();
    let (host, stamp) = prefix.rsplit_once('_').unwrap();
    let (date, time) = stamp.split_once('-').unwrap();
    assert!(!host.is_empty());
    for (digits, width) in [(date, 8), (time, 6), (suffix, 6)] {
        assert_eq!(digits.len(), width);
        assert!(digits.bytes().all(|c| c.is_ascii_digit()));
    }
    assert!(!exe_entries_before.iter().any(|name| name == package_name));
    let mut expected_entries = exe_entries_before;
    expected_entries.push(package_name.to_owned());
    expected_entries.sort();
    assert_eq!(directory_entries(exe_dir), expected_entries);
    assert_eq!(directory_entries(&work_dir), work_entries_before);

    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(package.join("backup-manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["status"], "complete");
    assert_eq!(
        fs::read(package.join("Data/documents").join(fixture_name)).unwrap(),
        fixture_bytes
    );
    fixture
        .close()
        .expect("remove the synthetic Documents fixture");
    assert!(directory_entries(&work_dir).is_empty());
    println!("{PROOF_PASSED}");
}
