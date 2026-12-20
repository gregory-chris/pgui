use crate::{profiles, results::Snapshot};
use gpui::{App, Bounds, Window, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};
use std::{ops::Range, sync::Arc};

const VERSION: u32 = 1;

#[derive(Deserialize, Serialize)]
pub(crate) struct WorkspaceState {
    pub sql: String,
    pub selections: Vec<(Range<usize>, bool)>,
    pub editor_font: f32,
    pub editor_wrap: bool,
    pub editor_share: Option<f32>,
    pub window: WindowState,
    pub profile_id: Option<String>,
    pub results: ResultsState,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct WindowState {
    pub frame: [f32; 4],
    pub mode: WindowMode,
    #[serde(default)]
    pub native: Option<Vec<u8>>,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum WindowMode {
    Windowed,
    Maximized,
    Fullscreen,
}

impl WindowState {
    pub fn capture(window: &Window) -> Self {
        let window_bounds = window.window_bounds();
        let bounds = window_bounds.get_bounds();
        // macOS opens a content rectangle but reports the outer window frame.
        let size = if matches!(window_bounds, WindowBounds::Windowed(_)) {
            window.viewport_size()
        } else {
            bounds.size
        };
        Self {
            frame: [
                bounds.origin.x.as_f32(),
                bounds.origin.y.as_f32(),
                size.width.as_f32(),
                size.height.as_f32(),
            ],
            mode: match window_bounds {
                WindowBounds::Windowed(_) => WindowMode::Windowed,
                WindowBounds::Maximized(_) => WindowMode::Maximized,
                WindowBounds::Fullscreen(_) => WindowMode::Fullscreen,
            },
            native: window.native_window_state(),
        }
    }

    pub fn restore(&self, cx: &App) -> WindowBounds {
        let [x, y, width, height] = self.frame;
        let mut frame = Bounds::new(
            point(px(x), px(y)),
            size(px(width.max(720.)), px(height.max(480.))),
        );
        let display = cx
            .displays()
            .into_iter()
            .find(|display| display.bounds().contains(&frame.origin));
        if let Some(display) = display.or_else(|| cx.primary_display()) {
            let visible = display.visible_bounds();
            frame.size.width = frame.size.width.min(visible.size.width.max(px(720.)));
            frame.size.height = frame.size.height.min(visible.size.height.max(px(480.)));
            frame.origin.x = frame.origin.x.clamp(
                visible.origin.x,
                (visible.right() - frame.size.width).max(visible.origin.x),
            );
            frame.origin.y = frame.origin.y.clamp(
                visible.origin.y,
                (visible.bottom() - frame.size.height).max(visible.origin.y),
            );
        }
        match self.mode {
            WindowMode::Windowed => WindowBounds::Windowed(frame),
            WindowMode::Maximized => WindowBounds::Maximized(frame),
            WindowMode::Fullscreen => WindowBounds::Fullscreen(frame),
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ResultsState {
    pub summary: String,
    pub error: Option<String>,
    pub snapshot: Option<Arc<Snapshot>>,
    pub json: bool,
    pub font: f32,
    pub wrap: bool,
    pub inspector_share: Option<f32>,
    pub inspected_cell: Option<(usize, usize)>,
    pub selection: Option<[(usize, usize); 2]>,
    pub column_widths: Vec<Option<f32>>,
}

#[derive(Deserialize, Serialize)]
struct Stored<T> {
    version: u32,
    state: T,
}

impl WorkspaceState {
    pub fn load() -> Result<Option<Self>, String> {
        let path = profiles::workspace_path()?;
        let Some(Stored { version, state }) = profiles::load_workspace::<Stored<Self>>(&path)?
        else {
            return Ok(None);
        };
        if version != VERSION {
            return Err(format!(
                "Unsupported workspace version in {}.",
                path.display()
            ));
        }
        if let Some(snapshot) = &state.results.snapshot {
            snapshot.check_shape()?;
        }
        Ok(Some(state))
    }

    pub fn save(&self) -> Result<(), String> {
        profiles::save_workspace(
            &profiles::workspace_path()?,
            &Stored {
                version: VERSION,
                state: self,
            },
        )
    }
}
