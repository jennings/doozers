//! What a host of one kind of plugin instance remembers about the plugins' settings: the fields
//! each plugin declared in its `Describe`, and the program (or address) it declared them as, so
//! the plugin is asked again only after it changes.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime};

use doozers_types::{InstanceField, Kind};

use super::Launcher;
use crate::config::RemoteAddress;

/// How long a failed `Describe` of a plugin is remembered, so the instances of one broken plugin
/// that start together don't each wait for the same failure.
pub(crate) const FAILURE_MEMORY: std::time::Duration = std::time::Duration::from_secs(5);

/// What identifies a plugin's program: its path, size, and modification time. Reading the
/// program's contents would take seconds for a large binary, and a program that was rebuilt or
/// replaced differs in at least one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Program {
    /// The path, with symlinks resolved.
    pub(crate) path: PathBuf,
    /// The size in bytes.
    pub(crate) size: u64,
    /// When it was last modified, if the file system says.
    pub(crate) modified: Option<SystemTime>,
}

impl Program {
    /// The program at `path` as it is now.
    ///
    /// # Errors
    ///
    /// The file's metadata can't be read.
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        Ok(Self {
            path: path.to_owned(),
            size: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

#[cfg(test)]
impl Program {
    /// A program at a fixed path that differs from `fake(m)` in its size and modification time
    /// when `n != m`.
    pub(crate) fn fake(n: u64) -> Self {
        Self {
            path: PathBuf::from("/plugins/doozers-channel-irc"),
            size: n,
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(1_700_000_000 + n, 7)),
        }
    }
}

/// What identifies the program or address a plugin was asked about: another one has to be asked
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stamp {
    /// The program, or `None` if there is none.
    Binary(Option<Program>),
    /// The address of a remote plugin.
    Remote(String),
}

impl Stamp {
    /// What identifies the program of the `kind` plugin `component`, or the address `remote` of
    /// one that is remote, as they are now.
    pub(crate) async fn of(
        launcher: &Launcher,
        kind: Kind,
        component: &str,
        remote: Option<&RemoteAddress>,
    ) -> Self {
        if let Some(remote) = remote {
            return Self::Remote(remote.url.to_string());
        }
        let launcher = launcher.clone();
        let component = component.to_owned();
        let found = tokio::task::spawn_blocking(move || {
            let path = launcher.find_binary(kind, &component)?;
            Program::of(&path).ok()
        })
        .await
        .ok()
        .flatten();
        Self::Binary(found)
    }
}

/// What the host knows about one plugin's settings.
#[derive(Clone)]
struct Described {
    /// What the plugin's program (or address) was when it was asked.
    stamp: Stamp,
    /// The settings it declares, or why they aren't known.
    fields: Result<Vec<InstanceField>, String>,
    /// When it was asked.
    at: Instant,
}

/// The settings each plugin declares, by plugin name in lower case.
#[derive(Default)]
pub(crate) struct Descriptions(Mutex<BTreeMap<String, Described>>);

impl Descriptions {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Described>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether what is known of `plugin` is what `stamp` identifies and needs no asking again: it
    /// is a list of settings, or a failure too recent to ask about again.
    pub(crate) fn is_current(&self, plugin: &str, stamp: &Stamp) -> bool {
        self.lock()
            .get(&plugin.to_ascii_lowercase())
            .is_some_and(|known| {
                known.stamp == *stamp
                    && (known.fields.is_ok() || known.at.elapsed() < FAILURE_MEMORY)
            })
    }

    /// Remembers that `plugin`, as `stamp` identifies it, declares `fields` (or why it doesn't).
    pub(crate) fn record(
        &self,
        plugin: &str,
        stamp: Stamp,
        fields: Result<Vec<InstanceField>, String>,
    ) {
        self.lock().insert(
            plugin.to_ascii_lowercase(),
            Described {
                stamp,
                fields,
                at: Instant::now(),
            },
        );
    }

    /// Forgets `plugin`.
    pub(crate) fn forget(&self, plugin: &str) {
        self.lock().remove(&plugin.to_ascii_lowercase());
    }

    /// Forgets that asking about `plugin` failed, so the next look asks again.
    pub(crate) fn retry(&self, plugin: &str) {
        let mut described = self.lock();
        let key = plugin.to_ascii_lowercase();
        if described
            .get(&key)
            .is_some_and(|known| known.fields.is_err())
        {
            described.remove(&key);
        }
    }

    /// The settings `plugin` declares, or why they aren't known. `None` if it was never asked.
    pub(crate) fn fields(&self, plugin: &str) -> Option<Result<Vec<InstanceField>, String>> {
        self.lock()
            .get(&plugin.to_ascii_lowercase())
            .map(|described| described.fields.clone())
    }
}
