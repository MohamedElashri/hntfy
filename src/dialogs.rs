use crate::{
    app::{App, TopicEdit},
    model::{
        Appearance, Attempt, Auth, DEFAULT_MESSAGE_BYTES, MAX_DRAFT_BYTES, PRIORITIES, Payload,
        Settings, Topic, normalize_server, topic_endpoint,
    },
    policies::{AlertRules, WatchSchedule},
    transport::PublishError,
    widgets::*,
    window::View,
};
use adw::prelude::*;
use anyhow::{Result, anyhow};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

mod about;
pub use about::About;

struct Form {
    dialog: adw::Dialog,
    content: gtk::Box,
    primary: gtk::Button,
    cancel: gtk::Button,
    error: gtk::Label,
    spinner: gtk::Spinner,
    busy: Cell<bool>,
    guards_close: bool,
    last_focus: glib::WeakRef<gtk::Widget>,
}

impl Form {
    fn new(
        parent: &adw::ApplicationWindow,
        title: &str,
        action: &str,
        width: i32,
        height: i32,
        guards_close: bool,
    ) -> Rc<Self> {
        let dialog = adw::Dialog::builder()
            .title(title)
            .content_width(width)
            .content_height(height.min((parent.height() - 48).max(320)))
            .can_close(!guards_close)
            .build();
        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        let cancel = gtk::Button::builder()
            .label("Cancel")
            .css_classes(["flat"])
            .build();
        let primary = gtk::Button::builder()
            .label(action)
            .css_classes(["suggested-action"])
            .build();
        let spinner = gtk::Spinner::builder()
            .visible(false)
            .valign(gtk::Align::Center)
            .build();
        header.pack_start(&cancel);
        header.pack_end(&primary);
        header.pack_end(&spinner);
        toolbar.add_top_bar(&header);
        let error = label("", &["error", "form-error"]);
        wrap(&error);
        error.set_visible(false);
        toolbar.add_top_bar(&error);
        let content = column(16);
        content.add_css_class("form-content");
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build();
        toolbar.set_content(Some(&scroll));
        dialog.set_child(Some(&toolbar));
        dialog.set_default_widget(Some(&primary));
        let form = Rc::new(Self {
            dialog,
            content,
            primary,
            cancel,
            error,
            spinner,
            busy: Cell::new(false),
            guards_close,
            last_focus: glib::WeakRef::new(),
        });
        let weak = Rc::downgrade(&form);
        form.cancel.connect_clicked(move |_| {
            if let Some(form) = weak.upgrade()
                && !form.busy.get()
            {
                form.dialog.close();
            }
        });
        let lifetime = RefCell::new(Some(form.clone()));
        form.dialog.connect_closed(move |_| {
            lifetime.take();
        });
        form
    }

    fn show(&self, parent: &adw::ApplicationWindow) {
        self.dialog.present(Some(parent));
    }

    fn begin(&self, can_stop: bool) {
        self.last_focus.set(self.dialog.focus().as_ref());
        self.busy.set(true);
        self.primary.grab_focus();
        self.primary.set_sensitive(false);
        self.content.set_sensitive(false);
        self.error.set_visible(false);
        self.cancel.set_sensitive(can_stop);
        self.cancel
            .set_label(if can_stop { "Stop waiting" } else { "Cancel" });
        self.dialog.set_can_close(false);
        self.spinner.set_visible(true);
        self.spinner.start();
    }

    fn error(&self, message: &str) {
        self.error.set_label(message);
        self.error.set_visible(true);
    }

    fn end(&self) {
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.busy.set(false);
        self.content.set_sensitive(true);
        self.primary.set_sensitive(true);
        self.cancel.set_sensitive(true);
        self.cancel.set_label("Cancel");
        self.dialog.set_can_close(!self.guards_close);
        if let Some(widget) = self.last_focus.upgrade() {
            widget.grab_focus();
        }
    }

    fn finish(&self, result: Result<()>) -> bool {
        self.end();
        if let Err(error) = result {
            self.error(&error.to_string());
            false
        } else {
            self.dialog.force_close();
            true
        }
    }
}

async fn confirm(
    parent: &adw::ApplicationWindow,
    heading: &str,
    body: &str,
    action: &str,
    destructive: bool,
) -> bool {
    let alert = adw::AlertDialog::new(Some(heading), Some(body));
    alert.add_responses(&[("cancel", "Cancel"), ("accept", action)]);
    alert.set_close_response("cancel");
    alert.set_default_response(Some("cancel"));
    alert.set_response_appearance(
        "accept",
        if destructive {
            adw::ResponseAppearance::Destructive
        } else {
            adw::ResponseAppearance::Suggested
        },
    );
    alert.choose_future(Some(parent)).await == "accept"
}

