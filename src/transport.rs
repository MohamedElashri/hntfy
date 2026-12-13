use crate::{
    async_io::{AttemptCancellation, Deadline, callback},
    model::{
        Auth, EventSource, MAX_DRAFT_BYTES, MAX_SERVER_TIME, Payload, ReplayCursor, ServerProfile,
        Topic, normalize_server, now, require_https, valid_id, validate_topic,
    },
    secrets,
};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use futures_channel::oneshot;
use futures_util::future::{Either, select};
use gio::prelude::*;
use glib::{Bytes, Priority};
use serde::Serialize;
use serde_json::Value;
use soup::prelude::*;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    fs::Metadata,
    os::unix::fs::MetadataExt,
    path::Path,
    pin::pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

// JSON escaping can use six wire bytes per input byte. Leave room for event metadata.
mod shared_live;
pub use shared_live::LivePool;

const MAX_WIRE_BYTES: usize = 8 * MAX_DRAFT_BYTES;
const FRAME_CHUNK: usize = 8192;
const LIVE_BUFFER_BYTES: usize = 8 * 1024 * 1024;
const REPLAY_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const BUFFER_EVENTS: usize = 32 * 1024;
static REPLAY_BATCH: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("{0}")]
    NotSent(String),
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Unknown(String),
}

#[derive(Debug, thiserror::Error)]
#[error("{description}")]
struct HttpError {
    code: u32,
    description: String,
    retry_delay: u64,
}

impl HttpError {
    fn from_message(message: &soup::Message) -> Option<Self> {
        let code = message.status_code();
        if (200..300).contains(&code) {
            return None;
        }
        let delay = message
            .response_headers()
            .and_then(|headers| headers.one("Retry-After"))
            .map_or(0, |value| retry_after(value.trim(), now()));
        let description = match code {
            401 => "Authentication failed (HTTP 401). Check the saved credentials.".into(),
            403 => "Topic access denied (HTTP 403). Check the server’s topic permissions.".into(),
            413 => {
                "The server rejected the message because it is too large. Shorten it and try again."
                    .into()
            }
            429 if delay > 0 => format!(
                "Server rate limit reached. Try again in {delay} {}.",
                if delay == 1 { "second" } else { "seconds" }
            ),
            429 => "Server rate limit reached. Wait before trying again.".into(),
            300..=399 => format!("Server returned HTTP {code}. Use the final server URL."),
            _ => format!("Server returned HTTP {code}."),
        };
        Some(Self {
            code,
            description,
            retry_delay: delay,
        })
    }

    fn permanent(&self) -> bool {
        (300..500).contains(&self.code) && !matches!(self.code, 408 | 425 | 429)
    }
}

fn retry_after(value: &str, time: i64) -> u64 {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().unwrap_or(0);
    }
    soup::date_time_new_from_http_string(value)
        .map_or(0, |date| date.to_unix().saturating_sub(time).max(0) as u64)
}

fn session(timeout: u32) -> soup::Session {
    soup::Session::builder()
        .timeout(timeout)
        .user_agent(concat!("Hntfy/", env!("CARGO_PKG_VERSION")))
        .build()
}

#[derive(PartialEq, Eq)]
struct CaRevision {
    path: String,
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[derive(Default)]
pub struct TrustCache(RefCell<HashMap<String, (CaRevision, gio::TlsFileDatabase)>>);

impl TrustCache {
    fn database(&self, profile: &ServerProfile) -> Result<Option<gio::TlsFileDatabase>> {
        let Some(file) = profile.ca_file.as_deref() else {
            self.remove(&profile.id);
            return Ok(None);
        };
        let metadata = inspect_ca(&profile.server, file)?;
        let revision = CaRevision {
            path: file.into(),
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        };
        if let Some((stored, database)) = self.0.borrow().get(&profile.id)
            && stored == &revision
        {
            return Ok(Some(database.clone()));
        }
        let database = load_ca(Path::new(file))?;
        self.0
            .borrow_mut()
            .insert(profile.id.clone(), (revision, database.clone()));
        Ok(Some(database))
    }

    pub fn remove(&self, id: &str) {
        self.0.borrow_mut().remove(id);
    }
}

pub struct Target {
    pub topic: Topic,
    pub profile: Option<ServerProfile>,
}

impl Target {
    fn resolve(self, trust: &TrustCache) -> Result<(Topic, Option<gio::TlsFileDatabase>)> {
        let mut topic = self.topic;
        let Some(id) = &topic.server_profile_id else {
            return Ok((topic, None));
        };
        let profile = self
            .profile
            .filter(|profile| &profile.id == id && profile.server == topic.server)
            .context("The saved server profile is unavailable. Check the topic settings.")?;
        let database = trust.database(&profile)?;
        topic.credential_id = profile.credential_id;
        topic.auth = if topic.credential_id.is_some() {
            Auth::Token
        } else {
            Auth::None
        };
        Ok((topic, database))
    }
}

pub fn private_ca(server: &str, ca_file: Option<&str>) -> Result<Option<gio::TlsFileDatabase>> {
    let Some(ca_file) = ca_file else {
        return Ok(None);
    };
    inspect_ca(server, ca_file)?;
    load_ca(Path::new(ca_file)).map(Some)
}

fn inspect_ca(server: &str, ca_file: &str) -> Result<Metadata> {
    require_https(server)?;
    let path = Path::new(ca_file);
    if !path.is_absolute() {
        bail!("Choose a local PEM certificate file.");
    }
    let metadata = path
        .metadata()
        .context("Could not open the private CA file.")?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        bail!("Choose a local PEM certificate file no larger than 1 MiB.");
    }
    Ok(metadata)
}

