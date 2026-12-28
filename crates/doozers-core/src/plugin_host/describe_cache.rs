//! The `Describe` cache (PLAN section 7.9): what a plugin binary reported, so `doozers status` can
//! show a plugin's capabilities, requested grants, and the instance settings it declares while it
//! isn't running.
//!
//! One file per instance, `<root>/cache/describe/<kind>/<instance>.json`, rewritten at every
//! launch. Its key is the binary's path, size, and modification time (never a hash of its
//! contents, which takes seconds for a large binary), the version the plugin reported, and the
//! instance's config hash (taken before secrets are resolved). A lookup before a launch knows only
//! the binary and the config, so it matches those two and returns the version recorded with them.
//! A file written when the key was a SHA-256 has no `program`, so it is a miss.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::SystemTime;

use doozers_proto::plugin::v1::DescribeResponse;
use doozers_types::InstanceField;
use serde::{Deserialize, Serialize};

use super::descriptions::{Program, Stamp};
use super::instance::declared_fields;
use super::write_private;
use crate::config::{ConfigHash, Kind};
use crate::paths::DataRoot;

/// What a plugin reported in `Describe`, for `doozers status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DescribeInfo {
    /// The plugin's own version.
    pub version: String,
    /// The sandbox grants it asked for. Advisory only: never applied.
    pub requested_grants: RequestedGrants,
    /// The settings an instance of it has, for forms and for checking an instance's settings.
    /// `None` for a plugin that doesn't declare them, which an entry written before they existed
    /// also reads as.
    #[serde(default)]
    pub instance_fields: Option<Vec<InstanceField>>,
}

/// Sandbox grants a plugin asked for in `Describe` (PLAN section 12.4). Advisory only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RequestedGrants {
    /// All IP traffic.
    pub network_all: bool,
    /// Ports, e.g. `tcp:443`.
    pub network_ports: Vec<String>,
    /// Paths to read.
    pub read: Vec<String>,
    /// Paths to write.
    pub write: Vec<String>,
    /// Unix sockets to connect to.
    #[serde(default)]
    pub unix: Vec<String>,
}

impl DescribeInfo {
    /// What `describe` reported. The launch has checked its kind, name, and capabilities.
    pub fn from_describe(describe: &DescribeResponse) -> Self {
        let grants = describe.requested_grants.clone().unwrap_or_default();
        Self {
            version: describe.version.clone(),
            requested_grants: RequestedGrants {
                network_all: grants.network_all,
                network_ports: grants.network_ports,
                read: grants.read,
                write: grants.write,
                unix: grants.unix,
            },
            // The launch has refused malformed declarations.
            instance_fields: declared_fields(describe).ok().flatten(),
        }
    }
}

/// One cache file.
#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    /// The program, or the address of a remote plugin, that reported it.
    program: Identity,
    /// The instance's config hash, hex.
    config_hash: String,
    /// What the plugin reported, its version included.
    describe: DescribeInfo,
}

/// What identifies a program or address on disk. Entries are matched by comparing these, so the
/// form is stable: a time is whole seconds since the Unix epoch (negative before it) and the
/// nanoseconds after them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Identity {
    Binary {
        path: PathBuf,
        size: u64,
        /// `None` if the file system doesn't say.
        modified: Option<EpochTime>,
    },
    Remote {
        address: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct EpochTime {
    secs: i64,
    nanos: u32,
}

impl From<SystemTime> for EpochTime {
    fn from(time: SystemTime) -> Self {
        match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => Self {
                secs: i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
                nanos: after.subsec_nanos(),
            },
            Err(before) => {
                // Floored, so the nanoseconds are still a positive offset from the seconds.
                let before = before.duration();
                let secs = i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
                match before.subsec_nanos() {
                    0 => Self {
                        secs: -secs,
                        nanos: 0,
                    },
                    nanos => Self {
                        secs: -secs - 1,
                        nanos: 1_000_000_000 - nanos,
                    },
                }
            }
        }
    }
}

impl From<&Program> for Identity {
    fn from(program: &Program) -> Self {
        Self::Binary {
            path: program.path.clone(),
            size: program.size,
            modified: program.modified.map(EpochTime::from),
        }
    }
}

