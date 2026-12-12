use crate::model::{Message, Topic};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Clone, Copy, Default)]
pub struct Filters {
    pub unread: bool,
    pub high: bool,
}

impl Filters {
    pub fn matches(self, message: &Message) -> bool {
        (!self.unread || !message.read) && (!self.high || message.priority >= 4)
    }
}

pub enum TimelineRow<'a> {
    Message(&'a Topic, &'a Message),
    Burst {
        topic: &'a Topic,
        latest: &'a Message,
        oldest_id: String,
        count: usize,
        unread: usize,
        expanded: bool,
    },
}

pub fn timeline_rows<'a>(
    results: &[(&'a Topic, &'a Message)],
    group: bool,
    slots: usize,
    expanded: &HashSet<String>,
) -> (Vec<TimelineRow<'a>>, bool) {
    if !group {
        let rows = results
            .iter()
            .take(slots)
            .map(|&(topic, message)| TimelineRow::Message(topic, message))
            .collect();
        return (rows, results.len() > slots);
    }

    // Keep source runs together even when another topic posts during the burst.
    let mut sources = HashMap::<&str, Vec<usize>>::new();
    for (index, (topic, _)) in results.iter().enumerate() {
        sources.entry(&topic.id).or_default().push(index);
    }
    let mut bursts = HashMap::new();
    let mut folded = HashSet::new();
    for indices in sources.values() {
        for run in indices.chunk_by(|&a, &b| same_burst(results[a], results[b])) {
            if run.len() >= 4 {
                bursts.insert(run[0], run);
                folded.extend(run[1..].iter().copied());
            }
        }
    }

    let mut rows = Vec::new();
    let visible = results
        .iter()
        .enumerate()
        .filter(|(index, _)| !folded.contains(index));
    for (index, &(topic, message)) in visible.take(slots) {
        let Some(run) = bursts.get(&index) else {
            rows.push(TimelineRow::Message(topic, message));
            continue;
        };
        let oldest_id = topic.notification_id(results[run[run.len() - 1]].1);
        let is_expanded = expanded.contains(&oldest_id);
        rows.push(TimelineRow::Burst {
            topic,
            latest: message,
            oldest_id,
            count: run.len(),
            unread: run.iter().filter(|&&id| !results[id].1.read).count(),
            expanded: is_expanded,
        });
        if is_expanded {
            rows.extend(
                run.iter()
                    .map(|&id| TimelineRow::Message(topic, results[id].1)),
            );
        }
    }
    (rows, results.len() - folded.len() > slots)
}

fn same_burst(a: (&Topic, &Message), b: (&Topic, &Message)) -> bool {
    if a.0.id != b.0.id
        || a.1.priority >= 4
        || b.1.priority >= 4
        || a.1.time.saturating_sub(b.1.time) > 300
    {
        return false;
    }
    let Ok(a) = glib::DateTime::from_unix_local(a.1.time) else {
        return false;
    };
    let Ok(b) = glib::DateTime::from_unix_local(b.1.time) else {
        return false;
    };
    a.year() == b.year() && a.day_of_year() == b.day_of_year()
}

#[derive(Default)]
pub struct SearchMatches {
    terms: Vec<String>,
    topics: HashMap<String, TopicMatches>,
}

struct TopicMatches {
    label: String,
    name: String,
    server: String,
    matches: HashMap<String, bool>,
}

impl SearchMatches {
    pub fn refine(&mut self, query: &str, active_topics: impl Iterator<Item = impl AsRef<str>>) {
        let terms: Vec<_> = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        if self.terms != terms {
            self.terms = terms;
            self.topics.clear();
        } else if !self.topics.is_empty() {
            let active: HashSet<_> = active_topics.map(|id| id.as_ref().to_owned()).collect();
            self.topics.retain(|id, _| active.contains(id));
        }
    }

    pub fn active(&self) -> bool {
        !self.terms.is_empty()
    }

