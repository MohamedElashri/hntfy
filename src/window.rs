use crate::{
    app::App,
    dialogs,
    inbox::SearchMatches,
    model::{Message, PRIORITIES, Topic, WebAction, web_link},
    subscriptions::Status,
    widgets::*,
};
use adw::prelude::*;
use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
    collections::{HashMap, HashSet},
    rc::{Rc, Weak},
    sync::Arc,
};

const PAGE: usize = 60;
const INBOX_ICON: &str = "mail-unread-symbolic";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Unread,
    High,
}

struct TopicRow {
    id: String,
    row: gtk::ListBoxRow,
    unread: gtk::Label,
    disconnected: gtk::Image,
    counts: Cell<SidebarCounts>,
    notice: RefCell<String>,
}

#[derive(Clone, Copy, Default)]
struct SidebarCounts {
    online: usize,
    errors: usize,
    warnings: usize,
    unread: usize,
}

impl SidebarCounts {
    fn update(&mut self, previous: Self, next: Self) {
        self.online = self.online - previous.online + next.online;
        self.errors = self.errors - previous.errors + next.errors;
        self.warnings = self.warnings - previous.warnings + next.warnings;
        self.unread = self.unread - previous.unread + next.unread;
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    topic: Topic,
    message: Arc<Message>,
}

struct RenderedRow {
    row: gtk::ListBoxRow,
    message_id: String,
    read: bool,
    topic_label: String,
    show_topic: bool,
}

pub struct View {
    pub window: adw::ApplicationWindow,
    app: Weak<App>,
    overlay: adw::ToastOverlay,
    split: adw::OverlaySplitView,
    heading: adw::WindowTitle,
    search: gtk::SearchEntry,
    search_bar: gtk::SearchBar,
    search_button: gtk::Button,
    quiet: gtk::ToggleButton,
    saving_quiet: Cell<bool>,
    filters: gtk::Box,
    topic_settings: gtk::Button,
    compose: gtk::Button,
    compact_compose: gtk::Button,
    add_topic: gtk::Button,
    sidebar_toggle: gtk::Button,
    sidebar_close: gtk::Button,
    back: gtk::Button,
    inbox_list: gtk::ListBox,
    inbox_row: gtk::ListBoxRow,
    inbox_unread: gtk::Label,
    topics: gtk::ListBox,
    topic_rows: RefCell<Vec<TopicRow>>,
    sidebar_counts: Cell<SidebarCounts>,
    body_loads: RefCell<HashSet<(String, String)>>,
    body_failures: RefCell<HashSet<(String, String)>>,
    overall_icon: gtk::Image,
    overall_status: gtk::Label,
    connection_notice: gtk::Box,
    connection_text: gtk::Label,
    feed: gtk::Box,
    pages: gtk::Stack,
    empty_title: gtk::Label,
    empty_description: gtk::Label,
    empty_add: gtk::Button,
    messages: gtk::ListBox,
    message_scroll: gtk::ScrolledWindow,
    more: gtk::Button,
    content: gtk::Stack,
    reader_scroll: gtk::ScrolledWindow,
    reader_contents: gtk::Box,
    selected: RefCell<Option<String>>,
    opened: RefCell<Option<String>>,
    reader_entry: RefCell<Option<Entry>>,
    message_keys: RefCell<Vec<(String, String)>>,
    rendered_rows: RefCell<HashMap<String, RenderedRow>>,
    row_dates: RefCell<HashMap<gtk::ListBoxRow, i64>>,
    search_matches: RefCell<SearchMatches>,
    filter: Cell<Filter>,
    limit: Cell<usize>,
}

impl View {
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let window = adw::ApplicationWindow::builder()
            .application(&app.gtk)
            .title("Hntfy")
            .default_width(940)
            .default_height(680)
            .width_request(360)
            .height_request(420)
            .build();
        let split = adw::OverlaySplitView::builder()
            .min_sidebar_width(190.0)
            .max_sidebar_width(220.0)
            .sidebar_width_fraction(0.23)
            .enable_hide_gesture(true)
            .build();
        let overlay = adw::ToastOverlay::new();
        overlay.set_child(Some(&split));
        window.set_content(Some(&overlay));

        let sidebar = column(0);
        let sidebar_header = adw::HeaderBar::builder()
            .title_widget(&adw::WindowTitle::new("Hntfy", ""))
            .show_end_title_buttons(false)
            .build();
        let sidebar_close = icon_button("sidebar-show-symbolic", "Hide subscriptions", None);
        sidebar_close.set_visible(false);
        sidebar_header.pack_end(&sidebar_close);
        sidebar.append(&sidebar_header);
        let inbox_list = navigation_list();
        let inbox_row = gtk::ListBoxRow::new();
        let inbox_content = row(11);
        inbox_content.add_css_class("nav-row");
        inbox_content.append(&image(INBOX_ICON, 17));
        let inbox_label = label("All notifications", &["heading"]);
        inbox_label.set_hexpand(true);
        inbox_content.append(&inbox_label);
        let inbox_unread = label("", &["caption", "dim-label"]);
        inbox_content.append(&inbox_unread);
        inbox_row.set_child(Some(&inbox_content));
        inbox_list.append(&inbox_row);
        sidebar.append(&inbox_list);
        let topic_section = row(0);
        topic_section.add_css_class("sidebar-section");
        let topic_title = label("Topics", &["caption", "heading", "dim-label"]);
        topic_title.set_hexpand(true);
        topic_section.append(&topic_title);
        let add_topic = icon_button(
            "list-add-symbolic",
            "Add topic (Ctrl+N)",
            Some("app.subscribe"),
        );
        topic_section.append(&add_topic);
        sidebar.append(&topic_section);
        let topics = navigation_list();
        sidebar.append(
            &gtk::ScrolledWindow::builder()
                .child(&topics)
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
        );
        let footer = row(9);
        footer.add_css_class("sidebar-footer");
        let overall_icon = image("network-idle-symbolic", 16);
        let overall_status = compact_label("", &["caption", "dim-label"]);
        overall_status.set_hexpand(true);
        footer.append(&overall_icon);
        footer.append(&overall_status);
        footer.append(&icon_button(
            "emblem-system-symbolic",
            "Preferences (Ctrl+,)",
            Some("app.preferences"),
        ));
        sidebar.append(&footer);
        split.set_sidebar(Some(&sidebar));

