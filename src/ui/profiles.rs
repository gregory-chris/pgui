use crate::db;
use crate::profiles::{MAX_TIMEOUT_MINUTES, Profile, Store};
use gpui::{App, Entity, Role, SharedString, Subscription, Window, div, prelude::*, px};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    dialog::{DialogEntrance, DialogId},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    v_flex,
};
use std::{cell::Cell, rc::Rc};

type OnChange = Box<dyn Fn(Store, bool, &mut Window, &mut App)>;

const LABELS: [&str; 5] = ["Name", "Host", "Port", "Database", "Username (optional)"];

/// Opens the manager. The callback receives the persisted store and whether its active profile changed.
pub fn open(
    store: Store,
    locked_id: Option<String>,
    pending_write: Rc<Cell<bool>>,
    window: &mut Window,
    cx: &mut App,
    on_change: impl Fn(Store, bool, &mut Window, &mut App) + 'static,
) {
    if window.has_active_dialog(cx) {
        return;
    }

    let manager = cx.new(|cx| {
        Manager::new(
            store,
            locked_id,
            pending_write,
            Box::new(on_change),
            window,
            cx,
        )
    });
    let view = manager.clone();
    let dialog_id = window.open_dialog(cx, move |dialog, _, _| {
        let cancel = view.clone();
        let close = view.clone();
        dialog
            .title("Manage Connections")
            .width(px(640.))
            .centered()
            .entrance(DialogEntrance::None)
            .close_button(false)
            .overlay_closable(false)
            .child(view.clone())
            .on_ok(|_, _, _| false)
            .on_cancel(move |_, _, cx| !cancel.read(cx).writing)
            .on_close(move |_, _, cx| close.update(cx, |this, _| this.closed = true))
    });
    manager.update(cx, |manager, _| manager.dialog_id = Some(dialog_id));
}

enum Feedback {
    Testing,
    Connected(String),
    Error(String),
}

enum Saved {
    Close,
    Reload,
    Timeout,
}

struct Manager {
    store: Store,
    locked_id: Option<String>,
    selected_id: Option<String>,
    fields: [Entity<InputState>; LABELS.len()],
    password: Entity<TextareaState>,
    timeout: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
    revision: u64,
    feedback: Option<Feedback>,
    writing: bool,
    pending_write: Rc<Cell<bool>>,
    closed: bool,
    dialog_id: Option<DialogId>,
    on_change: OnChange,
}

