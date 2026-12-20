//! A data root with the echo provider plugin installed, for tests that launch it through the core's
//! plugin host, and a core (runtime, sessions, plugin host) around it.

#![allow(dead_code)]

pub mod daemon;

use std::collections::BTreeSet;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use doozers_core::commands::NoPendingApprovals;
use doozers_core::config::{
    Builtins, Config, InstanceName, KeyPath, LoadOptions, PluginConfig, ProviderInstance,
};
use doozers_core::paths::DataRoot;
use doozers_core::plugin_host::{ChannelWiring, Launcher, PluginHost, PluginState, ProviderLimits};
use doozers_core::plugins::{AuthMethod, ConnectionUpdate};
use doozers_core::providers::ProviderSettings;
use doozers_core::runtime::Runtime;
use doozers_core::sessions::{Sessions, Turn, TurnOutcome, TurnRunner};
use doozers_plugin_sdk::async_trait;
use doozers_store::Instance;
use doozers_types::{
    CompletionEvent, CompletionRequest, GenerationParams, Kind, Message, MessageMeta, Provider,
    Role, Timestamp, UserId,
};
use futures::StreamExt as _;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

/// The echo plugin binary Cargo built for these tests.
pub const ECHO: &str = env!("CARGO_BIN_EXE_doozers-provider-echo");

/// Upper bound for anything that must not hang.
pub const WAIT: Duration = Duration::from_secs(10);

/// A temporary data root whose `doozers.toml` has the given provider tables.
pub struct Home {
    _dir: tempfile::TempDir,
    /// The data root.
    pub root: DataRoot,
}

impl Home {
    /// A data root with `providers` (TOML tables) in `doozers.toml`.
    pub fn new(providers: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Resolved, so the data directory isn't below a symbolic link the sandbox would see
        // differently (macOS `/var` is a link to `/private/var`).
        let base = dir.path().canonicalize().unwrap();
        let root = DataRoot::new(base.join("home"), Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        fs::write(
            root.config_file(),
            format!("[owner]\nidentities = [\"web:owner\"]\n\n{providers}"),
        )
        .unwrap();
        Self { _dir: dir, root }
    }

    /// A data root with the plugin `echo`, launched unsandboxed, and the echo binary installed.
    pub fn launched() -> Self {
        let home = Self::new("[provider.echo]\nunsandboxed = true\n");
        home.install_echo_as("echo");
        home
    }

    /// Links the echo binary into `<root>/plugins/` as `doozers-provider-<component>`.
    pub fn install_echo_as(&self, component: &str) -> PathBuf {
        let link = self
            .root
            .plugins_dir()
            .join(format!("doozers-provider-{component}"));
        std::os::unix::fs::symlink(ECHO, &link).unwrap();
        link
    }

    /// The loaded configuration.
    pub fn config(&self) -> Config {
        Config::load_with(
            &self.root,
            &LoadOptions {
                builtins: Builtins::V1,
                env: &|_| None,
                doozers_exe: None,
            },
        )
        .unwrap()
    }

    /// The `[provider.<plugin>]` table.
    pub fn table(&self, plugin: &str) -> ProviderInstance {
        self.config().providers[plugin].clone()
    }

    /// A launcher for this root that finds plugins only in `<root>/plugins/`.
    pub fn launcher(&self) -> Launcher {
        Launcher::new(
            self.root.clone(),
            PathBuf::from("/nonexistent/doozers"),
            Ok(()),
        )
        .env(|_| None)
    }

    /// The data directory of the launched provider instance `id`.
    pub fn data_dir(&self, id: impl std::fmt::Display) -> PathBuf {
        self.root
            .plugin_data_dir(Kind::Provider, &id.to_string())
            .unwrap()
    }

    /// Starts the core's runtime and sessions (no turns are run) and a plugin host.
    pub async fn start_core(&self) -> Core {
        self.start_core_with(self.launcher()).await
    }

    /// [`Home::start_core`] with the plugin host using `launcher`.
    pub async fn start_core_with(&self, launcher: Launcher) -> Core {
        let runtime = Runtime::start(self.root.clone(), Arc::new(self.config()))
            .await
            .unwrap();
        let shutdown = CancellationToken::new();
        let sessions = runtime
            .start_sessions(
                Arc::new(NoTurns),
                Arc::new(NoPendingApprovals),
                shutdown.clone(),
            )
            .await
            .unwrap();
        let wiring = ChannelWiring {
            registry: runtime.registry.clone(),
            sessions: sessions.clone(),
            blobs: runtime.blobs.clone(),
        };
        let host = Arc::new(PluginHost::new(launcher, wiring, runtime.plugins.clone()));
        // The tests' plugins don't check calls, so "no authentication" stands in for an admin
        // setting credentials.
        for plugin in self.config().plugins().iter().filter(|p| p.is_remote()) {
            runtime
                .plugins
                .set(
                    plugin.kind,
                    plugin.name.as_str(),
                    ConnectionUpdate::new(AuthMethod::None),
                    None,
                )
                .await
                .unwrap();
        }
        Core {
            runtime,
            sessions,
            host,
            shutdown,
        }
    }
}

/// A running core around a [`Home`].
pub struct Core {
    /// The runtime: registry, store, blobs.
    pub runtime: Runtime,
    /// The session manager.
    pub sessions: Sessions,
    /// The plugin host.
    pub host: Arc<PluginHost>,
    shutdown: CancellationToken,
}

impl Core {
    /// Stores the provider instance `name` of `plugin` (owned by `owner`, if given) with
    /// `settings`, and starts it in the plugin host, which returns once its first launch attempt
    /// is over. `secrets` are keys of `settings` whose values are secrets.
    pub async fn start_provider(
        &self,
        home: &Home,
        plugin: &str,
        name: &str,
        owner: Option<&UserId>,
        settings: serde_json::Value,
        secrets: &[&str],
    ) -> Instance {
        let now = Timestamp::now();
        let row = match owner {
            None => {
                self.runtime
                    .store
                    .instance_create(Kind::Provider, name, plugin, &settings, now)
                    .await
            }
            Some(owner) => {
                self.runtime
                    .store
                    .instance_create_owned(Kind::Provider, owner, name, plugin, &settings, now)
                    .await
            }
        }
        .unwrap();
        self.start_row(home, &row, secrets).await;
        row
    }

