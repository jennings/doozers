//! The one-time import of the `[channel.<name>]` tables of `doozers.toml` as channel instances in
//! the database (PLAN section 11.2, `Docs/technical/instances.md`).
//!
//! On the first start each table becomes the global instance `<name>` of the plugin `<name>`, so
//! routes, sessions, usage, and names stay as they were. The table's `config` isn't written to
//! the database as it is: the plugin says which settings are secrets (its `Describe`), and only
//! the secret store may hold those. So the instance is stored with no settings and no secrets, and
//! marked as awaiting its import ([`Store::instance_awaiting_import`]). [`ChannelHost`](super::ChannelHost)
//! runs it on the table's `config`, which stays in `doozers.toml` and is configured with the
//! plugin as it was before the import, supervises it like any other instance, and completes the
//! import ([`complete_import`]) as soon as its plugin has answered `Describe`: the values of the
//! plugin's secret fields go to the secret store at the instance's paths, whether the table had
//! them as text or as a reference to `secrets.toml` or the environment, and the rest becomes the
//! instance's settings. As for providers, a reference outside the secret fields isn't imported
//! (its value would be plain text in the row), and a key the plugin doesn't declare isn't
//! imported; both are logged. A plugin that can't be asked (its binary is missing, a remote
//! plugin has no credentials yet, it doesn't declare its settings) keeps its instance awaiting,
//! visible, and retried with the instance's backoff.
//!
//! The web channel's table has no instance settings: its `config` stays in `doozers.toml` and
//! applies at startup, so its instance doesn't wait. The marker (`instances_imported`) makes the
//! import of the tables run once. Afterwards `config` is ignored once its instance has been
//! imported: Doozers logs a warning at every start for each table that still has one.
//!
//! Each imported instance's files move from the name to the id: `data/channel/<name>/` to
//! `data/channel/<id>/`, the pid file, and the `Describe` cache. The sandbox spec is rewritten
//! at every launch and is deleted. The moves go through a staging name, so a name that is another
//! instance's id (an instance called `3`) can't collide, and they happen before the rows are
//! stored, so a start that stops in between does them again where they didn't finish.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use doozers_store::{Instance, InstanceId, NewInstance, Store};
use doozers_types::{Kind, SettingProblem, Timestamp, check_fields, validate_settings};
use serde_json::Value;
use tracing::{info, warn};

use super::host::core_fields;
use crate::config::{ChannelInstance, ChannelRuntime, Config, InstanceName, KeyPath};
use crate::instances::settings::{
    covers, dotted_key, remove, secret_path, secret_text, secrets_root, split,
};
use crate::paths::DataRoot;
use crate::plugin_host::DescribeInfo;
use crate::secrets::{SecretError, SecretProvider};

/// The import failed. [`import_tables`] records nothing, so the next start tries again.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImportError {
    /// The database failed.
    #[error("cannot import the channels of doozers.toml: {0}")]
    Store(#[from] doozers_store::Error),
    /// The secret store failed.
    #[error("cannot keep the secrets of the channels of doozers.toml: {0}")]
    Secrets(#[from] SecretError),
    /// A `{ secret }` or `{ env }` reference in a table that has to be imported can't be
    /// resolved. Its value would be lost, so nothing is imported until it is fixed.
    #[error(
        "cannot import the channels of doozers.toml: {0}; fix the reference or write the value \
         instead, then start again"
    )]
    Unresolved(String),
    /// A directory or file of an instance couldn't be moved to the instance's id.
    #[error("cannot move {} to {}: {source}", .from.display(), .to.display())]
    Move {
        /// Where it was.
        from: PathBuf,
        /// Where it goes.
        to: PathBuf,
        /// Why not.
        source: io::Error,
    },
    /// The plugin's settings can't be used: it doesn't declare them, or they clash with what the
    /// core keeps for itself. Updating the plugin is the way out.
    #[error("{0}")]
    Refused(String),
}

/// A `[channel.<name>] config` that `doozers.toml` still has after the import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredConfig {
    /// The table's name.
    pub name: InstanceName,
    /// Whether a channel with that name exists. If not (the table was added after the import, or
    /// its channel was removed), `config` isn't read at all.
    pub exists: bool,
}

