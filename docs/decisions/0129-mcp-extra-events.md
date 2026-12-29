---
status: proposed
date: 2026-12-29
superseded-by:
---

# ADR 0129: Edits, deletions, own and late messages reach only agents that ask

## Context

`wait_for_event` tells an agent about new messages of others and about reactions. It says nothing when a message is edited or deleted, when the user writes from another client, or when a message is stored after a newer one, for example after a lost connection. An agent that needs this has to read the conversations again and again.

Sending these events to every agent would wake agents that do not expect them, and an agent could answer its own message.

## Decision

- Four new events: `message_edited`, `message_deleted`, `own_message`, `late_message`. `wait_for_event` returns them only when `include` names them, `teams event watch` when `--type` does. In MCP Events each is a type of its own.
- An extra event that was not asked for neither wakes the call nor counts for `quiet_seconds`. Of those asked for, a deletion returns at once; the others wait for `quiet_seconds` like new messages, because they are part of the same talk.
- The bridge finds them like changed reactions: it keeps the last known state of the newest 100 messages of each allowed conversation and compares when the engine says a conversation changed. There is no timer.
- An edit or deletion counts when the message was known without it. An edit from before the start of the app is left out by its time. A deletion has no time, so one made while the app was closed can be reported after the start.
- `message_deleted` carries ids and the sender, never the text.
- Access is checked when the event is delivered, as for `new_message`. The state of a conversation is dropped when the user takes the access away.

## Consequences

- An edit or deletion of an older message is not reported.
- The extra events share the ring buffer of 1000 events with the others, so a client that waits long between calls loses old events sooner.
- A personal account has no state from the start, so an edit or deletion is reported only in a chat that changed before.
- Teams sometimes lists messages for a while without their edit and deletion marks. A message listed with nothing left in it counts as deleted, everywhere in the app; a post that keeps its subject does not, so its deletion can be reported again when the mark is back. A reported edit is not reported again when the marks are back, except when the app restarted within 2 minutes of the edit, or the user took the access away and gave it back, while the marks were missing. An edit in that time is reported when the conversation is read again with the marks.
- After a restart of the app `new_message` can come again for the last 2 minutes, as before this change. The `message_id` tells it.
