use crate::{
    history_db,
    model::{
        EventChange, EventSource, History, ServerProfile, Settings, Subscription, Topic,
        apply_event, event_tags, valid_id,
    },
    policies::{HeartbeatLog, retention_cutoff},
    transport::ReplayNotice,
};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::lock::Mutex;
use gio::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    cell::{Ref, RefCell},
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as SyncMutex},
};

const PROFILE_VERSION: u8 = 4;
const DATABASE_SUFFIXES: [&str; 4] = ["", "-journal", "-wal", "-shm"];

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "lowercase")]
pub enum Cleanup {
    History(String),
    Credential(String),
}

#[derive(Default)]
pub struct State {
    pub settings: Settings,
    pub servers: Vec<ServerProfile>,
    pub subscriptions: Vec<Subscription>,
    pub cleanup: Vec<Cleanup>,
    version: u8,
    indices: HashMap<String, usize>,
}

#[derive(Deserialize)]
struct SavedState {
    version: u8,
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    servers: Vec<ServerProfile>,
    subscriptions: Vec<Subscription>,
    #[serde(default)]
    cleanup: Vec<Cleanup>,
}

#[derive(Clone, Serialize)]
pub struct Manifest {
    version: u8,
    pub settings: Settings,
    pub servers: Vec<ServerProfile>,
    pub subscriptions: Vec<Topic>,
    pub cleanup: Vec<Cleanup>,
}

impl State {
    pub fn manifest(&self) -> Manifest {
        Manifest {
            version: PROFILE_VERSION,
            settings: self.settings.clone(),
            servers: self.servers.clone(),
            subscriptions: self
                .subscriptions
                .iter()
                .map(|sub| sub.config.clone())
                .collect(),
            cleanup: self.cleanup.clone(),
        }
    }

