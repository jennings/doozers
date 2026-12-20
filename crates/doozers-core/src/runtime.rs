//! Startup wiring: everything `doozers serve` builds from the configuration before it serves.

use std::path::PathBuf;
use std::sync::Arc;

use doozers_store::{BlobStore, JournalMode, Store};
use doozers_types::Kind;
use tokio_util::sync::CancellationToken;

use crate::backup;
use crate::blobs::{BlobMedia, BlobSweep, SweepSchedule};
use crate::channels::{self, ChannelHost};
use crate::config::{Config, InstanceName};
use crate::core_tools;
use crate::instances::{InstanceError, InstanceHost, InstanceManager, InstanceManagerOptions};
use crate::links::Links;
use crate::memory_dbs::MemoryDbs;
use crate::outbox::Outbox;
use crate::paths::DataRoot;
use crate::plugin_host::PluginHost;
use crate::plugins::{Plugins, PluginsError};
use crate::providers::{IgnoredConfig, ImportError, MediaSource, ProviderHost};
use crate::registry::{Registry, RegistryError};
use crate::router::Router;
use crate::routes::{Routes, RoutesError};
use crate::scheduler::{JobChanges, OutboxDelivery, Scheduler, SchedulerOptions};
use crate::secrets::{KeyError, KeyFile, LocalSecrets, SecretProvider};
use crate::sessions::{Approvals, Clock, Sessions, SessionsOptions, SystemClock, TurnRunner};
use crate::ssh::SshKeys;
use crate::users::{Users, UsersError};
use crate::workspaces::{self, WorkspaceSweep, Workspaces};

