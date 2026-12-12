use crate::{
    model::{EventSource, ReplayCursor, Topic},
    transport::{ReplayNotice, StreamError, StreamEvent, SubscriptionClient},
};
use futures_util::future::select;
use gio::prelude::*;
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub enum Status {
    Offline,
    Connecting,
    Online,
    Retrying(String),
    Error(String),
}

impl Status {
    pub fn description(&self) -> &str {
        match self {
            Self::Offline => "Offline",
            Self::Connecting => "Connecting…",
            Self::Online => "Connected",
            Self::Retrying(text) | Self::Error(text) => text,
        }
    }
}

struct Connection {
    cancel: Option<gio::Cancellable>,
    status: Status,
    skipped: u64,
}

#[derive(Default)]
pub struct Supervisor(RefCell<HashMap<String, Connection>>);

impl Supervisor {
    pub fn status(&self, id: &str) -> Option<Status> {
        self.0
            .borrow()
            .get(id)
            .map(|connection| connection.status.clone())
    }

    pub fn skipped(&self, id: &str) -> u64 {
        self.0
            .borrow()
            .get(id)
            .map_or(0, |connection| connection.skipped)
    }

    pub fn remove(&self, id: &str) {
        if let Some(connection) = self.0.borrow_mut().remove(id)
            && let Some(cancel) = connection.cancel
        {
            cancel.cancel();
        }
    }

    pub fn stop_all(&self) {
        for connection in self.0.borrow_mut().values_mut() {
            connection.status = Status::Offline;
            if let Some(cancel) = connection.cancel.take() {
                cancel.cancel();
            }
        }
    }

    pub fn start(
        self: &Rc<Self>,
        topic: Topic,
        since: impl Fn() -> ReplayCursor + 'static,
        changed: impl Fn() + 'static,
        message: impl Fn(Value, EventSource) + 'static,
        first_skip: impl Fn() + 'static,
        replay: impl Fn(ReplayNotice) + 'static,
    ) {
        let id = topic.id.clone();
        let cancel = gio::Cancellable::new();
        let skipped = self.skipped(&id);
        let previous = self.0.borrow_mut().insert(
            id.clone(),
            Connection {
                cancel: Some(cancel.clone()),
                status: Status::Connecting,
                skipped,
            },
        );
        if let Some(previous) = previous
            && let Some(cancel) = previous.cancel
        {
            cancel.cancel();
        }
        changed();
        let supervisor = self.clone();
        glib::spawn_future_local(async move {
            let status = |status| {
                if let Some(connection) = supervisor
                    .0
                    .borrow_mut()
                    .get_mut(&id)
                    .filter(|c| c.cancel.as_ref() == Some(&cancel))
                {
                    connection.status = status;
                } else {
                    return;
                }
                changed();
            };
            let event = |event| {
                let mut connections = supervisor.0.borrow_mut();
                let Some(connection) = connections
                    .get_mut(&id)
                    .filter(|c| c.cancel.as_ref() == Some(&cancel))
                else {
                    return;
                };
                match event {
                    StreamEvent::Message(value, _, source) => {
                        drop(connections);
                        message(value, source);
                    }
                    StreamEvent::Oversized => {
                        connection.skipped = connection.skipped.saturating_add(1);
                        let first = connection.skipped == 1;
                        drop(connections);
                        if first {
                            first_skip();
                        }
                        changed();
                    }
                    StreamEvent::Replay(notice) => {
                        drop(connections);
                        replay(notice);
                    }
                    StreamEvent::Ready(_) => (),
                }
            };
            monitor(topic, &cancel, since, status, event).await;
        });
    }
}

async fn monitor(
    topic: Topic,
    cancel: &gio::Cancellable,
    since: impl Fn() -> ReplayCursor,
    status: impl Fn(Status),
    event: impl Fn(StreamEvent),
) {
    let client = match SubscriptionClient::new(topic) {
        Ok(client) => client,
        Err(error) => {
            status(Status::Error(error.to_string()));
            return;
        }
    };
    let mut retries = Backoff::default();
    while !cancel.is_cancelled() {
        status(Status::Connecting);
        let mut online_at = None;
        let result = client
            .stream(&since(), cancel, |incoming| {
                if matches!(incoming, StreamEvent::Ready(_)) {
                    online_at = Some(Instant::now());
                    status(Status::Online);
                }
                event(incoming);
            })
            .await;
        if cancel.is_cancelled() {
            return;
        }
        match result {
            Err(StreamError::Permanent(message)) => {
                status(Status::Error(message));
                return;
            }
            Err(StreamError::CursorRejected) => {
                status(Status::Error(
                    "The server rejected the replay cursor.".into(),
                ));
                return;
            }
            Err(StreamError::Retry(message, retry_after)) => {
                let stable = online_at.is_some_and(|start| start.elapsed().as_secs() >= 30);
                let jitter = u64::from(glib::random_int() % 2);
                let delay = retries.next(stable, retry_after, jitter);
                status(Status::Retrying(format!("{message} Retrying in {delay}s.")));
                wait_to_retry(cancel, Duration::from_secs(delay)).await;
            }
            Ok(()) => return,
        }
    }
}

#[derive(Default)]
struct Backoff(u32);

impl Backoff {
    fn next(&mut self, stable: bool, retry_after: u64, jitter: u64) -> u64 {
        if stable {
            self.0 = 0;
        }
        self.0 = (self.0 + 1).min(6);
        retry_after.max((1 << self.0) + jitter).min(86_400)
    }
}

async fn wait_to_retry(cancel: &gio::Cancellable, delay: Duration) {
    let (wake, cancelled) = futures_channel::oneshot::channel();
    let handler = cancel.connect_cancelled(move |_| {
        let _ = wake.send(());
    });
    let _ = select(glib::timeout_future(delay), cancelled).await;
    if let Some(handler) = handler {
        cancel.disconnect_cancelled(handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backoff_respects_server_delay_and_resets_after_stable_delivery() {
        let mut retries = Backoff::default();
        assert_eq!(retries.next(false, 0, 0), 2);
        assert_eq!(retries.next(false, 0, 0), 4);
        assert_eq!(retries.next(false, 120, 0), 120);
        assert_eq!(retries.next(true, 0, 0), 2);
    }
}
