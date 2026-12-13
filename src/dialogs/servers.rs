use super::{AlertFields, Form, append_alert_rules, confirm, label, submit, topic, wrap};
use crate::{
    app::App,
    model::{ServerProfile, Topic, validate_topic},
    policies::AlertRules,
    servers::{ServerEdit, SubscriptionExport},
    subscriptions::{Health, Status},
    transport::{SubscriptionClient, Target, TrustCache},
    window::View,
};
use adw::prelude::*;
use anyhow::{Result, anyhow};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::Duration,
};

#[derive(Default)]
struct ServerStatus {
    topics: usize,
    connected: usize,
    connecting: usize,
    retrying: usize,
    errors: usize,
    last_connected: Option<i64>,
    last_failure: Option<(i64, String)>,
    recovered: Option<usize>,
    incomplete: bool,
}

impl ServerStatus {
    fn add(&mut self, health: Option<Health>) {
        self.topics += 1;
        if let Some(health) = health {
            match health.status {
                Status::Online => self.connected += 1,
                Status::Connecting => self.connecting += 1,
                Status::Retrying(..) => self.retrying += 1,
                Status::Error(_) => self.errors += 1,
                Status::Offline => (),
            }
            self.last_connected = self.last_connected.max(health.last_connected);
            if health.recovery.summary().is_some() {
                self.recovered = Some(
                    self.recovered
                        .unwrap_or_default()
                        .saturating_add(health.recovery.messages),
                );
                self.incomplete |= health.recovery.incomplete;
            }
            if let Some(failure) = health.last_failure
                && self
                    .last_failure
                    .as_ref()
                    .is_none_or(|(time, _)| failure.0 >= *time)
            {
                self.last_failure = Some(failure);
            }
        }
    }

    fn summary(&self) -> String {
        if self.topics == 0 {
            return "No subscriptions".into();
        }
        let offline = self.topics - self.connected - self.connecting - self.retrying - self.errors;
        let mut states = [
            ("connected", self.connected),
            ("connecting", self.connecting),
            ("retrying", self.retrying),
            ("failed", self.errors),
            ("offline", offline),
        ]
        .into_iter()
        .filter(|(_, count)| *count != 0)
        .map(|(state, count)| format!("{count} {state}"))
        .collect::<Vec<_>>()
        .join(" · ");
        if let Some(time) = self.last_connected
            && let Ok(time) =
                glib::DateTime::from_unix_local(time).and_then(|date| date.format("%x %X"))
        {
            states.push_str(&format!("\nLast connected {time}"));
        }
        if let Some(count) = self.recovered {
            states.push_str(&format!("\nRecovered {count} after reconnecting"));
            if self.incomplete {
                states.push_str(" · recovery may be incomplete");
            }
        }
        if let Some((_, reason)) = &self.last_failure {
            states.push_str(&format!("\nLast error · {reason}"));
        }
        states
    }
}

struct ServerRow {
    profile: Option<ServerProfile>,
    row: adw::ActionRow,
    reconnect: gtk::Button,
}

type ServerRows = BTreeMap<String, ServerRow>;