pub enum HistorySaveDecision {
    Retry,
    KeepRunning,
    Discard,
}

pub async fn history_save_failed(
    parent: &adw::ApplicationWindow,
    reason: &str,
) -> HistorySaveDecision {
    let alert = adw::AlertDialog::new(
        Some("Message history could not be saved"),
        Some(&format!(
            "Unsaved messages are still in memory.\n\n{reason}"
        )),
    );
    alert.add_responses(&[
        ("keep", "Keep Running"),
        ("discard", "Quit Without Saving"),
        ("retry", "Retry Save"),
    ]);
    alert.set_close_response("keep");
    alert.set_default_response(Some("retry"));
    alert.set_response_appearance("retry", adw::ResponseAppearance::Suggested);
    alert.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
    match alert.choose_future(Some(parent)).await.as_str() {
        "retry" => HistorySaveDecision::Retry,
        "discard" => HistorySaveDecision::Discard,
        _ => HistorySaveDecision::KeepRunning,
    }
}

mod servers;
pub(crate) use servers::servers;

fn append_alert_rules(parent: &gtk::Box, current: &AlertRules) -> AlertFields {
    let (start, end) = current
        .quiet_hours
        .as_ref()
        .map_or_else(Default::default, |hours| hours.labels());
    let fields = AlertFields {
        inbox_tags: adw::EntryRow::builder()
            .title("Inbox-only tags")
            .text(current.inbox_tags.join(", "))
            .build(),
        start: adw::EntryRow::builder()
            .title("Quiet hours start (HH:MM)")
            .text(start)
            .build(),
        end: adw::EntryRow::builder()
            .title("Quiet hours end (HH:MM)")
            .text(end)
            .build(),
    };
    let section = adw::ExpanderRow::builder()
        .title("Notification rules")
        .subtitle("Comma-separated tags and optional local quiet hours")
        .build();
    section.add_row(&fields.inbox_tags);
    section.add_row(&fields.start);
    section.add_row(&fields.end);
    group(parent, "", &[section.upcast_ref()]);
    fields
}

struct AlertFields {
    inbox_tags: adw::EntryRow,
    start: adw::EntryRow,
    end: adw::EntryRow,
}

impl AlertFields {
    fn value(&self) -> Result<AlertRules> {
        AlertRules::parse(
            &self.inbox_tags.text(),
            &self.start.text(),
            &self.end.text(),
        )
    }
}

fn append_heartbeat(parent: &gtk::Box, current: Option<&WatchSchedule>) -> WatchFields {
    let fields = WatchFields {
        due: adw::EntryRow::builder()
            .title("Daily deadline (HH:MM)")
            .text(current.map_or_else(String::new, WatchSchedule::time_label))
            .build(),
        grace: adw::SpinRow::with_range(0.0, 720.0, 1.0),
        tag: adw::EntryRow::builder()
            .title("Required tag (optional)")
            .text(current.map_or("", |watch| &watch.tag))
            .build(),
    };
    fields.grace.set_title("Grace period (minutes)");
    fields
        .grace
        .set_value(f64::from(current.map_or(15, |watch| watch.grace)));
    let section = adw::ExpanderRow::builder()
        .title("Heartbeat watch")
        .subtitle("Daily check-in using local time. Clear the deadline to turn it off.")
        .build();
    section.add_row(&fields.due);
    section.add_row(&fields.grace);
    section.add_row(&fields.tag);
    group(parent, "", &[section.upcast_ref()]);
    fields
}

struct WatchFields {
    due: adw::EntryRow,
    grace: adw::SpinRow,
    tag: adw::EntryRow,
}

impl WatchFields {
    fn value(&self) -> Result<Option<WatchSchedule>> {
        WatchSchedule::parse(
            &self.due.text(),
            self.grace.value() as u16,
            &self.tag.text(),
        )
    }
}

const SAVED_PROFILE: u32 = 3;
const AUTH_NAMES: [&str; 4] = [
    "Public topic",
    "Access token",
    "Username and password",
    "Saved server profile",
];

