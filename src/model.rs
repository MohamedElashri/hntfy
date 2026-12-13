use crate::policies::{AlertRules, HeartbeatLog, HeartbeatWatch};
use anyhow::{Result, bail};
use glib::{Uri, UriFlags};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const APP_ID: &str = "io.github.melashri.Hntfy";
pub const DEFAULT_SERVER: &str = "https://ntfy.sh";
pub const PRIORITIES: [&str; 5] = ["Minimum", "Low", "Default", "High", "Urgent"];
pub const DEFAULT_MESSAGE_BYTES: usize = 4096;
pub const MAX_DRAFT_BYTES: usize = 64 * 1024;
const MAX_RESUME_IDS: usize = 32 * 1024;
const MAX_SEQUENCE_ACTIONS: usize = 8192;
const HISTORY_LIMIT: usize = 250;
pub(crate) const MAX_SERVER_TIME: i64 = 253_402_300_799;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    #[default]
    None,
    Token,
    Basic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const OPTIONS: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "Follow system",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub quiet: bool,
    pub background: bool,
    pub appearance: Appearance,
    pub default_server: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            quiet: false,
            background: true,
            appearance: Appearance::System,
            default_server: DEFAULT_SERVER.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerProfile {
    pub id: String,
    pub name: String,
    pub server: String,
    pub credential_id: Option<String>,
    pub ca_file: Option<String>,
    #[serde(default)]
    pub alerts: AlertRules,
    #[serde(default)]
    pub history_days: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Topic {
    pub id: String,
    pub server: String,
    pub topic: String,
    pub name: String,
    pub auth: Auth,
    pub username: String,
    pub credential_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_profile_id: Option<String>,
    pub muted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted_until: Option<i64>,
    pub preview: bool,
    pub priority: u8,
    pub created: i64,
    pub import_cache: bool,
    pub alerts: AlertRules,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<HeartbeatWatch>,
}

impl Default for Topic {
    fn default() -> Self {
        Self {
            id: String::new(),
            server: String::new(),
            topic: String::new(),
            name: String::new(),
            auth: Auth::None,
            username: String::new(),
            credential_id: None,
            server_profile_id: None,
            muted: false,
            muted_until: None,
            preview: true,
            priority: 1,
            created: 0,
            import_cache: false,
            alerts: AlertRules::default(),
            heartbeat: None,
        }
    }
}

impl Topic {
    pub fn is_muted(&self, time: i64) -> bool {
        self.muted || self.muted_until.is_some_and(|until| until > time)
    }

    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.topic
        } else {
            &self.name
        }
    }

    pub fn server_label(&self) -> &str {
        self.server
            .split_once("://")
            .map_or(&self.server, |(_, host)| host)
    }

    pub fn endpoint(&self) -> String {
        format!("{}/{}", self.server, self.topic)
    }

    pub fn notification_id(&self, message: &Message) -> String {
        self.notification_id_for(message.key())
    }

    fn notification_id_for(&self, key: &str) -> String {
        format!("{}:{key}", self.id)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct History {
    pub messages: Vec<Arc<Message>>,
    pub seen: Vec<String>,
    pub last_time: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub replay_ids: Arc<BTreeMap<i64, HashSet<String>>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub replay_truncated: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub replay_dedup_limited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_replay: Option<ReplayCursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_skew: Option<i64>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub(crate) sequence_actions: Arc<HashMap<String, SequenceAction>>,
    pub heartbeat: HeartbeatLog,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_retention_anchor: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SequenceAction {
    time: i64,
    deleted: bool,
    #[serde(skip)]
    replay_batch: Option<u64>,
}

impl Message {
    pub fn key(&self) -> &str {
        if self.sequence.is_empty() {
            &self.id
        } else {
            &self.sequence
        }
    }

    pub fn preview_text(&self) -> &str {
        self.body_preview.as_deref().unwrap_or(&self.body)
    }

    pub fn summary(&self) -> Self {
        let body_preview = self.body_preview.clone().or_else(|| {
            (!self.body.is_empty()).then(|| {
                let end = self.body.floor_char_boundary(self.body.len().min(1024));
                self.body[..end].to_owned()
            })
        });
        Self {
            id: self.id.clone(),
            sequence: self.sequence.clone(),
            time: self.time,
            retention_time: self.retention_time,
            title: self.title.clone(),
            body: String::new(),
            body_preview,
            body_truncated: self.body_truncated,
            priority: self.priority,
            read: self.read,
            tags: self.tags.clone(),
            click: self.click.clone(),
            attachment: self.attachment.clone(),
            attachment_name: self.attachment_name.clone(),
            actions: self.actions.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    #[serde(flatten)]
    pub config: Topic,
    #[serde(flatten)]
    pub history: History,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Message {
    pub id: String,
    pub sequence: String,
    pub time: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_time: Option<i64>,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_preview: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub body_truncated: bool,
    pub priority: u8,
    pub read: bool,
    pub tags: Vec<String>,
    pub click: String,
    pub attachment: String,
    pub attachment_name: String,
    pub actions: Vec<WebAction>,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            id: String::new(),
            sequence: String::new(),
            time: 0,
            retention_time: None,
            title: String::new(),
            body: String::new(),
            body_preview: None,
            body_truncated: false,
            priority: 3,
            read: true,
            tags: Vec::new(),
            click: String::new(),
            attachment: String::new(),
            attachment_name: String::new(),
            actions: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAction {
    pub label: String,
    pub url: String,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn web_uri(value: &str) -> Option<Uri> {
    if value
        .chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control() || c == '\\')
    {
        return None;
    }
    let uri = Uri::parse(value, UriFlags::ENCODED | UriFlags::SCHEME_NORMALIZE).ok()?;
    (matches!(uri.scheme().as_str(), "http" | "https")
        && uri.host().is_some_and(|host| !host.is_empty())
        && uri.userinfo().is_none())
    .then_some(uri)
}

pub fn web_link(value: &str) -> Option<String> {
    web_uri(value).map(|uri| uri.to_string())
}

pub fn normalize_server(input: &str) -> Result<String> {
    let uri = web_uri(input.trim()).filter(|uri| uri.query().is_none() && uri.fragment().is_none());
    match uri {
        Some(uri) => Ok(Uri::build(
            uri.flags(),
            &uri.scheme(),
            None,
            uri.host()
                .as_deref()
                .map(|host| {
                    if host.contains(':') {
                        host.to_owned()
                    } else {
                        host.to_ascii_lowercase()
                    }
                })
                .as_deref(),
            uri.port(),
            &uri.path(),
            None,
            None,
        )
        .to_string()
        .trim_end_matches('/')
        .to_owned()),
        None => {
            bail!("Enter an HTTP or HTTPS server URL without credentials, a query, or a fragment.")
        }
    }
}

pub fn require_https(server: &str) -> Result<()> {
    if web_uri(server).is_none_or(|uri| uri.scheme() != "https") {
        bail!("Authenticated topics require an HTTPS server URL.");
    }
    Ok(())
}

pub fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub fn validate_topic(input: &str) -> Result<String> {
    let topic = input.trim();
    if topic.len() > 64 || !valid_id(topic) {
        bail!("Use 1–64 letters, numbers, underscores, or hyphens for the topic.");
    }
    Ok(topic.to_owned())
}

pub fn topic_endpoint(server: &str, input: &str) -> Result<(String, String)> {
    if !input.contains("://") {
        return Ok((normalize_server(server)?, validate_topic(input)?));
    }
    let url = normalize_server(input)?;
    if web_uri(&url).is_none_or(|uri| uri.path().len() <= 1) {
        bail!("Include the topic name at the end of the URL.");
    }
    let (server, topic) = url.rsplit_once('/').expect("URL contains a path");
    Ok((
        normalize_server(server)?,
        validate_topic(&percent_decode_str(topic).decode_utf8()?)?,
    ))
}

pub fn clean(value: &str, limit: usize) -> String {
    value.chars().filter(|&c| c != '\0').take(limit).collect()
}

fn event_text(value: &Value, limit: usize) -> String {
    clean(value.as_str().unwrap_or_default(), limit)
}

fn event_link(value: &Value) -> String {
    value.as_str().and_then(web_link).unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayCursor {
    All,
    FromCreation(i64),
    Timestamp(i64),
    MessageId { id: String, fallback: i64 },
}

impl ReplayCursor {
    fn floor(&self) -> i64 {
        match *self {
            Self::All => 1,
            Self::FromCreation(time) | Self::Timestamp(time) => time,
            Self::MessageId { fallback, .. } => fallback,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EventSource {
    Live,
    Replay(u64),
}

impl EventSource {
    fn replay_batch(self) -> Option<u64> {
        match self {
            Self::Replay(batch) => Some(batch),
            Self::Live => None,
        }
    }
}

impl History {
    fn cursor(&self) -> i64 {
        if (1..=MAX_SERVER_TIME).contains(&self.last_time) {
            return self.last_time;
        }
        self.messages
            .iter()
            .map(|message| message.time)
            .filter(|t| (1..=MAX_SERVER_TIME).contains(t))
            .max()
            .unwrap_or(0)
    }

    pub fn since(&self, topic: &Topic, time: i64) -> ReplayCursor {
        if let Some(pending) = &self.pending_replay {
            return pending.clone();
        }
        let cursor = self.cursor();
        if cursor > 0 {
            let fallback = (cursor - 1).max(1);
            return match &self.resume_id {
                Some(id) if cursor == self.last_time && resume_id_supported(id) => {
                    ReplayCursor::MessageId {
                        id: id.clone(),
                        fallback,
                    }
                }
                _ => ReplayCursor::Timestamp(fallback),
            };
        }
        if topic.import_cache {
            return ReplayCursor::All;
        }
        ReplayCursor::FromCreation(if (1..=time).contains(&topic.created) {
            topic.created
        } else {
            time
        })
    }

    pub fn normalize(&mut self) {
        let mut ids = HashSet::new();
        let mut keys = HashSet::new();
        self.messages
            .sort_by_key(|message| std::cmp::Reverse(message.time));
        self.messages.retain(|message| {
            ids.insert(message.id.clone()) && keys.insert(message.key().to_owned())
        });
        self.messages.truncate(HISTORY_LIMIT);
    }

    fn already_seen(&self, id: &str, time: i64) -> bool {
        self.replay_ids
            .get(&time)
            .is_some_and(|ids| ids.contains(id))
            || self.seen.iter().any(|seen| seen == id)
            || self.messages.iter().any(|message| message.id == id)
    }

    fn record_event(&mut self, id: &str, event_time: i64) {
        self.seen.insert(0, id.to_owned());
        self.seen.truncate(500);
        let cursor = self.cursor();
        if event_time >= cursor {
            self.last_time = event_time;
            self.resume_id = resume_id_supported(id).then(|| id.to_owned());
        } else {
            if self.last_time != cursor {
                self.resume_id = None;
            }
            self.last_time = cursor;
        }
        let floor = (self.last_time - 1).max(1);
        let floor = self
            .pending_replay
            .as_ref()
            .map_or(floor, |cursor| floor.min(cursor.floor()));
        let ids = Arc::make_mut(&mut self.replay_ids);
        ids.retain(|&second, _| second >= floor);
        if event_time >= floor {
            if ids.values().map(HashSet::len).sum::<usize>() < MAX_RESUME_IDS {
                ids.entry(event_time).or_default().insert(id.to_owned());
            } else {
                self.replay_dedup_limited = true;
            }
        }
    }

    fn remember_action(&mut self, key: &str, action: SequenceAction) {
        let sequence_actions = Arc::make_mut(&mut self.sequence_actions);
        sequence_actions.insert(key.to_owned(), action);
        if sequence_actions.len() > MAX_SEQUENCE_ACTIONS * 2 {
            let mut actions: Vec<_> = sequence_actions.drain().collect();
            actions.select_nth_unstable_by_key(MAX_SEQUENCE_ACTIONS, |(_, action)| {
                std::cmp::Reverse(action.time)
            });
            sequence_actions.extend(actions.drain(..MAX_SEQUENCE_ACTIONS));
            self.replay_dedup_limited = true;
        }
    }
}

fn resume_id_supported(id: &str) -> bool {
    // Older ntfy releases accept their generated alphanumeric IDs in the since parameter.
    (10..=12).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub enum EventChange {
    Received {
        message: Arc<Message>,
        evicted: Option<Arc<Message>>,
    },
    Withdraw {
        notification_id: String,
        changed: bool,
    },
    Recorded,
}

pub fn event_tags(event: &Value) -> impl Iterator<Item = &str> + Clone {
    event["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

pub fn apply_event(
    subscription: &mut Subscription,
    event: &Value,
    time: i64,
    source: EventSource,
) -> Option<EventChange> {
    let topic = &subscription.config;
    let history = &mut subscription.history;
    let kind = event["event"].as_str()?;
    let id = event["id"].as_str()?;
    let event_time = event["time"].as_i64()?;
    if event["topic"].as_str()? != topic.topic
        || !valid_id(id)
        || !(1..=MAX_SERVER_TIME).contains(&event_time)
        || !matches!(kind, "message" | "message_clear" | "message_delete")
        || history.already_seen(id, event_time)
    {
        return None;
    }
    let sequence = event_text(&event["sequence_id"], 128);
    if kind != "message" && sequence.is_empty() {
        return None;
    }
    if source == EventSource::Live {
        let offset = event_time - time;
        history.clock_skew = (offset.abs() > 300).then_some(offset);
    }
    history.record_event(id, event_time);
    let key = if sequence.is_empty() { id } else { &sequence };
    let existing = history.messages.iter().position(|msg| msg.key() == key);
    if existing.is_some_and(|index| history.messages[index].time > event_time) {
        return Some(EventChange::Recorded);
    }
    let later_action = history.sequence_actions.get(key).filter(|action| {
        action.time > event_time
            || (action.time == event_time
                && action.deleted
                && source
                    .replay_batch()
                    .is_some_and(|batch| action.replay_batch != Some(batch)))
    });
    if later_action.is_some_and(|action| action.deleted || kind != "message") {
        return Some(EventChange::Recorded);
    }
    let read =
        (source.replay_batch().is_some() && event_time < topic.created) || later_action.is_some();
    if kind == "message_clear"
        && history
            .sequence_actions
            .get(key)
            .is_some_and(|action| action.deleted)
    {
        return Some(EventChange::Recorded);
    }
    if kind != "message" {
        history.remember_action(
            key,
            SequenceAction {
                time: event_time,
                deleted: kind == "message_delete",
                replay_batch: source.replay_batch(),
            },
        );
    } else if later_action.is_none() && history.sequence_actions.contains_key(key) {
        Arc::make_mut(&mut history.sequence_actions).remove(key);
    }
    if kind == "message_clear" {
        let changed = existing.is_some_and(|index| {
            let message = &mut history.messages[index];
            if message.read {
                return false;
            }
            Arc::make_mut(message).read = true;
            true
        });
        return Some(EventChange::Withdraw {
            notification_id: topic.notification_id_for(key),
            changed,
        });
    }
    if let Some(index) = existing {
        history.messages.remove(index);
    }
    if kind == "message_delete" {
        return Some(EventChange::Withdraw {
            notification_id: topic.notification_id_for(&sequence),
            changed: existing.is_some(),
        });
    }
    let tags = event_tags(event)
        .take(10)
        .map(|tag| clean(tag, 48))
        .filter(|tag| !tag.is_empty())
        .collect();
    let actions = event["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|action| {
            let label = event_text(&action["label"], 80).trim().to_owned();
            let url = event_link(&action["url"]);
            (action["action"] == "view" && !label.is_empty() && !url.is_empty())
                .then_some(WebAction { label, url })
        })
        .take(3)
        .collect();
    let priority = event["priority"]
        .as_u64()
        .filter(|p| (1..=5).contains(p))
        .unwrap_or(3) as u8;
    let body = event["message"].as_str().unwrap_or_default();
    let body_truncated = body.len() > MAX_DRAFT_BYTES;
    let body = if body_truncated {
        &body[..body.floor_char_boundary(MAX_DRAFT_BYTES)]
    } else {
        body
    };
    let message = Arc::new(Message {
        id: id.to_owned(),
        sequence,
        time: event_time,
        retention_time: Some(match source {
            EventSource::Live => time,
            EventSource::Replay(_) => event_time.min(time),
        }),
        title: event_text(&event["title"], 512),
        body: body.replace('\0', ""),
        body_preview: None,
        body_truncated,
        priority,
        read,
        tags,
        click: event_link(&event["click"]),
        attachment: event_link(&event["attachment"]["url"]),
        attachment_name: event_text(&event["attachment"]["name"], 128),
        actions,
    });
    let index = history
        .messages
        .partition_point(|entry| entry.time > event_time);
    history.messages.insert(index, message.clone());
    let evicted = (history.messages.len() > HISTORY_LIMIT)
        .then(|| history.messages.pop().expect("history exceeds its limit"));
    Some(EventChange::Received { message, evicted })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Payload {
    pub title: String,
    pub message: String,
    pub priority: u8,
    pub tags: Vec<String>,
}

impl Payload {
    pub fn from_draft(title: &str, body: &str, priority: u8, tags: &str) -> Result<Self> {
        if title.len() + body.len() + tags.len() > MAX_DRAFT_BYTES {
            bail!("Message, title, and tags exceed the 64 KiB draft limit.");
        }
        if body.trim().is_empty() {
            bail!("Enter a message to send.");
        }
        Ok(Self {
            title: title.trim().to_owned(),
            message: body.to_owned(),
            priority,
            tags: tags
                .split(',')
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(str::to_owned)
                .collect(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub topic_id: String,
    pub endpoint: String,
    pub payload: Payload,
}

impl Attempt {
    pub fn new(topic: &Topic, payload: Payload) -> Self {
        Self {
            topic_id: topic.id.clone(),
            endpoint: topic.endpoint(),
            payload,
        }
    }
}

#[cfg(test)]
mod tests {
    fn apply_event(s: &mut Subscription, e: &Value, time: i64) -> Option<EventChange> {
        super::apply_event(s, e, time, EventSource::Replay(1))
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn endpoints_and_links() {
        assert_eq!(
            topic_endpoint(DEFAULT_SERVER, "https://Example.net:8443/push/my%5Ftopic/").unwrap(),
            ("https://example.net:8443/push".into(), "my_topic".into())
        );
        assert!(normalize_server("https://user:password@example.net").is_err());
        assert!(normalize_server("https://example.net/?auth=secret").is_err());
        assert!(topic_endpoint(DEFAULT_SERVER, "https://example.net/").is_err());
        assert!(web_link("file:///tmp/unsafe").is_none());
        assert!(require_https("http://localhost:8080").is_err());
    }

    #[test]
    fn events_are_filtered_deduplicated_and_replaced() {
        let mut sub = Subscription {
            config: Topic {
                id: "local".into(),
                topic: "alerts".into(),
                created: 100,
                ..Topic::default()
            },
            history: History::default(),
        };
        let mut event = json!({"event":"message", "topic":"alerts", "id":"m1", "time":99, "sequence_id":"incident", "priority":99,
            "click":"file:///tmp/unsafe", "actions":[{"action":"http","url":"https://example.net"}, {"action":"view","label":"View","url":"https://example.net"}]});
        let Some(EventChange::Received { message, .. }) = apply_event(&mut sub, &event, 101) else {
            panic!("expected a message")
        };
        assert!(message.read && message.click.is_empty());
        assert_eq!((message.priority, message.actions.len()), (3, 1));
        assert!(apply_event(&mut sub, &event, 101).is_none());
        event["id"] = json!("m2");
        event["time"] = json!(100);
        assert!(apply_event(&mut sub, &event, 101).is_some());
        assert_eq!(sub.history.messages.len(), 1);
        assert_eq!(
            sub.history.since(&sub.config, 101),
            ReplayCursor::Timestamp(99)
        );
        assert!(!sub.history.messages[0].read);
        event["id"] = json!("m3");
        event["event"] = json!("message_clear");
        assert!(matches!(
            apply_event(&mut sub, &event, 101),
            Some(EventChange::Withdraw { changed: true, .. })
        ));
        assert!(sub.history.messages[0].read);
        event["id"] = json!("m4");
        event["event"] = json!("message_delete");
        assert!(apply_event(&mut sub, &event, 101).is_some());
        assert!(sub.history.messages.is_empty());
    }

    #[test]
    fn original_message_id_can_be_used_as_the_sequence() {
        let mut sub = Subscription {
            config: Topic {
                id: "local".into(),
                topic: "alerts".into(),
                ..Topic::default()
            },
            history: History::default(),
        };
        let original =
            json!({"event": "message", "topic": "alerts", "id": "original", "time": 100});
        let mut action = json!({"event": "message_clear", "topic": "alerts", "id": "clear", "sequence_id": "original", "time": 101});
        apply_event(&mut sub, &original, 105);
        assert!(matches!(apply_event(&mut sub, &action, 105),
            Some(EventChange::Withdraw { changed: true, notification_id }) if notification_id == "local:original"));
        assert!(sub.history.messages[0].read);
        action["id"] = json!("update");
        action["event"] = json!("message");
        action["message"] = json!("Updated");
        action["time"] = json!(102);
        apply_event(&mut sub, &action, 105);
        assert_eq!(sub.history.messages.len(), 1);
        assert_eq!(sub.history.messages[0].body, "Updated");
        assert_eq!(
            sub.config.notification_id(&sub.history.messages[0]),
            "local:original"
        );
        action["id"] = json!("delete");
        action["event"] = json!("message_delete");
        action["time"] = json!(103);
        apply_event(&mut sub, &action, 105);
        assert!(sub.history.messages.is_empty());
    }

    #[test]
    fn busy_timestamp_overlap_survives_reload_without_duplicates() {
        let mut sub = Subscription {
            config: Topic {
                topic: "alerts".into(),
                ..Topic::default()
            },
            history: History::default(),
        };
        let events: Vec<_> = (0..501).map(|id| {
            json!({"event": "message", "topic": "alerts", "id": format!("msg{id:09}"), "time": 100})
        }).collect();
        for event in &events {
            assert!(apply_event(&mut sub, event, 101).is_some());
        }
        let saved = serde_json::to_string(&sub.history).unwrap();
        sub.history = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            sub.history.since(&sub.config, 101),
            ReplayCursor::MessageId {
                id: "msg000000500".into(),
                fallback: 99,
            }
        );
        for event in &events {
            assert!(apply_event(&mut sub, event, 101).is_none());
        }
        let unseen =
            json!({"event": "message", "topic": "alerts", "id": "msg000000501", "time": 100});
        assert!(apply_event(&mut sub, &unseen, 101).is_some());
    }

    #[test]
    fn older_sequence_events_cannot_replace_newer_messages_or_revive_deletions() {
        let mut sub = Subscription {
            config: Topic {
                topic: "alerts".into(),
                ..Topic::default()
            },
            history: History::default(),
        };
        let message = |id, time, body| {
            json!({
                "event": "message", "topic": "alerts", "sequence_id": "job",
                "id": id, "time": time, "message": body
            })
        };
        apply_event(&mut sub, &message("finished", 104, "Finished"), 105);
        assert!(matches!(
            apply_event(&mut sub, &message("started", 103, "Started"), 105),
            Some(EventChange::Recorded)
        ));
        assert_eq!(sub.history.messages[0].body, "Finished");
        apply_event(
            &mut sub,
            &json!({"event": "message_delete", "topic": "alerts", "sequence_id": "job", "id": "delete", "time": 105}),
            105,
        );
        let saved = serde_json::to_string(&sub.history).unwrap();
        sub.history = serde_json::from_str(&saved).unwrap();
        assert!(matches!(
            apply_event(&mut sub, &message("stale", 104, "Stale"), 106),
            Some(EventChange::Recorded)
        ));
        assert!(sub.history.messages.is_empty());
        assert!(matches!(
            apply_event(&mut sub, &message("stale_same_second", 105, "Stale"), 106),
            Some(EventChange::Recorded)
        ));
        assert!(sub.history.messages.is_empty());
        super::apply_event(
            &mut sub,
            &message("restarted", 105, "Restarted"),
            106,
            EventSource::Live,
        );
        assert_eq!(sub.history.messages[0].body, "Restarted");
    }

    #[test]
    fn live_clock_skew_does_not_hide_alerts_and_long_event_links_are_preserved() {
        let mut sub = Subscription {
            config: Topic {
                topic: "alerts".into(),
                created: 1_000,
                ..Topic::default()
            },
            history: History::default(),
        };
        let link = format!("https://example.net/attachments/{}", "A".repeat(4_200));
        for (id, time, offset) in [("slow", 500, -500), ("fast", 1_501, 501)] {
            let Some(EventChange::Received { message, .. }) = super::apply_event(
                &mut sub,
                &json!({"event": "message", "topic": "alerts", "id": id, "time": time, "click": link}),
                1_000,
                EventSource::Live,
            ) else {
                panic!("expected an alert");
            };
            assert!(!message.read);
            assert_eq!(message.click, link);
            assert_eq!(sub.history.clock_skew, Some(offset));
        }
    }

    #[test]
    fn history_retention_reports_which_notification_to_withdraw() {
        let mut sub = Subscription {
            config: Topic {
                id: "local".into(),
                topic: "alerts".into(),
                ..Topic::default()
            },
            history: History::default(),
        };
        for time in 1..=HISTORY_LIMIT as i64 {
            apply_event(
                &mut sub,
                &json!({"event": "message", "topic": "alerts", "id": format!("msg{time}"), "time": time}),
                300,
            );
        }
        let updated = json!({"event": "message", "topic": "alerts", "id": "new", "time": 300});
        let Some(EventChange::Received {
            evicted: Some(evicted),
            ..
        }) = apply_event(&mut sub, &updated, 300)
        else {
            panic!("expected a history eviction");
        };
        assert_eq!(sub.config.notification_id(&evicted), "local:msg1");
        assert_eq!(sub.history.messages.len(), HISTORY_LIMIT);
    }

    #[test]
    fn retry_identity_covers_destination_and_payload() {
        let topic = Topic {
            id: "a".into(),
            server: DEFAULT_SERVER.into(),
            topic: "deploys".into(),
            ..Topic::default()
        };
        let payload = Payload::from_draft(" title ", "message", 3, "tag, other").unwrap();
        let attempt = Attempt::new(&topic, payload.clone());
        assert_eq!(
            attempt,
            Attempt::new(
                &topic,
                Payload::from_draft("title", "message", 3, "tag,other").unwrap()
            )
        );
        assert_ne!(
            attempt,
            Attempt::new(
                &Topic {
                    topic: "other".into(),
                    ..topic
                },
                payload
            )
        );
        assert!(Payload::from_draft("title", &"é".repeat(MAX_DRAFT_BYTES / 2), 3, "").is_err());
    }

    #[test]
    fn incoming_body_limit_preserves_utf8_and_marks_truncation() {
        let mut subscription = Subscription {
            config: Topic {
                topic: "alerts".into(),
                ..Topic::default()
            },
            history: History::default(),
        };
        let body = format!("{}é", "x".repeat(MAX_DRAFT_BYTES - 1));
        let event = json!({"event": "message", "topic": "alerts", "id": "test", "time": 10, "message": body});
        let Some(EventChange::Received { message, .. }) =
            apply_event(&mut subscription, &event, 10)
        else {
            panic!("expected a received message");
        };
        assert_eq!(message.body.len(), MAX_DRAFT_BYTES - 1);
        assert!(message.body_truncated);
    }
}
