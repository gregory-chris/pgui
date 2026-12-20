use std::{borrow::Cow, path::PathBuf, sync::Arc};

use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Subscription, Window, actions,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, Size,
    button::{Button, ButtonVariants as _},
    input::{Copy, Editor, EditorState, LineDecoration, LineDecorationProvider, SelectAll},
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable::{ResizableState, h_resizable, resizable_panel},
    scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode},
    table::{Column, DataTable, TableDelegate, TableEvent, TableState},
};
use gpui_kit_assets::IconName;

use crate::results::{Format, Snapshot, pretty_cell_json};
use crate::workspace::ResultsState;

actions!(
    results,
    [
        CopyResultCell,
        ExtendSelectionUp,
        ExtendSelectionDown,
        ExtendSelectionLeft,
        ExtendSelectionRight,
        InspectResultCell,
        CloseCellInspector,
    ]
);

const TABLE_CONTEXT: &str = "QueryResultTable";
const INSPECTOR_CONTEXT: &str = "QueryResultCellInspector";
const MIN_FONT: f32 = 10.;
const MAX_FONT: f32 = 24.;
const MIN_GRID_WIDTH: f32 = 280.;
const MIN_INSPECTOR_WIDTH: f32 = 176.;

struct JsonStripes {
    records: Vec<usize>,
    end: usize,
}

impl JsonStripes {
    fn new(json: &str) -> Self {
        let mut stripes = Self {
            records: Vec::new(),
            end: 0,
        };
        for (row, line) in json.lines().enumerate() {
            // The pretty printer starts only top-level records at two spaces.
            if line.starts_with("  {") {
                stripes.records.push(row);
            }
            stripes.end = row;
        }
        stripes
    }
}

impl LineDecorationProvider for JsonStripes {
    fn line_decorations(&self, rows: std::ops::Range<usize>, cx: &App) -> Vec<LineDecoration> {
        let mut record = self.records.partition_point(|&start| start < rows.start);
        let theme = cx.theme();
        let tint = theme.background.blend(theme.foreground.opacity(0.035));
        (rows.start..rows.end.min(self.end))
            .filter_map(|row| {
                if self.records.get(record) == Some(&row) {
                    record += 1;
                }
                (record > 0 && record % 2 == 0)
                    .then(|| LineDecoration::new(row).with_background(tint))
            })
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Table,
    Json,
}

enum JsonView {
    Unloaded,
    Loading,
    Ready(Entity<EditorState>),
    Failed(Entity<EditorState>),
}

struct CellInspector {
    row: usize,
    col: usize,
    column_name: SharedString,
    editor: Entity<EditorState>,
}

pub struct ResultsPane {
    focus: FocusHandle,
    summary: SharedString,
    error: Option<Entity<EditorState>>,
    snapshot: Option<Arc<Snapshot>>,
    table: Option<Entity<TableState<ResultGrid>>>,
    inspector: Option<CellInspector>,
    inspector_split: Entity<ResizableState>,
    inspector_share: Option<f32>,
    _table_subscription: Option<Subscription>,
    view: View,
    json: JsonView,
    generation: u64,
    font: f32,
    wrap: bool,
    saving: bool,
    save_error: Option<SharedString>,
}

impl ResultsPane {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.bind_keys([
            KeyBinding::new("cmd-c", CopyResultCell, Some(TABLE_CONTEXT)),
            KeyBinding::new("cmd-a", SelectAll, Some(TABLE_CONTEXT)),
            KeyBinding::new("shift-up", ExtendSelectionUp, Some(TABLE_CONTEXT)),
            KeyBinding::new("shift-down", ExtendSelectionDown, Some(TABLE_CONTEXT)),
            KeyBinding::new("shift-left", ExtendSelectionLeft, Some(TABLE_CONTEXT)),
            KeyBinding::new("shift-right", ExtendSelectionRight, Some(TABLE_CONTEXT)),
            KeyBinding::new("enter", InspectResultCell, Some(TABLE_CONTEXT)),
            KeyBinding::new("escape", CloseCellInspector, Some(TABLE_CONTEXT)),
            KeyBinding::new("escape", CloseCellInspector, Some(INSPECTOR_CONTEXT)),
        ]);
        Self {
            focus: cx.focus_handle(),
            summary: "No results yet".into(),
            error: None,
            snapshot: None,
            table: None,
            inspector: None,
            inspector_split: cx.new(|_| ResizableState::default()),
            inspector_share: None,
            _table_subscription: None,
            view: View::Table,
            json: JsonView::Unloaded,
            generation: 0,
            font: 13.,
            wrap: false,
            saving: false,
            save_error: None,
        }
    }

    pub fn set(
        &mut self,
        summary: String,
        error: Option<String>,
        snapshot: Option<Arc<Snapshot>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_result(summary, error, snapshot, Vec::new(), window, cx);
    }

