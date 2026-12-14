use crate::{
    dialogs::{self, Composer},
    model::{
        APP_ID, Appearance, Attempt, Auth, DEFAULT_SERVER, EventChange, EventSource, Message,
        ReplayCursor, ServerProfile, Settings, Topic, event_tags, normalize_server, now,
        require_https, topic_endpoint, web_link,
    },
    policies::{AlertRules, HeartbeatWatch, WatchSchedule, WatchStatus, local_minute},
    secrets,
    servers::{ServerEdit, SubscriptionExport},
    store::{Cleanup, Profile, ReadChange, Storage},
    subscriptions::{Status, Supervisor},
    transport::{self, PublishError, Publisher, ReplayNotice, Target, TrustCache},
    tray::{self, Tray},
    window::View,
};
use adw::prelude::*;
use anyhow::{Context, Result, bail};
use futures_util::lock::Mutex;
use gio::ApplicationHoldGuard;
use glib::variant::{StaticVariantType, ToVariant};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::HashSet,
    future::Future,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

pub struct TopicEdit {
    pub server: String,
    pub topic: String,
    pub name: String,
    pub auth: Auth,
    pub use_server_profile: bool,
    pub upgrade: bool,
    pub username: String,
    pub secret: String,
    pub credential_server: Option<String>,
    pub import_cache: bool,
    pub muted: bool,
    pub preview: bool,
    pub priority: u8,
    pub alerts: AlertRules,
    pub heartbeat: Option<WatchSchedule>,
}

pub struct App {
    pub gtk: adw::Application,
    pub profile: Profile,
    appearance_action: gio::SimpleAction,
    pub subscriptions: Rc<Supervisor>,
    trust: Rc<TrustCache>,
    pub composer: RefCell<Option<Rc<Composer>>>,
    view: RefCell<Option<Rc<View>>>,
    about: OnceCell<Rc<dialogs::About>>,
    starting: Cell<bool>,
    pending_message: RefCell<Option<(String, String)>>,
    publisher: Publisher,
    publishing: RefCell<Option<gio::Cancellable>>,
    background: RefCell<Option<ApplicationHoldGuard>>,
    background_requested: Cell<bool>,
    tray: RefCell<Option<Tray>>,
    signal_sources: RefCell<Vec<glib::SourceId>>,
    operations: Cell<usize>,
    quit_requested: Cell<bool>,
    restart_after_quit: Cell<Option<PathBuf>>,
    quitting: Cell<bool>,
    terminating: Cell<bool>,
    history_failures: Cell<u32>,
    history_timer: RefCell<Option<glib::SourceId>>,
    render_timer: RefCell<Option<glib::SourceId>>,
    dirty_topics: RefCell<HashSet<String>>,
    staged_credentials: RefCell<HashSet<String>>,
    cleanup_lock: Mutex<()>,
    cleanup_running: Cell<bool>,
    cleanup_requested: Cell<bool>,
    cleanup_error: Cell<bool>,
    cleanup_delay: Cell<u64>,
    cleanup_timer: RefCell<Option<glib::SourceId>>,
    watch_clock: Cell<i64>,
    watch_network: Cell<bool>,
    watch_fresh_since: Cell<i64>,
    heartbeat_notifications: RefCell<HashSet<String>>,
}

impl App {
    pub fn new() -> Rc<Self> {
        let gtk = adw::Application::builder()
            .application_id(APP_ID)
            .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
            .build();
        let trust = Rc::new(TrustCache::default());
        let app = Rc::new(Self {
            gtk,
            profile: Profile::new(Storage::desktop()),
            appearance_action: gio::SimpleAction::new_stateful(
                "appearance",
                Some(str::static_variant_type().as_ref()),
                &Appearance::System.key().to_variant(),
            ),
            subscriptions: Rc::new(Supervisor::new(trust.clone())),
            trust,
            view: RefCell::default(),
            about: OnceCell::new(),
            starting: Cell::new(true),
            pending_message: RefCell::default(),
            composer: RefCell::default(),
            publisher: Publisher::new(),
            publishing: RefCell::default(),
            background: RefCell::default(),
            background_requested: Cell::new(false),
            tray: RefCell::default(),
            signal_sources: RefCell::default(),
            operations: Cell::new(0),
            quit_requested: Cell::new(false),
            restart_after_quit: Cell::new(None),
            quitting: Cell::new(false),
            terminating: Cell::new(false),
            history_failures: Cell::new(0),
            history_timer: RefCell::new(None),
            render_timer: RefCell::new(None),
            dirty_topics: RefCell::default(),
            staged_credentials: RefCell::default(),
            cleanup_lock: Mutex::new(()),
            cleanup_running: Cell::new(false),
            cleanup_requested: Cell::new(false),
            cleanup_error: Cell::new(false),
            cleanup_delay: Cell::new(5),
            cleanup_timer: RefCell::new(None),
            watch_clock: Cell::new(now()),
            watch_network: Cell::new(true),
            watch_fresh_since: Cell::new(now()),
            heartbeat_notifications: RefCell::default(),
        });
        app.connect_application();
        app
    }