fn refresh(app: &Rc<App>, view: &Rc<View>, list: &gtk::ListBox, rows: &mut ServerRows) {
    let (profiles, mut status) = {
        let state = app.profile.state();
        let mut status = BTreeMap::<String, ServerStatus>::new();
        for server in &state.servers {
            status.entry(server.server.clone()).or_default();
        }
        for sub in &state.subscriptions {
            status
                .entry(sub.config.server.clone())
                .or_default()
                .add(app.subscriptions.health(&sub.config.id));
        }
        (state.servers.clone(), status)
    };
    list.set_visible(!status.is_empty());
    let changed = status.len() != rows.len()
        || status.keys().any(|url| {
            rows.get(url).is_none_or(|row| {
                row.profile.as_ref() != profiles.iter().find(|profile| &profile.server == url)
            })
        });
    if changed {
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        rows.clear();
        for url in status.keys() {
            let profile = profiles
                .iter()
                .find(|profile| &profile.server == url)
                .cloned();
            let row = adw::ActionRow::builder()
                .title(
                    profile
                        .as_ref()
                        .map_or(url.as_str(), |profile| &profile.name),
                )
                .use_markup(false)
                .build();
            let edit = gtk::Button::builder()
                .label(if profile.is_some() {
                    "Edit"
                } else {
                    "Save profile"
                })
                .tooltip_text("Edit server profile")
                .valign(gtk::Align::Center)
                .build();
            let add = gtk::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text("Add topic on this server")
                .valign(gtk::Align::Center)
                .build();
            let weak_app = Rc::downgrade(app);
            let weak_view = Rc::downgrade(view);
            let server = url.clone();
            add.connect_clicked(move |_| {
                if let (Some(app), Some(view)) = (weak_app.upgrade(), weak_view.upgrade()) {
                    topic(&app, &view, None, Some(&server));
                }
            });
            let weak_app = Rc::downgrade(app);
            let parent = view.window.downgrade();
            let server = url.clone();
            let edit_profile = profile.clone();
            edit.connect_clicked(move |_| {
                if let (Some(app), Some(parent)) = (weak_app.upgrade(), parent.upgrade()) {
                    server_editor(&app, &parent, edit_profile.clone(), &server);
                }
            });
            let reconnect = gtk::Button::builder()
                .icon_name("view-refresh-symbolic")
                .tooltip_text("Reconnect this server’s topics")
                .valign(gtk::Align::Center)
                .build();
            let weak_app = Rc::downgrade(app);
            let server = url.clone();
            reconnect.connect_clicked(move |_| {
                if let Some(app) = weak_app.upgrade() {
                    app.reconnect_server(&server);
                }
            });
            row.add_suffix(&reconnect);
            row.add_suffix(&add);
            row.add_suffix(&edit);
            list.append(&row);
            rows.insert(
                url.clone(),
                ServerRow {
                    profile,
                    row,
                    reconnect,
                },
            );
        }
    }
    for (
        url,
        ServerRow {
            profile,
            row,
            reconnect,
        },
    ) in rows
    {
        if let Some(status) = status.remove(url) {
            reconnect.set_visible(status.topics != 0);
            let summary = status.summary();
            let text = if profile.is_some() {
                format!("{url}\n{summary}")
            } else {
                summary
            };
            if row.subtitle().as_deref() != Some(&text) {
                row.set_subtitle(&text);
            }
        }
    }
}

pub(crate) fn servers(app: &Rc<App>, view: &Rc<View>) {
    let form = Form::new(&view.window, "Servers", "Add server", 565, 475, false);
    form.cancel.set_label("Done");
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let empty = label(
        "Add a server to reuse its connection settings across topics.",
        &["dim-label"],
    );
    wrap(&empty);
    form.content.append(&empty);
    form.content.append(&list);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let import = gtk::Button::with_label("Import subscriptions");
    let export = gtk::Button::with_label("Export subscriptions");
    actions.append(&import);
    actions.append(&export);
    form.content.append(&actions);
    let mut rows = ServerRows::new();
    refresh(app, view, &list, &mut rows);
    empty.set_visible(rows.is_empty());
    let weak_app = Rc::downgrade(app);
    let weak_view = Rc::downgrade(view);
    let weak_form = Rc::downgrade(&form);
    glib::timeout_add_local(Duration::from_secs(2), move || {
        let (Some(app), Some(view), Some(_)) =
            (weak_app.upgrade(), weak_view.upgrade(), weak_form.upgrade())
        else {
            return glib::ControlFlow::Break;
        };
        refresh(&app, &view, &list, &mut rows);
        empty.set_visible(rows.is_empty());
        glib::ControlFlow::Continue
    });

    let weak_app = Rc::downgrade(app);
    let parent = view.window.downgrade();
    form.primary.connect_clicked(move |_| {
        if let (Some(app), Some(parent)) = (weak_app.upgrade(), parent.upgrade()) {
            server_editor(&app, &parent, None, "");
        }
    });
    connect_transfer(&import, app, &view.window, true);
    connect_transfer(&export, app, &view.window, false);
    form.show(&view.window);
}

