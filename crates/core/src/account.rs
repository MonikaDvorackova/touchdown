//! The ChatGPT sign-in on this computer. Its tokens change with every renewal, so only one program at a
//! time may renew them.

use crate::Result;
use crate::config::Home;
use crate::redact::learn;
use touchdown_models::chatgpt::Account;
use touchdown_models::{Error, ErrorKind};

const FILE: &str = "chatgpt.json";
const LOCK: &str = "chatgpt.lock";

pub fn load(home: &Home) -> Account {
    let a: Account =
        std::fs::read(home.path(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    known(&a);
    a
}

/// The tokens change while the program runs, and must stay out of every conversation.
fn known(a: &Account) {
    [&a.access, &a.refresh].into_iter().for_each(|t| learn(t));
}

pub fn save(home: &Home, a: &Account) -> Result<()> {
    known(a);
    home.write_private(FILE, &serde_json::to_string_pretty(a).map_err(|e| e.to_string())?)
}

/// A sign-in that is good for at least a few minutes.
pub fn ready(home: &Home) -> Result<Account, Error> {
    let none =
        || Error::new(ErrorKind::Auth, "You are not signed in with ChatGPT. Run `touchdown login chatgpt`.");
    let a = load(home);
    if !a.signed_in() {
        return Err(none());
    }
    if !a.is_old() {
        return Ok(a);
    }
    let io = |m: String| Error::new(ErrorKind::Invalid, m);
    let _lock = home.lock(LOCK).map_err(io)?;
    // Another window may have renewed it while we waited.
    let a = load(home);
    if !a.signed_in() {
        return Err(none());
    }
    if !a.is_old() {
        return Ok(a);
    }
    let new = a.renew()?;
    save(home, &new).map_err(io)?;
    Ok(new)
}

/// Signs out here and at ChatGPT. Returns false if there was nothing to end.
pub fn sign_out(home: &Home) -> Result<bool> {
    let _lock = home.lock(LOCK)?;
    let a = load(home);
    if !a.signed_in() {
        return Ok(false);
    }
    let told = a.sign_out();
    // The names of this computer and program stay, so the next sign-in is recognised.
    save(home, &Account { host: a.host, client: a.client, ..Default::default() })?;
    told.map(|_| true)
        .map_err(|e| format!("Signed out on this computer, but ChatGPT was not told: {}", e.message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_hidden_from_the_moment_they_are_known() {
        let home = Home(std::env::temp_dir().join(format!("td-account-{}", std::process::id())));
        let a = Account {
            access: "access-token-1".into(),
            refresh: "refresh-token-1".into(),
            ..Default::default()
        };
        save(&home, &a).unwrap();
        let text = std::fs::read_to_string(home.path(FILE)).unwrap().replace("token-1", "token-2");
        home.write_private(FILE, &text).unwrap();
        load(&home);
        let r = crate::redact::Redactor::default();
        for t in ["access-token-1", "refresh-token-1", "access-token-2", "refresh-token-2"] {
            assert_eq!(r.clean(t), "[hidden secret]", "{t}");
        }
        std::fs::remove_dir_all(&home.0).unwrap();
    }
}
