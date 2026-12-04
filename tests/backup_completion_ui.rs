// Exercise the native controls and the same worker-result handler used by Backup.exe.
// Keeping the synthetic result in this test avoids reading the operator's files.
#[allow(dead_code)]
mod ui {
    include!("../src/ui.rs");

    mod completion_tests {
        use super::*;
        use pc_transfer::{BackupCompletion, BackupStatus};

        struct TestWindow(HWND);

        impl TestWindow {
            fn new() -> Self {
                let window = unsafe {
                    CreateWindowExW(
                        0,
                        wide("STATIC").as_ptr(),
                        wide("Backup completion test").as_ptr(),
                        WS_POPUP,
                        0,
                        0,
                        700,
                        500,
                        null_mut(),
                        null_mut(),
                        GetModuleHandleW(null()),
                        null(),
                    )
                };
                assert!(!window.is_null());
                for (id, class) in [
                    (PACKAGE, "EDIT"),
                    (BROWSE, "BUTTON"),
                    (START, "BUTTON"),
                    (FINISH, "BUTTON"),
                    (CANCEL, "BUTTON"),
                    (OUTPUT, "EDIT"),
                    (HEADING, "STATIC"),
                    (SCOPE, "STATIC"),
                    (STATUS, "STATIC"),
                    (OPEN_FOLDER, "BUTTON"),
                    (AUTO_CLOSE, "BUTTON"),
                    (PROGRESS, "STATIC"),
                ] {
                    control(window, id, class, "", 0).unwrap();
                }
                Self(window)
            }

            fn app(&self) -> App {
                App {
                    window: self.0,
                    restore: false,
                    previewed: None,
                    available: Vec::new(),
                    job: None,
                    backup_end: None,
                }
            }

            fn visible(&self, id: i32) -> bool {
                // The parent stays hidden for unattended test runs. Inspect the child's
                // own visibility flag, independent of the test desktop's foreground window.
                unsafe {
                    GetWindowLongW(GetDlgItem(self.0, id), GWL_STYLE) as u32 & WS_VISIBLE != 0
                }
            }

            fn enabled(&self, id: i32) -> bool {
                unsafe { IsWindowEnabled(GetDlgItem(self.0, id)) != 0 }
            }

            fn text(&self, id: i32) -> String {
                edit_path(self.0, id)
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            }
        }

        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe {
                    if IsWindow(self.0) != 0 {
                        DestroyWindow(self.0);
                    }
                }
            }
        }

        fn inject_finished(
            app: &mut App,
            result: Result<Finished, String>,
            cancel_requested: bool,
        ) {
            let (tx, rx) = mpsc::channel();
            tx.send(result).unwrap();
            app.job = Some(Job {
                cancel: Arc::new(AtomicBool::new(cancel_requested)),
                activity: Arc::new(Mutex::new(None)),
                result: rx,
                preview: None,
                name_settings: false,
                started: Instant::now(),
                last_activity: Instant::now(),
                displayed_seconds: None,
            });
            app.poll();
            assert!(app.job.is_none());
        }

        fn finished(directory: &Path, status: BackupStatus) -> Result<Finished, String> {
            Ok(Finished::Backup(BackupCompletion {
                directory: directory.to_owned(),
                status,
                complete: status == BackupStatus::Complete,
                message: "合成資料的結果明細".into(),
            }))
        }

        #[test]
        fn success_survives_late_cancel_queued_start_and_refresh_until_close() {
            let temp = tempfile::tempdir().unwrap();
            let target = temp.path().join("unused-target");
            std::fs::write(&target, []).unwrap();
            let window = TestWindow::new();
            let mut app = window.app();
            app.text(PACKAGE, &target);
            app.refresh();
            assert!(window.enabled(START));
            inject_finished(
                &mut app,
                finished(temp.path(), BackupStatus::Complete),
                true,
            );
            assert_eq!(window.text(HEADING), "備份完成");
            assert!(window.text(OUTPUT).contains("合成資料的結果明細"));
            assert!(window.visible(FINISH) && window.enabled(FINISH));
            assert!(!window.visible(START));
            app.action(START as usize);
            app.refresh();
            app.poll();
            assert!(app.job.is_none());
            assert_eq!(window.text(HEADING), "備份完成");
            assert!(!window.visible(START));
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
            app.action(FINISH as usize);
            assert_eq!(unsafe { IsWindow(window.0) }, 0);
        }

        #[test]
        fn partial_cancelled_and_failed_runs_offer_close_and_explicit_retry() {
            let temp = tempfile::tempdir().unwrap();
            for (outcome, heading) in [
                (
                    finished(temp.path(), BackupStatus::Partial),
                    "部分項目未完成",
                ),
                (finished(temp.path(), BackupStatus::Cancelled), "已取消"),
                (Err("測試目的地無法寫入".into()), "失敗"),
            ] {
                let window = TestWindow::new();
                let mut app = window.app();
                app.text(PACKAGE, temp.path());
                inject_finished(&mut app, outcome, false);
                assert!(
                    window.text(HEADING).contains(heading),
                    "{}",
                    window.text(HEADING)
                );
                assert!(window.visible(FINISH) && window.enabled(FINISH));
                assert!(window.visible(START) && window.enabled(START));
                assert_ne!(window.text(START), "開始備份");
                app.poll();
                assert!(app.job.is_none());
            }
        }
    }
}
