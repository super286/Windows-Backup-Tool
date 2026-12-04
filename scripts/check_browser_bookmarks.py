"""Round-trip the Rust bookmark export through real Windows Chrome and Edge.

Run from the repository in an interactive Windows session with both browsers
installed, Rust, and Python packages playwright and pywin32. All operations use
throwaway local profiles, synthetic .invalid URLs and a temporary backup folder.
"""
import json
import os
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

import win32con
import win32gui
import win32process
from playwright.sync_api import sync_playwright


BROWSERS = {
    "Chrome": (Path(os.environ["ProgramFiles"]) / "Google/Chrome/Application/chrome.exe",
               "chrome://bookmarks/"),
    "Edge": (Path(os.environ["ProgramFiles(x86)"]) / "Microsoft/Edge/Application/msedge.exe",
             "edge://favorites/"),
}
PROFILES = ("Default", "Profile 1")
TREE = """async () => {
    const simplify = n => n.url === undefined
      ? {title: n.title, children: n.children.map(simplify)}
      : {title: n.title, url: n.url};
    const [root] = await chrome.bookmarks.getTree();
    return root.children.map(simplify);
}"""
SEED = """async label => {
    const [root] = await chrome.bookmarks.getTree();
    const bar = root.children.find(c => c.folderType === 'bookmarks-bar');
    const other = root.children.find(c => c.folderType === 'other');
    const add = (parentId,title,url) => chrome.bookmarks.create({parentId,title,...(url?{url}:{})});
    const group = await add(bar.id, label + ' 公務 <資料> & "內部"');
    await add(group.id, '第一筆', 'https://example.invalid/first?a=1&b=2');
    const sub = await add(group.id, '第二層');
    await add(sub.id, '相同網址甲', 'https://example.invalid/shared');
    const deep = await add(sub.id, '第三層');
    await add(deep.id, '重複網址乙', 'https://example.invalid/shared');
    await add(group.id, '最後一筆', 'https://example.invalid/last');
    await add(group.id, '空資料夾');
    const extra = await add(other.id, label + ' 其他書籤');
    await add(extra.id, '連結', 'https://example.invalid/other');
}"""


def wait(check, label, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.1)
    raise RuntimeError(label)


@contextmanager
def manager(playwright, browser, user_data, profile="Default"):
    executable, page_url = BROWSERS[browser]
    ctx = playwright.chromium.launch_persistent_context(
        user_data, executable_path=executable, headless=False,
        args=["--no-first-run", "--disable-sync", "--disable-background-networking",
              "--disable-features=msEdgeFirstRunExperience", "--window-size=850,650",
              f"--profile-directory={profile}"],
    )
    try:
        session = ctx.browser.new_browser_cdp_session()
        processes = session.send("SystemInfo.getProcessInfo")["processInfo"]
        pid = next(p["id"] for p in processes if p["type"] == "browser")
        page = ctx.pages[0]
        page.goto(page_url)
        page.wait_for_function("typeof chrome.bookmarkManagerPrivate?.import === 'function'")
        yield page, pid
    finally:
        ctx.close()


def accept_file_dialog(pid, path):
    # Windows may host the picker in an out-of-process broker. Match its owner
    # to this test browser rather than typing into whichever dialog is active.
    def find():
        matches = []

        def match(hwnd, _):
            if not win32gui.IsWindowVisible(hwnd) or win32gui.GetClassName(hwnd) != "#32770":
                return
            owner = win32gui.GetWindow(hwnd, win32con.GW_OWNER)
            if any(w and win32process.GetWindowThreadProcessId(w)[1] == pid for w in (hwnd, owner)):
                matches.append(hwnd)
        win32gui.EnumWindows(match, None)
        return matches[0] if len(matches) == 1 else None

    dialog = wait(find, "Browser-owned file picker did not open")
    edits = []

    def collect(hwnd, _):
        if win32gui.GetClassName(hwnd) == "Edit" and win32gui.GetDlgCtrlID(hwnd) in (1001, 1148):
            edits.append(hwnd)

    win32gui.EnumChildWindows(dialog, collect, None)
    assert len(edits) == 1, "Ambiguous file-name field in test browser"
    win32gui.SendMessage(edits[0], win32con.WM_SETTEXT, 0, str(path))
    win32gui.PostMessage(dialog, win32con.WM_COMMAND, 1, win32gui.GetDlgItem(dialog, 1))
    wait(lambda: not win32gui.IsWindow(dialog), "File picker did not close")


