use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use pc_transfer::{backup_folders, restore_folders};
use serde_json::Value;
use tempfile::tempdir;

fn write_file(path: &Path, contents: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn read_manifest(package: &Path) -> Value {
    let bytes = fs::read(package.join("backup-manifest.json")).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn restores_relocated_package_into_a_different_user_profile() {
    let workspace = tempdir().unwrap();
    let source_profile = workspace.path().join("old-user");
    let source_documents = source_profile.join("Documents");
    let source_desktop = source_profile.join("Desktop");
    write_file(
        &source_documents.join("projects").join("notes.txt"),
        b"notes",
    );
    write_file(&source_desktop.join("welcome.txt"), b"desktop file");

    let destination = workspace.path().join("backup");
    fs::create_dir(&destination).unwrap();
    let cancel = AtomicBool::new(false);
    let package = backup_folders(
        &destination,
        &[
            ("documents".into(), source_documents),
            ("desktop".into(), source_desktop),
        ],
        &cancel,
        &mut |_| {},
    )
    .expect("back up both folders");

    let manifest = read_manifest(&package);
    assert_eq!(manifest["format_version"].as_u64(), Some(1));
    assert_eq!(manifest["status"].as_str(), Some("complete"));
    let relocated = workspace.path().join("relocated-package");
    fs::rename(&package, &relocated).unwrap();
    fs::remove_dir_all(&source_profile).unwrap();

    let target_profile = workspace.path().join("new-user");
    let target_documents = target_profile.join("Documents");
    let target_desktop = target_profile.join("Desktop");
    restore_folders(
        &relocated,
        &[
            ("desktop".into(), target_desktop.clone()),
            ("documents".into(), target_documents.clone()),
        ],
        None,
        None,
        &cancel,
        &mut |_| {},
    )
    .expect("restore by folder ID from the relocated package");

    assert_eq!(
        fs::read(target_documents.join("projects").join("notes.txt")).unwrap(),
        b"notes"
    );
    assert_eq!(
        fs::read(target_desktop.join("welcome.txt")).unwrap(),
        b"desktop file"
    );
}

#[test]
fn preserves_both_same_size_files_without_duplicating_the_conflict_on_repeat() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("source");
    let target = workspace.path().join("target");
    let destination = workspace.path().join("backup");
    fs::create_dir(&destination).unwrap();
    write_file(&source.join("note.txt"), b"saved");
    let existing = target.join("note.txt");
    write_file(&existing, b"local");

    let cancel = AtomicBool::new(false);
    let package = backup_folders(
        &destination,
        &[("documents".into(), source)],
        &cancel,
        &mut |_| {},
    )
    .expect("back up the source file");
    let targets = [("documents".into(), target.clone())];
    let restore = || {
        restore_folders(&package, &targets, None, None, &cancel, &mut |_| {})
            .expect("restore without overwriting the target file");
    };
    let saved_copies = || -> Vec<PathBuf> {
        fs::read_dir(&target)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| entry.path())
            .filter(|path| fs::read(path).unwrap() == b"saved")
            .collect()
    };

    restore();
    assert_eq!(fs::read(&existing).unwrap(), b"local");
    let first_restore = saved_copies();
    assert_eq!(first_restore.len(), 1, "expected one conflict copy");

    restore();
    assert_eq!(fs::read(&existing).unwrap(), b"local");
    assert_eq!(saved_copies(), first_restore);
}

#[test]
fn restores_manual_files_added_after_backup() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("source");
    let destination = workspace.path().join("backup");
    fs::create_dir(&destination).unwrap();
    write_file(&source.join("note.txt"), b"automatic backup");
    let cancel = AtomicBool::new(false);
    let package = backup_folders(
        &destination,
        &[("desktop".into(), source)],
        &cancel,
        &mut |_| {},
    )
    .expect("create the backup before adding manual files");

    let manual_c_file = Path::new("extra").join("from-c.txt");
    let manual_d_file = Path::new("extra").join("from-d.txt");
    write_file(&package.join("drive_C").join(&manual_c_file), b"manual C");
    write_file(&package.join("drive_D").join(&manual_d_file), b"manual D");
    let manual_c = workspace.path().join("manual-c");
    let manual_d = workspace.path().join("manual-d");
    let desktop = workspace.path().join("new-user").join("Desktop");

    restore_folders(
        &package,
        &[("desktop".into(), desktop.clone())],
        Some(&manual_c),
        Some(&manual_d),
        &cancel,
        &mut |_| {},
    )
    .expect("restore automatic and manual files");

    assert_eq!(
        fs::read(desktop.join("note.txt")).unwrap(),
        b"automatic backup"
    );
    assert_eq!(fs::read(manual_c.join(manual_c_file)).unwrap(), b"manual C");
    assert_eq!(fs::read(manual_d.join(manual_d_file)).unwrap(), b"manual D");
}

#[test]
fn records_missing_expected_folder_in_a_partial_backup() {
    let workspace = tempdir().unwrap();
    let documents = workspace.path().join("Documents");
    let missing_desktop = workspace.path().join("Desktop");
    let destination = workspace.path().join("backup");
    fs::create_dir(&destination).unwrap();
    write_file(&documents.join("available.txt"), b"available");
    let cancel = AtomicBool::new(false);
    let package = backup_folders(
        &destination,
        &[
            ("documents".into(), documents),
            ("desktop".into(), missing_desktop),
        ],
        &cancel,
        &mut |_| {},
    )
    .expect("keep the package when one expected folder is missing");

    let manifest = read_manifest(&package);
    assert_eq!(manifest["status"].as_str(), Some("partial"));
    let folders = manifest["folders"].as_array().expect("manifest folders");
    assert!(
        folders
            .iter()
            .any(|folder| folder["id"].as_str() == Some("desktop")),
        "missing desktop folder must be recorded: {manifest}"
    );

    let documents_entry = folders
        .iter()
        .find(|folder| folder["id"].as_str() == Some("documents"))
        .expect("manifest entry for the available documents folder");
    let directory = Path::new(documents_entry["directory"].as_str().unwrap());
    assert!(directory.is_relative());
    assert_eq!(
        fs::read(package.join(directory).join("available.txt")).unwrap(),
        b"available"
    );
}

#[test]
fn rejects_manifest_directory_that_escapes_the_package() {
    let workspace = tempdir().unwrap();
    let documents = workspace.path().join("Documents");
    let destination = workspace.path().join("backup");
    fs::create_dir(&destination).unwrap();
    write_file(&documents.join("legitimate.txt"), b"backup data");
    let cancel = AtomicBool::new(false);
    let package = backup_folders(
        &destination,
        &[("documents".into(), documents)],
        &cancel,
        &mut |_| {},
    )
    .expect("create a valid package to tamper with");
    let outside = package.parent().unwrap().join("outside-package");
    write_file(&outside.join("outside.txt"), b"outside data");

    let mut manifest = read_manifest(&package);
    let documents_entry = manifest["folders"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|folder| folder["id"].as_str() == Some("documents"))
        .expect("manifest entry for documents");
    documents_entry["directory"] = Value::from("../outside-package");
    fs::write(
        package.join("backup-manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();

    let target = workspace.path().join("restored-documents");
    fs::create_dir(&target).unwrap();
    let result = restore_folders(
        &package,
        &[("documents".into(), target.clone())],
        None,
        None,
        &cancel,
        &mut |_| {},
    );

    assert!(result.is_err(), "restore accepted the escaping path");
    assert!(fs::read_dir(&target).unwrap().next().is_none());
}
