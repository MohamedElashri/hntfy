use crate::model::{History, Message, SequenceAction};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

const SCHEMA_VERSION: u32 = 2;
const ACTIONS_TABLE: &str =
    "CREATE TABLE sequence_actions (id TEXT PRIMARY KEY, payload BLOB NOT NULL) WITHOUT ROWID;";
const SUMMARIES_TABLE: &str =
    "CREATE TABLE message_summaries (id TEXT PRIMARY KEY, payload BLOB NOT NULL) WITHOUT ROWID;";
const SCHEMA: &str = "
CREATE TABLE metadata (id INTEGER PRIMARY KEY CHECK(id = 1), payload BLOB NOT NULL);
CREATE TABLE messages (id TEXT PRIMARY KEY, time INTEGER NOT NULL, read INTEGER NOT NULL, payload BLOB NOT NULL);
CREATE TABLE replay_ids (time INTEGER NOT NULL, id TEXT NOT NULL, PRIMARY KEY (time, id)) WITHOUT ROWID;";

#[derive(Debug, thiserror::Error)]
#[error("History database version {0} requires a newer Hntfy.")]
pub struct UnsupportedSchema(pub u32);

#[derive(Clone, Default)]
pub struct Ledger {
    ids: Arc<BTreeMap<i64, HashSet<String>>>,
    actions: Arc<HashMap<String, SequenceAction>>,
}

impl Ledger {
    pub fn from_history(history: &History) -> Self {
        Self {
            ids: Arc::clone(&history.replay_ids),
            actions: Arc::clone(&history.sequence_actions),
        }
    }

    fn read(
        connection: &Connection,
        legacy_actions: Option<Arc<HashMap<String, SequenceAction>>>,
    ) -> Result<Self> {
        let mut ids = BTreeMap::<i64, HashSet<String>>::new();
        let mut ids_query = connection.prepare("SELECT time, id FROM replay_ids")?;
        let mut rows = ids_query.query([])?;
        while let Some(row) = rows.next()? {
            ids.entry(row.get(0)?).or_default().insert(row.get(1)?);
        }
        if let Some(actions) = legacy_actions {
            return Ok(Self {
                ids: Arc::new(ids),
                actions,
            });
        }
        let mut actions = HashMap::new();
        let mut actions_query = connection.prepare("SELECT id, payload FROM sequence_actions")?;
        let mut rows = actions_query.query([])?;
        while let Some(row) = rows.next()? {
            actions.insert(
                row.get(0)?,
                serde_json::from_slice(&row.get::<_, Vec<u8>>(1)?)?,
            );
        }
        Ok(Self {
            ids: Arc::new(ids),
            actions: Arc::new(actions),
        })
    }
}

fn open(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.pragma_update(None, "trusted_schema", false)?;
    Ok(connection)
}

fn schema_version(connection: &Connection) -> Result<u32> {
    let version =
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?;
    match version {
        1 | SCHEMA_VERSION => Ok(version),
        version if version > SCHEMA_VERSION => Err(UnsupportedSchema(version).into()),
        _ => bail!("Invalid history database version {version}."),
    }
}

fn read_metadata(connection: &Connection) -> Result<History> {
    let value: Vec<u8> =
        connection.query_row("SELECT payload FROM metadata WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    Ok(serde_json::from_slice(&value)?)
}

fn upgrade(connection: &mut Connection) -> Result<()> {
    connection.pragma_update(None, "secure_delete", true)?;
    let transaction = connection.transaction()?;
    transaction.execute_batch(SUMMARIES_TABLE)?;
    transaction.execute_batch(ACTIONS_TABLE)?;
    {
        let mut messages = transaction.prepare("SELECT id, payload FROM messages")?;
        let mut update = transaction.prepare("INSERT INTO message_summaries VALUES (?1, ?2)")?;
        let mut rows = messages.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let payload: Vec<u8> = row.get(1)?;
            let message: Message = serde_json::from_slice(&payload)?;
            update.execute(params![id, serde_json::to_vec(&message.summary())?])?;
        }
    }
    let mut metadata = read_metadata(&transaction)?;
    let actions = std::mem::take(&mut metadata.sequence_actions);
    write_actions(&transaction, &HashMap::new(), &actions)?;
    write_metadata(&transaction, &metadata)?;
    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    transaction.commit()?;
    Ok(())
}

