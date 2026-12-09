#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app_icon_art;
mod app_icon_shell;
mod browser;
mod explorer_integration;
mod input;
#[cfg(feature = "ui-test-visuals")]
mod loading_test;
mod native_menu;
mod prefs;
mod presentation;
mod search;
mod shell;
mod shortcuts;
mod startup;
mod theme;
mod ui;

use gpui::{App, Application};

fn main() {
    let mut arguments = std::env::args_os().skip(1).peekable();
    if arguments
        .peek()
        .is_some_and(|argument| argument == "--audit-mft-names")
    {
        #[cfg(all(windows, feature = "search-perf"))]
        search::run_mft_audit(&mut arguments);
        #[cfg(not(all(windows, feature = "search-perf")))]
        {
            eprintln!("The NTFS name audit requires a Windows search-perf build.");
            std::process::exit(2);
        }
        #[cfg(all(windows, feature = "search-perf"))]
        return;
    }
    if search::run_mft_worker(&mut arguments) {
        return;
    }
    if search::run_resident_watch(&mut arguments) {
        return;
    }
    if search::run_extract_worker(&mut arguments) {
        return;
    }
    if arguments
        .peek()
        .is_some_and(|argument| argument == "--restore-explorer-integration")
    {
        if let Err(error) = explorer_integration::set_enabled(false) {
            eprintln!("エクスプローラーの起動設定を復元できません: {error}");
            std::process::exit(1);
        }
        return;
    }
    if native_menu::try_worker() {
        return;
    }
    let target = match startup::Target::from_args(arguments) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("Altove の起動引数が無効: {error}");
            std::process::exit(1);
        }
    };
    let requests = match startup::connect(&target) {
        Ok(Some(receiver)) => receiver,
        Ok(None) => return,
        Err(error) => {
            eprintln!("Altove の起動要求を処理できません: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = explorer_integration::upgrade_registration() {
        eprintln!("エクスプローラーの起動設定を更新できません: {error}");
    }
    let home = std::env::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    Application::new()
        .with_assets(ui::icons::MaterialAssets)
        .run(move |app: &mut App| {
            app.on_window_closed(|app| {
                if app.windows().is_empty() {
                    app.quit();
                }
            })
            .detach();

            match ui::start(target, home, app) {
                Ok(()) => ui::receive_startups(app, requests),
                Err(error) => {
                    eprintln!("Altove を起動できません: {error}");
                    app.quit();
                }
            }
        });
    search::close_disk_index();
}
