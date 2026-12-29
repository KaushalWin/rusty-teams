---
status: proposed
date: 2026-12-29
superseded-by:
---

# ADR 0130: Agents hear of a lost connection and get the messages they missed

## Context

While the live connection to Teams is down, `wait_for_event` returns nothing, just as in a quiet chat. After the connect the app reads the chat list again, but not the messages: a message written during the drop gives no event until something else happens in that chat.

## Decision

- After a drop, and after Teams says that it dropped updates, the next read of the chat list is followed by a read of the allowed chats whose last message is newer than the stored ones, and of the 20 allowed channels used last. Their messages come as normal `new_message` events. There is no timer: the app reads the chat list after a reconnect anyway. Only a read that began after the connect counts.
- `connection_changed` tells `lost`, `restored` and `messages_missed`, only when `include` (or `--type`) names it, like the events of ADR 0129. `restored` and `messages_missed` come after the messages were read, or after two retries failed. The first connect after the start is no event; a first connect that fails is `lost`.
- It follows the live state of the home org that the app shows in its banner. It names no conversation, so `event watch --conversation` lets it through.

## Consequences

- An agent does not need to read its conversations on a timer to be sure.
- An agent that starts to wait during a drop hears only `restored`.
- An edit or deletion during the drop is reported only when its chat is read again, which a new message or opening the chat causes.
- A personal account has no live connection of this kind, so it gets no such event.
- Posts in other channels than those 20 stay unreported until something happens there.
