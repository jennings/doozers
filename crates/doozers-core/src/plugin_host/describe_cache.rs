//! The `Describe` cache (PLAN section 7.9): what a plugin binary reported, so `doozers status` can
//! show a plugin's capabilities, requested grants, and the instance settings it declares while it
//! isn't running.
//!
//! One file per instance, `<root>/cache/describe/<kind>/<instance>.json`, rewritten at every
//! launch. Its key is the binary's SHA-256, the version the plugin reported, and the instance's
//! config hash (taken before secrets are resolved). A lookup before a launch knows only the binary
//! and the config, so it matches those two and returns the version recorded with them.

use std::fs;
use std::io;
use std::path::PathBuf;

use doozers_proto::plugin::v1::DescribeResponse;
use doozers_types::InstanceField;
use serde::{Deserialize, Serialize};

use super::grpc::hex;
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
    /// The binary's SHA-256, hex.
    binary_sha256: String,
    /// The instance's config hash, hex.
    config_hash: String,
    /// What the plugin reported, its version included.
    describe: DescribeInfo,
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

    /// What `instance` reported when it last ran the binary with SHA-256 `binary` under the
    /// config with hash `config`. `None` if it never did, or the file is unreadable.
    pub fn load(
        &self,
        instance: &(impl AsRef<str> + ?Sized),
        binary: &[u8; 32],
        config: &ConfigHash,
    ) -> Option<DescribeInfo> {
        let entry = self.entry(instance)?;
        (entry.binary_sha256 == hex(binary) && entry.config_hash == config.to_string())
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
                tracing::debug!(path = %path.display(), %error, "ignoring a malformed Describe cache");
                None
            }
        }
    }

    /// What the plugin `plugin` last reported, whatever program (or address) it was then.
    pub fn last_plugin(&self, plugin: &str) -> Option<DescribeInfo> {
        self.entry(&plugin_key(plugin)).map(|entry| entry.describe)
    }

    /// Records what `instance` reported running the binary with SHA-256 `binary` under the
    /// config with hash `config`, replacing the instance's earlier entry (atomically, mode 0600).
    ///
    /// # Errors
    ///
    /// Writing the file failed.
    pub fn store(
        &self,
        instance: &(impl AsRef<str> + ?Sized),
        binary: &[u8; 32],
        config: &ConfigHash,
        describe: &DescribeInfo,
    ) -> io::Result<()> {
        let entry = Entry {
            binary_sha256: hex(binary),
            config_hash: config.to_string(),
            describe: describe.clone(),
        };
        let json = serde_json::to_vec_pretty(&entry).map_err(io::Error::other)?;
        write_private(&self.file(instance), &json)
    }

    /// What the plugin `plugin` reported when it was last asked what it is, if that was for the
    /// program (or, for a remote plugin, the address) that `fingerprint` is the SHA-256 of. The
    /// settings a plugin declares belong to the plugin, not to an instance, so a form for a new
    /// instance can be built before there is one.
    pub fn load_plugin(&self, plugin: &str, fingerprint: &[u8; 32]) -> Option<DescribeInfo> {
        self.load(&plugin_key(plugin), fingerprint, &plugin_config_hash())
    }

    /// Records what the plugin `plugin` reported, for `fingerprint`, replacing its earlier entry.
    ///
    /// # Errors
    ///
    /// Writing the file failed.
    pub fn store_plugin(
        &self,
        plugin: &str,
        fingerprint: &[u8; 32],
        describe: &DescribeInfo,
    ) -> io::Result<()> {
        self.store(
            &plugin_key(plugin),
            fingerprint,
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
        let (binary, config) = ([1; 32], config_hash("network = \"libera\""));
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
        let (binary, config) = ([1; 32], config_hash("network = \"libera\""));
        assert_eq!(cache.load(&instance, &binary, &config), None);

        cache
            .store(&instance, &binary, &config, &info("1.0"))
            .unwrap();
        assert_eq!(cache.load(&instance, &binary, &config), Some(info("1.0")));
        // Another binary, another config, or another instance: no entry.
        assert_eq!(cache.load(&instance, &[2; 32], &config), None);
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
    fn kinds_keep_separate_entries_for_one_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        let channels = DescribeCache::new(&root, Kind::Channel);
        let providers = DescribeCache::new(&root, Kind::Provider);
        let instance = InstanceName::new("aperture").unwrap();
        let (binary, config) = ([1; 32], config_hash("a = 1"));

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
        let (old, new) = ([1; 32], [2; 32]);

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
        assert_eq!(cache.load("7", &old, &config_hash("")), None);
    }
}
