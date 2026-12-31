# ADR 0011: An account belongs to one login authority

- **Status:** Proposed
- **Date:** 2026-12-30
- **Related:** [#343](https://github.com/ferrixd/ferrixd/issues/343),
  [#344](https://github.com/ferrixd/ferrixd/issues/344),
  [Central login](/guide/accounts#central-login),
  [Services on the TS6 side](/guide/federation#services-on-the-ts6-side),
  [ADR 0005](/adr/0005-federation-model)

## Context

Until 1.17, every account of a network was made in ferrixd, and only ferrixd
checked its password. Two kinds of others now say who somebody is:

- services behind a TS6 link (Atheme's NickServ), which have accounts of their own;
- a central login of an organisation: a provider of OAuth 2.0, or an LDAP
  directory.

All three can have an `alice`, and these can be three people. Channels, private
messages and history belong to the account, so a mix-up gives one person the
messages of another.

## Decision

- **Every account has one authority that lets people in.** No login of another
  authority gets into it, even if the names are equal.
- **Accounts of services behind a link keep the server in their name:**
  `alice@services.example.org`. `@` is not allowed in local names. They exist only
  as long as somebody is logged in to them.
- **Accounts of the central login are ordinary accounts with a mark**
  (`external`). While it is set, no password, certificate, passkey or login token
  of this network counts. They have ordinary names, because an organisation that
  uses a central login wants `alice`, not `alice@ldap`.
- **Only an operator of the server moves an account from one to the other.**
  ferrixd cannot know whether two people of the same name are the same.
- **Accounts are made at the first login only if the operator wants it.**
- **The check is part of the daemon.** It runs in the task of the connection that
  asked, with a time limit.
- **Tokens are checked by introspection** (RFC 7662), passwords by a simple bind.
- **Linked servers learn the mark with the account** (`SACCT`, field `ex`). Each
  server asks the login service itself.
- **Open sessions stay** when somebody is disabled centrally.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| Equal name means equal person | nothing to set up | whoever gets the name in the directory takes over the account here |
| Central accounts named `alice@ldap` | no mix-up is possible | nobody can use the name as a nick with protection; ugly for the main use |
| A program or plugin that ferrixd calls for each login | any service could be used | a second program sees all passwords and has to be written, run and secured by every operator; plugins cannot wait for an answer without holding up others |
| Checking signed tokens (JWT) in ferrixd | works while the provider is down | needs key download and rotation and several signature algorithms; a revoked token stays good until it ends |
| LDAP: search with a service account, then bind | names need not be part of the DN; groups can be checked | one more secret on the server and a much larger part of LDAP to write; can be added later |
| LDAP with StartTLS | some directories offer only this | the start is not encrypted, and mistakes there have leaked passwords before; `ldaps://` is common |
| Ending sessions when somebody is disabled | takes effect at once | needs a message from the provider or regular questions about everybody, and an outage could log out the whole network |

## Consequences

- **Good:** a mistake in one login service cannot open accounts of another.
- **Good:** servers before 1.18 stay compatible. An account without a password is
  one that nobody can log in to there.
- **Bad:** an account that was handed over and still has a password can be used with
  it on servers before 1.18, so all servers should be updated first.
- **Bad:** `SCRAM-SHA-256` does not work with a directory. The server has to say so
  to let clients try `PLAIN`, which shows which names have no local password.
- **Bad:** if the login service is down, nobody can log in newly with it. Accounts
  with a password here are not affected.
- **Follow-up:** login with a provider in the web client; search and groups in LDAP.
