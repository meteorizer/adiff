#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod ui;

use std::{path::PathBuf, time::Instant};

use gpui::{
    App, AppContext, Bounds, QuitMode, TaskExt, TitlebarOptions, WindowBounds, WindowOptions, px,
    size,
};

const USAGE: &str = "Usage: adiff [LEFT [RIGHT]]

Compares two text files side by side and lets you edit both.

      --wrap               wrap long lines
  -d, --diffs-only         hide lines that are equal
  -e, --ignore-eol         ignore CRLF and LF line endings
  -w, --ignore-whitespace  ignore spaces, tabs and line endings
      --timing             print start-up and frame times to stderr
  -V, --version            print the version";

fn main() {
    let started = Instant::now();
    let mut options = ui::Options::default();
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("--timing") => options.timing = Some(started),
            Some("--wrap") => options.wrap = true,
            Some("--diffs-only" | "-d") => options.diffs_only = true,
            Some("--ignore-eol" | "-e") => options.ignore.eol = true,
            Some("--ignore-whitespace" | "-w") => options.ignore.spaces = true,
            Some("--version" | "-V") => return println!("adiff {}", env!("CARGO_PKG_VERSION")),
            Some("--help" | "-h") => return println!("{USAGE}"),
            // Absolute, so that titles are clear and the working directory is free.
            _ => options
                .paths
                .push(std::path::absolute(&arg).unwrap_or(PathBuf::from(arg))),
        }
    }

    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            if let Some(start) = options.timing {
                eprintln!(
                    "{:<12} {:>8.1} ms",
                    "gpui ready",
                    start.elapsed().as_secs_f64() * 1e3
                );
            }
            ui::bind_keys(cx);
            #[cfg(target_os = "macos")]
            cx.set_menus([
                gpui::Menu::new("adiff").items([gpui::MenuItem::action("Quit adiff", ui::Quit)]),
                gpui::Menu::new("File").items([
                    gpui::MenuItem::action("Open…", ui::Open),
                    gpui::MenuItem::action("Save", ui::Save),
                    gpui::MenuItem::action("Save Both", ui::SaveBoth),
                ]),
            ]);
            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            let window_options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("adiff".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(560.), px(240.))),
                app_id: Some("adiff".into()),
                ..Default::default()
            };
            cx.open_window(window_options, move |window, cx| {
                cx.new(|cx| ui::DiffView::new(options, window, cx))
            })
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
