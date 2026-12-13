use super::{Delivery, Frame, StreamError, StreamEvent, SubscriptionClient};
use crate::{async_io::AttemptCancellation, model::EventSource};
use futures_channel::{mpsc, oneshot};
use futures_util::{StreamExt, future::Either};
use gio::prelude::*;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const TOPICS_PER_STREAM: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Scope {
    server: String,
    profile: Option<String>,
    database: Option<gio::TlsFileDatabase>,
    auth: u8,
    username: String,
    credential: Option<String>,
}

impl From<&SubscriptionClient> for Scope {
    fn from(client: &SubscriptionClient) -> Self {
        Self {
            server: client.server.clone(),
            profile: client.topic.server_profile_id.clone(),
            database: client.database.clone(),
            auth: client.topic.auth as u8,
            username: client.topic.username.clone(),
            credential: client.topic.credential_id.clone(),
        }
    }
}

type Outcome = Rc<Cell<Option<End>>>;

enum End {
    Single,
    RetryAlone,
    Finished(Result<(), StreamError>),
}

struct Member {
    client: SubscriptionClient,
    cancel: gio::Cancellable,
    sender: Option<mpsc::Sender<StreamEvent>>,
    outcome: Outcome,
}

impl Member {
    fn finish(&mut self, end: End) {
        if self.sender.take().is_some() {
            self.outcome.set(Some(end));
        }
    }
}

#[derive(Default)]
pub struct LivePool {
    pending: RefCell<HashMap<Scope, Vec<Member>>>,
    replay: RefCell<HashMap<String, std::rc::Weak<ReplayGate>>>,
}

const REPLAYS_PER_SERVER: usize = 4;

pub(super) struct ReplayGate {
    slots: futures_util::lock::Mutex<mpsc::Receiver<()>>,
    returned: mpsc::Sender<()>,
    retry_at: Cell<Option<std::time::Instant>>,
}

impl Default for ReplayGate {
    fn default() -> Self {
        let (mut returned, slots) = mpsc::channel(REPLAYS_PER_SERVER);
        for _ in 0..REPLAYS_PER_SERVER {
            returned.try_send(()).expect("initial replay permit");
        }
        Self {
            slots: futures_util::lock::Mutex::new(slots),
            returned,
            retry_at: Cell::new(None),
        }
    }
}

impl ReplayGate {
    pub(super) async fn acquire(&self) -> ReplayPermit {
        self.slots
            .lock()
            .await
            .next()
            .await
            .expect("replay gate is open");
        let permit = ReplayPermit(self.returned.clone());
        while let Some(delay) = self
            .retry_at
            .get()
            .and_then(|next| next.checked_duration_since(std::time::Instant::now()))
        {
            glib::timeout_future(delay).await;
        }
        permit
    }

    pub(super) fn defer(&self, seconds: u64) {
        if seconds > 0 {
            let at = std::time::Instant::now() + Duration::from_secs(seconds.min(86_400));
            self.retry_at.set(self.retry_at.get().max(Some(at)));
        }
    }
}

pub(super) struct ReplayPermit(mpsc::Sender<()>);

impl Drop for ReplayPermit {
    fn drop(&mut self) {
        self.0.try_send(()).expect("returning a replay permit");
    }
}

