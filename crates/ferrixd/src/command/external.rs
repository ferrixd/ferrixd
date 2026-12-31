//! Logins that a central service checks ([`crate::external`]): SASL
//! `OAUTHBEARER` (RFC 7628), and `PLAIN` for accounts without a password here.

use super::*;
use crate::external::{Refusal, Secret};

/// A login that waits for the service's answer. The connection's task asks
/// for it ([`Session::take_external_check`]) after the command.
pub(crate) struct ExternalCheck {
    secret: Secret,
    /// The account the client named besides the token, if any.
    authzid: Option<String>,
    /// Its place in the source's failure window. If the connection ends
    /// while the service is asked, it stays there: it counts as a failure.
    slot: Option<crate::authlimit::Reservation>,
}

impl std::fmt::Debug for ExternalCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let service = self.secret.service();
        write!(f, "ExternalCheck({service})")
    }
}

impl ExternalCheck {
    /// Ask the service. Boxed: TLS and HTTP need several kilobytes, which
    /// would otherwise be part of the task of every connection, for as long
    /// as it lasts.
    pub(crate) fn run<'a>(
        &'a self,
        server: &'a state::Server,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<String, Refusal>> + Send + 'a>> {
        Box::pin(server.external.check(&self.secret))
    }
}

/// The authorization identity and the token in the client's message of
/// `OAUTHBEARER` (RFC 7628, 3.1): `n,a=<name>,^Aauth=Bearer <token>^A^A`.
fn decode_bearer(data: &[u8]) -> Option<(Option<String>, String)> {
    let text = std::str::from_utf8(data).ok()?;
    let (header, rest) = text.split_once('\x01')?;
    let mut header = header.split(',');
    if !matches!(header.next()?, "n" | "y") {
        return None;
    }
    let authzid = match header.next()? {
        "" => None,
        name => Some(
            name.strip_prefix("a=")?
                .replace("=2C", ",")
                .replace("=3D", "="),
        ),
    };
    if header.next() != Some("") || header.next().is_some() {
        return None;
    }
    let auth = rest
        .strip_suffix("\x01\x01")?
        .split('\x01')
        .find_map(|pair| pair.strip_prefix("auth="))?;
    let (scheme, token) = auth.split_once(' ')?;
    let token = token.trim_matches(' ');
    // (RFC 6750: `b64token`.)
    let written = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b));
    (scheme.eq_ignore_ascii_case("bearer") && written).then(|| (authzid, token.to_owned()))
}

/// Whether an account of the central login can be called that. A directory
/// compares names more loosely than IRC (`ａlice` is `alice`), so only ASCII is
/// taken: one person, one account.
pub(crate) fn external_name(name: &str) -> bool {
    name.is_ascii() && casemap::is_valid_nick(name)
}

impl Session {
    /// A payload of `OAUTHBEARER` has arrived.
    pub(super) fn bearer_step(&mut self, data: &[u8]) {
        if std::mem::take(&mut self.sasl.bearer_refused) {
            // The client has read why: now it is told with a numeric.
            self.sasl.reset();
            self.numeric(ERR_SASLFAIL, &[], Some("SASL authentication failed"));
            return;
        }
        let Some((authzid, token)) = decode_bearer(data) else {
            return self.auth_failed();
        };
        self.external_check = Some(ExternalCheck {
            secret: Secret::Token(token),
            authzid,
            slot: self.auth_slot.take(),
        });
    }

    /// Whether the directory is asked about the account `name`: one that
    /// belongs to the central login, or that there is not.
    pub(super) fn asks_directory(&self, name: &str) -> bool {
        let accounts = &self.server.accounts;
        self.server.external.providers().ldap.is_some()
            && (!accounts.exists(name) || accounts.external_account(name).is_some())
    }

    /// Have the directory check a password.
    pub(super) fn ask_directory(&mut self, user: String, password: String) {
        // Neither a name that no account can have nor a login token of ours
        // is any of the directory's business.
        if !external_name(&user) || password.starts_with(crate::account::LOGIN_TOKEN_PREFIX) {
            return self.auth_failed();
        }
        self.external_check = Some(ExternalCheck {
            secret: Secret::Password { user, password },
            authzid: None,
            slot: self.auth_slot.take(),
        });
    }

    /// The login the last command began, if a service has to be asked.
    pub(crate) fn take_external_check(&mut self) -> Option<ExternalCheck> {
        self.external_check.take()
    }