struct ServerFields {
    name: adw::EntryRow,
    url: adw::EntryRow,
    token: adw::PasswordEntryRow,
    remove_token: adw::SwitchRow,
    ca: RefCell<Option<String>>,
    alerts: AlertFields,
    history_days: adw::SpinRow,
    previous: Option<ServerProfile>,
}

impl ServerFields {
    fn edit(&self) -> Result<ServerEdit> {
        Ok(ServerEdit {
            alerts: self.alerts.value()?,
            history_days: self.history_days.value() as u16,
            name: self.name.text().into(),
            server: self.url.text().into(),
            token: self.token.text().trim().into(),
            remove_token: self.remove_token.is_active(),
            ca_file: self.ca.borrow().clone(),
        })
    }
}

fn server_editor(
    app: &Rc<App>,
    parent: &adw::ApplicationWindow,
    previous: Option<ServerProfile>,
    hint: &str,
) {
    let title = if previous.is_some() {
        "Edit server"
    } else {
        "Add server"
    };
    let form = Form::new(parent, title, "Save", 510, 480, false);
    let saved_token = previous
        .as_ref()
        .is_some_and(|profile| profile.credential_id.is_some());
    let ca = previous
        .as_ref()
        .and_then(|profile| profile.ca_file.clone());
    let policies = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let default_alerts = AlertRules::default();
    let alerts = append_alert_rules(
        &policies,
        previous
            .as_ref()
            .map_or(&default_alerts, |profile| &profile.alerts),
    );
    let history_days = adw::SpinRow::with_range(0.0, 3650.0, 1.0);
    history_days.set_title("History retention (days)");
    history_days.set_subtitle("0 applies the existing per-topic message limit alone.");
    history_days.set_value(f64::from(
        previous.as_ref().map_or(0, |profile| profile.history_days),
    ));
    let storage = adw::PreferencesGroup::builder()
        .title("Local history")
        .build();
    storage.add(&history_days);
    policies.append(&storage);
    let fields = Rc::new(ServerFields {
        alerts,
        history_days,
        name: adw::EntryRow::builder()
            .title("Server name")
            .text(previous.as_ref().map_or("", |profile| &profile.name))
            .build(),
        url: adw::EntryRow::builder()
            .title("Server URL")
            .editable(previous.is_none())
            .text(previous.as_ref().map_or(hint, |profile| &profile.server))
            .build(),
        token: adw::PasswordEntryRow::builder()
            .title(if saved_token {
                "New access token (optional)"
            } else {
                "Access token (optional)"
            })
            .build(),
        remove_token: adw::SwitchRow::builder()
            .title("Remove saved token")
            .visible(saved_token)
            .build(),
        ca: RefCell::new(ca),
        previous,
    });
    let server = adw::PreferencesGroup::builder().title("Connection").build();
    server.add(&fields.name);
    server.add(&fields.url);
    server.add(&fields.token);
    server.add(&fields.remove_token);
    form.content.append(&server);

    let trust = adw::ActionRow::builder()
        .title("Certificate trust")
        .use_markup(false)
        .build();
    let choose = gtk::Button::builder()
        .label("Choose PEM…")
        .valign(gtk::Align::Center)
        .build();
    let clear = gtk::Button::builder()
        .icon_name("edit-clear-symbolic")
        .tooltip_text("Use the system trust store")
        .valign(gtk::Align::Center)
        .build();
    trust.add_suffix(&choose);
    trust.add_suffix(&clear);
    trust.set_subtitle(
        fields
            .ca
            .borrow()
            .as_deref()
            .unwrap_or("System trust store"),
    );
    clear.set_sensitive(fields.ca.borrow().is_some());
    let fields_for_picker = fields.clone();
    let parent_ref = parent.downgrade();
    let trust_ref = trust.downgrade();
    let clear_ref = clear.downgrade();
    let form_ref = Rc::downgrade(&form);
    choose.connect_clicked(move |_| {
        let (Some(parent), Some(form)) = (parent_ref.upgrade(), form_ref.upgrade()) else {
            return;
        };
        let fields = fields_for_picker.clone();
        let trust_ref = trust_ref.clone();
        let clear_ref = clear_ref.clone();
        let dialog = gtk::FileDialog::builder()
            .title("Choose a private CA certificate")
            .modal(true)
            .build();
        glib::spawn_future_local(async move {
            let file = match picked_file(dialog.open_future(Some(&parent)).await) {
                Ok(Some(file)) => file,
                Ok(None) => return,
                Err(error) => {
                    form.error(&error.to_string());
                    return;
                }
            };
            let Some(path) = file
                .path()
                .and_then(|path| path.into_os_string().into_string().ok())
            else {
                form.error("Choose a local PEM certificate with a UTF-8 filename.");
                return;
            };
            if let (Some(trust), Some(clear)) = (trust_ref.upgrade(), clear_ref.upgrade()) {
                trust.set_subtitle(&path);
                clear.set_sensitive(true);
                fields.ca.replace(Some(path));
            }
        });
    });
    let fields_for_clear = fields.clone();
    let trust_ref = trust.downgrade();
    clear.connect_clicked(move |button| {
        fields_for_clear.ca.take();
        if let Some(row) = trust_ref.upgrade() {
            row.set_subtitle("System trust store");
        }
        button.set_sensitive(false);
    });
    let certificates = adw::PreferencesGroup::builder()
        .title("TLS")
        .description(
            "A private PEM bundle applies to this server’s profile. Keep the file available.",
        )
        .build();
    certificates.add(&trust);
    form.content.append(&certificates);

    let test_group = adw::PreferencesGroup::builder()
        .title("Connection test")
        .description("Check read access by opening a stream for a topic you choose.")
        .build();
    let test_topic = adw::EntryRow::builder().title("Topic to test").build();
    let test = gtk::Button::builder()
        .label("Test connection")
        .valign(gtk::Align::Center)
        .build();
    test_topic.add_suffix(&test);
    test_group.add(&test_topic);
    let delivery_test = gtk::Button::builder()
        .label("Send a delivery test…")
        .halign(gtk::Align::Start)
        .build();
    test_group.add(&delivery_test);
    form.content.append(&test_group);
    let feedback = label("", &["success"]);
    wrap(&feedback);
    feedback.set_visible(false);
    form.content.append(&feedback);
    form.content.append(&policies);
    for (button, delivery_test) in [(test, false), (delivery_test, true)] {
        let weak_form = Rc::downgrade(&form);
        let weak_app = Rc::downgrade(app);
        let test_fields = fields.clone();
        let topic_field = test_topic.clone();
        let feedback = feedback.clone();
        let parent = parent.downgrade();
        button.connect_clicked(move |_| {
            let (Some(form), Some(app), Some(parent)) =
                (weak_form.upgrade(), weak_app.upgrade(), parent.upgrade())
            else {
                return;
            };
            if form.busy.get() {
                return;
            }
            let edit = match test_fields.edit() {
                Ok(edit) => edit,
                Err(error) => {
                    form.error(&error.to_string());
                    return;
                }
            };
            let previous = test_fields.previous.clone();
            let topic = topic_field.text().to_string();
            let feedback = feedback.clone();
            glib::spawn_future_local(async move {
                if delivery_test
                    && !confirm(
                        &parent,
                        "Send a delivery test?",
                        &format!(
                            "Hntfy will publish one test message to {topic} on {}.",
                            edit.server
                        ),
                        "Send test",
                        false,
                    )
                    .await
                {
                    return;
                }
                if form.busy.get() {
                    return;
                }
                feedback.set_visible(false);
                form.begin(false);
                let pending = form.clone();
                if !app.run_operation(async move {
                    let result =
                        test_connection(edit, previous.as_ref(), &topic, delivery_test).await;
                    pending.end();
                    match result {
                        Ok(message) => {
                            feedback.set_label(&message);
                            feedback.set_visible(true);
                        }
                        Err(error) => pending.error(&error.to_string()),
                    }
                    true
                }) {
                    form.end();
                    form.error("Hntfy is preparing to quit.");
                }
            });
        });
    }

    let weak_form = Rc::downgrade(&form);
    let weak_app = Rc::downgrade(app);
    let save_fields = fields.clone();
    let save_parent = parent.downgrade();
    form.primary.connect_clicked(move |_| {
        let (Some(app), Some(form), Some(parent)) = (weak_app.upgrade(), weak_form.upgrade(), save_parent.upgrade()) else { return };
        let edit = match save_fields.edit() { Ok(edit) => edit, Err(error) => { form.error(&error.to_string()); return; } };
        let previous = save_fields.previous.clone();
        let before = previous.as_ref().map_or(0, |profile| profile.history_days);
        let shorten = edit.history_days > 0 && (before == 0 || edit.history_days < before);
        glib::spawn_future_local(async move {
            if shorten && !confirm(&parent, "Apply history retention?",
                &format!("Hntfy will delete local messages older than {} days for subscriptions on this server.", edit.history_days),
                "Apply retention", true).await { return; }
            submit(&app, &form, false, { let app = app.clone(); async move { app.save_server(previous, edit).await } });
        });
    });
    if let Some(profile) = fields.previous.clone() {
        let remove = gtk::Button::builder()
            .label("Remove server profile")
            .halign(gtk::Align::Start)
            .css_classes(["flat", "destructive-action"])
            .build();
        let weak_form = Rc::downgrade(&form);
        let weak_app = Rc::downgrade(app);
        let parent = parent.downgrade();
        remove.connect_clicked(move |_| {
            let (Some(form), Some(app), Some(parent)) =
                (weak_form.upgrade(), weak_app.upgrade(), parent.upgrade())
            else {
                return;
            };
            let profile = profile.clone();
            glib::spawn_future_local(async move {
                if confirm(
                    &parent,
                    "Remove this server profile?",
                    "Hntfy will remove its saved access token from the keyring.",
                    "Remove",
                    true,
                )
                .await
                {
                    submit(&app, &form, false, {
                        let app = app.clone();
                        async move { app.remove_server(&profile).await }
                    });
                }
            });
        });
        form.content.append(&remove);
    }
    form.show(parent);
}

