use std::{env, fs, path::PathBuf, sync::atomic::AtomicBool};

/// Invoked only by scripts/check_browser_bookmarks.py with its own disposable profiles.
#[test]
#[ignore = "interactive Chrome and Edge round trip; run scripts/check_browser_bookmarks.py"]
fn export_browser_fixture() {
    let workspace = PathBuf::from(env::var_os("PC_TRANSFER_BOOKMARK_QA").expect("QA workspace"));
    assert_eq!(
        fs::read(workspace.join("fixture.marker")).unwrap(),
        b"synthetic bookmark QA"
    );
    let output = workspace.join("package");
    fs::create_dir(&output).unwrap();
    let roots =
        ["Chrome", "Edge"].map(|name| (name.to_owned(), workspace.join(name).join("source")));
    let exports = pc_transfer::bookmarks::export_bookmarks(
        &output,
        &roots,
        &AtomicBool::new(false),
        &mut |_| {},
    );
    fs::write(
        workspace.join("exports.json"),
        serde_json::to_vec_pretty(&exports).unwrap(),
    )
    .unwrap();
}
