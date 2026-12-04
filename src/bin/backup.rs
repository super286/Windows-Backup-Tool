#![windows_subsystem = "windows"]
#[path = "../startup.rs"]
mod startup;
#[path = "../ui.rs"]
mod ui;

fn main() -> std::process::ExitCode {
    startup::run()
}
