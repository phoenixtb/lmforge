//! Tauri commands for the list of engines (`ui/src/lib/connections.ts`).
//!
//! The page can hand a key over and learn whether there is one. No command
//! returns a key.

use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::connections::{normalize, Connection, Connections, LOCAL_ENGINE};
use crate::engine_client::EngineClient;
use crate::keys::Keys;
use crate::probe::{probe, Probe};
use crate::Engine;

#[derive(Serialize)]
pub struct Overview {
    local: &'static str,
    active: Connection,
    all: Vec<Connection>,
    /// Whether requests to the engine in use carry a key.
    has_key: bool,
    /// Something is wrong with the saved list.
    problem: Option<String>,
}

/// Where a key ended up.
#[derive(Serialize)]
pub struct SavedKey {
    /// Why the key lasts only until the app closes; `None` if it is in the key store.
    only_until_closed: Option<String>,
}

/// Run a call that may wait for the user to unlock the key store.
async fn with_keys<T: Send + 'static>(
    keys: &Arc<Keys>,
    call: impl FnOnce(&Keys) -> T + Send + 'static,
) -> Result<T, String> {
    let keys = Arc::clone(keys);
    tauri::async_runtime::spawn_blocking(move || call(&keys))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn connections(connections: State<'_, Connections>, engine: Engine<'_>) -> Overview {
    Overview {
        local: LOCAL_ENGINE,
        active: connections.active(),
        all: connections.list(),
        has_key: engine.has_key(),
        problem: connections.problem.clone(),
    }
}

/// Add a connection, or change the one at `previous`. The page loads again if it was in use.
#[tauri::command]
pub async fn save_connection(
    connections: State<'_, Connections>,
    keys: State<'_, Arc<Keys>>,
    engine: Engine<'_>,
    previous: Option<String>,
    name: String,
    address: String,
) -> Result<Connection, String> {
    let saved = connections.save(previous.as_deref(), &name, &address)?;
    if let Some(previous) = previous.filter(|previous| *previous != saved.address) {
        forget_key(&keys, previous.clone()).await?;
        if engine.address() == previous {
            engine.connect(&saved.address, None);
        }
    }
    Ok(saved)
}

#[tauri::command]
pub async fn remove_connection(
    connections: State<'_, Connections>,
    keys: State<'_, Arc<Keys>>,
    engine: Engine<'_>,
    address: String,
) -> Result<(), String> {
    connections.remove(&address)?;
    if engine.address() == address && address != LOCAL_ENGINE {
        let key = with_keys(&keys, |keys| keys.get(LOCAL_ENGINE)).await?;
        engine.connect(LOCAL_ENGINE, key);
    }
    forget_key(&keys, address).await
}

async fn forget_key(keys: &Arc<Keys>, address: String) -> Result<(), String> {
    let shown = address.clone();
    with_keys(keys, move |keys| keys.delete(&address))
        .await?
        .map_err(|e| format!("The key for {shown} is still in the key store: {e}"))
}

/// Use this engine from now on. The page loads again afterwards.
#[tauri::command]
pub async fn use_connection(
    connections: State<'_, Connections>,
    keys: State<'_, Arc<Keys>>,
    engine: Engine<'_>,
    address: String,
) -> Result<(), String> {
    let address = connections.activate(&address)?.address;
    let of = address.clone();
    let key = with_keys(&keys, move |keys| keys.get(&of)).await?;
    // The store may have waited for the user, who may have switched again meanwhile.
    if connections.active().address == address {
        engine.connect(&address, key);
    }
    Ok(())
}

/// Try an address. Without a key, the saved one for exactly this address is used.
#[tauri::command]
pub async fn test_connection(
    keys: State<'_, Arc<Keys>>,
    engine: Engine<'_>,
    address: String,
    key: Option<String>,
) -> Result<Probe, String> {
    let address = normalize(&address)?;
    let of = address.clone();
    let key = match key {
        Some(key) => Some(key),
        None => with_keys(&keys, move |keys| keys.get(&of)).await?,
    };
    Ok(probe(&engine, &address, key.as_deref()).await)
}

/// Keep the key of the engine at this address, and use it if that engine is in use.
#[tauri::command]
pub async fn save_key(
    keys: State<'_, Arc<Keys>>,
    engine: State<'_, Arc<EngineClient>>,
    address: String,
    key: String,
) -> Result<SavedKey, String> {
    engine.set_key(&address, &key);
    let only_until_closed = with_keys(&keys, move |keys| keys.set(&address, &key))
        .await?
        .err();
    Ok(SavedKey { only_until_closed })
}