impl LivePool {
    pub(super) fn replay_gate(&self, server: &str) -> Rc<ReplayGate> {
        let mut gates = self.replay.borrow_mut();
        if let Some(gate) = gates.get(server).and_then(std::rc::Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = Rc::new(ReplayGate::default());
        gates.insert(server.into(), Rc::downgrade(&gate));
        gate
    }

    pub async fn stream(
        self: &Rc<Self>,
        client: &SubscriptionClient,
        parent: &gio::Cancellable,
        mut emit: impl FnMut(StreamEvent),
    ) -> Result<(), StreamError> {
        if client.sharing_disabled.get() {
            return client
                .stream_from("none", Delivery::Live, parent, emit)
                .await;
        }
        let attempt = AttemptCancellation::new(parent);
        let outcome = Outcome::default();
        let (sender, mut receiver) = mpsc::channel(16);
        let scope = Scope::from(client);
        let start = {
            let mut queue = self.pending.borrow_mut();
            let pending = queue.entry(scope.clone()).or_default();
            pending.push(Member {
                client: client.clone(),
                cancel: attempt.child.clone(),
                sender: Some(sender),
                outcome: outcome.clone(),
            });
            pending.len() == 1
        };
        if start {
            let pool = self.clone();
            glib::timeout_add_local_once(Duration::from_millis(100), move || {
                let mut waiting = pool.pending.borrow_mut().remove(&scope).unwrap_or_default();
                waiting.retain(|member| !member.cancel.is_cancelled());
                while !waiting.is_empty() {
                    let rest = waiting.split_off(waiting.len().min(TOPICS_PER_STREAM));
                    glib::spawn_future_local(run(waiting));
                    waiting = rest;
                }
            });
        }
        let (stopped, cancelled) = oneshot::channel();
        let handler = parent.connect_cancelled(move |_| {
            let _ = stopped.send(());
        });
        let cancelled = {
            let reading = async {
                while let Some(event) = receiver.next().await {
                    let opened = matches!(event, StreamEvent::Ready(_));
                    emit(event);
                    if opened {
                        glib::timeout_future(Duration::from_millis(1)).await;
                    }
                }
            };
            matches!(
                futures_util::future::select(std::pin::pin!(reading), cancelled).await,
                Either::Right(_)
            )
        };
        if let Some(handler) = handler {
            parent.disconnect_cancelled(handler);
        }
        drop(attempt);
        if cancelled || parent.is_cancelled() {
            return Ok(());
        }
        match outcome.take() {
            Some(End::Finished(result)) => result,
            Some(End::RetryAlone) => {
                client.sharing_disabled.set(true);
                client
                    .stream_from("none", Delivery::Live, parent, emit)
                    .await
            }
            Some(End::Single) => {
                client
                    .stream_from("none", Delivery::Live, parent, emit)
                    .await
            }
            None => Err(StreamError::Retry("The shared connection ended.".into(), 0)),
        }
    }
}

async fn run(mut members: Vec<Member>) {
    if members.len() == 1 {
        members[0].finish(End::Single);
        return;
    }
    let cancel = gio::Cancellable::new();
    let remaining = Arc::new(AtomicUsize::new(members.len()));
    let hooks: Vec<_> = members
        .iter()
        .map(|member| {
            let remaining = remaining.clone();
            let cancel = cancel.clone();
            member.cancel.connect_cancelled(move |_| {
                if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    cancel.cancel();
                }
            })
        })
        .collect();
    let topics: Vec<_> = members
        .iter()
        .map(|member| member.client.topic.topic.clone())
        .collect();
    let scope: Vec<_> = topics.iter().map(String::as_str).collect();
    let client = members[0].client.clone();
    let mut opened = false;
    let result = client
        .stream_from_topics(&scope, "none", Delivery::Live, &cancel, async |event| {
            if matches!(event, StreamEvent::Ready(_)) {
                opened = true;
            }
            let named = match &event {
                StreamEvent::Message { value, .. } => value["topic"].as_str(),
                _ => None,
            };
            for member in &mut members {
                if named.is_some_and(|topic| member.client.topic.topic != topic) {
                    continue;
                }
                if let Some(sender) = &mut member.sender
                    && (futures_util::future::poll_fn(|context| sender.poll_ready(context))
                        .await
                        .is_err()
                        || sender.start_send(event.clone()).is_err())
                {
                    member.finish(End::Finished(Ok(())));
                    member.cancel.cancel();
                }
            }
        })
        .await;
    for (member, hook) in members.iter_mut().zip(hooks) {
        if let Some(hook) = hook {
            member.cancel.disconnect_cancelled(hook);
        }
        if opened || matches!(result, Err(StreamError::Retry(_, delay)) if delay > 0) {
            member.finish(End::Finished(result.clone()));
        } else {
            // Older servers and ACL failures may reject a combined subscription.
            member.finish(End::RetryAlone);
        }
    }
}

pub(super) fn validate(
    topics: &[&str],
    ready: &mut bool,
    frame: Frame,
    mut emit: impl FnMut(StreamEvent),
) -> Result<(), StreamError> {
    let (value, bytes) = match frame {
        Frame::Oversized => {
            emit(StreamEvent::Oversized);
            return Ok(());
        }
        Frame::Malformed => return Ok(()),
        Frame::Event(value, bytes) => (value, bytes),
    };
    let kind = value["event"].as_str();
    let topic = value["topic"].as_str();
    match (kind, topic) {
        (Some("open" | "keepalive"), Some(incoming)) => {
            let incoming: std::collections::HashSet<_> = incoming.split(',').collect();
            if incoming.len() == topics.len() && topics.iter().all(|topic| incoming.contains(topic))
            {
                if !*ready {
                    *ready = true;
                    emit(StreamEvent::Ready(value["time"].as_i64()));
                } else {
                    emit(StreamEvent::Activity);
                }
            } else if kind == Some("open") {
                return Err(StreamError::Permanent(
                    "The server opened a different set of topics.".into(),
                ));
            }
        }
        (Some("message" | "message_clear" | "message_delete"), Some(topic))
            if topics.contains(&topic) =>
        {
            emit(StreamEvent::Message {
                value,
                bytes,
                source: EventSource::Live,
                observed_at: crate::model::now(),
            });
        }
        _ => (),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn multiplex_requires_the_exact_open_set_and_only_routes_members() {
        let topics = ["first", "second"];
        let mut ready = false;
        let mut events = Vec::new();
        let mut event = |value| {
            validate(&topics, &mut ready, Frame::Event(value, 20), |item| {
                events.push(item)
            })
        };
        assert!(event(json!({"event":"open","topic":"first,other"})).is_err());
        assert!(event(json!({"event":"open","topic":"second,first","time":100})).is_ok());
        assert!(event(json!({"event":"message","topic":"other"})).is_ok());
        assert!(event(json!({"event":"message","topic":"second"})).is_ok());
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], StreamEvent::Ready(Some(100))));
        assert!(
            matches!(&events[1], StreamEvent::Message { value, .. } if value["topic"] == "second")
        );
    }
}
