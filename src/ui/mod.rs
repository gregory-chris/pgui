mod completion;
mod profiles;
mod results;

use crate::{
    app::{self, CatalogRefresh, Outcome, Run, Worker},
    db::{RunControl, Transaction},
    profiles::{Profile, Store},
    sql::{self, Analysis, completion::Catalog},
    workspace::{WindowState, WorkspaceState},
};
use completion::Provider;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, KeyBinding, Menu, MenuItem,
    ParentElement as _, Pixels, PromptLevel, Render, SharedString, Styled as _, Subscription, Task,
    Window, actions, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{
        Copy, Cut, Editor, EditorState, InputEvent, Paste, RangeDecoration,
        RangeDecorationCollection, RangeDecorationStyle, Redo, Rope, SelectAll, Undo,
    },
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable::{ResizableState, resizable_panel, v_resizable},
};
use gpui_kit_assets::IconName;
use results::ResultsPane;
use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc, time::Duration};

actions!(
    workspace,
    [
        RunSql,
        StopSql,
        SwitchPane,
        ShowSqlCompletions,
        CompleteOrIndent,
        ManageConnections,
        CloseWindow
    ]
);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-enter", RunSql, Some("PgWorkspace")),
        KeyBinding::new("ctrl-tab", SwitchPane, Some("PgWorkspace")),
        KeyBinding::new(
            "ctrl-space",
            ShowSqlCompletions,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            "tab",
            CompleteOrIndent,
            Some("PgWorkspace > Input && mode == editor"),
        ),
        KeyBinding::new("cmd-.", StopSql, Some("PgWorkspace")),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-q", CloseWindow, None),
    ]);
    cx.set_menus(vec![
        Menu {
            name: "PGUI".into(),
            disabled: false,
            items: vec![MenuItem::action("Quit PGUI", CloseWindow)],
        },
        Menu {
            name: "Edit".into(),
            disabled: false,
            items: vec![
                MenuItem::action("Undo", Undo),
                MenuItem::action("Redo", Redo),
                MenuItem::separator(),
                MenuItem::action("Cut", Cut),
                MenuItem::action("Copy", Copy),
                MenuItem::action("Paste", Paste),
                MenuItem::action("Select All", SelectAll),
            ],
        },
        Menu {
            name: "Query".into(),
            disabled: false,
            items: vec![
                MenuItem::action("Run", RunSql),
                MenuItem::action("Stop", StopSql),
                MenuItem::action("Show Completions", ShowSqlCompletions),
                MenuItem::action("Manage Connections…", ManageConnections),
                MenuItem::action("Switch Pane", SwitchPane),
            ],
        },
    ]);
}