impl Manager {
    fn new(
        store: Store,
        locked_id: Option<String>,
        pending_write: Rc<Cell<bool>>,
        on_change: OnChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = active_profile(&store).or_else(|| store.connections.first());
        let selected_id = selected.map(|profile| profile.id.clone());
        let profile = selected.cloned().unwrap_or_default();
        let fields = values(&profile)
            .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)));
        // Single-line inputs strip tabs and line breaks, which can be part of a password.
        let password = cx.new(|cx| {
            let mut password = TextareaState::new(window, cx)
                .rows(1)
                .default_value(profile.password.unwrap_or_default());
            password.toggle_masked(window, cx);
            password
        });
        let timeout = cx.new(|cx| {
            InputState::new(window, cx).default_value(store.query_timeout_minutes.to_string())
        });
        let mut subscriptions = Vec::with_capacity(fields.len() + 1);
        for field in &fields {
            subscriptions.push(cx.subscribe(field, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.invalidate(cx);
                }
            }));
        }
        subscriptions.push(cx.subscribe(&password, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.invalidate(cx);
            }
        }));
        Self {
            store,
            locked_id,
            selected_id,
            fields,
            password,
            timeout,
            _subscriptions: subscriptions,
            revision: 0,
            feedback: None,
            writing: false,
            pending_write,
            closed: false,
            dialog_id: None,
            on_change,
        }
    }

    fn locked(&self) -> bool {
        self.locked_id.is_some() && self.selected_id == self.locked_id
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.revision = self.revision.wrapping_add(1);
        self.feedback = None;
        cx.notify();
    }

    fn load(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let profile = self
            .store
            .connections
            .iter()
            .find(|profile| Some(&profile.id) == id.as_ref())
            .cloned()
            .unwrap_or_default();
        self.selected_id = id;
        for (field, value) in self.fields.iter().zip(values(&profile)) {
            field.update(cx, |field, cx| field.set_value(value, window, cx));
        }
        self.password.update(cx, |password, cx| {
            password.set_value(profile.password.unwrap_or_default(), window, cx);
        });
        self.invalidate(cx);
    }

    fn draft(&self, cx: &App) -> Result<Profile, String> {
        let [name, host, port, database, username] = self
            .fields
            .each_ref()
            .map(|field| field.read(cx).text().to_string());
        let port = port
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or("Enter a port between 1 and 65535.")?;
        Ok(Profile {
            id: self.selected_id.clone().unwrap_or_default(),
            name,
            host,
            port,
            database,
            username: Some(username),
            password: Some(self.password.read(cx).text().to_string()),
        })
    }

    fn report_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.feedback = Some(Feedback::Error(error));
        cx.notify();
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.writing || matches!(self.feedback, Some(Feedback::Testing)) {
            return;
        }
        let profile = self.draft(cx).and_then(|mut profile| {
            profile.validate_connection()?;
            Ok(profile)
        });
        let profile = match profile {
            Ok(profile) => profile,
            Err(error) => return self.report_error(error, cx),
        };
        let revision = self.revision;
        self.feedback = Some(Feedback::Testing);
        cx.notify();
        let task = smol::unblock(move || db::test(&profile));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if !this.closed && this.revision == revision {
                    this.feedback = Some(match result {
                        Ok(message) => Feedback::Connected(message),
                        Err(error) => Feedback::Error(error),
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.writing || self.locked() {
            return;
        }
        let profile = self.draft(cx).and_then(|mut profile| {
            self.store.validate(&mut profile)?;
            Ok(profile)
        });
        let profile = match profile {
            Ok(profile) => profile,
            Err(error) => {
                self.invalidate(cx);
                return self.report_error(error, cx);
            }
        };
        let mut store = self.store.clone();
        if let Some(saved) = store
            .connections
            .iter_mut()
            .find(|saved| saved.id == profile.id)
        {
            *saved = profile;
        } else {
            if active_profile(&store).is_none() {
                store.last_selected_id = Some(profile.id.clone());
            }
            store.connections.push(profile);
        }
        self.persist(store, Saved::Close, window, cx);
    }

    fn save_timeout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.writing {
            return;
        }
        let value = self.timeout.read(cx).text().to_string();
        let Some(minutes) = value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|value| (1..=MAX_TIMEOUT_MINUTES).contains(value))
        else {
            self.invalidate(cx);
            return self.report_error(format!("Enter 1–{MAX_TIMEOUT_MINUTES} minutes."), cx);
        };
        let mut store = self.store.clone();
        store.query_timeout_minutes = minutes;
        self.persist(store, Saved::Timeout, window, cx);
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.writing || self.locked() {
            return;
        }
        let Some(profile) = self
            .store
            .connections
            .iter()
            .find(|profile| Some(&profile.id) == self.selected_id.as_ref())
        else {
            return;
        };
        let question = SharedString::from(format!("Delete “{}”?", profile.name));
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let this = this.clone();
            dialog
                .confirm()
                .title(question.clone())
                .description("This removes the saved connection from this app.")
                .show_cancel(true)
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = this.update(cx, |this, cx| this.delete(window, cx));
                    true
                })
        });
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.writing || self.locked() {
            return;
        }
        let Some(id) = self.selected_id.as_ref() else {
            return;
        };
        let mut store = self.store.clone();
        store.connections.retain(|profile| &profile.id != id);
        if store.last_selected_id.as_ref() == Some(id) {
            store.last_selected_id = None;
        }
        self.persist(store, Saved::Reload, window, cx);
    }

    fn persist(&mut self, store: Store, saved: Saved, window: &mut Window, cx: &mut Context<Self>) {
        let active_changed = active_profile(&self.store) != active_profile(&store);
        self.writing = true;
        self.pending_write.set(true);
        self.invalidate(cx);
        let pending_write = self.pending_write.clone();
        let task = smol::unblock(move || store.save().map(|()| store));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            pending_write.set(false);
            let _ = this.update_in(cx, |this, window, cx| {
                this.writing = false;
                match result {
                    Ok(store) => {
                        this.store = store.clone();
                        match saved {
                            Saved::Close => this.cancel(window, cx),
                            Saved::Reload => {
                                let id = active_profile(&store)
                                    .or_else(|| store.connections.first())
                                    .map(|profile| profile.id.clone());
                                this.load(id, window, cx);
                            }
                            Saved::Timeout => {
                                this.feedback = Some(Feedback::Connected(format!(
                                    "Query timeout saved: {} minutes",
                                    store.query_timeout_minutes
                                )));
                                cx.notify();
                            }
                        }
                        (this.on_change)(store, active_changed, window, cx);
                    }
                    Err(error) => this.report_error(error, cx),
                }
            });
        })
        .detach();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.writing
            && let Some(id) = self.dialog_id
        {
            self.closed = true;
            window.close_dialog_by_id(id, cx);
        }
    }
}