def file_operation(page, pid, command, path):
    page.evaluate("method => { chrome.bookmarkManagerPrivate[method](); }", command)
    accept_file_dialog(pid, path)


def bookmarks(nodes):
    for node in nodes:
        yield node
        yield from bookmarks(node.get("children", []))


def nonempty_tree(node):
    # Some native HTML importers omit empty folders. Verify that all populated
    # source folders and their ordered entries survive the native round trip.
    if "url" in node:
        return node
    children = [kept for child in node.get("children", []) if (kept := nonempty_tree(child))]
    return {"title": node["title"], "children": children} if children else None


def read_import(playwright, br, destination, html):
    with manager(playwright, br, destination) as (page, pid):
        file_operation(page, pid, "import", html)
        def populated_tree():
            tree = page.evaluate(TREE)
            return tree if sum("url" in n for n in bookmarks(tree)) >= 5 else None
        return wait(populated_tree, f"{br}: browser did not finish importing {html.name}")


def compile_bridge():
    cargo = subprocess.run(["cargo", "test", "--locked", "--test", "browser_roundtrip",
                            "--no-run", "--message-format=json"], text=True,
                           check=True, stdout=subprocess.PIPE)
    for line in cargo.stdout.splitlines():
        event = json.loads(line)
        if event.get("target", {}).get("name") == "browser_roundtrip" and event.get("executable"):
            return event["executable"]
    raise RuntimeError("Cannot locate Rust export test executable")


def run(playwright, workspace, bridge):
    baseline_trees = {}
    (workspace / "fixture.marker").write_bytes(b"synthetic bookmark QA")
    for browser in BROWSERS:
        for i, profile in enumerate(PROFILES):
            base = workspace / browser
            label = f"{browser} {profile}"
            html = workspace / f"{browser}-{i}.html"
            with manager(playwright, browser, base / "source", profile) as (page, pid):
                page.evaluate(SEED, label)
                original = page.evaluate(TREE)
                file_operation(page, pid, "export", html)
                wait(lambda: html.exists() and html.stat().st_size, "Native HTML not written")
            native_tree = read_import(playwright, browser, base / f"native-import-{i}", html)
            original_links = [(n["title"], n["url"]) for n in bookmarks(original) if "url" in n]
            native_links = [(n["title"], n["url"]) for n in bookmarks(native_tree) if "url" in n]
            assert sorted(native_links) == sorted(original_links) and len(original_links) == 5, (browser, profile, native_links, original_links)
            for group in [n for n in bookmarks(original) if n["title"].startswith(label + " ")]:
                matched, = [n for n in bookmarks(native_tree) if n["title"] == group["title"]]
                assert nonempty_tree(group) == nonempty_tree(matched), group["title"]
            baseline_trees[browser, profile] = native_tree
    subprocess.run([bridge, "--ignored", "--exact", "export_browser_fixture", "--nocapture"],
                   check=True, env={**os.environ, "PC_TRANSFER_BOOKMARK_QA": str(workspace)})
    exports = json.loads((workspace / "exports.json").read_text(encoding="utf8"))
    for (browser, profile), baseline in baseline_trees.items():
        row, = [r for r in exports if r["browser"] == browser and r["profile_dir"] == profile]
        assert row["status"] == "complete" and row["count"] == 5, row
        html = workspace / "package" / row["path"]
        assert '空資料夾' in html.read_text(encoding='utf-8-sig'), "Empty folder not exported"
        actual = read_import(playwright, browser, workspace / browser / f"tool-import-{profile}", html)
        if baseline != actual:
            raise AssertionError(f"{browser}/{profile}:\nNative: {baseline!r}\nTool: {actual!r}")
        print(f"PASS {browser}/{profile}: 5 bookmarks; native and tool imported trees match.")


if __name__ == "__main__":
    bridge = compile_bridge()
    with tempfile.TemporaryDirectory(prefix="pc-bookmark-qa-") as folder, sync_playwright() as p:
        run(p, Path(folder), bridge)