pub struct Workspace {
    editor: Entity<EditorState>,
    output: Entity<ResultsPane>,
    split: Entity<ResizableState>,
    editor_share: Option<f32>,
    range_overlay: RangeDecorationCollection,
    error_overlay: RangeDecorationCollection,
    font: f32,
    wrap: bool,
    store: Store,
    storage_error: Option<String>,
    saving: bool,
    profile_writing: Rc<Cell<bool>>,
    running: bool,
    run_control: Option<Arc<RunControl>>,
    confirming_close: bool,
    saving_workspace: bool,
    close_after_run: bool,
    worker: Option<Worker>,
    transaction: Transaction,
    generation: u64,
    session_id: Option<u64>,
    revision: u64,
    standard_strings: bool,
    catalog: Arc<Catalog>,
    catalog_attempted: bool,
    catalog_loading: bool,
    catalog_status: Option<String>,
    provider: Provider,
    analysis: Option<(Arc<str>, Arc<Analysis>)>,
    analysis_work: Option<Task<()>>,
    highlighted_caret: Option<usize>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(
        loaded: Result<Store, String>,
        saved: Result<Option<WorkspaceState>, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("PGUI — PostgreSQL");
        let (saved, workspace_error) = match saved {
            Ok(saved) => (saved, None),
            Err(error) => (None, Some(error)),
        };
        let wrap = saved.as_ref().is_some_and(|state| state.editor_wrap);
        let provider = Provider::default();
        let catalog = Arc::new(Catalog::default());
        provider.set(true, catalog.clone());
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .soft_wrap(wrap);
            editor.lsp_mut().completion_provider = Some(Rc::new(provider.clone()));
            editor
        });
        let (range_overlay, error_overlay) = editor.update(cx, |editor, cx| {
            editor.focus(window, cx);
            (
                editor.create_range_decorations_collection(Vec::new(), cx),
                editor.create_range_decorations_collection(Vec::new(), cx),
            )
        });
        let output = cx.new(|cx| ResultsPane::new(window, cx));
        let split = cx.new(|_| ResizableState::default());
        let (store, storage_error) = match loaded {
            Ok(store) => (store, None),
            Err(error) => (Store::default(), Some(error)),
        };
        let subscriptions = vec![
            cx.subscribe_in(
                &editor,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.revision = this.revision.wrapping_add(1);
                        this.error_overlay.set(Vec::new(), cx);
                        this.reanalyze(window, cx);
                    }
                },
            ),
            cx.observe_in(&editor, window, |this, editor, _, cx| {
                let editor = editor.read(cx);
                if this.highlighted_caret.is_some_and(|caret| {
                    editor.cursor() != caret || !editor.selected_range().is_empty()
                }) {
                    this.clear_run_highlight(cx);
                }
            }),
        ];
        let weak = cx.entity().downgrade();
        let for_menu = weak.clone();
        let handle = window.window_handle();
        App::on_action(cx, move |_: &CloseWindow, cx| {
            let for_menu = for_menu.clone();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    if let Some(view) = for_menu.upgrade() {
                        view.update(cx, |this, cx| {
                            this.request_close(window, cx);
                        });
                    }
                });
            });
        });
        window.on_window_should_close(cx, move |window, cx| {
            if let Some(view) = weak.upgrade() {
                view.update(cx, |this, cx| this.request_close(window, cx));
                false
            } else {
                true
            }
        });
        let mut this = Self {
            editor,
            output,
            split,
            editor_share: None,
            range_overlay,
            error_overlay,
            font: 14.,
            wrap,
            store,
            storage_error,
            saving: false,
            profile_writing: Rc::default(),
            running: false,
            run_control: None,
            confirming_close: false,
            saving_workspace: false,
            close_after_run: false,
            worker: None,
            transaction: Transaction::Disconnected,
            generation: 0,
            session_id: None,
            revision: 0,
            standard_strings: true,
            catalog,
            catalog_attempted: false,
            catalog_loading: false,
            catalog_status: None,
            provider,
            analysis: None,
            analysis_work: None,
            highlighted_caret: None,
            _subscriptions: subscriptions,
        };
        if let Some(state) = saved {
            this.editor.update(cx, |editor, cx| {
                editor.set_value(state.sql, window, cx);
                editor.set_selections(state.selections, cx);
            });
            this.editor_share = state.editor_share;
            this.font = state.editor_font.clamp(9., 28.);
            let matching_profile =
                this.storage_error.is_none() && state.profile_id == this.store.last_selected_id;
            this.output.update(cx, |output, cx| {
                output.restore(state.results, matching_profile, window, cx);
            });
            this.reanalyze(window, cx);
        }
        if let Some(error) = this.storage_error.clone() {
            this.feedback("Could not load connections", Some(error), None, window, cx);
        } else if let Some(error) = workspace_error {
            this.feedback("Could not restore workspace", Some(error), None, window, cx);
        }
        this.load_initial_catalog(window, cx);
        this
    }

    fn profile(&self) -> Option<&Profile> {
        let id = self.store.last_selected_id.as_ref()?;
        self.store
            .connections
            .iter()
            .find(|profile| &profile.id == id)
    }

    fn in_transaction(&self) -> bool {
        matches!(self.transaction, Transaction::Active | Transaction::Failed)
    }

    fn feedback(
        &mut self,
        summary: impl Into<String>,
        error: Option<String>,
        snapshot: Option<Arc<crate::results::Snapshot>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.output.update(cx, |output, cx| {
            output.set(summary.into(), error, snapshot, window, cx);
        });
        cx.notify();
    }

    fn reanalyze(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.analysis = None;
        self.clear_run_highlight(cx);
        let rope = self.editor.read(cx).text().clone();
        let revision = self.revision;
        let settings = self.standard_strings;
        let timer = cx.background_executor().timer(Duration::from_millis(50));
        self.analysis_work = Some(cx.spawn_in(window, async move |view, cx| {
            timer.await;
            let result = cx
                .background_spawn(async move { analyze(rope, settings) })
                .await;
            let _ = view.update_in(cx, |this, _, _| {
                if this.revision == revision && this.standard_strings == settings {
                    this.analysis = Some(result);
                }
            });
        }));
    }

    fn clear_run_highlight(&mut self, cx: &mut Context<Self>) {
        if self.highlighted_caret.take().is_some() {
            self.range_overlay.set(Vec::new(), cx);
        }
    }

    fn highlight_run(&mut self, caret: usize, range: Range<usize>, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        if editor.cursor() == caret && editor.selected_range().is_empty() {
            self.highlighted_caret = Some(caret);
            let color = cx.theme().primary.opacity(0.13);
            self.range_overlay.set(
                vec![
                    RangeDecoration::new(range)
                        .with_style(RangeDecorationStyle::Fill)
                        .with_color(color),
                ],
                cx,
            );
        }
    }

    fn dismiss_completion(&self, cx: &mut Context<Self>) {
        self.provider.invalidate();
        self.editor
            .update(cx, |editor, cx| editor.dismiss_lsp_overlays(cx));
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running
            || self.saving
            || self.confirming_close
            || self.saving_workspace
            || window.has_active_dialog(cx)
        {
            return;
        }
        let Some(profile) = self.profile().cloned() else {
            return;
        };
        self.dismiss_completion(cx);
        self.editor
            .update(cx, |editor, cx| editor.focus(window, cx));
        self.clear_run_highlight(cx);
        self.error_overlay.set(Vec::new(), cx);
        let editor = self.editor.read(cx);
        let selection = editor.selected_range();
        let uses_caret = selection.is_empty();
        let caret = editor.cursor();
        let rope = editor.text().clone();
        let revision = self.revision;
        let standard_strings = self.standard_strings;
        let cached = self.analysis.clone();
        let control = Arc::new(RunControl::default());
        self.run_control = Some(control.clone());
        let timeout = Duration::from_secs(u64::from(self.store.query_timeout_minutes) * 60);
        self.running = true;
        self.feedback(
            format!("{} · Running…", profile.name),
            None,
            None,
            window,
            cx,
        );
        cx.spawn_in(window, async move |view, cx| {
            let target = cx
                .background_spawn(async move {
                    let (document, source) = if uses_caret {
                        let (document, analysis) =
                            cached.unwrap_or_else(|| analyze(rope, standard_strings));
                        let source = analysis.target(caret)?;
                        (document, source)
                    } else {
                        let document: Arc<str> = rope.to_string().into();
                        let source = sql::selection(&document, selection, standard_strings)?;
                        (document, source)
                    };
                    Ok::<_, String>(Run {
                        document,
                        source,
                        revision,
                        standard_strings,
                    })
                })
                .await;
            let request = view.update_in(cx, |this, window, cx| {
                if control.stopped() {
                    this.running = false;
                    this.run_control = None;
                    this.feedback("Query stopped", None, None, window, cx);
                    this.finish_close(window, cx);
                    return Err("Stopped before dispatch.".into());
                }
                let receiver = target.and_then(|run| {
                    if uses_caret
                        && this.revision == revision
                        && this.standard_strings == standard_strings
                    {
                        this.highlight_run(caret, run.source.clone(), cx);
                    }
                    if this.worker.is_none() {
                        this.worker = Some(Worker::spawn(profile.clone())?);
                    }
                    let response = this
                        .worker
                        .as_ref()
                        .ok_or_else(|| "No session worker.".to_string())?
                        .run(run, control, timeout);
                    if response.is_err() {
                        this.reset_session(cx);
                    }
                    response
                });
                if let Err(error) = &receiver {
                    this.running = false;
                    this.run_control = None;
                    this.feedback(
                        format!("{} · Not run", profile.name),
                        Some(error.clone()),
                        None,
                        window,
                        cx,
                    );
                }
                receiver
            });
            let Ok(Ok(response)) = request else { return };
            let result = response.recv().await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.running = false;
                this.run_control = None;
                this.editor
                    .update(cx, |editor, cx| editor.focus(window, cx));
                match result {
                    Ok(outcome) => this.finish(&profile.name, outcome, window, cx),
                    Err(_) => {
                        this.reset_session(cx);
                        this.feedback(
                            format!("{} · Connection lost · Outcome unknown", profile.name),
                            Some("The session worker stopped before reporting an outcome.".into()),
                            None,
                            window,
                            cx,
                        );
                    }
                }
                this.finish_close(window, cx);
            });
        })
        .detach();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(control) = &self.run_control {
            control.stop();
            cx.notify();
        }
    }

    fn finish(
        &mut self,
        profile: &str,
        outcome: Outcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.transaction = outcome.transaction;
        if self.session_id != outcome.session_id {
            self.session_id = outcome.session_id;
            self.clear_catalog(cx);
        }
        if self.standard_strings != outcome.standard_strings {
            self.standard_strings = outcome.standard_strings;
            self.dismiss_completion(cx);
            self.reanalyze(window, cx);
        }
        self.provider
            .set(self.standard_strings, self.catalog.clone());
        let time = outcome.elapsed.as_millis();
        match outcome.result {
            Ok(snapshot) => {
                let tag = snapshot
                    .tag
                    .trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == ' ')
                    .trim_end();
                let is_write = ["INSERT", "UPDATE", "DELETE", "MERGE", "COPY"]
                    .contains(&tag.split_ascii_whitespace().next().unwrap_or_default());
                let detail = match (is_write, snapshot.affected, snapshot.columns.is_empty()) {
                    (true, Some(1), _) => "1 row affected".into(),
                    (true, Some(count), _) => format!("{count} rows affected"),
                    (_, Some(1), _) if snapshot.too_large => "1 row".into(),
                    (_, Some(count), _) if snapshot.too_large => format!("{count} rows"),
                    (_, _, false) => match snapshot.rows.len() {
                        1 => "1 row".into(),
                        count => format!("{count} rows"),
                    },
                    _ => "Completed".into(),
                };
                let disconnected = if self.transaction == Transaction::Disconnected {
                    " · Session closed"
                } else {
                    ""
                };
                let limit = if snapshot.too_large {
                    " · Result too large to display or download"
                } else {
                    ""
                };
                self.feedback(
                    format!("{profile} · {tag} · {detail}{limit}{disconnected} · {time} ms"),
                    None,
                    (!snapshot.too_large).then(|| Arc::new(snapshot)),
                    window,
                    cx,
                );
            }
            Err(error) => {
                let status = if error.outcome_unknown {
                    error.interruption.map_or_else(
                        || "Connection lost · Outcome unknown".into(),
                        |reason| format!("{} · Outcome unknown", reason.label()),
                    )
                } else if let Some(reason) = error.interruption {
                    reason.label().into()
                } else if let Some(code) = error.code {
                    format!("Error · {code}")
                } else {
                    "Error".into()
                };
                let mut message = error.message;
                if let Some(detail) = error.detail {
                    message.push_str(&format!("\nDetail: {detail}"));
                }
                if let Some(hint) = error.hint {
                    message.push_str(&format!("\nHint: {hint}"));
                }
                if self.revision == outcome.run.revision
                    && let Some((line, col, range)) = error
                        .position
                        .and_then(|pos| app::source_position(&outcome.run, pos))
                {
                    message.push_str(&format!("\nLine {line}, column {col}"));
                    let color = cx.theme().danger;
                    self.error_overlay
                        .set(vec![RangeDecoration::new(range).with_color(color)], cx);
                }
                self.feedback(
                    format!("{profile} · {status} · {time} ms"),
                    Some(message),
                    None,
                    window,
                    cx,
                );
            }
        }
        self.load_initial_catalog(window, cx);
    }

    fn load_initial_catalog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.catalog_attempted && !self.close_after_run {
            self.refresh_catalog(window, cx);
        }
    }

    fn refresh_catalog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running || self.catalog_loading || self.in_transaction() {
            return;
        }
        if self.worker.is_none() {
            let Some(profile) = self.profile().cloned() else {
                return;
            };
            match Worker::spawn(profile) {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => {
                    self.catalog_status = Some(error);
                    cx.notify();
                    return;
                }
            }
        }
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let receiver = match worker.catalog() {
            Ok(receiver) => receiver,
            Err(error) => {
                self.reset_session(cx);
                self.catalog_status = Some(error);
                cx.notify();
                return;
            }
        };
        let attempted = self.catalog_attempted;
        self.catalog_attempted = true;
        self.catalog_loading = true;
        self.catalog_status = None;
        cx.notify();
        let generation = self.generation;
        cx.spawn_in(window, async move |view, cx| {
            let event = receiver.recv().await;
            let _ = view.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                this.catalog_loading = false;
                match event {
                    Ok(CatalogRefresh::Ready {
                        catalog,
                        session_id,
                        standard_strings,
                    }) => {
                        if this.session_id != Some(session_id) {
                            this.session_id = Some(session_id);
                            this.transaction = Transaction::Idle;
                            if this.standard_strings != standard_strings {
                                this.standard_strings = standard_strings;
                                this.reanalyze(window, cx);
                            }
                        }
                        match catalog {
                            Ok(catalog) => this.catalog = Arc::new(catalog),
                            Err(error) => this.catalog_status = Some(error),
                        }
                        this.dismiss_completion(cx);
                        this.provider
                            .set(this.standard_strings, this.catalog.clone());
                    }
                    Ok(CatalogRefresh::Disconnected) => {
                        this.transaction = Transaction::Disconnected;
                        this.session_id = None;
                        this.clear_catalog(cx);
                        this.catalog_status = Some("Catalog refresh lost the connection".into());
                    }
                    Err(_) => {
                        this.reset_session(cx);
                        this.catalog_status = Some("Catalog refresh lost the connection".into());
                    }
                    Ok(CatalogRefresh::Failed(error)) => this.catalog_status = Some(error),
                    Ok(CatalogRefresh::Skipped) => {
                        this.catalog_attempted = attempted;
                        this.load_initial_catalog(window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reset_session(&mut self, cx: &mut Context<Self>) {
        self.worker = None;
        self.transaction = Transaction::Disconnected;
        self.session_id = None;
        self.clear_catalog(cx);
        self.error_overlay.set(Vec::new(), cx);
    }

    fn clear_catalog(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        self.catalog = Arc::default();
        self.catalog_attempted = false;
        self.catalog_loading = false;
        self.catalog_status = None;
        self.dismiss_completion(cx);
        self.provider
            .set(self.standard_strings, self.catalog.clone());
    }

    fn select_profile(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.running
            || self.saving
            || self.confirming_close
            || self.saving_workspace
            || window.has_active_dialog(cx)
            || self.in_transaction()
            || self.store.last_selected_id.as_ref() == Some(&id)
        {
            return;
        }
        let mut store = self.store.clone();
        store.last_selected_id = Some(id);
        self.saving = true;
        cx.notify();
        let save = smol::unblock(move || {
            store.save()?;
            Ok::<_, String>(store)
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = save.await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Ok(store) => this.apply_profiles(store, true, window, cx),
                    Err(error) => this.feedback(
                        "Could not select the connection",
                        Some(error),
                        None,
                        window,
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    fn apply_profiles(
        &mut self,
        store: Store,
        reset: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store = store;
        if reset {
            self.reset_session(cx);
            if !self.standard_strings {
                self.standard_strings = true;
                self.provider.set(true, self.catalog.clone());
                self.reanalyze(window, cx);
            }
            self.feedback("Ready", None, None, window, cx);
            self.load_initial_catalog(window, cx);
        }
        cx.notify();
    }

    fn manage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running
            || self.saving
            || self.confirming_close
            || self.saving_workspace
            || self.storage_error.is_some()
            || window.has_active_dialog(cx)
        {
            return;
        }
        self.dismiss_completion(cx);
        let locked = self
            .in_transaction()
            .then(|| self.store.last_selected_id.clone())
            .flatten();
        let weak = cx.entity().downgrade();
        profiles::open(
            self.store.clone(),
            locked,
            self.profile_writing.clone(),
            window,
            cx,
            move |store, reset, window, cx| {
                if let Some(view) = weak.upgrade() {
                    view.update(cx, |this, cx| this.apply_profiles(store, reset, window, cx));
                }
            },
        );
    }

    fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirming_close || self.close_after_run || self.saving_workspace {
            return;
        }
        if let Some(message) = self.pending_write(cx) {
            self.confirming_close = true;
            let answer = window.prompt(
                PromptLevel::Warning,
                "Operation in progress",
                Some(message),
                &["OK"],
                cx,
            );
            cx.spawn_in(window, async move |view, cx| {
                let _ = answer.await;
                let _ = view.update_in(cx, |this, _, cx| {
                    this.confirming_close = false;
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
            return;
        }
        if !self.running && !self.in_transaction() {
            self.save_workspace_and_close(window, cx);
            return;
        }
        let running = self.running;
        self.confirming_close = true;
        cx.notify();
        let answer = window.prompt(
            PromptLevel::Warning,
            if running { "Stop the query and close?" } else { "Close with an open transaction?" },
            Some(if running {
                "Closing disconnects the session. A command already sent may have completed. Uncommitted changes are rolled back."
            } else {
                "Closing the window disconnects this session and rolls back uncommitted changes."
            }),
            &["Keep window open", if running { "Stop and close" } else { "Discard transaction" }],
            cx,
        );
        cx.spawn_in(window, async move |view, cx| {
            let answer = answer.await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.confirming_close = false;
                if answer == Ok(1) {
                    this.close_after_run = true;
                    if this.running {
                        this.stop(cx);
                        let deadline = cx.background_executor().timer(Duration::from_secs(10));
                        cx.spawn_in(window, async move |view, cx| {
                            deadline.await;
                            let _ = view
                                .update_in(cx, |this, window, cx| this.finish_close(window, cx));
                        })
                        .detach();
                    } else {
                        this.finish_close(window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_after_run {
            self.close_after_run = false;
            if self.pending_write(cx).is_some() {
                self.request_close(window, cx);
            } else {
                self.save_workspace_and_close(window, cx);
            }
        }
    }

    fn save_workspace_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saving_workspace = true;
        let editor = self.editor.read(cx);
        let rope = editor.text().clone();
        let mut results = self.output.read(cx).session_state(cx);
        if self.running {
            results.summary = "Connection closed · Query outcome unknown".into();
        }
        let mut state = WorkspaceState {
            sql: String::new(),
            selections: editor.selections(),
            editor_font: self.font,
            editor_wrap: self.wrap,
            editor_share: panel_share(self.split.read(cx), 0).or(self.editor_share),
            window: WindowState::capture(window),
            profile_id: self.store.last_selected_id.clone(),
            results,
        };
        self.editor
            .update(cx, |editor, cx| editor.set_disabled(true, cx));
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = smol::unblock(move || {
                state.sql = rope.to_string();
                state.save()
            })
            .await;
            let prompt = view.update_in(cx, |this, window, cx| {
                this.saving_workspace = false;
                match result {
                    Ok(()) => {
                        window.remove_window();
                        None
                    }
                    Err(error) => {
                        this.editor
                            .update(cx, |editor, cx| editor.set_disabled(false, cx));
                        this.confirming_close = true;
                        cx.notify();
                        Some(window.prompt(
                            PromptLevel::Warning,
                            "Could not save workspace",
                            Some(&error),
                            &["Keep window open", "Close without saving"],
                            cx,
                        ))
                    }
                }
            });
            if let Ok(Some(prompt)) = prompt {
                let answer = prompt.await;
                let _ = view.update_in(cx, |this, window, cx| {
                    this.confirming_close = false;
                    if answer == Ok(1) {
                        window.remove_window();
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn pending_write(&self, cx: &App) -> Option<&'static str> {
        pending_write_message(
            self.saving,
            self.profile_writing.get(),
            self.output.read(cx).is_saving(),
        )
    }
}

fn panel_share(split: &ResizableState, index: usize) -> Option<f32> {
    let sizes = split.sizes();
    let share = sizes.get(index)?.as_f32() / sizes.iter().map(|size| size.as_f32()).sum::<f32>();
    (share.is_finite() && share > 0. && share < 1.).then_some(share)
}

fn pending_write_message(selecting: bool, editing: bool, exporting: bool) -> Option<&'static str> {
    if selecting || editing {
        Some("Wait for the connection settings to finish saving, then close again.")
    } else if exporting {
        Some("Finish or cancel the result download, then close again.")
    } else {
        None
    }
}

fn analyze(rope: Rope, settings: bool) -> (Arc<str>, Arc<Analysis>) {
    let document: Arc<str> = rope.to_string().into();
    let analysis = Arc::new(sql::analyze(&document, settings));
    (document, analysis)
}

fn toolbar_button(id: &'static str, text: impl Into<SharedString>) -> Button {
    Button::new(id).label(text).small().outline()
}

fn toolbar_icon_button(id: &'static str, icon: IconName) -> Button {
    Button::new(id).icon(Icon::new(icon)).small().outline()
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let blocked = self.running || self.saving || self.confirming_close || self.saving_workspace;
        let toolbar_bg = cx.theme().background;
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let weak = cx.entity().downgrade();
        let selected = self.profile();
        let label = selected
            .map(|profile| profile.name.clone())
            .unwrap_or_else(|| "Choose connection…".into());
        let tooltip = selected
            .map(|profile| format!("{} · {}:{}", profile.database, profile.host, profile.port));
        let connections = self
            .store
            .connections
            .iter()
            .map(|profile| (profile.id.clone(), profile.name.clone()))
            .collect::<Vec<_>>();
        let selected_id = self.store.last_selected_id.clone();
        let can_refresh =
            !blocked && !self.catalog_loading && !self.in_transaction() && self.profile().is_some();
        let selector = (!connections.is_empty()).then(|| {
            toolbar_button("connection", label)
                .disabled(blocked || self.in_transaction() || self.storage_error.is_some())
                .when_some(tooltip, |button, tooltip| button.tooltip(tooltip))
                .dropdown_menu(move |mut menu, _, _| {
                    for (id, name) in &connections {
                        let view = weak.clone();
                        let checked = selected_id.as_ref() == Some(id);
                        let id = id.clone();
                        menu =
                            menu.item(PopupMenuItem::new(name.clone()).checked(checked).on_click(
                                move |_, window, cx| {
                                    if let Some(view) = view.upgrade() {
                                        view.update(cx, |this, cx| {
                                            this.select_profile(id.clone(), window, cx)
                                        });
                                    }
                                },
                            ));
                    }
                    let view = weak.clone();
                    menu.item(
                        PopupMenuItem::new("Refresh Catalog")
                            .disabled(!can_refresh)
                            .on_click(move |_, window, cx| {
                                let _ =
                                    view.update(cx, |this, cx| this.refresh_catalog(window, cx));
                            }),
                    )
                })
        });
        let status = match self.transaction {
            Transaction::Active => "In transaction".into(),
            Transaction::Failed => "Transaction failed".into(),
            _ if self.catalog_loading => "Refreshing catalog…".into(),
            _ => self
                .catalog_status
                .as_ref()
                .map_or_else(String::new, |error| format!("Catalog: {error}")),
        };
        let available = (window.viewport_size().height - px(46.)).max(px(350.));
        let editor_height =
            (available * self.editor_share.unwrap_or(0.4)).clamp(px(145.), available - px(175.));
        div()
            .id("workspace")
            .key_context("PgWorkspace")
            .on_action(cx.listener(|this, _: &RunSql, window, cx| this.run(window, cx)))
            .on_action(
                cx.listener(|this, _: &ManageConnections, window, cx| this.manage(window, cx)),
            )
            .on_action(cx.listener(|this, _: &StopSql, _, cx| this.stop(cx)))
            .on_action(cx.listener(|this, _: &ShowSqlCompletions, window, cx| {
                if !window.has_active_dialog(cx) {
                    this.editor
                        .update(cx, |editor, cx| editor.show_completions(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &CompleteOrIndent, window, cx| {
                use gpui::Focusable as _;
                let editor = this.editor.read(cx);
                if editor.focus_handle(cx).is_focused(window) && editor.completion_menu_state().open
                {
                    window.dispatch_action(
                        Box::new(gpui_component::input::Enter {
                            secondary: false,
                            shift: false,
                        }),
                        cx,
                    );
                } else {
                    window.dispatch_action(Box::new(gpui_component::input::IndentInline), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SwitchPane, window, cx| {
                if window.has_active_dialog(cx) {
                    return;
                }
                if this.output.read(cx).focused(window, cx) {
                    this.editor
                        .update(cx, |editor, cx| editor.focus(window, cx));
                } else {
                    this.output
                        .update(cx, |output, cx| output.focus(window, cx));
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(toolbar_bg)
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .h(px(46.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .border_b_1()
                    .border_color(border)
                    .when_some(selector, |toolbar, selector| toolbar.child(selector))
                    .child(
                        toolbar_button("manage", "Manage Connections…")
                            .disabled(blocked || self.storage_error.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.manage(window, cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(muted)
                            .child(status),
                    )
                    .when_some(self.run_control.as_ref(), |toolbar, control| {
                        toolbar.child(
                            toolbar_button(
                                "stop",
                                if control.stopped() {
                                    "Stopping…"
                                } else {
                                    "Stop"
                                },
                            )
                            .disabled(control.stopped() || self.confirming_close)
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                        )
                    })
                    .child(
                        Button::new("run")
                            .label(if self.running {
                                "Running…"
                            } else {
                                "Run ⌘↩"
                            })
                            .small()
                            .primary()
                            .disabled(blocked || self.profile().is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                    ),
            )
            .child(
                div().flex_1().min_h_0().overflow_hidden().child(
                    v_resizable("panes")
                        .with_state(&self.split)
                        .child(
                            resizable_panel()
                                .size(editor_height)
                                .size_range(px(145.)..Pixels::MAX)
                                .child(
                                    div()
                                        .size_full()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .h(px(36.))
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .px_3()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(muted)
                                                        .child("SQL EDITOR"),
                                                )
                                                .child(div().flex_1())
                                                .child(
                                                    toolbar_icon_button(
                                                        "sql-font-down",
                                                        IconName::AArrowDown,
                                                    )
                                                    .accessibility_label(
                                                        "Decrease editor font size",
                                                    )
                                                    .tooltip("Decrease editor font size")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.font = (this.font - 1.).max(9.);
                                                        cx.notify();
                                                    })),
                                                )
                                                .child(
                                                    toolbar_icon_button(
                                                        "sql-font-up",
                                                        IconName::AArrowUp,
                                                    )
                                                    .accessibility_label(
                                                        "Increase editor font size",
                                                    )
                                                    .tooltip("Increase editor font size")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.font = (this.font + 1.).min(28.);
                                                        cx.notify();
                                                    })),
                                                )
                                                .child(
                                                    toolbar_icon_button(
                                                        "sql-wrap",
                                                        IconName::TextWrap,
                                                    )
                                                    .accessibility_label("Toggle word wrap")
                                                    .tooltip("Toggle word wrap")
                                                    .selected(self.wrap)
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.wrap = !this.wrap;
                                                        this.editor.update(cx, |editor, cx| {
                                                            editor.set_soft_wrap(
                                                                this.wrap, window, cx,
                                                            )
                                                        });
                                                        cx.notify();
                                                    })),
                                                )
                                                .child(
                                                    toolbar_icon_button(
                                                        "reset-split",
                                                        IconName::Rows2,
                                                    )
                                                    .accessibility_label("Reset Panel Sizes")
                                                    .tooltip("Reset Panel Sizes")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.editor_share = None;
                                                        this.split
                                                            .update(cx, |split, _| split.clear());
                                                        this.output.update(cx, |output, cx| {
                                                            output.reset_panel_sizes(cx);
                                                        });
                                                        cx.notify();
                                                    })),
                                                ),
                                        )
                                        .child(
                                            div().flex_1().min_h_0().overflow_hidden().child(
                                                Editor::new(&self.editor)
                                                    .h(gpui::relative(1.))
                                                    .bordered(false)
                                                    .text_size(px(self.font)),
                                            ),
                                        ),
                                ),
                        )
                        .child(
                            resizable_panel()
                                .size(available - editor_height)
                                .size_range(px(175.)..Pixels::MAX)
                                .child(self.output.clone()),
                        ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::pending_write_message;

    #[test]
    fn each_store_write_and_export_blocks_close_until_finished() {
        for (selecting, editing, exporting) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert!(pending_write_message(selecting, editing, exporting).is_some());
        }
        assert!(pending_write_message(false, false, false).is_none());
    }
}