        let toolbar = adw::ToolbarView::builder()
            .top_bar_style(adw::ToolbarStyle::Flat)
            .build();
        let heading = adw::WindowTitle::new("Notifications", "");
        let header = adw::HeaderBar::builder().title_widget(&heading).build();
        let sidebar_toggle = icon_button("sidebar-show-symbolic", "Toggle subscriptions", None);
        let back = icon_button(
            "go-previous-symbolic",
            "Back to messages (Alt+Left)",
            Some("app.go-back"),
        );
        header.pack_start(&sidebar_toggle);
        header.pack_start(&back);
        let compose = text_button("document-send-symbolic", "Publish", Some("app.publish"));
        compose.set_tooltip_text(Some("Publish message (Ctrl+P)"));
        let compact_compose = icon_button(
            "document-send-symbolic",
            "Publish message (Ctrl+P)",
            Some("app.publish"),
        );
        compact_compose.set_visible(false);
        let menu = gio::Menu::new();
        for (title, action) in [
            ("Preferences", "app.preferences"),
            ("Test notification", "app.test-notification"),
            ("Quit", "app.quit"),
        ] {
            menu.append(Some(title), Some(action));
        }
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .menu_model(&menu)
                .tooltip_text("Main menu")
                .css_classes(["flat"])
                .build(),
        );
        header.pack_end(&compose);
        header.pack_end(&compact_compose);
        let quiet = gtk::ToggleButton::builder()
            .icon_name("notifications-disabled-symbolic")
            .css_classes(["flat"])
            .build();
        quiet.update_property(&[gtk::accessible::Property::Label("Do Not Disturb")]);
        header.pack_end(&quiet);
        let search_button = icon_button(
            "system-search-symbolic",
            "Search (Ctrl+F)",
            Some("app.search"),
        );
        header.pack_end(&search_button);
        toolbar.add_top_bar(&header);