    pub fn find(&self, id: &str) -> Option<&Subscription> {
        self.index(id)
            .and_then(|index| self.subscriptions.get(index))
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut Subscription> {
        let index = self.index(id)?;
        self.subscriptions.get_mut(index)
    }

    pub fn index(&self, id: &str) -> Option<usize> {
        self.indices.get(id).copied()
    }

    fn rebuild_index(&mut self) {
        self.indices = self
            .subscriptions
            .iter()
            .enumerate()
            .map(|(index, sub)| (sub.config.id.clone(), index))
            .collect();
    }

    pub fn apply_manifest(&mut self, manifest: Manifest) -> Vec<Subscription> {
        let mut previous: std::collections::HashMap<_, _> = self
            .subscriptions
            .drain(..)
            .map(|sub| (sub.config.id.clone(), sub))
            .collect();
        self.subscriptions = manifest
            .subscriptions
            .into_iter()
            .map(|config| {
                let history = previous
                    .remove(&config.id)
                    .map(|sub| sub.history)
                    .unwrap_or_default();
                Subscription { config, history }
            })
            .collect();
        self.settings = manifest.settings;
        self.servers = manifest.servers;
        self.cleanup = manifest.cleanup;
        self.version = PROFILE_VERSION;
        self.rebuild_index();
        previous.into_values().collect()
    }
}

#[derive(Clone)]
pub struct Storage {
    directory: PathBuf,
    ledgers: Arc<SyncMutex<HashMap<String, history_db::Ledger>>>,
}

impl Storage {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            ledgers: Arc::default(),
        }
    }

    pub fn desktop() -> Self {
        Self::new(glib::user_data_dir().join("hntfy"))
    }

    fn manifest_path(&self) -> PathBuf {
        self.directory.join("state.json")
    }

    fn history_path(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            bail!("Invalid subscription ID.");
        }
        Ok(self.directory.join(format!("history-{id}.json")))
    }

    fn history_database_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self.history_path(id)?.with_extension("sqlite3"))
    }

    fn history_source(&self, id: &str) -> Result<PathBuf> {
        let database = self.history_database_path(id)?;
        match fs::symlink_metadata(&database) {
            Ok(_) => Ok(database),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.history_path(id),
            Err(error) => {
                Err(error).with_context(|| format!("Could not inspect {}", database.display()))
            }
        }
    }

    fn protect_database(path: &Path) -> Result<()> {
        private_file(path)?;
        for suffix in &DATABASE_SUFFIXES[1..] {
            let sidecar = sidecar_path(path, suffix);
            match private_file(&sidecar) {
                Ok(_) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Could not inspect {}", sidecar.display()));
                }
            }
        }
        Ok(())
    }

    fn read_history(&self, id: &str) -> Result<History> {
        let path = self.history_source(id)?;
        if path.extension().is_some_and(|ext| ext == "sqlite3") {
            Self::protect_database(&path)?;
            let history = history_db::load(&path)
                .with_context(|| format!("Could not open {}", path.display()))?;
            self.ledgers
                .lock()
                .expect("history ledgers")
                .insert(id.to_owned(), history_db::Ledger::from_history(&history));
            Ok(history)
        } else {
            Ok(read_json(&path)?.unwrap_or_default())
        }
    }

    fn lock(&self) -> Result<File> {
        self.ensure_directory()?;
        // Keep this file in place so every process locks the same inode.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.directory.join("profile.lock"))
            .context("Could not open the profile lock")?;
        secure_file(&lock)?;
        match lock.try_lock() {
            Ok(()) => Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("This Hntfy profile is already open in another session.")
            }
            Err(error) => Err(error).context("Could not lock the Hntfy profile"),
        }
    }

    fn load(&self) -> Result<(State, Vec<(String, anyhow::Error)>)> {
        let Some(mut manifest) = read_json::<SavedState>(&self.manifest_path())? else {
            return Ok((State::default(), Vec::new()));
        };
        if !(1..=PROFILE_VERSION).contains(&manifest.version) {
            bail!("Unsupported state file version {}.", manifest.version);
        }
        let mut ids = HashSet::new();
        let mut damaged = Vec::new();
        for subscription in &mut manifest.subscriptions {
            let id = &subscription.config.id;
            if !valid_id(id) || !ids.insert(id.clone()) {
                bail!("Invalid or duplicate subscription ID.");
            }
            if manifest.version >= 2 {
                subscription.history = match self.read_history(id) {
                    Ok(history) => history,
                    Err(error) => {
                        let unsupported = error.is::<history_db::UnsupportedSchema>();
                        damaged.push((id.clone(), error));
                        if unsupported {
                            History::default()
                        } else {
                            read_json(&self.history_path(id)?)
                                .ok()
                                .flatten()
                                .unwrap_or_default()
                        }
                    }
                };
            }
            subscription.history.normalize();
        }
        let mut jobs = HashSet::new();
        for job in &manifest.cleanup {
            let id = match job {
                Cleanup::History(id) | Cleanup::Credential(id) => id,
            };
            if !valid_id(id) {
                bail!("Invalid cleanup entry.");
            }
        }
        manifest.cleanup.retain(|job| jobs.insert(job.clone()));
        let mut state = State {
            settings: manifest.settings,
            servers: manifest.servers,
            subscriptions: manifest.subscriptions,
            cleanup: manifest.cleanup,
            version: manifest.version,
            indices: HashMap::new(),
        };
        state.rebuild_index();
        Ok((state, damaged))
    }

    fn preserve_history(&self, id: &str) -> Result<Option<PathBuf>> {
        let path = self.history_source(id)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() || metadata.is_symlink() => (),
            Ok(_) => bail!("{} is not a history file", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("Could not inspect {}", path.display()));
            }
        }
        let extension = path
            .extension()
            .expect("history files have an extension")
            .to_string_lossy();
        let backup = path.with_extension(format!(
            "{extension}.corrupt-{}",
            glib::uuid_string_random()
        ));
        if extension == "sqlite3" {
            for suffix in &DATABASE_SUFFIXES[1..] {
                let sidecar = sidecar_path(&path, suffix);
                match fs::rename(&sidecar, sidecar_path(&backup, suffix)) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("Could not preserve {}", sidecar.display()));
                    }
                }
            }
        }
        fs::rename(&path, &backup)
            .with_context(|| format!("Could not preserve {}", path.display()))?;
        Ok(Some(backup))
    }

    pub async fn save_manifest(&self, manifest: &Manifest) -> Result<()> {
        self.ensure_directory()?;
        write_json(&self.manifest_path(), manifest).await
    }

    pub async fn save_history(&self, id: &str, history: History) -> Result<()> {
        self.ensure_directory()?;
        let path = self.history_database_path(id)?;
        let legacy = self.history_path(id)?;
        let id = id.to_owned();
        let ledgers = Arc::clone(&self.ledgers);
        gio::spawn_blocking(move || {
            let previous = ledgers.lock().expect("history ledgers").get(&id).cloned();
            let current = history_db::Ledger::from_history(&history);
            match Self::protect_database(&path) {
                Ok(()) => (),
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Could not protect {}", path.display()));
                }
            }
            history_db::save(&path, history, previous.as_ref())
                .with_context(|| format!("Could not save {}", path.display()))?;
            ledgers.lock().expect("history ledgers").insert(id, current);
            match fs::remove_file(&legacy) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).with_context(|| {
                    format!("Could not remove migrated history {}", legacy.display())
                }),
            }
        })
        .await
        .map_err(|_| anyhow!("The history writer stopped unexpectedly."))?
    }

    pub async fn delete_history(&self, id: &str) -> Result<()> {
        let mut files = vec![self.history_path(id)?];
        let database = self.history_database_path(id)?;
        files.extend(DATABASE_SUFFIXES.map(|suffix| sidecar_path(&database, suffix)));
        let prefix = format!("history-{id}.");
        for entry in
            fs::read_dir(&self.directory).context("Could not list history recovery copies")?
        {
            let entry = entry.context("Could not inspect a history recovery copy")?;
            if entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .is_some_and(is_history_recovery_file)
            {
                files.push(entry.path());
            }
        }
        // The journal entry stays pending until the primary file and every backup are gone.
        for path in files {
            match gio::File::for_path(&path)
                .delete_future(glib::Priority::DEFAULT)
                .await
            {
                Ok(()) => (),
                Err(err) if err.matches(gio::IOErrorEnum::NotFound) => (),
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("Could not delete {}", path.display()));
                }
            }
        }
        self.ledgers.lock().expect("history ledgers").remove(id);
        Ok(())
    }

    fn ensure_directory(&self) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)
            .with_context(|| format!("Could not create {}", self.directory.display()))?;
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.directory)
            .with_context(|| format!("Could not open {}", self.directory.display()))?;
        secure_permissions(&dir, 0o700)
            .with_context(|| format!("Could not protect {}", self.directory.display()))
    }
}

