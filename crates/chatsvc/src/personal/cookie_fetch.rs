//! Page-fetch transport for personal chatsvc/CSA on `teams.live.com`.
//!
//! Requests go out from Rust while [`super::direct`] holds tokens of the account (ADR 0151).
//! Otherwise they run inside the Personal tab via [`session::Session::run_page_script`] (no Graph
//! acquire gate). The page script calls consumer authz with an in-page MSAL bearer, then attaches
//! `X-Skypetoken` for chatsvc/CSA (ADR 0031).

use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{Value, json};
use session::trusted_url::{HostRule, trusted_https_url};
use session::{ApiResponse, App, Request, Session};

use super::direct;
use crate::error::{Error, Result};
use crate::messages::MessageTransport;
use crate::pins::transport::{skype_fetch_answer, skype_fetch_args};

const PERSONAL_FETCH_HOSTS: &[HostRule] = &[
    HostRule::Exact("teams.live.com"),
    HostRule::Exact("presence.teams.live.com"),
    HostRule::Exact("noam.presence.teams.live.com"),
    HostRule::Exact("emea.presence.teams.live.com"),
    HostRule::Exact("apac.presence.teams.live.com"),
    HostRule::Exact("api.flightproxy.skype.com"),
    HostRule::Exact("edge.skype.com"),
    HostRule::Exact("go.trouter.skype.com"),
];

pub(crate) static PERSONAL_COOKIE_FETCH: LazyLock<String> = LazyLock::new(|| {
    include_str!("../../assets/personal_cookie_fetch.js")
        .replace("__TOKEN_CACHE__", &session::TOKEN_CACHE_SCRIPT)
        .replace("__SIGN_IN__", "null")
});

/// The same script when it is asked for a grant: it names the signed-in account as well.
static PERSONAL_GRANT: LazyLock<String> = LazyLock::new(|| {
    include_str!("../../assets/personal_cookie_fetch.js")
        .replace("__SIGN_IN__", &session::PERSONAL_SIGN_IN_EXPRESSION)
        .replace("__TOKEN_CACHE__", &session::TOKEN_CACHE_SCRIPT)
});

/// Runs the page script with `args`, for the account whose tokens Rust holds if it holds any.
pub(super) async fn run_in_page(
    session: &Session,
    args: &Value,
    extra: Duration,
    has_write: bool,
) -> Result<ApiResponse> {
    let place = args["url"]
        .as_str()
        .and_then(|url| url::Url::parse(url).ok())
        .map(|url| {
            let start: Vec<_> = url.path().split('/').skip(1).take(2).collect();
            format!("{} {}", url.host_str().unwrap_or_default(), start.join("/"))
        });
    log::info!(
        "diag: through the page: {} write {has_write}",
        place.unwrap_or_default()
    );
    let mut args = args.clone();
    let home = direct::home(session);
    if let Some(home) = &home {
        args["home"] = Value::String(home.clone());
    }
    let answer = session
        .run_page_script_allowing(
            App::Personal,
            &PERSONAL_COOKIE_FETCH,
            &args,
            extra,
            has_write,
        )
        .await?;
    if answer["accountChanged"] == true {
        direct::forget(session);
    }
    Ok(skype_fetch_answer(answer))
}

/// Asks the page for access tokens. `refresh` replaces the ones it has.
pub(super) async fn grant_from_page(session: &Session, refresh: bool) -> Result<ApiResponse> {
    log::info!("diag: tokens asked of the page, refresh {refresh}");
    let args = json!({"grant": {"refresh": refresh}});
    let answer = session
        .run_page_script(App::Personal, &PERSONAL_GRANT, &args, false)
        .await?;
    Ok(skype_fetch_answer(answer))
}

pub(crate) fn is_allowed_personal_fetch_url(url: &str) -> bool {
    session::trusted_url::may_carry_credentials(url)
        && trusted_https_url(url, PERSONAL_FETCH_HOSTS).is_some()
}

pub struct PersonalCookieTransport {
    session: Session,
}

impl PersonalCookieTransport {
    pub fn new(session: &Session) -> Self {
        PersonalCookieTransport {
            session: session.clone(),
        }
    }
}

impl MessageTransport for PersonalCookieTransport {
    async fn send(&self, request: Request) -> Result<ApiResponse> {
        if !is_allowed_personal_fetch_url(&request.url) {
            return Err(Error::UnexpectedAnswer(format!(
                "refusing personal page-fetch to {}",
                request.url
            )));
        }
        if let Some(answer) = direct::send(&self.session, &request).await? {
            return Ok(answer);
        }
        run_in_page(
            &self.session,
            &skype_fetch_args(&request),
            Duration::ZERO,
            request.method != session::Method::Get,
        )
        .await
    }
}