        let feed = column(0);
        feed.add_css_class("feed");
        let controls = row(8);
        controls.add_css_class("feed-controls");
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search messages")
            .search_delay(100)
            .hexpand(true)
            .tooltip_text("Search messages (Ctrl+F)")
            .build();
        let topic_settings = icon_button("emblem-system-symbolic", "Topic settings", None);
        topic_settings.set_valign(gtk::Align::Center);
        let search_bar = gtk::SearchBar::builder()
            .show_close_button(true)
            .child(&search)
            .build();
        search_bar.connect_entry(&search);
        feed.append(&search_bar);
        let filters = row(0);
        filters.set_halign(gtk::Align::Start);
        filters.add_css_class("linked");
        let all = gtk::ToggleButton::builder()
            .label("All")
            .active(true)
            .build();
        let unread = gtk::ToggleButton::builder()
            .label("Unread")
            .group(&all)
            .build();
        let high = gtk::ToggleButton::builder()
            .label("High priority")
            .group(&all)
            .build();
        for button in [&all, &unread, &high] {
            filters.append(button);
        }
        controls.append(&filters);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        controls.append(&spacer);
        controls.append(&icon_button(
            "mail-mark-read-symbolic",
            "Mark all as read",
            Some("app.mark-all-read"),
        ));
        controls.append(&topic_settings);
        feed.append(
            &adw::Clamp::builder()
                .maximum_size(920)
                .tightening_threshold(650)
                .child(&controls)
                .build(),
        );
        let connection_notice = row(8);
        connection_notice.add_css_class("connection-notice");
        let connection_text = label("", &["caption"]);
        wrap(&connection_text);
        connection_text.set_hexpand(true);
        connection_notice.append(&image("network-error-symbolic", 16));
        connection_notice.append(&connection_text);
        let reconnect = icon_button("view-refresh-symbolic", "Reconnect", None);
        connection_notice.append(&reconnect);
        feed.append(&connection_notice);
        let pages = gtk::Stack::builder()
            .vexpand(true)
            .vhomogeneous(false)
            .build();
        let empty = column(8);
        empty.set_halign(gtk::Align::Center);
        empty.set_valign(gtk::Align::Center);
        empty.set_vexpand(true);
        empty.add_css_class("feed-empty");
        let empty_title = label("", &["title-3"]);
        empty_title.set_halign(gtk::Align::Center);
        let empty_description = label("", &["dim-label"]);
        wrap(&empty_description);
        empty_description.set_max_width_chars(36);
        empty_description.set_justify(gtk::Justification::Center);
        let empty_add = text_button("list-add-symbolic", "Add topic", Some("app.subscribe"));
        empty_add.set_halign(gtk::Align::Center);
        empty.append(&empty_title);
        empty.append(&empty_description);
        empty.append(&empty_add);
        pages.add_named(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&empty)
                .build(),
            Some("empty"),
        );
        let history = column(10);
        history.add_css_class("history");
        let messages = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["message-list"])
            .build();
        history.append(&messages);
        let more = gtk::Button::builder()
            .label("Show more")
            .halign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        history.append(&more);
        let message_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(
                &adw::Clamp::builder()
                    .maximum_size(920)
                    .tightening_threshold(650)
                    .child(&history)
                    .build(),
            )
            .build();
        pages.add_named(&message_scroll, Some("messages"));
        feed.append(&pages);
        let content = gtk::Stack::builder()
            .vhomogeneous(false)
            .hhomogeneous(false)
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(110)
            .build();
        content.add_named(&feed, Some("timeline"));
        let reader_contents = column(0);
        reader_contents.add_css_class("reader-content");
        let reader_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(
                &adw::Clamp::builder()
                    .maximum_size(780)
                    .tightening_threshold(610)
                    .child(&reader_contents)
                    .build(),
            )
            .build();
        content.add_named(&reader_scroll, Some("details"));
        toolbar.set_content(Some(&content));
        split.set_content(Some(&toolbar));

        let view = Rc::new(Self {
            window,
            app: Rc::downgrade(app),
            overlay,
            split,
            heading,
            search,
            search_bar,
            search_button,
            quiet,
            saving_quiet: Cell::default(),
            filters,
            topic_settings,
            compose,
            compact_compose,
            add_topic,
            sidebar_toggle,
            sidebar_close,
            back,
            inbox_list,
            inbox_row,
            inbox_unread,
            topics,
            topic_rows: RefCell::default(),
            sidebar_counts: Cell::default(),
            body_loads: RefCell::default(),
            body_failures: RefCell::default(),
            overall_icon,
            overall_status,
            connection_notice,
            connection_text,
            feed,
            pages,
            empty_title,
            empty_description,
            empty_add,
            messages,
            message_scroll,
            more,
            content,
            reader_scroll,
            reader_contents,
            selected: RefCell::default(),
            opened: RefCell::default(),
            reader_entry: RefCell::default(),
            message_keys: RefCell::default(),
            rendered_rows: RefCell::default(),
            row_dates: RefCell::default(),
            search_matches: RefCell::default(),
            filter: Cell::new(Filter::All),
            limit: Cell::new(PAGE),
        });
        view.connect(
            reconnect,
            [
                (all, Filter::All),
                (unread, Filter::Unread),
                (high, Filter::High),
            ],
        );
        view
    }

    fn connect(self: &Rc<Self>, reconnect: gtk::Button, filters: [(gtk::ToggleButton, Filter); 3]) {
        let weak = Rc::downgrade(self);
        self.inbox_list.connect_row_activated(move |_, _| {
            if let Some(view) = weak.upgrade() {
                view.select(None);
            }
        });
        let weak = Rc::downgrade(self);
        self.topics.connect_row_activated(move |_, row| {
            if let Some(view) = weak.upgrade() {
                let selected = view
                    .topic_rows
                    .borrow()
                    .get(row.index() as usize)
                    .map(|row| row.id.clone());
                view.select(selected);
            }
        });
        let weak = Rc::downgrade(self);
        self.messages.set_header_func(move |row, previous| {
            if let Some(view) = weak.upgrade() {
                view.set_day_heading(row, previous);
            }
        });
        let weak = Rc::downgrade(self);
        self.messages.connect_row_activated(move |_, row| {
            if let Some(view) = weak.upgrade() {
                view.open_row(row.index() as usize);
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_activate(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_row(0);
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_search_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.reset_results();
            }
        });
        for (button, filter) in filters {
            let weak = Rc::downgrade(self);
            button.connect_toggled(move |button| {
                if button.is_active()
                    && let Some(view) = weak.upgrade()
                {
                    view.filter.set(filter);
                    view.reset_results();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.more.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.limit.set(view.limit.get() + PAGE);
                view.render_inbox();
            }
        });
        let weak = Rc::downgrade(self);
        self.topic_settings.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(app) = view.app.upgrade()
                && let Some(id) = view.selected_id()
            {
                let topic = app.profile.state().find(&id).map(|sub| sub.config.clone());
                if topic.is_some() {
                    dialogs::topic(&app, &view, topic);
                }
            }
        });
        let weak = Rc::downgrade(self);
        reconnect.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(app) = view.app.upgrade()
                && let Some(id) = view.selected_id()
            {
                app.reconnect(&id);
            }
        });
        let weak = self.split.downgrade();
        self.sidebar_toggle.connect_clicked(move |_| {
            if let Some(split) = weak.upgrade() {
                split.set_show_sidebar(!split.shows_sidebar());
            }
        });
        let weak = self.split.downgrade();
        self.sidebar_close.connect_clicked(move |_| {
            if let Some(split) = weak.upgrade() {
                split.set_show_sidebar(false);
            }
        });

        let weak = Rc::downgrade(self);
        self.quiet.connect_toggled(move |button| {
            if let Some(view) = weak.upgrade() {
                view.set_quiet(button.is_active());
            }
        });
        let weak = Rc::downgrade(self);
        self.search_bar
            .connect_search_mode_enabled_notify(move |bar| {
                if !bar.is_search_mode()
                    && let Some(view) = weak.upgrade()
                {
                    view.search.set_text("");
                }
            });

        let narrow = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 620sp").expect("valid breakpoint"),
        );
        narrow.add_setter(&self.split, "collapsed", Some(&true.to_value()));
        narrow.add_setter(&self.split, "show-sidebar", Some(&false.to_value()));
        narrow.add_setter(&self.sidebar_close, "visible", Some(&true.to_value()));
        narrow.add_setter(&self.compose, "visible", Some(&false.to_value()));
        narrow.add_setter(&self.compact_compose, "visible", Some(&true.to_value()));
        self.window.add_breakpoint(narrow);
    }

    fn set_quiet(self: &Rc<Self>, enabled: bool) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        if self.saving_quiet.get() || app.profile.state().settings.quiet == enabled {
            return;
        }
        let weak = Rc::downgrade(self);
        let owner = app.clone();
        self.saving_quiet.set(true);
        self.quiet.set_sensitive(false);
        if !owner.run_operation(async move {
            let result = app.set_quiet(enabled).await;
            if let Some(view) = weak.upgrade() {
                view.saving_quiet.set(false);
                view.render_summary();
                if let Err(error) = &result {
                    view.toast(&format!("Could not change Do Not Disturb. {error}"), 5);
                }
            }
            result.is_ok()
        }) {
            self.saving_quiet.set(false);
            self.render_summary();
        }
    }

    pub fn selected_id(&self) -> Option<String> {
        self.selected.borrow().clone()
    }

    pub fn select(&self, id: Option<String>) {
        self.selected.replace(id);
        self.opened.take();
        self.select_row();
        self.reset_results();
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
    }

    fn select_row(&self) {
        if let Some(id) = self.selected_id() {
            self.inbox_list.unselect_all();
            let rows = self.topic_rows.borrow();
            self.topics
                .select_row(rows.iter().find(|row| row.id == id).map(|row| &row.row));
        } else {
            self.topics.unselect_all();
            self.inbox_list.select_row(Some(&self.inbox_row));
        }
    }

    pub fn toast(&self, message: &str, timeout: u32) {
        let toast = adw::Toast::builder()
            .title(message)
            .timeout(timeout)
            .use_markup(false)
            .build();
        self.overlay.add_toast(toast);
    }

    pub fn focus_search(&self) {
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
        if self.opened.take().is_some() {
            self.render_inbox();
        }
        if self.search_button.is_sensitive() {
            self.search_bar.set_search_mode(true);
            self.search.grab_focus();
        }
    }

    fn reset_results(&self) {
        self.limit.set(PAGE);
        self.render_inbox();
        self.message_scroll.vadjustment().set_value(0.0);
    }

    pub fn render_sidebar(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let state = app.profile.state();
        clear_list(&self.topics);
        let mut labels = HashMap::new();
        for sub in &state.subscriptions {
            *labels.entry(sub.config.label()).or_insert(0) += 1;
        }
        let rows: Vec<_> = state
            .subscriptions
            .iter()
            .map(|sub| {
                let topic = &sub.config;
                let widget = gtk::ListBoxRow::new();
                let content = row(9);
                content.add_css_class("nav-row");
                content.append(&image(
                    if topic.muted {
                        "notifications-disabled-symbolic"
                    } else {
                        "folder-symbolic"
                    },
                    16,
                ));
                let details = column(2);
                details.set_hexpand(true);
                details.append(&compact_label(topic.label(), &[]));
                if labels[topic.label()] > 1 {
                    details.append(&compact_label(
                        topic.server_label(),
                        &["caption", "dim-label"],
                    ));
                }
                content.append(&details);
                let unread = label("", &["caption", "dim-label"]);
                let disconnected = image("network-error-symbolic", 14);
                content.append(&unread);
                content.append(&disconnected);
                widget.set_child(Some(&content));
                self.topics.append(&widget);
                TopicRow {
                    id: topic.id.clone(),
                    row: widget,
                    unread,
                    disconnected,
                    counts: Cell::default(),
                    notice: RefCell::default(),
                }
            })
            .collect();
        self.add_topic
            .set_sensitive(!app.starting() && app.profile.error().is_none());
        self.compose.set_sensitive(!rows.is_empty());
        self.compact_compose.set_sensitive(!rows.is_empty());
        self.topic_rows.replace(rows);
        self.sidebar_counts.set(SidebarCounts::default());
        self.select_row();
        self.render_status();
    }

    pub fn render_status(&self) {
        let rows = self.topic_rows.borrow();
        self.render_topics(rows.iter().map(|row| row.id.as_str()));
    }

    pub fn render_topics<'a>(&self, ids: impl Iterator<Item = &'a str>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let rows = self.topic_rows.borrow();
        let state = app.profile.state();
        let mut totals = self.sidebar_counts.get();
        for id in ids {
            let Some(index) = state.index(id) else {
                continue;
            };
            let Some(row) = rows.get(index).filter(|row| row.id == id) else {
                continue;
            };
            let sub = &state.subscriptions[index];
            let status = app.subscriptions.status(id);
            let connection = status.as_ref().map_or("Offline", Status::description);
            let error = matches!(status, Some(Status::Error(_) | Status::Retrying(_)));
            let mut notices = Vec::new();
            if let Some(history) = app.profile.history_warning(id) {
                notices.push(history);
            }
            if sub.history.replay_truncated {
                notices.push(
                    "History replay was incomplete. Some missed messages may be absent.".into(),
                );
            }
            if sub.history.pending_replay.is_some() {
                notices.push(
                    "Catching up is delayed. Hntfy will retry while live delivery continues."
                        .into(),
                );
            }
            if sub.history.replay_dedup_limited {
                notices.push("This topic exceeded the local replay tracking limit. Some messages may repeat after reconnecting.".into());
            }
            if let Some(offset) = sub.history.clock_skew {
                notices.push(format!(
                    "The server’s clock differs by about {} minutes.",
                    offset.unsigned_abs() / 60
                ));
            }
            let skipped = app.subscriptions.skipped(id);
            if skipped > 0 {
                notices.push(if skipped == 1 {
                    "One oversized message was skipped.".into()
                } else {
                    format!("{skipped} oversized messages were skipped.")
                });
            }
            let warning = !notices.is_empty();
            let unread = sub
                .history
                .messages
                .iter()
                .filter(|message| !message.read)
                .count();
            let next = SidebarCounts {
                online: usize::from(matches!(status, Some(Status::Online))),
                errors: usize::from(error),
                warnings: usize::from(warning),
                unread,
            };
            totals.update(row.counts.replace(next), next);
            row.disconnected.set_visible(error || warning);
            row.row.set_tooltip_text(Some(
                &std::iter::once(connection)
                    .chain(notices.iter().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
            if error {
                notices.insert(0, connection.to_owned());
            }
            row.notice.replace(notices.join("\n"));
            row.unread.set_visible(unread > 0);
            row.unread.set_label(&unread.to_string());
        }
        self.sidebar_counts.set(totals);
        self.render_summary();
    }

    pub fn render_summary(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let rows = self.topic_rows.borrow();
        let state = app.profile.state();
        let quiet = state.settings.quiet;
        if !self.saving_quiet.get() {
            self.quiet.set_active(quiet);
            self.quiet
                .set_sensitive(!app.starting() && app.profile.error().is_none());
        }
        self.quiet.set_tooltip_text(Some(if self.quiet.is_active() {
            "Turn off Do Not Disturb"
        } else {
            "Turn on Do Not Disturb"
        }));
        let SidebarCounts {
            online,
            errors,
            warnings,
            unread,
        } = self.sidebar_counts.get();
        let selected_notice = self
            .selected_id()
            .as_deref()
            .and_then(|id| {
                state
                    .index(id)
                    .and_then(|index| rows.get(index))
                    .filter(|row| row.id == id)
            })
            .map_or_else(String::new, |row| row.notice.borrow().clone());
        let footer = if quiet {
            "Do Not Disturb".into()
        } else if rows.is_empty() {
            String::new()
        } else if online == rows.len() && warnings > 0 {
            "Topic warnings".into()
        } else if online == rows.len() {
            "All topics connected".into()
        } else {
            format!("{online} of {} connected", rows.len())
        };
        self.overall_status.set_label(&footer);
        self.overall_icon.set_visible(!footer.is_empty());
        self.overall_icon.set_icon_name(Some(if quiet {
            "notifications-disabled-symbolic"
        } else if errors > 0 || warnings > 0 {
            "network-error-symbolic"
        } else if online > 0 {
            "network-transmit-receive-symbolic"
        } else {
            "network-idle-symbolic"
        }));
        self.connection_notice
            .set_visible(!selected_notice.is_empty());
        self.connection_text.set_label(&selected_notice);
        self.inbox_unread.set_visible(unread > 0);
        self.inbox_unread.set_label(&if unread > 999 {
            "999+".to_owned()
        } else {
            unread.to_string()
        });
    }

    fn request_bodies(self: &Rc<Self>, scope: impl Iterator<Item = (String, String)>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let mut requests = HashMap::<String, Vec<String>>::new();
        let mut pending = self.body_loads.borrow_mut();
        let failed = self.body_failures.borrow();
        for key in scope {
            if !failed.contains(&key) && pending.insert(key.clone()) {
                requests.entry(key.0).or_default().push(key.1);
            }
        }
        if requests.is_empty() {
            return;
        }
        let keys: Vec<_> = requests
            .iter()
            .flat_map(|(topic, ids)| ids.iter().map(move |id| (topic.clone(), id.clone())))
            .collect();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let missing = app.profile.load_bodies(requests).await;
            if let Some(view) = weak.upgrade() {
                let mut pending = view.body_loads.borrow_mut();
                for key in keys {
                    pending.remove(&key);
                }
                drop(pending);
                if !missing.is_empty() {
                    view.reader_entry.take();
                    view.body_failures.borrow_mut().extend(missing);
                }
                view.render_inbox();
            }
        });
    }

    pub fn render_inbox(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let state = app.profile.state();
        let selected = self.selected_id();
        let mut opened = self.opened.borrow().clone();
        let mut search = self.search_matches.borrow_mut();
        search.refine(
            &self.search.text(),
            state.subscriptions.iter().map(|sub| &sub.config.id),
        );
        let searching = search.active();
        let filter = self.filter.get();
        let mut entries = Vec::new();
        let mut results = Vec::new();
        let mut requests = Vec::new();
        for sub in state
            .subscriptions
            .iter()
            .filter(|sub| selected.as_ref().is_none_or(|id| sub.config.id == *id))
        {
            let matches = search.topic(&sub.config, &sub.history.messages);
            for message in &sub.history.messages {
                let index = entries.len();
                entries.push((&sub.config, message));
                if (filter == Filter::Unread && message.read)
                    || (filter == Filter::High && message.priority < 4)
                {
                    continue;
                }
                if searching && message.body_preview.is_some() {
                    requests.push((sub.config.id.clone(), message.id.clone()));
                }
                if matches.is_none_or(|matched| matched.get(&message.id).copied().unwrap_or(false))
                {
                    results.push(((Reverse(message.time), index), &sub.config, message));
                }
            }
        }
        drop(search);
        let limit = self.limit.get();
        let has_more = results.len() > limit;
        if has_more {
            results.select_nth_unstable_by_key(limit, |(order, _, _)| *order);
            results.truncate(limit);
        }
        results.sort_unstable_by_key(|(order, _, _)| *order);
        self.topic_settings.set_visible(selected.is_some());
        self.search_button.set_sensitive(!entries.is_empty());
        self.filters.set_visible(!entries.is_empty());
        if let Some(action) = app
            .gtk
            .lookup_action("mark-all-read")
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_enabled(entries.iter().any(|(_, message)| !message.read));
        }
        let entry = opened
            .as_ref()
            .and_then(|opened| {
                entries
                    .iter()
                    .find(|(topic, message)| topic.notification_id(message) == *opened)
            })
            .map(|(topic, message)| Entry {
                topic: (*topic).clone(),
                message: (*message).clone(),
            });
        if entry.is_none() {
            self.opened.take();
            opened = None;
        }
        if let Some(entry) = &entry
            && entry.message.body_preview.is_some()
        {
            requests.push((entry.topic.id.clone(), entry.message.id.clone()));
        }
        if let Some(view) = app.view() {
            view.request_bodies(requests.into_iter());
        }
        self.render_reader(entry);
        self.render_summary();
        self.update_layout();
        if results.is_empty() {
            let (title, details) = if app.starting() {
                ("Loading subscriptions…", "")
            } else if searching && !self.body_loads.borrow().is_empty() {
                ("Searching messages…", "")
            } else if state.subscriptions.is_empty() {
                ("No topics", "")
            } else if !entries.is_empty() && searching {
                (
                    "No matching messages",
                    "Try a different search or change the filter.",
                )
            } else if !entries.is_empty() && filter == Filter::High {
                ("No high-priority messages", "")
            } else if !entries.is_empty() && filter == Filter::Unread {
                ("No unread messages", "")
            } else {
                ("No messages", "")
            };
            self.empty_title.set_label(title);
            self.empty_description.set_label(details);
            self.empty_description.set_visible(!details.is_empty());
            self.empty_add.set_visible(
                !app.starting() && state.subscriptions.is_empty() && app.profile.error().is_none(),
            );
            self.render_results(&[], None, selected.is_none(), false);
            self.pages.set_visible_child_name("empty");
        } else {
            let results: Vec<_> = results
                .into_iter()
                .map(|(_, topic, message)| (topic, message.as_ref()))
                .collect();
            self.render_results(&results, opened.as_deref(), selected.is_none(), has_more);
            self.pages.set_visible_child_name("messages");
        }
    }

    fn set_day_heading(&self, row: &gtk::ListBoxRow, previous: Option<&gtk::ListBoxRow>) {
        let dates = self.row_dates.borrow();
        let date_for = |row| {
            dates
                .get(row)
                .and_then(|time| glib::DateTime::from_unix_local(*time).ok())
        };
        let date = date_for(row);
        let same_day = previous.is_some_and(|previous| match (date.as_ref(), date_for(previous)) {
            (Some(date), Some(previous)) => {
                date.year() == previous.year() && date.day_of_year() == previous.day_of_year()
            }
            (None, None) => true,
            _ => false,
        });
        if same_day {
            row.set_header(None::<&gtk::Widget>);
            return;
        }
        let title = date.map_or_else(
            || "Unknown date".to_owned(),
            |date| {
                let today = glib::DateTime::now_local().expect("local time");
                let yesterday = today.add_days(-1).expect("yesterday");
                day_label(&date, &today, &yesterday)
            },
        );
        row.set_header(Some(&label(
            &title,
            &["caption", "heading", "dim-label", "day-heading"],
        )));
    }

    fn render_results(
        &self,
        entries: &[(&Topic, &Message)],
        opened: Option<&str>,
        show_topic: bool,
        has_more: bool,
    ) {
        let position = self.message_scroll.vadjustment().value();
        let focus = gtk::prelude::GtkWindowExt::focus(&self.window)
            .and_then(|widget| {
                widget
                    .clone()
                    .downcast::<gtk::ListBoxRow>()
                    .ok()
                    .or_else(|| {
                        widget
                            .ancestor(gtk::ListBoxRow::static_type())
                            .and_downcast()
                    })
            })
            .filter(|row| row.parent().is_some_and(|parent| parent == self.messages));
        let mut cached = self.rendered_rows.borrow_mut();
        let focused_key = focus.as_ref().and_then(|row| {
            cached
                .iter()
                .find(|(_, entry)| &entry.row == row)
                .map(|(key, _)| key.clone())
        });
        let desired: Vec<_> = entries
            .iter()
            .map(|(topic, message)| topic.notification_id(message))
            .collect();
        let visible: HashSet<_> = desired.iter().map(String::as_str).collect();
        cached.retain(|key, entry| {
            let keep = visible.contains(key.as_str());
            if !keep {
                self.messages.remove(&entry.row);
                self.row_dates.borrow_mut().remove(&entry.row);
            }
            keep
        });
        let mut keys = self.message_keys.borrow_mut();
        keys.clear();
        let mut opened_row = None;
        let mut focus_row = None;
        for (index, ((topic, message), key)) in entries.iter().zip(desired).enumerate() {
            let needs_row = cached.get(&key).is_none_or(|entry| {
                entry.message_id != message.id
                    || entry.read != message.read
                    || entry.topic_label != topic.label()
                    || entry.show_topic != show_topic
            });
            if needs_row {
                if let Some(old) = cached.remove(&key) {
                    self.messages.remove(&old.row);
                    self.row_dates.borrow_mut().remove(&old.row);
                }
                let row = message_row(topic, message, show_topic);
                self.row_dates
                    .borrow_mut()
                    .insert(row.clone(), message.time);
                self.messages.insert(&row, index as i32);
                cached.insert(
                    key.clone(),
                    RenderedRow {
                        row,
                        message_id: message.id.clone(),
                        read: message.read,
                        topic_label: topic.label().into(),
                        show_topic,
                    },
                );
            }
            let entry = cached.get_mut(&key).expect("the visible row is cached");
            if entry.row.index() != index as i32 {
                self.messages.remove(&entry.row);
                self.messages.insert(&entry.row, index as i32);
            }
            if opened == Some(key.as_str()) {
                opened_row = Some(entry.row.clone());
            }
            if focused_key.as_ref() == Some(&key) {
                focus_row = Some(entry.row.clone());
            }
            keys.push((topic.id.clone(), message.id.clone()));
        }
        if self.messages.selected_row() != opened_row {
            self.messages.select_row(opened_row.as_ref());
        }
        self.more.set_visible(has_more);
        if self.content.visible_child().as_ref() == Some(self.feed.upcast_ref())
            && focus_row != focus
            && let Some(row) = focus_row
        {
            row.grab_focus();
        }
        self.message_scroll.vadjustment().set_value(position);
    }

    fn render_reader(&self, entry: Option<Entry>) {
        if *self.reader_entry.borrow() == entry {
            return;
        }
        while let Some(child) = self.reader_contents.first_child() {
            self.reader_contents.remove(&child);
        }
        self.reader_entry.replace(entry.clone());
        let Some(Entry { topic, message }) = entry else {
            return;
        };
        let head = row(12);
        let info = column(5);
        info.set_hexpand(true);
        let title = label(
            if message.title.trim().is_empty() {
                topic.label()
            } else {
                message.title.trim()
            },
            &["title-2"],
        );
        wrap(&title);
        info.append(&title);
        let source = label(
            &format!("{}/{}", topic.server_label(), topic.topic),
            &["dim-label"],
        );
        source.set_selectable(true);
        wrap(&source);
        info.append(&source);
        let date = glib::DateTime::from_unix_local(message.time)
            .ok()
            .and_then(|time| time.format("%b %e, %Y · %H:%M").ok());
        let priority = priority_name(message.priority);
        let metadata = match (date, priority) {
            (Some(date), Some(priority)) if message.priority != 3 => {
                format!("{date} · {priority} priority")
            }
            (Some(date), _) => date.to_string(),
            _ => String::new(),
        };
        if !metadata.is_empty() {
            info.append(&label(&metadata, &["caption", "dim-label"]));
        }
        if !message.tags.is_empty() {
            let tags = label(&message.tags.join(", "), &["caption", "dim-label"]);
            wrap(&tags);
            info.append(&tags);
        }
        head.append(&info);
        let copy = icon_button("edit-copy-symbolic", "Copy message", None);
        copy.set_valign(gtk::Align::Start);
        copy.set_sensitive(!message.body.is_empty());
        let body = message.body.clone();
        let weak = self.app.clone();
        copy.connect_clicked(move |button| {
            button.clipboard().set_text(&body);
            if let Some(app) = weak.upgrade() {
                app.toast("Message copied");
            }
        });
        head.append(&copy);
        self.reader_contents.append(&head);
        self.reader_contents.append(
            &gtk::Separator::builder()
                .css_classes(["reader-rule"])
                .build(),
        );
        if message.body_preview.is_some() {
            let unavailable = self
                .body_failures
                .borrow()
                .contains(&(topic.id.clone(), message.id.clone()));
            self.reader_contents.append(&label(
                if unavailable {
                    "Could not load this message’s body."
                } else {
                    "Loading message…"
                },
                &["dim-label"],
            ));
        } else if !message.body.is_empty() {
            let text = label(&message.body, &[]);
            wrap(&text);
            text.set_selectable(true);
            self.reader_contents.append(&text);
        }
        if message.body_truncated {
            let truncated = label(
                "Message shortened to Hntfy’s 64 KiB local limit.",
                &["caption", "warning"],
            );
            wrap(&truncated);
            self.reader_contents.append(&truncated);
        }
        let mut actions = message.actions.clone();
        if !message.click.is_empty() {
            actions.push(WebAction {
                label: "Open message link".into(),
                url: message.click.clone(),
            });
        }
        if !message.attachment.is_empty() {
            actions.push(WebAction {
                label: if message.attachment_name.is_empty() {
                    "Open attachment".into()
                } else {
                    message.attachment_name.clone()
                },
                url: message.attachment.clone(),
            });
        }
        if !actions.is_empty() {
            let buttons = column(8);
            buttons.add_css_class("reader-actions");
            for action in actions {
                let Some(url) = web_link(&action.url) else {
                    continue;
                };
                let button =
                    text_button("insert-link-symbolic", &action.label, Some("app.open-link"));
                button.set_action_target_value(Some(&url.to_variant()));
                button.set_halign(gtk::Align::Start);
                buttons.append(&button);
            }
            self.reader_contents.append(&buttons);
        }
        self.reader_scroll.vadjustment().set_value(0.0);
    }

    fn open_row(&self, index: usize) {
        let key = self.message_keys.borrow().get(index).cloned();
        if let Some((id, message)) = key {
            self.show_message(&id, &message);
        }
    }

    pub fn show_message(&self, id: &str, message: &str) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        if !app.mark_read(id, message) {
            return;
        }
        if self
            .body_failures
            .borrow_mut()
            .remove(&(id.to_owned(), message.to_owned()))
        {
            self.reader_entry.take();
        }
        let state = app.profile.state();
        if let Some(sub) = state.find(id)
            && let Some(message) = sub
                .history
                .messages
                .iter()
                .find(|entry| entry.id == message)
        {
            self.opened
                .replace(Some(sub.config.notification_id(message)));
        }
        drop(state);
        self.render_inbox();
        self.back.grab_focus();
    }

    pub fn go_back(&self) {
        if self.split.is_collapsed() && self.split.shows_sidebar() {
            self.split.set_show_sidebar(false);
            return;
        }
        if let Some(key) = self.opened.take() {
            self.render_inbox();
            if let Some(row) = self.rendered_rows.borrow().get(&key) {
                row.row.grab_focus();
            } else {
                self.search_button.grab_focus();
            }
        }
    }

    pub fn mark_all_read(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let selected = self.selected_id();
        let keys: Vec<_> = app
            .profile
            .state()
            .subscriptions
            .iter()
            .filter(|sub| selected.as_ref().is_none_or(|id| sub.config.id == *id))
            .flat_map(|sub| {
                sub.history
                    .messages
                    .iter()
                    .filter(|message| !message.read)
                    .map(|message| (sub.config.id.clone(), message.id.clone()))
            })
            .collect();
        for (id, message) in keys {
            app.mark_read(&id, &message);
        }
        self.render_inbox();
    }

    fn update_layout(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let reader = self.reader_entry.borrow();
        let selected = self.selected_id();
        let state = app.profile.state();
        let details = reader.is_some();
        let topic = selected.as_deref().and_then(|id| state.find(id));
        if let Some(entry) = reader.as_ref() {
            self.heading.set_title(entry.topic.label());
        } else {
            self.heading
                .set_title(topic.map_or("Notifications", |sub| sub.config.label()));
        }
        self.sidebar_toggle.set_visible(!details);
        self.search_button.set_visible(!details);
        self.back.set_visible(details);
        self.content
            .set_visible_child_name(if details { "details" } else { "timeline" });
    }
}

