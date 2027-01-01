//! Requests of a personal account sent from Rust (ADR 0151, and ADR 0153 for when the page sends).
//!
//! The page hands out the access tokens of its active account; the refresh token stays there. Rust
//! trades one of them for the Skype token. All of them live in memory only, bound to their account,
//! and go with the session. What cannot go out this way is sent by the page as before.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use session::{ApiResponse, DirectAnswer, Method, PersonalSignIn, Request, Session};

use super::cookie_fetch::grant_from_page;
use super::hosts::{CONSUMER_AUTHZ, PERSONAL_ORIGIN};
use crate::error::Result;

/// A token this close to its end is replaced while requests still go out with it.
const RENEW_BEFORE: Duration = Duration::from_secs(5 * 60);
/// A token is not used in its last moments: the request still has to arrive.
const USABLE_BEFORE: Duration = Duration::from_secs(30);
/// How long the page sends alone after it could not hand out tokens, such as before the sign-in.
const NO_GRANT_PAUSE: Duration = Duration::from_secs(60);
/// The same after the service refused tokens that were just renewed.
const REFUSED_PAUSE: Duration = Duration::from_secs(10 * 60);
/// The page redeems its refresh token on request at most this often.
const FORCED_GRANT_EVERY: Duration = Duration::from_secs(2 * 60);
const RENEW_AHEAD_EVERY: Duration = Duration::from_secs(60);
/// While the browser is awake somebody can sign in with another account there.
const SIGN_IN_CHECK_EVERY: Duration = Duration::from_secs(5 * 60);
/// A network that is gone for less, such as after the machine slept, does not wake the browser:
/// it could not reach the service either.
const UNREACHABLE_PATIENCE: Duration = Duration::from_secs(5 * 60);
const MAX_PRESENCE_MOVES: usize = 3;
/// The hosts that get the Skype token from here, besides the registrar and the socket of
/// `realtime`. The access tokens only go to the first one.
const DIRECT_HOSTS: [&str; 5] = [
    "teams.live.com",
    "presence.teams.live.com",
    "noam.presence.teams.live.com",
    "emea.presence.teams.live.com",
    "apac.presence.teams.live.com",
];

#[derive(Clone, PartialEq, Eq)]
struct Token {
    secret: String,
    /// Wall clock: the monotonic one stands still while the machine sleeps.
    until: SystemTime,
}

impl Token {
    fn lasts(&self, left: Duration) -> bool {
        SystemTime::now() + left < self.until
    }
}

/// What the page handed out, all of one account.
#[derive(Clone)]
struct Grant {
    home: String,
    sign_in: PersonalSignIn,
    auth: Token,
    middle: Option<Token>,
}

#[derive(Clone)]
struct Held {
    grant: Grant,
    skype: Token,
    presence: Option<String>,
}

impl Held {
    fn lasts(&self, needs_middle: bool, left: Duration) -> bool {
        self.skype.lasts(left)
            && (!needs_middle
                || self
                    .grant
                    .middle
                    .as_ref()
                    .is_some_and(|middle| middle.lasts(left)))
    }

    fn same_tokens(&self, other: &Held, needs_middle: bool) -> bool {
        self.skype == other.skype && (!needs_middle || self.grant.middle == other.grant.middle)
    }
}

#[derive(Default)]
struct State {
    held: Option<Held>,
    paused_until: Option<Instant>,
    forced_grant_at: Option<Instant>,
    renewed_ahead_at: Option<Instant>,
    signed_in_at: Option<Instant>,
    /// Since when nothing gets through while the browser sleeps.
    unreachable_since: Option<Instant>,
}

/// The tokens of one session. Never written to disk or a log, hence no `Debug`.
#[derive(Default)]
struct Credentials {
    state: Mutex<State>,
    renewing: tokio::sync::Mutex<()>,
}

enum Exchanged {
    Skype(Token, Option<String>),
    Refused,
    Failed,
}

/// The two things this module needs of a session.
trait Wire: Clone + Send + Sync + 'static {
    fn exchange(&self, request: &Request) -> impl Future<Output = Result<DirectAnswer>> + Send;
    fn grant(&self, refresh: bool) -> impl Future<Output = Result<ApiResponse>> + Send;
    /// The browser sleeps, and a request through the page would wake it.
    fn page_rests(&self) -> bool;
}

impl Wire for Session {
    async fn exchange(&self, request: &Request) -> Result<DirectAnswer> {
        Ok(self.send_direct(request).await?)
    }

    async fn grant(&self, refresh: bool) -> Result<ApiResponse> {
        grant_from_page(self, refresh).await
    }

    fn page_rests(&self) -> bool {
        self.transport().resting()
    }
}

impl Credentials {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn pause(&self, pause: Duration) {
        log::info!(
            "personal: the page sends the requests for {} s",
            pause.as_secs()
        );
        self.state().paused_until = Some(Instant::now() + pause);
    }

    /// Tokens for a request, or `None` when the page has to send it.
    async fn tokens(self: &Arc<Self>, wire: &impl Wire, needs_middle: bool) -> Option<Held> {
        if let Some(held) = self.ready(wire, needs_middle) {
            return Some(held);
        }
        let _turn = self.renewing.lock().await;
        if let Some(held) = self.ready(wire, needs_middle) {
            return Some(held);
        }
        if self.is_paused() {
            return None;
        }
        self.renew(wire, needs_middle, false).await
    }

