use gio::prelude::*;
use std::{cell::RefCell, rc::Rc, time::Duration};

pub async fn callback<T: 'static>(start: impl FnOnce(Box<dyn FnOnce(T)>)) -> T {
    let (sender, receiver) = futures_channel::oneshot::channel();
    start(Box::new(move |result| {
        let _ = sender.send(result);
    }));
    receiver
        .await
        .expect("GIO operation dropped its completion callback")
}

pub struct Deadline {
    source: Rc<RefCell<Option<glib::SourceId>>>,
}

impl Deadline {
    pub fn new(cancellable: &gio::Cancellable, seconds: u64) -> Self {
        let source = Rc::new(RefCell::new(None));
        let slot = source.clone();
        let cancellable = cancellable.clone();
        source.replace(Some(glib::timeout_add_local_once(
            Duration::from_secs(seconds),
            move || {
                slot.take();
                cancellable.cancel();
            },
        )));
        Self { source }
    }

    pub fn expired(&self) -> bool {
        self.source.borrow().is_none()
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        if let Some(source) = self.source.take() {
            source.remove();
        }
    }
}

/// A deadline may cancel an individual attempt without stopping its supervisor.
pub struct AttemptCancellation<'a> {
    parent: &'a gio::Cancellable,
    handler: Option<gio::CancelledHandlerId>,
    pub child: gio::Cancellable,
}

impl<'a> AttemptCancellation<'a> {
    pub fn new(parent: &'a gio::Cancellable) -> Self {
        let child = gio::Cancellable::new();
        let cancel = child.clone();
        let handler = parent.connect_cancelled(move |_| cancel.cancel());
        Self {
            parent,
            handler,
            child,
        }
    }
}

impl Drop for AttemptCancellation<'_> {
    fn drop(&mut self) {
        self.child.cancel();
        if let Some(handler) = self.handler.take() {
            self.parent.disconnect_cancelled(handler);
        }
    }
}
