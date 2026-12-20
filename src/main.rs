#![forbid(unsafe_code)]

mod app;
mod db;
mod profiles;
mod results;
mod sql;
mod ui;

use gpui::{App, AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::Root;

fn main() {
    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(|cx: &mut App| {
            gpui_component::init(cx);
            ui::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            cx.spawn(async move |cx| {
                let loaded = smol::unblock(profiles::Store::load).await;
                let window = cx.update(|cx| {
                    let bounds = Bounds::centered(None, size(px(940.), px(620.)), cx);
                    cx.open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(bounds)),
                            window_min_size: Some(size(px(720.), px(480.))),
                            ..Default::default()
                        },
                        |window, cx| {
                            let view = cx.new(|cx| ui::Workspace::new(loaded, window, cx));
                            cx.new(|cx| Root::new(view, window, cx))
                        },
                    )
                });
                let opened = window.await;
                cx.update(|cx| {
                    if let Err(error) = opened {
                        eprintln!("Could not open the PostgreSQL client window: {error}");
                        cx.quit();
                    } else {
                        cx.activate(true);
                    }
                });
            })
            .detach();
        });
}