    /// The service has answered.
    pub(crate) fn finish_external(
        &mut self,
        check: ExternalCheck,
        answer: Result<String, Refusal>,
    ) {
        let service = check.secret.service();
        self.auth_slot = check.slot;
        match answer {
            Ok(name) => self.log_in_external(service, &name, check.authzid.as_deref()),
            Err(Refusal::Denied(why)) => {
                tracing::debug!(event = "external.denied", %service, peer = %self.peer, %why, "login refused");
                if service == "oauth" {
                    self.bearer_refused();
                } else {
                    self.auth_failed();
                }
            }
            Err(Refusal::Unavailable(err)) => {
                tracing::warn!(event = "external.unavailable", %service, %err, "a login could not be checked");
                self.sasl.reset();
                self.numeric(
                    ERR_SASLFAIL,
                    &[],
                    Some("The login service is not available, try again later"),
                );
            }
        }
        if let Some(slot) = self.auth_slot.take() {
            self.server.auth_throttle.release(slot);
        }
    }

    /// The token was not good: say so as RFC 7628 (3.2.2) wants it. The
    /// client answers with an empty message, and then gets the numeric.
    fn bearer_refused(&mut self) {
        self.note_auth_failure();
        if self.quit.is_some() {
            self.sasl.reset();
            self.numeric(ERR_SASLFAIL, &[], Some("SASL authentication failed"));
            return;
        }
        let mut why = serde_json::json!({ "status": "invalid_token" });
        let providers = self.server.external.providers();
        if let Some(scope) = providers.oauth.as_ref().and_then(|o| o.scope()) {
            why["scope"] = scope.into();
        }
        for chunk in sasl::server_chunks(why.to_string().as_bytes()) {
            self.send(Line::bare().command("AUTHENTICATE").param(&chunk));
        }
        self.sasl.bearer_refused = true;
    }

    /// A service vouches that this is `name`: log in to the account.
    fn log_in_external(&mut self, service: &'static str, name: &str, authzid: Option<&str>) {
        self.sasl.reset();
        let server = self.server.clone();
        let accounts = &server.accounts;
        let refuse = |this: &mut Self, why: &str| {
            tracing::info!(event = "external.no_account", %service, account = %name.escape_debug(), peer = %this.peer, %why, "a central login has no account here");
            this.numeric(ERR_SASLFAIL, &[], Some(why));
        };
        if !external_name(name) || self.is_reserved_nick(name) {
            return refuse(
                self,
                "Your name there cannot be the name of an account here",
            );
        }
        // Somebody who asks to be another one than they are.
        if authzid.is_some_and(|asked| server.fold(asked) != server.fold(name)) {
            return refuse(self, "The token belongs to another account");
        }
        if !accounts.exists(name) {
            if !server.external.providers().create_accounts {
                return refuse(self, "There is no account for you here; ask an operator");
            }
            if accounts.register_external(name).is_ok() {
                self.login_began = server.config_removals();
                server.sync_account(name);
                tracing::info!(event = "account.registered", peer = %self.peer, account = %name, verified = true, %service, "account of a central login created");
            }
        }
        // An account that has a password or other keys here is somebody's
        // already, who need not be this person.
        let Some((account, key)) = accounts.external_account(name) else {
            return refuse(
                self,
                "The account of this name does not belong to the central login; ask an operator",
            );
        };
        // With `casemapping = "rfc1459"`, `a[b` and `a{b` are one name here, but
        // two people there.
        if !name.eq_ignore_ascii_case(&account) {
            return refuse(self, "The account of this name belongs to somebody else");
        }
        self.sasl_success(&account, key, || {
            accounts
                .external_account(&account)
                .is_some_and(|(_, now)| now == key)
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::decode_bearer;

    #[test]
    fn bearer_messages_are_read() {
        let read = |text: &str| decode_bearer(text.as_bytes());
        let (name, token) = read(
            "n,a=user@example.com,\x01host=irc\x01port=6697\x01auth=Bearer vF9.d~f/+=\x01\x01",
        )
        .unwrap();
        assert_eq!(name.as_deref(), Some("user@example.com"));
        assert_eq!(token, "vF9.d~f/+=");
        assert_eq!(read("y,,\x01auth=bearer x\x01\x01").unwrap().0, None);
        assert_eq!(
            read("n,a=a=2Cb=3D,\x01auth=Bearer x\x01\x01").unwrap().0,
            Some("a,b=".to_owned())
        );
        for bad in [
            "",
            "\x01",
            "n,,\x01\x01",
            "n,,\x01auth=Bearer \x01\x01",
            "n,,\x01auth=Basic x\x01\x01",
            "n,,\x01auth=Bearer x\x01",
            "n,,\x01auth=Bearer x&y=z\x01\x01",
            "n,,\x01auth=Bearer x\r\ny\x01\x01",
            "p=tls-unique,,\x01auth=Bearer x\x01\x01",
            "n,alice,\x01auth=Bearer x\x01\x01",
            "n,,extra\x01auth=Bearer x\x01\x01",
        ] {
            assert_eq!(read(bad), None, "{bad:?}");
        }
    }
}