    fn replace_result(
        &mut self,
        summary: String,
        error: Option<String>,
        snapshot: Option<Arc<Snapshot>>,
        widths: Vec<Option<f32>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.summary = summary.into();
        if error.is_none()
            && self.error.is_none()
            && let (Some(next), Some(current)) = (&snapshot, &self.snapshot)
            && Arc::ptr_eq(next, current)
        {
            cx.notify();
            return;
        }

        self.generation = self.generation.wrapping_add(1);
        self.error = error.map(|message| Self::text_state(message, None, self.wrap, window, cx));
        self.snapshot = if self.error.is_some() { None } else { snapshot };
        self.json = JsonView::Unloaded;
        self.save_error = None;
        self.inspector = None;
        self._table_subscription = None;
        self.table = self
            .snapshot
            .as_ref()
            .filter(|snapshot| !snapshot.columns.is_empty())
            .map(|snapshot| {
                let mut grid = ResultGrid::new(snapshot.clone(), self.font, self.wrap);
                grid.widths = widths;
                cx.new(|cx| {
                    TableState::new(grid, window, cx)
                        .row_selectable(false)
                        .col_selectable(false)
                        .col_movable(false)
                        .cell_selectable(true)
                        .row_header(false)
                })
            });
        if let Some(table) = &self.table {
            self._table_subscription = Some(cx.subscribe_in(
                table,
                window,
                |this, table, event: &TableEvent, window, cx| match *event {
                    TableEvent::SelectCell(row, col) => {
                        table.update(cx, |table, cx| {
                            let grid = table.delegate_mut();
                            if grid.active != Some((row, col)) {
                                grid.set_single_selection(row, col);
                                cx.notify();
                            }
                        });
                        if this.inspector.is_some() {
                            this.open_inspector(row, col, false, window, cx);
                        }
                    }
                    TableEvent::DoubleClickedCell(row, col) => {
                        this.open_inspector(row, col, true, window, cx);
                    }
                    _ => {}
                },
            ));
        }
        if self.view == View::Json {
            self.load_json(window, cx);
        }
        cx.notify();
    }

    pub fn session_state(&self, cx: &App) -> ResultsState {
        let (selection, column_widths) = self.table.as_ref().map_or_else(
            || (None, Vec::new()),
            |table| {
                let table = table.read(cx);
                let grid = table.delegate();
                (
                    grid.anchor.zip(grid.active).map(|(a, b)| [a, b]),
                    (0..grid.snapshot.columns.len())
                        .map(|col| table.col_width(col).map(Pixels::as_f32))
                        .collect(),
                )
            },
        );
        ResultsState {
            summary: self.summary.to_string(),
            error: self
                .error
                .as_ref()
                .map(|error| error.read(cx).text().to_string()),
            snapshot: self.snapshot.clone(),
            json: self.view == View::Json,
            font: self.font,
            wrap: self.wrap,
            inspector_share: super::panel_share(self.inspector_split.read(cx), 1)
                .or(self.inspector_share),
            inspected_cell: self.inspector.as_ref().map(|cell| (cell.row, cell.col)),
            selection,
            column_widths,
        }
    }

    pub fn restore(
        &mut self,
        state: ResultsState,
        matching_profile: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.view = if state.json { View::Json } else { View::Table };
        self.font = state.font.clamp(MIN_FONT, MAX_FONT);
        self.wrap = state.wrap;
        self.inspector_share = state.inspector_share;
        if !matching_profile {
            return;
        }
        self.replace_result(
            state.summary,
            state.error,
            state.snapshot,
            state.column_widths,
            window,
            cx,
        );
        if let (Some(table), Some([anchor, active])) = (&self.table, state.selection) {
            table.update(cx, |table, cx| {
                let grid = table.delegate_mut();
                let valid = |(row, col)| {
                    row < grid.snapshot.rows.len() && col < grid.snapshot.columns.len()
                };
                if valid(anchor) && valid(active) {
                    grid.anchor = Some(anchor);
                    grid.active = Some(active);
                    cx.notify();
                }
            });
        }
        if let Some((row, col)) = state.inspected_cell {
            self.open_inspector(row, col, false, window, cx);
        }
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = if let Some(error) = &self.error {
            error.focus_handle(cx)
        } else {
            match (&self.view, &self.table, &self.json) {
                (View::Table, Some(table), _) => table.focus_handle(cx),
                (View::Json, _, JsonView::Ready(text) | JsonView::Failed(text)) => {
                    text.focus_handle(cx)
                }
                _ => self.focus.clone(),
            }
        };
        window.focus(&target, cx);
    }