    fn is_paused(&self) -> bool {
        self.state()
            .paused_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn ready(self: &Arc<Self>, wire: &impl Wire, needs_middle: bool) -> Option<Held> {
        let held = {
            let mut state = self.state();
            if state
                .paused_until
                .is_some_and(|until| Instant::now() < until)
            {
                return None;
            }
            let held = state
                .held
                .clone()
                .filter(|held| held.lasts(needs_middle, USABLE_BEFORE))?;
            if held.lasts(needs_middle, RENEW_BEFORE)
                || state
                    .renewed_ahead_at
                    .is_some_and(|at| at.elapsed() < RENEW_AHEAD_EVERY)
            {
                return Some(held);
            }
            state.renewed_ahead_at = Some(Instant::now());
            held
        };
        let (credentials, wire) = (Arc::clone(self), wire.clone());
        tokio::spawn(async move {
            let _turn = credentials.renewing.lock().await;
            credentials.renew_ahead(&wire, needs_middle).await;
        });
        Some(held)
    }

    /// The tokens in hand still work, so a failure here pauses nothing.
    async fn renew_ahead(&self, wire: &impl Wire, needs_middle: bool) {
        let paused = self.state().paused_until;
        self.renew(wire, needs_middle, false).await;
        self.state().paused_until = paused;
    }

    /// Tokens after the service answered 401 to `refused`: one new set, which the callers that were
    /// refused together share.
    async fn replace(
        self: &Arc<Self>,
        wire: &impl Wire,
        refused: &Held,
        needs_middle: bool,
    ) -> Option<Held> {
        let _turn = self.renewing.lock().await;
        if let Some(held) = self.ready(wire, needs_middle)
            && !held.same_tokens(refused, needs_middle)
        {
            return Some(held);
        }
        if self.is_paused() {
            return None;
        }
        // The refused one can be the middle-tier token, which an exchange does not replace.
        self.renew(wire, needs_middle, needs_middle).await
    }

    /// The caller holds `renewing`.
    async fn renew(&self, wire: &impl Wire, needs_middle: bool, force: bool) -> Option<Held> {
        let known = self.state().held.clone().map(|held| held.grant);
        let usable = known.filter(|grant| {
            grant.auth.lasts(RENEW_BEFORE)
                && (!needs_middle
                    || grant
                        .middle
                        .as_ref()
                        .is_some_and(|middle| middle.lasts(RENEW_BEFORE)))
        });
        let mut forced = force;
        let mut grant = match usable {
            Some(grant) if !force => grant,
            _ => self.grant(wire, force).await?,
        };
        if needs_middle && grant.middle.is_none() {
            // Everything else still works with what there is.
            self.keep_grant(wire, grant).await;
            return None;
        }
        loop {
            match exchange(wire, &grant.auth).await {
                Exchanged::Skype(skype, presence) => {
                    return Some(self.keep(grant, skype, presence));
                }
                Exchanged::Refused if !forced => {
                    forced = true;
                    grant = self.grant(wire, true).await?;
                }
                Exchanged::Refused => {
                    self.pause(REFUSED_PAUSE);
                    return None;
                }
                Exchanged::Failed => {
                    self.pause(NO_GRANT_PAUSE);
                    return None;
                }
            }
        }
    }

    async fn keep_grant(&self, wire: &impl Wire, grant: Grant) {
        if let Exchanged::Skype(skype, presence) = exchange(wire, &grant.auth).await {
            self.keep(grant, skype, presence);
        }
    }

    fn keep(&self, grant: Grant, skype: Token, presence: Option<String>) -> Held {
        let held = Held {
            grant,
            skype,
            presence,
        };
        let mut state = self.state();
        state.held = Some(held.clone());
        state.paused_until = None;
        held
    }

    async fn grant(&self, wire: &impl Wire, refresh: bool) -> Option<Grant> {
        if refresh {
            let mut state = self.state();
            if state
                .forced_grant_at
                .is_some_and(|at| at.elapsed() < FORCED_GRANT_EVERY)
            {
                drop(state);
                self.pause(NO_GRANT_PAUSE);
                return None;
            }
            state.forced_grant_at = Some(Instant::now());
        }
        let grant = match wire.grant(refresh).await {
            Ok(answer) if answer.is_success() => parse_grant(&answer.body),
            _ => None,
        };
        let Some(grant) = grant else {
            self.pause(NO_GRANT_PAUSE);
            return None;
        };
        let mut state = self.state();
        if state
            .held
            .as_ref()
            .is_some_and(|held| held.grant.home != grant.home)
        {
            log::info!("personal: another account is active on the page");
            state.held = None;
        }
        state.signed_in_at = Some(Instant::now());
        Some(grant)
    }

    fn waits_for_network(&self, wire: &impl Wire) -> bool {
        if !wire.page_rests() {
            return false;
        }
        let mut state = self.state();
        let since = *state.unreachable_since.get_or_insert_with(Instant::now);
        since.elapsed() < UNREACHABLE_PATIENCE
    }

    fn known_sign_in(&self, page_rests: bool) -> Option<PersonalSignIn> {
        let state = self.state();
        let held = state.held.as_ref()?;
        let recent = state
            .signed_in_at
            .is_some_and(|at| at.elapsed() < SIGN_IN_CHECK_EVERY);
        // Nobody changes the account in a browser that sleeps.
        ((recent || page_rests) && held.lasts(false, USABLE_BEFORE) && held.grant.sign_in.ready)
            .then(|| held.grant.sign_in.clone())
    }

    fn move_presence(&self, home: &str, place: &str) {
        if let Some(held) = self.state().held.as_mut()
            && held.grant.home == home
        {
            held.presence = Some(place.to_owned());
        }
    }

    async fn send(
        self: &Arc<Self>,
        wire: &impl Wire,
        request: &Request,
    ) -> Result<Option<ApiResponse>> {
        let needs_middle = needs_middle_token(&request.url);
        let Some(mut held) = self.tokens(wire, needs_middle).await else {
            return Ok(None);
        };
        let mut renewed = false;
        let mut moves = 0;
        loop {
            let answer = match wire.exchange(&prepared(request, &held)).await? {
                DirectAnswer::Answered(answer) => answer,
                DirectAnswer::PageMaySend if self.waits_for_network(wire) => {
                    return Ok(Some(unreachable_answer()));
                }
                DirectAnswer::PageMaySend => return Ok(None),
            };
            self.state().unreachable_since = None;
            if answer.status == 401 && !renewed {
                renewed = true;
                // A refused request did nothing, so the page may send it as well.
                let Some(fresh) = self.replace(wire, &held, needs_middle).await else {
                    return Ok(None);
                };
                if fresh.grant.home != held.grant.home {
                    return Ok(None);
                }
                held = fresh;
                continue;
            }
            if answer.status == 401 {
                self.pause(REFUSED_PAUSE);
                return Ok(None);
            }
            if answer.status == 404 && is_presence(&request.url) && moves < MAX_PRESENCE_MOVES {
                if answer.body.is_string() {
                    // The place it names is a header this answer does not carry on to here.
                    return Ok(None);
                }
                let place = answer.body["location"].as_str().and_then(presence_place);
                if let Some(place) = place.filter(|place| held.presence.as_ref() != Some(place)) {
                    self.move_presence(&held.grant.home, &place);
                    held.presence = Some(place);
                    moves += 1;
                    continue;
                }
            }
            return Ok(Some(answer));
        }
    }
}

/// Sends the request with the tokens in memory. `None` when the page has to send it: then it did
/// not arrive, was refused, or is a read.
pub(super) async fn send(session: &Session, request: &Request) -> Result<Option<ApiResponse>> {
    if !session.sends_direct() || !goes_direct(request) {
        return Ok(None);
    }
    session
        .extension::<Arc<Credentials>>()
        .send(session, request)
        .await
}

/// The account whose tokens are in memory.
pub(super) fn home(session: &Session) -> Option<String> {
    let credentials = session.extension::<Arc<Credentials>>();
    let state = credentials.state();
    Some(state.held.as_ref()?.grant.home.clone())
}

/// Drops the tokens, such as when the page belongs to another account now.
pub(super) fn forget(session: &Session) {
    *session.extension::<Arc<Credentials>>().state() = State::default();
}

#[cfg(test)]
pub(crate) fn hold_for_test(session: &Session, skype: &str, lasts: Duration) {
    let token = |secret: &str| Token {
        secret: secret.to_owned(),
        until: SystemTime::now() + lasts,
    };
    let grant = Grant {
        home: "home-a".into(),
        sign_in: session::parse_personal_sign_in(&json!({"ready": true})),
        auth: token("auth-secret"),
        middle: None,
    };
    let credentials = session.extension::<Arc<Credentials>>();
    credentials.keep(grant, token(skype), None);
}

/// A Skype token for a socket. `refused` is the one the service did not take.
pub async fn skype_token(session: &Session, refused: Option<&str>) -> Option<String> {
    if !session.sends_direct() || session.is_revoked() {
        return None;
    }
    let credentials = session.extension::<Arc<Credentials>>();
    let held = credentials.tokens(session, false).await?;
    let held = if refused == Some(held.skype.secret.as_str()) {
        credentials.replace(session, &held, false).await?
    } else {
        held
    };
    (!session.is_revoked()).then_some(held.skype.secret)
}

/// The signed-in account, from memory while nobody can have changed it in the browser.
pub async fn sign_in(session: &Session) -> session::Result<PersonalSignIn> {
    let credentials = session.extension::<Arc<Credentials>>();
    if !session.is_revoked()
        && let Some(sign_in) = credentials.known_sign_in(session.transport().resting())
    {
        return Ok(sign_in);
    }
    let sign_in = session.personal_sign_in().await?;
    let mut state = credentials.state();
    if state
        .held
        .as_ref()
        .is_some_and(|held| held.grant.sign_in.account != sign_in.account)
    {
        *state = State::default();
    }
    state.signed_in_at = Some(Instant::now());
    Ok(sign_in)
}

async fn exchange(wire: &impl Wire, auth: &Token) -> Exchanged {
    let mut request = Request::with_body(Method::Post, CONSUMER_AUTHZ, json!({}));
    request.headers = vec![
        ("Authorization".into(), format!("Bearer {}", auth.secret)),
        ("x-ms-client-type".into(), "desktop".into()),
        ("x-ms-client-version".into(), "27/24010100000".into()),
    ];
    let asked = SystemTime::now();
    match wire.exchange(&request).await {
        Ok(DirectAnswer::Answered(answer)) if answer.is_success() => {
            let skype = &answer.body["skypeToken"];
            let Some(secret) = skype["skypetoken"]
                .as_str()
                .filter(|token| !token.is_empty())
            else {
                return Exchanged::Failed;
            };
            let seconds = skype["expiresIn"].as_u64().unwrap_or(3600).min(86_400);
            let presence = answer
                .body
                .pointer("/regionGtms/presenceUPS")
                .and_then(Value::as_str)
                .and_then(presence_place);
            let token = Token {
                secret: secret.to_owned(),
                until: asked + Duration::from_secs(seconds),
            };
            Exchanged::Skype(token, presence)
        }
        Ok(DirectAnswer::Answered(answer)) if matches!(answer.status, 401 | 403) => {
            Exchanged::Refused
        }
        _ => Exchanged::Failed,
    }
}

fn parse_grant(body: &Value) -> Option<Grant> {
    let token = |name: &str| {
        let secret = body[name]["token"]
            .as_str()
            .filter(|token| !token.is_empty())?;
        let until = Duration::from_millis(body[name]["until"].as_f64()? as u64);
        Some(Token {
            secret: secret.to_owned(),
            until: UNIX_EPOCH.checked_add(until)?,
        })
    };
    Some(Grant {
        home: body["home"]
            .as_str()
            .filter(|home| !home.is_empty())?
            .to_owned(),
        sign_in: session::parse_personal_sign_in(&body["signIn"]),
        auth: token("auth")?,
        middle: token("middle"),
    })
}

/// As the page answers without a network. Nothing was sent, or it was a read.
fn unreachable_answer() -> ApiResponse {
    ApiResponse {
        status: 0,
        body: Value::String("the service cannot be reached".into()),
        retry_after: None,
    }
}

/// Only the services the page authenticates with these tokens. The hosts for calls stay with it.
fn goes_direct(request: &Request) -> bool {
    let Ok(url) = url::Url::parse(&request.url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    url.scheme() == "https"
        && url.port().is_none()
        && DIRECT_HOSTS.contains(&host)
        && request.body_base64.is_none()
        && request.body_tokens.is_empty()
        && request.signalr.is_none()
        && request.augloop.is_none()
}

fn on_origin_path(url: &str, paths: &[&str]) -> bool {
    url.strip_prefix(PERSONAL_ORIGIN)
        .is_some_and(|path| paths.iter().any(|start| path.starts_with(start)))
}

fn needs_middle_token(url: &str) -> bool {
    on_origin_path(url, &["/api/mt/", "/ups/"])
}

fn is_presence(url: &str) -> bool {
    on_origin_path(url, &["/ups/"])
}

/// Where the account's own presence service is, such as `https://teams.live.com/ups/global`. Only on
/// this origin: the requests to it carry the middle-tier token.
fn presence_place(address: &str) -> Option<String> {
    let url = url::Url::parse(PERSONAL_ORIGIN).ok()?.join(address).ok()?;
    if url.origin().ascii_serialization() != PERSONAL_ORIGIN {
        return None;
    }
    let region = url.path().strip_prefix("/ups/")?.split('/').next()?;
    let plain = !region.is_empty()
        && region
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    plain.then(|| format!("{PERSONAL_ORIGIN}/ups/{region}"))
}

/// The request as the page script sends it.
fn prepared(request: &Request, held: &Held) -> Request {
    let mut prepared = request.clone();
    prepared.binary = false;
    if is_presence(&request.url)
        && let Some(place) = &held.presence
        && let Some((_, rest)) =
            request.url[PERSONAL_ORIGIN.len() + "/ups/".len()..].split_once('/')
    {
        prepared.url = format!("{place}/{rest}");
    }
    let headers = &mut prepared.headers;
    let has = |headers: &[(String, String)], wanted: &str| {
        headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(wanted))
    };
    headers.retain(|(name, _)| !name.eq_ignore_ascii_case("X-Skypetoken"));
    headers.push(("X-Skypetoken".into(), held.skype.secret.clone()));
    if on_origin_path(&request.url, &["/api/csa/", "/api/chatsvc/"]) {
        // Without both the service hides the chats that came from Skype.
        for (name, value) in [
            ("ms-ic3-product", "tfl"),
            ("ms-ic3-additional-product", "Sfl"),
        ] {
            if !has(headers, name) {
                headers.push((name.into(), value.into()));
            }
        }
    }
    if request.body.is_some() && !has(headers, "Content-Type") {
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    if request.method != Method::Get && !has(headers, "Origin") {
        headers.push(("Origin".into(), PERSONAL_ORIGIN.into()));
    }
    if needs_middle_token(&request.url)
        && let Some(middle) = &held.grant.middle
    {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("Authorization"));
        headers.push(("Authorization".into(), format!("Bearer {}", middle.secret)));
    }
    // The page sends a text body as it is and no body for `null`.
    match prepared.body.take() {
        Some(Value::String(text)) => {
            use base64::Engine as _;
            prepared.body_base64 =
                Some(base64::engine::general_purpose::STANDARD.encode(text.as_bytes()));
        }
        Some(Value::Null) | None => {}
        body => prepared.body = body,
    }
    prepared
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// Answers like the service and the page, and writes down what it was asked.
    #[derive(Clone, Default)]
    struct Service(Arc<Mutex<Script>>);

    #[derive(Default)]
    struct Script {
        /// The account of the page; `None` when nobody is signed in.
        home: Option<&'static str>,
        /// What the service answers to the requests in turn, then 200.
        answers: VecDeque<DirectAnswer>,
        authz: VecDeque<u16>,
        skype_seconds: u64,
        auth_seconds: u64,
        middle: bool,
        asleep: bool,
        grants: Vec<bool>,
        exchanges: usize,
        sent: Vec<Request>,
    }

    fn answer(status: u16, body: Value) -> DirectAnswer {
        DirectAnswer::Answered(ApiResponse {
            status,
            body,
            retry_after: None,
        })
    }

    impl Service {
        fn signed_in() -> Self {
            Service(Arc::new(Mutex::new(Script {
                home: Some("home-a"),
                skype_seconds: 28_800,
                auth_seconds: 28_800,
                middle: true,
                ..Script::default()
            })))
        }

        fn script(&self) -> std::sync::MutexGuard<'_, Script> {
            self.0.lock().unwrap()
        }

        fn then(self, answers: impl IntoIterator<Item = DirectAnswer>) -> Self {
            self.script().answers = answers.into_iter().collect();
            self
        }

        /// Grants, exchanges and requests so far.
        fn counts(&self) -> (usize, usize, usize) {
            let script = self.script();
            (script.grants.len(), script.exchanges, script.sent.len())
        }
    }