impl Identity {
    /// What `stamp` identifies, or `None` for no program at all.
    fn of_stamp(stamp: &Stamp) -> Option<Self> {
        match stamp {
            Stamp::Binary(program) => program.as_ref().map(Self::from),
            Stamp::Remote(address) => Some(Self::Remote {
                address: address.clone(),
            }),
        }
    }
}

/// The `Describe` cache of one kind, in `<root>/cache/describe/<kind>/`.
#[derive(Debug, Clone)]
pub struct DescribeCache {
    kind: Kind,
    dir: PathBuf,
}

impl DescribeCache {
    /// The cache of the `kind` instances of `root`.
    pub fn new(root: &DataRoot, kind: Kind) -> Self {
        Self {
            kind,
            dir: root.cache_dir().join("describe").join(kind.as_str()),
        }
    }

    /// The kind whose instances this caches.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    fn file(&self, instance: &(impl AsRef<str> + ?Sized)) -> PathBuf {
        self.dir.join(format!("{}.json", instance.as_ref()))
    }

    /// What `instance` reported when it last ran `program` under the config with hash `config`.
    /// `None` if it never did, or the file is unreadable (or was written for a SHA-256 of the
    /// binary, as the first versions did).
    pub(crate) fn load(
        &self,
        instance: &(impl AsRef<str> + ?Sized),
        program: &Program,
        config: &ConfigHash,
    ) -> Option<DescribeInfo> {
        self.load_identity(instance, &Identity::from(program), config)
    }

    fn load_identity(
        &self,
        instance: &(impl AsRef<str> + ?Sized),
        identity: &Identity,
        config: &ConfigHash,
    ) -> Option<DescribeInfo> {
        let entry = self.entry(instance)?;
        (entry.program == *identity && entry.config_hash == config.to_string())
            .then_some(entry.describe)
    }

    /// The entry of `instance`, whatever it was recorded for. `None` if there is none, or the file
    /// is unreadable.
    fn entry(&self, instance: &(impl AsRef<str> + ?Sized)) -> Option<Entry> {
        let path = self.file(instance);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "cannot read the Describe cache");
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(entry) => Some(entry),
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "ignoring a malformed or outdated Describe cache");
                None
            }
        }
    }

    /// What the plugin `plugin` last reported, whatever program (or address) it was then.
    pub fn last_plugin(&self, plugin: &str) -> Option<DescribeInfo> {
        self.entry(&plugin_key(plugin)).map(|entry| entry.describe)
    }

    /// Records what `instance` reported running `program` under the config with hash `config`,
    /// replacing the instance's earlier entry (atomically, mode 0600).
    ///
    /// # Errors
    ///
    /// Writing the file failed.
    pub(crate) fn store(
        &self,
        instance: &(impl AsRef<str> + ?Sized),
        program: &Program,
        config: &ConfigHash,
        describe: &DescribeInfo,
    ) -> io::Result<()> {
        self.store_identity(instance, Identity::from(program), config, describe)
    }

    fn store_identity(
        &self,
        instance: &(impl AsRef<str> + ?Sized),
        identity: Identity,
        config: &ConfigHash,
        describe: &DescribeInfo,
    ) -> io::Result<()> {
        let entry = Entry {
            program: identity,
            config_hash: config.to_string(),
            describe: describe.clone(),
        };
        let json = serde_json::to_vec_pretty(&entry).map_err(io::Error::other)?;
        write_private(&self.file(instance), &json)
    }

    /// What the plugin `plugin` reported when it was last asked what it is, if that was for the
    /// program (or, for a remote plugin, the address) that `stamp` identifies. The settings a
    /// plugin declares belong to the plugin, not to an instance, so a form for a new instance can
    /// be built before there is one. `None` for a stamp with no program.
    pub(crate) fn load_plugin(&self, plugin: &str, stamp: &Stamp) -> Option<DescribeInfo> {
        let identity = Identity::of_stamp(stamp)?;
        self.load_identity(&plugin_key(plugin), &identity, &plugin_config_hash())
    }

    /// Records what the plugin `plugin` reported, for what `stamp` identifies, replacing its
    /// earlier entry.
    ///
    /// # Errors
    ///
    /// Writing the file failed, or `stamp` has no program.
    pub(crate) fn store_plugin(
        &self,
        plugin: &str,
        stamp: &Stamp,
        describe: &DescribeInfo,
    ) -> io::Result<()> {
        let identity = Identity::of_stamp(stamp).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "the plugin has no program")
        })?;
        self.store_identity(
            &plugin_key(plugin),
            identity,
            &plugin_config_hash(),
            describe,
        )
    }
}