fn navigation_list() -> gtk::ListBox {
    gtk::ListBox::builder()
        .css_classes(["navigation-sidebar"])
        .selection_mode(gtk::SelectionMode::Single)
        .build()
}

fn priority_name(priority: u8) -> Option<&'static str> {
    PRIORITIES.get(priority.checked_sub(1)? as usize).copied()
}

fn day_label(date: &glib::DateTime, today: &glib::DateTime, yesterday: &glib::DateTime) -> String {
    if date.day_of_year() == today.day_of_year() && date.year() == today.year() {
        return "Today".into();
    }
    if date.day_of_year() == yesterday.day_of_year() && date.year() == yesterday.year() {
        return "Yesterday".into();
    }
    date.format(if date.year() == today.year() {
        "%b %e"
    } else {
        "%b %e, %Y"
    })
    .map(|day| day.to_string())
    .unwrap_or_default()
}

fn message_row(topic: &Topic, message: &Message, show_topic: bool) -> gtk::ListBoxRow {
    let content = row(12);
    content.add_css_class("message-row");
    let marker = image("media-record-symbolic", 8);
    marker.set_valign(gtk::Align::Start);
    marker.add_css_class("unread-marker");
    marker.set_opacity(if message.read { 0.0 } else { 1.0 });
    if !message.read {
        marker.set_tooltip_text(Some("Unread"));
    }
    content.append(&marker);

    let lines = column(4);
    lines.set_hexpand(true);
    let subject = message
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let body = message.preview_text();
    let body = body[..body.floor_char_boundary(body.len().min(1024))].trim();
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    let title = if !subject.is_empty() {
        &subject
    } else if !first.is_empty() {
        first
    } else {
        topic.label()
    };
    let heading = row(8);
    let title = compact_label(title, if message.read { &[] } else { &["heading"] });
    title.set_hexpand(true);
    heading.append(&title);
    if !message.attachment.is_empty() {
        let attachment = image("mail-attachment-symbolic", 14);
        attachment.set_tooltip_text(Some("Attachment"));
        heading.append(&attachment);
    }
    if let Some(time) = glib::DateTime::from_unix_local(message.time)
        .ok()
        .and_then(|time| time.format("%H:%M").ok())
    {
        heading.append(&label(&time, &["caption", "dim-label", "timestamp"]));
    }
    lines.append(&heading);
    let preview = if !subject.is_empty() { body } else { rest };
    if !preview.trim().is_empty() {
        let excerpt = compact_label(
            &preview.split_whitespace().collect::<Vec<_>>().join(" "),
            &["dim-label"],
        );
        wrap(&excerpt);
        excerpt.set_lines(2);
        lines.append(&excerpt);
    }
    if show_topic || message.priority >= 4 {
        let metadata = row(10);
        if show_topic {
            metadata.append(&compact_label(topic.label(), &["caption", "dim-label"]));
        }
        if let Some(priority) = priority_name(message.priority).filter(|_| message.priority >= 4) {
            metadata.append(&label(priority, &["caption", "warning"]));
        }
        lines.append(&metadata);
    }
    content.append(&lines);
    gtk::ListBoxRow::builder().child(&content).build()
}

fn clear_list(list: &gtk::ListBox) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
}