    impl Wire for Service {
        async fn exchange(&self, request: &Request) -> Result<DirectAnswer> {
            tokio::task::yield_now().await;
            let mut script = self.script();
            if request.url == CONSUMER_AUTHZ {
                script.exchanges += 1;
                let status = script.authz.pop_front().unwrap_or(200);
                let bearer = header(request, "Authorization").unwrap();
                let home = bearer.split('-').next_back().unwrap().to_owned();
                let body = json!({
                    "skypeToken": {"skypetoken": format!("skype{}-{home}", script.exchanges), "expiresIn": script.skype_seconds},
                    "regionGtms": {"presenceUPS": "https://teams.live.com/ups/emea"},
                });
                return Ok(answer(status, body));
            }
            script.sent.push(request.clone());
            Ok(script
                .answers
                .pop_front()
                .unwrap_or_else(|| answer(200, json!({}))))
        }

        fn page_rests(&self) -> bool {
            self.script().asleep
        }

        async fn grant(&self, refresh: bool) -> Result<ApiResponse> {
            tokio::task::yield_now().await;
            let mut script = self.script();
            script.grants.push(refresh);
            let count = script.grants.len();
            let Some(home) = script.home else {
                return Ok(ApiResponse {
                    status: 0,
                    body: json!("no active account on the personal page"),
                    retry_after: None,
                });
            };
            let until = |seconds: u64| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                (now.as_millis() as u64) + seconds * 1000
            };
            let letter = home.split('-').next_back().unwrap();
            let middle = script.middle.then(
                || json!({"token": format!("middle{count}-{letter}"), "until": until(28_800)}),
            );
            Ok(ApiResponse {
                status: 200,
                body: json!({
                    "home": home,
                    "signIn": {"ready": true, "account": format!("{letter}@example.com")},
                    "auth": {"token": format!("auth{count}-{letter}"), "until": until(script.auth_seconds)},
                    "middle": middle,
                }),
                retry_after: None,
            })
        }
    }

    #[tokio::test]
    async fn the_account_is_known_without_the_page_while_the_browser_sleeps() {
        let credentials = Arc::new(Credentials::default());
        assert!(credentials.known_sign_in(true).is_none());
        let service = Service::signed_in();
        credentials.send(&service, &list()).await.unwrap();
        let known = credentials.known_sign_in(false).unwrap();
        assert_eq!(known.account.as_deref(), Some("a@example.com"));
        credentials.state().signed_in_at = None;
        assert!(
            credentials.known_sign_in(false).is_none(),
            "awake, the page is asked now and then"
        );
        assert!(credentials.known_sign_in(true).is_some());
    }

    #[tokio::test]
    async fn a_short_loss_of_the_network_does_not_wake_the_browser() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        credentials.send(&service, &list()).await.unwrap();
        service.script().asleep = true;
        let service = service.then([DirectAnswer::PageMaySend, DirectAnswer::PageMaySend]);
        for request in [list(), write()] {
            let answer = credentials.send(&service, &request).await;
            assert_eq!(statuses(answer), Some(0), "the caller tries again later");
        }
        assert_eq!(
            statuses(credentials.send(&service, &list()).await),
            Some(200)
        );
        // A loss that lasts is left to the browser, which may know a way through a proxy.
        let service = service.then([DirectAnswer::PageMaySend]);
        credentials.state().unreachable_since = Instant::now().checked_sub(UNREACHABLE_PATIENCE);
        if credentials.state().unreachable_since.is_some() {
            assert_eq!(statuses(credentials.send(&service, &list()).await), None);
        }
        // Awake, the page sends at once.
        service.script().asleep = false;
        let service = service.then([DirectAnswer::PageMaySend]);
        assert_eq!(statuses(credentials.send(&service, &list()).await), None);
    }

    fn header<'a>(request: &'a Request, wanted: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.as_str())
    }

    fn list() -> Request {
        Request::get("https://teams.live.com/api/csa/api/v3/teams/users/me/updates?syncToken=0")
    }

    fn write() -> Request {
        Request::with_body(
            Method::Post,
            "https://teams.live.com/api/chatsvc/consumer/v1/users/ME/conversations/a/messages",
            json!({"content": "hello"}),
        )
    }

    fn statuses(answer: Result<Option<ApiResponse>>) -> Option<u16> {
        answer.unwrap().map(|answer| answer.status)
    }

    #[tokio::test]
    async fn requests_share_one_grant_and_one_exchange() {
        let (service, credentials) = (Service::signed_in(), Arc::new(Credentials::default()));
        let (list, write) = (list(), write());
        let (first, second, third) = tokio::join!(
            credentials.send(&service, &list),
            credentials.send(&service, &write),
            credentials.send(&service, &list),
        );
        for answer in [first, second, third] {
            assert_eq!(statuses(answer), Some(200));
        }
        assert_eq!(service.counts(), (1, 1, 3));
    }

    #[tokio::test]
    async fn each_service_gets_the_headers_the_page_gives_it() {
        let (service, credentials) = (Service::signed_in(), Arc::new(Credentials::default()));
        let mut status = Request::get("https://teams.live.com/ups/global/v1/me/forceavailability/");
        status.method = Method::Put;
        let people = Request::with_body(
            Method::Post,
            "https://teams.live.com/api/mt/beta/users/searchUsers",
            json!("text"),
        );
        let presence = Request::get("https://presence.teams.live.com/v1/presence/getpresence/");
        for request in [&list(), &write(), &status, &people, &presence] {
            assert_eq!(
                statuses(credentials.send(&service, request).await),
                Some(200)
            );
        }
        let script = service.script();
        let seen: Vec<_> = script
            .sent
            .iter()
            .map(|request| {
                [
                    "X-Skypetoken",
                    "ms-ic3-product",
                    "ms-ic3-additional-product",
                    "Authorization",
                    "Content-Type",
                    "Origin",
                ]
                .map(|name| header(request, name))
            })
            .collect();
        let (skype, json, origin) = (
            Some("skype1-a"),
            Some("application/json"),
            Some("https://teams.live.com"),
        );
        let middle = Some("Bearer middle1-a");
        assert_eq!(
            seen,
            [
                [skype, Some("tfl"), Some("Sfl"), None, None, None],
                [skype, Some("tfl"), Some("Sfl"), None, json, origin],
                [skype, None, None, middle, None, origin],
                [skype, None, None, middle, json, origin],
                [skype, None, None, None, None, None],
            ]
        );
        assert_eq!(
            script.sent[2].url, "https://teams.live.com/ups/emea/v1/me/forceavailability/",
            "the region the exchange named"
        );
        assert_eq!(script.sent[3].body_base64.as_deref(), Some("dGV4dA=="));
    }

    #[tokio::test]
    async fn a_write_that_may_have_arrived_is_not_given_to_the_page() {
        let credentials = Arc::new(Credentials::default());
        let lost = answer(0, json!("connection reset"));
        let service = Service::signed_in().then([lost]);
        assert_eq!(
            statuses(credentials.send(&service, &write()).await),
            Some(0)
        );
        assert_eq!(service.counts().2, 1);
        let service = service.then([DirectAnswer::PageMaySend]);
        assert_eq!(statuses(credentials.send(&service, &write()).await), None);
        for status in [200, 403, 404, 429, 500, 503] {
            let service = Service::signed_in().then([answer(status, json!({}))]);
            let answered = credentials.send(&service, &write()).await;
            assert_eq!(statuses(answered), Some(status));
            assert_eq!(service.counts().2, 1, "{status}");
        }
    }

    #[tokio::test]
    async fn one_refusal_gets_one_new_token() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in().then([answer(401, json!({}))]);
        assert_eq!(
            statuses(credentials.send(&service, &write()).await),
            Some(200)
        );
        assert_eq!(service.counts(), (1, 2, 2));
        let script = service.script();
        assert_eq!(header(&script.sent[0], "X-Skypetoken"), Some("skype1-a"));
        assert_eq!(header(&script.sent[1], "X-Skypetoken"), Some("skype2-a"));
    }

    #[tokio::test]
    async fn requests_refused_together_share_the_new_token() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        credentials.send(&service, &list()).await.unwrap();
        let service = service.then([answer(401, json!({})), answer(401, json!({}))]);
        let (list, write) = (list(), write());
        let (first, second) = tokio::join!(
            credentials.send(&service, &list),
            credentials.send(&service, &write)
        );
        assert_eq!((statuses(first), statuses(second)), (Some(200), Some(200)));
        assert_eq!(service.counts(), (1, 2, 5));
    }

    #[tokio::test]
    async fn a_service_that_keeps_refusing_is_left_to_the_page() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in().then((0..50).map(|_| answer(401, json!({}))));
        for _ in 0..10 {
            assert_eq!(statuses(credentials.send(&service, &write()).await), None);
        }
        assert_eq!(service.counts(), (1, 2, 2), "no loop");
    }

    #[tokio::test]
    async fn a_refused_access_token_is_renewed_once() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        service.script().authz = [401].into();
        assert_eq!(
            statuses(credentials.send(&service, &list()).await),
            Some(200)
        );
        assert_eq!(service.script().grants, [false, true]);
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        service.script().authz = [401, 401, 401, 401].into();
        for _ in 0..5 {
            assert_eq!(statuses(credentials.send(&service, &list()).await), None);
        }
        assert_eq!(service.counts(), (2, 2, 0), "no loop");
    }

    #[tokio::test]
    async fn a_refused_middle_tier_request_gets_a_new_access_token() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in().then([answer(401, json!({}))]);
        let person = Request::get("https://teams.live.com/api/mt/beta/users/a/");
        assert_eq!(
            statuses(credentials.send(&service, &person).await),
            Some(200)
        );
        assert_eq!(service.script().grants, [false, true]);
        assert_eq!(
            header(&service.script().sent[1], "Authorization"),
            Some("Bearer middle2-a")
        );
    }

    #[tokio::test]
    async fn without_a_sign_in_the_page_sends_as_before() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        service.script().home = None;
        for _ in 0..5 {
            assert_eq!(statuses(credentials.send(&service, &write()).await), None);
        }
        assert_eq!(service.counts(), (1, 0, 0));
    }

    #[tokio::test]
    async fn without_a_middle_tier_token_only_its_requests_go_through_the_page() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        service.script().middle = false;
        let person = Request::get("https://teams.live.com/api/mt/beta/users/a/");
        assert_eq!(statuses(credentials.send(&service, &person).await), None);
        assert_eq!(
            statuses(credentials.send(&service, &list()).await),
            Some(200)
        );
    }

    #[tokio::test]
    async fn a_token_near_its_end_is_renewed_beside_the_requests() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        service.script().skype_seconds = 120;
        for _ in 0..3 {
            assert_eq!(
                statuses(credentials.send(&service, &list()).await),
                Some(200)
            );
        }
        service.script().skype_seconds = 28_800;
        tokio::time::timeout(Duration::from_secs(5), async {
            while service.counts().1 < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // One ahead of time, and the access token was good for it: the browser is not needed.
        assert_eq!(service.counts(), (1, 2, 3));
    }

    #[tokio::test]
    async fn an_expired_token_is_never_sent() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        service.script().skype_seconds = 0;
        credentials.send(&service, &list()).await.unwrap();
        service.script().skype_seconds = 28_800;
        credentials.send(&service, &list()).await.unwrap();
        let script = service.script();
        let last = script.sent.last().unwrap();
        assert_eq!(header(last, "X-Skypetoken"), Some("skype2-a"));
    }

    #[tokio::test]
    async fn tokens_never_mix_two_accounts() {
        let credentials = Arc::new(Credentials::default());
        let service = Service::signed_in();
        credentials.send(&service, &list()).await.unwrap();
        // The page changes to another account, and the old tokens are refused.
        service.script().home = Some("home-b");
        service.script().auth_seconds = 28_800;
        let service = service.then([answer(401, json!({}))]);
        let person = Request::with_body(
            Method::Post,
            "https://teams.live.com/api/mt/beta/users/searchUsers",
            json!({"a": 1}),
        );
        assert_eq!(
            statuses(credentials.send(&service, &person).await),
            None,
            "a request of the first account does not go out as the second"
        );
        credentials.send(&service, &person).await.unwrap();
        for request in &service.script().sent {
            let owner = |name| header(request, name).map(|token| token.chars().last().unwrap());
            if let Some(bearer) = owner("Authorization") {
                assert_eq!(Some(bearer), owner("X-Skypetoken"));
            }
        }
        let last = service.script().sent.last().cloned().unwrap();
        assert!(header(&last, "X-Skypetoken").unwrap().ends_with("-b"));
    }

    #[tokio::test]
    async fn the_presence_service_can_name_another_place() {
        let credentials = Arc::new(Credentials::default());
        let moved = |to: &str| answer(404, json!({"location": to}));
        let service = Service::signed_in().then([
            moved("https://teams.live.com/ups/noam/v1/me/forceavailability/"),
            answer(200, json!({})),
            moved("https://evil.example/ups/apac/"),
        ]);
        let mut status = Request::get("https://teams.live.com/ups/global/v1/me/forceavailability/");
        status.method = Method::Put;
        assert_eq!(
            statuses(credentials.send(&service, &status).await),
            Some(200)
        );
        assert_eq!(
            statuses(credentials.send(&service, &status).await),
            Some(404)
        );
        let places: Vec<_> = service
            .script()
            .sent
            .iter()
            .map(|request| request.url.split('/').nth(4).unwrap().to_owned())
            .collect();
        assert_eq!(places, ["emea", "noam", "noam"]);
    }

    #[test]
    fn only_the_services_of_teams_free_go_direct() {
        for url in [
            "https://teams.live.com/api/csa/x",
            "https://noam.presence.teams.live.com/v1/presence/getpresence/",
        ] {
            assert!(goes_direct(&Request::get(url)), "{url}");
        }
        for url in [
            "https://edge.skype.com/trap-exp/tokens",
            "https://api.flightproxy.skype.com/x",
            "https://teams.live.com:8443/api/csa/x",
            "https://teams.live.com.evil.example/api/csa/x",
            "http://teams.live.com/api/csa/x",
            "https://eviltpresence.teams.live.com.example/x",
            "https://other.presence.teams.live.com/x",
            "https://graph.microsoft.com/v1.0/me",
            "https://login.microsoftonline.com/consumers/oauth2/v2.0/token",
        ] {
            assert!(!goes_direct(&Request::get(url)), "{url}");
        }
    }

    /// Every request of every kind, with what it carries.
    #[tokio::test]
    async fn access_tokens_go_to_teams_live_com_only() {
        let (service, credentials) = (Service::signed_in(), Arc::new(Credentials::default()));
        let paths = [
            "/api/csa/x",
            "/api/chatsvc/x",
            "/api/mt/x",
            "/ups/global/x",
            "/x",
        ];
        for host in DIRECT_HOSTS {
            for path in paths {
                let request = Request::get(format!("https://{host}{path}"));
                assert!(goes_direct(&request));
                credentials.send(&service, &request).await.unwrap();
            }
        }
        let script = service.script();
        assert_eq!(script.sent.len(), DIRECT_HOSTS.len() * paths.len());
        for request in &script.sent {
            let bearer = header(request, "Authorization");
            let middle_tier = ["/api/mt/", "/ups/"].iter().any(|path| {
                request
                    .url
                    .starts_with(&format!("https://teams.live.com{path}"))
            });
            assert_eq!(bearer.is_some(), middle_tier, "{}", request.url);
            assert!(!request.url.contains("skype1"), "no token in an address");
        }
        assert!(CONSUMER_AUTHZ.starts_with("https://teams.live.com/"));
    }

    /// The tokens move `hours` closer to their end, as when the computer slept for so long.
    fn sleep_for(credentials: &Credentials, hours: u64) {
        let slept = Duration::from_secs(hours * 3600);
        let mut state = credentials.state();
        let held = state.held.as_mut().unwrap();
        held.skype.until -= slept;
        held.grant.auth.until -= slept;
        if let Some(middle) = held.grant.middle.as_mut() {
            middle.until -= slept;
        }
    }

    #[tokio::test]
    async fn after_a_sleep_of_nine_hours_one_renewal_serves_every_request() {
        let (service, credentials) = (Service::signed_in(), Arc::new(Credentials::default()));
        credentials.send(&service, &list()).await.unwrap();
        service.script().asleep = true;
        sleep_for(&credentials, 9);
        assert!(
            credentials.known_sign_in(true).is_none(),
            "the page says who is signed in after tokens ended"
        );
        let person = Request::get("https://teams.live.com/api/mt/beta/users/a/");
        let (list, write) = (list(), write());
        let (first, second, third) = tokio::join!(
            credentials.send(&service, &list),
            credentials.send(&service, &write),
            credentials.send(&service, &person),
        );
        for answer in [first, second, third] {
            assert_eq!(statuses(answer), Some(200));
        }
        assert_eq!(service.counts(), (2, 2, 4), "one grant, one exchange");
        let script = service.script();
        for request in &script.sent[1..] {
            assert_eq!(header(request, "X-Skypetoken"), Some("skype2-a"));
        }
        assert_eq!(
            header(&script.sent[3], "Authorization"),
            Some("Bearer middle2-a")
        );
    }

    #[tokio::test]
    async fn after_a_sleep_of_a_day_the_page_gets_the_requests_until_somebody_signs_in() {
        let (service, credentials) = (Service::signed_in(), Arc::new(Credentials::default()));
        credentials.send(&service, &list()).await.unwrap();
        sleep_for(&credentials, 25);
        // The refresh token of the page ended too.
        service.script().home = None;
        for _ in 0..20 {
            assert_eq!(statuses(credentials.send(&service, &list()).await), None);
            assert_eq!(statuses(credentials.send(&service, &write()).await), None);
        }
        assert_eq!(service.counts(), (2, 1, 1), "no loop, no ended token sent");
        // The page is signed in again, and the pause is over.
        service.script().home = Some("home-a");
        credentials.state().paused_until = None;
        assert_eq!(
            statuses(credentials.send(&service, &write()).await),
            Some(200)
        );
        assert_eq!(service.counts(), (3, 2, 2));
    }

    /// What is ambiguous for a type with the trait does not compile below.
    trait Without<Marker> {
        fn check() {}
    }
    impl<T> Without<()> for T {}
    impl<T: std::fmt::Debug> Without<u8> for T {}
    impl<T: serde::Serialize> Without<u16> for T {}

    #[tokio::test]
    async fn no_token_reaches_the_log_and_none_can_be_printed_or_saved() {
        <Token as Without<_>>::check();
        <Grant as Without<_>>::check();
        <Held as Without<_>>::check();
        <State as Without<_>>::check();
        <Credentials as Without<_>>::check();

        crate::test_log::watch();
        let refused = || answer(401, json!({"message": "refused"}));
        for (authz, answers) in [
            (vec![], vec![refused(), refused()]),
            (vec![401, 401], vec![]),
            (vec![500], vec![]),
            (vec![], vec![answer(0, json!("connection reset"))]),
            (vec![], vec![DirectAnswer::PageMaySend]),
        ] {
            let credentials = Arc::new(Credentials::default());
            let service = Service::signed_in().then(answers);
            service.script().authz = authz.into();
            for _ in 0..3 {
                let _ = credentials.send(&service, &write()).await;
            }
            service.script().home = Some("home-b");
            if credentials.state().held.is_some() {
                sleep_for(&credentials, 9);
            }
            credentials.state().paused_until = None;
            let _ = credentials.send(&service, &list()).await;
        }
        crate::test_log::assert_without(&[
            "skype1-", "skype2-", "auth1-", "auth2-", "middle1-", "middle2-", "home-a", "home-b",
        ]);
    }

    #[test]
    fn a_grant_without_an_account_or_an_end_is_none() {
        let full = json!({"home": "home-a", "signIn": {"ready": true}, "auth": {"token": "t", "until": 1}});
        assert!(parse_grant(&full).is_some());
        for missing in ["home", "auth"] {
            let mut grant = full.clone();
            grant[missing] = Value::Null;
            assert!(parse_grant(&grant).is_none());
        }
        let mut endless = full;
        endless["auth"]["until"] = Value::Null;
        assert!(parse_grant(&endless).is_none());
    }
}