pub fn load(path: &Path) -> Result<History> {
    let connection = open(path)?;
    let legacy = schema_version(&connection)? == 1;
    let mut history = read_metadata(&connection)?;
    let query = if legacy {
        "SELECT payload, read FROM messages ORDER BY time DESC, rowid DESC"
    } else {
        "SELECT summaries.payload, messages.read FROM messages
         LEFT JOIN message_summaries AS summaries USING (id)
         ORDER BY messages.time DESC, messages.rowid DESC"
    };
    let mut statement = connection.prepare(query)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let summary: Vec<u8> = row.get(0)?;
        let mut message: Message = serde_json::from_slice(&summary)?;
        if legacy {
            message = message.summary();
        }
        message.read = row.get(1)?;
        history.messages.push(Arc::new(message));
    }
    let ledger = Ledger::read(
        &connection,
        legacy.then(|| Arc::clone(&history.sequence_actions)),
    )?;
    history.replay_ids = ledger.ids;
    history.sequence_actions = ledger.actions;
    Ok(history)
}

pub fn bodies(path: &Path, ids: &[String]) -> Result<Vec<(String, String)>> {
    let connection = open(path)?;
    schema_version(&connection)?;
    let mut lookup = connection.prepare("SELECT payload FROM messages WHERE id = ?1")?;
    let mut loaded = Vec::new();
    for id in ids {
        let payload = lookup
            .query_row([id], |row| row.get::<_, Vec<u8>>(0))
            .optional()?;
        if let Some(payload) = payload {
            let message: Message = serde_json::from_slice(&payload)?;
            loaded.push((id.clone(), message.body));
        }
    }
    Ok(loaded)
}

