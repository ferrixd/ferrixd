//! Account registration and self-service: `REGISTER` (with optional e-mail
//! verification), `VERIFY`, and the `ACCOUNT` command.
//!
//! Only *self-managed* accounts (created with `REGISTER`) can be changed from
//! IRC; config-seeded accounts stay read-only (`ACCOUNT_READONLY`). Every
//! change is persisted and synced to linked servers (`SACCT`), so it takes
//! effect network-wide. Operators manage other accounts with `ACCOUNT SET`.

use super::*;
use crate::account::{AccountRecord, MAX_FINGERPRINTS, PendingVerification};
use crate::verify::{self, CodeMessage};

/// Failed `VERIFY` attempts a connection may make before it is refused.
const MAX_VERIFY_FAILURES: u8 = 5;

/// Wrong current passwords a connection may give `ACCOUNT PASSWORD|DROP`.
const MAX_PASSWORD_FAILURES: u8 = 5;

impl Session {
    /// `REGISTER <account|*> <email|*> <password>` (draft/account-registration).
    pub(super) fn register_account(&mut self, params: &[&str]) {
        let (Some(&account), Some(&email), Some(&password)) =
            (params.first(), params.get(1), params.get(2))
        else {
            self.fail("REGISTER", "NEED_MORE_PARAMS", &[], "Not enough parameters");
            return;
        };
        if !self.registered && !self.server.registration.config().before_connect {
            self.fail(
                "REGISTER",
                "COMPLETE_CONNECTION_REQUIRED",
                &[account],
                "Finish connecting before registering an account",
            );
            return;
        }
        if !self.server.registration_open() {
            self.fail(
                "REGISTER",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "Account registration is closed",
            );
            return;
        }
        if self.own_account().is_some() {
            self.fail(
                "REGISTER",
                "ALREADY_AUTHENTICATED",
                &[account],
                "You are already logged in",
            );
            return;
        }
        let name = if account == "*" {
            let nick = self.entry.nick();
            match &self.attempted_nick {
                Some(attempted) if nick.is_empty() || nick == "*" => attempted.clone(),
                _ => nick,
            }
        } else {
            account.to_owned()
        };
        if !casemap::is_valid_nick(&name) {
            self.fail(
                "REGISTER",
                "BAD_ACCOUNT_NAME",
                &[&name],
                "Invalid account name",
            );
            return;
        }
        if !self.password_acceptable("REGISTER", &name, password) {
            return;
        }
        let email = (email != "*").then(|| email.to_owned());
        let policy = self.server.registration.config();
        let verifying = self.server.registration.email_required();
        match &email {
            Some(addr) if !verify::plausible_email(addr) => {
                self.fail(
                    "REGISTER",
                    "INVALID_EMAIL",
                    &[&name],
                    "Invalid e-mail address",
                );
                return;
            }
            None if verifying => {
                self.fail(
                    "REGISTER",
                    "INVALID_EMAIL",
                    &[&name],
                    "An e-mail address is required",
                );
                return;
            }
            _ => {}
        }
        // No land grabs: a name someone else is using as their nick right now
        // is taken, account or not.
        let held_by_other = self
            .server
            .find_client(&self.server.fold(&name))
            .is_some_and(|holder| holder.id != self.entry.id);
        if self.server.accounts.exists(&name) || held_by_other {
            self.fail(
                "REGISTER",
                "ACCOUNT_EXISTS",
                &[&name],
                "Account already exists",
            );
            return;
        }
        let reservation = match self.server.registration.reserve(self.peer.ip()) {
            Ok(reservation) => reservation,
            Err(refusal) => {
                self.fail(
                    "REGISTER",
                    "TEMPORARILY_UNAVAILABLE",
                    &[&name],
                    match refusal {
                        verify::Refusal::Quota => {
                            "Too many registrations from your address; try again later"
                        }
                        verify::Refusal::Busy => {
                            "The server is taking too many registrations; try again later"
                        }
                    },
                );
                return;
            }
        };

        let code = if verifying {
            match verify::new_code(policy.code_length) {
                Ok(code) => Some(code),
                Err(_) => {
                    self.fail(
                        "REGISTER",
                        "TEMPORARILY_UNAVAILABLE",
                        &[&name],
                        "Registration failed",
                    );
                    return;
                }
            }
        } else {
            None
        };
        let ttl_ms = policy.code_ttl_secs.saturating_mul(1000);
        // Argon2 + SCRAM derivation: off the async worker and through the
        // same bounded gate as password checks. The code's lifetime starts
        // once the registration is committed (`register` moves it past the
        // derivation), not while the request waits for a slot.
        let accounts = &self.server.accounts;
        let registered = crate::authlimit::blocking(|| {
            let pending = code.as_ref().map(|code| PendingVerification {
                code_hash: verify::hash_code(code),
                expires_ms: state::now_millis().saturating_add(ttl_ms),
                new_email: None,
            });
            accounts.register(&name, password, email.clone(), pending)
        });
        if registered.is_err() {
            // Too busy to try: not a registration, so it costs no quota.
            self.server.registration.refund(self.peer.ip(), reservation);
            self.fail(
                "REGISTER",
                "TEMPORARILY_UNAVAILABLE",
                &[&name],
                "The server is busy, try again shortly",
            );
            return;
        }
        let Ok(Ok(key)) = registered else {
            self.fail(
                "REGISTER",
                "TEMPORARILY_UNAVAILABLE",
                &[&name],
                "Registration failed",
            );
            return;
        };
        // Persist and announce to the network (an unverified account is
        // synced too, so VERIFY works on any server).
        self.server.sync_account(&name);
        tracing::info!(
            event = "account.registered",
            peer = %self.peer,
            account = %name,
            verified = code.is_none(),
            "account registered"
        );

        match (code, email) {
            (Some(code), Some(email)) => {
                self.send(
                    Line::server(self.server_name())
                        .command("REGISTER")
                        .param("VERIFICATION_REQUIRED")
                        .param(&name)
                        .trailing(&format!(
                            "Account created; a verification code was sent to {email}"
                        )),
                );
                self.spawn_code_delivery(&name, &email, code, Some(key));
            }
            _ => {
                if !self.log_in_registered("REGISTER", &name, key) {
                    return;
                }
                self.send(
                    Line::server(self.server_name())
                        .command("REGISTER")
                        .param("SUCCESS")
                        .param(&name)
                        .trailing("Account registered and logged in"),
                );
            }
        }
    }

    /// Send `code` to `email` in the background. If delivery fails the user
    /// is told; a fresh registration (`registered`: which account it is) is then rolled back
    /// so the name is free again. (Not with `FAIL REGISTER`: clients count the answers to it.)
    fn spawn_code_delivery(
        &self,
        account: &str,
        email: &str,
        code: String,
        registered: Option<crate::account::AccountKey>,
    ) {
        let server = self.server.clone();
        // The user may have other devices: the answer is for this one.
        let (entry, conn) = (self.entry.clone(), self.conn.clone());
        let policy = server.registration.config();
        let message = CodeMessage {
            network: server.info.network.clone(),
            server: server.info.name.clone(),
            purpose: verify::Purpose::Verify,
            account: account.to_owned(),
            email: email.to_owned(),
            code,
        };
        let running = self.deliveries.clone();
        tokio::spawn(async move {
            if let Err(err) = verify::deliver(&policy, &message).await {
                tracing::warn!(
                    event = "account.verification_failed",
                    account = %message.account,
                    %err,
                    "verification code delivery failed"
                );
                let mut verified = false;
                if let Some(key) = registered {
                    // Only that one, and not if its code came all the same.
                    let same = |r: &AccountRecord| r.key() == key;
                    server.drop_account_if(&message.account, |r| same(r) && !r.verified);
                    let now = server.accounts.record(&message.account);
                    verified = now.is_some_and(|r| same(&r) && r.verified);
                }
                if verified {
                    return;
                }
                let line = Line::server(&server.info.name);
                let line = if conn.own_caps().has(Cap::StandardReplies) {
                    line.command("FAIL")
                        .param("VERIFY")
                        .param("DELIVERY_FAILED")
                        .param(&message.account)
                } else {
                    line.command("NOTICE").param(&entry.nick())
                };
                let line = line.trailing(&format!(
                    "Could not send the verification code for {}; please try again later",
                    message.account
                ));
                conn.send_direct(line.build());
            }
            drop(running);
        });
    }