    pub fn focused(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    pub fn is_saving(&self) -> bool {
        self.saving
    }

    pub fn reset_panel_sizes(&mut self, cx: &mut Context<Self>) {
        self.inspector_share = None;
        self.inspector_split.update(cx, |split, _| split.clear());
        cx.notify();
    }

    fn text_state(
        text: impl Into<SharedString>,
        language: Option<&'static str>,
        wrap: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorState> {
        cx.new(|cx| {
            let state = EditorState::new(window, cx)
                .line_number(false)
                .folding(false)
                .soft_wrap(wrap)
                .default_value(text);
            match language {
                Some(language) => state.language(language),
                None => state,
            }
        })
    }

    fn load_json(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.is_none() || !matches!(self.json, JsonView::Unloaded) {
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        self.json = JsonView::Loading;
        let generation = self.generation;
        cx.spawn_in(window, async move |pane, cx| {
            let result = smol::unblock(move || {
                let json = snapshot.json()?;
                let stripes = JsonStripes::new(&json);
                Ok::<_, String>((json, stripes))
            })
            .await;
            let _ = pane.update_in(cx, |pane, window, cx| {
                if pane.generation != generation {
                    return;
                }
                let move_focus = pane.focus.is_focused(window) && pane.view == View::Json;
                pane.json = match result {
                    Ok((json, stripes)) => {
                        let text = Self::text_state(json, None, pane.wrap, window, cx);
                        text.update(cx, |editor, cx| {
                            editor
                                .create_line_decorations_collection(std::rc::Rc::new(stripes), cx);
                        });
                        JsonView::Ready(text)
                    }
                    Err(error) => JsonView::Failed(Self::text_state(
                        format!("Could not display JSON: {error}"),
                        None,
                        pane.wrap,
                        window,
                        cx,
                    )),
                };
                if move_focus {
                    pane.focus(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_view(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        self.view = view;
        if view == View::Json {
            self.load_json(window, cx);
        }
        cx.notify();
    }

    fn change_font(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.font = (self.font + delta).clamp(MIN_FONT, MAX_FONT);
        self.update_grid_style(cx);
    }

    fn toggle_wrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.wrap = !self.wrap;
        let json = match &self.json {
            JsonView::Ready(text) | JsonView::Failed(text) => Some(text),
            _ => None,
        };
        let inspector = self.inspector.as_ref().map(|item| &item.editor);
        for text in [self.error.as_ref(), json, inspector].into_iter().flatten() {
            text.update(cx, |text, cx| text.set_soft_wrap(self.wrap, window, cx));
        }
        self.update_grid_style(cx);
    }

    fn update_grid_style(&self, cx: &mut Context<Self>) {
        if let Some(table) = &self.table {
            table.update(cx, |table, cx| {
                table.delegate_mut().font = self.font;
                table.delegate_mut().wrap = self.wrap;
                cx.notify();
            });
        }
        cx.notify();
    }

    fn copy_cell(&mut self, _: &CopyResultCell, window: &mut Window, cx: &mut Context<Self>) {
        self.copy_table_selection(window, cx);
    }

    fn copy_action(&mut self, _: &Copy, window: &mut Window, cx: &mut Context<Self>) {
        self.copy_table_selection(window, cx);
    }

    fn copy_table_selection(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = &self.table else { return };
        if !table.focus_handle(cx).is_focused(window) {
            return;
        }
        let table = table.read(cx);
        if let Some(text) = table.delegate().copy_text(table.selected_cell()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn select_all_cells(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = &self.table else { return };
        if !table.focus_handle(cx).is_focused(window) {
            return;
        }
        table.update(cx, |table, cx| {
            table.delegate_mut().select_all();
            cx.notify();
        });
    }

    fn extend_selection(
        &mut self,
        row_delta: isize,
        col_delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(table) = &self.table else { return };
        if !table.focus_handle(cx).is_focused(window) {
            return;
        }
        table.update(cx, |table, cx| {
            let fallback = table.selected_cell();
            if let Some((row, col)) = table
                .delegate_mut()
                .extend_selection(row_delta, col_delta, fallback)
            {
                table.set_selected_cell(row, col, cx);
                cx.notify();
            }
        });
    }

    fn finish_drag(&mut self, cx: &mut Context<Self>) {
        if let Some(table) = &self.table {
            table.update(cx, |table, _| {
                table.delegate_mut().dragging = false;
            });
        }
    }

    fn open_inspector(
        &mut self,
        row: usize,
        col: usize,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(inspector) = &self.inspector
            && (inspector.row, inspector.col) == (row, col)
        {
            if focus {
                window.focus(&inspector.editor.focus_handle(cx), cx);
            }
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let Some(column) = snapshot.columns.get(col) else {
            return;
        };
        let Some(cell) = snapshot.rows.get(row).and_then(|r| r.get(col)) else {
            return;
        };
        let format_json = cell.is_some() && matches!(column.oid, 114 | 3802);
        let language = inspector_language(column.oid, cell.as_deref());
        let column_name: SharedString = column.name.clone().into();
        let value = if format_json {
            ""
        } else {
            cell.as_deref().unwrap_or("NULL")
        };
        let value: SharedString = value.to_owned().into();
        let editor = Self::text_state(value, language, self.wrap, window, cx);
        editor.update(cx, |editor, _| {
            editor.set_scrollbar_renderer(Some(std::rc::Rc::new(|context, _, _| {
                Scrollbar::new(&context)
                    .axis(context.axis())
                    .placement(context.placement())
                    .mode(if context.axis() == ScrollbarAxis::Both {
                        ScrollbarMode::Always
                    } else {
                        ScrollbarMode::default()
                    })
                    .into_any_element()
            })));
        });
        if focus {
            window.focus(&editor.focus_handle(cx), cx);
        }
        if format_json {
            let snapshot = snapshot.clone();
            let editor = editor.clone();
            cx.spawn_in(window, async move |pane, cx| {
                let text = smol::unblock(move || {
                    snapshot.rows[row][col]
                        .as_deref()
                        .map(|raw| pretty_cell_json(raw).unwrap_or_else(|| raw.to_owned()))
                })
                .await;
                let _ = pane.update_in(cx, |pane, window, cx| {
                    if let Some(inspector) = &pane.inspector
                        && inspector.editor == editor
                        && let Some(text) = text
                    {
                        editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
                    }
                });
            })
            .detach();
        }
        self.inspector = Some(CellInspector {
            row,
            col,
            column_name,
            editor,
        });
        cx.notify();
    }

    fn inspect_selected_cell(
        &mut self,
        _: &InspectResultCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(table) = &self.table else { return };
        if !table.focus_handle(cx).is_focused(window) {
            return;
        }
        let target = {
            let table = table.read(cx);
            table.delegate().active.or_else(|| table.selected_cell())
        };
        if let Some((row, col)) = target {
            self.open_inspector(row, col, true, window, cx);
        }
    }

    fn close_inspector_or_collapse(
        &mut self,
        _: &CloseCellInspector,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.inspector.take().is_some() {
            if let Some(table) = &self.table {
                window.focus(&table.focus_handle(cx), cx);
            }
            cx.notify();
            return;
        }
        if let Some(table) = &self.table {
            table.update(cx, |table, cx| {
                let grid = table.delegate_mut();
                if let Some((row, col)) = grid.active {
                    grid.set_single_selection(row, col);
                    cx.notify();
                }
            });
        }
    }

    fn save(
        &mut self,
        snapshot: Arc<Snapshot>,
        format: Format,
        filename: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.saving {
            return;
        }
        self.saving = true;
        self.save_error = None;
        cx.notify();
        let directory = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let path = cx.prompt_for_new_path(&directory, Some(filename));
        cx.spawn_in(window, async move |pane, cx| {
            let result = match path.await {
                Ok(Ok(Some(path))) => smol::unblock(move || snapshot.export(&path, format)).await,
                Ok(Ok(None)) => Ok(()),
                Ok(Err(error)) => Err(format!("Could not open the save dialog: {error}")),
                Err(_) => Err("The save dialog closed without a response.".into()),
            };
            let _ = pane.update_in(cx, |pane, _, cx| {
                pane.saving = false;
                pane.save_error = result.err().map(Into::into);
                cx.notify();
            });
        })
        .detach();
    }

    fn editor(&self, text: &Entity<EditorState>, label: &'static str) -> Editor {
        Editor::new(text)
            .h_full()
            .w_full()
            .bordered(false)
            .appearance(false)
            .aria_label(label)
            .readonly(true)
            .text_size(px(self.font))
    }
}

impl Render for ResultsPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = cx.weak_entity();
        let toolbar = div()
            .flex()
            .items_center()
            .justify_end()
            .flex_wrap()
            .gap_1()
            .when(self.table.is_some(), |toolbar| {
                toolbar
                    .child(
                        Button::new("table-view")
                            .small()
                            .ghost()
                            .label("Table")
                            .selected(self.view == View::Table)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.select_view(View::Table, window, cx);
                            })),
                    )
                    .child(
                        Button::new("json-view")
                            .small()
                            .ghost()
                            .label("JSON")
                            .selected(self.view == View::Json)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.select_view(View::Json, window, cx);
                            })),
                    )
            })
            .when_some(
                self.snapshot
                    .as_ref()
                    .filter(|snapshot| !snapshot.columns.is_empty())
                    .cloned(),
                |toolbar, snapshot| {
                    toolbar.child(
                        Button::new("download-results")
                            .small()
                            .label(if self.saving {
                                "Saving…"
                            } else {
                                "Download Results…"
                            })
                            .disabled(self.saving)
                            .dropdown_menu(move |menu, _, _| {
                                [
                                    ("CSV (.csv)", Format::Csv, "results.csv"),
                                    ("JSON (.json)", Format::Json, "results.json"),
                                ]
                                .into_iter()
                                .fold(
                                    menu,
                                    |menu, (label, format, filename)| {
                                        let target = pane.clone();
                                        let snapshot = snapshot.clone();
                                        menu.item(PopupMenuItem::new(label).on_click(
                                            move |_, window, cx| {
                                                let _ = target.update(cx, |pane, cx| {
                                                    pane.save(
                                                        snapshot.clone(),
                                                        format,
                                                        filename,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            },
                                        ))
                                    },
                                )
                            }),
                    )
                },
            )
            .child(
                Button::new("results-font-decrease")
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::AArrowDown))
                    .accessibility_label("Decrease Result Font Size")
                    .tooltip("Decrease Result Font Size")
                    .disabled(self.font <= MIN_FONT)
                    .on_click(cx.listener(|this, _, _, cx| this.change_font(-1., cx))),
            )
            .child(
                Button::new("results-font-increase")
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::AArrowUp))
                    .accessibility_label("Increase Result Font Size")
                    .tooltip("Increase Result Font Size")
                    .disabled(self.font >= MAX_FONT)
                    .on_click(cx.listener(|this, _, _, cx| this.change_font(1., cx))),
            )
            .child(
                Button::new("results-wrap")
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::TextWrap))
                    .accessibility_label("Toggle Result Wrap")
                    .tooltip("Toggle Result Wrap")
                    .selected(self.wrap)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_wrap(window, cx))),
            );

