use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertRules {
    pub inbox_tags: Vec<String>,
    pub quiet_hours: Option<QuietHours>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    start: u16,
    end: u16,
}

impl AlertRules {
    pub fn is_empty(&self) -> bool {
        self.inbox_tags.is_empty() && self.quiet_hours.is_none()
    }

    pub fn parse(tags: &str, start: &str, end: &str) -> Result<Self> {
        let inbox_tags: Vec<_> = tags
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        if inbox_tags.len() > 10
            || inbox_tags
                .iter()
                .any(|tag| tag.chars().count() > 48 || tag.chars().any(char::is_control))
        {
            bail!("Enter up to 10 comma-separated tags of at most 48 characters each.");
        }
        let quiet_hours = match (start.trim(), end.trim()) {
            ("", "") => None,
            (start, end) => {
                let (start, end) = (parse_clock(start)?, parse_clock(end)?);
                if start == end {
                    bail!("Choose different start and end times for quiet hours.");
                }
                Some(QuietHours { start, end })
            }
        };
        Ok(Self {
            inbox_tags,
            quiet_hours,
        })
    }

    pub fn suppresses<'a>(
        &self,
        tags: impl IntoIterator<Item = &'a str>,
        minute: Option<u16>,
    ) -> bool {
        self.quiet_hours
            .as_ref()
            .is_some_and(|hours| minute.is_some_and(|minute| hours.contains(minute)))
            || tags.into_iter().any(|tag| {
                self.inbox_tags
                    .iter()
                    .any(|blocked| tag.eq_ignore_ascii_case(blocked))
            })
    }
}

impl QuietHours {
    fn contains(&self, minute: u16) -> bool {
        if self.start < self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }

    pub fn labels(&self) -> (String, String) {
        (clock_label(self.start), clock_label(self.end))
    }
}

fn parse_clock(text: &str) -> Result<u16> {
    let value = text.trim().as_bytes();
    if let [
        a @ b'0'..=b'9',
        b @ b'0'..=b'9',
        b':',
        c @ b'0'..=b'9',
        d @ b'0'..=b'9',
    ] = value
    {
        let hour = u16::from((a - b'0') * 10 + b - b'0');
        let minute = u16::from((c - b'0') * 10 + d - b'0');
        if hour < 24 && minute < 60 {
            return Ok(hour * 60 + minute);
        }
    }
    bail!("Enter a local time in 24-hour HH:MM format.");
}

