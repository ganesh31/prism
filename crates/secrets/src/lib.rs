//! Secrets live only in the OS keychain, under service `prism`
//! (docs/adr/0003): macOS Keychain, Windows Credential Manager, or Secret
//! Service on Linux. Nothing secret goes to config files, logs or SQLite.
//!
//! Both the engine and the desktop app use this crate: the engine creates
//! the local API key on first run, and the app reads the same entry.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
pub use secrecy::{ExposeSecret, SecretString};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};

/// The keychain service every Prism secret is stored under.
pub const SERVICE: &str = "prism";

/// The secrets Prism knows about, as `<owner>.<field>` account names.
pub mod names {
    pub const ENGINE_API_KEY: &str = "engine.api_key";
    pub const DHAN_SANDBOX_CLIENT_ID: &str = "dhan_sandbox.client_id";
    pub const DHAN_SANDBOX_ACCESS_TOKEN: &str = "dhan_sandbox.access_token";
    pub const NUVAMA_API_KEY: &str = "nuvama.api_key";
    pub const NUVAMA_API_SECRET: &str = "nuvama.api_secret";
    pub const NUVAMA_SESSION_TOKEN: &str = "nuvama.session_token";

    pub const ALL: &[&str] = &[
        ENGINE_API_KEY,
        DHAN_SANDBOX_CLIENT_ID,
        DHAN_SANDBOX_ACCESS_TOKEN,
        NUVAMA_API_KEY,
        NUVAMA_API_SECRET,
        NUVAMA_SESSION_TOKEN,
    ];
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("the OS keychain is unavailable: {reason}. {fix}")]
    Unavailable { reason: String, fix: &'static str },
    #[error("{0:?} is not a Prism secret; known names: {known}", known = names::ALL.join(", "))]
    UnknownName(String),
    #[error("keychain error: {0}")]
    Store(String),
}

pub type SecretResult<T> = Result<T, SecretError>;

/// A known secret name such as `dhan_sandbox.access_token`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SecretName(&'static str);

impl SecretName {
    pub fn parse(s: &str) -> SecretResult<Self> {
        names::ALL
            .iter()
            .find(|n| **n == s)
            .map(|n| Self(n))
            .ok_or_else(|| SecretError::UnknownName(s.to_owned()))
    }

    pub fn as_str(&self) -> &'static str {
        self.0
    }

    pub fn all() -> impl Iterator<Item = SecretName> {
        names::ALL.iter().map(|n| SecretName(n))
    }
}

impl fmt::Display for SecretName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.0)
    }
}

/// Where secrets are kept: the OS keychain, or memory in unit tests.
pub trait SecretStore: Send + Sync {
    fn get(&self, name: SecretName) -> SecretResult<Option<SecretString>>;
    fn set(&self, name: SecretName, value: &SecretString) -> SecretResult<()>;
    /// `true` if there was a value to delete.
    fn delete(&self, name: SecretName) -> SecretResult<bool>;
}

/// The OS keychain.
pub struct KeychainStore;

#[cfg(target_os = "linux")]
const FIX: &str = "Start and unlock a Secret Service keyring (GNOME Keyring or KWallet) in this desktop session, then run prism-engine again.";
#[cfg(target_os = "macos")]
const FIX: &str = "Unlock your login keychain in Keychain Access, then run prism-engine again.";
#[cfg(target_os = "windows")]
const FIX: &str =
    "Make sure Windows Credential Manager is available for this user, then run prism-engine again.";
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
const FIX: &str = "Prism needs macOS, Windows or Linux with a Secret Service keyring.";

impl KeychainStore {
    /// Opens the keychain and proves it answers, so a missing keychain is
    /// found at startup rather than at the first login.
    pub fn open() -> SecretResult<Self> {
        if let Err(e) = keyring::Entry::store_status() {
            return Err(unavailable(e));
        }
        let store = Self;
        store.get(SecretName(names::ENGINE_API_KEY))?;
        Ok(store)
    }

    fn entry(name: SecretName) -> SecretResult<keyring::Entry> {
        keyring::Entry::new(SERVICE, name.as_str()).map_err(classify)
    }
}

fn unavailable(e: &keyring::Error) -> SecretError {
    SecretError::Unavailable {
        reason: e.to_string(),
        fix: FIX,
    }
}

/// Sorts keychain errors into "the keychain is not there" and the rest.
fn classify(e: keyring::Error) -> SecretError {
    match e {
        keyring::Error::NoStorageAccess(_)
        | keyring::Error::PlatformFailure(_)
        | keyring::Error::NoDefaultStore => unavailable(&e),
        other => SecretError::Store(other.to_string()),
    }
}

impl SecretStore for KeychainStore {
    fn get(&self, name: SecretName) -> SecretResult<Option<SecretString>> {
        match Self::entry(name)?.get_password() {
            Ok(v) => Ok(Some(SecretString::from(v))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(classify(e)),
        }
    }

    fn set(&self, name: SecretName, value: &SecretString) -> SecretResult<()> {
        Self::entry(name)?
            .set_password(value.expose_secret())
            .map_err(classify)
    }

    fn delete(&self, name: SecretName) -> SecretResult<bool> {
        match Self::entry(name)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(classify(e)),
        }
    }
}

/// Secrets in memory, for unit tests.
#[derive(Default)]
pub struct MemoryStore(Mutex<HashMap<SecretName, SecretString>>);

