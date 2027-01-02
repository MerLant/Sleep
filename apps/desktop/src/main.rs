#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::Result;
use gpui::{AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, point, px, size};
use gpui_component::Root;
use sleep_client::Client;
use sleep_desktop::{app, assets, plugins, storage};
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,sleep=info,sleep_client=info,sleep_desktop=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let settings = storage::load();
    if let Some(dir) = dirs::config_dir() {
        sleep_i18n::load_dir(&dir.join("sleep").join("locales"));
    }
    sleep_i18n::set_locale(&settings.locale);
    let notices = plugins::start(&settings);
    let (client, updates) = Client::start(settings, storage::Disk)?;

    let application = gpui_platform::application().with_assets(assets::Assets);
    // Files opened with Sleep in the system's file manager.
    let (opened, files) = tokio::sync::mpsc::unbounded_channel();
    application.on_open_urls(move |urls| {
        let files = urls.iter().filter_map(|u| url::Url::parse(u).ok()?.to_file_path().ok()).collect();
        let _ = opened.send(files);
    });
    application.run(move |cx| {
        // GPUI would go on without a window that anyone can see.
        if cx.compositor_name() == "headless" {
            eprintln!("{}", sleep_i18n::t("app.wayland_required"));
            std::process::exit(1);
        }
        gpui_component::init(cx);
        sleep_ui::apply_theme(cx);
        // One window: closing it quits, on macOS too.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1180.0), px(760.0)), cx))),
            window_min_size: Some(size(px(880.0), px(560.0))),
            titlebar: Some(TitlebarOptions {
                title: Some("Sleep".into()),
                // Only macOS then goes on drawing the window's buttons.
                appears_transparent: cfg!(target_os = "macos"),
                traffic_light_position: Some(point(px(18.0), px(19.0))),
            }),
            ..Default::default()
        };
        let opened = cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| app::AppView::new(client, notices, updates, files, window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        });
        cx.spawn(async move |cx| {
            if let Err(e) = opened.await {
                tracing::error!("cannot open a window: {e:#}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}