fn private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    secure_file(&file)?;
    Ok(file)
}

fn secure_file(file: &File) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Expected a regular profile file."));
    }
    secure_permissions(file, 0o600)
}

fn secure_permissions(file: &File, mode: u32) -> io::Result<()> {
    let metadata = file.metadata()?;
    // geteuid reads process state and has no pointer or lifetime preconditions.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The profile must belong to this user.",
        ));
    }
    if metadata.mode() & 0o7777 != mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn is_history_recovery_file(name: &str) -> bool {
    if let Some(uuid) = name.strip_prefix("json.corrupt-") {
        return glib::uuid_string_is_valid(uuid);
    }
    let Some(uuid) = name
        .strip_prefix("sqlite3.corrupt-")
        .or_else(|| name.strip_prefix("sqlite3.new-"))
    else {
        return false;
    };
    DATABASE_SUFFIXES.iter().any(|suffix| {
        uuid.strip_suffix(suffix)
            .is_some_and(glib::uuid_string_is_valid)
    })
}

struct HistoryWarning {
    message: String,
    blocked: bool,
    incompatible: bool,
}

fn prune_expired(subscription: &mut Subscription, days: u16, time: i64) -> (bool, Vec<String>) {
    let Some(cutoff) = retention_cutoff(days, time) else {
        return (false, Vec::new());
    };
    let history = &mut subscription.history;
    // Old messages only carry server timestamps. Persist one upper bound for
    // those dates so reopening a profile cannot keep extending future dates.
    let migrated = history.legacy_retention_anchor.is_none()
        && history
            .messages
            .iter()
            .any(|message| message.retention_time.is_none() && message.time > time);
    if migrated {
        history.legacy_retention_anchor = Some(time);
    }
    let anchor = history.legacy_retention_anchor.unwrap_or(time);
    let mut expired = Vec::new();
    history.messages.retain(|message| {
        let retention_time = message
            .retention_time
            .unwrap_or_else(|| message.time.min(anchor));
        if retention_time < cutoff {
            expired.push(subscription.config.notification_id(message));
            false
        } else {
            true
        }
    });
    (migrated || !expired.is_empty(), expired)
}

pub enum ReadChange {
    Unchanged,
    Changed(String),
}

/// One writer owns the profile across processes, and all async changes use the same queue.
pub struct Profile {
    storage: Storage,
    lock: RefCell<Option<File>>,
    state: RefCell<State>,
    unavailable: RefCell<Option<String>>,
    writer: Mutex<()>,
    dirty: RefCell<HashSet<String>>,
    history_warnings: RefCell<HashMap<String, HistoryWarning>>,
}

impl Profile {
    pub fn new(storage: Storage) -> Self {
        Self {
            storage,
            lock: RefCell::new(None),
            state: RefCell::default(),
            unavailable: RefCell::new(None),
            writer: Mutex::new(()),
            dirty: RefCell::default(),
            history_warnings: RefCell::default(),
        }
    }

    #[cfg(test)]
    pub fn open(&self) -> Result<()> {
        if self.lock.borrow().is_some() {
            return Ok(());
        }
        self.finish_open(open_profile(&self.storage))
    }

    pub async fn open_async(&self) -> Result<()> {
        let storage = self.storage.clone();
        let opened = gio::spawn_blocking(move || open_profile(&storage))
            .await
            .map_err(|_| anyhow!("The profile reader stopped unexpectedly."))
            .and_then(|result| result);
        self.finish_open(opened)
    }

    fn finish_open(&self, opened: Result<OpenedProfile>) -> Result<()> {
        let result = opened.map(
            |OpenedProfile {
                 lock,
                 state,
                 damaged,
             }| {
                self.lock.replace(Some(lock));
                self.state.replace(state);
                for (id, error) in damaged {
                    eprintln!("Could not load history for {id}: {error:#}");
                    if error.is::<history_db::UnsupportedSchema>() {
                        self.history_warnings.borrow_mut().insert(
                            id,
                            HistoryWarning {
                                message: format!("{error:#} The history file was left in place."),
                                blocked: true,
                                incompatible: true,
                            },
                        );
                    } else {
                        self.preserve_history(&id);
                    }
                }
            },
        );
        self.unavailable.replace(
            result
                .as_ref()
                .err()
                .map(|error: &anyhow::Error| format!("{error:#}")),
        );
        result
    }

