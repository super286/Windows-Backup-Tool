use pc_transfer::{backup_folders, restore_folders};
use sha2::{Digest, Sha256};
use std::{fs, sync::atomic::AtomicBool};
use tempfile::tempdir;

#[test]
fn live_backup_cannot_be_restored_but_finished_items_survive_an_interruption() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tempdir().unwrap();
    let old = tmp.path().join("old");
    fs::create_dir(&old).unwrap();
    fs::write(old.join("done.txt"), "verified").unwrap();
    let cancel = AtomicBool::new(false);
    let p = backup_folders(
        &tmp.path().join("usb"),
        &[("documents".into(), old)],
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    let manifest = p.join("backup-manifest.json");
    let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    m["status"] = "running".into();
    fs::write(manifest, serde_json::to_vec(&m).unwrap()).unwrap();
    let lock = fs::File::options()
        .write(true)
        .share_mode(0)
        .open(p.join("backup-session.lock"))
        .unwrap();
    let new = tmp.path().join("other-profile");
    let targets = [("documents".into(), new.clone())];
    let recover = || restore_folders(&p, &targets, None, None, &cancel, &mut |_| {});
    assert!(recover().is_err());
    assert!(!new.exists());
    drop(lock);
    assert!(recover().unwrap().starts_with("還原有缺漏"));
    assert_eq!(fs::read(new.join("done.txt")).unwrap(), b"verified");
}

#[test]
fn verifies_a_mixed_size_unicode_tree_and_detects_a_missing_package_file() {
    let tmp = tempdir().unwrap();
    let source = tmp.path().join("舊使用者/文件");
    let archive = tmp.path().join("USB");
    let target = tmp.path().join("新使用者/重新導向的文件");
    fs::create_dir_all(source.join("專案資料")).unwrap();
    let mut fixture = vec![0u8; 16 * 1024 * 1024];
    for (i, byte) in fixture.iter_mut().enumerate() {
        *byte = ((i / 997 + i % 251) % 256) as u8;
    }
    fs::write(source.join("專案資料/大檔.bin"), &fixture).unwrap();
    let expected = Sha256::digest(&fixture);
    drop(fixture);
    for i in 0..512 {
        fs::write(
            source.join(format!("專案資料/表單-{i}.txt")),
            format!("案件 {i}"),
        )
        .unwrap()
    }
    let running = AtomicBool::new(false);
    let root = backup_folders(
        &archive,
        &[("documents".into(), source)],
        &running,
        &mut |_| {},
    )
    .unwrap();
    let targets = [("documents".into(), target.clone())];
    let report = restore_folders(&root, &targets, None, None, &running, &mut |_| {}).unwrap();
    assert!(report.starts_with("還原完成"), "{report}");
    assert_eq!(
        Sha256::digest(fs::read(target.join("專案資料/大檔.bin")).unwrap()),
        expected
    );
    for i in 0..512 {
        assert_eq!(
            fs::read_to_string(target.join(format!("專案資料/表單-{i}.txt"))).unwrap(),
            format!("案件 {i}")
        )
    }
    fs::remove_file(root.join("Data/documents/專案資料/表單-105.txt")).unwrap();
    let report = restore_folders(&root, &targets, None, None, &running, &mut |_| {}).unwrap();
    assert!(report.starts_with("還原有缺漏"), "{report}");
}

#[test]
fn cancelled_backup_is_identifiable_and_has_no_successful_items() {
    let tmp = tempdir().unwrap();
    let old = tmp.path().join("old");
    fs::create_dir(&old).unwrap();
    let root = backup_folders(
        &tmp.path().join("backup"),
        &[("documents".into(), old)],
        &AtomicBool::new(true),
        &mut |_| {},
    )
    .unwrap();
    let m: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("backup-manifest.json")).unwrap()).unwrap();
    assert_eq!(m["status"], "cancelled");
    assert_eq!(m["folders"][0]["status"], "pending");
}