impl fmt::Display for IgnoredConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.exists {
            write!(
                f,
                "`[channel.{0}] config` in doozers.toml is ignored: the settings of the channel \
                 `{0}` are kept in the database and changed on the Channels page. Remove `config` \
                 from the table",
                self.name
            )
        } else {
            write!(
                f,
                "`[channel.{0}] config` in doozers.toml is not read: no channel `{0}` exists. Add \
                 it on the Channels page",
                self.name
            )
        }
    }
}

/// What [`import_tables`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ChannelImport {
    /// How many instances this start imported.
    pub imported: usize,
    /// The tables whose `config` is ignored: those of instances that aren't awaiting their
    /// import. Empty on the start that imports.
    pub ignored: Vec<IgnoredConfig>,
    /// The tables whose instances still await the import of their settings: Doozers keeps
    /// reading the `config` of each, references included, until its plugin has answered.
    pub awaiting: Vec<InstanceName>,
}

/// What [`import_tables`] needs.
pub struct ImportOptions<'a> {
    /// The database.
    pub store: &'a Store,
    /// The configuration, whose `[channel.<name>]` tables are imported.
    pub config: &'a Config,
    /// The data root: where the files of each instance move.
    pub root: &'a DataRoot,
}

/// Whether `table` has a `config` to import.
fn has_config(table: &ChannelInstance) -> bool {
    !matches!(table.runtime, ChannelRuntime::BuiltIn)
        && table
            .config
            .to_json()
            .as_object()
            .is_some_and(|config| !config.is_empty())
}

/// The tables whose `config` doozers.toml still has although it is ignored: the tables of
/// instances that aren't awaiting their import, and of channels that don't exist.
async fn ignored_configs(
    store: &Store,
    config: &Config,
) -> Result<Vec<IgnoredConfig>, ImportError> {
    let mut ignored = Vec::new();
    for table in config.channels.values().filter(|table| has_config(table)) {
        let live = store
            .instance(Kind::Channel, table.name.as_str())
            .await?
            .filter(|row| !row.plugin.is_empty());
        if let Some(row) = &live
            && store.instance_awaiting_import(row.id).await?
        {
            continue;
        }
        ignored.push(IgnoredConfig {
            name: table.name.clone(),
            exists: live.is_some(),
        });
    }
    Ok(ignored)
}

/// The tables whose instances are awaiting the import of their settings, which still read the
/// table's `config`, references included.
async fn awaiting_tables(store: &Store, config: &Config) -> Result<Vec<InstanceName>, ImportError> {
    let mut awaiting = Vec::new();
    for table in config.channels.values() {
        let row = store
            .instance(Kind::Channel, table.name.as_str())
            .await?
            .filter(|row| !row.plugin.is_empty());
        if let Some(row) = row
            && store.instance_awaiting_import(row.id).await?
        {
            awaiting.push(table.name.clone());
        }
    }
    Ok(awaiting)
}

/// Imports the channel tables of `options.config` that aren't instances yet, and records that
/// the import ran; lists the `config` tables that are ignored. Each table other than the web
/// channel's becomes an instance awaiting the import of its settings, which
/// [`complete_import`] does once its plugin answers.
///
/// # Errors
///
/// [`ImportError`] if the database or a move fails.
pub async fn import_tables(options: ImportOptions<'_>) -> Result<ChannelImport, ImportError> {
    let ImportOptions {
        store,
        config,
        root,
    } = options;
    if store.instances_imported(Kind::Channel).await? {
        return Ok(ChannelImport {
            imported: 0,
            ignored: ignored_configs(store, config).await?,
            awaiting: awaiting_tables(store, config).await?,
        });
    }
    for table in config.channels.values() {
        if let Some(unresolved) = table.config.unresolved().first() {
            return Err(ImportError::Unresolved(unresolved.to_string()));
        }
    }

    let mut moves = Vec::new();
    let mut rows = Vec::new();
    let mut awaiting = Vec::new();
    for table in config.channels.values() {
        let name = table.name.as_str();
        // An instance that exists already isn't touched: nothing but this import adds one before
        // it has run, so this is a start that was interrupted after its rows.
        let row = store.ensure_instance(Kind::Channel, name).await?;
        if !row.plugin.is_empty() {
            continue;
        }
        let new = NewInstance {
            name: name.to_owned(),
            plugin: name.to_owned(),
            settings: Value::Object(serde_json::Map::new()),
        };
        // The web channel has no settings in the database: its `config` applies at startup.
        if matches!(table.runtime, ChannelRuntime::BuiltIn) {
            rows.push(new);
        } else {
            awaiting.push(new);
        }
        moves.push((name.to_owned(), row.id));
    }

    move_files(root, &moves)?;
    let imported = store
        .instances_import_awaiting(Kind::Channel, rows, awaiting, Timestamp::now())
        .await?
        .unwrap_or(0);
    if imported > 0 {
        info!(imported, "imported the channels of doozers.toml");
    }
    Ok(ChannelImport {
        imported,
        ignored: Vec::new(),
        awaiting: awaiting_tables(store, config).await?,
    })
}