fn clock_label(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

pub fn local_minute(time: i64) -> Option<u16> {
    let local = glib::DateTime::from_unix_local(time).ok()?;
    Some((local.hour() * 60 + local.minute()) as u16)
}

pub const DELIVERY_TEST_TAG: &str = "hntfy-delivery-test";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchSchedule {
    pub due: u16,
    pub grace: u16,
    pub tag: String,
}

impl WatchSchedule {
    pub fn parse(due: &str, grace: u16, tag: &str) -> Result<Option<Self>> {
        if due.trim().is_empty() {
            return Ok(None);
        }
        if grace > 720 {
            bail!("The heartbeat grace period must be at most 720 minutes.");
        }
        let tag = tag.trim();
        if tag.chars().count() > 48 || tag.chars().any(char::is_control) || tag.contains(',') {
            bail!("Enter one heartbeat tag of at most 48 characters.");
        }
        Ok(Some(Self {
            due: parse_clock(due)?,
            grace,
            tag: tag.to_ascii_lowercase(),
        }))
    }

    pub fn time_label(&self) -> String {
        clock_label(self.due)
    }

    fn deadline(&self, day: &glib::DateTime) -> Option<i64> {
        let time = glib::DateTime::new(
            &day.timezone(),
            day.year(),
            day.month(),
            day.day_of_month(),
            i32::from(self.due / 60),
            i32::from(self.due % 60),
            0.0,
        )
        .ok()?;
        Some(time.to_unix().saturating_add(i64::from(self.grace) * 60))
    }

    pub fn period(&self, now: i64) -> Option<(i64, i64)> {
        let mut day = glib::DateTime::from_unix_local(now).ok()?;
        let mut deadline = self.deadline(&day)?;
        while deadline > now {
            day = day.add_days(-1).ok()?;
            deadline = self.deadline(&day)?;
        }
        Some((self.deadline(&day.add_days(-1).ok()?)?, deadline))
    }

    fn window_end(&self, time: i64) -> Option<i64> {
        let local = glib::DateTime::from_unix_local(time).ok()?;
        let (_, most_recent) = self.period(time)?;
        if most_recent == time {
            return Some(time);
        }
        // A grace period crossing midnight can put yesterday's deadline later today.
        let mut day = local.add_days(-1).ok()?;
        loop {
            let deadline = self.deadline(&day)?;
            if deadline > time {
                return Some(deadline);
            }
            day = day.add_days(1).ok()?;
        }
    }

    pub fn matches<'a>(&self, tags: impl IntoIterator<Item = &'a str>) -> bool {
        let mut matched = self.tag.is_empty();
        for tag in tags {
            if tag.eq_ignore_ascii_case(DELIVERY_TEST_TAG) {
                return false;
            }
            matched |= tag.eq_ignore_ascii_case(&self.tag);
        }
        matched
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatWatch {
    pub id: String,
    pub started: i64,
    pub schedule: WatchSchedule,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeartbeatLog {
    pub watch_id: String,
    pub last_seen: Option<i64>,
    pub met_deadlines: std::collections::BTreeSet<i64>,
    pub alerted_deadline: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WatchStatus {
    Unknown,
    Waiting,
    Received,
    Overdue(i64),
}

impl WatchStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Heartbeat unknown because part of the window was unobserved",
            Self::Waiting => "Waiting for the first heartbeat deadline",
            Self::Received => "Heartbeat received",
            Self::Overdue(_) => "Heartbeat overdue",
        }
    }
}

impl HeartbeatWatch {
    pub fn record(&self, log: &mut HeartbeatLog, time: i64) {
        if time < self.started {
            return;
        }
        if log.watch_id != self.id {
            *log = HeartbeatLog {
                watch_id: self.id.clone(),
                ..HeartbeatLog::default()
            };
        }
        log.last_seen = log.last_seen.max(Some(time));
        if let Some(deadline) = self.schedule.window_end(time) {
            log.met_deadlines.insert(deadline);
            while log.met_deadlines.len() > 3 {
                log.met_deadlines.pop_first();
            }
        }
    }

    pub fn status(&self, log: &HeartbeatLog, time: i64, live_since: Option<i64>) -> WatchStatus {
        let Some(live_since) = live_since else {
            return WatchStatus::Unknown;
        };
        let Some((previous, deadline)) = self.schedule.period(time) else {
            return WatchStatus::Unknown;
        };
        if deadline < self.started {
            return WatchStatus::Waiting;
        }
        if log.watch_id == self.id
            && (log.met_deadlines.contains(&deadline)
                || log.last_seen.is_some_and(|seen| {
                    seen > previous && seen >= self.started && seen <= deadline
                }))
        {
            return WatchStatus::Received;
        }
        if live_since > self.started.max(previous.saturating_add(1)) {
            WatchStatus::Unknown
        } else {
            WatchStatus::Overdue(deadline)
        }
    }
}

pub fn retention_cutoff(days: u16, time: i64) -> Option<i64> {
    (days > 0).then(|| time.saturating_sub(i64::from(days) * 86_400))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quiet_hours_cross_midnight_and_tags_match_exactly() {
        let rules = AlertRules::parse(" OK, backup-success ", "22:30", "07:00").unwrap();
        assert!(rules.suppresses([], Some(23 * 60)));
        assert!(rules.suppresses([], Some(6 * 60)));
        assert!(!rules.suppresses([], Some(7 * 60)));
        assert!(rules.suppresses(["OK"], Some(12 * 60)));
        assert!(!rules.suppresses(["broken"], Some(12 * 60)));
        assert!(AlertRules::parse("", "25:00", "").is_err());
    }
    #[test]
    fn a_late_deadline_keeps_its_grace_after_midnight() {
        let watch = WatchSchedule::parse("23:55", 15, "").unwrap().unwrap();
        let early = glib::DateTime::from_local(2026, 9, 15, 0, 5, 0.0)
            .unwrap()
            .to_unix();
        let late = early + 10 * 60;
        let (_, previous) = watch.period(early).unwrap();
        let (_, next) = watch.period(late).unwrap();
        assert!(previous < early && next > early && next < late);
    }

    #[test]
    fn a_late_check_in_cannot_change_the_previous_deadline() {
        let schedule = WatchSchedule::parse("07:00", 15, "success")
            .unwrap()
            .unwrap();
        let now = glib::DateTime::from_local(2026, 9, 15, 8, 0, 0.0)
            .unwrap()
            .to_unix();
        let (previous, deadline) = schedule.period(now).unwrap();
        let watch = HeartbeatWatch {
            id: "watch".into(),
            started: previous,
            schedule,
        };
        let mut log = HeartbeatLog::default();
        watch.record(&mut log, deadline + 1);
        assert!(watch.status(&log, deadline + 2, Some(previous)) == WatchStatus::Overdue(deadline));
        let next = watch.schedule.window_end(deadline + 1).unwrap();
        assert!(watch.status(&log, next, Some(previous)) == WatchStatus::Received);
        watch.record(&mut log, deadline);
        assert!(watch.status(&log, deadline + 2, Some(previous)) == WatchStatus::Received);
    }

    #[test]
    fn policy_matching_uses_tags_beyond_the_display_limit() {
        let rules = AlertRules::parse("success", "", "").unwrap();
        let watch = WatchSchedule::parse("07:00", 0, "success")
            .unwrap()
            .unwrap();
        let mut event =
            serde_json::json!({"tags": ["a","b","c","d","e","f","g","h","i","j","SUCCESS"]});
        let tags = crate::model::event_tags(&event);
        assert!(rules.suppresses(tags.clone(), None));
        assert!(watch.matches(tags));
        event["tags"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(DELIVERY_TEST_TAG));
        assert!(!watch.matches(crate::model::event_tags(&event)));
    }

    #[test]
    fn watch_flags_missed_intervals_only_with_a_reliable_connection() {
        let schedule = WatchSchedule::parse("07:00", 15, "success")
            .unwrap()
            .unwrap();
        let now = glib::DateTime::from_local(2026, 9, 15, 8, 0, 0.0)
            .unwrap()
            .to_unix();
        let (previous, deadline) = schedule.period(now).unwrap();
        let watch = HeartbeatWatch {
            id: "watch".into(),
            started: previous,
            schedule,
        };
        let mut log = HeartbeatLog::default();
        assert!(watch.status(&log, now, None) == WatchStatus::Unknown);
        assert!(watch.status(&log, now, Some(previous)) == WatchStatus::Overdue(deadline));
        assert!(watch.status(&log, now, Some(deadline - 60)) == WatchStatus::Unknown);
        log.watch_id = watch.id.clone();
        log.last_seen = Some(deadline - 60);
        assert!(watch.status(&log, now, Some(previous)) == WatchStatus::Received);
        assert!(!watch.schedule.matches([DELIVERY_TEST_TAG, "success"]));
    }
}