struct TopicFields {
    previous: Option<Topic>,
    server: adw::EntryRow,
    topic: adw::EntryRow,
    upgrade: Option<adw::SwitchRow>,
    name: adw::EntryRow,
    auth: adw::ComboRow,
    username: adw::EntryRow,
    secret: adw::PasswordEntryRow,
    access: adw::ExpanderRow,
    import: adw::SwitchRow,
    mute: adw::SwitchRow,
    preview: adw::SwitchRow,
    priority: adw::ComboRow,
    credential_notice: gtk::Label,
    manual_server: RefCell<String>,
    setting_server: Cell<bool>,
    credential_server: RefCell<Option<String>>,
    profile_server: RefCell<Option<String>>,
}

impl TopicFields {
    fn auth(&self) -> Auth {
        match self.auth.selected() {
            1 => Auth::Token,
            2 => Auth::Basic,
            _ => Auth::None,
        }
    }

    fn effective_server(&self) -> Option<String> {
        if let Some(topic) = &self.previous {
            if self.upgrade.as_ref().is_some_and(|row| row.is_active())
                && topic.server.starts_with("http://")
            {
                normalize_server(&format!("https://{}", &topic.server[7..])).ok()
            } else {
                Some(topic.server.clone())
            }
        } else {
            topic_endpoint(&self.manual_server.borrow(), &self.topic.text())
                .ok()
                .map(|(server, _)| server)
        }
    }

    fn check_credential_server(&self) {
        if self.auth.selected() == SAVED_PROFILE
            && self.profile_server.borrow().as_ref().is_some_and(|server| {
                normalize_server(&self.server.text()).as_ref().ok() != Some(server)
            })
        {
            self.auth.set_selected(0);
            self.credential_notice
                .set_label("Saved profile cleared because the server changed.");
            self.credential_notice.set_visible(true);
        }
        if !self.secret.text().is_empty()
            && *self.credential_server.borrow() != self.effective_server()
        {
            self.secret.set_text("");
            if self.previous.is_none() {
                self.username.set_text("");
            }
            self.credential_notice
                .set_label("Credentials cleared because the server changed.");
            self.credential_notice.set_visible(true);
        }
    }