async fn test_connection(
    edit: ServerEdit,
    previous: Option<&ServerProfile>,
    topic: &str,
    delivery_test: bool,
) -> Result<String> {
    let profile = edit.profile(previous)?;
    let topic = Topic {
        server: profile.server.clone(),
        server_profile_id: Some(profile.id.clone()),
        topic: validate_topic(topic)?,
        ..Topic::default()
    };
    let target = Target {
        topic,
        profile: Some(profile),
    };
    let client = SubscriptionClient::new(target, &TrustCache::default())?;
    let token = (!edit.token.is_empty()).then_some(edit.token.as_str());
    if delivery_test {
        client.delivery_test(token).await
    } else {
        client.probe(token).await?;
        Ok("Connected. This topic allowed subscriptions.".into())
    }
}

fn connect_transfer(
    button: &gtk::Button,
    app: &Rc<App>,
    parent: &adw::ApplicationWindow,
    import: bool,
) {
    let weak_app = Rc::downgrade(app);
    let parent = parent.downgrade();
    button.connect_clicked(move |_| {
        if let (Some(app), Some(parent)) = (weak_app.upgrade(), parent.upgrade()) {
            glib::spawn_future_local(async move {
                if let Err(error) = if import {
                    import_topics(&app, &parent).await
                } else {
                    export_topics(&app, &parent).await
                } {
                    let alert =
                        adw::AlertDialog::new(Some("Subscription file"), Some(&error.to_string()));
                    alert.add_response("close", "Close");
                    alert.present(Some(&parent));
                }
            });
        }
    });
}

