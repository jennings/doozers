//! Where a remote channel plugin keeps each instance's state, and which connection may use it
//! (PLAN section 7.6).
//!
//! The core gives every channel instance a random key and sends it in `Configure` on each
//! connection it opens for the instance. The plugin keeps the instance's state (the spool of
//! unacked events, its blobs, and the directory it gives the channel) in
//! `<data>/instances/<hex(sha256(key))>/`. The hash keeps the key out of paths and logs and makes
//! any key a safe name. The state survives the connection, so the next one finds the events the
//! core hadn't acked and the files the channel left.
//!
//! One connection uses a key at a time, and the newest wins. A connection that configures a key
//! another holds closes the older one, and waits for it to let go before it opens the directory:
//! the core opens one connection per instance, so the older one is stale or half open, and two
//! channels of one instance would log in twice and write one spool.
//!
//! A connection with no key (a core that predates it) gets a directory of its own,
//! `<data>/connections/<n>/`, deleted when the connection ends, as the plugin does at startup for
//! the ones a crash left behind.
//!
//! A directory is deleted when the core says the instance is gone (`Shutdown` with `forget`), and
//! when nothing has used it for [`UNUSED_AFTER`], which covers instances removed while the plugin
//! couldn't be reached.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use sha2::{Digest as _, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use crate::dirs::SDK_DIR;

/// The directory of the instances' state, inside the plugin's data directory.
const INSTANCES_DIR: &str = "instances";

/// The directory of the data directories of connections that sent no key.
pub(super) const CONNECTIONS_DIR: &str = "connections";

/// The file in the SDK's directory of an instance whose modification time says when it was last
/// used.
const MARKER: &str = "last-used";

/// The longest key a core may send. The core's keys are 16 bytes.
const MAX_KEY_LEN: usize = 256;

/// How long a directory may go unused before the sweep deletes it.
pub(super) const UNUSED_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How often the sweep runs.
pub(super) const SWEEP_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a connection waits for the older one holding its key to let go. The older one gets
/// [`super::DRAIN_TIMEOUT`] to stop its server and the same to stop its channel's tasks.
const TAKEOVER_TIMEOUT: Duration = Duration::from_secs(15);

/// The directory a remote channel plugin serving `data_dir` keeps the state of the instance the
/// core configured with `instance_key` in.
pub(crate) fn instance_dir(data_dir: &Path, instance_key: &[u8]) -> PathBuf {
    data_dir.join(INSTANCES_DIR).join(hash(instance_key))
}

