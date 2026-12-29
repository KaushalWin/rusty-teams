//! What a drop of the live connection means for the agents: they hear of it, and the messages
//! written meanwhile are read once the connection is back. The app itself reads only the chat list.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use mcp::{AgentHub, AgentPolicy, ConversationKind, LiveConnection, TeamsSource};
use store::Store;

use crate::backend::LiveState;

/// A dead connection is noticed only after a while.
const NOTICED_AFTER: TimeDelta = TimeDelta::minutes(5);
const CHANNELS_TO_READ: usize = 20;
/// The network often fails right after it came back.
const RETRIES: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(30)];

#[derive(Default)]
pub struct ConnectionWatch {
    /// The agents were told that it is lost, and not yet that it is back.
    lost: bool,
    /// Counts the reads of missed messages. A new read or a drop makes the ones before it outdated.
    read: u64,
}

impl ConnectionWatch {
    /// Whether the agents have to hear that the connection is lost.
    pub fn live_changed(&mut self, live: LiveState) -> bool {
        if !matches!(live, LiveState::Reconnecting | LiveState::Failed) {
            return false;
        }
        self.read += 1;
        !std::mem::replace(&mut self.lost, true)
    }

    pub fn read_started(&mut self) -> u64 {
        self.read += 1;
        self.read
    }

    /// What the agents have to hear once this read is over.
    pub fn read_ended(&mut self, read: u64) -> Option<LiveConnection> {
        if read != self.read {
            return None;
        }
        Some(if std::mem::take(&mut self.lost) {
            LiveConnection::Restored
        } else {
            LiveConnection::MessagesMissed
        })
    }
}

/// A conversation that still fails after the retries does not hold back the others or the event.
pub async fn read_missed(
    source: Arc<impl TeamsSource + 'static>,
    hub: Arc<AgentHub>,
    store: Arc<Store>,
    since: DateTime<Utc>,
) {
    let mut retries = RETRIES.into_iter();
    loop {
        // Again on a retry: what was read is left out, and the user can have changed the access.
        let (hub, store) = (hub.clone(), store.clone());
        let wanted = tokio::task::spawn_blocking(move || {
            conversations_to_read(&store, &hub.policy(), since)
        });
        let read = source.refresh_recent(wanted.await.unwrap_or_default());
        if read.await.is_ok() {
            return;
        }
        let Some(wait) = retries.next() else {
            return;
        };
        tokio::time::sleep(wait).await;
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
        assert!(!watch.live_changed(LiveState::Connecting));
        assert!(!watch.live_changed(LiveState::Live));
        assert!(watch.live_changed(LiveState::Reconnecting));
        assert!(!watch.live_changed(LiveState::Connecting));
        assert!(!watch.live_changed(LiveState::Failed));
        assert!(!watch.live_changed(LiveState::Live));
        let read = watch.read_started();
        assert_eq!(watch.read_ended(read), Some(LiveConnection::Restored));
        assert!(watch.live_changed(LiveState::Reconnecting), "a new drop");
    }

    #[test]
    fn only_the_read_after_the_last_drop_ends_it() {
        let mut watch = ConnectionWatch::default();
        watch.live_changed(LiveState::Failed);
        let first = watch.read_started();
        assert!(!watch.live_changed(LiveState::Reconnecting));
        let second = watch.read_started();
        assert_eq!(watch.read_ended(first), None);
        assert_eq!(watch.read_ended(second), Some(LiveConnection::Restored));
    }

    #[test]
    fn every_loss_on_a_working_connection_is_told() {
        let mut watch = ConnectionWatch::default();
        for _ in 0..2 {
            assert!(!watch.live_changed(LiveState::MessageLoss));
            let read = watch.read_started();
            assert_eq!(watch.read_ended(read), Some(LiveConnection::MessagesMissed));
        }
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
