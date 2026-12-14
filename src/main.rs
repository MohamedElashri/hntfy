mod app;
mod async_io;
mod dialogs;
mod history_db;
mod inbox;
mod model;
mod policies;
mod secrets;
mod servers;
mod store;
mod subscriptions;
mod transport;
mod tray;
mod updates;
mod widgets;
mod window;

use gio::prelude::*;
use std::{os::unix::process::CommandExt, process::Command};

fn main() -> glib::ExitCode {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "--version") && args.next().is_none() {
        println!("Hntfy {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }
    let app = app::App::new();
    let status = app.gtk.run();
    if let Some(executable) = app.take_restart() {
        drop(app);
        let error = Command::new(executable).exec();
        eprintln!("Could not restart Hntfy: {error}");
        return glib::ExitCode::FAILURE;
    }
    if std::env::args_os().skip(1).any(|arg| arg == "--background") && app.profile.error().is_some()
    {
        glib::ExitCode::FAILURE
    } else {
        status
    }
}
