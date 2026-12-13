use crate::{
    app::App,
    model::APP_ID,
    updates::{self, PROJECT_URL, RUNNING_VERSION},
};
use adw::prelude::*;
use semver::Version;
use std::{cell::RefCell, path::PathBuf, rc::Rc};

enum State {
    Idle,
    Checking,
    Current,
    Available(Version),
    Installing,
    Installed(Version),
    Failed(String),
}

pub struct About {
    dialog: adw::Dialog,
    status: gtk::Label,
    spinner: gtk::Spinner,
    check: gtk::Button,
    apply: gtk::Button,
    release: gtk::Button,
    executable: Option<PathBuf>,
    state: RefCell<State>,
}

impl About {
    pub fn new(app: &Rc<App>) -> Rc<Self> {
        let dialog = adw::Dialog::builder()
            .title("About Hntfy")
            .follows_content_size(true)
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.add_css_class("form-content");
        content.set_width_request(300);
        let icon_data =
            glib::Bytes::from_static(include_bytes!("../../data/io.github.melashri.Hntfy.png"));
        let icon_stream = gio::MemoryInputStream::from_bytes(&icon_data);
        let icon = gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
            &icon_stream,
            64,
            64,
            true,
            gio::Cancellable::NONE,
        )
        .map(|pixbuf| gtk::Image::from_paintable(Some(&gtk::gdk::Texture::for_pixbuf(&pixbuf))))
        .unwrap_or_else(|_| gtk::Image::from_icon_name(APP_ID));
        icon.set_pixel_size(64);
        icon.set_halign(gtk::Align::Center);
        content.append(&icon);
        let name = gtk::Label::new(Some("Hntfy"));
        name.add_css_class("title-1");
        content.append(&name);
        let version = gtk::Label::new(Some(&format!("Version {RUNNING_VERSION}")));
        version.add_css_class("dim-label");
        content.append(&version);
        let project = gtk::LinkButton::with_label(PROJECT_URL, "Project on GitHub");
        project.set_halign(gtk::Align::Center);
        content.append(&project);

        let status = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        content.append(&status);
        let buttons = gtk::Box::new(gtk::Orientation::Vertical, 6);
        buttons.set_halign(gtk::Align::Center);
        let check = gtk::Button::with_label("Check for Updates");
        let apply = gtk::Button::with_label("Install Update");
        apply.add_css_class("suggested-action");
        let release = gtk::Button::with_label("View Release");
        release.add_css_class("flat");
        let spinner = gtk::Spinner::new();
        for button in [&check, &apply, &release] {
            buttons.append(button);
        }
        content.append(&spinner);
        content.append(&buttons);
        toolbar.set_content(Some(&content));
        dialog.set_child(Some(&toolbar));

        let about = Rc::new(Self {
            dialog,
            status,
            spinner,
            check,
            apply,
            release,
            executable: updates::user_install_executable(),
            state: RefCell::new(State::Idle),
        });
        about.set_state(State::Idle);
        let weak = Rc::downgrade(&about);
        about.check.connect_clicked(move |_| {
            if let Some(about) = weak.upgrade() {
                about.check();
            }
        });
        let weak = Rc::downgrade(&about);
        let owner = Rc::downgrade(app);
        about.apply.connect_clicked(move |_| {
            if let (Some(about), Some(app)) = (weak.upgrade(), owner.upgrade()) {
                about.apply(&app);
            }
        });
        let weak = Rc::downgrade(&about);
        let owner = Rc::downgrade(app);
        about.release.connect_clicked(move |_| {
            if let (Some(about), Some(app)) = (weak.upgrade(), owner.upgrade())
                && let State::Available(version) | State::Installed(version) =
                    &*about.state.borrow()
            {
                app.open_link(&format!("{PROJECT_URL}/releases/tag/v{version}"));
            }
        });
        about
    }

    pub fn present(self: &Rc<Self>, parent: &adw::ApplicationWindow, check: bool) {
        self.dialog.present(Some(parent));
        if check {
            self.check();
        }
    }

    fn set_state(&self, state: State) {
        let message = match &state {
            State::Idle => String::new(),
            State::Checking => "Checking the stable release channel…".into(),
            State::Current => "No update available.".into(),
            State::Available(version) if self.executable.is_some() => {
                format!("Version {version} is available.")
            }
            State::Available(version) => {
                format!(
                    "Version {version} is available. Use your package manager or open the release."
                )
            }
            State::Installing => "Downloading and installing the signed update…".into(),
            State::Installed(version) => {
                format!("Version {version} is ready. Restart Hntfy to use it.")
            }
            State::Failed(error) => error.clone(),
        };
        let busy = matches!(state, State::Checking | State::Installing);
        let installed = matches!(state, State::Installed(_));
        let available = matches!(state, State::Available(_));
        self.status.set_text(&message);
        self.status.set_visible(!message.is_empty());
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
        self.check.set_visible(!installed);
        self.check.set_sensitive(!busy);
        self.apply.set_label(if installed {
            "Restart Hntfy"
        } else {
            "Install Update"
        });
        self.apply
            .set_visible(installed || (available && self.executable.is_some()));
        self.release.set_visible(available || installed);
        self.state.replace(state);
    }

    fn check(self: &Rc<Self>) {
        if matches!(
            *self.state.borrow(),
            State::Checking | State::Installing | State::Installed(_)
        ) {
            return;
        }
        self.set_state(State::Checking);
        let about = self.clone();
        glib::spawn_future_local(async move {
            let state = match updates::available_version().await {
                Ok(Some(version)) => State::Available(version),
                Ok(None) => State::Current,
                Err(error) => State::Failed(format!("Couldn’t check for updates. {error}")),
            };
            about.set_state(state);
        });
    }

    fn apply(self: &Rc<Self>, app: &Rc<App>) {
        let Some(executable) = &self.executable else {
            return;
        };
        let version = match &*self.state.borrow() {
            State::Installed(_) => {
                app.request_restart(executable.clone());
                return;
            }
            State::Available(version) => version.clone(),
            _ => return,
        };
        let about = self.clone();
        let owner = app.clone();
        if app.run_operation(async move {
            match updates::install(&version).await {
                Ok(()) => {
                    if !about.dialog.is_visible() {
                        owner.toast(&format!(
                            "Hntfy {version} is ready to use after restarting."
                        ));
                    }
                    about.set_state(State::Installed(version));
                    true
                }
                Err(error) => {
                    let message = format!("Couldn’t install the update. {error}");
                    if !about.dialog.is_visible() {
                        owner.toast(&message);
                    }
                    about.set_state(State::Failed(message));
                    false
                }
            }
        }) {
            self.set_state(State::Installing);
        }
    }
}
