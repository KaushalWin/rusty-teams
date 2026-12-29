---
status: proposed
date: 2026-12-29
superseded-by:
---

# ADR 0130: An agent can ask to hear when live updates stop

## Context

While the live connection to Teams is down, `wait_for_event` returns nothing, just as in a quiet chat. An agent cannot tell the two apart.

## Decision

- `connection_changed` with `state` `lost` or `restored`, only when `include` (or `--type`) names it, like the events of ADR 0129.
- It follows the live state the app shows in its banner, for the home org. The first connect after the start is no event, and neither is a try to connect again.
- It names no conversation, so `event watch --conversation` lets it through. It needs only that MCP is on.

## Consequences

- An agent reads the conversations it follows once after `restored`, instead of on a timer.
- A short drop gives a pair of events.