    /// `VERIFY <account> <code>` — complete a registration (and log in) or
    /// confirm an `ACCOUNT EMAIL` change.
    pub(super) fn cmd_verify(&mut self, params: &[&str]) {
        let (Some(&account), Some(&code)) = (params.first(), params.get(1)) else {
            self.fail("VERIFY", "NEED_MORE_PARAMS", &[], "Not enough parameters");
            return;
        };
        let refuse = |this: &mut Self| {
            this.fail(
                "VERIFY",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "Too many failed attempts",
            );
        };
        if self.verify_failures >= MAX_VERIFY_FAILURES {
            refuse(self);
            return;
        }
        let mut found = None;
        let checked = self.with_auth_slot(|this| {
            let record = this.server.accounts.record(account);
            let key = record.as_ref().map(crate::account::AccountRecord::key);
            let pending = record.and_then(|r| r.pending);
            let valid = pending.as_ref().is_some_and(|p| {
                p.expires_ms > state::now_millis() && verify::code_matches(code, &p.code_hash)
            });
            if valid {
                found = Some((key.unwrap_or_default(), pending));
            } else {
                this.verify_failures += 1;
                this.count_source_failure();
            }
        });
        if !checked {
            refuse(self);
            return;
        }
        let invalid = |this: &mut Self| {
            this.fail(
                "VERIFY",
                "INVALID_CODE",
                &[account],
                "Invalid or expired verification code",
            );
        };
        let Some((key, pending)) = found else {
            invalid(self);
            return;
        };
        #[cfg(test)]
        self.server.race_hook.call_outer("code");
        let new_email = pending.and_then(|p| p.new_email);
        let registration = new_email.is_none();
        // (The code was for the account that had the name then.)
        let verified = self.server.accounts.try_update_managed(account, |r| {
            if r.key() != key {
                return false;
            }
            r.verified = true;
            r.pending = None;
            if let Some(email) = new_email {
                r.email = Some(email);
            }
            true
        });
        if !verified {
            invalid(self);
            return;
        }
        let shown = self
            .server
            .accounts
            .info(account)
            .map_or_else(|| account.to_owned(), |i| i.display);
        self.server.sync_account(&shown);
        tracing::info!(event = "account.verified", account = %shown, "account verified");
        if registration && self.own_account().is_none() {
            if !self.log_in_registered("VERIFY", &shown, key) {
                return;
            }
            self.send(
                Line::server(self.server_name())
                    .command("VERIFY")
                    .param("SUCCESS")
                    .param(&shown)
                    .trailing("Account verified and logged in"),
            );
        } else {
            self.send(
                Line::server(self.server_name())
                    .command("VERIFY")
                    .param("SUCCESS")
                    .param(&shown)
                    .trailing("Verified"),
            );
        }
    }

    /// Whether `password` may become a password: long enough for the
    /// policy, and short enough to be checked. Refuses it if not.
    fn password_acceptable(&self, command: &str, account: &str, password: &str) -> bool {
        let min = self.server.registration.config().min_password_length;
        let problem = if password.chars().count() < min.max(1) {
            format!("The password must have at least {} characters", min.max(1))
        } else if password.len() > crate::cap::MAX_PASSWORD_LEN {
            format!(
                "The password must not be longer than {} bytes",
                crate::cap::MAX_PASSWORD_LEN
            )
        } else {
            return true;
        };
        self.fail(command, "WEAK_PASSWORD", &[account], &problem);
        false
    }

    /// `ACCOUNT RESET <account> [<code> <new password>]` — for whoever
    /// forgot the password: ask for a code at the account's e-mail address,
    /// then set a new password with it. Works before registration.
    pub(super) fn account_reset(&mut self, args: &[&str]) {
        let Some(&account) = args.first() else {
            self.fail(
                "ACCOUNT",
                "NEED_MORE_PARAMS",
                &["RESET"],
                "Usage: ACCOUNT RESET <account> [<code> <new password>]",
            );
            return;
        };
        if !self.server.registration.reset_offered() {
            self.fail(
                "ACCOUNT",
                "RESET_UNAVAILABLE",
                &["RESET"],
                "This server cannot reset passwords by e-mail; ask an operator",
            );
            return;
        }
        match args.get(1..).unwrap_or_default() {
            [] => self.request_password_reset(account),
            [_] => self.fail(
                "ACCOUNT",
                "NEED_MORE_PARAMS",
                &["RESET"],
                "Usage: ACCOUNT RESET <account> <code> <new password>",
            ),
            [code, new, ..] => self.reset_password(account, code, new),
        }
    }