    pub fn error(&self) -> Option<String> {
        self.unavailable.borrow().clone()
    }

    pub fn state(&self) -> Ref<'_, State> {
        self.state.borrow()
    }

    pub fn history_warning(&self, id: &str) -> Option<String> {
        self.history_warnings
            .borrow()
            .get(id)
            .map(|warning| warning.message.clone())
    }

    pub fn incompatible_history(&self, id: &str) -> bool {
        self.history_warnings
            .borrow()
            .get(id)
            .is_some_and(|warning| warning.incompatible)
    }

    pub async fn load_bodies(
        &self,
        requests: HashMap<String, Vec<String>>,
    ) -> Vec<(String, String)> {
        let storage = self.storage.clone();
        let requested: Vec<_> = requests
            .iter()
            .flat_map(|(topic, ids)| ids.iter().map(move |id| (topic.clone(), id.clone())))
            .collect();
        let loaded = gio::spawn_blocking(move || {
            requests
                .into_iter()
                .map(|(topic, ids)| {
                    let result = storage.history_database_path(&topic).and_then(|path| {
                        Storage::protect_database(&path)?;
                        history_db::bodies(&path, &ids)
                    });
                    (topic, ids, result)
                })
                .collect::<Vec<_>>()
        })
        .await;
        let Ok(loaded) = loaded else {
            eprintln!("The message reader stopped unexpectedly.");
            return requested;
        };
        let mut missing = Vec::new();
        let mut state = self.state.borrow_mut();
        for (topic, ids, result) in loaded {
            let Some(sub) = state.find_mut(&topic) else {
                continue;
            };
            let mut bodies: HashMap<_, _> = match result {
                Ok(bodies) => bodies.into_iter().collect(),
                Err(error) => {
                    eprintln!("Could not load message bodies: {error:#}");
                    missing.extend(ids.into_iter().map(|id| (topic.clone(), id)));
                    continue;
                }
            };
            for message in sub
                .history
                .messages
                .iter_mut()
                .filter(|message| message.body_preview.is_some())
            {
                if let Some(body) = bodies.remove(&message.id) {
                    let message = Arc::make_mut(message);
                    message.body = body;
                    message.body_preview = None;
                } else if ids.contains(&message.id) {
                    missing.push((topic.clone(), message.id.clone()));
                }
            }
        }
        missing
    }

    pub fn record_replay(&self, id: &str, notice: ReplayNotice) -> bool {
        if self.incompatible_history(id) {
            return false;
        }
        let mut state = self.state.borrow_mut();
        let Some(subscription) = state.find_mut(id) else {
            return false;
        };
        let history = &mut subscription.history;
        match notice {
            ReplayNotice::Truncated if !history.replay_truncated => history.replay_truncated = true,
            ReplayNotice::Deferred(cursor) if history.pending_replay.is_none() => {
                history.pending_replay = Some(cursor)
            }
            ReplayNotice::Complete if history.pending_replay.is_some() => {
                history.pending_replay = None
            }
            _ => return false,
        }
        self.dirty.borrow_mut().insert(id.to_owned());
        true
    }

    fn ensure_writable(&self) -> Result<()> {
        if self.lock.borrow().is_none() {
            bail!(
                "{}",
                self.error()
                    .unwrap_or_else(|| "The Hntfy profile is unavailable.".into())
            );
        }
        Ok(())
    }

    fn preserve_history(&self, id: &str) -> bool {
        let warning = match self.storage.preserve_history(id) {
            Ok(Some(backup)) => HistoryWarning {
                message: format!("Damaged history was preserved in {}.", backup.display()),
                blocked: false,
                incompatible: false,
            },
            Ok(None) => HistoryWarning {
                message: "This topic’s previous history could not be read.".into(),
                blocked: false,
                incompatible: false,
            },
            Err(error) => HistoryWarning {
                message: format!(
                    "New history cannot be saved until the old file can be preserved. {error:#}"
                ),
                blocked: true,
                incompatible: false,
            },
        };
        let preserved = !warning.blocked;
        self.history_warnings
            .borrow_mut()
            .insert(id.to_owned(), warning);
        preserved
    }

    async fn migrate(&self) -> Result<()> {
        let (manifest, histories) = {
            let state = self.state.borrow();
            if state.version == 0 || state.version == PROFILE_VERSION {
                return Ok(());
            }
            let histories: Vec<_> = state
                .subscriptions
                .iter()
                .filter(|_| state.version == 1)
                .map(|sub| (sub.config.id.clone(), sub.history.clone()))
                .collect();
            (state.manifest(), histories)
        };
        for (id, history) in histories {
            self.storage.save_history(&id, history).await?;
        }
        self.storage.save_manifest(&manifest).await?;
        self.state.borrow_mut().version = PROFILE_VERSION;
        Ok(())
    }

    pub async fn commit(
        &self,
        update: impl FnOnce(&mut Manifest) -> Result<()>,
    ) -> Result<Vec<Subscription>> {
        self.ensure_writable()?;
        let _guard = self.writer.lock().await;
        let mut manifest = self.state.borrow().manifest();
        update(&mut manifest)?;
        self.migrate().await?;
        self.storage.save_manifest(&manifest).await?;
        let removed = self.state.borrow_mut().apply_manifest(manifest);
        for sub in &removed {
            self.dirty.borrow_mut().remove(&sub.config.id);
            self.history_warnings.borrow_mut().remove(&sub.config.id);
        }
        Ok(removed)
    }

    pub fn receive(
        &self,
        id: &str,
        event: &serde_json::Value,
        time: i64,
        source: EventSource,
    ) -> Option<(EventChange, Topic, bool, Vec<String>)> {
        if self.incompatible_history(id) {
            return None;
        }
        let mut state = self.state.borrow_mut();
        let quiet = state.settings.quiet;
        let server = &state.find(id)?.config.server;
        let days = state
            .servers
            .iter()
            .find(|profile| &profile.server == server)
            .map_or(0, |profile| profile.history_days);
        let subscription = state.find_mut(id)?;
        let change = apply_event(subscription, event, time, source)?;
        if let EventChange::Received { message, .. } = &change
            && let Some(watch) = &subscription.config.heartbeat
            && watch.schedule.matches(event_tags(event))
        {
            watch.record(
                &mut subscription.history.heartbeat,
                message.retention_time.unwrap_or(time),
            );
        }
        let (_, expired) = prune_expired(subscription, days, time);
        self.dirty.borrow_mut().insert(id.to_owned());
        Some((change, subscription.config.clone(), quiet, expired))
    }

    pub fn expire_history(&self, time: i64) -> Vec<(String, Vec<String>)> {
        let mut state = self.state.borrow_mut();
        let limits: HashMap<_, _> = state
            .servers
            .iter()
            .filter(|profile| profile.history_days > 0)
            .map(|profile| (profile.server.clone(), profile.history_days))
            .collect();
        let mut expired = Vec::new();
        for subscription in &mut state.subscriptions {
            if let Some(&days) = limits.get(&subscription.config.server)
                && !self.incompatible_history(&subscription.config.id)
            {
                let (needs_save, notifications) = prune_expired(subscription, days, time);
                if needs_save {
                    let id = subscription.config.id.clone();
                    self.dirty.borrow_mut().insert(id.clone());
                    expired.push((id, notifications));
                }
            }
        }
        expired
    }

    pub fn mark_heartbeat_alerted(&self, id: &str, watch_id: &str, deadline: i64) -> bool {
        let mut state = self.state.borrow_mut();
        let Some(sub) = state.find_mut(id) else {
            return false;
        };
        let log = &mut sub.history.heartbeat;
        if log.watch_id != watch_id {
            *log = HeartbeatLog {
                watch_id: watch_id.into(),
                ..HeartbeatLog::default()
            };
        }
        if log.alerted_deadline == Some(deadline) {
            return false;
        }
        log.alerted_deadline = Some(deadline);
        self.dirty.borrow_mut().insert(id.into());
        true
    }

    pub fn set_message_read(&self, id: &str, message: &str, read: bool) -> Option<ReadChange> {
        let mut state = self.state.borrow_mut();
        let sub = state.find_mut(id)?;
        let message = sub
            .history
            .messages
            .iter_mut()
            .find(|entry| entry.id == message)?;
        if message.read == read {
            return Some(ReadChange::Unchanged);
        }
        Arc::make_mut(message).read = read;
        self.dirty.borrow_mut().insert(id.to_owned());
        Some(ReadChange::Changed(sub.config.notification_id(message)))
    }

    pub async fn flush_history(&self) -> Result<()> {
        let _guard = self.writer.lock().await;
        if self.dirty.borrow().is_empty() {
            return Ok(());
        }
        self.ensure_writable()?;
        self.migrate().await?;
        let dirty = self.dirty.take();
        let mut errors = Vec::new();
        for id in dirty {
            let history = self.state.borrow().find(&id).map(|sub| sub.history.clone());
            if let Some(history) = history
                && let Err(error) = self.save_history(&id, history).await
            {
                self.dirty.borrow_mut().insert(id);
                errors.push(format!("{error:#}"));
            }
        }
        if !errors.is_empty() {
            bail!("{}", errors.join("\n"));
        }
        Ok(())
    }

    async fn save_history(&self, id: &str, history: History) -> Result<()> {
        if self.incompatible_history(id) {
            bail!("A newer Hntfy is required to write this topic’s history.");
        }
        let blocked = self
            .history_warnings
            .borrow()
            .get(id)
            .is_some_and(|warning| warning.blocked);
        if blocked && !self.preserve_history(id) {
            bail!(
                "{}",
                self.history_warning(id)
                    .expect("blocked history has a warning")
            );
        }
        self.storage.save_history(id, history).await
    }

    pub async fn delete_history(&self, id: &str) -> Result<()> {
        self.ensure_writable()?;
        let _guard = self.writer.lock().await;
        if self.state.borrow().find(id).is_some() {
            bail!("This history still belongs to an active subscription.");
        }
        self.storage.delete_history(id).await
    }
}

