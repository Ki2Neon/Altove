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
    let argument = std::env::args_os().nth(1);
    if argument
        .as_ref()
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
    let initial_path = argument.map(|argument| {
        let path = std::path::PathBuf::from(argument);
        std::path::absolute(&path).unwrap_or(path)
    });
    let requests = match startup::connect(initial_path.as_deref()) {
        Ok(Some(receiver)) => receiver,
        Ok(None) => return,
        Err(error) => {
            eprintln!("Altove の起動要求を処理できません: {error}");
            std::process::exit(1);
        }
    };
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

            match ui::start(initial_path, home, app) {
                Ok(()) => ui::receive_startups(app, requests),
                Err(error) => {
                    eprintln!("Altove を起動できません: {error}");
                    app.quit();
                }
            }
        });
}