impl SecretStore for MemoryStore {
    fn get(&self, name: SecretName) -> SecretResult<Option<SecretString>> {
        Ok(self.lock().get(&name).cloned())
    }

    fn set(&self, name: SecretName, value: &SecretString) -> SecretResult<()> {
        self.lock().insert(name, value.clone());
        Ok(())
    }

    fn delete(&self, name: SecretName) -> SecretResult<bool> {
        Ok(self.lock().remove(&name).is_some())
    }
}

impl MemoryStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SecretName, SecretString>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A new local API key: 32 random bytes from the OS, base64url-encoded.
pub fn generate_api_key() -> SecretResult<SecretString> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| SecretError::Store(format!("OS random source: {e}")))?;
    Ok(SecretString::from(URL_SAFE_NO_PAD.encode(bytes)))
}

/// The engine's API key, created and stored on first run.
pub fn load_or_create_api_key(store: &dyn SecretStore) -> SecretResult<SecretString> {
    let name = SecretName(names::ENGINE_API_KEY);
    if let Some(key) = store.get(name)?.filter(|k| !k.expose_secret().is_empty()) {
        return Ok(key);
    }
    let key = generate_api_key()?;
    store.set(name, &key)?;
    Ok(key)
}

/// The engine's API key if the engine has created one; for the app.
pub fn read_api_key(store: &dyn SecretStore) -> SecretResult<Option<SecretString>> {
    Ok(store
        .get(SecretName(names::ENGINE_API_KEY))?
        .filter(|k| !k.expose_secret().is_empty()))
}

/// Compares a presented key with the real one in constant time, so the
/// time taken says nothing about how much of the key matched.
pub fn keys_match(presented: &str, expected: &SecretString) -> bool {
    let a = presented.as_bytes();
    let b = expected.expose_secret().as_bytes();
    if a.len() != b.len() || b.is_empty() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_names_parse() {
        assert_eq!(
            SecretName::parse("dhan_sandbox.access_token")
                .unwrap()
                .as_str(),
            "dhan_sandbox.access_token"
        );
        for n in [
            "nuvama.api_key",
            "nuvama.api_secret",
            "nuvama.session_token",
        ] {
            assert_eq!(SecretName::parse(n).unwrap().as_str(), n);
        }
        let err = SecretName::parse("dhan.access_token").unwrap_err();
        assert!(err.to_string().contains("engine.api_key"));
        assert_eq!(SecretName::all().count(), names::ALL.len());
    }

    #[test]
    fn api_key_is_created_once_then_reused() {
        let store = MemoryStore::default();
        assert!(read_api_key(&store).unwrap().is_none());
        let first = load_or_create_api_key(&store).unwrap();
        let again = load_or_create_api_key(&store).unwrap();
        assert_eq!(first.expose_secret(), again.expose_secret());
        assert_eq!(
            read_api_key(&store).unwrap().unwrap().expose_secret(),
            first.expose_secret()
        );
    }

    #[test]
    fn empty_stored_key_is_replaced() {
        let store = MemoryStore::default();
        let name = SecretName::parse(names::ENGINE_API_KEY).unwrap();
        store.set(name, &SecretString::from("")).unwrap();
        assert!(read_api_key(&store).unwrap().is_none());
        assert_eq!(
            load_or_create_api_key(&store)
                .unwrap()
                .expose_secret()
                .len(),
            43
        );
    }

    #[test]
    fn generated_keys_are_32_random_bytes_in_base64url() {
        let a = generate_api_key().unwrap();
        let b = generate_api_key().unwrap();
        assert_ne!(a.expose_secret(), b.expose_secret());
        let decoded = URL_SAFE_NO_PAD.decode(a.expose_secret()).unwrap();
        assert_eq!(decoded.len(), 32);
        assert!(
            a.expose_secret()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn key_comparison() {
        let key = SecretString::from("abcdef");
        assert!(keys_match("abcdef", &key));
        assert!(!keys_match("abcdeg", &key));
        assert!(!keys_match("abc", &key));
        assert!(!keys_match("", &SecretString::from("")));
    }

    #[test]
    fn secrets_do_not_print() {
        let key = SecretString::from("super-secret-token");
        assert!(!format!("{key:?}").contains("super-secret-token"));
    }

    #[test]
    fn memory_store_set_get_delete() {
        let store = MemoryStore::default();
        let name = SecretName::parse(names::DHAN_SANDBOX_CLIENT_ID).unwrap();
        assert!(!store.delete(name).unwrap());
        store.set(name, &SecretString::from("1000000001")).unwrap();
        assert_eq!(
            store.get(name).unwrap().unwrap().expose_secret(),
            "1000000001"
        );
        assert!(store.delete(name).unwrap());
        assert!(store.get(name).unwrap().is_none());
    }

    #[test]
    fn missing_keychain_is_unavailable_with_a_fix() {
        for e in [
            keyring::Error::NoDefaultStore,
            keyring::Error::NoStorageAccess("no Secret Service on the session bus".into()),
            keyring::Error::PlatformFailure("dbus closed".into()),
        ] {
            let err = classify(e);
            assert!(matches!(err, SecretError::Unavailable { .. }), "{err}");
            assert!(err.to_string().contains(FIX));
        }
        let other = classify(keyring::Error::BadEncoding(vec![0xff]));
        assert!(matches!(other, SecretError::Store(_)));
    }
}
