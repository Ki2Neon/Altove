mod browser;
mod input;
mod native_menu;
mod prefs;
mod presentation;
mod search;
mod shell;
mod theme;
mod ui;

use gpui::{App, Application};

fn main() {
    if native_menu::try_worker() {
        return;
    }
    let initial_path = std::env::args_os().nth(1).map(|argument| {
        let path = std::path::PathBuf::from(argument);
        std::path::absolute(&path).unwrap_or(path)
    });
    let home = std::env::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    Application::new()
        .with_assets(ui::icons::MaterialAssets)
        .run(move |app: &mut App| {
            input::bind_keys(app);
            ui::bind_keys(app);
            app.on_window_closed(|app| {
                if app.windows().is_empty() {
                    app.quit();
                }
            })
            .detach();

            if let Err(error) = ui::start(initial_path, home, app) {
                eprintln!("Altove を起動できません: {error}");
                app.quit();
            }
        });
}