        let inspector_panel = self
            .inspector
            .as_ref()
            .filter(|_| self.view == View::Table)
            .map(|inspector| {
                let row = inspector.row;
                let col = inspector.col;
                let header_label = format!("Row {} · {}", row + 1, inspector.column_name);
                div()
                    .key_context(INSPECTOR_CONTEXT)
                    .on_action(cx.listener(Self::close_inspector_or_collapse))
                    .flex()
                    .flex_col()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .bg(cx.theme().background)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .flex_shrink_0()
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(header_label),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .child(
                                        Button::new("cell-inspector-copy")
                                            .xsmall()
                                            .ghost()
                                            .label("Copy")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(value) = this
                                                    .snapshot
                                                    .as_ref()
                                                    .and_then(|s| s.rows.get(row))
                                                    .and_then(|r| r.get(col))
                                                    .map(|c| c.as_deref().unwrap_or("NULL"))
                                                {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(value.to_owned()),
                                                    );
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("cell-inspector-close")
                                            .xsmall()
                                            .ghost()
                                            .label("×")
                                            .tooltip("Close Cell Value (Esc)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_inspector_or_collapse(
                                                    &CloseCellInspector,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(self.editor(&inspector.editor, "Cell value")),
                    )
            });
        let body: Option<AnyElement> = if let Some(error) = &self.error {
            Some(self.editor(error, "Query error").into_any_element())
        } else {
            self.table.as_ref().map(|table| match self.view {
                View::Table => {
                    // The grid virtualizes fixed-height rows; wrapped previews get three lines.
                    let lines = if self.wrap { 3. } else { 1. };
                    div()
                        .flex()
                        .flex_col()
                        .size_full()
                        .min_h_0()
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .key_context(TABLE_CONTEXT)
                                .on_action(cx.listener(Self::copy_cell))
                                .on_action(cx.listener(Self::copy_action))
                                .on_action(cx.listener(Self::select_all_cells))
                                .on_action(cx.listener(
                                    |this, _: &ExtendSelectionUp, window, cx| {
                                        this.extend_selection(-1, 0, window, cx);
                                    },
                                ))
                                .on_action(cx.listener(
                                    |this, _: &ExtendSelectionDown, window, cx| {
                                        this.extend_selection(1, 0, window, cx);
                                    },
                                ))
                                .on_action(cx.listener(
                                    |this, _: &ExtendSelectionLeft, window, cx| {
                                        this.extend_selection(0, -1, window, cx);
                                    },
                                ))
                                .on_action(cx.listener(
                                    |this, _: &ExtendSelectionRight, window, cx| {
                                        this.extend_selection(0, 1, window, cx);
                                    },
                                ))
                                .on_action(cx.listener(Self::inspect_selected_cell))
                                .on_action(cx.listener(Self::close_inspector_or_collapse))
                                .on_mouse_up(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.finish_drag(cx)),
                                )
                                .on_mouse_up_out(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.finish_drag(cx)),
                                )
                                .child(
                                    DataTable::new(table)
                                        .accessibility_label("Query results")
                                        .stripe(true)
                                        .scrollbar_mode(ScrollbarMode::Always)
                                        .with_size(Size::Size(px(self.font * 1.3 * lines + 8.)))
                                        .header_row_height(px(self.font * 1.3 + 10.)),
                                ),
                        )
                        .into_any_element()
                }
                View::Json => match &self.json {
                    JsonView::Ready(text) => self.editor(text, "JSON results").into_any_element(),
                    JsonView::Failed(text) => self.editor(text, "JSON error").into_any_element(),
                    _ => div()
                        .p_2()
                        .text_color(cx.theme().muted_foreground)
                        .child("Converting results to JSON…")
                        .into_any_element(),
                },
            })
        };

        let results = div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .gap_x_2()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .min_w_0()
                            .text_sm()
                            .text_color(if self.error.is_some() {
                                cx.theme().danger
                            } else {
                                cx.theme().foreground
                            })
                            .child(self.summary.clone()),
                    )
                    .child(toolbar),
            )
            .when_some(self.save_error.clone(), |pane, error| {
                pane.child(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(format!("Download failed: {error}")),
                )
            })
            .children(body.map(|body| div().flex_1().min_h_0().overflow_hidden().child(body)));

        let content = if let Some(inspector) = inspector_panel {
            let width = window.viewport_size().width;
            let inspector_width = (width * self.inspector_share.unwrap_or(0.25)).clamp(
                px(MIN_INSPECTOR_WIDTH),
                (width - px(MIN_GRID_WIDTH)).max(px(MIN_INSPECTOR_WIDTH)),
            );
            h_resizable("results-split")
                .with_state(&self.inspector_split)
                .child(
                    resizable_panel()
                        .size(width - inspector_width)
                        .size_range(px(MIN_GRID_WIDTH)..Pixels::MAX)
                        .child(results),
                )
                .child(
                    resizable_panel()
                        .size(inspector_width)
                        .size_range(px(MIN_INSPECTOR_WIDTH)..Pixels::MAX)
                        .child(inspector),
                )
                .into_any_element()
        } else {
            results.into_any_element()
        };

        div()
            .id("results-pane")
            .track_focus(&self.focus)
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .child(content)
    }
}

