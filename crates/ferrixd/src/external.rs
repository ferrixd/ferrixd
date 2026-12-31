//! Logins that a central service checks (`[external_auth]`): a bearer token
//! by OAuth 2.0 token introspection (RFC 7662, for SASL `OAUTHBEARER`), and a
//! password by an LDAP simple bind (RFC 4513, for SASL `PLAIN`).
//!
//! Both only say *who* somebody is. Which account that may be is decided by
//! [`crate::account::AccountStore::external_account`]: only one that belongs
//! to the central login, never one with a password of its own here.
//!
//! The checks run in the task of the connection that asked, which reads
//! nothing meanwhile; other connections go on. A check has a time limit, and
//! at most [`MAX_CHECKS`] run at once.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::config::{ExternalAuthConfig, LdapConfig, OauthConfig};
use crate::netclient::{Limits, Url};

/// Checks that may run at the same time; further ones are told to try again.
const MAX_CHECKS: usize = 64;
/// The longest answer of a provider or directory.
const MAX_ANSWER: usize = 256 * 1024;

/// Why a login was not let in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The service says no: a wrong password, a token that is not valid (or
    /// not for us).
    Denied(&'static str),
    /// The service could not be asked, or gave no answer that says anything.
    Unavailable(String),
}

fn unavailable(what: impl std::fmt::Display) -> Refusal {
    Refusal::Unavailable(what.to_string())
}

/// What `[external_auth]` says, checked and ready for use.
#[derive(Debug, Default)]
pub struct Providers {
    /// Whether the first login of somebody makes their account.
    pub create_accounts: bool,
    /// The longest time for one check.
    pub timeout: Duration,
    /// `OAUTHBEARER`.
    pub oauth: Option<Oauth>,
    /// The directory for `PLAIN`.
    pub ldap: Option<Ldap>,
}

/// A token introspection endpoint.
#[derive(Debug)]
pub struct Oauth {
    url: Url,
    tls: Arc<rustls::ClientConfig>,
    config: OauthConfig,
}

/// A directory.
#[derive(Debug)]
pub struct Ldap {
    host: String,
    port: u16,
    tls: Arc<rustls::ClientConfig>,
    bind_dn: String,
}

/// The TLS configuration for a service: its certificate has to be from one of
/// the authorities in `ca_file`, or without one, from a public authority.
fn tls_config(ca_file: Option<&Path>) -> Result<Arc<rustls::ClientConfig>, String> {
    let Some(path) = ca_file else {
        return crate::netclient::client_config().map_err(|e| e.to_string());
    };
    let pem = std::fs::read(path).map_err(|e| format!("ca_file {}: {e}", path.display()))?;
    crate::netclient::client_config_trusting(&pem)
        .map_err(|e| format!("ca_file {}: {e}", path.display()))
}

impl Providers {
    /// Check the settings and read the certificate files they name.
    ///
    /// # Errors
    ///
    /// Says what is wrong with them.
    pub fn new(config: &ExternalAuthConfig) -> Result<Self, String> {
        if !(1..=60).contains(&config.timeout_secs) {
            return Err("timeout_secs must be 1 to 60".to_owned());
        }
        Ok(Self {
            create_accounts: config.create_accounts,
            timeout: Duration::from_secs(config.timeout_secs),
            oauth: config
                .oauth
                .as_ref()
                .map(Oauth::new)
                .transpose()
                .map_err(|e| format!("oauth: {e}"))?,
            ldap: config
                .ldap
                .as_ref()
                .map(Ldap::new)
                .transpose()
                .map_err(|e| format!("ldap: {e}"))?,
        })
    }
}

impl Oauth {
    fn new(config: &OauthConfig) -> Result<Self, String> {
        let url = Url::parse(&config.introspection_url).map_err(|e| e.to_string())?;
        if !url.tls {
            return Err("introspection_url must start with https://".to_owned());
        }
        // A blank one would be met by every token.
        let blank = |limit: &Option<String>| limit.as_ref().is_some_and(|l| l.trim().is_empty());
        if blank(&config.audience) || blank(&config.scope) {
            return Err(
                "audience and scope must not be empty; leave out what you do not use".to_owned(),
            );
        }
        if config.audience.is_none() && config.scope.is_none() {
            return Err(
                "set `audience` or `scope`: otherwise a token that somebody gave to any other \
                 application of the provider would log in here"
                    .to_owned(),
            );
        }
        if config.client_id.is_empty() || config.claim.is_empty() {
            return Err("client_id and claim must not be empty".to_owned());
        }
        Ok(Self {
            url,
            tls: tls_config(config.ca_file.as_deref())?,
            config: config.clone(),
        })
    }

