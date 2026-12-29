//! What a drop of the live connection means for the agents: they hear of it, and the messages
//! written meanwhile are read once the connection is back. The app itself reads only the chat list.

use chrono::{DateTime, TimeDelta, Utc};
use mcp::{AgentPolicy, ConversationKind, LiveConnection};
use store::Store;

use crate::backend::LiveState;

/// A dead connection is noticed only after a while.
const NOTICED_AFTER: TimeDelta = TimeDelta::minutes(5);
const CHANNELS_TO_READ: usize = 20;

#[derive(Default)]
pub struct ConnectionWatch {
    /// The agents were told that it is lost, and not yet that it is back.
    lost: bool,
    up: bool,
    /// Since when messages may be missing.
    missing_since: Option<DateTime<Utc>>,
    /// The chat list came from a read that may have begun before the connection was back, so the
    /// next full one is looked at as well.
    look_again: Option<DateTime<Utc>>,
    restoring: bool,
}

impl ConnectionWatch {
    pub fn live_changed(&mut self, live: LiveState, now: DateTime<Utc>) -> Option<LiveConnection> {
        match live {
            LiveState::Live => {
                self.up = true;
                None
            }
            LiveState::MessageLoss => {
                self.up = true;
                self.missing_since.get_or_insert(now);
                Some(LiveConnection::MessagesMissed)
            }
            LiveState::Reconnecting | LiveState::Failed => {
                self.up = false;
                self.restoring = false;
                self.missing_since.get_or_insert(now);
                (!std::mem::replace(&mut self.lost, true)).then_some(LiveConnection::Lost)
            }
            LiveState::Off | LiveState::Connecting => None,
        }
    }

    /// The chat list was read. Returns since when the messages have to be read.
    pub fn synced(&mut self, full: bool) -> Option<DateTime<Utc>> {
        if !self.up {
            return None;
        }
        if let Some(since) = self.missing_since.take() {
            self.look_again = (!full).then_some(since);
            self.restoring = self.lost;
            return Some(since);
        }
        if full { self.look_again.take() } else { None }
    }

    /// The messages were read. False when the agents need no word, or it is lost again.
    pub fn caught_up(&mut self) -> bool {
        let restored = std::mem::take(&mut self.restoring);
        if restored {
            self.lost = false;
        }
        restored
    }
}

/// The allowed conversations that may have messages the app has not read: chats whose last message
/// in the chat list is newer than the stored ones, and the channels used last, which have no such
/// list.
pub fn conversations_to_read(
    store: &Store,
    policy: &AgentPolicy,
    since: DateTime<Utc>,
) -> Vec<String> {
    let since = since - NOTICED_AFTER;
    let newest = |conversation_id: &str| {
        let messages = store.messages(conversation_id, None, 1).ok()?;
        messages.first().map(|message| message.created_at)
    };
    let chats = store.recent_chats(usize::MAX >> 1).unwrap_or_default();
    let mut wanted: Vec<String> = chats
        .into_iter()
        .filter(|chat| chat.last_message_at.is_some_and(|last| last > since))
        .filter(|chat| {
            let kind = if chat.kind.eq_ignore_ascii_case("meeting") {
                ConversationKind::Meeting
            } else {
                ConversationKind::Chat
            };
            policy.can_read(kind, &chat.id)
        })
        .filter(|chat| chat.last_message_at > newest(&chat.id))
        .map(|chat| chat.id)
        .collect();
    let teams = store.sidebar().map(|sidebar| sidebar.teams);
    let mut channels: Vec<(DateTime<Utc>, String)> = teams
        .unwrap_or_default()
        .into_iter()
        .flat_map(|team| team.channels)
        .filter(|channel| policy.can_read(ConversationKind::Channel, &channel.id))
        .filter_map(|channel| Some((newest(&channel.id)?, channel.id)))
        .collect();
    channels.sort_by(|left, right| right.cmp(left));
    channels.truncate(CHANNELS_TO_READ);
    wanted.extend(channels.into_iter().map(|(_, id)| id));
    wanted
}

#[cfg(test)]
mod tests {
    use mcp::Access;
    use store::{ChatRecord, MessageRecord};

    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minute * 60, 0).unwrap()
    }

    #[test]
    fn a_drop_is_told_once_and_ends_after_the_messages_were_read() {
        let mut watch = ConnectionWatch::default();
        assert_eq!(watch.live_changed(LiveState::Connecting, at(0)), None);
        assert_eq!(watch.live_changed(LiveState::Live, at(0)), None);
        assert_eq!(watch.synced(true), None, "the first connect is no news");

        let lost = watch.live_changed(LiveState::Reconnecting, at(1));
        assert_eq!(lost, Some(LiveConnection::Lost));
        assert_eq!(watch.live_changed(LiveState::Connecting, at(2)), None);
        assert_eq!(watch.live_changed(LiveState::Failed, at(2)), None);
        assert_eq!(watch.synced(true), None, "still down");

        assert_eq!(watch.live_changed(LiveState::Live, at(3)), None);
        assert_eq!(watch.synced(false), Some(at(1)));
        assert!(watch.caught_up());
        assert_eq!(watch.synced(true), Some(at(1)), "looked at once more");
        assert!(!watch.caught_up());
        assert_eq!(watch.synced(true), None);
    }

    #[test]
    fn a_second_drop_while_reading_keeps_it_lost() {
        let mut watch = ConnectionWatch::default();
        watch.live_changed(LiveState::Failed, at(0));
        watch.live_changed(LiveState::Live, at(1));
        assert_eq!(watch.synced(true), Some(at(0)));
        assert_eq!(watch.live_changed(LiveState::Reconnecting, at(2)), None);
        assert!(!watch.caught_up());
        watch.live_changed(LiveState::Live, at(3));
        assert_eq!(watch.synced(true), Some(at(2)));
        assert!(watch.caught_up());
    }

    #[test]
    fn dropped_updates_on_a_working_connection_are_read_too() {
        let mut watch = ConnectionWatch::default();
        watch.live_changed(LiveState::Live, at(0));
        let missed = watch.live_changed(LiveState::MessageLoss, at(1));
        assert_eq!(missed, Some(LiveConnection::MessagesMissed));
        assert_eq!(watch.synced(true), Some(at(1)));
        assert!(!watch.caught_up(), "it was never lost");
    }

    #[test]
    fn only_allowed_chats_with_unread_messages_since_the_drop_are_read() {
        let store = Store::open_in_memory().unwrap();
        let chat = |id: &str, minute: i64| ChatRecord {
            id: id.to_owned(),
            kind: "group".to_owned(),
            last_message_at: Some(at(minute)),
            ..ChatRecord::default()
        };
        store
            .upsert_chats(&[
                chat("missed", 61),
                chat("stored", 61),
                chat("quiet", 10),
                chat("secret", 61),
            ])
            .unwrap();
        let stored = |id: &str, minute: i64| MessageRecord {
            conversation_id: id.to_owned(),
            message_id: format!("{id}-{minute}"),
            created_at: at(minute),
            attachments_json: "[]".to_owned(),
            reactions_json: "[]".to_owned(),
            mentions_json: "[]".to_owned(),
            links_json: "[]".to_owned(),
            ..MessageRecord::default()
        };
        store
            .upsert_messages(&[stored("missed", 50), stored("stored", 61)])
            .unwrap();
        let allowed = ["missed", "stored", "quiet"].map(str::to_owned);
        let policy = AgentPolicy {
            enabled: true,
            chats: Access::Selected(allowed.into()),
            ..AgentPolicy::default()
        };
        assert_eq!(conversations_to_read(&store, &policy, at(60)), ["missed"]);
    }
}