struct ResultGrid {
    snapshot: Arc<Snapshot>,
    font: f32,
    wrap: bool,
    anchor: Option<(usize, usize)>,
    active: Option<(usize, usize)>,
    dragging: bool,
    widths: Vec<Option<f32>>,
}

impl ResultGrid {
    fn new(snapshot: Arc<Snapshot>, font: f32, wrap: bool) -> Self {
        Self {
            snapshot,
            font,
            wrap,
            anchor: None,
            active: None,
            dragging: false,
            widths: Vec::new(),
        }
    }

    fn set_single_selection(&mut self, row: usize, col: usize) {
        self.anchor = Some((row, col));
        self.active = Some((row, col));
        self.dragging = false;
    }

    fn select_all(&mut self) {
        let rows = self.snapshot.rows.len();
        let cols = self.snapshot.columns.len();
        if rows > 0 && cols > 0 {
            self.anchor = Some((0, 0));
            self.active = Some((rows - 1, cols - 1));
            self.dragging = false;
        }
    }

    fn extend_selection(
        &mut self,
        row_delta: isize,
        col_delta: isize,
        fallback: Option<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        let rows = self.snapshot.rows.len();
        let cols = self.snapshot.columns.len();
        if rows == 0 || cols == 0 {
            return None;
        }
        let anchor = self.anchor.or(fallback)?;
        let (active_row, active_col) = self.active.or(fallback).unwrap_or(anchor);
        let next_row = active_row.saturating_add_signed(row_delta).min(rows - 1);
        let next_col = active_col.saturating_add_signed(col_delta).min(cols - 1);
        self.anchor = Some(anchor);
        self.active = Some((next_row, next_col));
        self.dragging = false;
        Some((next_row, next_col))
    }