    /// The settings the registry keeps with the provider of the stored instance `row`.
    /// `secrets` are keys of its settings whose values are secrets.
    pub fn settings_of(home: &Home, row: &Instance, secrets: &[&str]) -> ProviderSettings {
        let paths: BTreeSet<KeyPath> = secrets
            .iter()
            .map(|key| KeyPath::root().key(*key))
            .collect();
        ProviderSettings {
            name: InstanceName::new(row.name.clone()).unwrap(),
            owner: row.owner.clone(),
            id: Some(row.id),
            component: home.table(&row.plugin).component,
            config: PluginConfig::from_settings(row.settings.clone(), paths),
        }
    }

    /// What the logs and the plugin call the stored instance `row`.
    pub fn label_of(row: &Instance) -> String {
        match &row.owner {
            None => format!("{}/{}", row.plugin, row.name),
            Some(owner) => format!("{}/{owner}/{}", row.plugin, row.name),
        }
    }

    /// Starts the stored instance `row` in the plugin host.
    pub async fn start_row(&self, home: &Home, row: &Instance, secrets: &[&str]) {
        self.host
            .start_provider(
                row.id,
                row.key,
                Self::label_of(row),
                &home.table(&row.plugin),
                Self::settings_of(home, row, secrets),
                ProviderLimits::default(),
            )
            .unwrap();
        tokio::time::timeout(WAIT, self.host.started())
            .await
            .unwrap();
    }

    /// The provider registered for the global instance `name`, once its plugin is up.
    pub async fn provider(&self, name: &str) -> Arc<dyn Provider> {
        let model: doozers_core::config::ModelRef = format!("{name}/echo-1").parse().unwrap();
        wait_until(|| self.runtime.registry.resolve_model(None, &model).ok())
            .await
            .provider
    }

    /// Stops the sessions, then the plugins, as `doozers serve` does.
    pub async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(WAIT, self.sessions.closed())
            .await
            .unwrap();
        tokio::time::timeout(WAIT, self.host.stop_all())
            .await
            .unwrap();
    }
}

/// A turn runner that runs nothing.
struct NoTurns;

#[async_trait]
impl TurnRunner for NoTurns {
    async fn run_turn(&self, _turn: Turn) -> TurnOutcome {
        TurnOutcome::Completed
    }
}

/// A request to `model` with one user message of `text`.
pub fn request(model: &str, text: &str) -> CompletionRequest {
    CompletionRequest {
        model: model.to_owned(),
        system: vec![doozers_types::Block::text("be brief")],
        messages: vec![Message {
            role: Role::User,
            content: vec![doozers_types::Block::text(text)],
            meta: MessageMeta::new(Timestamp::now()),
        }],
        tools: Vec::new(),
        params: GenerationParams::default(),
    }
}

/// The events of a completion of `request` on `provider`, or the error that ends it.
pub async fn complete(
    provider: &dyn Provider,
    request: CompletionRequest,
) -> doozers_types::Result<Vec<CompletionEvent>> {
    provider
        .complete(request)
        .await?
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

/// The text of the events' text blocks, in order.
pub fn text_of(events: &[CompletionEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            CompletionEvent::BlockStop {
                block: doozers_types::Block::Text { text },
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Polls `check` until it returns something, for at most [`WAIT`].
pub async fn wait_until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Writes the script `name` (`script/<name>.json`) into `data_dir`, the way the plugin takes
/// them: written elsewhere and renamed in.
pub fn script(data_dir: &Path, name: &str, script: &serde_json::Value) {
    let dir = data_dir.join("script");
    fs::create_dir_all(&dir).unwrap();
    let staged = dir.join(format!("{name}.staged"));
    fs::write(&staged, serde_json::to_vec(script).unwrap()).unwrap();
    fs::rename(&staged, dir.join(format!("{name}.json"))).unwrap();
}

/// The JSON lines of `file` in `data_dir` (none if it doesn't exist).
pub fn lines(data_dir: &Path, file: &str) -> Vec<serde_json::Value> {
    match fs::read_to_string(data_dir.join(file)) {
        Ok(text) => text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The files in `doozers-sdk/<dir>` of `data_dir`.
pub fn sdk_files(data_dir: &Path, dir: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(data_dir.join("doozers-sdk").join(dir))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The echo binary running as a remote plugin.
pub struct Remote {
    child: Child,
    /// Where it listens.
    pub addr: SocketAddr,
}

impl Remote {
    /// Starts it listening on `127.0.0.1` (any port) with data directory `data`, accepting any
    /// caller.
    pub async fn start(data: &Path) -> Self {
        let mut command = Command::new(ECHO);
        command
            .args(["serve", "--listen", "127.0.0.1:0", "--data"])
            .arg(data)
            .arg("--no-auth")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("the listening line");
        let addr = line.strip_prefix("listening on ").unwrap().parse().unwrap();
        Self { child, addr }
    }
}

/// Whether the state is up.
pub fn running(state: &PluginState) -> bool {
    matches!(state, PluginState::Running { .. })
}