fn load_ca(path: &Path) -> Result<gio::TlsFileDatabase> {
    if gio::TlsCertificate::list_new_from_file(path)
        .context("Could not read the private CA certificates.")?
        .is_empty()
    {
        bail!("The private CA file does not contain PEM certificates.");
    }
    gio::TlsFileDatabase::new(path).context("Could not load the private CA certificates.")
}

fn tls_session(timeout: u32, database: Option<&gio::TlsFileDatabase>) -> soup::Session {
    let session = session(timeout);
    if let Some(database) = database {
        session.set_tls_database(Some(database));
    }
    session
}

async fn request(
    method: &str,
    url: &str,
    topic: &Topic,
    token_override: Option<&str>,
    cancel: &gio::Cancellable,
) -> Result<soup::Message> {
    let message = soup::Message::new(method, url)?;
    message.add_flags(soup::MessageFlags::NO_REDIRECT);
    message.disable_feature(soup::AuthManager::static_type());
    if let Some(token) = token_override {
        require_https(url)?;
        if !valid_token(token) {
            bail!("Enter a valid access token without spaces.");
        }
        message
            .request_headers()
            .expect("Soup request headers")
            .replace("Authorization", &format!("Bearer {token}"));
    } else if topic.auth != Auth::None || topic.credential_id.is_some() {
        require_https(url)?;
        let credential_id = topic
            .credential_id
            .as_deref()
            .ok_or_else(|| anyhow!("Set the credentials in topic settings."))?;
        let secret = match secrets::load(credential_id, cancel).await {
            Err(secrets::LookupError::Missing) if topic.server_profile_id.is_some() => {
                bail!(
                    "The server’s access token is missing from the keyring. Update the profile in Servers."
                );
            }
            result => result?,
        };
        let authorization = match topic.auth {
            Auth::Basic => format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD
                    .encode(format!("{}:{secret}", topic.username))
            ),
            Auth::Token if valid_token(&secret) => format!("Bearer {secret}"),
            _ => bail!("The saved credential is invalid. Update it in topic settings."),
        };
        message
            .request_headers()
            .expect("Soup request headers")
            .replace("Authorization", &authorization);
    }
    Ok(message)
}

pub fn valid_token(token: &str) -> bool {
    let token_base = token.trim_end_matches('=');
    !token_base.is_empty()
        && token_base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+/-".contains(&b))
}

async fn send(
    session: &soup::Session,
    message: &soup::Message,
    cancel: &gio::Cancellable,
) -> Result<gio::InputStream, glib::Error> {
    callback(|done| session.send_async(message, Priority::DEFAULT, Some(cancel), done)).await
}

async fn read(
    stream: &gio::InputStream,
    size: usize,
    cancel: &gio::Cancellable,
) -> Result<Bytes, glib::Error> {
    callback(|done| stream.read_bytes_async(size, Priority::DEFAULT, Some(cancel), done)).await
}

fn close(stream: &gio::InputStream) {
    stream.close_async(Priority::DEFAULT, gio::Cancellable::NONE, |_| {});
}

pub struct Publisher(soup::Session);

impl Publisher {
    pub fn new() -> Self {
        Self(session(30))
    }

    pub async fn publish(
        &self,
        target: Target,
        trust: &TrustCache,
        payload: &Payload,
        cancel: &gio::Cancellable,
    ) -> Result<(), PublishError> {
        let (topic, database) = target
            .resolve(trust)
            .map_err(|error| PublishError::NotSent(error.to_string()))?;
        let scoped = database
            .as_ref()
            .map(|database| tls_session(30, Some(database)));
        let client = scoped.as_ref().unwrap_or(&self.0);
        Self::send_on(client, &topic, payload, None, cancel).await
    }