/// Imports the settings of the instance `id`, which is awaiting its import, from `table`, now
/// that its plugin has said what its settings are in `described`: the rest is stored as the
/// instance's settings and the instance stops awaiting, in one transaction, and then the plugin's
/// secret fields are written to the secret store. Returns the instance with its settings, or
/// `None` if it isn't awaiting the import any more (an admin edited it), in which case nothing is
/// written: the secrets of an admin's edit are never touched.
///
/// # Errors
///
/// Why the instance can't be imported: the plugin's settings can't be used, or the database or
/// the secret store failed. If the secret store fails the settings are stored and the secrets
/// are not: the admin enters them on the Channels page.
pub async fn complete_import(
    store: &Store,
    secrets: &dyn SecretProvider,
    id: InstanceId,
    table: &ChannelInstance,
    described: &DescribeInfo,
) -> Result<Option<Instance>, String> {
    // The values of references are what is imported, so a reference that can't be resolved now
    // (a secret that was removed from `secrets.toml` since the first start) waits for a fix.
    if let Some(unresolved) = table.config.unresolved().first() {
        return Err(format!(
            "{unresolved}; fix the reference or write the value instead"
        ));
    }
    let Some(fields) = &described.instance_fields else {
        return Err(
            "its plugin doesn't declare its settings (`instance_fields` in `Describe`), so \
             Doozers can't keep them: update the plugin"
                .to_owned(),
        );
    };
    let (settings, secret_values) =
        split_table(table, fields).map_err(|error| error.to_string())?;
    // The one step that decides whether the import still is the instance's: what follows writes
    // only under the instance's own secret paths, which nothing else writes while it is imported.
    let Some(imported) = store
        .instance_import_complete(id, &settings, Timestamp::now())
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    write_secrets(secrets, id, &secret_values)
        .await
        .map_err(|error| format!("the settings are imported but not the secrets: {error}"))?;
    Ok(Some(imported))
}

/// The settings of the instance made of `table`, and the values of the plugin's secret fields.
///
/// # Errors
///
/// [`ImportError::Refused`] if the plugin's declaration can't be used (it clashes with what the
/// core keeps for itself).
fn split_table(
    table: &ChannelInstance,
    fields: &[doozers_types::InstanceField],
) -> Result<(Value, Vec<(String, Value)>), ImportError> {
    let name = table.name.as_str();
    let mut all = fields.to_vec();
    all.extend(core_fields());
    if let Err(reason) = check_fields(&all) {
        return Err(ImportError::Refused(format!(
            "its plugin's settings clash with the ones Doozers keeps for itself: {reason}"
        )));
    }
    let json = table.config.to_json();
    let (mut settings, secret_values) = split(fields, &json);
    // A key the plugin doesn't declare would fail the instance when it starts: it isn't imported.
    for problem in validate_settings(fields, &settings)
        .err()
        .unwrap_or_default()
        .iter()
        .filter(|problem| matches!(problem.problem, SettingProblem::Unknown))
    {
        remove(&mut settings, &problem.key);
        warn!(
            channel = name,
            key = problem.key,
            "`[channel.{name}.config]` has a setting that the plugin doesn't have, so it isn't \
             imported",
        );
    }
    // A reference outside the secret fields would put its resolved value in the row as plain
    // text, so the value isn't imported: the admin enters it on the page.
    for path in table.config.secret_paths() {
        let key = dotted_key(path);
        if fields
            .iter()
            .any(|field| field.secret && covers(&field.key, &key))
        {
            continue;
        }
        remove(&mut settings, &key);
        warn!(
            "{} is a reference outside the plugin's secret settings, so its value isn't imported: \
             enter the setting on the Channels page",
            KeyPath::root()
                .key("channel")
                .key(name)
                .key("config")
                .join(path),
        );
    }
    let settings = if settings.is_object() {
        settings
    } else {
        Value::Object(serde_json::Map::new())
    };
    Ok((settings, secret_values.into_iter().collect()))
}