    /// Send a reset code to the address of `account`. The answer is the
    /// same whether or not there is such an account or address.
    fn request_password_reset(&mut self, account: &str) {
        let source = self.auth_source();
        if self.server.registration.resets.ask(source).is_err() {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &["RESET"],
                "Too many requests from your address; try again later",
            );
            return;
        }
        let record = self.server.accounts.record(account);
        if let Some(record) = record.filter(|r| r.verified && r.external != Some(true))
            && let Some(email) = record.email.clone()
        {
            let policy = self.server.registration.config();
            let folded = self.server.fold(account);
            let code = verify::new_code(policy.code_length).ok().filter(|code| {
                self.server
                    .registration
                    .resets
                    .issue(&folded, record.key(), code)
            });
            if let Some(code) = code {
                tracing::info!(event = "account.reset_requested", account = %record.display, peer = %self.peer, "password reset code requested");
                let message = CodeMessage {
                    network: self.server.info.network.clone(),
                    server: self.server.info.name.clone(),
                    purpose: verify::Purpose::Reset,
                    account: record.display,
                    email,
                    code,
                };
                tokio::spawn(async move {
                    if let Err(err) = verify::deliver(&policy, &message).await {
                        tracing::warn!(event = "account.reset_failed", account = %message.account, %err, "password reset code delivery failed");
                    }
                });
            }
        }
        self.note(
            "ACCOUNT",
            "RESET_REQUESTED",
            &[account],
            "If this account has an e-mail address, a code was sent to it; \
             set the new password with ACCOUNT RESET <account> <code> <new password>",
        );
    }

    /// Set a new password with a reset code. Ends every session and token
    /// of the account.
    fn reset_password(&mut self, account: &str, code: &str, new: &str) {
        if !self.password_acceptable("ACCOUNT", account, new) {
            return;
        }
        let folded = self.server.fold(account);
        let source = self.auth_source();
        let mut valid = None;
        let checked = self.verify_failures < MAX_VERIFY_FAILURES
            && self.with_auth_slot(|this| {
                valid = this.server.registration.resets.check(&folded, code, source);
                if valid.is_none() {
                    this.verify_failures += 1;
                    this.count_source_failure();
                }
            });
        if !checked {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &["RESET"],
                "Too many failed attempts",
            );
            return;
        }
        let Some(key) = valid else {
            self.fail(
                "ACCOUNT",
                "INVALID_CODE",
                &[account],
                "Invalid or expired code",
            );
            return;
        };
        if self.account_set_password(account, new, &PasswordProof::Reset { key }) {
            self.server.registration.resets.spend(&folded);
            tracing::info!(event = "account.password_reset", account = %account, peer = %self.peer, "password reset by e-mail");
        }
    }

    /// Log this client out if its account was dropped or replaced and that is
    /// still the login it has (see [`state::ClientEntry::force_logout_if`]).
    pub(crate) fn apply_forced_logout(&mut self) {
        if !self.entry.take_forced_logout() {
            return;
        }
        self.account_key = None;
        self.unload_profile();
        self.announce_account(None);
        let (nick, user, host) = self.identity();
        self.numeric(
            RPL_LOGGEDOUT,
            &[&format!("{nick}!{user}@{host}")],
            Some("You are now logged out"),
        );
        self.leave_without_account();
    }

    /// Log in to an account of trusted services on a linked server, or out of
    /// it, if they asked for that.
    pub(crate) fn apply_services_login(&mut self) {
        let Some(account) = self.entry.take_services_login() else {
            return;
        };
        self.account_key = None;
        // This network keeps no profile for such an account: what the client
        // set as a guest stays.
        self.announce_account(account.as_deref());
        let (nick, user, host) = self.identity();
        let hostmask = format!("{nick}!{user}@{host}");
        match account {
            Some(account) => self.numeric(
                RPL_LOGGEDIN,
                &[&hostmask, &account],
                Some(&format!("You are now logged in as {account}")),
            ),
            None => {
                self.numeric(RPL_LOGGEDOUT, &[&hostmask], Some("You are now logged out"));
                self.leave_without_account();
            }
        }
    }

    /// `ACCOUNT <subcommand> …` — self-service account management.
    pub(super) fn cmd_account(&mut self, params: &[&str]) {
        let Some(&sub) = params.first() else {
            self.fail("ACCOUNT", "NEED_MORE_PARAMS", &[], "Not enough parameters");
            return;
        };
        let sub = sub.to_ascii_uppercase();
        if sub == "SET" {
            return self.account_set(&params[1..]);
        }
        if sub == "INFO" {
            return self.account_info(params.get(1).copied());
        }
        let Some(account) = self.own_account() else {
            self.fail(
                "ACCOUNT",
                "ACCOUNT_REQUIRED",
                &[&sub],
                self.needs_own_account("You must be logged in"),
            );
            return;
        };
        // An upload token is for a running session. Everything else would be
        // a way in that the central login does not know of.
        if sub != "TOKEN" && self.server.accounts.external_account(&account).is_some() {
            self.fail(
                "ACCOUNT",
                "ACCOUNT_READONLY",
                &[&account],
                "This account belongs to the central login; change it there",
            );
            return;
        }
        if sub == "LOGINTOKEN" {
            return self.account_login_token(&account, params.get(1..).unwrap_or_default());
        }
        if sub == "TOKEN"
            && params
                .get(1)
                .is_some_and(|a| a.eq_ignore_ascii_case("REVOKE"))
        {
            // Log out of the web endpoints: every token this registration of
            // the account holds ends (not those of a later one of the name).
            if let Some(key) = self.account_key {
                let server = &self.server;
                server
                    .web_tokens
                    .revoke_registration(&server.fold(&account), key, |a| server.fold(a));
            }
            self.note(
                "ACCOUNT",
                "TOKEN_REVOKED",
                &[&account],
                "All upload tokens of this account were revoked",
            );
            return;
        }
        if sub == "TOKEN" {
            // A bearer token for the web endpoints (uploads), valid 12 h.
            // Only for the account this connection logged in to: if it was
            // dropped and its name registered again, this login does not
            // speak for the new account.
            let Some(key) = self.account_key.filter(|c| {
                self.server
                    .accounts
                    .info(&account)
                    .is_some_and(|i| i.verified && i.key == *c)
            }) else {
                self.fail(
                    "ACCOUNT",
                    "ACCOUNT_REQUIRED",
                    &["TOKEN"],
                    "You must be logged in",
                );
                return;
            };
            match self
                .server
                .web_tokens
                // Keyed by the folded name: a case-only rename of the
                // account must not open a second quota.
                .issue(&self.server.fold(&account), key, state::now_millis())
            {
                Ok((token, expires)) => {
                    // Without standard-replies the NOTE becomes a NOTICE
                    // that carries only its text: put the token there too.
                    let text = if self.caps().has(Cap::StandardReplies) {
                        "Upload token (HTTP Authorization: Bearer)".to_owned()
                    } else {
                        format!(
                            "Upload token for {account}, valid until {}: {token} (HTTP Authorization: Bearer)",
                            expires / 1000
                        )
                    };
                    self.note(
                        "ACCOUNT",
                        "TOKEN",
                        &[&account, &token, &(expires / 1000).to_string()],
                        &text,
                    );
                }
                Err(_) => self.fail(
                    "ACCOUNT",
                    "TEMPORARILY_UNAVAILABLE",
                    &[&account],
                    "Try again later",
                ),
            }
            return;
        }
        if !self.server.accounts.is_managed(&account) {
            self.fail(
                "ACCOUNT",
                "ACCOUNT_READONLY",
                &[&account],
                "This account is defined in the server configuration",
            );
            return;
        }
        let args = &params[1..];
        match sub.as_str() {
            "PASSWORD" => {
                let (Some(&old), Some(&new)) = (args.first(), args.get(1)) else {
                    self.fail(
                        "ACCOUNT",
                        "NEED_MORE_PARAMS",
                        &[&sub],
                        "Usage: ACCOUNT PASSWORD <old> <new>",
                    );
                    return;
                };
                let Some(checked) = self.check_current_password(&account, old) else {
                    return;
                };
                self.account_set_password(&account, new, &PasswordProof::Current(&checked));
            }
            "CERT" => self.account_cert(&account, args, true),
            "PASSKEY" => self.account_passkey(&account, args),
            "EMAIL" => {
                let Some(&addr) = args.first() else {
                    self.fail(
                        "ACCOUNT",
                        "NEED_MORE_PARAMS",
                        &[&sub],
                        "Usage: ACCOUNT EMAIL <address|*>",
                    );
                    return;
                };
                self.account_email(&account, addr, true);
            }
            "DROP" => {
                let Some(&password) = args.first() else {
                    self.fail(
                        "ACCOUNT",
                        "NEED_MORE_PARAMS",
                        &[&sub],
                        "Usage: ACCOUNT DROP <password>",
                    );
                    return;
                };
                let Some(checked) = self.check_current_password(&account, password) else {
                    return;
                };
                self.account_drop(&account, Some(&checked));
            }
            _ => self.fail(
                "ACCOUNT",
                "UNKNOWN_SUBCOMMAND",
                &[&sub],
                "Unknown subcommand (INFO, PASSWORD, CERT, PASSKEY, TOKEN, LOGINTOKEN, EMAIL, DROP, SET)",
            ),
        }
    }

    /// `TOKEN GENERATE FILEHOST [<scope>]`: a token for uploads only. This is
    /// the part of the proposed `draft/authtoken` that Obby needs for
    /// `obby.world/FILEHOST`, so the capability itself is not offered.
    pub(super) fn cmd_token(&mut self, params: &[&str]) {
        let Some(&sub) = params.first() else {
            self.need_more_params("TOKEN");
            return;
        };
        if !sub.eq_ignore_ascii_case("GENERATE") {
            self.fail(
                "TOKEN",
                "UNKNOWN_COMMAND",
                &[middle(sub)],
                "No such subcommand",
            );
            return;
        }
        let Some(&service) = params.get(1) else {
            self.need_more_params("TOKEN");
            return;
        };
        let Some(host) = self
            .server
            .filehost
            .get()
            .filter(|_| service.eq_ignore_ascii_case("FILEHOST"))
        else {
            self.fail(
                "TOKEN",
                "UNKNOWN_SERVICE",
                &[middle(service)],
                "No such service",
            );
            return;
        };
        let url = host.upload_url();
        // As for `ACCOUNT TOKEN`: only for the account this connection
        // logged in to, not for a later one of the same name.
        let login = self.account().zip(self.account_key);
        let Some((account, key)) = login.filter(|(account, key)| {
            self.server
                .accounts
                .info(account)
                .is_some_and(|i| i.verified && i.key == *key)
        }) else {
            self.fail(
                "TOKEN",
                "ACCOUNT_REQUIRED",
                &[],
                "You must be logged in to upload files",
            );
            return;
        };
        match self.server.web_tokens.issue_scoped(
            &self.server.fold(&account),
            key,
            state::now_millis(),
            crate::passkey::TokenScope::Upload,
        ) {
            // The service as the client wrote it: Obby compares the case.
            // Its address comes before the token, as Obby and ObbyIRCd have
            // it; the proposal dropped that parameter later.
            Ok((token, _)) => self.send(
                Line::server(self.server_name())
                    .command("TOKEN")
                    .param("GENERATE")
                    .param(service)
                    .param(&url)
                    .trailing(&token),
            ),
            Err(_) => self.fail("TOKEN", "INTERNAL_ERROR", &[], "Try again later"),
        }
    }

    /// `ACCOUNT LOGINTOKEN` issues a "stay logged in" token (valid 30 days,
    /// usable as the SASL `PLAIN` password); `ACCOUNT LOGINTOKEN REVOKE
    /// <token>` ends one, `ACCOUNT LOGINTOKEN REVOKE *` all of them.
    fn account_login_token(&mut self, account: &str, args: &[&str]) {
        match args.first().map(|a| a.to_ascii_uppercase()).as_deref() {
            None => {
                // Only for the account this connection logged in to (not a
                // later one registered under the same name).
                // (Checked again under the account's lock when issuing.)
                let current = self.account_key.filter(|&c| {
                    self.server
                        .accounts
                        .info(account)
                        .is_some_and(|i| i.verified && i.key == c)
                });
                let Some(key) = current else {
                    self.fail(
                        "ACCOUNT",
                        "ACCOUNT_REQUIRED",
                        &["LOGINTOKEN"],
                        "You must be logged in",
                    );
                    return;
                };
                if !self.server.accounts.is_managed(account) {
                    self.fail(
                        "ACCOUNT",
                        "ACCOUNT_READONLY",
                        &[account],
                        "This account is defined in the server configuration",
                    );
                    return;
                }
                // Issuing, saving and a rollback are one step for link
                // bursts and announcements: none sends the unsaved token.
                let io = self.server.account_io_guard();
                match self
                    .server
                    .accounts
                    .issue_login_token(account, key, state::now_millis())
                {
                    Ok(issued) => {
                        // A token is only handed out once it is stored: an
                        // isolated server that restarts must still know it.
                        if !self.server.persist_account_holding_held(
                            account,
                            key,
                            &issued.entry.hash,
                        ) {
                            self.server.accounts.withdraw_login_token(account, &issued);
                            drop(io);
                            self.fail(
                                "ACCOUNT",
                                "TEMPORARILY_UNAVAILABLE",
                                &[account],
                                "The login token could not be saved; try again later",
                            );
                            return;
                        }
                        drop(io);
                        self.server.announce_account(account);
                        // A revocation that came in meanwhile (here or from a
                        // linked server) already ended it: say so.
                        let held = self.server.accounts.record(account).is_some_and(|r| {
                            r.key() == key
                                && r.login_tokens.iter().any(|t| t.hash == issued.entry.hash)
                        });
                        if !held {
                            self.fail(
                                "ACCOUNT",
                                "TEMPORARILY_UNAVAILABLE",
                                &[account],
                                "The login token was revoked meanwhile; try again",
                            );
                            return;
                        }
                        let (token, expires) = (issued.token, issued.expires_ms);
                        // Without standard-replies the NOTE becomes a NOTICE
                        // that carries only its text: put the token there.
                        let text = if self.caps().has(Cap::StandardReplies) {
                            "Login token (use it as the SASL PLAIN password)".to_owned()
                        } else {
                            format!(
                                "Login token for {account}: {token} (use it as the SASL PLAIN password)"
                            )
                        };
                        self.note(
                            "ACCOUNT",
                            "LOGINTOKEN",
                            &[account, &token, &(expires / 1000).to_string()],
                            &text,
                        );
                    }
                    Err(_) => self.fail(
                        "ACCOUNT",
                        "TEMPORARILY_UNAVAILABLE",
                        &[account],
                        "Try again later",
                    ),
                }
            }
            Some("REVOKE") => {
                let Some(&which) = args.get(1) else {
                    self.fail(
                        "ACCOUNT",
                        "NEED_MORE_PARAMS",
                        &["LOGINTOKEN"],
                        "Usage: ACCOUNT LOGINTOKEN REVOKE <token|*>",
                    );
                    return;
                };
                let token = (which != "*").then_some(which);
                if !self.server.accounts.is_managed(account) {
                    self.fail(
                        "ACCOUNT",
                        "ACCOUNT_READONLY",
                        &[account],
                        "This account is defined in the server configuration",
                    );
                    return;
                }
                // Only for the registration this connection logged in to.
                let revoked = self
                    .account_key
                    .and_then(|key| self.server.revoke_login_tokens(account, token, key));
                let Some(persisted) = revoked else {
                    self.fail(
                        "ACCOUNT",
                        "ACCOUNT_REQUIRED",
                        &["LOGINTOKEN"],
                        "You must be logged in",
                    );
                    return;
                };
                if !persisted {
                    // Revoked in memory, but not on disk: a retry saves it.
                    self.fail(
                        "ACCOUNT",
                        "TEMPORARILY_UNAVAILABLE",
                        &[account],
                        "The revocation could not be saved; try again later",
                    );
                    return;
                }
                // The same answer whether or not the token existed.
                self.note(
                    "ACCOUNT",
                    "LOGINTOKEN_REVOKED",
                    &[account],
                    "Login token revoked",
                );
            }
            Some(_) => self.fail(
                "ACCOUNT",
                "INVALID_PARAMS",
                &["LOGINTOKEN"],
                "Usage: ACCOUNT LOGINTOKEN [REVOKE <token|*>]",
            ),
        }
    }

    /// Check the account's current password for a self-service change; a
    /// connection gets [`MAX_PASSWORD_FAILURES`] wrong guesses (it may be
    /// logged in by certificate, without knowing the password).
    fn check_current_password(
        &mut self,
        account: &str,
        password: &str,
    ) -> Option<crate::account::CheckedPassword> {
        if self.password_failures >= MAX_PASSWORD_FAILURES {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "Too many failed attempts",
            );
            return None;
        }
        // The shared source window applies as well: a new connection starts
        // with a fresh local count.
        let (mut verified, mut busy) = (None, false);
        let checked = self.with_auth_slot(|this| {
            let accounts = &this.server.accounts;
            match crate::authlimit::blocking(|| accounts.verify_password_checked(account, password))
            {
                Ok(Ok((_, checked))) => verified = Some(checked),
                Ok(Err(_)) => {
                    this.password_failures += 1;
                    this.count_source_failure();
                }
                // Too many password checks at once: not a wrong password.
                Err(crate::authlimit::Busy) => busy = true,
            }
        });
        if busy {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "The server is busy, try again shortly",
            );
            return None;
        }
        if !checked {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "Too many failed attempts",
            );
            return None;
        }
        if verified.is_none() {
            self.fail("ACCOUNT", "INVALID_PASSWORD", &[account], "Wrong password");
        }
        verified
    }

    /// `ACCOUNT SET <account> PASSWORD|EMAIL|CERT|DROP|VERIFY …` — the
    /// operator equivalents, no old password needed.
    fn account_set(&mut self, args: &[&str]) {
        if !self.require_priv(crate::oper::Privilege::Accounts) {
            return;
        }
        let (Some(&account), Some(&what)) = (args.first(), args.get(1)) else {
            self.fail(
                "ACCOUNT",
                "NEED_MORE_PARAMS",
                &["SET"],
                "Usage: ACCOUNT SET <account> <PASSWORD|EMAIL|CERT|DROP|VERIFY> …",
            );
            return;
        };
        let Some(info) = self.server.accounts.info(account) else {
            self.fail("ACCOUNT", "NO_SUCH_ACCOUNT", &[account], "No such account");
            return;
        };
        if !info.managed {
            self.fail(
                "ACCOUNT",
                "ACCOUNT_READONLY",
                &[&info.display],
                "This account is defined in the server configuration",
            );
            return;
        }
        if info.external
            && ["PASSWORD", "EMAIL", "CERT"]
                .iter()
                .any(|w| what.eq_ignore_ascii_case(w))
        {
            self.fail(
                "ACCOUNT",
                "ACCOUNT_READONLY",
                &[&info.display],
                "This account belongs to the central login (see `ferrixd ctl account external`)",
            );
            return;
        }
        let rest = &args[2..];
        let oper = self.entry.nick();
        tracing::info!(event = "account.oper_change", %oper, account = %info.display, change = %what, "operator account change");
        match what.to_ascii_uppercase().as_str() {
            "PASSWORD" => match rest.first() {
                Some(&new) => {
                    self.account_set_password(&info.display, new, &PasswordProof::Operator);
                }
                None => self.need_more_params("ACCOUNT"),
            },
            "EMAIL" => match rest.first() {
                Some(&addr) => self.account_email(&info.display, addr, false),
                None => self.need_more_params("ACCOUNT"),
            },
            "CERT" => self.account_cert(&info.display, rest, false),
            "DROP" => self.account_drop(&info.display, None),
            "VERIFY" => {
                self.server.accounts.update_managed(&info.display, |r| {
                    r.verified = true;
                    if let Some(p) = r.pending.take()
                        && let Some(email) = p.new_email
                    {
                        r.email = Some(email);
                    }
                });
                self.server.sync_account(&info.display);
                self.note(
                    "ACCOUNT",
                    "VERIFIED",
                    &[&info.display],
                    "Account marked verified",
                );
            }
            other => self.fail(
                "ACCOUNT",
                "UNKNOWN_SUBCOMMAND",
                &[other],
                "Unknown subcommand (PASSWORD, EMAIL, CERT, DROP, VERIFY)",
            ),
        }
    }

    /// `ACCOUNT INFO [account]` — your own account, or (operators) anyone's.
    fn account_info(&self, target: Option<&str>) {
        let own = self.account();
        let name = match (target, &own) {
            (Some(t), Some(o)) if self.server.fold(t) == self.server.fold(o) => o.clone(),
            (Some(t), _) => {
                if !self.require_priv(crate::oper::Privilege::Accounts) {
                    return;
                }
                t.to_owned()
            }
            (None, Some(o)) => o.clone(),
            (None, None) => {
                self.fail(
                    "ACCOUNT",
                    "ACCOUNT_REQUIRED",
                    &["INFO"],
                    "You must be logged in",
                );
                return;
            }
        };
        let Some(info) = self.server.accounts.info(&name) else {
            self.fail("ACCOUNT", "NO_SUCH_ACCOUNT", &[&name], "No such account");
            return;
        };
        let kind = if info.external {
            "central login"
        } else if info.managed {
            "self-registered"
        } else {
            "configured"
        };
        self.note("ACCOUNT", "INFO", &[&info.display, "type"], kind);
        if info.created_ms > 0 {
            let created = state::format_server_time(info.created_ms);
            self.note("ACCOUNT", "INFO", &[&info.display, "registered"], &created);
        }
        let email = match &info.email {
            Some(e) if info.verified => e.clone(),
            Some(e) => format!("{e} (unverified)"),
            None => "-".to_owned(),
        };
        self.note("ACCOUNT", "INFO", &[&info.display, "email"], &email);
        for fp in &info.fingerprints {
            self.note("ACCOUNT", "INFO", &[&info.display, "certfp"], fp);
        }
    }

    /// Set the password while `proof` holds of the account. Returns whether
    /// it is set.
    fn account_set_password(
        &mut self,
        account: &str,
        new: &str,
        proof: &PasswordProof<'_>,
    ) -> bool {
        if !self.password_acceptable("ACCOUNT", account, new) {
            return false;
        }
        let accounts = &self.server.accounts;
        let Ok(Ok(set)) = crate::authlimit::blocking(|| match *proof {
            PasswordProof::Current(checked) => {
                accounts.change_password_if(account, new, Some(checked))
            }
            PasswordProof::Reset { key } => {
                accounts.change_password_where(account, new, |r| {
                    let ours = r.verified && r.external != Some(true) && r.key() == key;
                    if ours {
                        // Later than any other, whatever the clocks say.
                        r.reset_ms = state::now_millis().max(r.reset_ms + 1);
                    }
                    ours
                })
            }
            PasswordProof::Operator => accounts.change_password_if(account, new, None),
        }) else {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "Password change failed",
            );
            return false;
        };
        // Saved only while the record still is the registration and the
        // password just set: a linked server's replacement (or newer
        // password) that won meanwhile is neither acknowledged as this
        // change nor robbed of its upload tokens.
        let io = self.server.account_io_guard();
        let saved = self
            .server
            .persist_account_held_if(account, |r| set.holds(r));
        drop(io);
        let Some(saved) = saved else {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "The account changed on another server meanwhile; try again",
            );
            return false;
        };
        if matches!(proof, PasswordProof::Reset { .. }) {
            self.server.logout_ended_sessions(account, Some(set.key()));
        }
        self.server.announce_account(account);
        self.server.revoke_web_tokens_of(account, set.key());
        if !saved {
            // In effect here (old tokens stay revoked), but not on disk: a
            // restart would bring back the old password and its tokens.
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "The new password is active but could not be saved; to retry, give the new password as the current one",
            );
            return true;
        }
        self.note(
            "ACCOUNT",
            "PASSWORD_CHANGED",
            &[account],
            "Password changed",
        );
        true
    }

    /// `ACCOUNT PASSKEY …` — WebAuthn credentials for `WEBAUTHN` login:
    ///
    /// - `CHALLENGE` → `PASSKEY_CHALLENGE <account> <challenge> <rp-id>
    ///   <user-handle> :<rp-name>`, the parameters for
    ///   `navigator.credentials.create`;
    /// - `DATA <chunk>` (repeat) — the base64url `clientDataJSON` and
    ///   `attestationObject`, joined by `.`, in pieces of at most 400 bytes;
    /// - `ADD :<label>` — verify and store it;
    /// - `LIST`, `DEL <id>`, `RENAME <id> :<label>`.
    fn account_passkey(&mut self, account: &str, args: &[&str]) {
        use crate::passkey::{self, MAX_NAME_LEN, MAX_PASSKEYS};
        let Some(rp) = self.server.passkeys.rp() else {
            self.fail(
                "ACCOUNT",
                "PASSKEYS_DISABLED",
                &[account],
                "Passkeys are not enabled on this server",
            );
            return;
        };
        let action = args.first().map(|a| a.to_ascii_uppercase());
        let now = state::now_millis();
        match action.as_deref() {
            Some("LIST") | None => {
                let (creds, _) = self.server.accounts.passkeys(account);
                for c in &creds {
                    let label = format!(
                        "{} ({}): {}",
                        c.id_b64(),
                        passkey::alg_name(c.alg),
                        if c.name.is_empty() { "-" } else { &c.name }
                    );
                    self.note(
                        "ACCOUNT",
                        "PASSKEY",
                        &[
                            account,
                            &c.id_b64(),
                            passkey::alg_name(c.alg),
                            &c.created_ms.to_string(),
                            &c.last_used_ms.to_string(),
                            if c.synced { "synced" } else { "device" },
                        ],
                        &label,
                    );
                }
                self.note(
                    "ACCOUNT",
                    "PASSKEY_END",
                    &[account, &rp.id],
                    &format!("{} passkey(s)", creds.len()),
                );
            }
            Some("CHALLENGE") => {
                let Ok(challenge) = passkey::Challenge::new(now) else {
                    self.fail("ACCOUNT", "TEMPORARILY_UNAVAILABLE", &[account], "Try again");
                    return;
                };
                // The user handle is random (not the account name) and fixed
                // once chosen, so every passkey maps to the same WebAuthn user.
                // It is chosen under the account's lock: two sessions asking
                // for their first challenge at once get the same handle.
                let (_, handle) = self.server.accounts.passkeys(account);
                let handle = match handle {
                    Some(h) => h,
                    None => {
                        let Ok(bytes) = passkey::random_bytes::<16>() else {
                            self.fail("ACCOUNT", "TEMPORARILY_UNAVAILABLE", &[account], "Try again");
                            return;
                        };
                        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
                        let fresh = URL_SAFE_NO_PAD.encode(bytes);
                        let mut chosen = None;
                        let mut created = false;
                        let updated = self.server.accounts.update_managed(account, |r| {
                            if r.user_handle.is_none() {
                                r.user_handle = Some(fresh);
                                created = true;
                            }
                            chosen = r.user_handle.clone();
                        });
                        let Some(h) = chosen.filter(|_| updated) else {
                            self.fail("ACCOUNT", "TEMPORARILY_UNAVAILABLE", &[account], "Try again");
                            return;
                        };
                        if created {
                            self.server.sync_account(account);
                        }
                        h
                    }
                };
                let encoded = challenge.b64();
                let Some(key) = self.account_key else {
                    self.fail("ACCOUNT", "TEMPORARILY_UNAVAILABLE", &[account], "Try again");
                    return;
                };
                self.passkey_reg = Some(crate::session::PasskeyEnrolment {
                    challenge,
                    data: String::new(),
                    account: self.server.fold(account),
                    key,
                    user_handle: handle.clone(),
                });
                self.note(
                    "ACCOUNT",
                    "PASSKEY_CHALLENGE",
                    &[account, &encoded, &rp.id, &handle],
                    &rp.name,
                );
            }
            Some("DATA") => {
                let Some(&chunk) = args.get(1) else {
                    self.fail("ACCOUNT", "NEED_MORE_PARAMS", &["PASSKEY"], "Usage: ACCOUNT PASSKEY DATA <chunk>");
                    return;
                };
                let folded = self.server.fold(account);
                let Some(reg) = self
                    .passkey_reg
                    .as_mut()
                    .filter(|r| r.account == folded)
                else {
                    self.passkey_reg = None;
                    self.fail("ACCOUNT", "PASSKEY_NO_CHALLENGE", &[account], "Request a challenge first");
                    return;
                };
                if reg.data.len() + chunk.len() > crate::sasl::MAX_SASL_LEN * 2 {
                    self.passkey_reg = None;
                    self.fail("ACCOUNT", "PASSKEY_TOO_LONG", &[account], "Registration data too long");
                    return;
                }
                reg.data.push_str(chunk);
            }
            Some("ADD") => {
                let folded = self.server.fold(account);
                // The challenge must come from this login, to this very
                // account (not an earlier one of the same name).
                let current = self.server.accounts.info(account).map(|i| i.key);
                let login = self.account_key;
                let Some(crate::session::PasskeyEnrolment {
                    challenge,
                    data,
                    key,
                    user_handle,
                    ..
                }) = self.passkey_reg.take().filter(|r| {
                    r.account == folded && current == Some(r.key) && login == Some(r.key)
                })
                else {
                    self.fail("ACCOUNT", "PASSKEY_NO_CHALLENGE", &[account], "Request a challenge first");
                    return;
                };
                let label: String = args[1..].join(" ").chars().take(MAX_NAME_LEN).collect();
                let (client_data, attestation) = data
                    .split_once('.')
                    .and_then(|(c, a)| Some((passkey::b64url(c)?, passkey::b64url(a)?)))
                    .unwrap_or_default();
                let mut credential = match passkey::verify_registration(
                    &rp,
                    &challenge,
                    &client_data,
                    &attestation,
                    now,
                ) {
                    Ok(c) => c,
                    Err(err) => {
                        self.fail(
                            "ACCOUNT",
                            "PASSKEY_INVALID",
                            &[account],
                            &format!("Passkey refused: {err}"),
                        );
                        return;
                    }
                };
                credential.name = label;
                if self.server.accounts.passkey_owner(&credential.id).is_some() {
                    self.fail("ACCOUNT", "PASSKEY_IN_USE", &[account], "This passkey is already registered");
                    return;
                }
                let id = credential.id_b64();
                let raw_id = credential.id.clone();
                // The whole account record travels in one `SACCT` line: a
                // passkey that would push it past the link limit is refused
                // rather than leaving linked servers without the account's
                // later changes.
                // The authenticator stored the user handle sent with the
                // challenge: if the account's handle has changed since (a
                // linked server chose another one first), that passkey could
                // never log in, so the challenge is stale.
                let (mut full, mut too_big, mut stale) = (false, false, false);
                self.server.accounts.update_managed(account, |r| {
                    if r.key() != key
                        || r.user_handle.as_deref() != Some(user_handle.as_str())
                    {
                        stale = true;
                        return;
                    }
                    if r.passkeys.len() >= MAX_PASSKEYS {
                        full = true;
                        return;
                    }
                    r.passkeys.push(credential);
                    if !crate::account::fits_sync_line(r) {
                        r.passkeys.pop();
                        too_big = true;
                    }
                });
                if stale {
                    self.fail(
                        "ACCOUNT",
                        "PASSKEY_NO_CHALLENGE",
                        &[account],
                        "The account changed; request a new challenge",
                    );
                    return;
                }
                if full || too_big {
                    let why = if full {
                        format!("At most {MAX_PASSKEYS} passkeys per account")
                    } else {
                        "No room for another passkey of this size on this account".to_owned()
                    };
                    self.fail("ACCOUNT", "TOO_MANY_PASSKEYS", &[account], &why);
                    return;
                }
                // Acknowledge only a passkey that is stored: if the database
                // write fails, take it back out so a retry starts clean.
                if !self.server.persist_account(account) {
                    self.server
                        .accounts
                        .update_managed(account, |r| r.passkeys.retain(|c| c.id != raw_id));
                    self.fail(
                        "ACCOUNT",
                        "TEMPORARILY_UNAVAILABLE",
                        &[account],
                        "The passkey could not be saved; try again later",
                    );
                    return;
                }
                self.server.announce_account(account);
                self.note("ACCOUNT", "PASSKEY_ADDED", &[account, &id], "Passkey added");
            }
            Some(verb @ ("DEL" | "RENAME")) => {
                let Some(id) = args.get(1).and_then(|i| passkey::b64url(i)) else {
                    self.fail("ACCOUNT", "NEED_MORE_PARAMS", &["PASSKEY"], "Usage: ACCOUNT PASSKEY DEL|RENAME <id> [label]");
                    return;
                };
                let label: String = args[2..].join(" ").chars().take(MAX_NAME_LEN).collect();
                let rename = verb == "RENAME";
                let new_name = label.clone();
                // Only for the account this connection logged in to (not a
                // later account of the same name). What changed is kept, so
                // a failed save undoes exactly this change.
                let login = self.account_key;
                let (mut found, mut other_account, mut too_big) = (false, false, false);
                let mut old_name: Option<String> = None;
                let mut removed: Option<passkey::Credential> = None;
                let mut cleared_tokens: Vec<crate::account::LoginToken> = Vec::new();
                let mut prev_floor = TokenState::default();
                // The change, its save and a rollback are one step for link
                // bursts: none sends the unsaved state.
                let io = self.server.account_io_guard();
                let revision = self.server.accounts.update_managed_rev(account, |r| {
                    if login != Some(r.key()) {
                        other_account = true;
                        return;
                    }
                    if rename {
                        if let Some(at) = r.passkeys.iter().position(|c| c.id == id) {
                            found = true;
                            let old = std::mem::replace(&mut r.passkeys[at].name, label);
                            // A longer name must still let the record
                            // reach linked servers in one SACCT line.
                            if crate::account::fits_sync_line(r) {
                                old_name = Some(old);
                            } else {
                                r.passkeys[at].name = old;
                                too_big = true;
                            }
                        }
                    } else if let Some(at) = r.passkeys.iter().position(|c| c.id == id) {
                        removed = Some(r.passkeys.remove(at));
                        // Removing a credential ends every "stay logged in"
                        // session (on every server), saved in the same write.
                        cleared_tokens = r.login_tokens.clone();
                        prev_floor = TokenState::of(r);
                        crate::account::void_login_tokens(r);
                        prev_floor.voided = (r.tokens_floor_ms, r.tokens_gen);
                        found = true;
                    }
                });
                if other_account {
                    self.fail("ACCOUNT", "ACCOUNT_REQUIRED", &[verb], "You must be logged in");
                    return;
                }
                let shown = args.get(1).copied().unwrap_or_default();
                if !found {
                    self.fail("ACCOUNT", "NO_SUCH_PASSKEY", &[shown], "No such passkey on this account");
                    return;
                }
                if too_big {
                    self.fail(
                        "ACCOUNT",
                        "PASSKEY_TOO_LONG",
                        &[account],
                        "No room for a name this long on this account",
                    );
                    return;
                }
                // Acknowledge only a change that is stored, and only while
                // the record still shows it (a linked server's replacement
                // or newer record may have won meanwhile: nothing to save
                // or undo then, and its upload tokens stay).
                let shows_change = |r: &crate::account::AccountRecord| {
                    login == Some(r.key())
                        && match &old_name {
                            Some(_) => r.passkeys.iter().any(|c| c.id == id && c.name == new_name),
                            None => !r.passkeys.iter().any(|c| c.id == id),
                        }
                };
                let Some(stored) = self.server.persist_account_held_if(account, shows_change) else {
                    drop(io);
                    self.fail(
                        "ACCOUNT",
                        "TEMPORARILY_UNAVAILABLE",
                        &[account],
                        "The account changed on another server meanwhile; try again",
                    );
                    return;
                };
                // If the database write fails, restore the passkeys so a
                // retry works.
                if !stored {
                    self.server.accounts.update_managed_at(account, |r, rev| {
                        // Only into the registration it came from.
                        if login != Some(r.key()) {
                            return false;
                        }
                        if let Some(name) = old_name {
                            // Not over a later rename of the same passkey.
                            if let Some(c) = r.passkeys.iter_mut().find(|c| c.id == id)
                                && c.name == new_name
                            {
                                c.name = name;
                            }
                        } else if let Some(c) = removed
                            && !r.passkeys.iter().any(|p| p.id == c.id)
                        {
                            r.passkeys.push(c);
                            restore_tokens(r, cleared_tokens, prev_floor, revision, rev);
                        }
                        true
                    });
                    self.fail(
                        "ACCOUNT",
                        "TEMPORARILY_UNAVAILABLE",
                        &[account],
                        "The change could not be saved; try again later",
                    );
                    return;
                }
                drop(io);
                self.server.announce_account(account);
                if rename {
                    self.note("ACCOUNT", "PASSKEY_RENAMED", &[account, shown], "Passkey renamed");
                } else {
                    if let Some(key) = login {
                        self.server.revoke_web_tokens_of(account, key);
                    }
                    self.note("ACCOUNT", "PASSKEY_REMOVED", &[account, shown], "Passkey removed");
                }
            }
            Some(other) => self.fail(
                "ACCOUNT",
                "UNKNOWN_SUBCOMMAND",
                &[other],
                "Usage: ACCOUNT PASSKEY CHALLENGE | DATA <chunk> | ADD <label> | LIST | DEL <id> | RENAME <id> <label>",
            ),
        }
    }

    /// `CERT ADD [fp]` / `CERT DEL <fp>` / `CERT LIST` for `account`. A
    /// `self_service` change applies only to the registration this session
    /// logged in to (checked under the account's lock); an operator's
    /// `ACCOUNT SET … CERT` applies to the account as it is.
    fn account_cert(&mut self, account: &str, args: &[&str], self_service: bool) {
        let login = self.account_key;
        let mine = move |key: crate::account::AccountKey| !self_service || login == Some(key);
        let action = args.first().map(|a| a.to_ascii_uppercase());
        match action.as_deref() {
            Some("LIST") | None => {
                let fps = self
                    .server
                    .accounts
                    .info(account)
                    .map(|i| i.fingerprints)
                    .unwrap_or_default();
                for fp in &fps {
                    self.note("ACCOUNT", "CERT", &[account], fp);
                }
                self.note(
                    "ACCOUNT",
                    "CERT_END",
                    &[account],
                    &format!("{} certificate fingerprint(s)", fps.len()),
                );
            }
            Some("ADD") => {
                let Some(fp) = args
                    .get(1)
                    .map(|f| f.to_ascii_lowercase().replace(':', ""))
                    .or_else(|| self.cert_fp.clone())
                else {
                    self.fail(
                        "ACCOUNT",
                        "NO_CERTIFICATE",
                        &[account],
                        "Connect with a TLS client certificate or name a fingerprint",
                    );
                    return;
                };
                if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
                    self.fail(
                        "ACCOUNT",
                        "INVALID_CERT",
                        &[&fp],
                        "Not a SHA-256 fingerprint",
                    );
                    return;
                }
                if let Some(owner) = self.server.accounts.fingerprint_owner(&fp) {
                    let mine = self.server.fold(&owner) == self.server.fold(account);
                    self.fail(
                        "ACCOUNT",
                        "CERT_IN_USE",
                        &[&fp],
                        if mine {
                            "Already registered to this account"
                        } else {
                            "Registered to another account"
                        },
                    );
                    return;
                }
                let (mut full, mut too_big, mut other_account) = (false, false, false);
                // A refused addition leaves the record and its clock alone,
                // so an empty edit never outranks a peer's real one.
                let added = self.server.accounts.try_update_managed(account, |r| {
                    if !mine(r.key()) {
                        other_account = true;
                        false
                    } else if r.fingerprints.len() >= MAX_FINGERPRINTS {
                        full = true;
                        false
                    } else {
                        r.fingerprints.push(fp.clone());
                        // The record must still reach linked servers in one
                        // SACCT line, with room for its tokens and profile.
                        if crate::account::fits_sync_line(r) {
                            true
                        } else {
                            r.fingerprints.pop();
                            too_big = true;
                            false
                        }
                    }
                });
                if !added && !full && !too_big {
                    other_account = true;
                }
                if other_account {
                    self.fail(
                        "ACCOUNT",
                        "ACCOUNT_REQUIRED",
                        &["CERT"],
                        "You must be logged in",
                    );
                    return;
                }
                if too_big {
                    self.fail(
                        "ACCOUNT",
                        "TOO_MANY_CERTS",
                        &[account],
                        "No room for another certificate on this account",
                    );
                    return;
                }
                if full {
                    self.fail(
                        "ACCOUNT",
                        "TOO_MANY_CERTS",
                        &[account],
                        &format!("At most {MAX_FINGERPRINTS} certificates per account"),
                    );
                    return;
                }
                self.server.sync_account(account);
                self.note(
                    "ACCOUNT",
                    "CERT_ADDED",
                    &[account, &fp],
                    "Certificate added (SASL EXTERNAL)",
                );
            }
            Some("DEL") => {
                let Some(fp) = args.get(1).map(|f| f.to_ascii_lowercase().replace(':', "")) else {
                    self.fail(
                        "ACCOUNT",
                        "NEED_MORE_PARAMS",
                        &["CERT"],
                        "Usage: ACCOUNT CERT DEL <fingerprint>",
                    );
                    return;
                };
                let (mut found, mut other_account) = (false, false);
                let mut cleared_tokens: Vec<crate::account::LoginToken> = Vec::new();
                let (mut prev_floor, mut registration) =
                    (TokenState::default(), crate::account::AccountKey::default());
                // The removal, its save and a rollback are one step for
                // link bursts: none sends the unsaved state.
                let io = self.server.account_io_guard();
                let revision = self.server.accounts.update_managed_rev(account, |r| {
                    if !mine(r.key()) {
                        other_account = true;
                        return;
                    }
                    let before = r.fingerprints.len();
                    r.fingerprints.retain(|f| *f != fp);
                    found = r.fingerprints.len() != before;
                    if found {
                        // Saved in the same write as the removal; ends the
                        // tokens on every server.
                        cleared_tokens = r.login_tokens.clone();
                        prev_floor = TokenState::of(r);
                        registration = r.key();
                        crate::account::void_login_tokens(r);
                        prev_floor.voided = (r.tokens_floor_ms, r.tokens_gen);
                    }
                });
                if other_account {
                    drop(io);
                    self.fail(
                        "ACCOUNT",
                        "ACCOUNT_REQUIRED",
                        &["CERT"],
                        "You must be logged in",
                    );
                    return;
                }
                if !found {
                    drop(io);
                    self.fail(
                        "ACCOUNT",
                        "NO_SUCH_CERT",
                        &[&fp],
                        "No such certificate on this account",
                    );
                    return;
                }
                let Some(stored) = self.server.persist_account_held_if(account, |r| {
                    r.key() == registration && !r.fingerprints.contains(&fp)
                }) else {
                    // A linked server's replacement or newer record won
                    // meanwhile: not this change, and not its tokens.
                    drop(io);
                    self.fail(
                        "ACCOUNT",
                        "TEMPORARILY_UNAVAILABLE",
                        &[account],
                        "The account changed on another server meanwhile; try again",
                    );
                    return;
                };
                if !stored {
                    self.server.accounts.update_managed_at(account, |r, rev| {
                        // Only into the registration it came from.
                        if r.key() == registration && !r.fingerprints.contains(&fp) {
                            r.fingerprints.push(fp.clone());
                            restore_tokens(r, cleared_tokens, prev_floor, revision, rev);
                        }
                        true
                    });
                    drop(io);
                    self.fail(
                        "ACCOUNT",
                        "TEMPORARILY_UNAVAILABLE",
                        &[account],
                        "The change could not be saved; try again later",
                    );
                    return;
                }
                drop(io);
                self.server.announce_account(account);
                self.server.revoke_web_tokens_of(account, registration);
                self.note(
                    "ACCOUNT",
                    "CERT_REMOVED",
                    &[account, &fp],
                    "Certificate removed",
                );
            }
            Some(other) => self.fail(
                "ACCOUNT",
                "UNKNOWN_SUBCOMMAND",
                &[other],
                "Usage: ACCOUNT CERT ADD [fp] | DEL <fp> | LIST",
            ),
        }
    }

    /// Set (or with `*` clear) an account's e-mail. With verification on and
    /// `verify` set, the new address only takes effect after `VERIFY`.
    fn account_email(&mut self, account: &str, addr: &str, verify_it: bool) {
        if addr == "*" {
            self.server
                .accounts
                .update_managed(account, |r| r.email = None);
            self.server.sync_account(account);
            self.note(
                "ACCOUNT",
                "EMAIL_CHANGED",
                &[account],
                "E-mail address removed",
            );
            return;
        }
        if !verify::plausible_email(addr) {
            self.fail(
                "ACCOUNT",
                "INVALID_EMAIL",
                &[addr],
                "Invalid e-mail address",
            );
            return;
        }
        if verify_it && self.server.registration.email_required() {
            let policy = self.server.registration.config();
            let Ok(code) = verify::new_code(policy.code_length) else {
                self.fail(
                    "ACCOUNT",
                    "TEMPORARILY_UNAVAILABLE",
                    &[account],
                    "Please try again later",
                );
                return;
            };
            let pending = PendingVerification {
                code_hash: verify::hash_code(&code),
                expires_ms: state::now_millis()
                    .saturating_add(policy.code_ttl_secs.saturating_mul(1000)),
                new_email: Some(addr.to_owned()),
            };
            self.server
                .accounts
                .update_managed(account, |r| r.pending = Some(pending));
            self.server.sync_account(account);
            self.note(
                "ACCOUNT",
                "VERIFICATION_REQUIRED",
                &[account],
                &format!(
                    "A verification code was sent to {addr}; confirm with VERIFY {account} <code>"
                ),
            );
            self.spawn_code_delivery(account, addr, code, None);
            return;
        }
        self.server
            .accounts
            .update_managed(account, |r| r.email = Some(addr.to_owned()));
        self.server.sync_account(account);
        self.note(
            "ACCOUNT",
            "EMAIL_CHANGED",
            &[account],
            "E-mail address changed",
        );
    }

    /// Drop the account; with `checked` (self-service) only while the
    /// password the user gave is still the account's.
    fn account_drop(&mut self, account: &str, checked: Option<&crate::account::CheckedPassword>) {
        if self.server.drop_account_checked(account, checked) != crate::state::AccountDrop::Dropped
        {
            self.fail(
                "ACCOUNT",
                "TEMPORARILY_UNAVAILABLE",
                &[account],
                "Could not delete the account",
            );
            return;
        }
        self.note(
            "ACCOUNT",
            "DROPPED",
            &[account],
            "Account deleted, with its channel registrations, read markers and direct messages",
        );
    }
}

