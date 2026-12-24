//! Passwords, keys and salts for tests, made up anew in every run: none is
//! written down in the source. (Also included by the tests in `tests/`.)

#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// The secret called `label`: the same one for the whole run, another one for
/// every other label.
pub(crate) fn pw(label: &str) -> &'static str {
    static SECRETS: LazyLock<Mutex<HashMap<String, &'static str>>> = LazyLock::new(Mutex::default);
    let mut secrets = SECRETS.lock().unwrap();
    if let Some(secret) = secrets.get(label) {
        return secret;
    }
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).unwrap();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let secret: &'static str = Box::leak(hex.into_boxed_str());
    secrets.insert(label.to_owned(), secret);
    secret
}
