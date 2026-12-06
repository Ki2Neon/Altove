mod browser;
mod index;
mod input;
mod search;
mod shell;
mod ui;

use gpui::{
    App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};

fn main() {
    let initial_path = std::env::args_os().nth(1).map(|argument| {
        let path = std::path::PathBuf::from(argument);
        std::path::absolute(&path).unwrap_or(path)
    });
    let home = std::env::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    Application::new().run(move |app: &mut App| {
        input::bind_keys(app);
        ui::bind_keys(app);
        app.on_window_closed(|app| {
            if app.windows().is_empty() {
                app.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1100.), px(700.)), app);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(720.), px(420.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Altove".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        match app.open_window(options, move |window, app| {
            app.new(|cx| ui::Explorer::new(initial_path, home, window, cx))
        }) {
            Ok(_) => app.activate(true),
            Err(error) => {
                eprintln!("Altove を起動できません: {error}");
                app.quit();
            }
        }
    });
}