impl MessageTransport for &PersonalCookieTransport {
    async fn send(&self, request: Request) -> Result<ApiResponse> {
        PersonalCookieTransport::send(*self, request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skype_fetch_args_shape_is_reused() {
        let request = Request::get("https://teams.live.com/api/csa/api/v3/teams/users/me/updates");
        let args = skype_fetch_args(&request);
        assert_eq!(args["method"], json!("GET"));
        assert!(args["url"].as_str().unwrap().contains("/api/csa/"));
    }

    /// The page's token cache is sealed (#1897). The script finds the token and trades it.
    #[test]
    fn a_sealed_token_cache_is_opened_for_a_request() {
        let script = format!(
            r#"{page}
            const token = (secret, host) => [secret, {{credentialType: 'AccessToken', tokenType: 'Bearer', secret,
              homeAccountId: 'home-a', expiresOn: String(Date.now() / 1000 + 3600), target: `https://${{host}}/.default`}}];
            const asked = [];
            global.fetch = async (url, init) => {{
              asked.push([url, init.headers.Authorization ?? null, init.headers['X-Skypetoken'] ?? null]);
              return new Response(JSON.stringify(url.includes('/authz/') ? {{skypeToken: {{skypetoken: 'skype', expiresIn: 3600}}}} : {{}}));
            }};
            const args = {{url: 'https://teams.live.com/api/mt/beta/me', method: 'GET'}};
            sealedPage([token('auth', 'auth.fl.teams.microsoft.com'), token('middle', 'mtsvc.fl.teams.microsoft.com')])
              .then(async () => {{ {fetch} }})
              .then((answer) => process.stdout.write(JSON.stringify([answer.status, asked])));"#,
            page = include_str!("../../../session/tests/sealed_page.js"),
            fetch = *PERSONAL_COOKIE_FETCH,
        );
        let output = std::process::Command::new("node")
            .args(["-e", &script])
            .output()
            .expect("node runs the Teams Free page script");
        let seen: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        assert_eq!(
            seen,
            json!([
                200,
                [
                    [
                        "https://teams.live.com/api/auth/v2.0/authz/consumer",
                        "Bearer auth",
                        null
                    ],
                    [
                        "https://teams.live.com/api/mt/beta/me",
                        "Bearer middle",
                        "skype"
                    ]
                ]
            ]),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Teams web leaves the `mtsvc` token of a hidden page expired. Names and the status need it.
    #[test]
    fn an_expired_token_is_renewed_once_for_all_requests() {
        let answers = |renewal: &str| {
            let script = format!(
                r#"{page}
                const now = Date.now() / 1000;
                const token = (secret, host, seconds) => [secret, {{credentialType: 'AccessToken', tokenType: 'Bearer', secret,
                  homeAccountId: 'user.tenant', expiresOn: String(now + seconds), target: `https://${{host}}/.default`}}];
                const refresh = (secret, home) => [secret, {{credentialType: 'RefreshToken', secret, clientId: 'client',
                  homeAccountId: home, expiresOn: String(now + 3600)}}];
                const asked = [];
                global.fetch = async (url, init) => {{
                  if (url.includes('/authz/')) return new Response(JSON.stringify({{skypeToken: {{skypetoken: 'skype', expiresIn: 3600}}}}));
                  if (url.includes('/oauth2/')) {{
                    asked.push([url, init.headers['Content-Type'], init.body.get('refresh_token'), init.body.get('scope').split(' ')[0]]);
                    return {renewal};
                  }}
                  asked.push([url, init.headers.Authorization]);
                  return new Response('{{}}');
                }};
                const run = async (url) => {{ const args = {{url, method: 'GET'}}; {fetch} }};
                sealedPage([token('auth', 'auth.fl.teams.microsoft.com', 3600), token('old', 'mtsvc.fl.teams.microsoft.com', -60),
                    refresh('other', 'other.tenant'), refresh('mine', 'user.tenant'),
                    ['x.active-account-filters', {{homeAccountId: 'user.tenant'}}]])
                  .then(async () => {{
                    const first = await Promise.all(['a', 'b'].map((name) => run('https://teams.live.com/api/mt/' + name)));
                    const later = await run('https://teams.live.com/ups/global/c');
                    return [...first, later].map((answer) => answer.status);
                  }})
                  .then((statuses) => process.stdout.write(JSON.stringify([statuses, asked.sort()])));"#,
                page = include_str!("../../../session/tests/sealed_page.js"),
                fetch = *PERSONAL_COOKIE_FETCH,
            );
            let output = std::process::Command::new("node")
                .args(["-e", &script])
                .output()
                .expect("node runs the Teams Free page script");
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_else(|_| {
                panic!("{}", String::from_utf8_lossy(&output.stderr));
            })
        };
        let renewal = json!([
            "https://login.microsoftonline.com/tenant/oauth2/v2.0/token",
            "application/x-www-form-urlencoded;charset=UTF-8",
            "mine",
            "https://mtsvc.fl.teams.microsoft.com/teams.mt.readwrite"
        ]);
        assert_eq!(
            answers("new Response(JSON.stringify({access_token: 'new', expires_in: 3600}))"),
            json!([
                [200, 200, 200],
                [
                    renewal,
                    ["https://teams.live.com/api/mt/a", "Bearer new"],
                    ["https://teams.live.com/api/mt/b", "Bearer new"],
                    ["https://teams.live.com/ups/global/c", "Bearer new"]
                ]
            ])
        );
        assert_eq!(
            answers("new Response('{}', {status: 400})"),
            json!([[0, 0, 0], [renewal]])
        );
    }

    /// An account can be at home in another region than `global` (#984). Its sign-in names the
    /// place, and the service can name another one with a 404. A foreign one gets no bearer.
    #[test]
    fn presence_goes_to_the_region_of_the_account() {
        let sent = |named: &str, moved: &str| {
            let script = format!(
                r#"{page}
                const token = (secret, host) => [secret, {{credentialType: 'AccessToken', tokenType: 'Bearer', secret,
                  homeAccountId: 'home-a', expiresOn: String(Date.now() / 1000 + 3600), target: `https://${{host}}/.default`}}];
                const asked = [];
                global.fetch = async (url) => {{
                  if (url.includes('/authz/')) return new Response(JSON.stringify({{
                    skypeToken: {{skypetoken: 'skype', expiresIn: 3600}}, regionGtms: {{presenceUPS: {named:?}}}}}));
                  asked.push(url);
                  return url.includes('/ups/emea/')
                    ? new Response('{{}}')
                    : new Response(null, {{status: 404, headers: {moved:?} ? {{Location: {moved:?}}} : {{}}}});
                }};
                const args = {{url: 'https://teams.live.com/ups/global/v1/me/forceavailability/', method: 'PUT'}};
                const run = async () => {{ {fetch} }};
                sealedPage([token('auth', 'auth.fl.teams.microsoft.com'), token('middle', 'mtsvc.fl.teams.microsoft.com')])
                  .then(async () => [(await run()).status, (await run()).status])
                  .then((statuses) => process.stdout.write(JSON.stringify([...statuses, ...asked])));"#,
                page = include_str!("../../../session/tests/sealed_page.js"),
                fetch = *PERSONAL_COOKIE_FETCH,
            );
            let output = std::process::Command::new("node")
                .args(["-e", &script])
                .output()
                .expect("node runs the Teams Free page script");
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_else(|_| {
                panic!("{}", String::from_utf8_lossy(&output.stderr));
            })
        };
        let at =
            |region: &str| format!("https://teams.live.com/ups/{region}/v1/me/forceavailability/");
        assert_eq!(
            sent("https://teams.live.com/ups/emea", ""),
            json!([200, 200, at("emea"), at("emea")])
        );
        assert_eq!(
            sent(
                "https://teams.live.com/ups/global",
                "https://teams.live.com/ups/emea/v1/me/forceavailability/"
            ),
            json!([200, 200, at("global"), at("emea"), at("emea")])
        );
        assert_eq!(
            sent(
                "https://evil.example/ups/emea",
                "https://evil.example/ups/emea"
            ),
            json!([404, 404, at("global"), at("global")])
        );
    }

    /// Runs the grant script, or the plain one, in a page whose active account is `user.tenant`.
    fn in_page(script: &str, args: &Value, middle_seconds: i64, renewal: &str) -> Value {
        let script = format!(
            r#"{page}
            const now = Date.now() / 1000;
            const token = (secret, home, host, seconds) => [secret, {{credentialType: 'AccessToken', tokenType: 'Bearer', secret,
              homeAccountId: home, expiresOn: String(now + seconds), target: `https://${{host}}/.default`}}];
            const refresh = (secret, home) => [secret, {{credentialType: 'RefreshToken', secret, clientId: 'client',
              homeAccountId: home, expiresOn: String(now + 3600)}}];
            const asked = [];
            global.fetch = async (url, init) => {{
              asked.push(url);
              if (url.includes('/authz/')) return new Response(JSON.stringify({{skypeToken: {{skypetoken: 'skype', expiresIn: 3600}}}}));
              return {renewal};
            }};
            const args = {args};
            const run = async () => {{ {script} }};
            sealedPage([token('auth', 'user.tenant', 'auth.fl.teams.microsoft.com', 7200),
                token('foreign', 'other.tenant', 'mtsvc.fl.teams.microsoft.com', 9000),
                token('old', 'user.tenant', 'mtsvc.fl.teams.microsoft.com', {middle_seconds}),
                refresh('mine', 'user.tenant'),
                ['account', {{homeAccountId: 'user.tenant', username: 'me@example.com'}}],
                ['x.active-account-filters', {{homeAccountId: 'user.tenant'}}]])
              .then(run)
              .then((answer) => {{
                for (const token of [answer.body?.auth, answer.body?.middle]) {{
                  if (token) token.until = Math.round((token.until - now * 1000) / 1000);
                }}
                process.stdout.write(JSON.stringify([answer, asked]));
              }});"#,
            page = include_str!("../../../session/tests/sealed_page.js"),
        );
        // The script is longer than a Windows command line can be.
        let mut node = std::process::Command::new("node")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("node runs the Teams Free page script");
        std::io::Write::write_all(&mut node.stdin.take().unwrap(), script.as_bytes()).unwrap();
        let output = node.wait_with_output().unwrap();
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
    }

    #[test]
    fn a_grant_has_the_access_tokens_of_the_active_account_only() {
        let args = json!({"grant": {"refresh": false}});
        let grant = |middle: Value| {
            json!({
                "home": "user.tenant",
                "signIn": {"ready": true, "account": "me@example.com"},
                "auth": {"token": "auth", "until": 7200},
                "middle": middle,
            })
        };
        let seen = in_page(&PERSONAL_GRANT, &args, 3600, "new Response('{}')");
        let held = grant(json!({"token": "old", "until": 3600}));
        assert_eq!(seen, json!([{"status": 200, "body": held}, []]));
        // One that ends soon is renewed, and stays when the renewal is refused.
        let renewed = "new Response(JSON.stringify({access_token: 'new', expires_in: 5000}))";
        let renewal_url = "https://login.microsoftonline.com/tenant/oauth2/v2.0/token";
        let seen = in_page(&PERSONAL_GRANT, &args, 300, renewed);
        assert_eq!(seen[0]["body"]["middle"]["token"], "new");
        assert_eq!(seen[1], json!([renewal_url]));
        let seen = in_page(
            &PERSONAL_GRANT,
            &args,
            300,
            "new Response('{}', {status: 400})",
        );
        let held = grant(json!({"token": "old", "until": 300}));
        assert_eq!(seen, json!([{"status": 200, "body": held}, [renewal_url]]));
        // No refresh token leaves the page.
        assert!(!seen.to_string().contains("mine"));
    }

    #[test]
    fn a_page_of_another_account_sends_nothing_for_this_one() {
        let request = |home: &str| {
            let mut args = skype_fetch_args(&Request::get("https://teams.live.com/api/csa/x"));
            args["home"] = json!(home);
            in_page(&PERSONAL_COOKIE_FETCH, &args, 3600, "new Response('{}')")
        };
        let seen = request("other.tenant");
        assert_eq!(seen[0]["accountChanged"], true);
        assert_eq!((&seen[0]["status"], &seen[1]), (&json!(0), &json!([])));
        assert_eq!(request("user.tenant")[0]["status"], 200);
    }

    #[test]
    fn personal_fetch_script_rethrows_security_error_and_retries_401() {
        assert!(PERSONAL_COOKIE_FETCH.contains(r#"error.name === "SecurityError""#));
        assert!(PERSONAL_COOKIE_FETCH.contains("response.status === 401"));
    }

    #[test]
    fn personal_fetch_allows_teams_live_and_presence_only() {
        assert!(is_allowed_personal_fetch_url(
            "https://teams.live.com/api/csa/api/v3/teams/users/me/updates"
        ));
        assert!(is_allowed_personal_fetch_url(
            crate::personal::PERSONAL_PRESENCE_URL
        ));
        assert!(!is_allowed_personal_fetch_url(
            "https://evil.example/v1/presence/getpresence/"
        ));
        assert!(!is_allowed_personal_fetch_url(
            "http://presence.teams.live.com/v1/presence/getpresence/"
        ));
    }
}