/// Writes the values of an instance's secret fields to the secret store at its paths, after
/// removing what an interrupted earlier import left there.
async fn write_secrets(
    secrets: &dyn SecretProvider,
    id: InstanceId,
    values: &[(String, Value)],
) -> Result<(), ImportError> {
    // An imported instance is global.
    if let Some(root) = secrets_root(None, id) {
        for stale in secrets.list(Some(&root)).await? {
            secrets.delete(&stale.path).await?;
        }
    }
    for (key, value) in values {
        let path =
            secret_path(None, id, key).map_err(|reason| SecretError::Unavailable(reason.into()))?;
        secrets.put(&path, &secret_text(value), None).await?;
    }
    Ok(())
}

/// One path that is keyed by a name and moves to its id: where it is, where it waits while every
/// other moves out of the way, and where it goes.
struct Move {
    from: PathBuf,
    staged: PathBuf,
    to: PathBuf,
}

/// Moves what each `(name, id)` keys from the name to the id: the data directory, the pid file,
/// and the `Describe` cache. The sandbox spec is deleted.
fn move_files(root: &DataRoot, instances: &[(String, InstanceId)]) -> Result<(), ImportError> {
    let kind = Kind::Channel;
    let mut moves = Vec::new();
    for (name, id) in instances {
        let id = id.to_string();
        let (Ok(from_data), Ok(to_data)) = (
            root.plugin_data_dir(kind, name),
            root.plugin_data_dir(kind, &id),
        ) else {
            continue;
        };
        let data_root = root.plugin_data_root(kind);
        moves.push(Move {
            from: from_data,
            staged: data_root.join(format!(".moving-{id}")),
            to: to_data,
        });
        if let (Ok(from), Ok(to)) = (root.pid_file(kind, name), root.pid_file(kind, &id)) {
            let staged = root.pids_dir(kind).join(format!(".moving-{id}.pid"));
            moves.push(Move { from, staged, to });
        }
        let describe = root.cache_dir().join("describe").join(kind.as_str());
        moves.push(Move {
            from: describe.join(format!("{name}.json")),
            staged: describe.join(format!(".moving-{id}.json")),
            to: describe.join(format!("{id}.json")),
        });
        if let Ok(spec) = root.sandbox_spec_file(kind, name) {
            // Rewritten at every launch.
            let _ = fs::remove_file(spec);
        }
    }
    // First every source moves aside, then every one moves to its destination, so a name that is
    // another instance's id doesn't get in the way.
    for step in &moves {
        stage(&step.from, &step.staged)?;
    }
    for step in &moves {
        arrive(&step.staged, &step.to)?;
    }
    Ok(())
}

/// Moves `from` to `staged`, if `from` exists and nothing waits at `staged` already (an earlier
/// start that stopped here).
fn stage(from: &Path, staged: &Path) -> Result<(), ImportError> {
    if staged.exists() || fs::symlink_metadata(from).is_err() {
        return Ok(());
    }
    fs::rename(from, staged).map_err(|source| ImportError::Move {
        from: from.to_owned(),
        to: staged.to_owned(),
        source,
    })
}