/// Startup failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StartError {
    /// The database couldn't be opened or migrated.
    #[error("cannot open the database {}: {source}", .path.display())]
    Store {
        /// `data/doozers.db`.
        path: PathBuf,
        /// Why.
        source: doozers_store::Error,
    },
    /// SQLite wouldn't switch the database to the configured journal mode.
    #[error(
        "cannot open the database {}: {source}\n{}",
        .path.display(),
        journal_mode_advice(*.mode)
    )]
    JournalMode {
        /// `data/doozers.db`.
        path: PathBuf,
        /// `[core] journal_mode`.
        mode: JournalMode,
        /// Why.
        source: doozers_store::Error,
    },
    /// The local secret store couldn't be unlocked.
    #[error(transparent)]
    Secrets(#[from] KeyError),
    /// The trusted proxy's shared secret couldn't be imported from `doozers.toml`.
    #[error("cannot keep the trusted proxy's shared secret: {0}")]
    ProxySecret(#[source] crate::secrets::SecretError),
    /// The blob store couldn't be opened.
    #[error("cannot open the blob store {}: {source}", .path.display())]
    Blobs {
        /// `data/blobs`.
        path: PathBuf,
        /// Why.
        source: doozers_store::Error,
    },
    /// A configured component couldn't be built.
    #[error(transparent)]
    Registry(#[from] RegistryError),
    /// The providers of `doozers.toml` couldn't be imported as instances.
    #[error(transparent)]
    ProviderImport(#[from] ImportError),
    /// The stored provider instances couldn't be read.
    #[error("cannot read the stored providers: {0}")]
    Providers(#[from] InstanceError),
    /// The stdio toolset tables and the stored MCP servers couldn't be imported as instances.
    #[error(transparent)]
    ToolsetImport(#[from] crate::toolsets::ImportError),
    /// The routes couldn't be imported from `doozers.toml` or loaded.
    #[error(transparent)]
    Routes(#[from] RoutesError),
    /// The owner couldn't be imported from `doozers.toml` or the users couldn't be loaded.
    #[error(transparent)]
    Users(#[from] UsersError),
    /// The remote plugins' credentials couldn't be imported from `doozers.toml` or loaded.
    #[error(transparent)]
    Plugins(#[from] PluginsError),
    /// Startup recovery of the sessions failed (PLAN section 6.3).
    #[error("cannot recover the sessions: {0}")]
    Sessions(#[source] doozers_store::Error),
    /// The outbox couldn't drop the approval prompts left from the previous process.
    #[error("cannot start the outbox: {0}")]
    Outbox(#[source] doozers_store::Error),
    /// The channels of `doozers.toml` couldn't be imported as instances.
    #[error(transparent)]
    ChannelImport(#[from] channels::ImportError),
    /// The stored channel instances couldn't be read.
    #[error("cannot read the stored channels: {0}")]
    Channels(#[source] InstanceError),
    /// The workspaces left by the previous process couldn't be settled.
    #[error("cannot recover the workspaces: {0}")]
    Workspaces(#[source] workspaces::WorkspaceError),
}

/// The channel instances of a running core: what [`Runtime::start_channels`] started.
#[derive(Debug, Clone)]
pub struct Channels {
    /// The stored channel instances, and what changes them while Doozers runs.
    pub manager: Arc<InstanceManager<ChannelHost>>,
    /// What runs them.
    pub host: Arc<ChannelHost>,
    /// The `[channel.<name>] config` tables of `doozers.toml` that this start ignored, because the
    /// channels were imported on an earlier start. `serve` logs a warning for each.
    pub ignored_config: Vec<channels::IgnoredConfig>,
    /// The channels whose `[channel.<name>]` tables still await the import of their settings: they
    /// run on the table's `config`, references included, so `serve` doesn't advise removing them.
    pub awaiting_import: Vec<InstanceName>,
}

/// How to get out of a journal mode SQLite refused, naming the config option.
fn journal_mode_advice(mode: JournalMode) -> String {
    if mode == JournalMode::Wal {
        "WAL needs shared memory, which network file systems and some container mounts lack. Set \
         `journal_mode = \"delete\"` in the `[core]` table of doozers.toml, which works everywhere \
         (and move the database to a local disk if you can)."
            .to_owned()
    } else {
        format!(
            "Stop other programs that have the database open and start again, or change \
             `journal_mode` (currently \"{mode}\") in the `[core]` table of doozers.toml."
        )
    }
}

/// The running core's shared state.
#[derive(Debug, Clone)]
pub struct Runtime {
    /// The data root.
    pub root: DataRoot,
    /// The database, `data/doozers.db`.
    pub store: Store,
    /// The agents' memory databases, `agents/<agent>/memory.db`, opened on first use in the
    /// journal mode of `doozers.db`.
    pub memory_dbs: MemoryDbs,
    /// The blob store, `data/blobs`.
    pub blobs: BlobStore,
    /// The secret store: the local store in `doozers.db`, unlocked by `secret.key`.
    pub secrets: Arc<dyn SecretProvider>,
    /// Configured instances and their objects, the tool index, the skill index, and the running
    /// configuration ([`Registry::config`]).
    pub registry: Arc<Registry>,
    /// The routing rules, stored in the database and changed through the web UI. The router
    /// reads them ([`Routes::list`]).
    pub routes: Arc<Routes>,
    /// The users and their identities, stored in the database. The router and the web login read
    /// them ([`Users::list`], the registry's [`users`](Registry::users)).
    pub users: Arc<Users>,
    /// Linking channel identities to users: the codes the web page makes and `/link` messages
    /// that use them ([`Links`]).
    pub links: Arc<Links>,
    /// Proactive sends to identities (PLAN section 6.11): job replies, approval prompts of job
    /// turns, login codes. Its sender starts with [`start_outbox`](Self::start_outbox).
    pub outbox: Outbox,
    /// Tells the scheduler that runtime jobs changed (the `schedule` tool).
    pub jobs: JobChanges,
    /// The environment workspaces owners hold (PLAN section 8.8): the service the workspace tools
    /// call. Its sweep starts with [`start_workspace_sweep`](Self::start_workspace_sweep).
    pub workspaces: Workspaces,
    /// The SSH keys users keep: metadata in the database, private keys in [`secrets`](Self::secrets).
    pub ssh_keys: SshKeys,
    /// How the core authenticates to each remote plugin, set in the web UI: the plugin host
    /// connects with it ([`Plugins::connection`]).
    pub plugins: Plugins,
    /// The provider instances stored in the database, and what changes them: each is registered in
    /// the [`registry`](Self::registry) while it runs.
    pub providers: Arc<InstanceManager<ProviderHost>>,
    /// The lock for a change to an agent's files: the agent manager holds it for an edit, and a
    /// rename of an instance holds it while it rewrites the agents that name it.
    pub agent_lock: Arc<tokio::sync::Mutex<()>>,
    /// The `[provider.<name>] config` tables of `doozers.toml` that this start ignored, because
    /// the providers were imported on an earlier start. `serve` logs a warning for each.
    pub ignored_provider_config: Vec<IgnoredConfig>,
    /// What `doozers.toml` still says about toolsets that their instances replaced: `serve` logs a
    /// warning for each.
    pub toolset_warnings: Vec<String>,
    /// The stored MCP servers that aren't instances yet, for the MCP servers page.
    pub toolsets_not_imported: Vec<crate::toolsets::NotImported>,
}

impl Runtime {
    /// Opens (and migrates) the database, unlocks the local secret store
    /// ([`LocalSecrets::open`]), opens the blob store under `root`, builds the registry
    /// from `config` with built-in providers reading attachments from the blob store, imports
    /// the `auth` of the remote plugins' tables if that never happened ([`Plugins::open`]), imports
    /// `doozers.toml`'s `[owner]` if that never happened and loads the users ([`Users::open`]),
    /// does the same for `[[routes]]` ([`Routes::open`]), and registers the core tools. The data root's layout must exist. `serve`
    /// logs the registry's summary ([`Registry::log_summary`]) once it has registered the toolsets.
    ///
    /// # Errors
    ///
    /// The first failure, as a [`StartError`].
    pub async fn start(root: DataRoot, config: Arc<Config>) -> Result<Self, StartError> {
        let path = root.database_file();
        // An existing database is backed up to `backups/` before any migration runs.
        let mode = config.core.journal_mode;
        let options = backup::open_options(&root).journal_mode(mode);
        let store =
            Store::open_with(path.clone(), options)
                .await
                .map_err(|source| match source {
                    doozers_store::Error::JournalMode { .. } => {
                        StartError::JournalMode { path, mode, source }
                    }
                    source => StartError::Store { path, source },
                })?;
        // Rows that belong to an instance refer to its id, so every configured instance needs a row
        // before anything is written for it.
        let channels_imported =
            store
                .instances_imported(Kind::Channel)
                .await
                .map_err(|source| StartError::Store {
                    path: root.database_file(),
                    source,
                })?;
        let configured = configured_instances(&config, channels_imported);
        store
            .ensure_instances(configured)
            .await
            .map_err(|source| StartError::Store {
                path: root.database_file(),
                source,
            })?;
        // Memory databases name their groups' instances by id, so each is migrated now, while the
        // names in it still mean what they did.
        crate::memory_dbs::migrate_all(&root, &store, Some(mode))
            .await
            .map_err(|source| StartError::Store {
                path: root.database_file(),
                source,
            })?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let secrets = LocalSecrets::open(
            store.clone(),
            &KeyFile::new(&root, &config.core.secret_key_file),
            clock.clone(),
        )
        .await?;
        let path = root.blobs_dir();
        let blobs = BlobStore::open(path.clone(), store.clone())
            .await
            .map_err(|source| StartError::Blobs { path, source })?;
        let media: Arc<dyn MediaSource> = Arc::new(BlobMedia::new(blobs.clone()));
        let registry = Arc::new(Registry::from_config(root.clone(), config.clone())?);
        let secrets: Arc<dyn SecretProvider> = Arc::new(secrets);
        // The web channel's trusted proxy keeps its shared secret in the secret store. A table
        // from before that has it as `proxy.secret`, which is copied once.
        #[cfg(feature = "channel-web")]
        if let Some(web) = registry.web_channel() {
            crate::channels::web::import_secret(secrets.as_ref(), web.config())
                .await
                .map_err(StartError::ProxySecret)?;
        }
        // The providers of `doozers.toml` become instances once, with their secrets in the secret
        // store, and every stored provider is registered. One that can't run is disabled, with
        // the reason, and doesn't stop startup.
        let imported =
            crate::providers::import_tables(&store, secrets.as_ref(), &config, &root.config_file())
                .await?;
        // The live configuration's own lock, so a job's creation and the agent manager's changes
        // take turns.
        let agent_lock = registry.live_config().agent_lock().clone();
        // The stdio toolset tables and the MCP servers stored by earlier versions become instances
        // once. The toolset manager starts them in `serve`, which has what launching needs.
        let toolsets = crate::toolsets::import(&store, secrets.as_ref(), &config, &root).await?;
        // Before the users: an install that ran before has imported `[owner]` already, which is how
        // the plugins tell it from a fresh one ([`Plugins::open`]).
        let plugins = Plugins::open(
            store.clone(),
            secrets.clone(),
            config.clone(),
            clock.clone(),
        )
        .await?;
        let users = Arc::new(
            Users::open(
                store.clone(),
                registry.users(),
                &registry.config(),
                &root.config_file(),
            )
            .await?,
        );
        // After the users, which say whose instances can run. The providers of users who are
        // disabled don't start, and those of the others start again when the users change.
        let providers = InstanceManager::start(InstanceManagerOptions {
            store: store.clone(),
            root: root.clone(),
            secrets: secrets.clone(),
            config: registry.live_config().clone(),
            host: Arc::new(ProviderHost::new(registry.clone(), media)),
            agent_lock: agent_lock.clone(),
        })
        .await?;
        follow_owners(&providers, &registry);
        let routes = Arc::new(Routes::open(store.clone(), registry.live_config().clone()).await?);
        let links = Arc::new(Links::new(
            store.clone(),
            users.clone(),
            registry.clone(),
            clock.clone(),
        ));
        let ssh_keys = SshKeys::new(
            store.clone(),
            secrets.clone(),
            clock.clone(),
            registry.users(),
        );
        let workspaces = Workspaces::new(
            store.clone(),
            registry.clone(),
            clock.clone(),
            ssh_keys.clone(),
        );
        workspaces.recover().await.map_err(StartError::Workspaces)?;
        let runtime = Self {
            ssh_keys,
            memory_dbs: MemoryDbs::new(root.clone(), mode, store.clone()),
            root,
            outbox: Outbox::new(store.clone(), registry.clone(), clock),
            store,
            blobs,
            secrets,
            registry,
            routes,
            users,
            links,
            jobs: JobChanges::default(),
            workspaces,
            plugins,
            providers,
            agent_lock,
            ignored_provider_config: imported.ignored,
            toolset_warnings: toolsets.warnings,
            toolsets_not_imported: toolsets.not_imported,
        };
        core_tools::register(&runtime)?;
        Ok(runtime)
    }

    /// Starts the outbox's sender (PLAN section 6.11): drops the approval prompts left from the
    /// previous process, then sends due rows through the registered channels until `shutdown` is
    /// cancelled. Rows for channels that aren't up yet (plugins) wait and are retried. Wait for
    /// it to stop with [`Outbox::closed`].
    ///
    /// # Errors
    ///
    /// [`StartError::Outbox`] on a database error.
    pub async fn start_outbox(&self, shutdown: CancellationToken) -> Result<(), StartError> {
        self.outbox
            .start(shutdown)
            .await
            .map_err(StartError::Outbox)
    }

    /// Starts the session manager: runs startup recovery, resumes queued messages, and starts
    /// consuming the events of every channel registered so far. Turns run on `runner`; approval
    /// replies go to `approvals`. Channels registered later (plugins) are attached with
    /// [`Sessions::attach_channel`]. Everything stops when `shutdown` is cancelled.
    ///
    /// # Errors
    ///
    /// [`StartError::Sessions`] if recovery fails.
    pub async fn start_sessions(
        &self,
        runner: Arc<dyn TurnRunner>,
        approvals: Arc<dyn Approvals>,
        shutdown: CancellationToken,
    ) -> Result<Sessions, StartError> {
        let config = self.registry.config();
        let agents = Arc::new(self.registry.live_config().clone());
        let options = SessionsOptions {
            store: self.store.clone(),
            router: Router::new(self.registry.users(), self.routes.list(), agents.clone()),
            agents,
            channels: self.registry.clone(),
            runner,
            approvals,
            env_resets: Arc::new(self.workspaces.clone()),
            links: self.links.clone(),
            clock: Arc::new(SystemClock),
        };
        let sessions = Sessions::start(options, shutdown)
            .await
            .map_err(StartError::Sessions)?;
        for (name, channel) in self.registry.channels() {
            let component = config
                .channel_instances
                .get(&name)
                .map(|instance| instance.component.clone())
                .unwrap_or_default();
            sessions.attach_channel(name, component, channel);
        }
        Ok(sessions)
    }

    /// Starts the periodic blob sweep (PLAN section 11.5): the first run a minute after this call,
    /// then every six hours ([`SweepSchedule`]), until `shutdown` is cancelled
    /// ([`BlobSweep::closed`] waits for it).
    pub fn start_blob_sweep(&self, shutdown: CancellationToken) -> BlobSweep {
        BlobSweep::start(
            self.blobs.clone(),
            Arc::new(SystemClock),
            SweepSchedule::default(),
            shutdown,
        )
    }

    /// Starts the workspace sweep (PLAN section 8.8): stops idle workspaces, deletes those whose
    /// owner went inactive, and reconciles the table with each environment plugin as it connects
    /// ([`Workspaces::start_sweep`]). The first sweep runs a minute from now, then every five
    /// minutes, until `shutdown` is cancelled ([`WorkspaceSweep::closed`] waits for it). It calls
    /// the plugins, so stop it before them.
    pub fn start_workspace_sweep(&self, shutdown: CancellationToken) -> WorkspaceSweep {
        self.workspaces.start_sweep(
            SweepSchedule {
                first_delay: workspaces::SWEEP_FIRST_DELAY,
                interval: workspaces::SWEEP_INTERVAL,
            },
            shutdown,
        )
    }

    /// Starts the scheduler (PLAN section 6.11): config and runtime jobs, running their turns on
    /// `runner` through `sessions` and sending their replies and approval prompts through the
    /// outbox to the user's default identity. Start it after the outbox and the session
    /// manager; it stops when `shutdown` is cancelled ([`Scheduler::closed`] waits for it).
    pub fn start_scheduler(
        &self,
        sessions: Sessions,
        runner: Arc<dyn TurnRunner>,
        shutdown: CancellationToken,
    ) -> Scheduler {
        Scheduler::start(
            SchedulerOptions {
                store: self.store.clone(),
                registry: self.registry.clone(),
                sessions,
                runner,
                delivery: Arc::new(OutboxDelivery::new(
                    self.outbox.clone(),
                    self.registry.users(),
                )),
                changes: self.jobs.clone(),
                workspaces: self.workspaces.clone(),
                clock: Arc::new(SystemClock),
            },
            shutdown,
        )
    }

    /// Imports the `[channel.<name>]` tables of `doozers.toml` as channel instances if that never
    /// happened ([`channels::import_tables`]), and starts the instance manager over every stored
    /// channel instance: each is validated as a change would be and started in `plugins`, which
    /// supervises it, or disabled with the reason. A stored instance never fails startup. Call it
    /// after [`start_sessions`](Self::start_sessions), since a channel is attached to the session
    /// manager as it comes up, and wait for the first launches with
    /// [`PluginHost::started`](crate::plugin_host::PluginHost::started).
    ///
    /// # Errors
    ///
    /// [`StartError::ChannelImport`] if the import fails (nothing is recorded), and
    /// [`StartError::Channels`] if the stored instances can't be read.
    pub async fn start_channels(&self, plugins: Arc<PluginHost>) -> Result<Channels, StartError> {
        let config = self.registry.config();
        let imported = channels::import_tables(channels::ImportOptions {
            store: &self.store,
            config: &config,
            root: &self.root,
        })
        .await?;
        let host = Arc::new(ChannelHost::new(
            self.registry.clone(),
            plugins,
            self.store.clone(),
            self.secrets.clone(),
            self.routes.clone(),
            self.users.clone(),
        ));
        // The instances exist from here on, whether or not they start.
        let rows = self
            .store
            .managed_instances(Kind::Channel)
            .await
            .map_err(|source| StartError::Channels(InstanceError::Store(source)))?;
        let listed: Vec<(InstanceName, String)> = rows
            .iter()
            .filter_map(|row| {
                let name = InstanceName::new(row.name.clone()).ok()?;
                let name = match &row.owner {
                    Some(owner) => InstanceName::owned(owner, &name),
                    None => name,
                };
                Some((name, row.plugin.clone()))
            })
            .collect();
        host.list_instances(&listed);
        let manager = InstanceManager::start(InstanceManagerOptions {
            store: self.store.clone(),
            root: self.root.clone(),
            secrets: self.secrets.clone(),
            config: self.registry.live_config().clone(),
            host: host.clone(),
            agent_lock: self.agent_lock.clone(),
        })
        .await
        .map_err(StartError::Channels)?;
        // A user's channels follow their owner.
        follow_owners(&manager, &self.registry);
        Ok(Channels {
            manager,
            host,
            ignored_config: imported.ignored,
            awaiting_import: imported.awaiting,
        })
    }
}

/// Keeps the instances users own in `manager` in line with their owners: they stop when the user
/// is disabled or gone, and start again when the user is enabled. Runs until `manager` is dropped.
fn follow_owners<H: InstanceHost>(manager: &Arc<InstanceManager<H>>, registry: &Registry) {
    let (weak, mut changes) = (Arc::downgrade(manager), registry.users().subscribe());
    tokio::spawn(async move {
        while changes.changed().await.is_ok() {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            if let Err(error) = manager.sync_owners().await {
                let kind = manager.host().kind();
                tracing::warn!(%kind, %error, "cannot start or stop users' instances after the users changed");
            }
        }
    });
}

/// Every environment `config` defines, and every channel while the channels of `doozers.toml`
/// haven't been imported (`channels_imported` says): the instances that rows in the database can
/// belong to. Once the channels are instances of the database, a `[channel.<name>]` table only
/// defines a plugin, and adds no row. Toolsets own no rows, and a provider is a row of its own,
/// stored and imported separately.
fn configured_instances(config: &Config, channels_imported: bool) -> Vec<(Kind, String)> {
    let named = |kind: Kind, name: &InstanceName| (kind, name.as_str().to_owned());
    let channels = config
        .channels
        .keys()
        .filter(|_| !channels_imported)
        .map(|n| named(Kind::Channel, n));
    let environments = config
        .environments
        .keys()
        .map(|n| named(Kind::Environment, n));
    channels.chain(environments).collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    /// A data root whose `doozers.toml` has `[core]` set to `core` and the minimal owner.
    fn data_root(core: &str) -> (tempfile::TempDir, DataRoot) {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        set_core(&root, core);
        (dir, root)
    }

    fn set_core(root: &DataRoot, core: &str) {
        std::fs::write(
            root.config_file(),
            format!("[core]\n{core}\n[owner]\nidentities = [\"web:owner\"]\n"),
        )
        .unwrap();
    }

    async fn start(root: &DataRoot) -> Result<Runtime, StartError> {
        Runtime::start(root.clone(), Arc::new(Config::load(root).unwrap())).await
    }

    /// The journal mode recorded in the database file: WAL is, the rollback modes read `delete`.
    fn recorded_mode(root: &DataRoot) -> String {
        rusqlite::Connection::open(root.database_file())
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap()
    }

    fn exists(root: &DataRoot, suffix: &str) -> bool {
        let mut name = root.database_file().into_os_string();
        name.push(suffix);
        Path::new(&name).exists()
    }

    #[tokio::test]
    async fn start_imports_the_owner_once_and_the_registry_shares_the_users() {
        let (_dir, root) = data_root("");
        let runtime = start(&root).await.unwrap();
        let users = runtime.registry.users().get();
        let owner = users.user(&crate::identity::owner()).unwrap();
        assert_eq!(owner.role, doozers_store::Role::Admin);
        assert_eq!(runtime.users.list().get().users().len(), 1);
        drop(runtime);

        // The database is the truth from then on: `[owner]` can change or go, and a start
        // that has none and never had one makes no user.
        std::fs::write(
            root.config_file(),
            "[owner]\nidentities = [\"web:other\"]\n",
        )
        .unwrap();
        let runtime = start(&root).await.unwrap();
        let users = runtime.registry.users().get();
        assert_eq!(users.users().len(), 1);
        assert!(
            users
                .resolve("web", &doozers_types::NativeId::new("owner").unwrap())
                .is_some()
        );
        drop(runtime);

        let (_dir, root) = data_root("");
        std::fs::write(root.config_file(), "").unwrap();
        let runtime = start(&root).await.unwrap();
        assert!(runtime.registry.users().get().users().is_empty());
    }

    #[tokio::test]
    async fn start_gives_every_configured_instance_a_row() {
        let (_dir, root) = data_root("");
        std::fs::write(
            root.config_file(),
            "[owner]\nidentities = [\"web:owner\"]\n\
             [provider.ollama]\ncomponent = \"openai\"\n\
             [channel.web]\n\
             [environment.box]\ncomponent = \"docker\"\n",
        )
        .unwrap();
        let config = Config::load(&root).unwrap();
        let expected = configured_instances(&config, false);
        // A provider is a row of its own, which the import makes.
        assert!(!expected.contains(&(Kind::Provider, "ollama".to_owned())));
        assert!(expected.contains(&(Kind::Channel, "web".to_owned())));
        assert!(expected.contains(&(Kind::Environment, "box".to_owned())));

        let runtime = Runtime::start(root.clone(), Arc::new(config))
            .await
            .unwrap();
        let rows = runtime.store.instances().await.unwrap();
        let mut found: Vec<_> = rows.iter().map(|i| (i.kind, i.name.clone())).collect();
        let mut expected = expected;
        expected.push((Kind::Provider, "ollama".to_owned()));
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
        drop(runtime);

        // A second start finds the same rows; none is added.
        let runtime = start(&root).await.unwrap();
        assert_eq!(runtime.store.instances().await.unwrap(), rows);
    }

    #[tokio::test]
    async fn start_migrates_the_memory_databases_of_live_and_removed_agents() {
        let (_dir, root) = data_root("");
        let live = root.agents_dir().join("jeeves/memory.db");
        std::fs::create_dir_all(root.agents_dir().join("jeeves")).unwrap();
        std::fs::write(
            root.agents_dir().join("jeeves/agent.toml"),
            "name = \"Jeeves\"\nmodels = [\"ollama/m\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.config_file(),
            "[owner]\nidentities = [\"web:owner\"]\n[provider.ollama]\ncomponent = \"openai\"\n",
        )
        .unwrap();
        let trashed = root
            .trash_dir()
            .join("agents/bunter-20261024T120000Z/memory.db");
        for path in [&live, &trashed] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch(include_str!(
                "../../doozers-store/src/memory_migrations/0001_initial.sql"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO memories (content, owner_kind, owner_instance, owner_conversation,
                                       shared, core, created_at, updated_at)
                 VALUES ('x', 'group', 'libera', '#giles', 0, 0, 1, 1)",
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
        }
        let runtime = start(&root).await.unwrap();
        for path in [&live, &trashed] {
            let conn = rusqlite::Connection::open(path).unwrap();
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, doozers_store::MEMORY_SCHEMA_VERSION, "{path:?}");
        }
        // Its group's channel instance has a row now.
        let rows = runtime.store.instances().await.unwrap();
        assert!(
            rows.iter()
                .any(|i| i.kind == Kind::Channel && i.name == "libera")
        );
    }

    #[tokio::test]
    async fn an_invalid_owner_stops_the_first_start() {
        let (_dir, root) = data_root("");
        std::fs::write(root.config_file(), "[owner]\nidentities = []\n").unwrap();
        let err = start(&root).await.unwrap_err();
        assert!(matches!(err, StartError::Users(_)), "{err}");
        assert!(
            err.to_string()
                .contains("owner.identities: must list at least one"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_configured_journal_mode_reaches_the_database() {
        for (core, wal) in [
            ("", true),
            ("journal_mode = \"wal\"", true),
            ("journal_mode = \"delete\"", false),
            ("journal_mode = \"truncate\"", false),
            ("journal_mode = \"persist\"", false),
        ] {
            let (_dir, root) = data_root(core);
            let runtime = start(&root).await.unwrap();
            assert_eq!(exists(&root, "-wal"), wal, "{core}");
            drop(runtime);
            assert!(
                !exists(&root, "-wal") && !exists(&root, "-journal"),
                "{core}"
            );
            assert_eq!(
                recorded_mode(&root),
                if wal { "wal" } else { "delete" },
                "{core}"
            );
        }
    }

    #[tokio::test]
    async fn changing_the_option_switches_an_existing_database_at_the_next_start() {
        let (_dir, root) = data_root("");
        drop(start(&root).await.unwrap());
        assert_eq!(recorded_mode(&root), "wal");
        for (core, expected) in [
            ("journal_mode = \"delete\"", "delete"),
            ("", "wal"),
            ("journal_mode = \"persist\"", "delete"),
            ("journal_mode = \"wal\"", "wal"),
        ] {
            set_core(&root, core);
            drop(start(&root).await.unwrap());
            assert_eq!(recorded_mode(&root), expected, "{core}");
        }
    }

    #[tokio::test]
    async fn a_journal_mode_sqlite_refuses_is_reported_with_the_option_that_changes_it() {
        // A database file that can't be written can't be switched, which stands in for a file
        // system that can't run WAL.
        let refused = |from: &'static str, to: &'static str| async move {
            let (_dir, root) = data_root(from);
            drop(start(&root).await.unwrap());
            let file = root.database_file();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
            // Root ignores the permission bits, so there's nothing to refuse.
            if std::fs::OpenOptions::new().write(true).open(&file).is_ok() {
                return None;
            }
            set_core(&root, to);
            let err = start(&root).await.unwrap_err();
            Some(err)
        };

        if let Some(err) = refused("journal_mode = \"delete\"", "").await {
            assert!(matches!(err, StartError::JournalMode { .. }), "{err}");
            let message = err.to_string();
            assert!(message.contains("doozers.db"), "{message}");
            assert!(message.contains("journal mode to wal"), "{message}");
            assert!(message.contains("[core]"), "{message}");
            assert!(message.contains("journal_mode = \"delete\""), "{message}");
        }
        if let Some(err) = refused("", "journal_mode = \"truncate\"").await {
            assert!(matches!(err, StartError::JournalMode { .. }), "{err}");
            let message = err.to_string();
            assert!(message.contains("journal mode to truncate"), "{message}");
            assert!(
                message.contains("`journal_mode` (currently \"truncate\")"),
                "{message}"
            );
            assert!(!message.contains("network"), "{message}");
        }
    }

    /// A file that isn't a database is the plain store error: the journal-mode advice would
    /// point at the wrong problem.
    #[tokio::test]
    async fn a_file_that_is_not_a_database_is_a_plain_store_error_whatever_the_mode() {
        for core in ["", "journal_mode = \"delete\""] {
            let (_dir, root) = data_root(core);
            std::fs::write(root.database_file(), "not a database".repeat(200)).unwrap();
            let err = start(&root).await.unwrap_err();
            assert!(matches!(err, StartError::Store { .. }), "{core}: {err:?}");
            let message = err.to_string();
            assert!(message.contains("not a database"), "{core}: {message}");
            assert!(!message.contains("journal_mode"), "{core}: {message}");
        }
    }

    const PROVIDER_TABLES: &str = "[provider.anthropic]\n\
         config = { api_key = { secret = \"anthropic\" }, max_tokens = 100, modle = 1 }\n\
         [provider.local]\ncomponent = \"openai\"\n\
         config = { base_url = \"http://127.0.0.1:11434/v1\", headers = { X-Title = \"Doozers\" }, \
         models = { m = { context_window = 1000 } } }\n";

    fn write_provider_tables(root: &DataRoot, tables: &str) {
        let text = std::fs::read_to_string(root.config_file()).unwrap();
        let text = text.split("[provider.").next().unwrap().to_owned();
        std::fs::write(root.config_file(), format!("{text}{tables}")).unwrap();
    }

    #[cfg(all(feature = "provider-anthropic", feature = "provider-openai"))]
    #[tokio::test]
    async fn start_imports_the_provider_tables_once_and_registers_the_providers() {
        use crate::instances::InstanceStatus;
        use crate::secrets::SecretPath;

        let (_dir, root) = data_root("");
        std::fs::write(root.secrets_file(), "anthropic = \"sk-ant-1\"\n").unwrap();
        std::fs::set_permissions(root.secrets_file(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        write_provider_tables(&root, PROVIDER_TABLES);

        let runtime = start(&root).await.unwrap();
        assert!(runtime.ignored_provider_config.is_empty());
        let views = runtime.providers.list().await.unwrap();
        let names: Vec<_> = views
            .iter()
            .map(|v| (v.name.as_str(), v.plugin.as_str()))
            .collect();
        assert_eq!(names, [("anthropic", "anthropic"), ("local", "local")]);
        assert!(views.iter().all(|v| v.status == InstanceStatus::Running));
        // The settings that aren't secrets are the row's; a key the provider doesn't know isn't
        // imported. The secrets, from `secrets.toml` and from the table's text, are in the store.
        assert_eq!(views[0].settings, serde_json::json!({ "max_tokens": 100 }));
        assert_eq!(
            views[1].settings,
            serde_json::json!({
                "base_url": "http://127.0.0.1:11434/v1",
                "models": { "m": { "context_window": 1000 } },
            })
        );
        let secret = |id, key: &str| {
            let runtime = &runtime;
            let path = SecretPath::new(format!("instances/{id}/{key}")).unwrap();
            async move {
                runtime
                    .secrets
                    .get(&path)
                    .await
                    .unwrap()
                    .map(|s| s.expose().to_owned())
            }
        };
        assert_eq!(
            secret(views[0].id, "api_key").await.as_deref(),
            Some("sk-ant-1")
        );
        assert_eq!(
            secret(views[1].id, "headers").await.as_deref(),
            Some(r#"{"X-Title":"Doozers"}"#)
        );
        // Agents' references stay as they were, and the provider has what it was built from.
        let model = runtime
            .registry
            .resolve_model(None, &"anthropic/m".parse().unwrap())
            .unwrap();
        assert_eq!(model.scrub("key sk-ant-1"), "key <redacted>");
        drop(runtime);

        // The import ran once: a changed table is ignored, with a warning for each.
        write_provider_tables(
            &root,
            &PROVIDER_TABLES.replace("max_tokens = 100", "max_tokens = 5"),
        );
        let runtime = start(&root).await.unwrap();
        let views = runtime.providers.list().await.unwrap();
        assert_eq!(views[0].settings, serde_json::json!({ "max_tokens": 100 }));
        let ignored: Vec<_> = runtime
            .ignored_provider_config
            .iter()
            .map(|ignored| ignored.name.as_str())
            .collect();
        assert_eq!(ignored, ["anthropic", "local"]);
        assert!(
            runtime.ignored_provider_config[0]
                .to_string()
                .contains("[provider.anthropic] config")
        );
    }

    #[cfg(feature = "provider-anthropic")]
    #[tokio::test]
    async fn a_provider_table_that_is_invalid_is_imported_and_disabled_not_a_startup_failure() {
        use crate::instances::InstanceStatus;

        let (_dir, root) = data_root("");
        write_provider_tables(
            &root,
            "[provider.anthropic]\nconfig = { api_key = \"sk-secret-value\", max_tokens = 0 }\n",
        );
        let runtime = start(&root).await.unwrap();
        let view = runtime.providers.get("anthropic").await.unwrap();
        let InstanceStatus::Disabled(reason) = &view.status else {
            panic!("{:?}", view.status);
        };
        assert!(reason.contains("max_tokens"), "{reason}");
        assert!(!reason.contains("sk-secret-value"), "{reason}");
        let err = runtime
            .registry
            .resolve_model(None, &"anthropic/m".parse().unwrap())
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("the provider `anthropic` is disabled: {reason}")
        );
    }

    /// An upgrade from a `secrets.toml` install: the first start moves the secret into the store,
    /// and the file and the secret it held aren't needed afterwards.
    #[cfg(feature = "provider-anthropic")]
    #[tokio::test]
    async fn an_upgrade_imports_a_secret_once_and_later_starts_need_no_secrets_toml() {
        use crate::config::Purpose;
        use crate::secrets::SecretPath;

        let (_dir, root) = data_root("");
        std::fs::write(root.secrets_file(), "anthropic = \"sk-ant-1\"\n").unwrap();
        std::fs::set_permissions(root.secrets_file(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        write_provider_tables(
            &root,
            "[provider.anthropic]\nconfig = { api_key = { secret = \"anthropic\" } }\n",
        );
        let stored = async |runtime: &Runtime| {
            let id = runtime.providers.get("anthropic").await.unwrap().id;
            let path = SecretPath::new(format!("instances/{id}/api_key")).unwrap();
            runtime
                .secrets
                .get(&path)
                .await
                .unwrap()
                .map(|secret| secret.expose().to_owned())
        };

        let runtime = start(&root).await.unwrap();
        assert_eq!(stored(&runtime).await.as_deref(), Some("sk-ant-1"));
        drop(runtime);

        // The file goes, and the reference stays: the table is imported, so nothing reads it.
        std::fs::remove_file(root.secrets_file()).unwrap();
        let config = Config::load(&root).unwrap();
        assert_eq!(config.legacy_secrets_file, None);
        assert_eq!(config.legacy_references.len(), 1);
        assert_eq!(config.legacy_references[0].purpose, Purpose::Import);
        let runtime = Runtime::start(root.clone(), Arc::new(config))
            .await
            .unwrap();
        assert_eq!(stored(&runtime).await.as_deref(), Some("sk-ant-1"));
        let view = runtime.providers.get("anthropic").await.unwrap();
        assert!(view.settings.as_object().unwrap().is_empty());
        // Nothing of the table is read any more, so only the reference's own warning is left.
        assert!(runtime.ignored_provider_config.is_empty());
    }

    /// A reference with no value would drop the secret, so the first start fails, says which
    /// secret is missing, and records nothing: restoring the secret lets the next start import it.
    #[cfg(feature = "provider-anthropic")]
    #[tokio::test]
    async fn a_first_start_with_the_secret_missing_fails_and_records_nothing() {
        use crate::secrets::SecretPath;

        let (_dir, root) = data_root("");
        write_provider_tables(
            &root,
            "[provider.anthropic]\nconfig = { api_key = { secret = \"anthropic\" } }\n",
        );
        let err = start(&root).await.unwrap_err();
        assert!(matches!(err, StartError::ProviderImport(_)), "{err}");
        let message = err.to_string();
        assert!(
            message.contains("provider.anthropic.config.api_key"),
            "{message}"
        );
        assert!(message.contains("anthropic"), "{message}");

        // No provider is recorded, and no secret.
        let store = Store::open(root.database_file()).await.unwrap();
        assert!(!store.instances_imported(Kind::Provider).await.unwrap());
        assert!(
            store
                .managed_instances(Kind::Provider)
                .await
                .unwrap()
                .is_empty()
        );
        let secrets: i64 = rusqlite::Connection::open(root.database_file())
            .unwrap()
            .query_row("SELECT count(*) FROM secrets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(secrets, 0);
        drop(store);

        // With the secret back, the same start imports it.
        std::fs::write(root.secrets_file(), "anthropic = \"sk-ant-1\"\n").unwrap();
        let runtime = start(&root).await.unwrap();
        let id = runtime.providers.get("anthropic").await.unwrap().id;
        let path = SecretPath::new(format!("instances/{id}/api_key")).unwrap();
        let found = runtime.secrets.get(&path).await.unwrap().unwrap();
        assert_eq!(found.expose(), "sk-ant-1");
    }
}