    fn selection_bounds(&self) -> Option<((usize, usize), (usize, usize))> {
        let (r0, c0) = self.anchor?;
        let (r1, c1) = self.active?;
        Some(((r0.min(r1), c0.min(c1)), (r0.max(r1), c0.max(c1))))
    }

    fn is_in_selection(&self, row: usize, col: usize) -> bool {
        self.selection_bounds()
            .is_some_and(|((r0, c0), (r1, c1))| row >= r0 && row <= r1 && col >= c0 && col <= c1)
    }

    fn copy_text(&self, fallback_cell: Option<(usize, usize)>) -> Option<String> {
        let ((r0, c0), (r1, c1)) = self
            .selection_bounds()
            .or_else(|| fallback_cell.map(|cell| (cell, cell)))?;
        if r0 == r1 && c0 == c1 {
            return Some(self.cell(r0, c0).unwrap_or("NULL").to_owned());
        }
        let mut out = String::new();
        for row in r0..=r1 {
            if row > r0 {
                out.push('\n');
            }
            for col in c0..=c1 {
                if col > c0 {
                    out.push('\t');
                }
                let value = self.cell(row, col).unwrap_or("NULL");
                out.push_str(&format_tsv_cell(value));
            }
        }
        Some(out)
    }

    fn cell(&self, row: usize, col: usize) -> Option<&str> {
        self.snapshot.rows.get(row)?.get(col)?.as_deref()
    }

    fn boolean_label(&self, col: usize, value: Option<&str>) -> Option<(&'static str, bool)> {
        match (self.snapshot.columns.get(col)?.oid, value) {
            (16, Some("t")) => Some(("TRUE", true)),
            (16, Some("f")) => Some(("FALSE", false)),
            _ => None,
        }
    }

    fn initial_width(&self, col: usize) -> gpui::Pixels {
        let rows = self.snapshot.rows.len();
        let samples = rows.min(128);
        let mut length = estimated_columns(&self.snapshot.columns[col].name);
        for sample in 0..samples {
            let value = self.cell(sample * (rows - 1) / (samples - 1).max(1), col);
            let label = self
                .boolean_label(col, value)
                .map(|(label, _)| label)
                .or(value)
                .unwrap_or("NULL");
            length = length.max(estimated_columns(label));
        }
        px((length as f32 * self.font * 0.65 + 28.).clamp(56., 600.))
    }
}

