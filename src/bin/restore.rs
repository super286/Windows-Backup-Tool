#![windows_subsystem = "windows"]
#[path = "../restore_printer_job.rs"]
mod restore_printer_job;
#[path = "../ui.rs"]
mod ui;

fn main() -> std::process::ExitCode {
    if let Some(code) = restore_printer_job::worker_entry() {
        return code;
    }
    ui::run_restore_with_printer_job(restore_printer_job::run_selected);
    std::process::ExitCode::SUCCESS
}
