// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assets;
mod bench;
mod dnd;
mod file_ops;
mod folder_sizes;
mod fs;
mod hooks;
mod i18n;
mod icons;
mod recycle;
mod settings;
mod shell;
mod shell_images;
mod shell_menu;
mod taut_flow;
mod taut_host;
mod taut_ui;
mod theme;
mod update;
mod view_mode;

fn main() {
    shell::init_com();
    let start = std::env::args_os()
        .nth(1)
        .map(std::path::PathBuf::from)
        .or_else(|| shell::known_folders().into_iter().next().map(|(_, p)| p))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    taut_ui::run(start);
}