/// Moves what waits at `staged` to `to`, unless something is there (the id was in use before, or
/// an earlier start did it): then it waits, and is logged.
fn arrive(staged: &Path, to: &Path) -> Result<(), ImportError> {
    if fs::symlink_metadata(staged).is_err() {
        return Ok(());
    }
    if fs::symlink_metadata(to).is_ok() {
        warn!(
            from = %staged.display(),
            to = %to.display(),
            "an instance's files can't move to its id: something is there already",
        );
        return Ok(());
    }
    fs::rename(staged, to).map_err(|source| ImportError::Move {
        from: staged.to_owned(),
        to: to.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> (tempfile::TempDir, DataRoot) {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path().join("home"), dir.path()).unwrap();
        root.create_layout().unwrap();
        (dir, root)
    }

    /// Makes what `name` keys: its data directory (with a file that says whose it is), pid file,
    /// and `Describe` cache entry, and a sandbox spec.
    fn make(root: &DataRoot, name: &str) {
        let data = root.plugin_data_dir(Kind::Channel, name).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("whose"), name).unwrap();
        fs::write(root.pid_file(Kind::Channel, name).unwrap(), name).unwrap();
        let describe = root.cache_dir().join("describe/channel");
        fs::create_dir_all(&describe).unwrap();
        fs::write(describe.join(format!("{name}.json")), name).unwrap();
        fs::write(root.sandbox_spec_file(Kind::Channel, name).unwrap(), name).unwrap();
    }

    fn whose(root: &DataRoot, key: &str) -> Option<String> {
        fs::read_to_string(
            root.plugin_data_dir(Kind::Channel, key)
                .unwrap()
                .join("whose"),
        )
        .ok()
    }

    #[test]
    fn files_move_from_the_name_to_the_id_and_the_spec_is_dropped() {
        let (_dir, root) = root();
        make(&root, "libera");
        move_files(&root, &[("libera".to_owned(), InstanceId::new(5))]).unwrap();

        assert_eq!(whose(&root, "libera"), None);
        assert_eq!(whose(&root, "5").as_deref(), Some("libera"));
        assert!(!root.pid_file(Kind::Channel, "libera").unwrap().exists());
        assert_eq!(
            fs::read_to_string(root.pid_file(Kind::Channel, "5").unwrap()).unwrap(),
            "libera"
        );
        let describe = root.cache_dir().join("describe/channel");
        assert!(!describe.join("libera.json").exists());
        assert!(describe.join("5.json").is_file());
        assert!(
            !root
                .sandbox_spec_file(Kind::Channel, "libera")
                .unwrap()
                .exists()
        );
        // A channel that had no files has nothing to move.
        move_files(&root, &[("oftc".to_owned(), InstanceId::new(6))]).unwrap();
        assert_eq!(whose(&root, "6"), None);
    }

    #[test]
    fn a_name_that_is_another_instances_id_does_not_get_in_the_way() {
        let (_dir, root) = root();
        // `2` is the name of the instance with id 1, and `1` of the instance with id 2.
        make(&root, "2");
        make(&root, "1");
        move_files(
            &root,
            &[
                ("2".to_owned(), InstanceId::new(1)),
                ("1".to_owned(), InstanceId::new(2)),
            ],
        )
        .unwrap();
        assert_eq!(whose(&root, "1").as_deref(), Some("2"));
        assert_eq!(whose(&root, "2").as_deref(), Some("1"));
    }

    #[test]
    fn a_start_that_stopped_halfway_moves_the_rest_next_time() {
        let (_dir, root) = root();
        make(&root, "libera");
        // The first start got as far as moving the directory out of the way.
        let data = root.plugin_data_root(Kind::Channel);
        fs::rename(data.join("libera"), data.join(".moving-5")).unwrap();
        move_files(&root, &[("libera".to_owned(), InstanceId::new(5))]).unwrap();
        assert_eq!(whose(&root, "5").as_deref(), Some("libera"));
        assert!(!data.join(".moving-5").exists());
        assert!(!root.pid_file(Kind::Channel, "libera").unwrap().exists());
    }

    #[test]
    fn an_id_that_has_files_already_keeps_them_and_the_old_ones_wait() {
        let (_dir, root) = root();
        make(&root, "libera");
        make(&root, "5");
        move_files(&root, &[("libera".to_owned(), InstanceId::new(5))]).unwrap();
        assert_eq!(whose(&root, "5").as_deref(), Some("5"));
        assert!(
            root.plugin_data_root(Kind::Channel)
                .join(".moving-5")
                .is_dir()
        );
    }

    /// A data root whose `doozers.toml` has the channel `irc` with `config`, loaded with the
    /// environment variable `PASSWORD`.
    fn irc(config: &str) -> (tempfile::TempDir, DataRoot, Config) {
        let (dir, root) = root();
        fs::write(
            root.config_file(),
            format!(
                "[channel.irc]\nunsandboxed = true\nconfig = {config}\n\
                 [channel.web]\n"
            ),
        )
        .unwrap();
        let env = |name: &str| (name == "PASSWORD").then(|| "hunter2".into());
        let config = Config::load_with(
            &root,
            &crate::config::LoadOptions {
                builtins: crate::config::Builtins::V1,
                env: &env,
                doozers_exe: None,
            },
        )
        .unwrap();
        (dir, root, config)
    }

    fn irc_fields() -> DescribeInfo {
        use doozers_types::InstanceField;
        DescribeInfo {
            version: "1".to_owned(),
            requested_grants: Default::default(),
            instance_fields: Some(vec![
                InstanceField::string("server").label("Server"),
                InstanceField::string("password").label("Password").secret(),
            ]),
        }
    }

    async fn stores(
        root: &DataRoot,
        config: &Config,
    ) -> (Store, std::sync::Arc<dyn SecretProvider>) {
        let store = Store::open(root.database_file()).await.unwrap();
        let secrets = crate::secrets::LocalSecrets::open(
            store.clone(),
            &crate::secrets::KeyFile::new(root, &config.core.secret_key_file),
            std::sync::Arc::new(crate::sessions::SystemClock),
        )
        .await
        .unwrap();
        (store, std::sync::Arc::new(secrets))
    }

    #[tokio::test]
    async fn every_plugin_table_is_stored_awaiting_its_import_with_no_settings_and_no_secrets() {
        let (_dir, root, config) =
            irc("{ server = \"irc.example\", password = { env = \"PASSWORD\" } }");
        let (store, secrets) = stores(&root, &config).await;
        let imported = import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap();
        assert_eq!(imported.imported, 2);
        assert!(imported.ignored.is_empty());
        assert_eq!(imported.awaiting, [InstanceName::new("irc").unwrap()]);

        let irc = store.instance(Kind::Channel, "irc").await.unwrap().unwrap();
        assert_eq!(
            (irc.plugin.as_str(), &irc.settings),
            ("irc", &serde_json::json!({}))
        );
        assert!(store.instance_awaiting_import(irc.id).await.unwrap());
        // Nothing of the table's `config`, a secret least of all, is in the database or the
        // secret store.
        assert!(secrets.list(None).await.unwrap().is_empty());
        // The web channel has no settings to wait for.
        let web = store.instance(Kind::Channel, "web").await.unwrap().unwrap();
        assert!(!store.instance_awaiting_import(web.id).await.unwrap());

        // The next start imports nothing, and doesn't call the `config` of an instance that still
        // waits for its plugin ignored.
        let again = import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap();
        assert_eq!(again.imported, 0);
        assert!(again.ignored.is_empty());
        assert_eq!(again.awaiting, [InstanceName::new("irc").unwrap()]);
    }

    #[tokio::test]
    async fn the_import_splits_the_table_by_what_the_plugin_declares() {
        let (_dir, root, config) = irc(
            "{ server = \"irc.example\", password = { env = \"PASSWORD\" }, \
             nope = 1, motd = { env = \"PASSWORD\" } }",
        );
        let (store, secrets) = stores(&root, &config).await;
        import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap();
        let irc = store.instance(Kind::Channel, "irc").await.unwrap().unwrap();
        let table = &config.channels["irc"];

        let done = complete_import(&store, secrets.as_ref(), irc.id, table, &irc_fields())
            .await
            .unwrap()
            .unwrap();
        // The setting the plugin declares is in the row. The one it doesn't, and the reference
        // outside its secret fields, aren't.
        assert_eq!(
            done.settings,
            serde_json::json!({ "server": "irc.example" })
        );
        let stored = secrets.list(None).await.unwrap();
        let paths: Vec<_> = stored
            .iter()
            .map(|secret| secret.path.to_string())
            .collect();
        assert_eq!(paths, [format!("instances/{}/password", irc.id)]);
        let value = secrets.get(&stored[0].path).await.unwrap().unwrap();
        assert_eq!(value.expose(), "hunter2");
        assert!(!store.instance_awaiting_import(irc.id).await.unwrap());

        // Once it has been imported, it isn't again, and `config` is ignored.
        assert!(
            complete_import(&store, secrets.as_ref(), irc.id, table, &irc_fields())
                .await
                .unwrap()
                .is_none()
        );
        let next = import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap();
        assert_eq!(next.ignored.len(), 1);
        assert!(next.awaiting.is_empty());
    }

    #[tokio::test]
    async fn a_table_with_no_channel_says_to_add_one_and_never_calls_its_config_ignored() {
        let (_dir, root, config) = irc("{ server = \"irc.example\" }");
        let (store, _secrets) = stores(&root, &config).await;
        // Imported before this table existed: the second start finds a table with no channel.
        store
            .instances_import(Kind::Channel, Vec::new(), Timestamp::now())
            .await
            .unwrap();
        let found = import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap();
        assert_eq!(found.ignored.len(), 1);
        assert!(!found.ignored[0].exists);
        let message = found.ignored[0].to_string();
        assert!(message.contains("no channel `irc` exists"), "{message}");
        assert!(message.contains("Add it on the Channels page"), "{message}");
    }

    #[tokio::test]
    async fn a_plugin_that_declares_no_settings_leaves_its_instance_awaiting() {
        let (_dir, root, config) = irc("{ server = \"irc.example\" }");
        let (store, secrets) = stores(&root, &config).await;
        import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap();
        let irc = store.instance(Kind::Channel, "irc").await.unwrap().unwrap();
        let mut info = irc_fields();
        info.instance_fields = None;
        let error = complete_import(
            &store,
            secrets.as_ref(),
            irc.id,
            &config.channels["irc"],
            &info,
        )
        .await
        .unwrap_err();
        assert!(error.contains("doesn't declare its settings"), "{error}");
        assert!(store.instance_awaiting_import(irc.id).await.unwrap());
        assert!(secrets.list(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_reference_that_cannot_be_resolved_stops_the_import_and_records_nothing() {
        // `MISSING` isn't in the environment: importing without it would lose the password.
        let (_dir, root, config) = irc("{ password = { env = \"MISSING\" } }");
        let (store, secrets) = stores(&root, &config).await;
        let error = import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap_err();
        assert!(matches!(error, ImportError::Unresolved(_)), "{error}");
        let message = error.to_string();
        assert!(message.contains("channel.irc.config.password"), "{message}");
        assert!(message.contains("MISSING"), "{message}");
        // Nothing was recorded, so the next start imports it once the variable is set.
        assert!(!store.instances_imported(Kind::Channel).await.unwrap());
        assert!(
            store
                .instance(Kind::Channel, "irc")
                .await
                .unwrap()
                .is_none()
        );
        assert!(secrets.list(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_reference_that_stopped_resolving_keeps_the_instance_awaiting_and_loses_nothing() {
        let (_dir, root, config) =
            irc("{ server = \"irc.example\", password = { env = \"PASSWORD\" } }");
        let (store, secrets) = stores(&root, &config).await;
        import_tables(ImportOptions {
            store: &store,
            config: &config,
            root: &root,
        })
        .await
        .unwrap();
        let irc = store.instance(Kind::Channel, "irc").await.unwrap().unwrap();

        // The variable is gone by the time the plugin answers: the import waits for a fix.
        let unset = Config::load_with(
            &root,
            &crate::config::LoadOptions {
                builtins: crate::config::Builtins::V1,
                env: &|_| None,
                doozers_exe: None,
            },
        )
        .unwrap();
        let error = complete_import(
            &store,
            secrets.as_ref(),
            irc.id,
            &unset.channels["irc"],
            &irc_fields(),
        )
        .await
        .unwrap_err();
        assert!(error.contains("channel.irc.config.password"), "{error}");
        assert!(error.contains("PASSWORD"), "{error}");
        assert!(error.contains("fix the reference"), "{error}");
        assert!(store.instance_awaiting_import(irc.id).await.unwrap());
        assert!(secrets.list(None).await.unwrap().is_empty());

        // It still awaits, so the warnings keep the reference in use.
        let again = import_tables(ImportOptions {
            store: &store,
            config: &unset,
            root: &root,
        })
        .await
        .unwrap();
        assert_eq!(again.awaiting, [InstanceName::new("irc").unwrap()]);

        // Once it resolves again, the same instance imports.
        let done = complete_import(
            &store,
            secrets.as_ref(),
            irc.id,
            &config.channels["irc"],
            &irc_fields(),
        )
        .await
        .unwrap();
        assert!(done.is_some());
        assert_eq!(secrets.list(None).await.unwrap().len(), 1);
    }
}
