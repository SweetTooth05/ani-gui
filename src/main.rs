#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod allanime;
mod anicli;
mod anilist;
mod anizip;
mod app;
mod catalog;
mod db;
mod diagnostics;
mod downloads;
mod history;
mod images;
mod keep_awake;
mod lists;
mod manga;
mod mangadex;
mod model;
mod net;
mod opener;
mod paths;
mod playback;
mod player;
mod progress;
mod recommend;
mod reviews;
mod skip_times;
mod ui;
mod updater;

#[cfg(target_os = "linux")]
use gpui::WindowDecorations;
use gpui::{
    App, Application, Bounds, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowOptions, prelude::*, px, size,
};

use std::env;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use ui::components::text_input;

const APP_ID: &str = "io.github.sweettooth05.AniGui";

/// ani-cli's menu program (see `anicli::ensure_shims`): answers one menu on
/// stdout and exits without starting the UI.
fn run_ani_cli_menu(args: &[String]) {
    let mut input = Vec::new();
    if let Err(err) = io::stdin().read_to_end(&mut input) {
        eprintln!("ani-gui: reading menu input: {err}");
    }
    let want_titles: Vec<String> = env::var("ANI_GUI_WANT_TITLES")
        .unwrap_or_default()
        .lines()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let out_file = env::var_os("ANI_GUI_MENU_OUT")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let picked = anicli::menu_main(
        args,
        &String::from_utf8_lossy(&input),
        &want_titles,
        out_file.as_deref(),
    );
    let mut stdout = io::stdout();
    if let Err(err) = stdout
        .write_all(picked.as_bytes())
        .and_then(|()| stdout.flush())
    {
        eprintln!("ani-gui: writing menu choice: {err}");
    }
}

fn main() {
    let args: Vec<String> = env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.get(1).map(String::as_str) == Some(anicli::MENU_FLAG) {
        run_ani_cli_menu(&args[2..]);
        return;
    }

    app::trace_init();
    let prefs = db::read_display_prefs(&paths::db_path());
    app::apply_display_prefs(&prefs);
    app::trace_event("display_prefs_loaded");
    let app = Application::new().with_assets(ui::theme::Assets);
    app.run(|cx: &mut App| {
        app::trace_event("app_run");
        ui::theme::register_fonts(cx);
        app::trace_event("fonts_registered");
        text_input::bind_keys(cx);
        app::bind_keys(cx);
        let bounds = Bounds::centered(None, size(px(1360.), px(860.)), cx);
        #[cfg(target_os = "linux")]
        let (window_decorations, window_background) = (
            Some(WindowDecorations::Client),
            WindowBackgroundAppearance::Transparent,
        );
        #[cfg(not(target_os = "linux"))]
        let (window_decorations, window_background) = (None, WindowBackgroundAppearance::Opaque);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("ani-gui".into()),
                ..Default::default()
            }),
            window_decorations,
            window_background,
            app_id: Some(APP_ID.into()),
            window_min_size: Some(size(px(960.), px(600.))),
            ..Default::default()
        };
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let opened = cx.open_window(options, |window, cx| {
            #[cfg(target_os = "linux")]
            window
                .observe_window_appearance(|window, _| window.refresh())
                .detach();
            cx.new(|cx| app::Root::new(window, cx))
        });
        app::trace_event("window_opened");
        if let Err(err) = opened {
            eprintln!("ani-gui: could not open window: {err:#}");
            cx.quit();
        }
    });
}