    /// The scope a token needs, for the message to a client without one.
    #[must_use]
    pub fn scope(&self) -> Option<&str> {
        self.config.scope.as_deref()
    }

    /// Ask the provider about `token`: the account name in it.
    async fn check(&self, token: &str, timeout: Duration) -> Result<String, Refusal> {
        use base64::Engine as _;
        let secret = std::env::var(&self.config.client_secret_env).map_err(|_| {
            unavailable(format!(
                "${} (client_secret_env) is not set",
                self.config.client_secret_env
            ))
        })?;
        let encode = crate::httpd::percent_encode;
        // RFC 6749, 2.3.1: both are encoded like the fields of a form.
        let client = base64::engine::general_purpose::STANDARD.encode(format!(
            "{}:{}",
            encode(&self.config.client_id),
            encode(&secret)
        ));
        let body = format!("token={}&token_type_hint=access_token", encode(token));
        let answer = crate::netclient::request_with(
            &self.tls,
            "POST",
            &self.url,
            &[
                ("Authorization", &format!("Basic {client}")),
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Accept", "application/json"),
            ],
            Some(body.as_bytes()),
            Limits {
                timeout,
                max_body: MAX_ANSWER,
            },
        )
        .await
        .map_err(unavailable)?;
        if answer.status != 200 {
            return Err(unavailable(format!(
                "the provider answered with HTTP status {}",
                answer.status
            )));
        }
        let answer: serde_json::Value = serde_json::from_slice(&answer.body)
            .map_err(|_| unavailable("the provider did not answer with JSON"))?;
        self.read(&answer, crate::state::now_millis() / 1000)
    }

    /// What the provider's answer says at `now` (Unix time).
    fn read(&self, answer: &serde_json::Value, now: u64) -> Result<String, Refusal> {
        match answer.get("active").and_then(serde_json::Value::as_bool) {
            Some(true) => {}
            Some(false) => return Err(Refusal::Denied("the token is not valid")),
            None => return Err(unavailable("the provider's answer has no `active`")),
        }
        #[allow(clippy::cast_precision_loss)]
        let now = now as f64;
        let time = |key: &str| answer.get(key).and_then(serde_json::Value::as_f64);
        if time("exp").is_some_and(|exp| exp <= now) {
            return Err(Refusal::Denied("the token has expired"));
        }
        // (A minute for clocks that differ.)
        if time("nbf").is_some_and(|nbf| nbf > now + 60.0) {
            return Err(Refusal::Denied("the token is not valid yet"));
        }
        if let Some(wanted) = &self.config.audience {
            let found = match answer.get("aud") {
                Some(serde_json::Value::String(one)) => one == wanted,
                Some(serde_json::Value::Array(all)) => {
                    all.iter().any(|one| one.as_str() == Some(wanted))
                }
                _ => false,
            };
            if !found {
                return Err(Refusal::Denied("the token is for another audience"));
            }
        }
        if let Some(wanted) = &self.config.scope {
            let scopes = answer.get("scope").and_then(serde_json::Value::as_str);
            let scopes: Vec<&str> = scopes.unwrap_or_default().split(' ').collect();
            if !wanted.split_whitespace().all(|one| scopes.contains(&one)) {
                return Err(Refusal::Denied("the token does not have the scope"));
            }
        }
        answer
            .get(&self.config.claim)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                unavailable(format!(
                    "the provider's answer has no text `{}`",
                    self.config.claim
                ))
            })
    }
}