    fn update_auth(&self) {
        let mode = self.auth();
        self.username.set_visible(mode == Auth::Basic);
        self.secret.set_visible(mode != Auth::None);
        let field = if mode == Auth::Basic {
            "Password"
        } else {
            "Access token"
        };
        let saved = self
            .previous
            .as_ref()
            .is_some_and(|topic| topic.auth == mode && topic.credential_id.is_some());
        self.secret.set_title(&if saved {
            format!("{field} (leave empty to keep)")
        } else {
            field.to_owned()
        });
        self.access
            .set_subtitle(AUTH_NAMES[self.auth.selected().min(SAVED_PROFILE) as usize]);
    }

    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.server.connect_changed(move |entry| {
            if let Some(fields) = weak.upgrade()
                && !fields.setting_server.get()
            {
                fields.manual_server.replace(entry.text().to_string());
                fields.check_credential_server();
            }
        });
        if let Some(upgrade) = &self.upgrade {
            let weak = Rc::downgrade(self);
            upgrade.connect_active_notify(move |_| {
                if let Some(fields) = weak.upgrade() {
                    fields.check_credential_server();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.secret.connect_changed(move |entry| {
            if let Some(fields) = weak.upgrade() {
                let nonempty = !entry.text().is_empty();
                fields
                    .credential_server
                    .replace(nonempty.then(|| fields.effective_server()).flatten());
                if nonempty {
                    fields.credential_notice.set_visible(false);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.topic.connect_changed(move |entry| {
            if let Some(fields) = weak.upgrade() {
                let derived = entry
                    .text()
                    .contains("://")
                    .then(|| fields.effective_server())
                    .flatten();
                fields.setting_server.set(true);
                fields
                    .server
                    .set_text(derived.as_deref().unwrap_or(&fields.manual_server.borrow()));
                fields.server.set_editable(derived.is_none());
                fields.setting_server.set(false);
                fields.check_credential_server();
            }
        });
        let weak = Rc::downgrade(self);
        self.auth.connect_selected_notify(move |_| {
            if let Some(fields) = weak.upgrade() {
                let profile_server = (fields.auth.selected() == SAVED_PROFILE)
                    .then(|| normalize_server(&fields.server.text()).ok())
                    .flatten();
                fields.profile_server.replace(profile_server);
                fields.secret.set_text("");
                if fields.auth() != Auth::None
                    && let Some(upgrade) = &fields.upgrade
                {
                    upgrade.set_active(true);
                }
                fields.update_auth();
            }
        });
    }

    fn values(&self, alerts: AlertRules, heartbeat: Option<WatchSchedule>) -> TopicEdit {
        TopicEdit {
            alerts,
            heartbeat,
            server: self.server.text().into(),
            topic: self.topic.text().into(),
            name: self.name.text().into(),
            auth: self.auth(),
            use_server_profile: self.auth.selected() == SAVED_PROFILE,
            upgrade: self
                .upgrade
                .as_ref()
                .is_some_and(|upgrade| upgrade.is_active()),
            username: self.username.text().into(),
            secret: self.secret.text().into(),
            credential_server: self.credential_server.borrow().clone(),
            import_cache: self.import.is_active(),
            muted: self.mute.is_active(),
            preview: self.preview.is_active(),
            priority: self.priority.selected() as u8 + 1,
        }
    }
}

pub fn topic(app: &Rc<App>, view: &View, previous: Option<Topic>, suggested_server: Option<&str>) {
    let editing = previous.is_some();
    let form = Form::new(
        &view.window,
        if editing {
            "Topic settings"
        } else {
            "Add topic"
        },
        if editing { "Save" } else { "Subscribe" },
        480,
        if editing { 560 } else { 445 },
        false,
    );
    let old = previous.as_ref();
    let server = old.map_or_else(
        || {
            suggested_server.map_or_else(
                || app.profile.state().settings.default_server.clone(),
                str::to_owned,
            )
        },
        |topic| topic.server.clone(),
    );
    let use_saved = old.map_or_else(
        || {
            app.profile
                .state()
                .servers
                .iter()
                .any(|profile| profile.server == server)
        },
        |topic| topic.server_profile_id.is_some(),
    );
    let auth = if use_saved {
        SAVED_PROFILE
    } else {
        old.map_or(Auth::None, |topic| topic.auth) as u32
    };
    let profile_server = use_saved.then(|| server.clone());
    let row = |title: &str, text: &str| {
        adw::EntryRow::builder()
            .title(title)
            .text(text)
            .activates_default(true)
            .build()
    };
    let upgrade = old
        .filter(|topic| topic.server.starts_with("http://"))
        .map(|topic| {
            adw::SwitchRow::builder()
                .title("Switch this server to HTTPS")
                .subtitle("Keep your topic and local message history.")
                .active(topic.auth != Auth::None)
                .build()
        });
    let fields = Rc::new(TopicFields {
        previous: previous.clone(),
        server: row("Server URL", &server),
        topic: row(
            "Topic name or full URL",
            old.map_or("", |topic| &topic.topic),
        ),
        upgrade,
        name: row("Display name", old.map_or("", |topic| &topic.name)),
        auth: combo("Method", &AUTH_NAMES, auth),
        username: row("Username", old.map_or("", |topic| &topic.username)),
        secret: adw::PasswordEntryRow::builder()
            .title("Access token")
            .activates_default(true)
            .build(),
        access: adw::ExpanderRow::builder()
            .title("Authentication")
            .expanded(editing && auth != Auth::None as u32)
            .build(),
        import: adw::SwitchRow::builder()
            .title("Import cached messages")
            .subtitle("Add earlier messages without sending desktop alerts.")
            .build(),
        mute: adw::SwitchRow::builder()
            .title("Mute this topic")
            .subtitle("Keep receiving messages in your inbox.")
            .active(old.is_some_and(|topic| topic.muted))
            .build(),
        preview: adw::SwitchRow::builder()
            .title("Show message previews")
            .subtitle("Include the topic, server, message, and links in notifications.")
            .active(old.is_none_or(|topic| topic.preview))
            .build(),
        priority: combo(
            "Minimum priority",
            &PRIORITIES,
            old.map_or(0, |topic| topic.priority.clamp(1, 5) as u32 - 1),
        ),
        credential_notice: label(
            "Credentials cleared because the server changed.",
            &["caption", "dim-label"],
        ),
        manual_server: RefCell::new(server),
        setting_server: Cell::new(false),
        credential_server: RefCell::new(None),
        profile_server: RefCell::new(profile_server),
    });
    fields.credential_notice.set_visible(false);
    wrap(&fields.credential_notice);
    fields.access.add_row(&fields.auth);
    fields.access.add_row(&fields.username);
    fields.access.add_row(&fields.secret);
    if let Some(old) = &previous {
        let destination = adw::ActionRow::builder()
            .title(&old.topic)
            .subtitle(&old.server)
            .use_markup(false)
            .build();
        let mut rows = vec![destination.upcast_ref()];
        if let Some(upgrade) = &fields.upgrade {
            rows.push(upgrade.upcast_ref());
        }
        rows.extend([
            fields.name.upcast_ref::<gtk::Widget>(),
            fields.access.upcast_ref(),
        ]);
        group(&form.content, "", &rows);
        form.content.append(&fields.credential_notice);
        group(
            &form.content,
            "Desktop notifications",
            &[
                fields.mute.upcast_ref(),
                fields.preview.upcast_ref(),
                fields.priority.upcast_ref(),
            ],
        );
    } else {
        group(
            &form.content,
            "",
            &[fields.topic.upcast_ref(), fields.server.upcast_ref()],
        );
        let options = adw::ExpanderRow::builder()
            .title("Topic options")
            .subtitle("Display name, history, and alerts")
            .build();
        for row in [
            fields.name.upcast_ref::<gtk::Widget>(),
            fields.import.upcast_ref(),
            fields.mute.upcast_ref(),
            fields.preview.upcast_ref(),
            fields.priority.upcast_ref(),
        ] {
            options.add_row(row);
        }
        group(
            &form.content,
            "",
            &[fields.access.upcast_ref(), options.upcast_ref()],
        );
        form.content.append(&fields.credential_notice);
    }
    let default_alerts = AlertRules::default();
    let alert_fields = append_alert_rules(
        &form.content,
        old.map_or(&default_alerts, |topic| &topic.alerts),
    );
    let watch = append_heartbeat(
        &form.content,
        old.and_then(|topic| topic.heartbeat.as_ref().map(|watch| &watch.schedule)),
    );
    fields.connect();
    fields.update_auth();
    if let Some(existing) = previous {
        let remove = gtk::Button::builder()
            .label("Remove topic")
            .halign(gtk::Align::Start)
            .css_classes(["destructive-action", "flat"])
            .build();
        let weak_form = Rc::downgrade(&form);
        let weak = Rc::downgrade(app);
        let parent = view.window.downgrade();
        remove.connect_clicked(move |_| {
            let (Some(form), Some(app), Some(parent)) =
                (weak_form.upgrade(), weak.upgrade(), parent.upgrade())
            else {
                return;
            };
            if form.busy.get() {
                return;
            }
            let topic = existing.clone();
            glib::spawn_future_local(async move {
                if !confirm(
                    &parent,
                    &format!("Remove {}?", topic.label()),
                    "This removes the subscription, its message history, and its local recovery copies from Hntfy.",
                    "Remove",
                    true,
                )
                .await
                {
                    return;
                }
                if form.busy.get() {
                    return;
                }
                submit(&app, &form, false, {
                    let app = app.clone();
                    async move { app.remove_topic(&topic).await }
                });
            });
        });
        form.content.append(&remove);
    }
    let weak_form = Rc::downgrade(&form);
    let weak = Rc::downgrade(app);
    let controls = fields.clone();
    form.primary.connect_clicked(move |_| {
        let (Some(form), Some(app)) = (weak_form.upgrade(), weak.upgrade()) else {
            return;
        };
        let values = match alert_fields
            .value()
            .and_then(|alerts| watch.value().map(|watch| controls.values(alerts, watch)))
        {
            Ok(values) => values,
            Err(error) => {
                form.error(&error.to_string());
                return;
            }
        };
        let previous = controls.previous.clone();
        submit(&app, &form, false, {
            let app = app.clone();
            async move { app.save_topic(previous, values).await }
        });
    });
    form.show(&view.window);
    if editing {
        fields.name.grab_focus();
    } else {
        fields.topic.grab_focus();
    }
}

fn submit(
    app: &Rc<App>,
    form: &Rc<Form>,
    can_stop: bool,
    operation: impl std::future::Future<Output = Result<()>> + 'static,
) {
    if form.busy.get() {
        return;
    }
    form.begin(can_stop);
    let pending_form = form.clone();
    if !app.run_operation(async move { pending_form.finish(operation.await) }) {
        form.finish(Err(anyhow!("Hntfy is preparing to quit.")));
    }
}

pub fn preferences(app: &Rc<App>, view: &View) {
    let form = Form::new(&view.window, "Preferences", "Save", 480, 480, false);
    let settings = app.profile.state().settings.clone();
    let default_server = adw::EntryRow::builder()
        .title("Default server URL")
        .text(&settings.default_server)
        .activates_default(true)
        .build();
    let subscriptions = adw::PreferencesGroup::builder()
        .title("Subscriptions")
        .description("Used for new topics. Clear the field to use ntfy.sh.")
        .build();
    subscriptions.add(&default_server);
    form.content.append(&subscriptions);
    let appearance = combo(
        "Appearance",
        &Appearance::OPTIONS.map(Appearance::label),
        settings.appearance as u32,
    );
    let quiet = adw::SwitchRow::builder()
        .title("Do Not Disturb")
        .subtitle("Pause desktop alerts for all topics.")
        .active(settings.quiet)
        .build();
    let background = adw::SwitchRow::builder()
        .title("Keep running after closing")
        .subtitle("Receive notifications while the main window is closed.")
        .active(settings.background)
        .build();
    group(
        &form.content,
        "Notifications",
        &[quiet.upcast_ref(), background.upcast_ref()],
    );
    let test = text_button(
        "preferences-system-notifications-symbolic",
        "Send test notification",
        Some("app.test-notification"),
    );
    test.set_halign(gtk::Align::Start);
    form.content.append(&test);
    group(&form.content, "Display", &[appearance.upcast_ref()]);
    let weak = Rc::downgrade(app);
    let weak_form = Rc::downgrade(&form);
    form.primary.connect_clicked(move |_| {
        let (Some(form), Some(app)) = (weak_form.upgrade(), weak.upgrade()) else {
            return;
        };
        let settings = Settings {
            default_server: default_server.text().into(),
            quiet: quiet.is_active(),
            background: background.is_active(),
            appearance: Appearance::OPTIONS
                .get(appearance.selected() as usize)
                .copied()
                .unwrap_or_default(),
        };
        submit(&app, &form, false, {
            let app = app.clone();
            async move { app.save_settings(settings).await }
        });
    });
    form.show(&view.window);
}

pub struct Composer {
    form: Rc<Form>,
    app: Weak<App>,
    parent: glib::WeakRef<adw::ApplicationWindow>,
    targets: Vec<Topic>,
    topic: adw::ComboRow,
    destination: gtk::Label,
    title: adw::EntryRow,
    priority: adw::ComboRow,
    tags: adw::EntryRow,
    message: gtk::TextView,
    size: gtk::Label,
    dirty: Cell<bool>,
    confirming: Cell<bool>,
    preedit: Cell<bool>,
    uncertain: RefCell<Vec<Attempt>>,
}

pub fn publish(app: &Rc<App>, view: &View) {
    let current = app.composer.borrow().clone();
    if let Some(composer) = current {
        composer.form.show(&view.window);
        return;
    }
    let targets: Vec<_> = app
        .profile
        .state()
        .subscriptions
        .iter()
        .map(|sub| sub.config.clone())
        .collect();
    if targets.is_empty() {
        topic(app, view, None, None);
        return;
    }
    let form = Form::new(&view.window, "Publish message", "Send", 520, 490, true);
    let selected_id = view.selected_id();
    let initial = targets
        .iter()
        .position(|topic| Some(&topic.id) == selected_id.as_ref())
        .map(|index| index + 1)
        .unwrap_or(usize::from(targets.len() == 1));
    let choices: Vec<_> = std::iter::once("Choose a topic…".into())
        .chain(targets.iter().map(|topic| {
            if topic.name.is_empty() {
                format!("{} · {}", topic.topic, topic.server)
            } else {
                format!("{} · {} · {}", topic.topic, topic.server, topic.name)
            }
        }))
        .collect();
    let topic = combo(
        "Send to",
        &choices.iter().map(String::as_str).collect::<Vec<_>>(),
        initial as u32,
    );
    let destination = label("", &["caption", "dim-label"]);
    destination.set_selectable(true);
    wrap(&destination);
    let target = column(5);
    group(&target, "", &[topic.upcast_ref()]);
    target.append(&destination);
    form.content.append(&target);
    let title = adw::EntryRow::builder().title("Title (optional)").build();
    group(&form.content, "", &[title.upcast_ref()]);
    let message = gtk::TextView::builder()
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(10)
        .bottom_margin(10)
        .left_margin(12)
        .right_margin(12)
        .accepts_tab(false)
        .build();
    message.update_property(&[gtk::accessible::Property::Label("Message")]);
    let message_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(if view.window.height() <= 490 { 96 } else { 132 })
        .max_content_height(185)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&message)
        .css_classes(["message-input"])
        .build();
    let body = column(7);
    let body_header = row(8);
    let heading = label("Message", &["heading"]);
    heading.set_hexpand(true);
    let size = label("", &["caption", "dim-label"]);
    size.set_xalign(1.0);
    wrap(&size);
    body_header.append(&heading);
    body_header.append(&size);
    body.append(&body_header);
    body.append(&message_scroll);
    form.content.append(&body);
    let priority = combo("Priority", &PRIORITIES, 2);
    let tags = adw::EntryRow::builder()
        .title("Tags (comma-separated)")
        .build();
    let options = adw::ExpanderRow::builder()
        .title("Delivery options")
        .subtitle("Priority and tags")
        .build();
    options.add_row(&priority);
    options.add_row(&tags);
    group(&form.content, "", &[options.upcast_ref()]);
    let composer = Rc::new(Composer {
        form,
        app: Rc::downgrade(app),
        parent: view.window.downgrade(),
        targets,
        topic,
        destination,
        title,
        priority,
        tags,
        message,
        size,
        dirty: Cell::new(false),
        confirming: Cell::new(false),
        preedit: Cell::new(false),
        uncertain: RefCell::default(),
    });
    app.composer.replace(Some(composer.clone()));
    composer.connect();
    composer.refresh();
    composer.form.show(&view.window);
    if initial == 0 {
        composer.topic.grab_focus();
    } else {
        composer.message.grab_focus();
    }
}

impl Composer {
    fn target(&self) -> Option<&Topic> {
        self.targets
            .get(self.topic.selected().checked_sub(1)? as usize)
    }

    fn draft(&self) -> Option<(glib::GString, glib::GString, glib::GString)> {
        let buffer = self.message.buffer();
        if buffer.char_count() as usize > MAX_DRAFT_BYTES {
            return None;
        }
        let body = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let title = self.title.text();
        let tags = self.tags.text();
        (title.len() + body.len() + tags.len() <= MAX_DRAFT_BYTES).then_some((title, body, tags))
    }

    fn attempt(&self) -> Result<Attempt> {
        let topic = self
            .target()
            .ok_or_else(|| anyhow!("Choose a topic to send to."))?;
        let (title, body, tags) = self
            .draft()
            .ok_or_else(|| anyhow!("Message, title, and tags exceed the 64 KiB draft limit."))?;
        Ok(Attempt::new(
            topic,
            Payload::from_draft(&title, &body, self.priority.selected() as u8 + 1, &tags)?,
        ))
    }

    fn refresh(&self) {
        let draft = self.draft();
        let uncertain = self.uncertain.borrow();
        let retry = match (self.target(), draft.as_ref()) {
            (Some(topic), Some((title, body, tags))) if !uncertain.is_empty() => {
                Payload::from_draft(title, body, self.priority.selected() as u8 + 1, tags)
                    .is_ok_and(|payload| uncertain.contains(&Attempt::new(topic, payload)))
            }
            _ => false,
        };
        self.form
            .primary
            .set_label(if retry { "Retry…" } else { "Send" });
        self.form.primary.set_sensitive(
            !self.form.busy.get()
                && !self.confirming.get()
                && self.target().is_some()
                && draft.is_some(),
        );
        if let Some(topic) = self.target() {
            self.destination.set_label(&topic.endpoint());
        }
        self.destination.set_visible(self.target().is_some());
        match draft {
            None => {
                self.size
                    .set_label("Message, title, and tags exceed the 64 KiB draft limit");
                self.size.set_css_classes(&["caption", "error"]);
            }
            Some((_, body, _)) => {
                let count = body.len();
                if count > DEFAULT_MESSAGE_BYTES {
                    self.size.set_label(&format!(
                        "{count} bytes · exceeds the default 4 KiB server limit"
                    ));
                    self.size.set_css_classes(&["caption", "warning"]);
                } else {
                    self.size.set_label(&format!("{count} bytes"));
                    self.size.set_css_classes(&["caption", "dim-label"]);
                }
            }
        }
    }

    fn edited(&self) {
        self.dirty.set(true);
        self.refresh();
    }

    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.topic.connect_selected_notify(move |_| {
            if let Some(composer) = weak.upgrade() {
                composer.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.message.buffer().connect_changed(move |_| {
            if let Some(composer) = weak.upgrade() {
                composer.edited();
            }
        });
        let weak = Rc::downgrade(self);
        self.title.connect_changed(move |_| {
            if let Some(composer) = weak.upgrade() {
                composer.edited();
            }
        });
        let weak = Rc::downgrade(self);
        self.tags.connect_changed(move |_| {
            if let Some(composer) = weak.upgrade() {
                composer.edited();
            }
        });
        let weak = Rc::downgrade(self);
        self.priority.connect_selected_notify(move |_| {
            if let Some(composer) = weak.upgrade() {
                composer.edited();
            }
        });
        let weak = Rc::downgrade(self);
        self.message.connect_preedit_changed(move |_, text| {
            if let Some(composer) = weak.upgrade() {
                composer.preedit.set(!text.is_empty());
            }
        });
        let weak = Rc::downgrade(self);
        self.form.primary.connect_clicked(move |_| {
            if let Some(composer) = weak.upgrade() {
                glib::spawn_future_local(async move { composer.send().await });
            }
        });
        self.form
            .primary
            .set_tooltip_text(Some("Send message (Ctrl+Enter)"));
        let keys = gtk::EventControllerKey::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if let Some(composer) = weak.upgrade()
                && !composer.preedit.get()
                && modifiers & gtk::accelerator_get_default_mod_mask()
                    == gtk::gdk::ModifierType::CONTROL_MASK
                && matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter)
            {
                if composer.form.primary.is_sensitive() {
                    composer.form.primary.emit_clicked();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        if let Some(child) = self.form.dialog.child() {
            child.add_controller(keys);
        }
        let weak = Rc::downgrade(self);
        self.form.dialog.connect_close_attempt(move |_| {
            if let Some(composer) = weak.upgrade() {
                glib::spawn_future_local(async move {
                    composer.ask_close().await;
                });
            }
        });
        let weak = Rc::downgrade(self);
        self.form.cancel.connect_clicked(move |button| {
            if let Some(composer) = weak.upgrade()
                && composer.form.busy.get()
                && let Some(app) = composer.app.upgrade()
            {
                button.set_sensitive(false);
                app.stop_waiting();
            }
        });
        let app = self.app.clone();
        let weak = Rc::downgrade(self);
        self.form.dialog.connect_closed(move |_| {
            if let (Some(app), Some(composer)) = (app.upgrade(), weak.upgrade()) {
                composer.detach(&app);
            }
        });
    }

    fn detach(self: &Rc<Self>, app: &App) {
        let is_current = app
            .composer
            .borrow()
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, self));
        if is_current {
            app.composer.take();
        }
    }

    pub async fn ask_close(self: &Rc<Self>) -> bool {
        if self.form.busy.get() || self.confirming.replace(true) {
            return false;
        }
        let discard = if self.dirty.get() {
            match self.parent.upgrade() {
                Some(parent) => {
                    confirm(
                        &parent,
                        "Discard this draft?",
                        "Your message will be lost.",
                        "Discard",
                        true,
                    )
                    .await
                }
                None => true,
            }
        } else {
            true
        };
        self.confirming.set(false);
        if discard {
            if let Some(app) = self.app.upgrade() {
                self.detach(&app);
            }
            self.form.dialog.force_close();
        }
        discard
    }

    async fn send(self: Rc<Self>) {
        if self.form.busy.get() || self.confirming.get() || !self.form.primary.is_sensitive() {
            return;
        }
        let attempt = match self.attempt() {
            Ok(attempt) => attempt,
            Err(err) => {
                self.form.error(&err.to_string());
                return;
            }
        };
        let retry = self.uncertain.borrow().contains(&attempt);
        if retry {
            let Some(parent) = self.parent.upgrade() else {
                return;
            };
            self.confirming.set(true);
            self.refresh();
            let accepted = confirm(&parent, "Send again?", &format!("The previous attempt may already have reached {}. Sending again can create a duplicate.", attempt.endpoint), "Send again", false).await;
            self.confirming.set(false);
            self.refresh();
            if !accepted {
                return;
            }
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        self.form.begin(true);
        let composer = self.clone();
        let task_app = app.clone();
        if !app.run_operation(async move {
            let result = match task_app.publish(&attempt).await {
                Ok(()) => {
                    composer.dirty.set(false);
                    task_app.toast("Message sent");
                    composer.detach(&task_app);
                    Ok(())
                }
                Err(error @ PublishError::Unknown(_)) => {
                    let message = format!("{error}\nAttempted recipient: {}", attempt.endpoint);
                    if !composer.uncertain.borrow().contains(&attempt) {
                        composer.uncertain.borrow_mut().push(attempt);
                    }
                    Err(anyhow!(message))
                }
                Err(error) => Err(error.into()),
            };
            let saved = composer.form.finish(result);
            if !saved {
                composer.refresh();
            }
            saved
        }) {
            self.form
                .finish(Err(anyhow!("Hntfy is preparing to quit.")));
            self.refresh();
        }
    }
}