fn estimated_columns(text: &str) -> usize {
    let mut line = 0;
    let mut widest = 0;
    for ch in text.chars().take(128) {
        if matches!(ch, '\r' | '\n') {
            line = 0;
        } else {
            line += match ch {
                '\t' => 4,
                ch if ch.is_ascii() => 1,
                _ => 2,
            };
            widest = widest.max(line);
        }
    }
    widest
}

impl TableDelegate for ResultGrid {
    fn columns_count(&self, _: &App) -> usize {
        self.snapshot.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.snapshot.rows.len()
    }

    fn column(&self, col: usize, _: &App) -> Column {
        Column::new(col.to_string(), self.snapshot.columns[col].name.clone())
            .width(self.widths.get(col).copied().flatten().map_or_else(
                || self.initial_width(col),
                |width| px(width.clamp(56., 600.)),
            ))
            .min_width(px(56.))
            .max_width(px(600.))
            .resizable(true)
    }

    fn render_th(
        &mut self,
        col: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .min_w_0()
            .truncate()
            .text_size(px(self.font))
            .child(self.snapshot.columns[col].name.clone())
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let value = self.cell(row, col);
        let is_json = matches!(self.snapshot.columns[col].oid, 114 | 3802);
        let boolean = self.boolean_label(col, value);
        let label = match boolean {
            Some((label, _)) => label.to_owned(),
            None => value.map_or_else(|| "NULL".to_owned(), |v| preview(v, is_json, self.wrap)),
        };
        let in_selection = self.is_in_selection(row, col);
        div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(px(self.font))
            .line_height(px(self.font * 1.3))
            .when(in_selection, |cell| cell.bg(cx.theme().tokens.table_active))
            .when(self.wrap, |cell| cell.whitespace_normal().line_clamp(3))
            .when(!self.wrap, |cell| cell.truncate())
            .when(value.is_none(), |cell| {
                cell.text_color(cx.theme().muted_foreground)
            })
            .when_some(boolean, |cell, (_, truth)| {
                let theme = cx.theme();
                let tint = if truth { theme.success } else { theme.danger };
                cell.text_color(theme.foreground.blend(tint.opacity(0.75)))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, event: &MouseDownEvent, window, cx| {
                    window.focus(&table.focus_handle(cx), cx);
                    let grid = table.delegate_mut();
                    if event.modifiers.shift && grid.anchor.is_some() {
                        grid.active = Some((row, col));
                        grid.dragging = true;
                        table.set_selected_cell(row, col, cx);
                    } else {
                        grid.anchor = Some((row, col));
                        grid.active = Some((row, col));
                        grid.dragging = true;
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |table, event: &MouseMoveEvent, _, cx| {
                let grid = table.delegate_mut();
                if !grid.dragging {
                    return;
                }
                if event.pressed_button == Some(MouseButton::Left) {
                    if grid.active != Some((row, col)) {
                        grid.active = Some((row, col));
                        cx.notify();
                    }
                } else {
                    grid.dragging = false;
                }
            }))
            .child(label)
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        let value = self.cell(row, col);
        Some(match self.boolean_label(col, value) {
            Some((label, _)) => label.into(),
            None => preview(value.unwrap_or("NULL"), false, false).into(),
        })
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .p_2()
            .text_size(px(self.font))
            .text_color(cx.theme().muted_foreground)
            .child("No rows returned")
    }
}

fn inspector_language(oid: u32, value: Option<&str>) -> Option<&'static str> {
    let raw = value?;
    if matches!(oid, 114 | 3802) {
        return Some("json");
    }
    let trimmed = raw.trim();
    if matches!(oid, 20 | 21 | 23 | 700 | 701 | 1700) {
        return serde_json::from_str::<&serde_json::value::RawValue>(trimmed)
            .is_ok()
            .then_some("json");
    }
    if trimmed.len() <= 2 * 1024 * 1024
        && ((trimmed.starts_with('{') && trimmed.ends_with('}'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && serde_json::from_str::<&serde_json::value::RawValue>(trimmed).is_ok()
    {
        return Some("json");
    }
    None
}

fn preview(value: &str, json: bool, wrap: bool) -> String {
    const DISPLAY_LIMIT: usize = 512;
    const SCAN_LIMIT: usize = 8192;
    let mut label = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        // Bound per-cell paint work and preserve the original value for copying.
        if index >= SCAN_LIMIT || label.len() >= DISPLAY_LIMIT {
            label.push('…');
            break;
        }
        if json {
            if !quoted && matches!(ch, ' ' | '\t' | '\r' | '\n') {
                continue;
            }
            if escaped {
                escaped = false;
            } else if quoted && ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = !quoted;
            }
        }
        label.push(match (wrap, ch) {
            (false, '\r' | '\n') => ' ',
            _ => ch,
        });
    }
    label
}

fn format_tsv_cell(value: &str) -> Cow<'_, str> {
    if value.contains(['\t', '\n', '\r', '"']) {
        let mut quoted = String::with_capacity(value.len() + 2);
        quoted.push('"');
        for ch in value.chars() {
            if ch == '"' {
                quoted.push('"');
            }
            quoted.push(ch);
        }
        quoted.push('"');
        Cow::Owned(quoted)
    } else {
        Cow::Borrowed(value)
    }
}

#[cfg(test)]
mod tests {
    use super::{ResultGrid, format_tsv_cell, inspector_language, preview};
    use crate::results::{Column, Snapshot};
    use std::sync::Arc;

