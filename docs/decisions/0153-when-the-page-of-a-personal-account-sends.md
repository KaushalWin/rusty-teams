---
status: proposed
date: 2027-01-01
superseded-by:
---

# ADR 0153: When the page of a personal account still sends

## Context

[ADR 0151](0151-personal-tokens-in-the-app.md) lets the app send the requests of a personal account (Teams Free) itself, and says that the page sends what cannot be sent from the app. It leaves open when the app gives up and how it comes back. Too early costs memory, too late loses a message, and a write that goes out both ways posts twice.

## Decision

- **A write goes to the page only if it did not arrive:** the app got no connection, or the service refused the token. After any other failure it counts as maybe sent. Why: the same rule as for a work account (`page_may_retry` in `native.rs`).
- **A refused token is replaced once.** Requests that were refused together share the new one. When that one is refused too, the page sends for ten minutes. Why: a service that refuses a fresh token will refuse the next one, and asking again and again could lock the sign-in. Ten minutes is our own choice.
- **Without tokens the page sends for a minute**, then the app asks it again. That is the case before the sign-in, and after the computer slept for longer than the sign-in lasts.
- **The message socket goes to the page after five failed connects in a row**, if other requests get through and the account is signed in. It stays there until the next start. Why: then only this route is blocked, such as by a proxy the browser knows, and a message is worth more than the memory. Five tries take about a minute, and the sync reads new messages meanwhile.
- **A page that changed to another account sends nothing for the first one.** The app then drops the tokens it has.
- `TEAMS_PAGE_FETCH` and `TEAMS_PAGE_TROUTER` bring requests and the socket back to the page, as for a work account.

We did not look at how other apps choose between two routes. Teams web has only the page.

## Consequences

- Pictures, files, uploads and everything for calls go through the page as before.
- The signed-in account is read from the page every five minutes instead of on every sync. A change of the account in the browser can go unnoticed for that long.
