use std::{path::PathBuf, sync::Arc};

use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render, SharedString,
    Styled as _, Window, actions, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, Size,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState, LineDecoration, LineDecorationProvider},
    menu::{DropdownMenu as _, PopupMenuItem},
    table::{Column, DataTable, TableDelegate, TableState},
};
use gpui_kit_assets::IconName;

use crate::results::{Format, Snapshot};

actions!(results, [CopyResultCell]);

const TABLE_CONTEXT: &str = "QueryResultTable";
const MIN_FONT: f32 = 10.;
const MAX_FONT: f32 = 24.;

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
        let tint = theme.background.blend(theme.foreground.opacity(0.055));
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

pub struct ResultsPane {
    focus: FocusHandle,
    summary: SharedString,
    error: Option<Entity<EditorState>>,
    snapshot: Option<Arc<Snapshot>>,
    table: Option<Entity<TableState<ResultGrid>>>,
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
        cx.bind_keys([KeyBinding::new(
            "cmd-c",
            CopyResultCell,
            Some(TABLE_CONTEXT),
        )]);
        Self {
            focus: cx.focus_handle(),
            summary: "No results yet".into(),
            error: None,
            snapshot: None,
            table: None,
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
        self.error = error.map(|message| Self::text_state(message, self.wrap, window, cx));
        self.snapshot = if self.error.is_some() { None } else { snapshot };
        self.json = JsonView::Unloaded;
        self.save_error = None;
        self.table = self
            .snapshot
            .as_ref()
            .filter(|snapshot| !snapshot.columns.is_empty())
            .map(|snapshot| {
                let grid = ResultGrid {
                    snapshot: snapshot.clone(),
                    font: self.font,
                    wrap: self.wrap,
                };
                cx.new(|cx| {
                    TableState::new(grid, window, cx)
                        .row_selectable(false)
                        .col_selectable(false)
                        .col_movable(false)
                        .cell_selectable(true)
                        .row_header(false)
                })
            });
        if self.view == View::Json {
            self.load_json(window, cx);
        }
        cx.notify();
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

    fn text_state(
        text: impl Into<SharedString>,
        wrap: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorState> {
        cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(false)
                .folding(false)
                .soft_wrap(wrap)
                .default_value(text)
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
                        let text = Self::text_state(json, pane.wrap, window, cx);
                        text.update(cx, |editor, cx| {
                            editor
                                .create_line_decorations_collection(std::rc::Rc::new(stripes), cx);
                        });
                        JsonView::Ready(text)
                    }
                    Err(error) => JsonView::Failed(Self::text_state(
                        format!("Could not display JSON: {error}"),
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
        for text in [self.error.as_ref(), json].into_iter().flatten() {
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
        let Some(table) = &self.table else { return };
        if !table.focus_handle(cx).is_focused(window) {
            return;
        }
        let table = table.read(cx);
        if let Some((row, col)) = table.selected_cell() {
            let value = table.delegate().cell(row, col).unwrap_or("NULL");
            cx.write_to_clipboard(ClipboardItem::new_string(value.to_owned()));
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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

        let body: Option<AnyElement> = if let Some(error) = &self.error {
            Some(self.editor(error, "Query error").into_any_element())
        } else {
            self.table.as_ref().map(|table| match self.view {
                View::Table => {
                    // The grid virtualizes fixed-height rows; wrapped previews get three lines.
                    let lines = if self.wrap { 3. } else { 1. };
                    div()
                        .size_full()
                        .key_context(TABLE_CONTEXT)
                        .on_action(cx.listener(Self::copy_cell))
                        .child(
                            DataTable::new(table)
                                .accessibility_label("Query results")
                                .scrollbar_mode(gpui_component::scroll::ScrollbarMode::Always)
                                .with_size(Size::Size(px(self.font * 1.3 * lines + 8.)))
                                .header_row_height(px(self.font * 1.3 + 10.)),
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

        div()
            .id("results-pane")
            .track_focus(&self.focus)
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
            .children(body.map(|body| div().flex_1().min_h_0().overflow_hidden().child(body)))
    }
}

struct ResultGrid {
    snapshot: Arc<Snapshot>,
    font: f32,
    wrap: bool,
}

impl ResultGrid {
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
            .width(self.initial_width(col))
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
        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(px(self.font))
            .line_height(px(self.font * 1.3))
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

#[cfg(test)]
mod tests {
    use super::preview;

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
}
