use crate::model::{Message, Topic};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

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
}