fn picked_file(result: Result<gio::File, glib::Error>) -> Result<Option<gio::File>> {
    match result {
        Ok(file) => Ok(Some(file)),
        Err(error)
            if error.matches(gtk::DialogError::Cancelled)
                || error.matches(gtk::DialogError::Dismissed) =>
        {
            Ok(None)
        }
        Err(error) => Err(anyhow!("The file chooser failed. {error}")),
    }
}

async fn export_topics(app: &Rc<App>, parent: &adw::ApplicationWindow) -> Result<()> {
    let dialog = gtk::FileDialog::builder()
        .title("Export subscriptions")
        .modal(true)
        .initial_name("hntfy-subscriptions.json")
        .build();
    let Some(file) = picked_file(dialog.save_future(Some(parent)).await)? else {
        return Ok(());
    };
    let export = {
        let state = app.profile.state();
        SubscriptionExport::new(
            state.subscriptions.iter().map(|sub| &sub.config),
            &state.servers,
        )
    };
    export.write(&file).await?;
    app.toast("Subscriptions exported.");
    Ok(())
}

async fn import_topics(app: &Rc<App>, parent: &adw::ApplicationWindow) -> Result<()> {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("JSON files"));
    filter.add_suffix("json");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    let dialog = gtk::FileDialog::builder()
        .title("Import subscriptions")
        .modal(true)
        .filters(&filters)
        .build();
    let Some(file) = picked_file(dialog.open_future(Some(parent)).await)? else {
        return Ok(());
    };
    let path = file
        .path()
        .ok_or_else(|| anyhow!("Choose a local subscriptions file."))?;
    let export = SubscriptionExport::read(path).await?;
    if export.topics.is_empty() {
        app.toast("The file contains no subscriptions.");
        return Ok(());
    }
    let hosts: BTreeSet<_> = export
        .topics
        .iter()
        .map(|topic| topic.server.as_str())
        .collect();
    let shown = hosts.iter().copied().take(6).collect::<Vec<_>>().join("\n");
    let remaining = hosts.len().saturating_sub(6);
    let extra = if remaining > 0 {
        format!("\n…and {remaining} more")
    } else {
        String::new()
    };
    let mut body =
        format!("Hntfy will add missing subscriptions on these servers.\n\n{shown}{extra}");
    if export.has_server_settings() {
        body.push_str("\n\nNotification rules and history limits are restored for new servers. Existing server settings are preserved.");
    }
    let title = format!("Import {} subscriptions?", export.topics.len());
    let alert = adw::AlertDialog::new(Some(&title), Some(&body));
    alert.add_responses(&[("cancel", "Cancel"), ("import", "Import")]);
    if !app.profile.state().servers.is_empty() {
        alert.add_response("saved", "Import with saved profiles");
        alert.set_body(&format!(
            "{body}\n\nImport with saved profiles uses saved tokens for matching server URLs. Basic authentication requires its own credentials."
        ));
    }
    alert.set_close_response("cancel");
    let response = alert.choose_future(Some(parent)).await;
    if matches!(response.as_str(), "import" | "saved") {
        let use_saved = response == "saved";
        let owner = app.clone();
        if !app.run_operation(async move {
            match owner.import_topics(export, use_saved).await {
                Ok(0) => owner.toast("All subscriptions in the file already exist."),
                Ok(count) => owner.toast(&format!("Imported {count} subscriptions.")),
                Err(error) => owner.toast(&error.to_string()),
            }
            true
        }) {
            app.toast("Hntfy is preparing to quit.");
        }
    }
    Ok(())
}