/// `name` as part of a distinguished name (RFC 4514).
fn escape_dn(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, c) in name.char_indices() {
        let last = i + c.len_utf8() == name.len();
        let special = matches!(c, ',' | '+' | '"' | '\\' | '<' | '>' | ';' | '=')
            || (i == 0 && matches!(c, '#' | ' '))
            || (last && c == ' ');
        if special {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

impl Ldap {
    fn new(config: &LdapConfig) -> Result<Self, String> {
        let rest = config
            .url
            .strip_prefix("ldaps://")
            .ok_or("url must start with ldaps:// (without TLS, everybody on the way could read the passwords)")?;
        let authority = rest.trim_end_matches('/');
        let url = Url::parse(&format!("https://{authority}")).map_err(|e| e.to_string())?;
        if url.path != "/" {
            return Err("url must have a host and a port only".to_owned());
        }
        // (`Url` fills in the port of https.)
        let port = if url.port == 443 && !authority.ends_with(":443") {
            636
        } else {
            url.port
        };
        if config.bind_dn.matches("{user}").count() != 1 {
            return Err("bind_dn must have {user} in it, once".to_owned());
        }
        Ok(Self {
            host: url.host,
            port,
            tls: tls_config(config.ca_file.as_deref())?,
            bind_dn: config.bind_dn.clone(),
        })
    }

    /// The name to bind as for `user`, or `None` if that cannot be written.
    fn name_of(&self, user: &str) -> Option<String> {
        // A distinguished name has attributes; Active Directory also takes
        // `user@domain`, where nothing can be escaped.
        let written = if self.bind_dn.contains('=') {
            escape_dn(user)
        } else {
            user.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                .then(|| user.to_owned())?
        };
        Some(self.bind_dn.replace("{user}", &written))
    }

    /// Whether the directory lets `user` in with `password`.
    async fn check(&self, user: &str, password: &str) -> Result<(), Refusal> {
        // A bind with a name and no password is an anonymous one, which
        // *succeeds* (RFC 4513, 5.1.2).
        if password.is_empty() {
            return Err(Refusal::Denied("the password is empty"));
        }
        let name = self
            .name_of(user)
            .ok_or(Refusal::Denied("no name for the directory"))?;
        let tcp = tokio::net::TcpStream::connect((self.host.as_str(), self.port))
            .await
            .map_err(unavailable)?;
        let stream = crate::netclient::connect_tls_with(&self.tls, &self.host, tcp)
            .await
            .map_err(unavailable)?;
        bind(stream, &name, password).await
    }
}

/// One element in the encoding of LDAP (BER).
fn ber(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match u8::try_from(content.len()) {
        Ok(len) if len < 0x80 => out.push(len),
        _ => {
            let len = content.len().to_be_bytes();
            let digits = &len[len.iter().take_while(|b| **b == 0).count()..];
            out.push(0x80 | u8::try_from(digits.len()).unwrap_or(0x7f));
            out.extend_from_slice(digits);
        }
    }
    out.extend_from_slice(content);
    out
}

/// The first element of `data`: its tag, its content, and what follows it.
/// `Ok(None)` if there is more to come.
#[allow(clippy::type_complexity)]
fn read_ber(data: &[u8]) -> Result<Option<(u8, &[u8], &[u8])>, Refusal> {
    let bad = || unavailable("the directory sent something that is not LDAP");
    let [tag, first, rest @ ..] = data else {
        return Ok(None);
    };
    let (len, rest) = if *first < 0x80 {
        (usize::from(*first), rest)
    } else {
        let digits = usize::from(*first & 0x7f);
        if !(1..=4).contains(&digits) {
            return Err(bad());
        }
        if rest.len() < digits {
            return Ok(None);
        }
        let (len, rest) = rest.split_at(digits);
        let len = len.iter().fold(0usize, |n, b| n << 8 | usize::from(*b));
        (len, rest)
    };
    if len > MAX_ANSWER {
        return Err(bad());
    }
    if rest.len() < len {
        return Ok(None);
    }
    let (content, after) = rest.split_at(len);
    Ok(Some((*tag, content, after)))
}

/// A simple bind as `name` over `stream`.
async fn bind<S>(mut stream: S, name: &str, password: &str) -> Result<(), Refusal>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    const INTEGER: u8 = 0x02;
    const OCTETS: u8 = 0x04;
    const ENUMERATED: u8 = 0x0a;
    const SEQUENCE: u8 = 0x30;
    const BIND_REQUEST: u8 = 0x60;
    const BIND_RESPONSE: u8 = 0x61;
    const SIMPLE: u8 = 0x80;
    /// Message 2: an unbind.
    const UNBIND: &[u8] = &[SEQUENCE, 5, INTEGER, 1, 2, 0x42, 0];

    let request = [
        ber(INTEGER, &[3]),
        ber(OCTETS, name.as_bytes()),
        ber(SIMPLE, password.as_bytes()),
    ]
    .concat();
    let message = [ber(INTEGER, &[1]), ber(BIND_REQUEST, &request)].concat();
    stream
        .write_all(&ber(SEQUENCE, &message))
        .await
        .map_err(unavailable)?;
    stream.flush().await.map_err(unavailable)?;

    let mut answer = Vec::new();
    let mut chunk = [0u8; 4096];
    let message = loop {
        if let Some((tag, content, _)) = read_ber(&answer)? {
            if tag != SEQUENCE {
                return Err(unavailable("the directory sent something that is not LDAP"));
            }
            break content;
        }
        let n = stream.read(&mut chunk).await.map_err(unavailable)?;
        if n == 0 {
            return Err(unavailable("the directory closed the connection"));
        }
        answer.extend_from_slice(&chunk[..n]);
    };
    let field = |data| read_ber(data)?.ok_or_else(|| unavailable("a cut-off answer"));
    let (tag, id, rest) = field(message)?;
    if (tag, id) != (INTEGER, &[1][..]) {
        // Message 0 is the notice that the directory hangs up.
        return Err(unavailable("the directory did not answer the bind"));
    }
    let (tag, response, _) = field(rest)?;
    if tag != BIND_RESPONSE {
        return Err(unavailable("the directory did not answer the bind"));
    }
    let (tag, code, _) = field(response)?;
    let &[code] = code else {
        return Err(unavailable("the directory's answer has no result"));
    };
    if tag != ENUMERATED {
        return Err(unavailable("the directory's answer has no result"));
    }
    let _ = stream.write_all(UNBIND).await;
    let _ = stream.shutdown().await;
    match code {
        0 => Ok(()),
        // invalidCredentials; and no such entry, a name that is none, no
        // password set, no rights, not willing (a disabled account).
        49 | 19 | 32 | 34 | 48 | 50 | 53 => Err(Refusal::Denied("the directory says no")),
        other => Err(unavailable(format!(
            "the directory answered with result code {other}"
        ))),
    }
}

/// What is to be checked.
pub enum Secret {
    /// An access token.
    Token(String),
    /// A name and a password for the directory.
    Password { user: String, password: String },
}

// (Without the secret.)
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret({})", self.service())
    }
}

