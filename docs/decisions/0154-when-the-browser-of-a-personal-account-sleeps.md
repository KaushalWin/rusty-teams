---
status: proposed
date: 2027-01-01
superseded-by:
---

# ADR 0154: When the browser of a personal account sleeps

## Context

With [ADR 0151](0151-personal-tokens-in-the-app.md) the browser of a personal account (Teams Free) can sleep between two renewals. It leaves open when. A browser that sleeps too early misses a call: the socket for calls is in the page. One that wakes too easily saves nothing.

## Decision

- **The browser sleeps after three minutes without a script in its page**, as the one of a work account does. All of this has to hold as well: the page is the light one ([ADR 0067](0067-the-idle-personal-page-gets-light.md)), its tokens last for 20 more minutes, no call holds it, and the sockets for messages and for calls are both connected outside it.
- **The key of the token cache is saved first.** It is in a session cookie that ends with the browser, and without it the sign-in would be lost. If it cannot be saved, the browser stays.
- **Any script for the page wakes it.** A loss of the network for up to five minutes does not: the browser could not reach the service either. After that the page gets its turn, as it may know a way through a proxy. Five minutes is our own choice.
- **The socket for calls can run in the app**, with the name and the registration that the page uses. Why: as long as it is in the page, the browser cannot sleep.
- **Both are off by default.** `RUSTY_TEAMS_PERSONAL_SLEEP=1` turns them on together. Why: a missed call is worse than the memory, and no real call has yet shown that one rings on a socket outside the page.

We did not look at how other apps do this. Teams web has no browser to close.

## Consequences

- Asleep, the browser needs no memory. Before, its light page needed about 141 MB.
- It wakes for pictures, files and uploads, for the requests of a call, and to renew the sign-in about every eight hours. During a call it stays.
- After the message socket went to the page ([ADR 0153](0153-when-the-page-of-a-personal-account-sends.md)), it does not sleep until the next start.
- On macOS with the built-in browser nothing sleeps, as for a work account.