struct OpenedProfile {
    lock: File,
    state: State,
    damaged: Vec<(String, anyhow::Error)>,
}

fn open_profile(storage: &Storage) -> Result<OpenedProfile> {
    let lock = storage.lock()?;
    let (state, damaged) = storage.load().context("Could not load Hntfy’s data")?;
    Ok(OpenedProfile {
        lock,
        state,
        damaged,
    })
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match private_file(path) {
        Ok(mut file) => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .with_context(|| format!("Could not read {}", path.display()))?;
            serde_json::from_slice(&bytes)
                .map(Some)
                .with_context(|| format!("Could not parse {}", path.display()))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Could not read {}", path.display())),
    }
}

async fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let payload = serde_json::to_vec(value)?;
    gio::File::for_path(path)
        .replace_contents_future(
            payload,
            None,
            false,
            gio::FileCreateFlags::PRIVATE | gio::FileCreateFlags::REPLACE_DESTINATION,
        )
        .await
        .map_err(|(_, err)| err)
        .with_context(|| format!("Could not write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn write_sample_profile(store: &Storage) {
        fs::write(store.manifest_path(), r#"{"version":2,"subscriptions":[{"id":"good","topic":"good"},{"id":"other","topic":"other"}]}"#)
            .unwrap();
    }

    #[test]
    fn retention_expires_only_the_configured_server_and_keeps_replay_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::new(directory.path().join("profile"));
        let profile = Profile::new(storage.clone());
        profile.open().unwrap();
        let time = 2_000_000;
        let server = "https://private.example".to_owned();
        let context = glib::MainContext::new();
        context.with_thread_default(|| context.block_on(async {
            profile.commit(|manifest| {
                manifest.servers.push(ServerProfile {
                    id: "profile".into(), name: "Private".into(), server: server.clone(),
                    credential_id: None, ca_file: None, alerts: Default::default(), history_days: 1,
                });
                for (id, server) in [("aged", server.as_str()), ("other", "https://other.example")] {
                    manifest.subscriptions.push(Topic { id: id.into(), server: server.into(), topic: "alerts".into(), ..Topic::default() });
                }
                Ok(())
            }).await.unwrap();
            let old = json!({"event":"message","topic":"alerts","id":"expired","time":time-90_000,"message":"Old body"});
            let current = json!({"event":"message","topic":"alerts","id":"current","time":time,"message":"New body"});
            assert_eq!(profile.receive("aged", &old, time, EventSource::Replay(1)).unwrap().3, ["aged:expired"]);
            assert!(profile.receive("other", &old, time, EventSource::Replay(1)).unwrap().3.is_empty());
            profile.receive("aged", &current, time, EventSource::Live).unwrap();
            let future = json!({"event":"message","topic":"alerts","id":"future","time":time+172_800,"message":"Future server clock"});
            assert!(profile.receive("aged", &future, time, EventSource::Live).unwrap().3.is_empty());
            assert!(profile.receive("aged", &old, time, EventSource::Replay(2)).is_none());
            profile.flush_history().await.unwrap();

            let disk = storage.load().unwrap().0;
            let saved = &disk.find("aged").unwrap().history.messages;
            assert!(saved.iter().any(|message| message.id == "current"));
            assert_eq!(saved.iter().find(|message| message.id == "future").unwrap().retention_time, Some(time));
            assert_eq!(disk.find("other").unwrap().history.messages[0].id, "expired");
            let expired = profile.expire_history(time+86_401);
            assert_eq!(expired.len(), 1);
            assert_eq!(expired[0].0, "aged");
            assert_eq!(expired[0].1.len(), 2);
            profile.flush_history().await.unwrap();
            let disk = storage.load().unwrap().0;
            let history = &disk.find("aged").unwrap().history;
            assert!(history.messages.is_empty());
            assert_eq!(history.last_time,time+172_800);
        })).unwrap();
    }

    #[test]
    fn legacy_future_dates_do_not_extend_retention_after_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::new(directory.path().join("profile"));
        storage.ensure_directory().unwrap();
        let time = 2_000_000;
        let mut subscription = Subscription {
            config: Topic {
                id: "legacy".into(),
                ..Topic::default()
            },
            history: History {
                messages: vec![Arc::new(crate::model::Message {
                    id: "future".into(),
                    time: time + 172_800,
                    body: "Existing message body".into(),
                    ..Default::default()
                })],
                ..History::default()
            },
        };
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let path = storage.history_database_path("legacy").unwrap();
                    storage
                        .save_history("legacy", subscription.history.clone())
                        .await
                        .unwrap();
                    subscription.history = history_db::load(&path).unwrap();
                    assert_eq!(prune_expired(&mut subscription, 1, time), (true, vec![]));
                    storage
                        .save_history("legacy", subscription.history.clone())
                        .await
                        .unwrap();
                    subscription.history = history_db::load(&path).unwrap();
                    assert_eq!(
                        prune_expired(&mut subscription, 1, time + 86_401),
                        (true, vec!["legacy:future".into()])
                    );
                })
            })
            .unwrap();
    }

    #[test]
    fn only_one_writer_can_open_the_profile() {
        let directory = tempfile::tempdir().unwrap();
        let first = Profile::new(Storage::new(directory.path().into()));
        let second = Profile::new(Storage::new(directory.path().into()));
        first.open().unwrap();
        assert!(
            second
                .open()
                .unwrap_err()
                .to_string()
                .contains("already open")
        );
        assert!(second.ensure_writable().is_err());
        drop(first);
        second.open().unwrap();
        assert!(second.ensure_writable().is_ok());
        assert!(second.error().is_none());
    }

    #[test]
    fn corrupt_history_is_preserved_and_other_topics_still_load() {
        let directory = tempfile::tempdir().unwrap();
        let store = Storage::new(directory.path().into());
        write_sample_profile(&store);
        let intact = r#"{"messages":[{"id":"retained","body":"Intact history"}],"seen":["retained"],"lastTime":0}"#;
        fs::write(store.history_path("good").unwrap(), intact).unwrap();
        let bad = store.history_path("other").unwrap();
        let original = b"{\"messages\":[";
        fs::write(&bad, original).unwrap();
        let profile = Profile::new(store);
        profile.open().unwrap();
        assert_eq!(
            profile.state().find("good").unwrap().history.messages[0].body,
            "Intact history"
        );
        assert!(
            profile
                .state()
                .find("other")
                .unwrap()
                .history
                .messages
                .is_empty()
        );
        assert!(
            profile
                .history_warning("other")
                .unwrap()
                .contains("preserved")
        );
        assert!(!bad.exists());
        let backups: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("history-other.json.corrupt-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), original);
    }

    #[test]
    fn permissive_profiles_are_tightened_and_future_history_is_preserved_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::new(directory.path().join("profile"));
        fs::create_dir(&storage.directory).unwrap();
        fs::set_permissions(&storage.directory, fs::Permissions::from_mode(0o755)).unwrap();
        write_sample_profile(&storage);
        let manifest = storage.manifest_path();
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o644)).unwrap();
        let path = storage.history_database_path("other").unwrap();
        let database = rusqlite::Connection::open(&path).unwrap();
        database.pragma_update(None, "user_version", 99).unwrap();
        drop(database);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let original = fs::read(&path).unwrap();
        let profile = Profile::new(storage.clone());
        profile.open().unwrap();
        assert_eq!(
            fs::metadata(&storage.directory).unwrap().mode() & 0o777,
            0o700
        );
        for file in [manifest, path.clone()] {
            assert_eq!(fs::metadata(file).unwrap().mode() & 0o777, 0o600);
        }
        assert!(profile.incompatible_history("other"));
        assert!(!profile.incompatible_history("good"));
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn failed_history_flush_keeps_unsaved_events_and_saves_other_topics() {
        let directory = tempfile::tempdir().unwrap();
        let store = Storage::new(directory.path().into());
        write_sample_profile(&store);
        let profile = Profile::new(store.clone());
        profile.open().unwrap();
        let blocked = store.history_database_path("other").unwrap();
        fs::create_dir(&blocked).unwrap();
        for id in ["good", "other"] {
            assert!(profile.receive(id, &json!({"event": "message", "topic": id, "id": "test", "time": 10, "message": "Retain me"}), 10, EventSource::Live).is_some());
        }
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    assert!(profile.flush_history().await.is_err());
                    assert!(store.history_database_path("good").unwrap().is_file());
                    assert_eq!(
                        profile.state().find("other").unwrap().history.messages[0].body,
                        "Retain me"
                    );
                    fs::remove_dir(&blocked).unwrap();
                    profile.flush_history().await.unwrap();
                })
            })
            .unwrap();
        let saved = history_db::load(&blocked).unwrap();
        assert_eq!(saved.messages[0].preview_text(), "Retain me");
    }

    #[test]
    fn deleting_history_also_removes_only_that_topics_recovery_copies() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::new(directory.path().into());
        let primary = storage.history_path("retired").unwrap();
        let uuid = "e69762d3-a731-4492-b50c-b64226667bfe";
        let recovery = primary.with_extension(format!("json.corrupt-{uuid}"));
        let linked_recovery =
            primary.with_extension("json.corrupt-758ce160-fff2-49e3-8800-6a17996f02ab");
        let other = storage
            .history_path("retired-neighbor")
            .unwrap()
            .with_extension(format!("json.corrupt-{uuid}"));
        let database = storage.history_database_path("retired").unwrap();
        let rollback = sidecar_path(&database, "-journal");
        let database_backup = database.with_extension(format!("sqlite3.corrupt-{uuid}"));
        let backup_sidecar = sidecar_path(&database_backup, "-wal");
        let partial = database.with_extension(format!("sqlite3.new-{uuid}"));
        for path in [
            &database,
            &rollback,
            &database_backup,
            &backup_sidecar,
            &partial,
        ] {
            fs::write(path, "retired history").unwrap();
        }
        fs::write(&primary, "active history").unwrap();
        fs::write(&recovery, "damaged private data").unwrap();
        fs::write(&other, "other topic").unwrap();
        std::os::unix::fs::symlink(&other, &linked_recovery).unwrap();
        let profile = Profile::new(storage);
        profile.open().unwrap();
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    profile.delete_history("retired").await.unwrap();
                    profile.delete_history("retired").await.unwrap();
                })
            })
            .unwrap();
        assert!(!primary.exists());
        assert!(!recovery.exists());
        assert!(!linked_recovery.exists());
        for path in [database, rollback, database_backup, backup_sidecar, partial] {
            assert!(!path.exists());
        }
        assert_eq!(fs::read_to_string(other).unwrap(), "other topic");
    }

    #[test]
    fn legacy_manifest_migrates_with_existing_credentials_and_history() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("hntfy");
        let store = Storage::new(dir.clone());
        store.ensure_directory().unwrap();
        fs::write(store.manifest_path(), r#"{"version":1,"settings":{"quiet":true},"subscriptions":[{"id":"topic-a","topic":"alerts","server":"https://example.net","auth":"token","credentialId":"secret-id","seen":["test"],"lastTime":33,"messages":[{"id":"test","body":"Existing message","time":33}]}]}"#).unwrap();
        let state = store.load().unwrap().0;
        assert!(state.version == 1 && state.settings.quiet && state.settings.background);
        assert_eq!(state.settings.default_server, crate::model::DEFAULT_SERVER);
        assert_eq!(
            state.subscriptions[0].config.credential_id.as_deref(),
            Some("secret-id")
        );
        assert_eq!(
            state.subscriptions[0].history.messages[0].body,
            "Existing message"
        );
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    store
                        .save_history("topic-a", state.subscriptions[0].history.clone())
                        .await
                        .unwrap();
                    store.save_manifest(&state.manifest()).await.unwrap();
                })
            })
            .unwrap();
        let state = store.load().unwrap().0;
        assert_eq!(state.version, PROFILE_VERSION);
        assert_eq!(state.subscriptions[0].history.last_time, 33);
        assert_eq!(
            state.subscriptions[0].config.credential_id.as_deref(),
            Some("secret-id")
        );
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(store.manifest_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn v2_reads_existing_cleanup_journal_and_separate_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = Storage::new(dir.path().into());
        fs::write(store.manifest_path(), r#"{"version":2,"settings":{"background":false},"subscriptions":[{"id":"topic-a","topic":"alerts","server":"http://example.net"}],"cleanup":[{"kind":"history","id":"old-topic"},{"kind":"credential","id":"old-secret"}]}"#).unwrap();
        fs::write(store.history_path("topic-a").unwrap(), r#"{"messages":[{"id":"from-v2","body":"History","time":10,"read":false}],"seen":["from-v2"],"lastTime":10}"#).unwrap();
        let state = store.load().unwrap().0;
        assert!(!state.settings.background);
        assert!(!state.subscriptions[0].history.messages[0].read);
        assert_eq!(
            state.cleanup,
            [
                Cleanup::History("old-topic".into()),
                Cleanup::Credential("old-secret".into())
            ]
        );
        let profile = Profile::new(store.clone());
        profile.open().unwrap();
        assert!(
            profile
                .set_message_read("topic-a", "from-v2", true)
                .is_some()
        );
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| context.block_on(profile.flush_history()))
            .unwrap()
            .unwrap();
        let saved = store.load().unwrap().0;
        assert_eq!(saved.version, PROFILE_VERSION);
        assert_eq!(saved.cleanup, state.cleanup);
        assert!(saved.subscriptions[0].history.messages[0].read);
        assert_eq!(saved.subscriptions[0].history.last_time, 10);
        assert!(!store.history_path("topic-a").unwrap().exists());
        let database = store.history_database_path("topic-a").unwrap();
        assert_eq!(
            fs::metadata(database).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
