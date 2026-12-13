use crate::{
    model::{EventSource, ReplayCursor, now},
    transport::{
        LivePool, ReplayNotice, StreamError, StreamEvent, SubscriptionClient, Target, TrustCache,
    },
};
use futures_util::future::select;
use gio::prelude::*;
use serde_json::Value;
use std::{
    borrow::Cow,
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
    Retrying(String, u64),
    Error(String),
}

impl Status {
    pub fn description(&self) -> Cow<'_, str> {
        match self {
            Self::Offline => "Offline".into(),
            Self::Connecting => "Connecting…".into(),
            Self::Online => "Connected".into(),
            Self::Retrying(reason, delay) => format!("{reason} Retrying in {delay}s.").into(),
            Self::Error(text) => text.as_str().into(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Recovery {
    pub reconnect: bool,
    pub messages: usize,
    pub incomplete: bool,
    pub complete: bool,
}

impl Recovery {
    pub fn summary(&self) -> Option<String> {
        if self.incomplete {
            Some(format!(
                "Recovered {} · recovery may be incomplete",
                self.messages
            ))
        } else if self.reconnect && self.complete {
            Some(format!("Recovered {} after reconnecting", self.messages))
        } else {
            None
        }
    }
}

#[derive(Clone, Debug)]
pub struct Health {
    pub status: Status,
    pub last_connected: Option<i64>,
    pub last_failure: Option<(i64, String)>,
    pub last_activity: Option<i64>,
    pub recovery: Recovery,
}

struct Connection {
    cancel: Option<gio::Cancellable>,
    health: Health,
    skipped: u64,
}

pub struct Supervisor {
    trust: Rc<TrustCache>,
    connections: RefCell<HashMap<String, Connection>>,
    pool: Rc<LivePool>,
}

impl Supervisor {
    pub fn new(trust: Rc<TrustCache>) -> Self {
        Self {
            trust,
            connections: RefCell::default(),
            pool: Rc::default(),
        }
    }

    pub fn status(&self, id: &str) -> Option<Status> {
        self.connections
            .borrow()
            .get(id)
            .map(|connection| connection.health.status.clone())
    }

    pub fn health(&self, id: &str) -> Option<Health> {
        self.connections
            .borrow()
            .get(id)
            .map(|connection| connection.health.clone())
    }

    pub fn recovered_message(&self, id: &str) {
        if let Some(connection) = self.connections.borrow_mut().get_mut(id) {
            connection.health.recovery.messages =
                connection.health.recovery.messages.saturating_add(1);
        }
    }

    pub fn skipped(&self, id: &str) -> u64 {
        self.connections
            .borrow()
            .get(id)
            .map_or(0, |connection| connection.skipped)
    }

    pub fn remove(&self, id: &str) {
        if let Some(connection) = self.connections.borrow_mut().remove(id)
            && let Some(cancel) = connection.cancel
        {
            cancel.cancel();
        }
    }

    pub fn stop_all(&self) {
        for connection in self.connections.borrow_mut().values_mut() {
            connection.health.status = Status::Offline;
            if let Some(cancel) = connection.cancel.take() {
                cancel.cancel();
            }
        }
    }

    pub fn start(
        self: &Rc<Self>,
        target: Target,
        since: impl Fn() -> ReplayCursor + 'static,
        changed: impl Fn() + 'static,
        message: impl Fn(Value, EventSource, i64) + 'static,
        first_skip: impl Fn() + 'static,
        replay: impl Fn(ReplayNotice) + 'static,
    ) {
        let id = target.topic.id.clone();
        let cancel = gio::Cancellable::new();
        let previous = self.connections.borrow_mut().remove(&id);
        let health = Health {
            status: Status::Connecting,
            last_connected: previous.as_ref().and_then(|c| c.health.last_connected),
            last_activity: None,
            recovery: Recovery {
                reconnect: previous
                    .as_ref()
                    .is_some_and(|c| c.health.last_connected.is_some()),
                ..Recovery::default()
            },
            last_failure: previous
                .as_ref()
                .and_then(|c| c.health.last_failure.clone()),
        };
        let skipped = previous.as_ref().map_or(0, |c| c.skipped);
        self.connections.borrow_mut().insert(
            id.clone(),
            Connection {
                cancel: Some(cancel.clone()),
                health,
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
                    .connections
                    .borrow_mut()
                    .get_mut(&id)
                    .filter(|c| c.cancel.as_ref() == Some(&cancel))
                {
                    match &status {
                        Status::Online => {
                            let time = now();
                            connection.health.last_connected = Some(time);
                            connection.health.last_activity = Some(time);
                        }
                        Status::Retrying(reason, _) | Status::Error(reason) => {
                            connection.health.last_failure = Some((now(), reason.clone()));
                        }
                        Status::Connecting
                            if !matches!(connection.health.status, Status::Connecting) =>
                        {
                            connection.health.recovery = Recovery {
                                reconnect: connection.health.last_connected.is_some(),
                                ..Recovery::default()
                            };
                            connection.health.last_activity = None;
                        }
                        Status::Offline | Status::Connecting => (),
                    }
                    connection.health.status = status;
                } else {
                    return;
                }
                changed();
            };
            let event = |event| {
                let mut connections = supervisor.connections.borrow_mut();
                let Some(connection) = connections
                    .get_mut(&id)
                    .filter(|c| c.cancel.as_ref() == Some(&cancel))
                else {
                    return;
                };
                match event {
                    StreamEvent::Message {
                        value,
                        source,
                        observed_at,
                        ..
                    } => {
                        if source == EventSource::Live {
                            connection.health.last_activity = Some(now());
                        }
                        drop(connections);
                        message(value, source, observed_at);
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
                        match &notice {
                            ReplayNotice::Complete => connection.health.recovery.complete = true,
                            ReplayNotice::Deferred(_) => {
                                connection.health.recovery.complete = false
                            }
                            ReplayNotice::Truncated => connection.health.recovery.incomplete = true,
                        }
                        drop(connections);
                        replay(notice);
                        changed();
                    }
                    StreamEvent::Activity => connection.health.last_activity = Some(now()),
                    StreamEvent::Ready(_) => (),
                }
            };
            monitor(target, &cancel, &supervisor, since, status, event).await;
        });
    }
}

async fn monitor(
    target: Target,
    cancel: &gio::Cancellable,
    supervisor: &Supervisor,
    since: impl Fn() -> ReplayCursor,
    status: impl Fn(Status),
    event: impl Fn(StreamEvent),
) {
    let client = match SubscriptionClient::new(target, &supervisor.trust) {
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
            .stream(&since(), cancel, &supervisor.pool, |incoming| {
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
                status(Status::Retrying(message, delay));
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
