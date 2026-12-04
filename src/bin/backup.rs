#![windows_subsystem = "windows"]
#[path = "../ui.rs"]
mod ui;

fn main() {
    ui::run(false);
}