    fn connect_application(self: &Rc<Self>) {
        self.gtk.add_main_option(
            "background",
            glib::Char::from(0),
            glib::OptionFlags::NONE,
            glib::OptionArg::None,
            "Start with the window closed",
            None,
        );
        let weak = Rc::downgrade(self);
        self.gtk.connect_startup(move |_| {
            let Some(app) = weak.upgrade() else { return };
            glib::set_application_name("Hntfy");
            gtk::Window::set_default_icon_name(APP_ID);
            let css = gtk::CssProvider::new();
            css.load_from_data(include_str!("style.css"));
            if let Some(display) = gtk::gdk::Display::default() {
                gtk::style_context_add_provider_for_display(
                    &display,
                    &css,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
            }
            app.start_tray();
            let hold = app.gtk.hold();
            glib::spawn_future_local(async move {
                let _hold = hold;
                let error = app.profile.open_async().await.err();
                app.starting.set(false);
                if app.quitting.get() {
                    return;
                }
                app.apply_settings();
                app.appearance_action.set_enabled(error.is_none());
                app.retry_cleanup();
                app.start_subscriptions();
                app.run_policies();
                if let Some(view) = app.view() {
                    view.render_sidebar();
                    view.render_inbox();
                }
                if let Some(error) = error {
                    eprintln!("{error:#}");
                    if let Some(view) = app.view() {
                        view.toast(&error.to_string(), 0);
                    }
                }
                if let Some((id, message)) = app.pending_message.take() {
                    app.open_message(id, message);
                }
            });
        });
        let weak = Rc::downgrade(self);
        self.gtk.connect_activate(move |_| {
            if let Some(app) = weak.upgrade() {
                app.ensure_window();
            }
        });
        let weak = Rc::downgrade(self);
        self.gtk.connect_command_line(move |app, cmd| {
            if cmd.arguments().len() > 1 {
                eprintln!("Unexpected positional arguments. Use --help for available options.");
                return glib::ExitCode::FAILURE;
            }
            if cmd.options_dict().contains("background") {
                if let Some(app) = weak.upgrade() {
                    if app.profile.error().is_some() {
                        return glib::ExitCode::FAILURE;
                    }
                    app.background_requested.set(true);
                    app.apply_settings();
                }
            } else {
                app.activate();
            }
            glib::ExitCode::SUCCESS
        });
        let weak = Rc::downgrade(self);
        self.gtk.connect_shutdown(move |_| {
            if let Some(app) = weak.upgrade() {
                app.tray.take();
                app.stop_connections();
                for source in app.signal_sources.take() {
                    source.remove();
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.signal_sources
            .borrow_mut()
            .push(glib::timeout_add_seconds_local(20, move || {
                if let Some(app) = weak.upgrade() {
                    app.run_policies();
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            }));
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let weak = Rc::downgrade(self);
            self.signal_sources
                .borrow_mut()
                .push(glib::unix_signal_add_local(signal, move || {
                    if let Some(app) = weak.upgrade() {
                        app.terminate();
                    }
                    glib::ControlFlow::Continue
                }));
        }

        self.action("subscribe", None, |app, _| {
            let view = app.ensure_window();
            if app.starting() {
                return;
            }
            if let Some(error) = app.profile.error() {
                view.toast(&error, 0);
                return;
            }
            dialogs::topic(app, &view, None, None);
        });
        self.action("publish", None, |app, _| {
            let view = app.ensure_window();
            if !app.starting() {
                dialogs::publish(app, &view);
            }
        });
        self.action("preferences", None, |app, _| {
            let view = app.ensure_window();
            if !app.starting() {
                dialogs::preferences(app, &view);
            }
        });
        self.action("servers", None, |app, _| {
            let view = app.ensure_window();
            if !app.starting() {
                if let Some(error) = app.profile.error() {
                    view.toast(&error, 0);
                } else {
                    dialogs::servers(app, &view);
                }
            }
        });
        self.connect_appearance();
        self.action("search", None, |app, _| app.ensure_window().focus_search());
        self.action("mark-all-read", None, |app, _| {
            app.ensure_window().mark_all_read()
        });
        self.action(
            "set-message-read",
            Some(<(String, String, bool)>::static_variant_type().as_ref()),
            |app, value| {
                if let Some((id, message, read)) =
                    value.and_then(glib::Variant::get::<(String, String, bool)>)
                {
                    app.set_message_read(&id, &message, read);
                }
            },
        );
        self.action(
            "set-topic-mute",
            Some(<(String, bool)>::static_variant_type().as_ref()),
            |app, value| {
                if let Some((id, mute)) = value.and_then(glib::Variant::get::<(String, bool)>) {
                    app.set_topic_mute(id, mute);
                }
            },
        );
        self.action("go-back", None, |app, _| {
            if let Some(view) = app.view() {
                view.go_back();
            }
        });
        self.action("test-notification", None, |app, _| app.test_notification());
        self.action("about", None, |app, _| app.show_about(false));
        self.action("check-updates", None, |app, _| app.show_about(true));
        self.action("quit", None, |app, _| app.request_quit());
        self.action(
            "open-link",
            Some(str::static_variant_type().as_ref()),
            |app, value| {
                if let Some(url) = value.and_then(glib::Variant::str) {
                    app.open_link(url);
                }
            },
        );
        self.action(
            "open-message",
            Some(<(String, String)>::static_variant_type().as_ref()),
            |app, value| {
                if let Some((id, message)) = value.and_then(glib::Variant::get::<(String, String)>)
                {
                    app.open_message(id, message);
                }
            },
        );
        for (action, shortcut) in [
            ("subscribe", "<Primary>n"),
            ("publish", "<Primary>p"),
            ("preferences", "<Primary>comma"),
            ("search", "<Primary>f"),
            ("go-back", "<Alt>Left"),
            ("quit", "<Primary>q"),
        ] {
            self.gtk
                .set_accels_for_action(&format!("app.{action}"), &[shortcut]);
        }
    }

    fn connect_appearance(self: &Rc<Self>) {
        self.appearance_action.set_enabled(false);
        let weak = Rc::downgrade(self);
        self.appearance_action
            .connect_change_state(move |action, value| {
                let Some(app) = weak.upgrade() else { return };
                let Some(key) = value.and_then(glib::Variant::str) else {
                    return;
                };
                let Some(appearance) = Appearance::OPTIONS
                    .into_iter()
                    .find(|mode| mode.key() == key)
                else {
                    return;
                };
                if app.profile.state().settings.appearance == appearance {
                    return;
                }
                let owner = app.clone();
                if owner.run_operation(async move {
                    let result = app
                        .profile
                        .commit(|manifest| {
                            manifest.settings.appearance = appearance;
                            Ok(())
                        })
                        .await;
                    match &result {
                        Ok(_) => app.apply_settings(),
                        Err(error) => app.toast(&format!("Could not save appearance. {error}")),
                    }
                    app.appearance_action.set_enabled(true);
                    result.is_ok()
                }) {
                    action.set_enabled(false);
                }
            });
        self.gtk.add_action(&self.appearance_action);
    }

    fn action(
        self: &Rc<Self>,
        name: &str,
        parameter: Option<&glib::VariantTy>,
        run: impl Fn(&Rc<Self>, Option<&glib::Variant>) + 'static,
    ) {
        let action = gio::SimpleAction::new(name, parameter);
        let weak = Rc::downgrade(self);
        action.connect_activate(move |_, value| {
            if let Some(app) = weak.upgrade() {
                run(&app, value);
            }
        });
        self.gtk.add_action(&action);
    }

    pub fn view(&self) -> Option<Rc<View>> {
        self.view.borrow().clone()
    }

    pub fn starting(&self) -> bool {
        self.starting.get()
    }

    fn show_about(self: &Rc<Self>, check: bool) {
        let view = self.ensure_window();
        self.about
            .get_or_init(|| dialogs::About::new(self))
            .present(&view.window, check);
    }

    fn open_message(self: &Rc<Self>, id: String, message: String) {
        let view = self.ensure_window();
        if self.starting() {
            self.pending_message.replace(Some((id, message)));
        } else if self.profile.state().find(&id).is_some() {
            view.select(Some(id.clone()));
            view.show_message(&id, &message);
        } else {
            view.select(None);
        }
    }

    fn ensure_window(self: &Rc<Self>) -> Rc<View> {
        self.ensure_window_with_token(None)
    }

    fn ensure_window_with_token(self: &Rc<Self>, token: Option<&str>) -> Rc<View> {
        if let Some(view) = self.view() {
            if let Some(token) = token {
                view.window.set_startup_id(token);
            }
            view.window.present();
            return view;
        }
        let view = View::new(self);
        self.view.replace(Some(view.clone()));
        if self.background_requested.replace(false) {
            self.apply_settings();
        }
        let weak = Rc::downgrade(self);
        view.window.connect_close_request(move |_| {
            let Some(app) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if app.quit_requested.get() {
                return glib::Propagation::Stop;
            }
            if app.operations.get() > 0 {
                app.toast(if app.publishing.borrow().is_some() {
                    "Wait for the reply or choose Stop waiting."
                } else {
                    "Wait for the current changes to finish saving."
                });
                return glib::Propagation::Stop;
            }
            if !app.profile.state().settings.background {
                app.request_quit();
                return glib::Propagation::Stop;
            }
            let composer = app.composer.borrow().clone();
            if let Some(composer) = composer {
                let weak = Rc::downgrade(&app);
                glib::spawn_future_local(async move {
                    if composer.ask_close().await
                        && let Some(app) = weak.upgrade()
                        && let Some(view) = app.view()
                    {
                        view.window.close();
                    }
                });
                return glib::Propagation::Stop;
            }
            app.view.take();
            glib::Propagation::Proceed
        });
        view.render_sidebar();
        view.render_inbox();
        if let Some(error) = self.profile.error() {
            view.toast(&error, 0);
        }
        if self.cleanup_error.get() {
            self.cleanup_warning();
            self.retry_cleanup();
        }
        if let Some(token) = token {
            view.window.set_startup_id(token);
        }
        view.window.present();
        view
    }

    fn start_tray(self: &Rc<Self>) {
        let Some(connection) = self.gtk.dbus_connection() else {
            return;
        };
        let weak = Rc::downgrade(self);
        match Tray::new(connection, move |action| {
            let Some(app) = weak.upgrade() else { return };
            match action {
                tray::Action::Open(token) if !app.quitting.get() => {
                    app.ensure_window_with_token(token.as_deref());
                }
                tray::Action::Quit => app.request_quit(),
                _ => {}
            }
        }) {
            Ok(tray) => *self.tray.borrow_mut() = Some(tray),
            Err(error) => eprintln!("Could not start the Hntfy system tray icon: {error}"),
        }
    }

    pub fn toast(&self, message: &str) {
        if let Some(view) = self.view() {
            view.toast(message, 5);
        }
    }

    fn apply_settings(&self) {
        let settings = &self.profile.state().settings;
        self.gtk
            .style_manager()
            .set_color_scheme(match settings.appearance {
                Appearance::System => adw::ColorScheme::PreferLight,
                Appearance::Light => adw::ColorScheme::ForceLight,
                Appearance::Dark => adw::ColorScheme::ForceDark,
            });
        self.appearance_action
            .set_state(&settings.appearance.key().to_variant());
        if (settings.background || self.background_requested.get())
            && self.profile.error().is_none()
        {
            if self.background.borrow().is_none() {
                self.background.replace(Some(self.gtk.hold()));
            }
        } else {
            self.background.take();
        }
        if let Some(view) = self.view() {
            view.render_summary();
        }
    }

    pub fn run_operation(self: &Rc<Self>, operation: impl Future<Output = bool> + 'static) -> bool {
        if self.quit_requested.get() {
            return false;
        }
        self.operations.set(self.operations.get() + 1);
        let app = self.clone();
        let hold = self.gtk.hold();
        glib::spawn_future_local(async move {
            let _hold = hold;
            let success = operation.await;
            app.operations.set(app.operations.get() - 1);
            if !success {
                app.cancel_quit();
            }
            if app.quit_requested.get() && !app.quitting.get() && app.operations.get() == 0 {
                app.finish_quit();
            }
        });
        true
    }

    pub async fn publish(&self, attempt: &Attempt) -> Result<(), PublishError> {
        if self.publishing.borrow().is_some() {
            return Err(PublishError::NotSent(
                "Wait for the current send to finish.".into(),
            ));
        }
        let topic = self
            .profile
            .state()
            .find(&attempt.topic_id)
            .map(|sub| sub.config.clone())
            .filter(|topic| topic.endpoint() == attempt.endpoint)
            .ok_or_else(|| {
                PublishError::NotSent(
                    "The destination changed. Reopen the composer and select the topic again."
                        .into(),
                )
            })?;
        let cancellable = gio::Cancellable::new();
        self.publishing.replace(Some(cancellable.clone()));
        let result = self
            .publisher
            .publish(
                self.connection_target(topic),
                &self.trust,
                &attempt.payload,
                &cancellable,
            )
            .await;
        self.publishing.take();
        result
    }

    pub fn stop_waiting(&self) {
        if let Some(cancel) = self.publishing.borrow().as_ref() {
            cancel.cancel();
        }
    }

    pub async fn set_quiet(&self, quiet: bool) -> Result<()> {
        self.profile
            .commit(|manifest| {
                manifest.settings.quiet = quiet;
                Ok(())
            })
            .await?;
        self.apply_settings();
        Ok(())
    }

    fn set_topic_mute(self: &Rc<Self>, id: String, mute: bool) {
        let app = self.clone();
        let until = mute.then(|| now() + 3600);
        self.run_operation(async move {
            let result = app
                .profile
                .commit(|manifest| {
                    let topic = manifest
                        .subscriptions
                        .iter_mut()
                        .find(|topic| topic.id == id)
                        .context("This subscription was removed.")?;
                    topic.muted_until = until;
                    if !mute {
                        topic.muted = false;
                    }
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                app.toast(&format!("Could not change topic notifications. {error}"));
                return false;
            }
            if mute && let Some(sub) = app.profile.state().find(&id) {
                for message in &sub.history.messages {
                    app.gtk
                        .withdraw_notification(&sub.config.notification_id(message));
                }
            }
            app.queue_render(&id);
            app.toast(if mute {
                "Topic muted for 1 hour"
            } else {
                "Topic notifications resumed"
            });
            true
        });
    }

    pub async fn save_settings(&self, mut settings: Settings) -> Result<()> {
        settings.default_server = if settings.default_server.trim().is_empty() {
            DEFAULT_SERVER.into()
        } else {
            normalize_server(&settings.default_server)?
        };
        self.profile
            .commit(|manifest| {
                manifest.settings = settings;
                Ok(())
            })
            .await?;
        self.apply_settings();
        Ok(())
    }

    fn connection_target(&self, topic: Topic) -> Target {
        let profile = topic.server_profile_id.as_ref().and_then(|id| {
            self.profile
                .state()
                .servers
                .iter()
                .find(|server| &server.id == id)
                .cloned()
        });
        Target { topic, profile }
    }

    pub async fn save_server(
        self: &Rc<Self>,
        previous: Option<ServerProfile>,
        edit: ServerEdit,
    ) -> Result<()> {
        let mut next = edit.profile(previous.as_ref())?;
        let staged = if edit.token.is_empty() {
            None
        } else {
            let id = glib::uuid_string_random().to_string();
            next.credential_id = Some(id.clone());
            Some(id)
        };
        let validate = |servers: &[ServerProfile]| {
            if previous.as_ref().is_some_and(|expected| {
                servers.iter().find(|server| server.id == expected.id) != Some(expected)
            }) {
                bail!("This server profile changed. Open it again.");
            }
            if servers
                .iter()
                .any(|server| server.id != next.id && server.server == next.server)
            {
                bail!("A profile already exists for this server URL.");
            }
            Ok(())
        };
        validate(&self.profile.state().servers)?;
        if let Some(id) = &staged {
            self.staged_credentials.borrow_mut().insert(id.clone());
        }
        let result = async {
            if let Some(id) = &staged {
                self.profile
                    .commit(|manifest| {
                        manifest.cleanup.push(Cleanup::Credential(id.clone()));
                        Ok(())
                    })
                    .await?;
                secrets::save(id, &next.name, &edit.token).await?;
            }
            self.profile
                .commit(|manifest| {
                    validate(&manifest.servers)?;
                    if let Some(current) = manifest
                        .servers
                        .iter_mut()
                        .find(|server| server.id == next.id)
                    {
                        *current = next.clone();
                    } else {
                        manifest.servers.push(next.clone());
                    }
                    if let Some(id) = &staged {
                        manifest
                            .cleanup
                            .retain(|job| job != &Cleanup::Credential(id.clone()));
                    }
                    if let Some(id) = previous
                        .as_ref()
                        .and_then(|server| server.credential_id.as_ref())
                        && next.credential_id.as_ref() != Some(id)
                    {
                        manifest.cleanup.push(Cleanup::Credential(id.clone()));
                    }
                    Ok(())
                })
                .await
        }
        .await;
        if let Some(id) = &staged {
            self.staged_credentials.borrow_mut().remove(id);
        }
        self.retry_cleanup();
        result?;
        self.expire_history(now());
        if previous.as_ref().is_some_and(|old| {
            old.ca_file.is_some()
                || next.ca_file.is_some()
                || old.credential_id != next.credential_id
        }) {
            let ids: Vec<_> = self
                .profile
                .state()
                .subscriptions
                .iter()
                .filter(|sub| sub.config.server_profile_id.as_ref() == Some(&next.id))
                .map(|sub| sub.config.id.clone())
                .collect();
            for id in ids {
                self.reconnect(&id);
            }
        }
        Ok(())
    }

    pub async fn remove_server(self: &Rc<Self>, server: &ServerProfile) -> Result<()> {
        self.profile.commit(|manifest| {
            if manifest.servers.iter().find(|entry| entry.id == server.id) != Some(server) {
                bail!("This server profile changed. Open it again.");
            }
            if manifest.subscriptions.iter().any(|sub| sub.server_profile_id.as_ref() == Some(&server.id)) {
                bail!("Switch the linked subscriptions to another authentication option before removing this profile.");
            }
            manifest.servers.retain(|entry| entry.id != server.id);
            if let Some(id) = &server.credential_id {
                manifest.cleanup.push(Cleanup::Credential(id.clone()));
            }
            Ok(())
        }).await?;
        self.trust.remove(&server.id);
        self.retry_cleanup();
        Ok(())
    }

    pub async fn import_topics(
        self: &Rc<Self>,
        export: SubscriptionExport,
        use_saved_profiles: bool,
    ) -> Result<usize> {
        let mut added = Vec::new();
        self.profile
            .commit(|manifest| {
                added = export.apply(manifest, use_saved_profiles);
                Ok(())
            })
            .await?;
        for id in &added {
            self.reconnect(id);
        }
        if let Some(view) = self.view() {
            view.render_sidebar();
            view.render_inbox();
        }
        Ok(added.len())
    }

    pub async fn save_topic(
        self: &Rc<Self>,
        previous: Option<Topic>,
        values: TopicEdit,
    ) -> Result<()> {
        let (server, topic) = if let Some(old) = &previous {
            let server = if values.upgrade && old.server.starts_with("http://") {
                normalize_server(&format!("https://{}", &old.server[7..]))?
            } else {
                old.server.clone()
            };
            (server, old.topic.clone())
        } else {
            topic_endpoint(&values.server, &values.topic)?
        };
        let server_profile_id = if values.use_server_profile {
            Some(self.profile.state().servers.iter().find(|profile| profile.server == server)
                .context("Add a profile for this URL in Servers, or choose another authentication option.")?.id.clone())
        } else {
            None
        };
        let username = if values.auth == Auth::Basic {
            values.username.trim().to_owned()
        } else {
            String::new()
        };
        if values.auth == Auth::Basic
            && (username.is_empty() || username.chars().any(|c| c == ':' || c.is_ascii_control()))
        {
            bail!("Enter a username without a colon or control characters.");
        }
        if values.auth == Auth::Token
            && !values.secret.is_empty()
            && !transport::valid_token(&values.secret)
        {
            bail!("Enter a valid access token without spaces.");
        }
        let mut staged = None;
        let mut credential_id = None;
        if values.auth != Auth::None {
            require_https(&server)?;
            if !values.secret.is_empty() {
                if values.credential_server.as_deref() != Some(&server) {
                    bail!("Enter the credentials for this server.");
                }
                let id = glib::uuid_string_random().to_string();
                staged = Some(Cleanup::Credential(id.clone()));
                credential_id = Some(id);
            } else if let Some(old) = &previous
                && old.auth == values.auth
                && old.username == username
                && old.credential_id.is_some()
            {
                credential_id = old.credential_id.clone();
            } else {
                bail!(
                    "{}",
                    if values.auth == Auth::Basic {
                        "Enter a password."
                    } else {
                        "Enter an access token."
                    }
                );
            }
        }
        let old = previous.clone().unwrap_or_else(|| Topic {
            id: glib::uuid_string_random().to_string(),
            created: now(),
            import_cache: values.import_cache,
            ..Topic::default()
        });
        let heartbeat = values.heartbeat.map(|schedule| {
            old.heartbeat
                .as_ref()
                .filter(|watch| watch.schedule == schedule)
                .cloned()
                .unwrap_or_else(|| HeartbeatWatch {
                    id: glib::uuid_string_random().to_string(),
                    started: now(),
                    schedule,
                })
        });
        let next = Topic {
            alerts: values.alerts,
            heartbeat,
            server,
            topic,
            name: values.name.trim().to_owned(),
            auth: values.auth,
            username,
            credential_id,
            server_profile_id,
            muted: values.muted,
            muted_until: old.muted_until.filter(|_| values.muted == old.muted),
            preview: values.preview,
            priority: values.priority,
            ..old.clone()
        };
        let validate = |topics: &[Topic]| {
            if previous.as_ref().is_some_and(|expected| {
                topics.iter().find(|topic| topic.id == expected.id) != Some(expected)
            }) {
                bail!("This subscription changed. Reopen topic settings and try again.");
            }
            if topics.iter().any(|topic| {
                topic.id != next.id
                    && topic.topic == next.topic
                    && normalize_server(&topic.server).is_ok_and(|server| server == next.server)
            }) {
                bail!("You already subscribe to this topic on that server.");
            }
            Ok(())
        };
        validate(&self.profile.state().manifest().subscriptions)?;
        let stage_id = staged.as_ref().and(next.credential_id.as_ref());
        if let Some(id) = stage_id {
            self.staged_credentials.borrow_mut().insert(id.clone());
        }
        let result = async {
            if let Some(job) = &staged {
                self.profile
                    .commit(|manifest| {
                        manifest.cleanup.push(job.clone());
                        Ok(())
                    })
                    .await?;
                secrets::save(
                    stage_id.expect("staged keyring ID"),
                    &format!("{}/{}", next.server_label(), next.topic),
                    &values.secret,
                )
                .await?;
            }
            self.profile
                .commit(|manifest| {
                    validate(&manifest.subscriptions)?;
                    if let Some(id) = &next.server_profile_id
                        && !manifest
                            .servers
                            .iter()
                            .any(|profile| &profile.id == id && profile.server == next.server)
                    {
                        bail!("The server profile changed. Choose a server profile again.");
                    }
                    if let Some(current) = manifest
                        .subscriptions
                        .iter_mut()
                        .find(|topic| topic.id == next.id)
                    {
                        *current = next.clone();
                    } else {
                        manifest.subscriptions.push(next.clone());
                    }
                    if let Some(job) = &staged {
                        manifest.cleanup.retain(|entry| entry != job);
                    }
                    if old.credential_id != next.credential_id
                        && let Some(id) = old.credential_id.clone()
                    {
                        manifest.cleanup.push(Cleanup::Credential(id));
                    }
                    Ok(())
                })
                .await
        }
        .await;
        if let Some(id) = stage_id {
            self.staged_credentials.borrow_mut().remove(id);
        }
        self.retry_cleanup();
        result?;
        if old.heartbeat != next.heartbeat {
            self.withdraw_heartbeat(&next.id);
        }
        if old.preview
            && !next.preview
            && let Some(sub) = self.profile.state().find(&next.id)
        {
            for message in &sub.history.messages {
                self.gtk
                    .withdraw_notification(&next.notification_id(message));
            }
        }
        if previous.is_none()
            || old.credential_id != next.credential_id
            || old.server != next.server
            || old.auth != next.auth
            || old.server_profile_id != next.server_profile_id
        {
            self.reconnect(&next.id);
        }
        if let Some(view) = self.view() {
            view.render_sidebar();
            view.select(Some(next.id));
        }
        Ok(())
    }

    pub async fn remove_topic(self: &Rc<Self>, topic: &Topic) -> Result<()> {
        let removed = self
            .profile
            .commit(|manifest| {
                if manifest.subscriptions.iter().find(|sub| sub.id == topic.id) != Some(topic) {
                    bail!("This subscription changed. Reopen topic settings and try again.");
                }
                manifest.subscriptions.retain(|sub| sub.id != topic.id);
                manifest.cleanup.push(Cleanup::History(topic.id.clone()));
                if let Some(id) = &topic.credential_id {
                    manifest.cleanup.push(Cleanup::Credential(id.clone()));
                }
                Ok(())
            })
            .await?;
        self.subscriptions.remove(&topic.id);
        self.withdraw_heartbeat(&topic.id);
        for subscription in removed {
            for message in subscription.history.messages {
                self.gtk
                    .withdraw_notification(&subscription.config.notification_id(&message));
            }
        }
        if let Some(view) = self.view() {
            view.render_sidebar();
            view.select(None);
        }
        self.retry_cleanup();
        Ok(())
    }

    fn start_subscriptions(self: &Rc<Self>) {
        let ids: Vec<_> = self
            .profile
            .state()
            .subscriptions
            .iter()
            .map(|sub| sub.config.id.clone())
            .collect();
        for id in ids {
            self.reconnect(&id);
        }
    }

    pub fn reconnect_server(self: &Rc<Self>, server: &str) {
        let ids: Vec<_> = self
            .profile
            .state()
            .subscriptions
            .iter()
            .filter(|sub| sub.config.server == server)
            .map(|sub| sub.config.id.clone())
            .collect();
        for id in ids {
            self.reconnect(&id);
        }
    }

    pub fn reconnect(self: &Rc<Self>, id: &str) {
        if self.quitting.get() || self.profile.incompatible_history(id) {
            return;
        }
        let topic = self.profile.state().find(id).map(|sub| sub.config.clone());
        let Some(topic) = topic else { return };
        let weak = Rc::downgrade(self);
        let sid = id.to_owned();
        let since = move || {
            weak.upgrade()
                .and_then(|app| {
                    app.profile
                        .state()
                        .find(&sid)
                        .map(|sub| sub.history.since(&sub.config, now()))
                })
                .unwrap_or_else(|| ReplayCursor::Timestamp(now()))
        };
        let weak = Rc::downgrade(self);
        let sid = id.to_owned();
        let changed = move || {
            if let Some(app) = weak.upgrade()
                && let Some(view) = app.view()
            {
                view.render_topics(std::iter::once(sid.as_str()));
            }
        };
        let weak = Rc::downgrade(self);
        let sid = id.to_owned();
        let receive = move |event, source, observed_at| {
            if let Some(app) = weak.upgrade() {
                app.receive(&sid, &event, source, observed_at);
            }
        };
        let weak = Rc::downgrade(self);
        let first_skip = move || {
            if let Some(app) = weak.upgrade() {
                app.toast("An oversized message was skipped. Check the topic for details.");
            }
        };
        let weak = Rc::downgrade(self);
        let sid = id.to_owned();
        let replay = move |notice| {
            let message = match notice {
                ReplayNotice::Truncated => {
                    Some("History replay was incomplete. Check the topic for details.")
                }
                ReplayNotice::Deferred(_) => Some("History replay is delayed. Hntfy will retry."),
                ReplayNotice::Complete => None,
            };
            if let Some(app) = weak.upgrade()
                && app.profile.record_replay(&sid, notice)
            {
                app.schedule_history(Duration::from_millis(500));
                if let Some(message) = message {
                    app.toast(message);
                }
                if let Some(view) = app.view() {
                    view.render_topics(std::iter::once(sid.as_str()));
                }
            }
        };
        self.subscriptions.start(
            self.connection_target(topic),
            since,
            changed,
            receive,
            first_skip,
            replay,
        );
    }

    fn alert_suppressed<'a>(
        &self,
        topic: &Topic,
        tags: impl Iterator<Item = &'a str> + Clone,
        time: i64,
    ) -> bool {
        let minute = local_minute(time);
        topic.alerts.suppresses(tags.clone(), minute)
            || self
                .profile
                .state()
                .servers
                .iter()
                .find(|profile| profile.server == topic.server)
                .is_some_and(|profile| profile.alerts.suppresses(tags, minute))
    }

    fn expire_history(self: &Rc<Self>, time: i64) {
        let expired = self.profile.expire_history(time);
        for (id, notifications) in &expired {
            for notification in notifications {
                self.gtk.withdraw_notification(notification);
            }
            self.queue_render(id);
        }
        if !expired.is_empty() {
            self.schedule_history(Duration::from_millis(100));
        }
    }

    pub fn heartbeat_status(&self, id: &str) -> Option<WatchStatus> {
        let state = self.profile.state();
        let sub = state.find(id)?;
        let watch = sub.config.heartbeat.as_ref()?;
        let time = now();
        let live_since = self.subscriptions.health(id).and_then(|health| {
            let fresh = self.watch_fresh_since.get();
            let last = health.last_activity?;
            let connected = health.last_connected?;
            (matches!(health.status, Status::Online)
                && last >= fresh
                && (0..=120).contains(&time.saturating_sub(last)))
            .then_some(connected.max(fresh))
        });
        Some(watch.status(&sub.history.heartbeat, time, live_since))
    }

    fn run_policies(self: &Rc<Self>) {
        if self.starting() || self.quitting.get() || self.profile.error().is_some() {
            return;
        }
        let time = now();
        let previous = self.watch_clock.replace(time);
        let available = gio::NetworkMonitor::default().is_network_available();
        let changed = self.watch_network.replace(available) != available;
        if !(0..=45).contains(&time.saturating_sub(previous)) || changed {
            self.watch_fresh_since.set(time);
        }
        self.expire_history(time);
        let (quiet, watches) = {
            let state = self.profile.state();
            (
                state.settings.quiet,
                state
                    .subscriptions
                    .iter()
                    .filter(|sub| sub.config.heartbeat.is_some())
                    .map(|sub| sub.config.clone())
                    .collect::<Vec<_>>(),
            )
        };
        for topic in &watches {
            let notification = format!("heartbeat-{}", topic.id);
            let Some(status) = self.heartbeat_status(&topic.id) else {
                continue;
            };
            if let WatchStatus::Overdue(deadline) = status {
                if !quiet
                    && !topic.is_muted(time)
                    && !self.alert_suppressed(topic, std::iter::empty(), time)
                    && let Some(watch) = &topic.heartbeat
                    && self
                        .profile
                        .mark_heartbeat_alerted(&topic.id, &watch.id, deadline)
                {
                    let note = gio::Notification::new("Heartbeat overdue");
                    if topic.preview {
                        note.set_body(Some(&notification_text(&format!(
                            "{} · {}",
                            topic.label(),
                            topic.server_label()
                        ))));
                    }
                    note.set_icon(&gio::ThemedIcon::new(APP_ID));
                    self.gtk.send_notification(Some(&notification), &note);
                    self.heartbeat_notifications
                        .borrow_mut()
                        .insert(topic.id.clone());
                    self.schedule_history(Duration::from_millis(500));
                }
            } else if self.heartbeat_notifications.borrow_mut().remove(&topic.id) {
                self.gtk.withdraw_notification(&notification);
            }
        }
        if !watches.is_empty()
            && let Some(view) = self.view()
        {
            view.render_topics(watches.iter().map(|topic| topic.id.as_str()));
        }
    }

    fn withdraw_heartbeat(&self, id: &str) {
        self.heartbeat_notifications.borrow_mut().remove(id);
        self.gtk.withdraw_notification(&format!("heartbeat-{id}"));
    }

    fn receive(
        self: &Rc<Self>,
        id: &str,
        event: &serde_json::Value,
        source: EventSource,
        observed_at: i64,
    ) {
        let time = now();
        let Some((change, topic, quiet, expired)) =
            self.profile.receive(id, event, observed_at, source)
        else {
            return;
        };
        self.schedule_history(Duration::from_millis(500));
        for notification in &expired {
            self.gtk.withdraw_notification(notification);
        }
        let changed = match change {
            EventChange::Received { message, evicted } => {
                if let Some(evicted) = evicted {
                    if evicted.id == message.id {
                        if !expired.is_empty() {
                            self.queue_render(id);
                        }
                        return;
                    }
                    self.gtk
                        .withdraw_notification(&topic.notification_id(&evicted));
                }
                if expired.contains(&topic.notification_id(&message)) {
                    self.queue_render(id);
                    return;
                }
                if matches!(source, EventSource::Replay(_)) {
                    self.subscriptions.recovered_message(id);
                }
                if !quiet
                    && !topic.is_muted(time)
                    && !self.alert_suppressed(&topic, event_tags(event), time)
                    && !message.read
                    && message.priority >= topic.priority
                {
                    self.notify(&topic, &message);
                } else if !message.sequence.is_empty() {
                    self.gtk
                        .withdraw_notification(&topic.notification_id(&message));
                }
                true
            }
            EventChange::Withdraw {
                notification_id,
                changed,
            } => {
                self.gtk.withdraw_notification(&notification_id);
                changed
            }
            EventChange::Recorded => false,
        };
        if changed || !expired.is_empty() {
            self.queue_render(id);
        }
    }

    fn queue_render(self: &Rc<Self>, id: &str) {
        if self.view().is_none() {
            return;
        }
        self.dirty_topics.borrow_mut().insert(id.to_owned());
        if self.render_timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.render_timer.replace(Some(glib::timeout_add_local_once(
            Duration::from_millis(100),
            move || {
                if let Some(app) = weak.upgrade() {
                    app.render_timer.take();
                    let dirty = app.dirty_topics.take();
                    if let Some(view) = app.view() {
                        view.render_topics(dirty.iter().map(String::as_str));
                        view.render_inbox();
                    }
                }
            },
        )));
    }

    pub fn set_message_read(self: &Rc<Self>, id: &str, message: &str, read: bool) -> bool {
        match self.profile.set_message_read(id, message, read) {
            None => false,
            Some(ReadChange::Unchanged) => true,
            Some(ReadChange::Changed(notification_id)) => {
                if read {
                    self.gtk.withdraw_notification(&notification_id);
                }
                self.schedule_history(Duration::from_millis(500));
                self.queue_render(id);
                true
            }
        }
    }

    fn schedule_history(self: &Rc<Self>, delay: Duration) {
        if self.quitting.get() || self.history_timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.history_timer
            .replace(Some(glib::timeout_add_local_once(delay, move || {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                app.history_timer.take();
                let hold = app.gtk.hold();
                glib::spawn_future_local(async move {
                    let _hold = hold;
                    if let Err(error) = app.profile.flush_history().await {
                        if app.quitting.get() {
                            return;
                        }
                        let attempts = app.history_failures.get();
                        eprintln!("Could not save message history: {error:#}");
                        if attempts == 0 {
                            app.toast("Message history could not be saved. Hntfy will retry.");
                        }
                        app.history_failures.set((attempts + 1).min(4));
                        if let Some(timer) = app.history_timer.take() {
                            timer.remove();
                        }
                        app.schedule_history(Duration::from_secs((5 << attempts).min(60)));
                        if let Some(view) = app.view() {
                            view.render_summary();
                        }
                    } else {
                        app.history_failures.set(0);
                        if let Some(view) = app.view() {
                            view.render_summary();
                        }
                    }
                });
            })));
    }

    fn retry_cleanup(self: &Rc<Self>) {
        if self.quitting.get() || self.profile.state().cleanup.is_empty() {
            return;
        }
        if let Some(source) = self.cleanup_timer.take() {
            source.remove();
        }
        self.cleanup_requested.set(true);
        if self.cleanup_running.replace(true) {
            return;
        }
        let app = self.clone();
        let hold = self.gtk.hold();
        glib::spawn_future_local(async move {
            let _hold = hold;
            {
                let _guard = app.cleanup_lock.lock().await;
                while app.cleanup_requested.replace(false) && !app.quitting.get() {
                    let jobs = app.profile.state().cleanup.clone();
                    let mut failed = false;
                    for job in jobs {
                        if app.quitting.get() {
                            break;
                        }
                        if matches!(&job, Cleanup::Credential(id) if app.staged_credentials.borrow().contains(id))
                        {
                            continue;
                        }
                        if let Err(error) = app.cleanup_job(&job).await {
                            eprintln!("Could not complete local deletion: {error:#}");
                            failed = true;
                            if !app.cleanup_error.replace(true) {
                                app.cleanup_warning();
                            }
                        }
                    }
                    app.cleanup_error.set(failed);
                    if !failed {
                        app.cleanup_delay.set(5);
                    }
                }
            }
            app.cleanup_running.set(false);
            if app.cleanup_error.get() && !app.quitting.get() {
                let delay = app.cleanup_delay.get();
                app.cleanup_delay.set((delay * 2).min(300));
                let weak = Rc::downgrade(&app);
                app.cleanup_timer.replace(Some(glib::timeout_add_local_once(
                    Duration::from_secs(delay),
                    move || {
                        if let Some(app) = weak.upgrade() {
                            app.cleanup_timer.take();
                            app.retry_cleanup();
                        }
                    },
                )));
            }
        });
    }

    async fn cleanup_job(&self, job: &Cleanup) -> Result<()> {
        match job {
            Cleanup::History(id) => self.profile.delete_history(id).await?,
            Cleanup::Credential(id) => {
                {
                    let state = self.profile.state();
                    if state
                        .subscriptions
                        .iter()
                        .any(|sub| sub.config.credential_id.as_ref() == Some(id))
                        || state
                            .servers
                            .iter()
                            .any(|server| server.credential_id.as_ref() == Some(id))
                    {
                        bail!(
                            "These credentials still belong to an active subscription or server profile."
                        );
                    }
                }
                secrets::remove(id).await?;
            }
        }
        self.profile
            .commit(|manifest| {
                manifest.cleanup.retain(|entry| entry != job);
                Ok(())
            })
            .await
            .map(|_| ())
    }

    fn cleanup_warning(&self) {
        let credentials = self
            .profile
            .state()
            .cleanup
            .iter()
            .any(|job| matches!(job, Cleanup::Credential(_)));
        self.toast(if credentials { "Some local data could not be deleted. Hntfy will retry. Unlock a locked keyring to remove saved credentials." }
            else { "Some local data could not be deleted. Hntfy will retry." });
    }

    pub fn request_restart(self: &Rc<Self>, executable: PathBuf) {
        if !self.quit_requested.get() {
            self.restart_after_quit.set(Some(executable));
            self.request_quit();
        }
    }

    pub fn take_restart(&self) -> Option<PathBuf> {
        self.restart_after_quit.take()
    }

    fn cancel_quit(&self) {
        self.quit_requested.set(false);
        self.restart_after_quit.take();
    }

    fn request_quit(self: &Rc<Self>) {
        if self.quit_requested.replace(true) {
            return;
        }
        if self.operations.get() > 0 {
            self.toast(if self.publishing.borrow().is_some() {
                "Waiting for the server to reply before quitting."
            } else {
                "Waiting for changes to finish saving before quitting."
            });
            return;
        }
        self.finish_quit();
    }

    fn finish_quit(self: &Rc<Self>) {
        let app = self.clone();
        let hold = self.gtk.hold();
        glib::spawn_future_local(async move {
            let _hold = hold;
            let composer = app.composer.borrow().clone();
            if let Some(composer) = composer
                && !composer.ask_close().await
            {
                app.cancel_quit();
                return;
            }
            if app.quitting.get() {
                return;
            }
            app.stop_connections();
            if let Some(view) = app.view() {
                view.render_status();
            }
            {
                let _cleanup_done = app.cleanup_lock.lock().await;
            }
            while let Err(error) = app.profile.flush_history().await {
                if app.terminating.get() {
                    return;
                }
                eprintln!("Could not finish saving history: {error:#}");
                let view = app.ensure_window();
                match dialogs::history_save_failed(&view.window, &format!("{error:#}")).await {
                    dialogs::HistorySaveDecision::Retry => continue,
                    dialogs::HistorySaveDecision::Discard => break,
                    dialogs::HistorySaveDecision::KeepRunning => {
                        if app.terminating.get() {
                            return;
                        }
                        app.quitting.set(false);
                        app.cancel_quit();
                        app.start_subscriptions();
                        app.retry_cleanup();
                        app.schedule_history(Duration::from_secs(5));
                        return;
                    }
                }
            }
            app.gtk.quit();
        });
    }

    fn stop_connections(&self) {
        self.quitting.set(true);
        self.subscriptions.stop_all();
        for timer in [&self.history_timer, &self.render_timer, &self.cleanup_timer] {
            if let Some(source) = timer.take() {
                source.remove();
            }
        }
    }

    fn terminate(self: &Rc<Self>) {
        if self.terminating.replace(true) {
            return;
        }
        self.restart_after_quit.take();
        self.quit_requested.set(true);
        self.stop_waiting();
        self.stop_connections();
        let app = self.clone();
        let hold = self.gtk.hold();
        glib::spawn_future_local(async move {
            use futures_util::future::{Either, select};
            use std::pin::pin;

            let _hold = hold;
            match select(
                pin!(app.profile.flush_history()),
                glib::timeout_future(Duration::from_secs(3)),
            )
            .await
            {
                Either::Left((Err(error), _)) => {
                    eprintln!("Could not save history before shutdown: {error:#}")
                }
                Either::Right(_) => eprintln!("Timed out while saving history before shutdown."),
                _ => (),
            }
            app.gtk.quit();
        });
    }

    fn test_notification(&self) {
        let note = gio::Notification::new("Hntfy test notification");
        note.set_body(Some("Desktop notifications are working."));
        note.set_icon(&gio::ThemedIcon::new(APP_ID));
        self.gtk.send_notification(Some("test"), &note);
    }

    fn notify(&self, topic: &Topic, message: &Message) {
        let preview = topic.preview;
        let title = if !preview {
            "New message"
        } else if message.title.trim().is_empty() {
            topic.label()
        } else {
            message.title.trim()
        };
        let note = gio::Notification::new(&notification_text(title));
        if preview {
            let source = format!("{} · {}", topic.label(), topic.server_label());
            let body = if message.body.is_empty() {
                source
            } else {
                format!("{}\n{source}", crate::model::clean(&message.body, 2048))
            };
            note.set_body(Some(&notification_text(&body)));
        }
        note.set_icon(&gio::ThemedIcon::new(APP_ID));
        note.set_priority(match message.priority {
            1 | 2 => gio::NotificationPriority::Low,
            4 => gio::NotificationPriority::High,
            5 => gio::NotificationPriority::Urgent,
            _ => gio::NotificationPriority::Normal,
        });
        note.set_default_action_and_target_value(
            "app.open-message",
            Some(&(&topic.id, &message.id).to_variant()),
        );
        if preview {
            let links = [
                ("Open link", message.click.as_str()),
                ("Open attachment", message.attachment.as_str()),
            ];
            for (label, url) in message
                .actions
                .iter()
                .map(|action| (action.label.as_str(), action.url.as_str()))
                .chain(links)
                .filter_map(|(label, url)| web_link(url).map(|link| (label, link)))
                .take(3)
            {
                note.add_button_with_target_value(
                    &notification_text(label),
                    "app.open-link",
                    Some(&url.to_variant()),
                );
            }
        }
        self.gtk
            .send_notification(Some(&topic.notification_id(message)), &note);
    }

    pub fn open_link(self: &Rc<Self>, url: &str) {
        let Some(url) = web_link(url) else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Err(err) =
                gio::AppInfo::launch_default_for_uri_future(&url, gio::AppLaunchContext::NONE).await
                && let Some(app) = weak.upgrade()
            {
                app.toast(&err.to_string());
            }
        });
    }
}

fn notification_text(text: &str) -> String {
    text.replace('&', "＆")
        .replace('<', "＜")
        .replace('>', "＞")
        .replace('\0', "")
}