/// The key of the entry for a plugin, which can't be the key of an instance: an instance's is its
/// id, and a plugin's name isn't a number.
fn plugin_key(plugin: &str) -> String {
    format!("plugin-{plugin}")
}

/// The config hash recorded with a plugin's entry: a plugin has no config of its own.
fn plugin_config_hash() -> ConfigHash {
    ConfigHash::of(&toml::Table::new())
}

#[cfg(test)]
mod tests {
    use doozers_plugin_sdk::convert::fields::instance_field_to_proto;
    use doozers_proto::channel::v1::{ChannelCapabilities, OutputMode as PbOutputMode};
    use doozers_proto::plugin::v1::{PluginKind, SandboxGrants, describe_response};

    use super::*;
    use crate::config::InstanceName;

    fn config_hash(text: &str) -> ConfigHash {
        ConfigHash::of(&text.parse::<toml::Table>().unwrap())
    }

    fn info(version: &str) -> DescribeInfo {
        DescribeInfo {
            version: version.into(),
            requested_grants: RequestedGrants {
                network_ports: vec!["tcp:6697".into()],
                unix: vec!["/run/irc.sock".into()],
                ..RequestedGrants::default()
            },
            instance_fields: None,
        }
    }

    #[test]
    fn describe_answers_become_infos() {
        let describe = DescribeResponse {
            kind: PluginKind::Channel.into(),
            name: "irc".into(),
            version: "2.1".into(),
            requested_grants: Some(SandboxGrants {
                network_all: false,
                network_ports: vec!["tcp:6697".into()],
                read: vec![],
                write: vec![],
                unix: vec!["/run/irc.sock".into()],
            }),
            capabilities: Some(describe_response::Capabilities::Channel(
                ChannelCapabilities {
                    output: PbOutputMode::Blocks.into(),
                    can_initiate: true,
                },
            )),
            ..DescribeResponse::default()
        };
        assert_eq!(DescribeInfo::from_describe(&describe), info("2.1"));
        let mut bare = describe;
        bare.requested_grants = None;
        assert_eq!(
            DescribeInfo::from_describe(&bare),
            DescribeInfo {
                version: "2.1".into(),
                requested_grants: RequestedGrants::default(),
                instance_fields: None,
            }
        );
    }

    fn fields() -> Vec<InstanceField> {
        vec![
            InstanceField::string("server")
                .label("Server")
                .help("The host.")
                .required(),
            InstanceField::choice("mode", ["plain", "external"])
                .label("Mode")
                .default_value("plain"),
            InstanceField::string("password").label("Password").secret(),
        ]
    }

    #[test]
    fn declared_fields_become_part_of_the_info() {
        let wire = fields().iter().map(instance_field_to_proto).collect();
        let describe = DescribeResponse {
            version: "2.1".into(),
            instance_fields: wire,
            declares_instance_fields: true,
            ..DescribeResponse::default()
        };
        assert_eq!(
            DescribeInfo::from_describe(&describe).instance_fields,
            Some(fields())
        );
        // Declaring none is different from not declaring.
        let mut none = describe.clone();
        none.instance_fields.clear();
        assert_eq!(
            DescribeInfo::from_describe(&none).instance_fields,
            Some(Vec::new())
        );
        // A list without the announcement still declares them, and no list and no announcement
        // says nothing.
        let mut unannounced = describe;
        unannounced.declares_instance_fields = false;
        assert_eq!(
            DescribeInfo::from_describe(&unannounced).instance_fields,
            Some(fields())
        );
        unannounced.instance_fields.clear();
        assert_eq!(
            DescribeInfo::from_describe(&unannounced).instance_fields,
            None
        );
    }

