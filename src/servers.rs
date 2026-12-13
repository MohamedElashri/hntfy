use crate::{
    model::{Auth, ServerProfile, Topic, normalize_server, now, require_https, validate_topic},
    policies::{AlertRules, HeartbeatWatch, WatchSchedule},
    store::Manifest,
    transport::{private_ca, valid_token},
};
use anyhow::{Context, Result, bail};
use gio::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet, fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::PathBuf,
};

const MAX_IMPORT_BYTES: u64 = 1024 * 1024;
const MAX_IMPORT_TOPICS: usize = 1000;

pub struct ServerEdit {
    pub name: String,
    pub server: String,
    pub token: String,
    pub remove_token: bool,
    pub ca_file: Option<String>,
    pub alerts: AlertRules,
    pub history_days: u16,
}

impl ServerEdit {
    pub fn profile(&self, previous: Option<&ServerProfile>) -> Result<ServerProfile> {
        let name = server_name(&self.name)?;
        let server = normalize_server(&self.server)?;
        if previous.is_some_and(|profile| profile.server != server) {
            bail!("Add a new server profile to use a different URL.");
        }
        if !self.token.is_empty()
            && (self.remove_token || self.token.len() > 4096 || !valid_token(&self.token))
        {
            bail!("Enter a valid access token or choose to remove the saved token.");
        }
        let credential_id = previous
            .filter(|_| !self.remove_token)
            .and_then(|profile| profile.credential_id.clone());
        if credential_id.is_some() || !self.token.is_empty() {
            require_https(&server)?;
        }
        private_ca(&server, self.ca_file.as_deref())?;
        Ok(ServerProfile {
            id: previous.map_or_else(|| glib::uuid_string_random().to_string(), |p| p.id.clone()),
            name: name.into(),
            server,
            credential_id,
            ca_file: self.ca_file.clone(),
            alerts: self.alerts.clone(),
            history_days: self.history_days,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionExport {
    version: u8,
    pub topics: Vec<PortableTopic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    servers: Vec<PortableServer>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableServer {
    server: String,
    name: String,
    #[serde(default, skip_serializing_if = "AlertRules::is_empty")]
    alerts: AlertRules,
    history_days: u16,
}

impl From<PortableServer> for ServerProfile {
    fn from(entry: PortableServer) -> Self {
        Self {
            id: glib::uuid_string_random().to_string(),
            name: entry.name,
            server: entry.server,
            credential_id: None,
            ca_file: None,
            alerts: entry.alerts,
            history_days: entry.history_days,
        }
    }
}

fn server_name(value: &str) -> Result<&str> {
    let name = value.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        bail!("Enter a server name of 1–80 characters.");
    }
    Ok(name)
}

fn validate_alerts(alerts: &AlertRules) -> Result<AlertRules> {
    let (start, end) = alerts
        .quiet_hours
        .as_ref()
        .map_or_else(Default::default, |hours| hours.labels());
    AlertRules::parse(&alerts.inbox_tags.join(","), &start, &end)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableTopic {
    pub server: String,
    pub topic: String,
    name: String,
    muted: bool,
    preview: bool,
    priority: u8,
    #[serde(default, skip_serializing)]
    requires_authentication: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth: Option<Auth>,
    #[serde(default, skip_serializing_if = "AlertRules::is_empty")]
    alerts: AlertRules,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    heartbeat: Option<WatchSchedule>,
}

impl SubscriptionExport {
    pub fn new<'a>(topics: impl Iterator<Item = &'a Topic>, profiles: &[ServerProfile]) -> Self {
        let topics: Vec<_> = topics
            .map(|topic| {
                let auth = if let Some(id) = &topic.server_profile_id {
                    if profiles
                        .iter()
                        .find(|profile| &profile.id == id)
                        .is_none_or(|profile| profile.credential_id.is_some())
                    {
                        Auth::Token
                    } else {
                        Auth::None
                    }
                } else {
                    topic.auth
                };
                PortableTopic {
                    server: topic.server.clone(),
                    alerts: topic.alerts.clone(),
                    heartbeat: topic.heartbeat.as_ref().map(|watch| watch.schedule.clone()),
                    topic: topic.topic.clone(),
                    name: topic.name.clone(),
                    muted: topic.muted,
                    preview: topic.preview,
                    priority: topic.priority,
                    requires_authentication: false,
                    auth: (auth != Auth::None).then_some(auth),
                }
            })
            .collect();
        let endpoints: HashSet<_> = topics.iter().map(|topic| topic.server.as_str()).collect();
        let servers = profiles
            .iter()
            .filter(|profile| endpoints.contains(profile.server.as_str()))
            .map(|profile| PortableServer {
                server: profile.server.clone(),
                name: profile.name.clone(),
                alerts: profile.alerts.clone(),
                history_days: profile.history_days,
            })
            .collect();
        Self {
            version: 2,
            topics,
            servers,
        }
    }

    pub fn has_server_settings(&self) -> bool {
        !self.servers.is_empty()
    }

    pub fn apply(self, manifest: &mut Manifest, use_saved_profiles: bool) -> Vec<String> {
        let profiles = if use_saved_profiles {
            manifest.servers.as_slice()
        } else {
            &[]
        };
        let mut existing: HashSet<_> = manifest
            .subscriptions
            .iter()
            .filter_map(|topic| {
                normalize_server(&topic.server)
                    .ok()
                    .map(|server| (server, topic.topic.clone()))
            })
            .collect();
        let mut configured: HashSet<_> =
            existing.iter().map(|(server, _)| server.clone()).collect();
        configured.extend(manifest.servers.iter().map(|p| p.server.clone()));
        let mut added = Vec::new();
        for entry in self.topics {
            if existing.insert((entry.server.clone(), entry.topic.clone())) {
                let topic = entry.subscription(profiles);
                added.push(topic.id.clone());
                manifest.subscriptions.push(topic);
            }
        }
        manifest.servers.extend(
            self.servers
                .into_iter()
                .filter(|entry| !configured.contains(&entry.server))
                .map(ServerProfile::from),
        );
        added
    }

    pub async fn read(path: PathBuf) -> Result<Self> {
        gio::spawn_blocking(move || {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .context("Could not open the subscriptions file.")?;
            if !file.metadata()?.is_file() {
                bail!("Choose a regular local subscriptions file.");
            }
            let mut input = Vec::new();
            file.take(MAX_IMPORT_BYTES + 1).read_to_end(&mut input)?;
            if input.len() as u64 > MAX_IMPORT_BYTES {
                bail!("The subscriptions file exceeds 1 MiB.");
            }
            let mut export: Self = serde_json::from_slice(&input).with_context(|| {
                let filename = path.file_name().unwrap_or_default().to_string_lossy();
                format!("“{filename}” is not a Hntfy subscriptions file.")
            })?;
            if !matches!(export.version, 1 | 2)
                || export.topics.len() > MAX_IMPORT_TOPICS
                || (export.version == 1 && !export.servers.is_empty())
            {
                bail!("Unsupported subscriptions file version or more than 1,000 topics.");
            }
            for entry in &mut export.topics {
                entry.server = normalize_server(&entry.server)?;
                entry.topic = validate_topic(&entry.topic)?;
                entry.alerts = validate_alerts(&entry.alerts)?;
                if let Some(watch) = &entry.heartbeat {
                    entry.heartbeat =
                        WatchSchedule::parse(&watch.time_label(), watch.grace, &watch.tag)?;
                }
                if entry.name.chars().any(char::is_control) || !(1..=5).contains(&entry.priority) {
                    bail!("The subscriptions file contains invalid topic settings.");
                }
            }
            let endpoints: HashSet<_> = export
                .topics
                .iter()
                .map(|topic| topic.server.as_str())
                .collect();
            let mut profiles = HashSet::new();
            for entry in &mut export.servers {
                entry.server = normalize_server(&entry.server)?;
                entry.name = server_name(&entry.name)?.to_owned();
                entry.alerts = validate_alerts(&entry.alerts)?;
                if entry.history_days > 3650
                    || !endpoints.contains(entry.server.as_str())
                    || !profiles.insert(entry.server.as_str())
                {
                    bail!("The subscriptions file contains invalid or duplicate server settings.");
                }
            }
            Ok(export)
        })
        .await
        .map_err(|_| anyhow::anyhow!("Could not read the subscriptions file."))?
    }

    pub async fn write(&self, file: &gio::File) -> Result<()> {
        let data = serde_json::to_vec_pretty(self)?;
        if self.topics.len() > MAX_IMPORT_TOPICS || data.len() as u64 > MAX_IMPORT_BYTES {
            bail!("The subscriptions exceed the portable export limit.");
        }
        file.replace_contents_future(
            data,
            None,
            false,
            gio::FileCreateFlags::PRIVATE | gio::FileCreateFlags::REPLACE_DESTINATION,
        )
        .await
        .map_err(|(_, error)| error)
        .context("Could not save the subscriptions file.")?;
        Ok(())
    }
}

impl PortableTopic {
    fn subscription(self, profiles: &[ServerProfile]) -> Topic {
        let auth = self.auth.unwrap_or(if self.requires_authentication {
            Auth::Token
        } else {
            Auth::None
        });
        let profile_id = (auth != Auth::Basic)
            .then(|| {
                profiles.iter().find(|profile| {
                    profile.server == self.server
                        && (auth == Auth::None || profile.credential_id.is_some())
                })
            })
            .flatten()
            .map(|profile| profile.id.clone());
        let auth = if profile_id.is_some() {
            Auth::None
        } else {
            auth
        };
        Topic {
            id: glib::uuid_string_random().to_string(),
            server: self.server,
            topic: self.topic,
            name: self.name,
            auth,
            server_profile_id: profile_id,
            muted: self.muted,
            preview: self.preview,
            priority: self.priority,
            alerts: self.alerts,
            heartbeat: self.heartbeat.map(|schedule| HeartbeatWatch {
                id: glib::uuid_string_random().to_string(),
                started: now(),
                schedule,
            }),
            created: now(),
            ..Topic::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_edits_keep_credentials_on_the_original_https_url() {
        let mut edit = ServerEdit {
            name: "Homelab".into(),
            server: "https://Example.net:8443/ntfy/".into(),
            token: "tk_example".into(),
            remove_token: false,
            ca_file: None,
            alerts: AlertRules::default(),
            history_days: 0,
        };
        let saved = edit.profile(None).unwrap();
        assert_eq!(saved.server, "https://example.net:8443/ntfy");
        edit.server = "http://example.net".into();
        assert!(edit.profile(None).is_err());
        edit.server = "https://other.example.net/ntfy".into();
        assert!(edit.profile(Some(&saved)).is_err());
    }

    #[test]
    fn subscription_files_round_trip_and_normalize_servers() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("subscriptions.json");
        let topic = Topic {
            server: "https://Example.net/ntfy/".into(),
            topic: "backups".into(),
            ..Topic::default()
        };
        let export = SubscriptionExport::new([&topic].into_iter(), &[]);
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    export.write(&gio::File::for_path(&path)).await.unwrap();
                    let read = SubscriptionExport::read(path).await.unwrap();
                    assert_eq!(read.topics.len(), 1);
                    assert_eq!(read.topics[0].server, "https://example.net/ntfy");
                    assert_eq!(read.topics[0].topic, "backups");
                })
            })
            .unwrap();
    }

    #[test]
    fn backup_restores_basic_mode_and_new_server_policies_without_secrets() {
        let server = "https://ntfy.example.net";
        let profile = ServerProfile {
            id: "local-profile".into(),
            name: "Lab".into(),
            server: server.into(),
            credential_id: Some("server-keyring-id".into()),
            ca_file: Some("/local/private.pem".into()),
            alerts: AlertRules::parse("success", "00:00", "05:00").unwrap(),
            history_days: 7,
        };
        let topic = Topic {
            topic: "backups".into(),
            server: server.into(),
            auth: Auth::Basic,
            username: "local-user".into(),
            credential_id: Some("topic-keyring-id".into()),
            ..Topic::default()
        };
        let json = serde_json::to_string(&SubscriptionExport::new(
            [&topic].into_iter(),
            std::slice::from_ref(&profile),
        ))
        .unwrap();
        for secret in ["local-profile", "keyring-id", "local-user", "private.pem"] {
            assert!(!json.contains(secret));
        }
        let mut manifest = crate::store::State::default().manifest();
        let export = serde_json::from_str::<SubscriptionExport>(&json).unwrap();
        assert_eq!(export.apply(&mut manifest, true).len(), 1);
        let restored = &manifest.subscriptions[0];
        assert_eq!(restored.auth, Auth::Basic);
        assert!(restored.credential_id.is_none() && restored.username.is_empty());
        assert_eq!(manifest.servers[0].alerts, profile.alerts);
        assert_eq!(manifest.servers[0].history_days, 7);
        assert!(manifest.servers[0].ca_file.is_none());

        manifest.servers[0] = profile;
        manifest.servers[0].history_days = 365;
        manifest.subscriptions.clear();
        let export = serde_json::from_str::<SubscriptionExport>(&json).unwrap();
        assert_eq!(export.apply(&mut manifest, true).len(), 1);
        assert_eq!(manifest.servers.len(), 1);
        assert_eq!(manifest.servers[0].history_days, 365);
        assert_eq!(manifest.subscriptions[0].auth, Auth::Basic);
        assert!(manifest.subscriptions[0].server_profile_id.is_none());
    }

    #[test]
    fn legacy_backups_retain_their_authentication_requirement() {
        let json = r#"{"version":1,"topics":[{"server":"https://ntfy.example.net","topic":"test","name":"","muted":false,"preview":true,"priority":3,"requires_authentication":true}]}"#;
        let mut export: SubscriptionExport = serde_json::from_str(json).unwrap();
        let topic = export.topics.pop().unwrap().subscription(&[]);
        assert_eq!(topic.auth, Auth::Token);
    }

    #[test]
    fn portable_subscriptions_only_link_matching_profiles_with_consent() {
        let server = "https://ntfy.example.net".to_owned();
        let profile = ServerProfile {
            id: "homelab".into(),
            name: "Homelab".into(),
            server: server.clone(),
            credential_id: Some("keyring-id".into()),
            ca_file: Some("/private/ca.pem".into()),
            alerts: AlertRules::default(),
            history_days: 0,
        };
        let topic = Topic {
            server,
            topic: "backups".into(),
            server_profile_id: Some(profile.id.clone()),
            muted: true,
            preview: false,
            priority: 4,
            ..Topic::default()
        };
        let export = SubscriptionExport::new([&topic].into_iter(), std::slice::from_ref(&profile));
        let json = serde_json::to_string(&export).unwrap();
        assert!(
            !json.contains("keyring-id") && !json.contains("ca.pem") && !json.contains("homelab")
        );
        let mut restored: SubscriptionExport = serde_json::from_str(&json).unwrap();
        let without_profile = restored.topics.pop().unwrap().subscription(&[]);
        assert_eq!(without_profile.auth, Auth::Token);
        assert!(without_profile.credential_id.is_none());
        assert!(without_profile.server_profile_id.is_none());
        assert!(without_profile.muted && !without_profile.preview);
        assert_eq!(without_profile.priority, 4);
        let mut restored: SubscriptionExport = serde_json::from_str(&json).unwrap();
        let with_profile = restored.topics.pop().unwrap().subscription(&[profile]);
        assert_eq!(with_profile.server_profile_id.as_deref(), Some("homelab"));
        assert!(with_profile.credential_id.is_none());
    }
}