    async fn send_on(
        client: &soup::Session,
        topic: &Topic,
        payload: &Payload,
        token_override: Option<&str>,
        cancel: &gio::Cancellable,
    ) -> Result<(), PublishError> {
        let deadline = Deadline::new(cancel, 30);
        let request = async {
            let server = normalize_server(&topic.server)?;
            validate_topic(&topic.topic)?;
            let message =
                request("POST", &format!("{server}/"), topic, token_override, cancel).await?;
            #[derive(Serialize)]
            struct Publish<'a> {
                topic: &'a str,
                #[serde(flatten)]
                payload: &'a Payload,
            }
            let payload = serde_json::to_vec(&Publish {
                topic: &topic.topic,
                payload,
            })?;
            message.set_request_body_from_bytes(
                Some("application/json"),
                Some(&Bytes::from_owned(payload)),
            );
            Ok::<_, anyhow::Error>(message)
        }
        .await;
        let message = match request {
            Ok(message) if !cancel.is_cancelled() => message,
            _ if deadline.expired() => {
                return Err(PublishError::NotSent(
                    "The send timed out before it reached the server.".into(),
                ));
            }
            _ if cancel.is_cancelled() => {
                return Err(PublishError::NotSent(
                    "The send stopped before contacting the server.".into(),
                ));
            }
            Err(err) => return Err(PublishError::NotSent(err.to_string())),
            Ok(_) => unreachable!("cancellation was checked"),
        };
        let outcome = match send(client, &message, cancel).await {
            Ok(stream) => {
                let result = match HttpError::from_message(&message) {
                    Some(error) if (400..500).contains(&error.code) && error.code != 408 => {
                        Some(PublishError::Rejected(error.description))
                    }
                    Some(_) => None,
                    None if confirm(&stream, &topic.topic, cancel).await => {
                        close(&stream);
                        return Ok(());
                    }
                    None => None,
                };
                close(&stream);
                result
            }
            Err(_) => None,
        };
        Err(outcome.unwrap_or_else(|| {
            PublishError::Unknown(if deadline.expired() {
                "Delivery unknown. The reply timed out. Check the topic before sending again."
                    .into()
            } else {
                "Delivery unknown. Check the topic before sending again.".into()
            })
        }))
    }
}

fn valid_ack(body: &[u8], topic: &str) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|ack| {
        ack["event"] == "message"
            && ack["topic"] == topic
            && ack["id"].as_str().is_some_and(valid_id)
    })
}

async fn confirm(stream: &gio::InputStream, topic: &str, cancel: &gio::Cancellable) -> bool {
    let mut buffer = Vec::new();
    while let Ok(bytes) = read(
        stream,
        FRAME_CHUNK.min(MAX_WIRE_BYTES + 1 - buffer.len()),
        cancel,
    )
    .await
    {
        if bytes.is_empty() {
            return valid_ack(&buffer, topic);
        }
        if buffer.len() + bytes.len() > MAX_WIRE_BYTES {
            break;
        }
        buffer.extend_from_slice(&bytes);
    }
    false
}

enum Frame {
    Event(Value, usize),
    Malformed,
    Oversized,
}

#[derive(Default)]
struct Frames {
    line: Vec<u8>,
    oversized: bool,
}