    /// Event content is immutable for a message ID. Cache the match, rather than a
    /// second copy of every message body, for as long as the query is unchanged.
    pub fn topic(
        &mut self,
        topic: &Topic,
        messages: &[Arc<Message>],
    ) -> Option<&HashMap<String, bool>> {
        if !self.active() {
            return None;
        }
        let source = self
            .topics
            .entry(topic.id.clone())
            .or_insert_with(|| TopicMatches {
                label: topic.label().into(),
                name: topic.topic.clone(),
                server: topic.server_label().into(),
                matches: HashMap::new(),
            });
        if (
            source.label.as_str(),
            source.name.as_str(),
            source.server.as_str(),
        ) != (topic.label(), topic.topic.as_str(), topic.server_label())
        {
            source.label = topic.label().into();
            source.name = topic.topic.clone();
            source.server = topic.server_label().into();
            source.matches.clear();
        }
        if source.matches.len() > messages.len().saturating_mul(2) + 32 {
            let retained: HashSet<_> = messages.iter().map(|message| message.id.as_str()).collect();
            source
                .matches
                .retain(|id, _| retained.contains(id.as_str()));
        }
        let mut unmatched = None;
        for message in messages {
            if message.body_preview.is_some() || source.matches.contains_key(&message.id) {
                continue;
            }
            let required = unmatched.get_or_insert_with(|| {
                let names =
                    format!("{} {} {}", source.label, source.name, source.server).to_lowercase();
                self.terms
                    .iter()
                    .filter(|term| !names.contains(term.as_str()))
                    .collect::<Vec<_>>()
            });
            let matched = required.is_empty() || {
                let text = format!(
                    "{} {} {}",
                    message.title,
                    message.body,
                    message.tags.join(" ")
                )
                .to_lowercase();
                required.iter().all(|term| text.contains(term.as_str()))
            };
            source.matches.insert(message.id.clone(), matched);
        }
        Some(&source.matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_is_incremental_and_topic_renames_invalidate_matches() {
        let mut topic = Topic {
            id: "topic".into(),
            name: "Operations".into(),
            ..Topic::default()
        };
        let mut search = SearchMatches::default();
        search.refine("OpErAtIoNs warning", [&topic.id].into_iter());
        let mut messages = vec![Arc::new(Message {
            id: "old".into(),
            body: "Warning test".into(),
            ..Message::default()
        })];
        assert!(search.topic(&topic, &messages).unwrap()["old"]);
        Arc::make_mut(&mut messages[0]).read = false;
        messages.push(Arc::new(Message {
            id: "new".into(),
            title: "Routine".into(),
            ..Message::default()
        }));
        let matches = search.topic(&topic, &messages).unwrap();
        assert!(matches["old"] && !matches["new"]);
        topic.name = "Engineering".into();
        assert!(!search.topic(&topic, &messages).unwrap()["old"]);
        search.refine("warning", [&topic.id].into_iter());
        assert!(search.topic(&topic, &messages).unwrap()["old"]);
    }

    #[test]
    fn backup_burst_expands_without_hiding_urgent_alerts_or_consuming_the_page() {
        let backups = Topic {
            id: "backup".into(),
            name: "Backups".into(),
            ..Topic::default()
        };
        let other_backups = Topic {
            id: "other-backup".into(),
            ..backups.clone()
        };
        let now = glib::DateTime::now_local().unwrap();
        let base = glib::DateTime::new(
            &glib::TimeZone::local(),
            now.year(),
            now.month(),
            now.day_of_month(),
            12,
            0,
            0.0,
        )
        .unwrap()
        .to_unix();
        let routine: Vec<_> = (0..40)
            .rev()
            .map(|n| Message {
                id: format!("backup-{n}"),
                time: base + n,
                ..Message::default()
            })
            .collect();
        let urgent = Message {
            id: "urgent".into(),
            time: base + 24,
            priority: 5,
            read: false,
            ..Message::default()
        };
        let mut results: Vec<_> = routine.iter().map(|message| (&backups, message)).collect();
        results.insert(15, (&other_backups, &urgent));
        let oldest = routine.last().unwrap();
        results.push((&other_backups, oldest));
        let (rows, more) = timeline_rows(&results, true, 3, &HashSet::new());
        assert!(!more);
        assert!(matches!(rows.as_slice(), [
            TimelineRow::Burst { count: 40, expanded: false, .. },
            TimelineRow::Message(_, message),
            TimelineRow::Message(topic, _),
        ] if message.id == "urgent" && topic.id == "other-backup"));

        let expanded = HashSet::from([backups.notification_id(oldest)]);
        let (rows, more) = timeline_rows(&results, true, 2, &expanded);
        assert!(more);
        assert_eq!(rows.len(), 42);
        assert!(matches!(
            rows[0],
            TimelineRow::Burst {
                count: 40,
                expanded: true,
                ..
            }
        ));
        assert!(
            matches!(rows[40], TimelineRow::Message(_, message) if message.id == oldest.id)
                && matches!(rows.last(), Some(TimelineRow::Message(_, message)) if message.id == "urgent")
        );

        let filters = Filters {
            unread: true,
            high: true,
        };
        assert!(filters.matches(&urgent));
        assert!(!filters.matches(oldest));
        assert!(!filters.matches(&Message {
            read: true,
            ..urgent
        }));
    }
}
