//! Keys of engines, in the key store of the operating system: Keychain, Windows
//! Credential Manager, or a Secret Service such as GNOME Keyring on Linux.
//!
//! Calls may wait for the user, who is asked to unlock the store. Never call them
//! on an async thread.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Where keys are kept by the operating system.
pub trait Store: Send + Sync {
    fn get(&self, address: &str) -> Result<Option<String>, String>;
    fn set(&self, address: &str, key: &str) -> Result<(), String>;
    fn delete(&self, address: &str) -> Result<(), String>;
}

/// The store of the operating system. Entries have the address of the engine as user name.
pub struct SystemStore {
    /// Name of the entries, seen in the store's own app.
    pub service: String,
}

impl SystemStore {
    fn entry(&self, address: &str) -> keyring::Result<keyring::Entry> {
        keyring::Entry::new(&self.service, address)
    }
}

impl Store for SystemStore {
    fn get(&self, address: &str) -> Result<Option<String>, String> {
        match self.entry(address).and_then(|entry| entry.get_password()) {
            Ok(key) => Ok(Some(key)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set(&self, address: &str, key: &str) -> Result<(), String> {
        self.entry(address)
            .and_then(|entry| entry.set_password(key))
            .map_err(|e| e.to_string())
    }

    fn delete(&self, address: &str) -> Result<(), String> {
        match self
            .entry(address)
            .and_then(|entry| entry.delete_credential())
        {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

pub struct Keys {
    store: Box<dyn Store>,
    /// Keys the store did not take. They last until the app closes.
    unsaved: Mutex<HashMap<String, String>>,
}

impl Keys {
    pub fn new(store: impl Store + 'static) -> Self {
        Self {
            store: Box::new(store),
            unsaved: Mutex::default(),
        }
    }

    /// The key for this address. A store that gives none away is like one without
    /// it: the engine refuses, and the page asks for the key.
    pub fn get(&self, address: &str) -> Option<String> {
        if let Some(key) = self.unsaved().get(address) {
            return Some(key.clone());
        }
        self.store.get(address).unwrap_or_else(|e| {
            eprintln!("The key store did not give the key for {address}: {e}");
            None
        })
    }

    /// Keep the key. The error says why it lasts only until the app closes.
    pub fn set(&self, address: &str, key: &str) -> Result<(), String> {
        let saved = self.store.set(address, key);
        match saved {
            Ok(()) => self.unsaved().remove(address),
            Err(_) => self.unsaved().insert(address.into(), key.into()),
        };
        saved
    }

    pub fn delete(&self, address: &str) -> Result<(), String> {
        self.unsaved().remove(address);
        self.store.delete(address)
    }

    fn unsaved(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.unsaved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A store that can be locked. The tests must not touch the real one.
    #[derive(Default)]
    struct Fake {
        entries: Mutex<HashMap<String, String>>,
        locked: Mutex<bool>,
    }

    impl Fake {
        fn open(&self) -> Result<MutexGuard<'_, HashMap<String, String>>, String> {
            if *self.locked.lock().unwrap() {
                return Err("locked".into());
            }
            Ok(self.entries.lock().unwrap())
        }
    }

    impl Store for Arc<Fake> {
        fn get(&self, address: &str) -> Result<Option<String>, String> {
            Ok(self.open()?.get(address).cloned())
        }
        fn set(&self, address: &str, key: &str) -> Result<(), String> {
            self.open()?.insert(address.into(), key.into());
            Ok(())
        }
        fn delete(&self, address: &str) -> Result<(), String> {
            self.open()?.remove(address);
            Ok(())
        }
    }

    #[test]
    fn a_key_belongs_to_one_address() {
        let keys = Keys::new(Arc::new(Fake::default()));
        keys.set("http://a:1", "key").unwrap();
        assert_eq!(keys.get("http://a:1").as_deref(), Some("key"));
        assert_eq!(keys.get("http://b:1"), None);
        keys.delete("http://a:1").unwrap();
        assert_eq!(keys.get("http://a:1"), None);
    }

    /// Needs a real key store: CI runs it on Windows, where every logged-in user has one.
    #[test]
    #[ignore = "writes to the key store of this computer"]
    fn the_store_of_the_operating_system_keeps_a_key_until_it_is_deleted() {
        let app = || {
            Keys::new(SystemStore {
                service: "com.lmforge.app.unit-test".into(),
            })
        };
        let address = format!("http://test-{}:1", std::process::id());
        assert_eq!(app().get(&address), None);
        app().set(&address, "first").unwrap();
        app().set(&address, "k\u{e4}y-2").unwrap();
        // A new `Keys` each time, so that nothing comes from memory.
        assert_eq!(app().get(&address).as_deref(), Some("k\u{e4}y-2"));
        assert_eq!(app().get("http://other:1"), None);
        app().delete(&address).unwrap();
        assert_eq!(app().get(&address), None);
        app().delete(&address).unwrap();
    }

    #[test]
    fn without_a_store_a_key_lasts_until_the_app_closes() {
        let fake = Arc::new(Fake::default());
        *fake.locked.lock().unwrap() = true;
        let keys = Keys::new(Arc::clone(&fake));
        assert_eq!(keys.set("http://a:1", "key").unwrap_err(), "locked");
        assert_eq!(keys.get("http://a:1").as_deref(), Some("key"));

        let restarted = Keys::new(Arc::clone(&fake));
        assert_eq!(restarted.get("http://a:1"), None);
    }

    #[test]
    fn a_key_the_store_took_later_replaces_the_one_in_memory() {
        let fake = Arc::new(Fake::default());
        *fake.locked.lock().unwrap() = true;
        let keys = Keys::new(Arc::clone(&fake));
        keys.set("http://a:1", "old").unwrap_err();
        *fake.locked.lock().unwrap() = false;
        keys.set("http://a:1", "new").unwrap();
        assert_eq!(keys.get("http://a:1").as_deref(), Some("new"));
        assert_eq!(fake.entries.lock().unwrap()["http://a:1"], "new");
    }
}
