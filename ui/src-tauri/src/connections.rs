//! The engines the user added, and which one is in use.
//!
//! Kept in `connections.json` in the app's config folder. Keys are not in it
//! (`keys.rs`). An engine is known by its address: a key belongs to an address,
//! so a changed address never takes the key of the old one along.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

pub const LOCAL_ENGINE: &str = "http://127.0.0.1:11430";
const LOCAL_NAME: &str = "This computer";
const DEFAULT_PORT: u16 = 11430;
const HTTPS_PORT: u16 = 11443;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub name: String,
    /// Normalized, see [`normalize`].
    pub address: String,
    /// Fingerprint of the only certificate to accept. Without one, the
    /// certificate must be of an authority this computer trusts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
}

/// The content of `connections.json`. The engine on this computer is not in it.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// `None` is the engine on this computer.
    active: Option<String>,
    connections: Vec<Connection>,
}

pub struct Connections {
    path: PathBuf,
    saved: Mutex<Saved>,
    /// Something the user should know about the file.
    pub problem: Option<String>,
}

impl Connections {
    /// Read the file. One that cannot be understood is kept under another name.
    pub fn load(path: PathBuf) -> Self {
        let (saved, problem) = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Saved::default(), None),
            Err(e) => {
                let problem = format!("Cannot read the connections in {}: {e}", path.display());
                (Saved::default(), Some(problem))
            }
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(saved) => (saved, None),
                Err(e) => (Saved::default(), Some(set_aside(&path, &e))),
            },
        };
        Self {
            path,
            saved: Mutex::new(saved),
            problem,
        }
    }

    /// The engine on this computer, then the added ones.
    pub fn list(&self) -> Vec<Connection> {
        let mut all = vec![local()];
        all.extend(self.saved().connections.iter().cloned());
        all
    }

    pub fn active(&self) -> Connection {
        let saved = self.saved();
        let active = saved.active.as_ref();
        saved
            .connections
            .iter()
            .find(|c| Some(&c.address) == active)
            .cloned()
            .unwrap_or_else(local)
    }

    /// Add a connection, or replace the one at `previous`.
    pub fn save(
        &self,
        previous: Option<&str>,
        name: &str,
        address: &str,
        certificate: Option<String>,
    ) -> Result<Connection, String> {
        let address = normalize(address)?;
        let name = name.trim();
        let connection = Connection {
            name: if name.is_empty() {
                display_address(&address).to_string()
            } else {
                name.to_string()
            },
            certificate: certificate.filter(|_| address.starts_with("https:")),
            address,
        };
        let taken = |c: &Connection| {
            c.address == connection.address && previous != Some(c.address.as_str())
        };
        if let Some(other) = self.list().into_iter().find(taken) {
            return Err(format!("\"{}\" already has this address.", other.name));
        }
        self.change(|saved| {
            let Some(previous) = previous else {
                saved.connections.push(connection.clone());
                return Ok(());
            };
            let place = saved.connections.iter_mut().find(|c| c.address == previous);
            *place.ok_or("This connection is not in the list any more.")? = connection.clone();
            if saved.active.as_deref() == Some(previous) {
                saved.active = Some(connection.address.clone());
            }
            Ok(())
        })?;
        Ok(connection)
    }

    /// Forget a connection. If it was in use, the engine on this computer is next.
    pub fn remove(&self, address: &str) -> Result<(), String> {
        self.change(|saved| {
            saved.connections.retain(|c| c.address != address);
            saved.active.take_if(|active| active == address);
            Ok(())
        })
    }

    pub fn activate(&self, address: &str) -> Result<Connection, String> {
        let connection = self
            .list()
            .into_iter()
            .find(|c| c.address == address)
            .ok_or("This connection is not in the list any more.")?;
        self.change(|saved| {
            saved.active = (address != LOCAL_ENGINE).then(|| address.to_string());
            Ok(())
        })?;
        Ok(connection)
    }

    /// Change the list in memory only if the file could be written.
    fn change(&self, edit: impl FnOnce(&mut Saved) -> Result<(), String>) -> Result<(), String> {
        let mut saved = self.saved();
        let mut next = Saved {
            active: saved.active.clone(),
            connections: saved.connections.clone(),
        };
        edit(&mut next)?;
        write(&self.path, &next)
            .map_err(|e| format!("Cannot save {}: {e}", self.path.display()))?;
        *saved = next;
        Ok(())
    }

    fn saved(&self) -> MutexGuard<'_, Saved> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn local() -> Connection {
    Connection {
        name: LOCAL_NAME.to_string(),
        address: LOCAL_ENGINE.to_string(),
        certificate: None,
    }
}

