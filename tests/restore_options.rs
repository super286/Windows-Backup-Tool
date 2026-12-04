use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use pc_transfer::{backup_folders, restore_folders_selected};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write_file(path: &Path, contents: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn backup_two_folders(workspace: &Path) -> PathBuf {
    let documents = workspace.join("source-documents");
    let desktop = workspace.join("source-desktop");
    write_file(&documents.join("projects").join("notes.txt"), b"notes");
    write_file(&desktop.join("welcome.txt"), b"desktop file");
    let destination = workspace.join("backup");
    fs::create_dir(&destination).unwrap();

    backup_folders(
        &destination,
        &[("documents".into(), documents), ("desktop".into(), desktop)],
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .expect("back up both synthetic folders")
}

#[test]
fn restores_only_the_selected_folder_even_if_the_unselected_target_overlaps() {
    let workspace = tempdir().unwrap();
    let package = backup_two_folders(workspace.path());
    let documents = workspace.path().join("restored-documents");
    let desktop = package.join("unselected-desktop-target");

    let result = restore_folders_selected(
        &package,
        &[
            ("desktop".into(), desktop.clone()),
            ("documents".into(), documents.clone()),
        ],
        &["documents".into()],
        None,
        None,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .expect("restore the selected documents");

    assert!(result.complete, "{}", result.message);
    assert_eq!(
        fs::read(documents.join("projects").join("notes.txt")).unwrap(),
        b"notes"
    );
    assert!(!desktop.exists());
}

#[test]
fn restores_only_manual_files_when_no_folder_ids_are_selected() {
    let workspace = tempdir().unwrap();
    let package = backup_two_folders(workspace.path());
    let documents = workspace.path().join("restored-documents");
    let desktop = workspace.path().join("restored-desktop");
    let manual_c = workspace.path().join("manual-c");
    let manual_d = workspace.path().join("manual-d");
    let c_file = Path::new("extra").join("from-c.txt");
    let d_file = Path::new("extra").join("from-d.txt");
    write_file(&package.join("drive_C").join(&c_file), b"manual C");
    write_file(&package.join("drive_D").join(&d_file), b"manual D");

    let result = restore_folders_selected(
        &package,
        &[
            ("documents".into(), documents.clone()),
            ("desktop".into(), desktop.clone()),
        ],
        &[],
        Some(&manual_c),
        Some(&manual_d),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .expect("restore only manual files");

    assert!(result.complete, "{}", result.message);
    assert_eq!(fs::read(manual_c.join(c_file)).unwrap(), b"manual C");
    assert_eq!(fs::read(manual_d.join(d_file)).unwrap(), b"manual D");
    assert!(!documents.exists());
    assert!(!desktop.exists());
}

#[test]
fn rejects_an_empty_selection_before_writing() {
    let workspace = tempdir().unwrap();
    let package = backup_two_folders(workspace.path());
    let documents = workspace.path().join("restored-documents");
    let desktop = workspace.path().join("restored-desktop");

    let result = restore_folders_selected(
        &package,
        &[
            ("documents".into(), documents.clone()),
            ("desktop".into(), desktop.clone()),
        ],
        &[],
        None,
        None,
        &AtomicBool::new(false),
        &mut |_| {},
    );

    assert!(result.is_err(), "accepted a restore with no selections");
    assert!(!documents.exists());
    assert!(!desktop.exists());
}

#[test]
fn rejects_invalid_selections_before_copying_any_files() {
    let workspace = tempdir().unwrap();
    let package = backup_two_folders(workspace.path());
    let cases = [
        ("unknown-folder", Some("desktop"), "unknown ID"),
        ("downloads", Some("downloads"), "ID missing from the backup"),
        ("desktop", None, "ID missing from the targets"),
        ("documents", Some("desktop"), "duplicate selected ID"),
    ];

    for (selected_id, target_id, description) in cases {
        let documents = workspace.path().join("restored-documents");
        let other = workspace.path().join("other-target");
        let mut targets = vec![("documents".into(), documents.clone())];
        if let Some(target_id) = target_id {
            targets.push((target_id.into(), other.clone()));
        }
        let result = restore_folders_selected(
            &package,
            &targets,
            &["documents".into(), selected_id.into()],
            None,
            None,
            &AtomicBool::new(false),
            &mut |_| {},
        );

        assert!(result.is_err(), "accepted {description}");
        assert!(!documents.exists(), "copied documents with {description}");
        assert!(
            !other.exists(),
            "created the other target with {description}"
        );
    }
}

#[test]
fn restores_the_same_selected_files_with_an_inconsistent_source_name() {
    let workspace = tempdir().unwrap();
    let package = backup_two_folders(workspace.path());
    let manifest_path = package.join("backup-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let restore_documents = |target: &Path| {
        let result = restore_folders_selected(
            &package,
            &[("documents".into(), target.to_path_buf())],
            &["documents".into()],
            None,
            None,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .expect("restore the selected documents");
        assert!(result.complete, "{}", result.message);
        fs::read(target.join("projects").join("notes.txt")).unwrap()
    };
    let original = restore_documents(&workspace.path().join("original-source-name"));
    assert_eq!(original, b"notes");

    let wrong_name = json!("intentionally incorrect synthetic source name");
    assert!(manifest["computer"] != wrong_name);
    manifest["computer"] = wrong_name;
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let restored = restore_documents(&workspace.path().join("incorrect-source-name"));
    assert_eq!(restored, original);
}