/// `sha256(key)` as lowercase hex.
fn hash(key: &[u8]) -> String {
    Sha256::digest(key)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Whether `name` is a name [`hash`] makes.
fn is_hash(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// The instances' directories and who uses them.
#[derive(Debug)]
pub(crate) struct Instances {
    data_dir: PathBuf,
    /// The keys some connection holds or waits for, by [`hash`].
    slots: Mutex<HashMap<String, Slot>>,
}

#[derive(Debug)]
struct Slot {
    /// Held for as long as a connection uses the key's directory.
    gate: Arc<AsyncMutex<()>>,
    /// The connection that asked last, and what ends it. A newer connection cancels it.
    newest: (u64, CancellationToken),
    /// The connections that hold the gate or wait for it.
    users: usize,
}

impl Instances {
    /// The instances of the plugin serving `data_dir`. Deletes the data directories of the
    /// connections that sent no key and a crash left behind.
    ///
    /// # Errors
    ///
    /// The directory of those connections can't be emptied or created.
    pub(crate) fn open(data_dir: PathBuf) -> io::Result<Arc<Self>> {
        let root = data_dir.join(CONNECTIONS_DIR);
        match std::fs::remove_dir_all(&root) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        create_private_dir(&root)?;
        create_private_dir(&data_dir.join(INSTANCES_DIR))?;
        Ok(Arc::new(Self {
            data_dir,
            slots: Mutex::default(),
        }))
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<String, Slot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whatever the plugin's data directory holds besides what the SDK itself keeps there: state
    /// from before a remote channel plugin kept it per instance. It is never read again.
    pub(crate) fn leftovers(&self) -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&self.data_dir)? {
            let entry = entry?;
            if entry.file_name() != INSTANCES_DIR && entry.file_name() != CONNECTIONS_DIR {
                found.push(entry.path());
            }
        }
        found.sort();
        Ok(found)
    }

    /// The right of connection `connection` to the state of the instance with `key` (a directory
    /// of its own for an empty key). `taken_over` is the connection's token: a newer connection
    /// for the same key cancels it. Waits for an older connection to let go, up to
    /// [`TAKEOVER_TIMEOUT`].
    ///
    /// # Errors
    ///
    /// `INVALID_ARGUMENT` for a key that is too long, `ABORTED` if a newer connection took the key
    /// while this one waited, and `UNAVAILABLE` if the older one doesn't let go in time.
    pub(crate) async fn claim(
        self: &Arc<Self>,
        key: &[u8],
        connection: u64,
        taken_over: &CancellationToken,
    ) -> Result<Claim, Status> {
        if key.is_empty() {
            return Ok(Claim {
                instances: Arc::clone(self),
                dir: self
                    .data_dir
                    .join(CONNECTIONS_DIR)
                    .join(connection.to_string()),
                key: None,
                created: false,
                guard: None,
            });
        }
        if key.len() > MAX_KEY_LEN {
            return Err(Status::invalid_argument(format!(
                "the instance key is {} bytes; the limit is {MAX_KEY_LEN}",
                key.len()
            )));
        }
        let hash = hash(key);
        let gate = {
            let mut slots = self.slots();
            let slot = slots.entry(hash.clone()).or_insert_with(|| Slot {
                gate: Arc::default(),
                newest: (connection, taken_over.clone()),
                users: 0,
            });
            if slot.newest.0 != connection {
                tracing::info!(
                    "another connection configured the same instance: closing the older"
                );
                slot.newest.1.cancel();
                slot.newest = (connection, taken_over.clone());
            }
            slot.users += 1;
            Arc::clone(&slot.gate)
        };
        // Whatever happens next, this connection stops being a user of the key.
        let mut claim = Claim {
            instances: Arc::clone(self),
            dir: self.data_dir.join(INSTANCES_DIR).join(&hash),
            key: Some(hash),
            created: false,
            guard: None,
        };
        let acquired = tokio::select! {
            biased;
            () = taken_over.cancelled() => {
                return Err(Status::aborted(
                    "another connection configured this instance while this one waited",
                ));
            }
            acquired = tokio::time::timeout(TAKEOVER_TIMEOUT, gate.lock_owned()) => acquired,
        };
        claim.guard = Some(acquired.map_err(|_| {
            Status::unavailable(
                "the connection that held this instance before hasn't stopped yet; try again",
            )
        })?);
        Ok(claim)
    }

    fn release(&self, hash: &str) {
        let mut slots = self.slots();
        if let Some(slot) = slots.get_mut(hash) {
            slot.users -= 1;
            if slot.users == 0 {
                slots.remove(hash);
            }
        }
    }

    /// Deletes the instance directories nothing has used for [`UNUSED_AFTER`] as of `now`, except
    /// those a connection holds or waits for. Returns how many it deleted.
    pub(crate) fn sweep(&self, now: SystemTime) -> usize {
        let root = self.data_dir.join(INSTANCES_DIR);
        let Ok(entries) = std::fs::read_dir(&root) else {
            return 0;
        };
        let mut deleted = 0;
        for entry in entries.flatten() {
            let (path, name) = (
                entry.path(),
                entry.file_name().to_string_lossy().into_owned(),
            );
            if name.starts_with('.') {
                // What an earlier sweep moved aside and didn't finish deleting.
                let _ = std::fs::remove_dir_all(&path);
                continue;
            }
            if !is_hash(&name) || !unused(&path, now) {
                continue;
            }
            // A connection that claims the key from here on finds no directory. Moving it aside
            // under the lock is quick; deleting it isn't, so that happens after. A connection
            // that held the key since the check above has marked it used again, so it is looked
            // at once more under the lock.
            let aside = root.join(format!(".deleting-{name}"));
            {
                let slots = self.slots();
                if slots.contains_key(&name)
                    || !unused(&path, now)
                    || std::fs::rename(&path, &aside).is_err()
                {
                    continue;
                }
            }
            match std::fs::remove_dir_all(&aside) {
                Ok(()) => {
                    deleted += 1;
                    tracing::info!(
                        instance = name,
                        "deleted the state of an instance nothing has used for {} days",
                        UNUSED_AFTER.as_secs() / 86_400
                    );
                }
                Err(e) => {
                    tracing::warn!(path = %aside.display(), "cannot delete unused state: {e}")
                }
            }
        }
        deleted
    }
}

/// Whether the directory `path` was last used at least [`UNUSED_AFTER`] before `now`. A directory
/// with no marker counts from its own modification time.
fn unused(path: &Path, now: SystemTime) -> bool {
    let modified = std::fs::metadata(path.join(SDK_DIR).join(MARKER))
        .or_else(|_| std::fs::metadata(path))
        .and_then(|meta| meta.modified());
    modified.is_ok_and(|modified| {
        now.duration_since(modified)
            .is_ok_and(|idle| idle >= UNUSED_AFTER)
    })
}

/// One connection's right to the state of one instance, held until the connection ends.
#[derive(Debug)]
pub(crate) struct Claim {
    instances: Arc<Instances>,
    dir: PathBuf,
    /// The key's hash, or `None` for a connection that sent no key.
    key: Option<String>,
    /// Whether this claim created the directory.
    created: bool,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Claim {
    /// The directory of the state.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Creates the directory if it isn't there, and marks it used now.
    ///
    /// # Errors
    ///
    /// The directory can't be created.
    pub(crate) fn create(&mut self) -> io::Result<()> {
        self.created = !self.dir.exists();
        create_private_dir(&self.dir)
    }

    /// Marks the directory used now, once the SDK's directory in it exists. A failure is logged:
    /// the state is fine, and only the sweep's idea of its age is behind.
    pub(crate) fn touch(&self) {
        let marker = self.dir.join(SDK_DIR).join(MARKER);
        if let Err(e) = std::fs::write(&marker, b"") {
            tracing::warn!(path = %marker.display(), "cannot mark an instance's state as used: {e}");
        }
    }

    /// Whether the state outlives the connection: it does for an instance with a key.
    pub(crate) fn is_kept(&self) -> bool {
        self.key.is_some()
    }

    /// Ends the claim of a connection that failed to configure: deletes the directory if the
    /// claim created it (or it has no key, so nothing else could use it), and lets go.
    pub(crate) async fn discard(self) {
        if self.created || !self.is_kept() {
            self.delete().await;
        }
    }

    /// Deletes the directory, and lets go of the key after.
    pub(crate) async fn delete(self) {
        match tokio::fs::remove_dir_all(&self.dir).await {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                tracing::warn!(path = %self.dir.display(), "cannot delete an instance's state: {e}");
            }
            _ => {}
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Let go of the gate first: the next connection for the key may be waiting, and what it
        // finds in the directory is final by now.
        self.guard.take();
        if let Some(key) = &self.key {
            self.instances.release(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instances() -> (tempfile::TempDir, Arc<Instances>) {
        let data = tempfile::tempdir().unwrap();
        let instances = Instances::open(data.path().to_owned()).unwrap();
        (data, instances)
    }

    #[test]
    fn a_key_is_hashed_into_a_safe_directory_name() {
        let data = Path::new("/data");
        let dir = instance_dir(data, b"../../etc/passwd");
        assert_eq!(dir.parent(), Some(Path::new("/data/instances")));
        let name = dir.file_name().unwrap().to_str().unwrap();
        assert!(is_hash(name), "{name}");
        // The documented construction, so a harness can predict it.
        assert_eq!(
            hash(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(instance_dir(data, b"a"), instance_dir(data, b"b"));
    }

    #[test]
    fn opening_deletes_what_a_crash_left_in_connections_and_nothing_else() {
        let data = tempfile::tempdir().unwrap();
        for leftover in ["connections/7", "instances/keep"] {
            std::fs::create_dir_all(data.path().join(leftover)).unwrap();
        }
        let instances = Instances::open(data.path().to_owned()).unwrap();
        assert!(data.path().join("connections").is_dir());
        assert!(!data.path().join("connections/7").exists());
        assert!(data.path().join("instances/keep").is_dir());
        assert!(instances.leftovers().unwrap().is_empty());
    }

    #[test]
    fn state_from_before_instances_were_keyed_is_reported() {
        let (data, instances) = instances();
        std::fs::create_dir(data.path().join("doozers-sdk")).unwrap();
        std::fs::write(data.path().join("cursor.json"), "{}").unwrap();
        assert_eq!(
            instances.leftovers().unwrap(),
            [
                data.path().join("cursor.json"),
                data.path().join("doozers-sdk")
            ]
        );
    }

    #[tokio::test]
    async fn a_key_longer_than_the_limit_is_refused() {
        let (_data, instances) = instances();
        let status = instances
            .claim(&[7; MAX_KEY_LEN + 1], 1, &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn an_empty_key_gets_a_directory_of_its_own() {
        let (data, instances) = instances();
        let claim = |connection| {
            let instances = Arc::clone(&instances);
            async move {
                instances
                    .claim(&[], connection, &CancellationToken::new())
                    .await
                    .unwrap()
            }
        };
        let (first, second) = (claim(1).await, claim(2).await);
        assert_eq!(first.dir(), data.path().join("connections/1"));
        assert_eq!(second.dir(), data.path().join("connections/2"));
        assert!(!first.is_kept());
    }

    #[tokio::test]
    async fn a_newer_connection_takes_the_key_once_the_older_lets_go() {
        let (_data, instances) = instances();
        let (old_token, new_token) = (CancellationToken::new(), CancellationToken::new());
        let old = instances.claim(b"key", 1, &old_token).await.unwrap();
        assert!(!old_token.is_cancelled());

        let waiting = tokio::spawn({
            let (instances, token) = (Arc::clone(&instances), new_token.clone());
            async move { instances.claim(b"key", 2, &token).await }
        });
        // The older connection is told to stop, and the newer one waits for it.
        tokio::time::timeout(Duration::from_secs(5), old_token.cancelled())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        assert!(!new_token.is_cancelled());

        let dir = old.dir().to_owned();
        drop(old);
        let new = waiting.await.unwrap().unwrap();
        assert_eq!(new.dir(), dir);
        drop(new);
        assert!(
            instances.slots().is_empty(),
            "nothing is remembered for a key nobody uses"
        );
    }

    #[tokio::test]
    async fn a_connection_overtaken_while_it_waits_gives_up() {
        let (_data, instances) = instances();
        let held = instances
            .claim(b"key", 1, &CancellationToken::new())
            .await
            .unwrap();
        let (second_token, third_token) = (CancellationToken::new(), CancellationToken::new());
        let second = tokio::spawn({
            let (instances, token) = (Arc::clone(&instances), second_token.clone());
            async move { instances.claim(b"key", 2, &token).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let third = tokio::spawn({
            let (instances, token) = (Arc::clone(&instances), third_token);
            async move { instances.claim(b"key", 3, &token).await }
        });
        let status = second.await.unwrap().unwrap_err();
        assert_eq!(status.code(), tonic::Code::Aborted);
        drop(held);
        let third = third.await.unwrap().unwrap();
        assert!(third.is_kept());
    }

    #[tokio::test]
    async fn a_different_key_never_waits() {
        let (_data, instances) = instances();
        let first = instances
            .claim(b"one", 1, &CancellationToken::new())
            .await
            .unwrap();
        let other = CancellationToken::new();
        let second = instances.claim(b"two", 2, &other).await.unwrap();
        assert_ne!(first.dir(), second.dir());
        assert!(!other.is_cancelled());
    }

    #[tokio::test]
    async fn a_failed_configure_deletes_only_a_directory_it_made() {
        let (_data, instances) = instances();
        let mut first = instances
            .claim(b"key", 1, &CancellationToken::new())
            .await
            .unwrap();
        first.create().unwrap();
        let dir = first.dir().to_owned();
        first.discard().await;
        assert!(!dir.exists(), "it made the directory");

        let mut made = instances
            .claim(b"key", 2, &CancellationToken::new())
            .await
            .unwrap();
        made.create().unwrap();
        // Another connection configured it before and finished: the state is the instance's.
        drop(made);
        let mut again = instances
            .claim(b"key", 3, &CancellationToken::new())
            .await
            .unwrap();
        again.create().unwrap();
        assert!(!again.created);
        again.discard().await;
        assert!(dir.exists());
    }

    #[tokio::test]
    async fn the_sweep_deletes_only_what_nothing_has_used_for_thirty_days() {
        let (data, instances) = instances();
        let make = |key: &[u8], age: Duration| {
            let dir = instance_dir(data.path(), key);
            std::fs::create_dir_all(dir.join(SDK_DIR)).unwrap();
            let marker = dir.join(SDK_DIR).join(MARKER);
            std::fs::write(&marker, "").unwrap();
            let when = SystemTime::now() - age;
            std::fs::File::options()
                .write(true)
                .open(&marker)
                .unwrap()
                .set_modified(when)
                .unwrap();
            dir
        };
        let day = Duration::from_secs(86_400);
        let stale = make(b"stale", 31 * day);
        let recent = make(b"recent", 29 * day);
        let held = make(b"held", 90 * day);
        let _claim = instances
            .claim(b"held", 1, &CancellationToken::new())
            .await
            .unwrap();
        // Not a directory the SDK made: left alone, however old.
        let foreign = data.path().join("instances/notes");
        std::fs::create_dir(&foreign).unwrap();
        // What an earlier sweep moved aside.
        let aside = data.path().join("instances/.deleting-abc");
        std::fs::create_dir(&aside).unwrap();

        let swept = {
            let instances = Arc::clone(&instances);
            tokio::task::spawn_blocking(move || instances.sweep(SystemTime::now()))
                .await
                .unwrap()
        };
        assert_eq!(swept, 1);
        assert!(!stale.exists());
        assert!(recent.is_dir());
        assert!(held.is_dir(), "a connection holds it");
        assert!(foreign.is_dir());
        assert!(!aside.exists());
    }
}