    fn sample_grid() -> ResultGrid {
        let snapshot = Arc::new(Snapshot {
            columns: vec![
                Column {
                    name: "a".into(),
                    oid: 25,
                },
                Column {
                    name: "b".into(),
                    oid: 25,
                },
                Column {
                    name: "c".into(),
                    oid: 25,
                },
            ],
            rows: vec![
                vec![Some("r0c0".into()), Some("r0\tc1".into()), None],
                vec![
                    Some("r1\"c0".into()),
                    Some("r1\nc1".into()),
                    Some("r1c2".into()),
                ],
                vec![
                    Some("r2c0".into()),
                    Some("r2c1".into()),
                    Some("r2c2".into()),
                ],
            ],
            tag: "SELECT".into(),
            affected: None,
            too_large: false,
        });
        ResultGrid::new(snapshot, 13., false)
    }

    #[test]
    fn copy_text_handles_single_horizontal_vertical_and_2d_ranges() {
        let mut grid = sample_grid();

        // Single cell preserves raw value without TSV quoting.
        grid.set_single_selection(0, 1);
        assert_eq!(grid.copy_text(None).as_deref(), Some("r0\tc1"));
        grid.set_single_selection(0, 2);
        assert_eq!(grid.copy_text(None).as_deref(), Some("NULL"));

        // Horizontal selection (1 row x 3 cols).
        grid.anchor = Some((2, 0));
        grid.active = Some((2, 2));
        assert_eq!(grid.copy_text(None).as_deref(), Some("r2c0\tr2c1\tr2c2"));

        // Vertical selection (3 rows x 1 col).
        grid.anchor = Some((0, 0));
        grid.active = Some((2, 0));
        assert_eq!(
            grid.copy_text(None).as_deref(),
            Some("r0c0\n\"r1\"\"c0\"\nr2c0")
        );

        // 2D rectangular selection with reversed anchor/active.
        grid.anchor = Some((1, 2));
        grid.active = Some((0, 1));
        assert_eq!(
            grid.copy_text(None).as_deref(),
            Some("\"r0\tc1\"\tNULL\n\"r1\nc1\"\tr1c2")
        );
    }

    #[test]
    fn extend_selection_clamps_to_grid_bounds() {
        let mut grid = sample_grid();
        assert_eq!(grid.extend_selection(1, 1, Some((0, 0))), Some((1, 1)));
        assert_eq!(grid.selection_bounds(), Some(((0, 0), (1, 1))));
        assert_eq!(grid.extend_selection(10, 10, None), Some((2, 2)));
        assert_eq!(grid.selection_bounds(), Some(((0, 0), (2, 2))));
        assert_eq!(format_tsv_cell("plain"), "plain");
    }

    #[test]
    fn compact_json_preserves_strings_key_order_and_number_lexemes() {
        let value = r#" { "b": "one \" two", "a": 9007199254740993.00 } "#;
        assert_eq!(
            preview(value, true, false),
            r#"{"b":"one \" two","a":9007199254740993.00}"#
        );
        assert_eq!(preview(value, false, false), value);
    }

    #[test]
    fn preview_bounds_long_unicode_values_and_honors_wrap() {
        assert_eq!(preview("a\nb", false, false), "a b");
        assert_eq!(preview("a\nb", false, true), "a\nb");
        let preview = preview(&"💡".repeat(1024), false, true);
        assert!(preview.ends_with('…'));
        assert_eq!(preview.chars().count(), 129);
    }

    #[test]
    fn inspector_language_highlights_json_and_numbers() {
        assert_eq!(inspector_language(114, Some(r#"{"a":1}"#)), Some("json"));
        assert_eq!(inspector_language(3802, Some("true")), Some("json"));
        assert_eq!(inspector_language(114, None), None);
        assert_eq!(inspector_language(23, Some("42")), Some("json"));
        assert_eq!(inspector_language(701, Some("NaN")), None);
        assert_eq!(
            inspector_language(25, Some(r#" {"k": [1, 2]} "#)),
            Some("json")
        );
        assert_eq!(inspector_language(25, Some("[1, 2, 3]")), Some("json"));
        assert_eq!(inspector_language(25, Some("{not json}")), None);
        assert_eq!(inspector_language(25, Some("plain text")), None);
    }
}