/// Why a password may be set.
enum PasswordProof<'a> {
    /// The user gave the current one.
    Current(&'a crate::account::CheckedPassword),
    /// The user gave a reset code, issued for the registration created then.
    Reset { key: crate::account::AccountKey },
    /// An operator sets it.
    Operator,
}

/// An account's token state before a credential removal ended its tokens,
/// for [`restore_tokens`]: floor, generation with its ancestry, revocations,
/// and the floor and generation the removal set (`voided`).
#[derive(Default)]
struct TokenState {
    floor_ms: u64,
    generation: u64,
    seen: Vec<u64>,
    revoked: Vec<crate::account::RevokedToken>,
    voided: (u64, u64),
}

impl TokenState {
    fn of(record: &crate::account::AccountRecord) -> Self {
        Self {
            floor_ms: record.tokens_floor_ms,
            generation: record.tokens_gen,
            seen: record.tokens_gen_seen.clone(),
            revoked: record.revoked_tokens.clone(),
            voided: (0, 0),
        }
    }
}

/// Put back login tokens a failed save took away with a credential (only
/// those still valid, and not beyond the limit), with the floor, generation
/// and revocations from before the removal, unless the account changed after
/// the removal (`revision`, compared to its revision `current` now): a
/// revocation or password change made in between must not be undone.
fn restore_tokens(
    record: &mut crate::account::AccountRecord,
    tokens: Vec<crate::account::LoginToken>,
    prior: TokenState,
    revision: Option<u64>,
    current: u64,
) {
    let TokenState {
        floor_ms,
        generation,
        seen,
        revoked,
        voided,
    } = prior;
    let unchanged = revision == Some(current);
    // Changed since, but not by another invalidation (the floor and
    // generation are still the ones this removal set): the tokens issued or
    // revoked meanwhile stay as they are, and the removal's own invalidation
    // is still taken back.
    if !unchanged && (record.tokens_floor_ms, record.tokens_gen) != voided {
        return;
    }
    // Revocations recorded after the removal (by value) keep their tokens out.
    let later: Vec<String> = record
        .revoked_tokens
        .iter()
        .filter(|m| !revoked.iter().any(|p| p.id == m.id))
        .map(|m| m.id.clone())
        .collect();
    record.tokens_floor_ms = floor_ms;
    record.tokens_gen = generation;
    // The ancestry as it was (nothing else changed it), or what an
    // operation in between added to it, without the restored generation.
    if unchanged {
        record.tokens_gen_seen = seen;
    } else {
        record.tokens_gen_seen.retain(|&g| g != generation);
    }
    if unchanged {
        record.revoked_tokens = revoked;
    } else {
        for marker in revoked {
            if !record.revoked_tokens.iter().any(|m| m.id == marker.id) {
                record.revoked_tokens.push(marker);
            }
        }
    }
    let now = state::now_millis();
    for token in tokens {
        if token.expires_ms > now
            && record.login_tokens.len() < crate::account::MAX_LOGIN_TOKENS
            && !record.login_tokens.contains(&token)
            && !later.iter().any(|id| token.hash.starts_with(id.as_str()))
        {
            record
                .revoked_tokens
                .retain(|r| !token.hash.starts_with(&r.id));
            record.login_tokens.push(token);
        }
    }
}