impl Secret {
    /// The service that checks it, for the log.
    #[must_use]
    pub fn service(&self) -> &'static str {
        match self {
            Secret::Token(_) => "oauth",
            Secret::Password { .. } => "ldap",
        }
    }
}

/// The services in use, replaced by a `REHASH`.
pub struct ExternalAuth {
    providers: RwLock<Arc<Providers>>,
    running: tokio::sync::Semaphore,
}

impl std::fmt::Debug for ExternalAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalAuth").finish_non_exhaustive()
    }
}

impl Default for ExternalAuth {
    fn default() -> Self {
        Self {
            providers: RwLock::default(),
            running: tokio::sync::Semaphore::new(MAX_CHECKS),
        }
    }
}

impl ExternalAuth {
    /// Use these from now on.
    pub fn set(&self, providers: Providers) {
        *self.providers.write() = Arc::new(providers);
    }

    /// Those in use now.
    #[must_use]
    pub fn providers(&self) -> Arc<Providers> {
        self.providers.read().clone()
    }

    /// Ask the service. Returns the name of the account it vouches for.
    ///
    /// # Errors
    ///
    /// See [`Refusal`].
    pub async fn check(&self, secret: &Secret) -> Result<String, Refusal> {
        let Ok(_running) = self.running.try_acquire() else {
            return Err(unavailable("too many logins are being checked"));
        };
        let providers = self.providers();
        let asked = async {
            match secret {
                Secret::Token(token) => {
                    let oauth = providers.oauth.as_ref();
                    let oauth = oauth.ok_or_else(|| unavailable("switched off"))?;
                    oauth.check(token, providers.timeout).await
                }
                Secret::Password { user, password } => {
                    let ldap = providers.ldap.as_ref();
                    let ldap = ldap.ok_or_else(|| unavailable("switched off"))?;
                    ldap.check(user, password).await?;
                    Ok(user.clone())
                }
            }
        };
        tokio::time::timeout(providers.timeout, asked)
            .await
            .unwrap_or_else(|_| Err(unavailable("no answer in time")))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::test_secret::pw;
    use serde_json::json;

    fn oauth(change: impl FnOnce(&mut OauthConfig)) -> Result<Oauth, String> {
        let mut config: OauthConfig = toml::from_str(
            "introspection_url = \"https://id.example.org/introspect\"\nclient_id = \"irc\"\n\
             client_secret_env = \"X\"\naudience = \"irc\"",
        )
        .unwrap();
        change(&mut config);
        Oauth::new(&config)
    }

    /// An empty limit would let in the tokens of every other application.
    #[test]
    fn a_blank_audience_or_scope_is_refused() {
        for blank in ["", " ", "\t "] {
            let blank = || Some(blank.to_owned());
            assert!(oauth(|c| c.audience = blank()).is_err());
            assert!(oauth(|c| c.scope = blank()).is_err());
            assert!(oauth(|c| (c.audience, c.scope) = (None, blank())).is_err());
        }
        // More than one space is no name of a scope either.
        let provider = oauth(|c| c.scope = Some(" chat  irc ".to_owned())).unwrap();
        let mut token = json!({"active": true, "aud": "irc", "scope": "irc chat",
            "preferred_username": "alice"});
        assert_eq!(provider.read(&token, 0).ok().as_deref(), Some("alice"));
        token["scope"] = json!("irc");
        assert!(provider.read(&token, 0).is_err());
    }

    #[test]
    fn only_a_token_for_us_counts() {
        let provider = oauth(|c| c.scope = Some("chat".to_owned())).unwrap();
        let good = json!({"active": true, "aud": ["web", "irc"], "scope": "openid chat",
            "exp": 1000, "preferred_username": "alice"});
        assert_eq!(provider.read(&good, 999).unwrap(), "alice");
        for (key, value, why) in [
            ("active", json!(false), "not valid"),
            ("aud", json!("web"), "audience"),
            ("aud", json!(null), "audience"),
            ("scope", json!("openid chatter"), "scope"),
            ("scope", json!(null), "scope"),
            ("exp", json!(999), "expired"),
            ("nbf", json!(2000), "yet"),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            let refused = provider.read(&bad, 999).unwrap_err();
            assert!(
                matches!(refused, Refusal::Denied(text) if text.contains(why)),
                "{key}: {refused:?}"
            );
        }
        for key in ["active", "preferred_username"] {
            let mut odd = good.clone();
            odd[key] = json!(7);
            let refused = provider.read(&odd, 999).unwrap_err();
            assert!(matches!(refused, Refusal::Unavailable(_)), "{refused:?}");
        }
    }

    #[test]
    fn settings_that_are_not_safe_are_refused() {
        let refused = |change: fn(&mut OauthConfig)| oauth(change).err().unwrap();
        assert!(refused(|c| c.audience = None).contains("audience"));
        assert!(refused(|c| c.introspection_url = "http://id.example".into()).contains("https"));
        let ldap = |url: &str, dn: &str| {
            Ldap::new(&LdapConfig {
                url: url.to_owned(),
                bind_dn: dn.to_owned(),
                ca_file: None,
            })
        };
        assert!(ldap("ldap://dir.example", "uid={user}").is_err());
        assert!(ldap("ldaps://dir.example", "uid=user").is_err());
        assert!(ldap("ldaps://dir.example/dc=x", "uid={user}").is_err());
        let one = |url: &str| ldap(url, "uid={user}").ok().map(|l| (l.host, l.port));
        assert_eq!(one("ldaps://a.b"), Some(("a.b".to_owned(), 636)));
        assert_eq!(one("ldaps://a.b:443/"), Some(("a.b".to_owned(), 443)));
        assert_eq!(one("ldaps://[::1]:7"), Some(("::1".to_owned(), 7)));
    }

    #[test]
    fn a_name_stays_one_value_in_the_directory() {
        let named = |dn: &str, user: &str| {
            Ldap::new(&LdapConfig {
                url: "ldaps://dir.example".to_owned(),
                bind_dn: dn.to_owned(),
                ca_file: None,
            })
            .unwrap()
            .name_of(user)
        };
        let dn = |user: &str| named("uid={user},dc=x", user).unwrap();
        assert_eq!(dn("alice"), "uid=alice,dc=x");
        assert_eq!(dn("a,cn=admin"), "uid=a\\,cn\\=admin,dc=x");
        assert_eq!(dn("#a\\ "), "uid=\\#a\\\\\\ ,dc=x");
        assert_eq!(
            named("{user}@corp.example", "a.b-c").as_deref(),
            Some("a.b-c@corp.example")
        );
        for bad in ["a@b", "a b", "CORP\\a", "ä"] {
            assert_eq!(named("{user}@corp.example", bad), None, "{bad}");
        }
    }

    /// Bind against a directory that sends `answer` and hangs up.
    async fn bound(answer: Vec<u8>) -> (Result<(), Refusal>, Vec<u8>) {
        let (ours, mut theirs) = tokio::io::duplex(4096);
        let directory = tokio::spawn(async move {
            let mut request = vec![0; 4096];
            let n = theirs.read(&mut request).await.unwrap();
            request.truncate(n);
            // In pieces, as a network may deliver it.
            for piece in answer.chunks(3) {
                let _ = theirs.write_all(piece).await;
                tokio::task::yield_now().await;
            }
            request
        });
        let result = bind(ours, "uid=a", pw("secret")).await;
        (result, directory.await.unwrap())
    }

    fn answer(id: u8, tag: u8, code: u8) -> Vec<u8> {
        let result = [ber(0x0a, &[code]), ber(4, b""), ber(4, &[b'x'; 200])].concat();
        ber(0x30, &[ber(2, &[id]), ber(tag, &result)].concat())
    }

    #[tokio::test]
    async fn the_directory_s_answer_decides() {
        let (result, request) = bound(answer(1, 0x61, 0)).await;
        assert_eq!(result, Ok(()));
        let password = pw("secret");
        let len = u8::try_from(password.len()).unwrap();
        let mut wanted = vec![0x02, 1, 3, 0x04, 5];
        wanted.extend(b"uid=a");
        wanted.extend([0x80, len]);
        wanted.extend(password.as_bytes());
        assert!(request.ends_with(&wanted));

        assert!(matches!(
            bound(answer(1, 0x61, 49)).await.0,
            Err(Refusal::Denied(_))
        ));
        let mut endless = answer(1, 0x61, 0);
        endless.truncate(20);
        for odd in [
            answer(1, 0x61, 52), // unavailable
            answer(0, 0x78, 0),  // the notice of disconnection
            answer(2, 0x61, 0),
            answer(1, 0x65, 0),
            endless,
            b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec(),
            vec![0x30, 0x80],
            vec![0x30, 0x84, 0xff, 0xff, 0xff, 0xff],
            vec![0x30, 0],
            Vec::new(),
        ] {
            let refused = bound(odd.clone()).await.0;
            assert!(matches!(refused, Err(Refusal::Unavailable(_))), "{odd:?}");
        }
    }

    #[test]
    fn long_elements_are_written_and_read() {
        for len in [0, 1, 127, 128, 255, 256, 70_000] {
            let content = vec![7u8; len];
            let mut data = ber(4, &content);
            data.push(9);
            let (tag, read, after) = read_ber(&data).unwrap().unwrap();
            assert_eq!((tag, read.len(), after), (4, len, &[9u8][..]));
            assert!(read_ber(&data[..data.len() - 2]).unwrap().is_none() || len == 0);
        }
    }
}