    #[test]
    fn the_cache_keeps_the_fields() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let cache = DescribeCache::new(&root, Kind::Channel);
        let instance = InstanceName::new("libera").unwrap();
        let (binary, config) = (Program::fake(1), config_hash("network = \"libera\""));
        let mut with_fields = info("1.0");
        with_fields.instance_fields = Some(fields());
        cache
            .store(&instance, &binary, &config, &with_fields)
            .unwrap();
        let loaded = cache.load(&instance, &binary, &config).unwrap();
        assert_eq!(loaded.instance_fields, Some(fields()));
        assert_eq!(loaded, with_fields);

        // An entry written before fields existed has none.
        let path = root.cache_dir().join("describe/channel/libera.json");
        let mut entry: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        entry["describe"]
            .as_object_mut()
            .unwrap()
            .remove("instance_fields");
        fs::write(&path, entry.to_string()).unwrap();
        assert_eq!(
            cache.load(&instance, &binary, &config).unwrap(),
            info("1.0")
        );
    }

    #[test]
    fn entries_match_the_binary_and_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let cache = DescribeCache::new(&root, Kind::Channel);
        let instance = InstanceName::new("libera").unwrap();
        let other = InstanceName::new("oftc").unwrap();
        let (binary, config) = (Program::fake(1), config_hash("network = \"libera\""));
        assert_eq!(cache.load(&instance, &binary, &config), None);

        cache
            .store(&instance, &binary, &config, &info("1.0"))
            .unwrap();
        assert_eq!(cache.load(&instance, &binary, &config), Some(info("1.0")));
        // Another binary (by size, by modification time, or by path), another config, or another
        // instance: no entry.
        assert_eq!(cache.load(&instance, &Program::fake(2), &config), None);
        let rebuilt = Program {
            modified: Some(SystemTime::UNIX_EPOCH),
            ..binary.clone()
        };
        assert_eq!(cache.load(&instance, &rebuilt, &config), None);
        let unstamped = Program {
            modified: None,
            ..binary.clone()
        };
        assert_eq!(cache.load(&instance, &unstamped, &config), None);
        let moved = Program {
            path: PathBuf::from("/elsewhere/doozers-channel-irc"),
            ..binary.clone()
        };
        assert_eq!(cache.load(&instance, &moved, &config), None);
        let changed = config_hash("network = \"oftc\"");
        assert_eq!(cache.load(&instance, &binary, &changed), None);
        assert_eq!(cache.load(&other, &binary, &config), None);

        // A launch rewrites it.
        cache
            .store(&instance, &binary, &config, &info("1.1"))
            .unwrap();
        assert_eq!(cache.load(&instance, &binary, &config), Some(info("1.1")));
        let path = root.cache_dir().join("describe/channel/libera.json");
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);

        // A damaged file is a miss, not an error.
        fs::write(&path, "{").unwrap();
        assert_eq!(cache.load(&instance, &binary, &config), None);
    }

    #[test]
    fn the_program_is_recorded_as_its_path_size_and_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let cache = DescribeCache::new(&root, Kind::Channel);
        let program = Program {
            path: PathBuf::from("/plugins/doozers-channel-irc"),
            size: 156_000_000,
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 42)),
        };
        let config = config_hash("a = 1");
        cache.store("irc", &program, &config, &info("1.0")).unwrap();
        let path = root.cache_dir().join("describe/channel/irc.json");
        let entry: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            entry["program"],
            serde_json::json!({
                "type": "binary",
                "path": "/plugins/doozers-channel-irc",
                "size": 156_000_000,
                "modified": {"secs": 1_700_000_000, "nanos": 42},
            })
        );
        assert_eq!(cache.load("irc", &program, &config), Some(info("1.0")));

        // A time before the epoch keeps its nanoseconds as a positive offset.
        assert_eq!(
            EpochTime::from(SystemTime::UNIX_EPOCH - std::time::Duration::new(2, 250)),
            EpochTime {
                secs: -3,
                nanos: 999_999_750
            }
        );
        assert_eq!(
            EpochTime::from(SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(2)),
            EpochTime { secs: -2, nanos: 0 }
        );
    }

    #[test]
    fn a_file_written_with_a_hash_of_the_binary_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let cache = DescribeCache::new(&root, Kind::Channel);
        let config = config_hash("a = 1");
        let old = serde_json::json!({
            "binary_sha256": "01".repeat(32),
            "config_hash": config.to_string(),
            "describe": info("1.0"),
        });
        let path = root.cache_dir().join("describe/channel");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("irc.json"), old.to_string()).unwrap();
        fs::write(path.join("plugin-irc.json"), old.to_string()).unwrap();

        assert_eq!(cache.load("irc", &Program::fake(1), &config), None);
        let stamp = Stamp::Binary(Some(Program::fake(1)));
        assert_eq!(cache.load_plugin("irc", &stamp), None);
        assert_eq!(cache.last_plugin("irc"), None);
        // And a launch replaces it.
        cache
            .store("irc", &Program::fake(1), &config, &info("2.0"))
            .unwrap();
        assert_eq!(
            cache.load("irc", &Program::fake(1), &config),
            Some(info("2.0"))
        );
    }

    #[test]
    fn kinds_keep_separate_entries_for_one_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let channels = DescribeCache::new(&root, Kind::Channel);
        let providers = DescribeCache::new(&root, Kind::Provider);
        let instance = InstanceName::new("aperture").unwrap();
        let (binary, config) = (Program::fake(1), config_hash("a = 1"));

        channels
            .store(&instance, &binary, &config, &info("1.0"))
            .unwrap();
        assert_eq!(
            channels.load(&instance, &binary, &config),
            Some(info("1.0"))
        );
        assert_eq!(providers.load(&instance, &binary, &config), None);
        assert!(
            root.cache_dir()
                .join("describe/channel/aperture.json")
                .is_file()
        );
        assert!(
            !root
                .cache_dir()
                .join("describe/provider/aperture.json")
                .exists()
        );
    }

    #[test]
    fn a_plugin_has_an_entry_for_its_program_apart_from_its_instances() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let cache = DescribeCache::new(&root, Kind::Channel);
        let program = |n| Stamp::Binary(Some(Program::fake(n)));
        let (old, new) = (program(1), program(2));

        assert_eq!(cache.load_plugin("irc", &old), None);
        cache.store_plugin("irc", &old, &info("1.0")).unwrap();
        assert_eq!(cache.load_plugin("irc", &old), Some(info("1.0")));
        // Another program is another answer, though the last one is kept for a plugin that can't
        // be asked now.
        assert_eq!(cache.load_plugin("irc", &new), None);
        assert_eq!(cache.last_plugin("irc"), Some(info("1.0")));
        assert_eq!(cache.last_plugin("discord"), None);
        cache.store_plugin("irc", &new, &info("2.0")).unwrap();
        assert_eq!(cache.last_plugin("irc"), Some(info("2.0")));
        // An instance keyed by id is a file of its own.
        assert_eq!(cache.load("7", &Program::fake(1), &config_hash("")), None);
    }

    #[test]
    fn a_remote_plugin_is_identified_by_its_address() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let cache = DescribeCache::new(&root, Kind::Channel);
        let here = Stamp::Remote("https://plugins.example/irc".into());
        let there = Stamp::Remote("https://other.example/irc".into());

        cache.store_plugin("irc", &here, &info("1.0")).unwrap();
        assert_eq!(cache.load_plugin("irc", &here), Some(info("1.0")));
        assert_eq!(cache.load_plugin("irc", &there), None);
        // Not a program with that name.
        assert_eq!(
            cache.load_plugin("irc", &Stamp::Binary(Some(Program::fake(1)))),
            None
        );
        // No program at all has no entry, and can't be recorded.
        assert_eq!(cache.load_plugin("irc", &Stamp::Binary(None)), None);
        assert!(
            cache
                .store_plugin("irc", &Stamp::Binary(None), &info("1.0"))
                .is_err()
        );
    }
}