impl Frames {
    fn receive(
        &mut self,
        data: &[u8],
        mut emit: impl FnMut(Frame) -> Result<(), StreamError>,
    ) -> Result<(), StreamError> {
        for chunk in data.split_inclusive(|&byte| byte == b'\n') {
            let complete = chunk.last() == Some(&b'\n');
            let frame = if complete {
                &chunk[..chunk.len() - 1]
            } else {
                chunk
            };
            if !self.oversized && self.line.len() + frame.len() <= MAX_WIRE_BYTES {
                self.line.extend_from_slice(frame);
            } else {
                self.oversized = true;
            }
            if complete {
                let event = if self.oversized {
                    Some(Frame::Oversized)
                } else if self.line.iter().all(u8::is_ascii_whitespace) {
                    None
                } else {
                    Some(
                        serde_json::from_slice(&self.line).map_or(Frame::Malformed, |value| {
                            Frame::Event(value, self.line.len())
                        }),
                    )
                };
                self.line.clear();
                self.oversized = false;
                if let Some(frame) = event {
                    emit(frame)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub enum StreamEvent {
    Ready(Option<i64>),
    Activity,
    Message {
        value: Value,
        bytes: usize,
        source: EventSource,
        observed_at: i64,
    },
    Oversized,
    Replay(ReplayNotice),
}

#[derive(Clone)]
pub enum ReplayNotice {
    Truncated,
    Deferred(ReplayCursor),
    Complete,
}

#[derive(Default)]
struct DeliveryBuffer {
    events: VecDeque<StreamEvent>,
    bytes: usize,
    truncated: bool,
}

impl StreamEvent {
    fn wire_bytes(&self) -> usize {
        match self {
            Self::Message { bytes, .. } => *bytes,
            _ => 0,
        }
    }

    fn id(&self) -> Option<&str> {
        match self {
            Self::Message { value, .. } => value["id"].as_str(),
            _ => None,
        }
    }
}

impl DeliveryBuffer {
    fn fits(&self, event: &StreamEvent, byte_limit: usize) -> bool {
        self.events.len() < BUFFER_EVENTS && self.bytes + event.wire_bytes() <= byte_limit
    }

    fn push(&mut self, event: StreamEvent, byte_limit: usize) {
        self.bytes += event.wire_bytes();
        self.events.push_back(event);
        while self.bytes > byte_limit || self.events.len() > BUFFER_EVENTS {
            self.bytes -= self
                .events
                .pop_front()
                .expect("buffer exceeds its limit")
                .wire_bytes();
            self.truncated = true;
        }
    }

    fn merge(self, live: Self) -> impl Iterator<Item = StreamEvent> {
        let live_ids: HashSet<_> = live
            .events
            .iter()
            .filter_map(StreamEvent::id)
            .map(str::to_owned)
            .collect();
        (self.truncated || live.truncated)
            .then_some(StreamEvent::Replay(ReplayNotice::Truncated))
            .into_iter()
            .chain(
                self.events
                    .into_iter()
                    .filter(move |event| event.id().is_none_or(|id| !live_ids.contains(id))),
            )
            .chain(live.events)
    }
}

#[derive(Clone, Copy)]
enum Delivery {
    Live,
    Replay { floor: Option<i64>, batch: u64 },
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum StreamError {
    #[error("{0}")]
    Permanent(String),
    #[error("{0}")]
    Retry(String, u64),
    #[error("The server rejected the replay cursor.")]
    CursorRejected,
}

#[derive(Clone)]
pub struct SubscriptionClient {
    database: Option<gio::TlsFileDatabase>,
    sharing_disabled: Cell<bool>,
    session: soup::Session,
    topic: Topic,
    server: String,
}

impl SubscriptionClient {
    pub fn new(target: Target, trust: &TrustCache) -> Result<Self> {
        let (topic, database) = target.resolve(trust)?;
        let server = normalize_server(&topic.server)?;
        validate_topic(&topic.topic)?;
        Ok(Self {
            session: tls_session(180, database.as_ref()),
            database,
            sharing_disabled: Cell::new(false),
            topic,
            server,
        })
    }

    pub async fn probe(&self, token_override: Option<&str>) -> Result<()> {
        let cancel = gio::Cancellable::new();
        let deadline = Deadline::new(&cancel, 12);
        let result = async {
            let url = format!("{}/{}/json?since=none", self.server, self.topic.topic);
            let message = request("GET", &url, &self.topic, token_override, &cancel).await?;
            let stream = send(&self.session, &message, &cancel)
                .await
                .map_err(|error| connection_error(&message, error))?;
            let mut ready = false;
            let result = self
                .read_stream(
                    &[self.topic.topic.as_str()],
                    &stream,
                    &message,
                    &cancel,
                    Delivery::Live,
                    async |event| {
                        if matches!(event, StreamEvent::Ready(_)) {
                            ready = true;
                            cancel.cancel();
                        }
                    },
                )
                .await;
            close(&stream);
            if ready {
                return Ok(());
            }
            result?;
            bail!("The server did not open an ntfy JSON stream for this topic.");
        }
        .await;
        if deadline.expired() {
            bail!("The connection test timed out waiting for an ntfy stream.");
        }
        result
    }

    pub async fn delivery_test(&self, token_override: Option<&str>) -> Result<String> {
        let marker = format!("Hntfy delivery test {}", glib::uuid_string_random());
        let payload = Payload {
            title: "Hntfy delivery test".into(),
            message: marker.clone(),
            priority: 1,
            tags: vec![crate::policies::DELIVERY_TEST_TAG.into()],
        };
        let cancel = gio::Cancellable::new();
        let attempt = AttemptCancellation::new(&cancel);
        let reader = &attempt.child;
        let deadline = Deadline::new(&cancel, 20);
        let (ready_tx, ready_rx) = oneshot::channel();
        let listen = async {
            let url = format!("{}/{}/json?since=none", self.server, self.topic.topic);
            let request = request("GET", &url, &self.topic, token_override, reader).await?;
            let stream = send(&self.session, &request, reader)
                .await
                .map_err(|error| connection_error(&request, error))?;
            let mut ready = Some(ready_tx);
            let mut received = false;
            let response = self
                .read_stream(
                    &[self.topic.topic.as_str()],
                    &stream,
                    &request,
                    reader,
                    Delivery::Live,
                    async |event| match event {
                        StreamEvent::Ready(_) => {
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(());
                            }
                        }
                        StreamEvent::Message { value: event, .. }
                            if event["event"] == "message"
                                && event["message"].as_str() == Some(marker.as_str())
                                && event["id"].as_str().is_some_and(valid_id) =>
                        {
                            received = true;
                            reader.cancel();
                        }
                        _ => (),
                    },
                )
                .await;
            close(&stream);
            if received {
                Ok(true)
            } else {
                response.map(|()| false).map_err(anyhow::Error::from)
            }
        };
        let publish = async {
            if ready_rx.await.is_err() {
                return None;
            }
            let result = Publisher::send_on(
                &self.session,
                &self.topic,
                &payload,
                token_override,
                &cancel,
            )
            .await;
            if matches!(
                result,
                Err(PublishError::NotSent(_) | PublishError::Rejected(_))
            ) {
                reader.cancel();
            }
            Some(result)
        };
        let (received, published) = futures_util::future::join(listen, publish).await;
        match (received, published) {
            (Ok(true), Some(Ok(()))) => Ok("The server accepted the test message and Hntfy received it.".into()),
            (Ok(true), _) => Ok("Hntfy received the test message. The server’s publish reply could not be verified.".into()),
            (_, Some(Ok(()))) => bail!("The server accepted the test message, but Hntfy did not receive it."),
            (_, Some(Err(error))) => Err(error.into()),
            (_, None) if deadline.expired() => bail!("The connection test timed out before sending a message."),
            (Err(error), None) => Err(error),
            (Ok(false), None) => bail!("The server closed the stream before the test could send a message."),
        }
    }

    pub async fn stream(
        &self,
        cursor: &ReplayCursor,
        parent: &gio::Cancellable,
        pool: &std::rc::Rc<LivePool>,
        emit: impl FnMut(StreamEvent),
    ) -> Result<(), StreamError> {
        let emit = RefCell::new(emit);
        let live_buffer = RefCell::new(Some(DeliveryBuffer::default()));
        let (opened, ready) = oneshot::channel();
        let mut opened = Some(opened);

        // Subscribe first so messages published during recovery are covered, even when
        // the publisher disables server caching. Replay precedes the buffered live events.
        let mut live = pin!(pool.stream(self, parent, |event| {
            if let StreamEvent::Ready(server_time) = event {
                if let Some(opened) = opened.take() {
                    let _ = opened.send(server_time);
                }
                return;
            }
            let mut buffered = live_buffer.borrow_mut();
            if let Some(buffer) = buffered.as_mut()
                && buffer.fits(&event, LIVE_BUFFER_BYTES)
            {
                buffer.push(event, LIVE_BUFFER_BYTES);
                return;
            }
            let mut emit = emit.borrow_mut();
            // A long wait for replay must never evict a live-only message.
            if let Some(buffer) = buffered.take() {
                for event in buffer.events {
                    emit(event);
                }
                emit(StreamEvent::Ready(None));
            }
            emit(event);
        }));
        let server_time = match select(live.as_mut(), ready).await {
            Either::Left((result, _)) => return result,
            Either::Right((Ok(time), _)) => time,
            Either::Right((Err(_), _)) => return live.await,
        };
        let cursor = match *cursor {
            ReplayCursor::FromCreation(created) => {
                let offset = server_time
                    .filter(|t| (1..=MAX_SERVER_TIME).contains(t))
                    .map_or(0, |time| time - now());
                ReplayCursor::Timestamp(created.saturating_add(offset).max(1))
            }
            _ => cursor.clone(),
        };
        let gate = pool.replay_gate(&self.server);
        let mut delay = 0;
        let mut backoff = 2;
        loop {
            let poll = async {
                if delay > 0 {
                    glib::timeout_future(Duration::from_secs(delay)).await;
                }
                let _permit = gate.acquire().await;
                let mut events = DeliveryBuffer::default();
                let result = self
                    .poll(&cursor, parent, |event| {
                        if !matches!(event, StreamEvent::Ready(_)) {
                            events.push(event, REPLAY_BUFFER_BYTES);
                        }
                    })
                    .await;
                if let Err(StreamError::Retry(_, after)) = &result {
                    gate.defer(*after);
                }
                result.map(|()| events)
            };
            let result = match select(live.as_mut(), pin!(poll)).await {
                Either::Left((result, _)) => {
                    if !parent.is_cancelled()
                        && let Some(buffered) = live_buffer.take()
                    {
                        let mut emit = emit.borrow_mut();
                        emit(StreamEvent::Replay(ReplayNotice::Deferred(cursor.clone())));
                        for event in DeliveryBuffer::default().merge(buffered) {
                            emit(event);
                        }
                    }
                    return result;
                }
                Either::Right((result, _)) => result,
            };
            if parent.is_cancelled() {
                return Ok(());
            }
            let buffered = live_buffer.take();
            let first = buffered.is_some();
            let (replay, recovered) = match result {
                Ok(events) => (events, true),
                Err(error) => {
                    emit.borrow_mut()(StreamEvent::Replay(ReplayNotice::Deferred(cursor.clone())));
                    delay = match error {
                        StreamError::Retry(_, after) => backoff.max(after).min(86_400),
                        _ => 300,
                    };
                    backoff = (backoff * 2).min(60);
                    (DeliveryBuffer::default(), false)
                }
            };
            for (index, event) in replay.merge(buffered.unwrap_or_default()).enumerate() {
                if parent.is_cancelled() {
                    return Ok(());
                }
                emit.borrow_mut()(event);
                if index % 128 == 127 {
                    glib::timeout_future(Duration::from_millis(1)).await;
                }
            }
            if recovered {
                emit.borrow_mut()(StreamEvent::Replay(ReplayNotice::Complete));
            }
            if first {
                emit.borrow_mut()(StreamEvent::Ready(server_time));
            }
            if recovered {
                return live.await;
            }
        }
    }

    async fn poll(
        &self,
        cursor: &ReplayCursor,
        parent: &gio::Cancellable,
        mut emit: impl FnMut(StreamEvent),
    ) -> Result<(), StreamError> {
        let batch = REPLAY_BATCH.fetch_add(1, Ordering::Relaxed);
        let (since, floor) = match cursor {
            ReplayCursor::All => ("all".to_owned(), None),
            ReplayCursor::Timestamp(time) | ReplayCursor::FromCreation(time) => {
                (time.to_string(), None)
            }
            ReplayCursor::MessageId { id, fallback } => (id.clone(), Some(*fallback)),
        };
        let result = self
            .stream_from(&since, Delivery::Replay { floor, batch }, parent, &mut emit)
            .await;
        match (result, floor) {
            (Err(StreamError::CursorRejected), Some(time)) if !parent.is_cancelled() => {
                self.stream_from(
                    &time.to_string(),
                    Delivery::Replay { floor: None, batch },
                    parent,
                    emit,
                )
                .await
            }
            (result, _) => result,
        }
    }

    async fn stream_from(
        &self,
        since: &str,
        delivery: Delivery,
        parent: &gio::Cancellable,
        mut emit: impl FnMut(StreamEvent),
    ) -> Result<(), StreamError> {
        self.stream_from_topics(
            &[self.topic.topic.as_str()],
            since,
            delivery,
            parent,
            async |event| emit(event),
        )
        .await
    }

    async fn stream_from_topics(
        &self,
        topics: &[&str],
        since: &str,
        delivery: Delivery,
        parent: &gio::Cancellable,
        mut emit: impl AsyncFnMut(StreamEvent),
    ) -> Result<(), StreamError> {
        let attempt = AttemptCancellation::new(parent);
        let cancel = &attempt.child;
        let suffix = if matches!(delivery, Delivery::Replay { .. }) {
            "&poll=1"
        } else {
            ""
        };
        let url = format!(
            "{}/{}/json?since={since}{suffix}",
            self.server,
            topics.join(",")
        );
        let deadline = Deadline::new(cancel, 30);
        let message = request("GET", &url, &self.topic, None, cancel).await;
        let timed_out = deadline.expired();
        drop(deadline);
        if parent.is_cancelled() {
            return Ok(());
        }
        if timed_out {
            return Err(StreamError::Retry(
                "The desktop keyring did not respond in time.".into(),
                0,
            ));
        }
        let message = message.map_err(request_failure)?;

        let mut deadline = Some(Deadline::new(
            cancel,
            if topics.len() > 1 { 12 } else { 30 },
        ));
        let result = match send(&self.session, &message, cancel).await {
            Ok(stream) => {
                if matches!(delivery, Delivery::Replay { floor: Some(_), .. })
                    && message.status_code() == 400
                {
                    close(&stream);
                    return Err(StreamError::CursorRejected);
                }
                let result = self
                    .read_stream(topics, &stream, &message, cancel, delivery, async |event| {
                        if matches!(delivery, Delivery::Live)
                            && matches!(event, StreamEvent::Ready(_))
                        {
                            deadline.take();
                        }
                        emit(event).await;
                    })
                    .await;
                close(&stream);
                result
            }
            Err(error) => Err(StreamError::Retry(
                connection_error(&message, error).to_string(),
                0,
            )),
        };
        if parent.is_cancelled() {
            return Ok(());
        }
        if deadline.as_ref().is_some_and(Deadline::expired) {
            return Err(StreamError::Retry(
                "The server did not finish responding in time.".into(),
                0,
            ));
        }
        result
    }

    async fn read_stream(
        &self,
        topics: &[&str],
        stream: &gio::InputStream,
        message: &soup::Message,
        cancel: &gio::Cancellable,
        delivery: Delivery,
        mut emit: impl AsyncFnMut(StreamEvent),
    ) -> Result<(), StreamError> {
        if let Some(err) = HttpError::from_message(message) {
            return Err(if err.permanent() {
                StreamError::Permanent(err.description)
            } else {
                StreamError::Retry(err.description, err.retry_delay)
            });
        }
        if let Some(content_type) = message
            .response_headers()
            .and_then(|headers| headers.one("Content-Type"))
        {
            let kind = content_type.to_ascii_lowercase();
            if !kind.contains("json") && !kind.contains("text/plain") {
                return Err(StreamError::Permanent(
                    "This URL did not return an ntfy JSON stream.".into(),
                ));
            }
        }
        if message
            .response_headers()
            .and_then(|headers| headers.one("X-Messages-Truncated"))
            .is_some_and(|value| value.trim() == "1")
        {
            emit(StreamEvent::Replay(ReplayNotice::Truncated)).await;
        }
        let mut frames = Frames::default();
        let mut ready = false;
        while !cancel.is_cancelled() {
            let bytes = read(stream, FRAME_CHUNK, cancel)
                .await
                .map_err(|err| StreamError::Retry(err.to_string(), 0))?;
            if bytes.is_empty() {
                if matches!(delivery, Delivery::Replay { .. })
                    && frames.line.is_empty()
                    && !frames.oversized
                {
                    return Ok(());
                }
                return Err(StreamError::Retry(
                    "The server closed the connection.".into(),
                    0,
                ));
            }
            let mut events = Vec::new();
            let result = frames.receive(&bytes, |frame| {
                if topics.len() == 1 {
                    validate_frame(topics[0], &mut ready, delivery, frame, |event| {
                        events.push(event)
                    })
                } else {
                    shared_live::validate(topics, &mut ready, frame, |event| events.push(event))
                }
            });
            // Await bounded downstream queues before reading more bytes from the socket.
            for event in events {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                emit(event).await;
            }
            result?;
        }
        Ok(())
    }
}

fn connection_error(message: &soup::Message, error: glib::Error) -> anyhow::Error {
    let flags = message.tls_peer_certificate_errors();
    if flags.contains(gio::TlsCertificateFlags::BAD_IDENTITY) {
        anyhow!("The TLS certificate does not match the server hostname.")
    } else if flags.contains(gio::TlsCertificateFlags::EXPIRED) {
        anyhow!("The server’s TLS certificate has expired.")
    } else if flags.contains(gio::TlsCertificateFlags::UNKNOWN_CA) {
        anyhow!("The server’s TLS certificate authority is not trusted.")
    } else if !flags.is_empty() || error.matches(gio::TlsError::BadCertificate) {
        anyhow!("The server’s TLS certificate could not be verified.")
    } else {
        error.into()
    }
}

fn request_failure(error: anyhow::Error) -> StreamError {
    match error.downcast_ref::<secrets::LookupError>() {
        Some(secrets::LookupError::Unavailable(_)) => StreamError::Retry(error.to_string(), 0),
        _ => StreamError::Permanent(error.to_string()),
    }
}

fn validate_frame(
    topic: &str,
    ready: &mut bool,
    delivery: Delivery,
    frame: Frame,
    mut emit: impl FnMut(StreamEvent),
) -> Result<(), StreamError> {
    let (event, bytes) = match frame {
        Frame::Oversized => {
            emit(StreamEvent::Oversized);
            return Ok(());
        }
        Frame::Malformed if matches!(delivery, Delivery::Replay { .. }) => {
            return Err(StreamError::Retry(
                "The server sent malformed history data.".into(),
                0,
            ));
        }
        Frame::Malformed => return Ok(()),
        Frame::Event(value, bytes) => (value, bytes),
    };
    let kind = event["event"].as_str();
    let incoming_topic = event["topic"].as_str();
    if matches!(delivery, Delivery::Replay { .. })
        && (kind.is_none() || incoming_topic != Some(topic))
    {
        return Err(StreamError::Retry(
            "The server returned an invalid history event.".into(),
            0,
        ));
    }
    if matches!(kind, Some("open" | "keepalive" | "message")) {
        if incoming_topic.is_some_and(|incoming| incoming != topic) {
            return Err(StreamError::Permanent(format!(
                "The server returned a stream for a different topic. Expected {topic}."
            )));
        }
        // A valid cached message can precede the open event on some servers.
        let proves_topic = incoming_topic == Some(topic)
            && (matches!(kind, Some("open" | "keepalive"))
                || (event["id"].as_str().is_some_and(valid_id)
                    && event["time"].as_i64().is_some_and(|time| time > 0)));
        if proves_topic && !*ready {
            *ready = true;
            emit(StreamEvent::Ready(event["time"].as_i64()));
        }
    }
    if incoming_topic != Some(topic) {
        return Ok(());
    }
    if matches!(delivery, Delivery::Live) && kind == Some("keepalive") {
        emit(StreamEvent::Activity);
    }
    // Older servers can return their whole cache when a cursor ID expires.
    let before_floor = matches!(delivery, Delivery::Replay { floor: Some(floor), .. }
        if event["time"].as_i64().is_some_and(|time| time < floor));
    if matches!(kind, Some("message" | "message_delete" | "message_clear")) && !before_floor {
        let source = match delivery {
            Delivery::Live => EventSource::Live,
            Delivery::Replay { batch, .. } => EventSource::Replay(batch),
        };
        emit(StreamEvent::Message {
            value: event,
            bytes,
            source,
            observed_at: now(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_credentials_are_resolved_only_for_the_exact_server() {
        let profile = ServerProfile {
            id: "profile".into(),
            name: "Private".into(),
            server: "https://example.net/ntfy".into(),
            credential_id: Some("keyring-id".into()),
            ca_file: None,
            alerts: Default::default(),
            history_days: 0,
        };
        let topic = Topic {
            server: profile.server.clone(),
            server_profile_id: Some(profile.id.clone()),
            ..Topic::default()
        };
        let (resolved, _) = Target {
            topic: topic.clone(),
            profile: Some(profile.clone()),
        }
        .resolve(&TrustCache::default())
        .unwrap();
        assert_eq!(resolved.auth, Auth::Token);
        assert_eq!(resolved.credential_id.as_deref(), Some("keyring-id"));
        let other_path = Topic {
            server: "https://example.net/other".into(),
            ..topic
        };
        assert!(
            Target {
                topic: other_path,
                profile: Some(profile)
            }
            .resolve(&TrustCache::default())
            .is_err()
        );
    }

    #[test]
    fn framing_reports_oversized_lines_and_recovers() {
        let mut frames = Frames::default();
        let mut values = Vec::new();
        let mut oversized = 0;
        let mut accept = |frame| {
            match frame {
                Frame::Event(value, _) => values.push(value),
                Frame::Oversized => oversized += 1,
                Frame::Malformed => (),
            }
            Ok(())
        };
        frames
            .receive(&vec![b'x'; MAX_WIRE_BYTES], &mut accept)
            .unwrap();
        frames.receive(b"x\n{bad}\n{\"a\":", &mut accept).unwrap();
        frames.receive(b"1}\n", &mut accept).unwrap();
        assert_eq!(oversized, 1);
        assert_eq!(values, [serde_json::json!({"a":1})]);
    }

    #[test]
    fn stream_accepts_escaped_messages_within_the_composer_limit() {
        let body = r"\u003c".repeat(24 * 1024);
        let line = format!("{{\"topic\":\"alerts\",\"message\":\"{body}\"}}\n");
        let mut frames = Frames::default();
        let mut received = None;
        for chunk in line.as_bytes().chunks(FRAME_CHUNK) {
            frames
                .receive(chunk, |frame| {
                    match frame {
                        Frame::Event(value, _) => received = Some(value),
                        _ => panic!("a supported message was skipped"),
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            received.unwrap()["message"].as_str().unwrap(),
            "<".repeat(24 * 1024)
        );
    }

    #[test]
    fn stream_requires_the_requested_topic_before_going_online() {
        let mut ready = false;
        let wrong_route = Frame::Event(serde_json::json!({"event": "open", "topic": "other"}), 0);
        assert!(matches!(
            validate_frame(
                "alerts",
                &mut ready,
                Delivery::Live,
                wrong_route,
                |_| panic!("wrong topic emitted")
            ),
            Err(StreamError::Permanent(_))
        ));
        assert!(!ready);
        let event = Frame::Event(serde_json::json!({"event": "open", "topic": "alerts"}), 0);
        let mut notices = Vec::new();
        validate_frame("alerts", &mut ready, Delivery::Live, event, |event| {
            notices.push(event)
        })
        .unwrap();
        assert!(matches!(notices.as_slice(), [StreamEvent::Ready(_)]));
        assert!(ready);
    }

    #[test]
    fn old_cursor_floor_applies_only_to_a_poll() {
        let mut ready = true;
        let message = serde_json::json!({"event": "message", "topic": "alerts", "time": 10});
        let mut notices = Vec::new();
        validate_frame(
            "alerts",
            &mut ready,
            Delivery::Replay {
                floor: Some(20),
                batch: 1,
            },
            Frame::Event(message.clone(), 50),
            |event| notices.push(event),
        )
        .unwrap();
        assert!(notices.is_empty());
        validate_frame(
            "alerts",
            &mut ready,
            Delivery::Live,
            Frame::Event(message, 50),
            |event| notices.push(event),
        )
        .unwrap();
        assert!(matches!(notices.as_slice(), [StreamEvent::Message { .. }]));
    }

    #[test]
    fn replay_drains_before_live_and_prefers_live_order_for_overlap() {
        let event = |id| StreamEvent::Message {
            value: serde_json::json!({"id": id}),
            bytes: 20,
            source: EventSource::Live,
            observed_at: 0,
        };
        let mut replay = DeliveryBuffer::default();
        let mut live = DeliveryBuffer::default();
        replay.push(event("old"), 100);
        replay.push(event("overlap"), 100);
        live.push(event("uncached"), 100);
        live.push(event("overlap"), 100);
        let delivered: Vec<_> = replay
            .merge(live)
            .map(|event| event.id().unwrap().to_owned())
            .collect();
        assert_eq!(delivered, ["old", "uncached", "overlap"]);
    }

    #[test]
    fn keyring_service_failure_is_retryable_but_missing_credentials_are_not() {
        let error = glib::Error::new(gio::DBusError::ServiceUnknown, "Test service unavailable");
        assert!(matches!(
            request_failure(secrets::LookupError::Unavailable(error).into()),
            StreamError::Retry(_, 0)
        ));
        assert!(matches!(
            request_failure(secrets::LookupError::Missing.into()),
            StreamError::Permanent(_)
        ));
    }

    #[test]
    fn acknowledgment_must_identify_the_attempt_topic() {
        let reply = br#"{"event":"message","id":"accepted","topic":"alerts"}"#;
        assert!(valid_ack(reply, "alerts"));
        assert!(!valid_ack(reply, "other"));
        assert!(!valid_ack(b"<html>Sign in</html>", "alerts"));
        assert_eq!(retry_after("15", 0), 15);
        assert_eq!(retry_after("Thu, 01 Jan 1970 00:01:00 GMT", 30), 30);
    }
}