/// Written beside the file and moved over it, so that a crash leaves the old or the new one.
fn write(path: &Path, saved: &Saved) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let new = path.with_extension("json.new");
    std::fs::write(&new, serde_json::to_vec_pretty(saved)?)?;
    std::fs::rename(new, path)
}

fn set_aside(path: &Path, error: &serde_json::Error) -> String {
    let aside = (1..)
        .map(|n| path.with_extension(format!("damaged-{n}.json")))
        .find(|p| !p.exists())
        .expect("a free name");
    let kept = match std::fs::rename(path, &aside) {
        Ok(()) => format!("It is kept as {}.", aside.display()),
        Err(e) => format!("It could not be renamed: {e}."),
    };
    format!("The list of connections was damaged ({error}). {kept}")
}

/// `host:port`, without the scheme.
fn display_address(address: &str) -> &str {
    address.split_once("://").map_or(address, |(_, rest)| rest)
}

/// The address requests are built from: scheme, host, port, maybe a path; no slash at the end.
///
/// Accepts what people have at hand: a host name alone, or the address of the dashboard.
pub fn normalize(input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Enter an address.".into());
    }
    let has_scheme = input.contains("://");
    let full = if has_scheme {
        input.to_string()
    } else {
        format!("http://{input}")
    };
    let mut url =
        reqwest::Url::parse(&full).map_err(|e| format!("This is not an address: {e}."))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("The address must start with http:// or https://.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Leave user name and password out of the address.".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("Leave out everything after ? or #.".into());
    }
    if !has_scheme && url.port() == Some(HTTPS_PORT) {
        let _ = url.set_scheme("https");
    }
    // Only without a scheme: "https://engine.example.com" means port 443.
    if !has_scheme && url.port().is_none() {
        let _ = url.set_port(Some(DEFAULT_PORT));
    }
    let address = url.as_str().trim_end_matches('/');
    Ok(address
        .strip_suffix("/ui")
        .unwrap_or(address)
        .trim_end_matches('/')
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "http://192.168.1.20:11430";

    /// A folder of its own for each test, removed afterwards.
    struct Folder(PathBuf);

    impl Folder {
        fn new(test: &str) -> Self {
            let name = format!("lmforge-ui-{test}-{}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
        fn load(&self) -> Connections {
            Connections::load(self.file())
        }
        /// The folder does not exist at first, as on a new computer.
        fn file(&self) -> PathBuf {
            self.0.join("connections.json")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn names(connections: &Connections) -> Vec<String> {
        connections.list().into_iter().map(|c| c.name).collect()
    }

    #[test]
    fn connections_and_the_one_in_use_survive_a_restart() {
        let folder = Folder::new("restart");
        let connections = folder.load();
        assert_eq!(connections.active(), local());
        connections
            .save(None, " Server ", "192.168.1.20 ", None)
            .unwrap();
        connections
            .save(None, "", "https://gpu.lan/", None)
            .unwrap();
        connections.activate(SERVER).unwrap();

        let again = folder.load();
        assert_eq!(names(&again), ["This computer", "Server", "gpu.lan"]);
        assert_eq!(again.active().address, SERVER);
        assert_eq!(again.problem, None);
    }

    #[test]
    fn this_computer_cannot_be_removed_or_replaced() {
        let folder = Folder::new("local");
        let connections = folder.load();
        connections.remove(LOCAL_ENGINE).unwrap();
        assert!(
            connections
                .save(Some(LOCAL_ENGINE), "x", "other", None)
                .is_err()
        );
        assert!(connections.save(None, "again", "127.0.0.1", None).is_err());
        assert_eq!(names(&connections), ["This computer"]);
    }

    #[test]
    fn removing_the_engine_in_use_goes_back_to_this_computer() {
        let folder = Folder::new("remove");
        let connections = folder.load();
        connections.save(None, "Server", SERVER, None).unwrap();
        connections.activate(SERVER).unwrap();
        connections.remove(SERVER).unwrap();
        assert_eq!(connections.active(), local());
        assert!(connections.activate(SERVER).is_err());
        // Added again, it is not in use by itself.
        connections.save(None, "Server", SERVER, None).unwrap();
        assert_eq!(folder.load().active(), local());
    }

    #[test]
    fn an_edited_connection_stays_in_its_place_and_in_use() {
        let folder = Folder::new("edit");
        let connections = folder.load();
        connections.save(None, "Server", SERVER, None).unwrap();
        connections.save(None, "Other", "other", None).unwrap();
        connections.activate(SERVER).unwrap();
        connections.save(Some(SERVER), "Big", "big", None).unwrap();
        assert_eq!(names(&connections), ["This computer", "Big", "Other"]);
        assert_eq!(connections.active().address, "http://big:11430");
        let taken = connections.save(Some("http://big:11430"), "Big", "other", None);
        assert_eq!(taken.unwrap_err(), "\"Other\" already has this address.");
    }

    #[test]
    fn a_trusted_certificate_survives_a_restart_and_belongs_to_https() {
        let folder = Folder::new("certificate");
        let connections = folder.load();
        let certificate = Some("AB:CD".to_string());
        for (address, kept) in [("https://gpu:11443", true), ("http://gpu:11430", false)] {
            let saved = connections.save(None, "", address, certificate.clone());
            assert_eq!(saved.unwrap().certificate.is_some(), kept);
        }
        assert_eq!(folder.load().list()[1].certificate, certificate);
    }

    #[test]
    fn a_damaged_file_is_kept_aside_and_named() {
        let folder = Folder::new("damaged");
        std::fs::create_dir_all(&folder.0).unwrap();
        for n in 1..=2 {
            std::fs::write(folder.file(), "{ not json").unwrap();
            let connections = folder.load();
            assert_eq!(names(&connections), ["This computer"]);
            let aside = folder.0.join(format!("connections.damaged-{n}.json"));
            let problem = connections.problem.unwrap();
            assert!(problem.contains(aside.to_str().unwrap()), "{problem}");
            assert_eq!(std::fs::read_to_string(aside).unwrap(), "{ not json");
        }
    }

    #[test]
    fn a_change_that_cannot_be_saved_is_not_made() {
        let folder = Folder::new("unwritable");
        std::fs::write(&folder.0, "a file where the folder should be").unwrap();
        let connections = folder.load();
        assert!(connections.save(None, "Server", SERVER, None).is_err());
        assert_eq!(names(&connections), ["This computer"]);
        std::fs::remove_file(&folder.0).unwrap();
    }

    #[test]
    fn addresses_are_accepted_as_people_type_them() {
        for (typed, address) in [
            ("gpu.lan", "http://gpu.lan:11430"),
            (" 192.168.1.20:8080 ", "http://192.168.1.20:8080"),
            ("http://192.168.1.20:11430/ui/", SERVER),
            ("http://192.168.1.20:11430/ui", SERVER),
            ("https://engine.example.com", "https://engine.example.com"),
            (
                "https://example.com/lmforge/",
                "https://example.com/lmforge",
            ),
            ("[fd00::2]", "http://[fd00::2]:11430"),
            ("192.168.1.20:11443", "https://192.168.1.20:11443"),
            ("HTTP://Server:11430", "http://server:11430"),
        ] {
            assert_eq!(normalize(typed).as_deref(), Ok(address), "{typed}");
        }
        for typed in [
            "",
            "  ",
            "ftp://server",
            "http://",
            "http://user:secret@server",
            "server?key=secret",
            "server#x",
            "two words",
        ] {
            assert!(normalize(typed).is_err(), "{typed}");
        }
    }
}