impl Render for Manager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locked = self.locked();
        let disabled = locked || self.writing;
        let muted = cx.theme().muted_foreground;
        let (message, is_error) = match &self.feedback {
            Some(Feedback::Testing) => ("Testing…".to_string(), false),
            Some(Feedback::Connected(message)) => (message.clone(), false),
            Some(Feedback::Error(message)) => (message.clone(), true),
            None if self.writing => ("Saving changes…".to_string(), false),
            None if locked => (
                "End the active transaction before editing or deleting this connection."
                    .to_string(),
                false,
            ),
            None => (String::new(), false),
        };
        let profiles = self.store.connections.iter().map(|profile| {
            let id = profile.id.clone();
            Button::new(format!("saved-profile-{id}"))
                .label(profile.name.clone())
                .ghost()
                .selected(self.selected_id.as_ref() == Some(&id))
                .disabled(self.writing)
                .w_full()
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.writing && this.selected_id.as_ref() != Some(&id) {
                        this.load(Some(id.clone()), window, cx);
                    }
                }))
        });
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .items_start()
                    .gap_4()
                    .child(
                        v_flex()
                            .w(px(180.))
                            .flex_shrink_0()
                            .gap_2()
                            .child(div().text_sm().text_color(muted).child("Saved connections"))
                            .child(
                                v_flex()
                                    .id("saved-profiles")
                                    .max_h(px(210.))
                                    .overflow_y_scroll()
                                    .children(profiles)
                                    .when(self.store.connections.is_empty(), |this| {
                                        this.child(
                                            div()
                                                .text_sm()
                                                .text_color(muted)
                                                .child("No saved connections"),
                                        )
                                    }),
                            )
                            .child(
                                Button::new("new-profile")
                                    .label("New")
                                    .disabled(self.writing)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if !this.writing {
                                            this.load(None, window, cx);
                                            this.fields[0]
                                                .update(cx, |state, cx| state.focus(window, cx));
                                        }
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .children(self.fields.iter().zip(LABELS).map(|(field, label)| {
                                field_row(label).child(
                                    Input::new(field)
                                        .aria_label(label)
                                        .disabled(disabled)
                                        .flex_1()
                                        .min_w_0(),
                                )
                            }))
                            .child(
                                field_row("Password (optional)").child(
                                    Textarea::new(&self.password)
                                        .aria_label("Password (optional)")
                                        .role(Role::PasswordInput)
                                        .h(px(32.))
                                        .disabled(disabled)
                                        .flex_1()
                                        .min_w_0(),
                                ),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().child("Query timeout (minutes)"))
                    .child(
                        Input::new(&self.timeout)
                            .aria_label("Query timeout (minutes)")
                            .disabled(self.writing)
                            .w(px(90.)),
                    )
                    .child(
                        Button::new("save-timeout")
                            .label("Save Timeout")
                            .disabled(self.writing)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_timeout(window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .id("profile-feedback")
                    .text_sm()
                    .min_h(px(20.))
                    .max_h(px(72.))
                    .overflow_y_scroll()
                    .text_color(if is_error { cx.theme().danger } else { muted })
                    .child(message),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("delete-profile")
                            .label("Delete")
                            .danger()
                            .disabled(disabled || self.selected_id.is_none())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.confirm_delete(window, cx)),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("test-profile")
                            .label("Test")
                            .disabled(
                                self.writing || matches!(self.feedback, Some(Feedback::Testing)),
                            )
                            .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
                    )
                    .child(
                        Button::new("cancel-profiles")
                            .label("Cancel")
                            .disabled(self.writing)
                            .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))),
                    )
                    .child(
                        Button::new("save-profile")
                            .label("Save")
                            .primary()
                            .disabled(disabled)
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}

fn field_row(label: &'static str) -> gpui::Div {
    h_flex()
        .gap_2()
        .child(div().w(px(130.)).flex_shrink_0().text_sm().child(label))
}

fn active_profile(store: &Store) -> Option<&Profile> {
    let id = store.last_selected_id.as_ref()?;
    store.connections.iter().find(|profile| &profile.id == id)
}

fn values(profile: &Profile) -> [String; LABELS.len()] {
    [
        profile.name.clone(),
        profile.host.clone(),
        profile.port.to_string(),
        profile.database.clone(),
        profile.username.clone().unwrap_or_default(),
    ]
}