pub fn save(path: &Path, snapshot: History, previous: Option<&Ledger>) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(existing) if existing.is_file() => {
            let mut connection = open(path)?;
            if schema_version(&connection)? == 1 {
                upgrade(&mut connection)?;
            }
            let disk;
            let previous = if let Some(previous) = previous {
                previous
            } else {
                disk = Ledger::read(&connection, None)?;
                &disk
            };
            write(&mut connection, snapshot, previous, false)
        }
        Ok(_) => bail!("{} is not a regular history database", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let staging = TemporaryDatabase::new(path)?;
            {
                let mut connection = open(&staging.0)?;
                write(&mut connection, snapshot, &Ledger::default(), true)?;
            }
            fs::rename(&staging.0, path)?;
            File::open(path.parent().context("History database has no parent")?)?.sync_all()?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn write(
    connection: &mut Connection,
    mut snapshot: History,
    previous: &Ledger,
    create: bool,
) -> Result<()> {
    connection.pragma_update(None, "secure_delete", true)?;
    let transaction = connection.transaction()?;
    if create {
        transaction.execute_batch(SCHEMA)?;
        transaction.execute_batch(SUMMARIES_TABLE)?;
        transaction.execute_batch(ACTIONS_TABLE)?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    let messages = std::mem::take(&mut snapshot.messages);
    let ids = std::mem::take(&mut snapshot.replay_ids);
    let actions = std::mem::take(&mut snapshot.sequence_actions);
    write_messages(&transaction, &messages)?;
    if !Arc::ptr_eq(&previous.ids, &ids) {
        write_replay_ids(&transaction, &previous.ids, &ids)?;
    }
    if !Arc::ptr_eq(&previous.actions, &actions) {
        write_actions(&transaction, &previous.actions, &actions)?;
    }
    write_metadata(&transaction, &snapshot)?;
    transaction.commit()?;
    Ok(())
}

fn write_metadata(connection: &Connection, snapshot: &History) -> Result<()> {
    connection.execute(
        "INSERT INTO metadata VALUES (1, ?1)
         ON CONFLICT(id) DO UPDATE SET payload = excluded.payload WHERE payload != excluded.payload",
        [serde_json::to_vec(snapshot)?],
    )?;
    Ok(())
}

fn write_messages(connection: &Connection, messages: &[Arc<Message>]) -> Result<()> {
    let mut lookup = connection.prepare("SELECT id, read FROM messages")?;
    let previous: HashMap<String, bool> = lookup
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let retained: HashSet<_> = messages.iter().map(|message| message.id.as_str()).collect();
    let mut remove = connection.prepare("DELETE FROM messages WHERE id = ?1")?;
    let mut remove_summary = connection.prepare("DELETE FROM message_summaries WHERE id = ?1")?;
    for id in previous.keys().filter(|id| !retained.contains(id.as_str())) {
        remove.execute([id])?;
        remove_summary.execute([id])?;
    }
    let mut insert = connection.prepare("INSERT INTO messages VALUES (?1, ?2, ?3, ?4)")?;
    let mut insert_summary = connection.prepare("INSERT INTO message_summaries VALUES (?1, ?2)")?;
    let mut mark_read = connection.prepare("UPDATE messages SET read = ?1 WHERE id = ?2")?;
    // At equal timestamps, a later arrival has a larger rowid and is shown first.
    for message in messages.iter().rev() {
        match previous.get(&message.id) {
            None => {
                if message.body_preview.is_some() {
                    bail!(
                        "Stored message {} is missing its original body.",
                        message.id
                    );
                }
                insert.execute(params![
                    message.id,
                    message.time,
                    message.read,
                    serde_json::to_vec(message)?
                ])?;
                insert_summary
                    .execute(params![message.id, serde_json::to_vec(&message.summary())?])?;
            }
            Some(read) if *read != message.read => {
                mark_read.execute(params![message.read, message.id])?;
            }
            _ => (),
        }
    }
    Ok(())
}

fn write_replay_ids(
    connection: &Connection,
    previous: &BTreeMap<i64, HashSet<String>>,
    current: &BTreeMap<i64, HashSet<String>>,
) -> Result<()> {
    let mut remove_second = connection.prepare("DELETE FROM replay_ids WHERE time = ?1")?;
    let mut remove_id = connection.prepare("DELETE FROM replay_ids WHERE time = ?1 AND id = ?2")?;
    let mut insert = connection.prepare("INSERT INTO replay_ids VALUES (?1, ?2)")?;
    let empty = HashSet::new();
    for (time, ids) in previous {
        if let Some(retained) = current.get(time) {
            for id in ids.difference(retained) {
                remove_id.execute(params![time, id])?;
            }
        } else {
            remove_second.execute([time])?;
        }
    }
    for (time, ids) in current {
        for id in ids.difference(previous.get(time).unwrap_or(&empty)) {
            insert.execute(params![time, id])?;
        }
    }
    Ok(())
}

fn write_actions(
    connection: &Connection,
    previous: &HashMap<String, SequenceAction>,
    current: &HashMap<String, SequenceAction>,
) -> Result<()> {
    let mut remove = connection.prepare("DELETE FROM sequence_actions WHERE id = ?1")?;
    let mut update = connection.prepare("INSERT INTO sequence_actions VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET payload = excluded.payload")?;
    for id in previous.keys().filter(|id| !current.contains_key(*id)) {
        remove.execute([id])?;
    }
    for (id, action) in current
        .iter()
        .filter(|(id, action)| previous.get(*id) != Some(*action))
    {
        update.execute(params![id, serde_json::to_vec(action)?])?;
    }
    Ok(())
}

struct TemporaryDatabase(PathBuf);

impl TemporaryDatabase {
    fn new(path: &Path) -> Result<Self> {
        let path = path.with_extension(format!("sqlite3.new-{}", glib::uuid_string_random()));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TemporaryDatabase {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventSource, Subscription, Topic, apply_event};
    use serde_json::json;

    #[test]
    fn read_receipt_leaves_replay_tables_untouched_and_bodies_load_on_demand() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let body = "α".repeat(4_000);
        let mut subscription = Subscription {
            config: Topic {
                topic: "qa".into(),
                ..Topic::default()
            },
            history: History::default(),
        };
        apply_event(
            &mut subscription,
            &json!({"event": "message_delete", "topic": "qa", "id": "delete", "sequence_id": "job", "time": 9}),
            10,
            EventSource::Live,
        );
        apply_event(
            &mut subscription,
            &json!({"event": "message", "topic": "qa", "id": "message", "time": 10, "message": body}),
            10,
            EventSource::Live,
        );
        save(&path, subscription.history, None)?;
        let mut history = load(&path)?;
        assert!(history.messages[0].body.is_empty());
        assert_eq!(history.messages[0].preview_text(), &body[..1024]);
        assert_eq!(
            bodies(&path, &["message".into()])?,
            [("message".into(), body)]
        );
        assert_eq!(history.sequence_actions.len(), 1);
        assert!(history.replay_ids.contains_key(&9));
        let previous = Ledger::from_history(&history);
        open(&path)?.execute_batch(
            "
            CREATE TRIGGER protect_metadata BEFORE UPDATE ON metadata
            BEGIN SELECT RAISE(ABORT, 'metadata changed'); END;
            CREATE TRIGGER protect_ids BEFORE DELETE ON replay_ids
            BEGIN SELECT RAISE(ABORT, 'replay changed'); END;
            CREATE TRIGGER protect_actions BEFORE UPDATE ON sequence_actions
            BEGIN SELECT RAISE(ABORT, 'actions changed'); END;
            CREATE TRIGGER protect_body BEFORE UPDATE OF payload ON messages
            BEGIN SELECT RAISE(ABORT, 'message body changed'); END;
        ",
        )?;
        Arc::make_mut(&mut history.messages[0]).read = true;
        save(&path, history, Some(&previous))?;
        let mut history = load(&path)?;
        assert!(history.messages[0].read);

        open(&path)?.execute_batch("DROP TRIGGER protect_metadata; DROP TRIGGER protect_ids;")?;
        let previous = Ledger::from_history(&history);
        history.last_time = 11;
        let ids = Arc::make_mut(&mut history.replay_ids);
        ids.remove(&9);
        ids.insert(11, HashSet::from(["recent".into()]));
        save(&path, history, Some(&previous))?;
        let updated = load(&path)?;
        assert!(!updated.replay_ids.contains_key(&9));
        assert!(updated.replay_ids[&11].contains("recent"));
        Ok(())
    }

    #[test]
    fn pending_replay_keeps_its_original_cursor_after_restart() -> Result<()> {
        use crate::model::ReplayCursor;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let history = History {
            pending_replay: Some(ReplayCursor::Timestamp(10)),
            last_time: 100,
            resume_id: Some("latest000001".into()),
            ..History::default()
        };
        save(&path, history, None)?;
        assert_eq!(
            load(&path)?.since(&Topic::default(), 100),
            ReplayCursor::Timestamp(10)
        );
        Ok(())
    }

    #[test]
    fn legacy_sqlite_stays_readable_until_its_first_write() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(r#"
            PRAGMA user_version=1;
            CREATE TABLE metadata (id INTEGER PRIMARY KEY, payload BLOB NOT NULL);
            CREATE TABLE messages (id TEXT PRIMARY KEY, time INTEGER NOT NULL, read INTEGER NOT NULL, payload BLOB NOT NULL);
            CREATE TABLE replay_ids (time INTEGER NOT NULL, id TEXT NOT NULL, PRIMARY KEY (time, id)) WITHOUT ROWID;
            INSERT INTO metadata VALUES (1, CAST('{"sequenceActions":{"job":{"time":9,"deleted":true}}}' AS BLOB));
            INSERT INTO messages VALUES ('msg', 10, 0, CAST('{"id":"msg","time":10,"body":"legacy body"}' AS BLOB));
            INSERT INTO replay_ids VALUES (9, 'deleted');
        "#)?;
        let history = load(&path)?;
        assert_eq!(history.messages[0].preview_text(), "legacy body");
        assert!(history.messages[0].body.is_empty());
        assert_eq!(schema_version(&connection)?, 1);
        assert_eq!(history.sequence_actions.len(), 1);
        let previous = Ledger::from_history(&history);
        save(&path, history, Some(&previous))?;
        assert_eq!(schema_version(&connection)?, SCHEMA_VERSION);
        assert_eq!(load(&path)?.sequence_actions.len(), 1);
        assert_eq!(
            bodies(&path, &["msg".into()])?,
            [("msg".into(), "legacy body".into())]
        );
        Ok(())
    }
}
