//! The plugin host (PLAN sections 7.3 to 7.6): launching gRPC plugins (channels), connecting to
//! remote ones, and connecting them to the core.
//!
//! [`Launcher::launch_channel`] takes one configured plugin channel from discovery to a configured
//! plugin: it finds the binary ([`discover_plugin`]), kills an orphan an earlier core left running
//! ([`orphans`]), prepares the data directory, spawns the plugin through the sandbox trampoline
//! (or directly with `unsandboxed = true`) in its own process group with its end of a socket pair
//! as fd 3 and a per-launch token on stdin, reads the handshake line, connects the gRPC client,
//! and calls `Describe` and `Configure`. The result is a [`LaunchedPlugin`]: the connection, the
//! `Describe` and `Configure` results, and the [`PluginProcess`]. What differs between the kinds
//! of gRPC plugin is a [`PluginInstance`] and its [`KindSpec`](instance::KindSpec).
//!
//! [`Launcher::connect_remote`] does the same for a remote plugin channel (one with `address`)
//! that someone else runs: TCP, optionally TLS, a bearer token or OAuth client credentials
//! ([`oauth`]), then `Describe` and `Configure`. The result is a [`RemotePlugin`].
//!
//! [`RemoteChannel`] is a plugin's `ChannelService` as a `doozers_types::Channel`. [`PluginHost`]
//! supervises every configured plugin channel ([`supervisor`]): it launches it (or connects to
//! it), registers its `RemoteChannel` with the registry and the session manager
//! ([`ChannelWiring`]), checks its health, relaunches (or reconnects) it with backoff, records a
//! launched plugin's `Describe` answer in the cache ([`DescribeCache`]), and stops it (or
//! disconnects) at shutdown. See `Docs/technical/plugin-host.md`.

mod describe_cache;
mod descriptions;
mod grpc;
mod instance;
mod instance_files;
mod oauth;
mod orphans;
mod process;
mod remote;
mod remote_channel;
mod remote_environment;
mod remote_provider;
mod spec;
pub mod supervisor;
mod upload;

use async_trait::async_trait;
use std::ffi::OsString;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use doozers_plugin_sdk::tls::rustls::RootCertStore;
use doozers_proto::handshake::{
    EXIT_NO_SHARED_PROTOCOL, HandshakeError, HandshakeLine, SOCKET_COMMAND,
};
use doozers_proto::plugin::v1::{
    ConfigureRequest, DescribeRequest, DescribeResponse, SandboxGrants, ShutdownRequest,
    describe_response,
};
use doozers_store::{BlobStore, InstanceId, InstanceKey};
use doozers_types::{Channel, Environment as _, validate_settings, without_blank};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::process::ChildStdout;
use tonic_health::pb::HealthCheckRequest;
use tonic_health::pb::health_check_response::ServingStatus;
use tracing::{Instrument as _, info, warn};

pub use self::describe_cache::{DescribeCache, DescribeInfo, RequestedGrants};
pub(crate) use self::descriptions::{Descriptions, Stamp};
pub use self::grpc::{CallMetadata, PluginConnection, PluginTransport};
use self::instance::{InstanceRuntime, PluginInstance, check_describe, declared_fields};
pub(crate) use self::instance_files::remove_instance_files;
pub use self::process::{PluginProcess, STDERR_TARGET};
pub use self::remote::{REMOTE_CONNECT_TIMEOUT, REMOTE_SHUTDOWN_TIMEOUT, RemotePlugin, Secrets};
pub use self::remote_channel::{BLOB_CHUNK_TIMEOUT, ChannelLimits, RemoteChannel};
pub use self::remote_environment::RemoteEnvironment;
pub use self::remote_provider::{LIST_MODELS_TIMEOUT, ProviderLimits, RemoteProvider};
use self::spec::{OFFERED_PROTOCOLS, launch_spec};
use self::supervisor::{HEALTH_TIMEOUT, Launch, LaunchFailure, Running, Supervision};
pub use self::supervisor::{PluginState, PluginStatus};
use crate::admin::{PluginControl, PluginRunState, PluginRuntime};
use crate::config::{
    ChannelInstance, Config, ConfigHash, EnvironmentInstance, InstanceName, Kind, ProviderInstance,
    Secret, discover_plugin, plugin_binary, scrub,
};
use crate::identity::{NamespaceError, validate_namespace};
use crate::paths::{DataRoot, PathsError};
use crate::plugins::{ConnectionError, Plugins};
use crate::providers::ProviderSettings;
use crate::registry::{EnvironmentCapabilities, Registry};
use crate::sandbox::{self, SpecError, TMP_DIR_NAME};
use crate::sessions::Sessions;

/// Locks a std mutex, ignoring poisoning: every update of what these guard is one assignment.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a plugin has to print its handshake line (PLAN section 7.4).
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `Describe` may take.
pub const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `Configure` may take: plugins connect to their service in it (an IRC server,
/// WhatsApp).
pub const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long an environment plugin's `Info` may take.
pub const INFO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a provider whose plugin isn't up is withdrawn from the registry.
const PLUGIN_DOWN: &str = "its plugin isn't running";

/// What [`PluginHost::start_channel`] calls with the `Describe` of a channel instance's plugin
/// each time it comes up, before the launch counts as done.
pub type DescribedHook =
    Arc<dyn Fn(DescribeInfo) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// How long [`LaunchedPlugin::stop`] waits after `Shutdown` before `SIGTERM` by default: the SDK
/// drains for up to 5 seconds.
pub const STOP_GRACE: Duration = Duration::from_secs(10);

/// How long a plugin gets after `SIGTERM` before `SIGKILL`.
pub const TERM_GRACE: Duration = Duration::from_secs(5);

/// How long a plugin that was only asked what it is gets, after `Shutdown`, to exit.
const PROBE_STOP_GRACE: Duration = Duration::from_secs(3);

/// The core's minor version of protocol major 1, sent in `Describe` (PLAN section 7.8).
pub const CORE_PROTOCOL_MINOR: u32 = 0;

/// How long the core waits for a plugin that closed stdout before the handshake line to exit.
const EXIT_AFTER_EOF: Duration = Duration::from_secs(2);

/// How long the core waits for a failed plugin's last stderr lines.
const STDERR_DRAIN: Duration = Duration::from_secs(1);

/// The longest handshake line read; anything longer is malformed.
const MAX_HANDSHAKE_LINE: u64 = 256;

/// A launch (or a remote plugin's connection) failed. Every message is safe to log:
/// plugin-provided text has the instance's secrets and the token scrubbed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LaunchError {
    /// The instance isn't a launched plugin (built-in or remote).
    #[error("the instance is not a launched plugin")]
    NotLaunched,
    /// The instance isn't a remote plugin.
    #[error("the instance is not a remote plugin")]
    NotRemote,
    /// No credentials for a remote plugin: the OAuth token request failed, or the bearer token
    /// can't be sent.
    #[error("cannot authenticate to the plugin: {0}")]
    Auth(String),
    /// The binary is neither in `<root>/plugins/` nor on `PATH`.
    #[error("plugin binary {binary} not found in {} or on PATH", .plugins_dir.display())]
    NotFound {
        /// `doozers-<kind>-<component>`.
        binary: String,
        /// `<root>/plugins/`.
        plugins_dir: PathBuf,
    },
    /// The host can't sandbox plugins (the startup check failed) and the instance is sandboxed.
    #[error("the plugin sandbox is unavailable on this host: {0}")]
    SandboxUnavailable(String),
    /// Preparing the launch (pid file, data directory, spec file) failed.
    #[error("cannot {action} {}: {source}", .path.display())]
    Prepare {
        /// What failed.
        action: &'static str,
        /// The path it failed on.
        path: PathBuf,
        /// Why.
        source: io::Error,
    },
    /// A path for the instance couldn't be built.
    #[error(transparent)]
    Paths(#[from] PathsError),
    /// The sandbox spec built from the grants is invalid.
    #[error(transparent)]
    Spec(#[from] SpecError),
    /// The process couldn't be started.
    #[error("cannot start {}: {source}", .program.display())]
    Spawn {
        /// The trampoline or the plugin.
        program: PathBuf,
        /// Why.
        source: io::Error,
    },
    /// The sandbox trampoline failed (exit status 125, or 71 from macOS `sandbox-exec`).
    #[error("the sandbox trampoline failed ({status}){}", last_line(.stderr))]
    Sandbox {
        /// Its exit status.
        status: ExitStatus,
        /// The last stderr lines, scrubbed.
        stderr: Vec<String>,
    },
    /// The plugin shares no protocol major with the core (exit status 76).
    #[error("the plugin shares no protocol version with the core{}", last_line(.stderr))]
    NoSharedProtocol {
        /// The last stderr lines, scrubbed.
        stderr: Vec<String>,
    },
    /// The plugin exited (or closed stdout) before printing the handshake line.
    #[error("the plugin exited before the handshake ({status}){}", last_line(.stderr))]
    Exited {
        /// Its exit status.
        status: ExitStatus,
        /// The last stderr lines, scrubbed.
        stderr: Vec<String>,
    },
    /// No handshake line within the timeout.
    #[error("no handshake line within {timeout:?}{}", last_line(.stderr))]
    HandshakeTimeout {
        /// The timeout.
        timeout: Duration,
        /// The last stderr lines, scrubbed.
        stderr: Vec<String>,
    },
    /// The handshake line was malformed.
    #[error("{error}{}", last_line(.stderr))]
    Handshake {
        /// What's wrong with it.
        error: HandshakeError,
        /// The last stderr lines, scrubbed.
        stderr: Vec<String>,
    },
    /// The plugin chose a protocol major the core didn't offer.
    #[error("the plugin chose protocol {chosen}, which the core didn't offer")]
    Protocol {
        /// The major it chose.
        chosen: u32,
    },
    /// The gRPC connection couldn't be set up.
    #[error("cannot connect to the plugin: {0}")]
    Connect(String),
    /// `Describe` or `Configure` failed.
    #[error("{call} failed: {code:?}: {message}")]
    Rpc {
        /// `Describe` or `Configure`.
        call: &'static str,
        /// The status code (`DeadlineExceeded` for the core's own timeout).
        code: tonic::Code,
        /// The status message, scrubbed.
        message: String,
    },
    /// `Describe` doesn't match the binary: wrong kind, wrong name, or missing capabilities.
    #[error("the plugin doesn't match its binary {binary}: {reason}")]
    Mismatch {
        /// `doozers-<kind>-<component>`.
        binary: String,
        /// What doesn't match.
        reason: String,
    },
    /// The instance settings `Describe` declares are malformed (a repeated key, an enum without
    /// choices, a default of the wrong type).
    #[error("the plugin declares invalid instance settings: {reason}")]
    InvalidFields {
        /// What is wrong.
        reason: String,
    },
    /// The instance's settings don't fit the fields the plugin declares. The core found it, so
    /// `Configure` wasn't called.
    #[error("the instance's settings don't fit what the plugin declares: {}", .problems.join("; "))]
    Settings {
        /// One entry per problem: the key and what is wrong. Never a value.
        problems: Vec<String>,
    },
    /// The identity namespace from `Configure` isn't the plugin's own.
    #[error(transparent)]
    Namespace(#[from] NamespaceError),
}

impl LaunchError {
    /// Whether relaunching with backoff may help. `false` means not until the binary or the
    /// configuration changes: the sandbox trampoline failed, no shared protocol, a `Describe`
    /// mismatch, instance settings that are malformed or don't fit the declared ones, a config the
    /// plugin rejects, a bad namespace, or no binary at all.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Prepare { .. }
            | Self::Spawn { .. }
            | Self::Exited { .. }
            | Self::HandshakeTimeout { .. }
            | Self::Handshake { .. }
            | Self::Connect(_)
            | Self::Auth(_) => true,
            Self::Rpc { call, code, .. } => {
                *call == "Describe"
                    || !matches!(
                        code,
                        tonic::Code::InvalidArgument
                            | tonic::Code::FailedPrecondition
                            | tonic::Code::Internal
                            | tonic::Code::Unimplemented
                    )
            }
            _ => false,
        }
    }

    /// The plugin's last stderr lines (scrubbed), for failures before the handshake completed.
    pub fn stderr(&self) -> &[String] {
        match self {
            Self::Sandbox { stderr, .. }
            | Self::NoSharedProtocol { stderr }
            | Self::Exited { stderr, .. }
            | Self::HandshakeTimeout { stderr, .. }
            | Self::Handshake { stderr, .. } => stderr,
            _ => &[],
        }
    }
}

/// `: <the last non-empty line>`, or nothing.
fn last_line(lines: &[String]) -> String {
    lines
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| format!(": {line}"))
        .unwrap_or_default()
}

/// Looks up an environment variable (for `PATH`).
type EnvFn = dyn Fn(&str) -> Option<OsString> + Send + Sync;

/// Launches plugins for one data root, and connects to remote ones.
#[derive(Clone)]
pub struct Launcher {
    root: DataRoot,
    trampoline: PathBuf,
    sandbox: Result<(), String>,
    env: Arc<EnvFn>,
    handshake_timeout: Duration,
    /// Trusted for remote plugins over TLS instead of the bundled roots.
    remote_roots: Option<Arc<RootCertStore>>,
}

impl std::fmt::Debug for Launcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launcher")
            .field("root", &self.root)
            .field("trampoline", &self.trampoline)
            .field("sandbox", &self.sandbox)
            .finish_non_exhaustive()
    }
}

impl Launcher {
    /// A launcher for `root` whose sandbox trampoline is `trampoline` (the `doozers` binary, run as
    /// `doozers sandbox-exec`). `sandbox` is the result of the host's sandbox check
    /// ([`sandbox::check_host`], which `serve` runs once at startup): an error refuses every
    /// sandboxed launch with that one message (PLAN section 12.1). It finds binaries on the
    /// process's `PATH`, waits [`HANDSHAKE_TIMEOUT`] for the handshake line, and checks remote
    /// plugins' TLS certificates against the bundled Mozilla roots.
    pub fn new(root: DataRoot, trampoline: PathBuf, sandbox: Result<(), String>) -> Self {
        Self {
            root,
            trampoline,
            sandbox,
            env: Arc::new(|name| std::env::var_os(name)),
            handshake_timeout: HANDSHAKE_TIMEOUT,
            remote_roots: None,
        }
    }

    /// Looks up `PATH` (for discovery) with `env` instead of the process environment.
    #[must_use]
    pub fn env(mut self, env: impl Fn(&str) -> Option<OsString> + Send + Sync + 'static) -> Self {
        self.env = Arc::new(env);
        self
    }

    /// Waits `timeout` for the handshake line instead of [`HANDSHAKE_TIMEOUT`].
    #[must_use]
    pub fn handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Checks remote plugins' TLS certificates against `roots` instead of the bundled Mozilla
    /// roots (tests with their own certificate authority).
    #[must_use]
    pub fn remote_tls_roots(mut self, roots: RootCertStore) -> Self {
        self.remote_roots = Some(Arc::new(roots));
        self
    }

    /// The data root.
    pub fn root(&self) -> &DataRoot {
        &self.root
    }

    /// The binary a launch of the `kind` plugin `component` would run now, links resolved (the
    /// same lookup as the launch), or `None` if there is none.
    pub fn find_binary(&self, kind: Kind, component: &str) -> Option<PathBuf> {
        let found = discover_plugin(&self.root, kind, component, &*self.env)?;
        fs::canonicalize(found).ok()
    }

    /// Launches the plugin channel `instance`, up to a successful `Configure`. Logs under a
    /// `launch` span, which also carries the plugin's stderr.
    ///
    /// # Errors
    ///
    /// [`LaunchError`]; the plugin is stopped (its whole process group killed) first.
    pub async fn launch_channel(
        &self,
        instance: &ChannelInstance,
    ) -> Result<LaunchedPlugin, LaunchError> {
        let instance = PluginInstance::channel(instance).ok_or(LaunchError::NotLaunched)?;
        self.launch_plugin(&instance).await
    }

    /// [`launch_channel`](Self::launch_channel) for the environment `instance`. `Describe` must
    /// report an environment plugin.
    ///
    /// # Errors
    ///
    /// [`LaunchError`]; the plugin is stopped (its whole process group killed) first.
    pub async fn launch_environment(
        &self,
        instance: &EnvironmentInstance,
    ) -> Result<LaunchedPlugin, LaunchError> {
        self.launch_plugin(&PluginInstance::environment(instance))
            .await
    }

    /// [`launch_channel`](Self::launch_channel) for an instance of any kind.
    pub(crate) async fn launch_plugin(
        &self,
        instance: &PluginInstance,
    ) -> Result<LaunchedPlugin, LaunchError> {
        let InstanceRuntime::Launched(launch) = &instance.runtime else {
            return Err(LaunchError::NotLaunched);
        };
        let span = tracing::info_span!("launch");
        self.launch(instance, &launch.binary, &launch.sandbox, span.clone())
            .instrument(span)
            .await
    }

    async fn launch(
        &self,
        instance: &PluginInstance,
        binary_name: &str,
        sandbox: &crate::config::Sandbox,
        span: tracing::Span,
    ) -> Result<LaunchedPlugin, LaunchError> {
        let key = instance.key.as_str();
        let sandboxed = !sandbox.unsandboxed;
        if sandboxed && let Err(reason) = &self.sandbox {
            return Err(LaunchError::SandboxUnavailable(reason.clone()));
        }
        let found = discover_plugin(&self.root, instance.kind(), &instance.component, &*self.env)
            .ok_or_else(|| LaunchError::NotFound {
            binary: binary_name.to_owned(),
            plugins_dir: self.root.plugins_dir(),
        })?;
        // The file granted, recorded, and run are the same: the binary with links resolved.
        let binary = fs::canonicalize(&found).map_err(|source| LaunchError::Prepare {
            action: "resolve",
            path: found.clone(),
            source,
        })?;

        let pid_file = self.root.pid_file(instance.kind(), key)?;
        match orphans::cleanup(&pid_file, &binary).await {
            Ok(orphans::Cleanup::Killed(pid)) => {
                warn!(pid, binary = %binary.display(), "killed an orphaned plugin process");
            }
            Ok(_) => {}
            Err(source) => {
                return Err(LaunchError::Prepare {
                    action: "clean up the pid file",
                    path: pid_file,
                    source,
                });
            }
        }

        let data_dir = self.root.plugin_data_dir(instance.kind(), key)?;
        prepare_data_dir(&data_dir)?;
        let spec = launch_spec(&data_dir, &binary, sandbox);
        spec.validate()?;

        let token = Secret::new(grpc::hex(&random_bytes::<32>().map_err(|source| {
            LaunchError::Prepare {
                action: "generate a token for",
                path: binary.clone(),
                source,
            }
        })?));
        let secrets: Arc<[Secret]> = instance
            .config
            .secrets()
            .cloned()
            .chain([token.clone()])
            .collect();

        let spec_file;
        let (program, args, env) = if sandboxed {
            spec_file = self.root.sandbox_spec_file(instance.kind(), key)?;
            write_private(&spec_file, spec.to_json()?.as_bytes()).map_err(|source| {
                LaunchError::Prepare {
                    action: "write the sandbox spec",
                    path: spec_file.clone(),
                    source,
                }
            })?;
            let args = vec![
                OsString::from("sandbox-exec"),
                spec_file.clone().into(),
                "--".into(),
                binary.clone().into(),
                SOCKET_COMMAND.into(),
            ];
            (self.trampoline.as_path(), args, None)
        } else {
            warn!(
                binary = %binary.display(),
                "running the plugin unsandboxed (`unsandboxed = true`)",
            );
            let env = sandbox::scrubbed_env(&spec, &|name| std::env::var_os(name));
            (
                binary.as_path(),
                vec![OsString::from(SOCKET_COMMAND)],
                Some((env, data_dir.as_path())),
            )
        };

        let spawned = process::spawn(
            process::SpawnSpec {
                program,
                args,
                env,
                token: &token,
                pid_file: &pid_file,
                binary: &binary,
                secrets: secrets.clone(),
            },
            &span,
        )
        .await
        .map_err(|source| LaunchError::Spawn {
            program: program.to_path_buf(),
            source,
        })?;
        info!(
            pid = spawned.process.pid(),
            sandboxed, "plugin process started"
        );

        let mut process = spawned.process;
        let result = self
            .connect(
                instance,
                spawned.stdout,
                spawned.core_end,
                &token,
                &secrets,
                sandboxed,
                &mut process,
            )
            .await;
        match result {
            Ok((connection, describe, identity_namespace)) => {
                info!(
                    pid = process.pid(),
                    version = %describe.version,
                    identity_namespace,
                    "plugin launched",
                );
                Ok(LaunchedPlugin {
                    kind: instance.kind(),
                    instance: instance.name.clone(),
                    component: instance.component.clone(),
                    binary,
                    sandboxed,
                    describe,
                    identity_namespace,
                    connection,
                    process,
                    secrets,
                    span,
                })
            }
            Err(error) => {
                if let Err(kill) = process.kill().await {
                    warn!(error = %kill, "cannot kill the failed plugin");
                }
                Err(error)
            }
        }
    }

    /// Everything after the spawn: the handshake line, the connection, `Describe`, `Configure`,
    /// and the namespace check.
    #[allow(clippy::too_many_arguments)]
    async fn connect(
        &self,
        instance: &PluginInstance,
        stdout: ChildStdout,
        core_end: std::os::unix::net::UnixStream,
        token: &Secret,
        secrets: &[Secret],
        sandboxed: bool,
        process: &mut PluginProcess,
    ) -> Result<(PluginConnection, DescribeResponse, String), LaunchError> {
        let mut stdout = BufReader::new(stdout);
        let read = tokio::time::timeout(self.handshake_timeout, read_line(&mut stdout)).await;
        let line = match read {
            Err(_) => {
                return Err(LaunchError::HandshakeTimeout {
                    timeout: self.handshake_timeout,
                    stderr: failed_stderr(process).await,
                });
            }
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None) | Err(_)) => {
                let status = match tokio::time::timeout(EXIT_AFTER_EOF, process.wait()).await {
                    Ok(Ok(status)) => status,
                    _ => process
                        .kill()
                        .await
                        .map_err(|e| LaunchError::Connect(e.to_string()))?,
                };
                let stderr = failed_stderr(process).await;
                return Err(match classify_exit(status, sandboxed) {
                    EarlyExit::Sandbox => LaunchError::Sandbox { status, stderr },
                    EarlyExit::NoSharedProtocol => LaunchError::NoSharedProtocol { stderr },
                    EarlyExit::Other => LaunchError::Exited { status, stderr },
                });
            }
        };
        let handshake = match HandshakeLine::parse(&line) {
            Ok(handshake) => handshake,
            Err(error) => {
                return Err(LaunchError::Handshake {
                    error,
                    stderr: failed_stderr(process).await,
                });
            }
        };
        if !OFFERED_PROTOCOLS.contains(&handshake.protocol) {
            return Err(LaunchError::Protocol {
                chosen: handshake.protocol,
            });
        }
        // After the line, stdout is drained and ignored; the task ends when the plugin closes it.
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
        });

        let connection = PluginConnection::connect(core_end, token)
            .await
            .map_err(|e| LaunchError::Connect(e.to_string()))?;
        let (describe, namespace) = describe_and_configure(&connection, instance, secrets).await?;
        Ok((connection, describe, namespace))
    }
}

/// `Describe` (checked against the kind and the component), `Configure` with the instance config,
/// and for a kind with identity namespaces the namespace check, over a new connection to
/// `instance`'s plugin. Plugin text in errors is scrubbed with `secrets`.
async fn describe_and_configure(
    connection: &PluginConnection,
    instance: &PluginInstance,
    secrets: &[Secret],
) -> Result<(DescribeResponse, String), LaunchError> {
    let secrets: Vec<&Secret> = secrets.iter().collect();
    let rpc_error = |call, status: tonic::Status| LaunchError::Rpc {
        call,
        code: status.code(),
        message: scrub(status.message(), &secrets),
    };

    let request = DescribeRequest {
        core_protocol_minor: CORE_PROTOCOL_MINOR,
        core_features: Vec::new(),
    };
    let describe = tokio::time::timeout(DESCRIBE_TIMEOUT, connection.plugin().describe(request))
        .await
        .unwrap_or_else(|_| Err(timed_out(DESCRIBE_TIMEOUT)))
        .map_err(|status| rpc_error("Describe", status))?
        .into_inner();
    check_describe(&describe, instance.spec, &instance.component).map_err(|reason| {
        LaunchError::Mismatch {
            binary: plugin_binary(instance.kind(), &instance.component),
            reason: scrub(&reason, &secrets),
        }
    })?;

    // A probe only wants to know what the plugin is, so no instance's settings are checked and
    // nothing is configured.
    if instance.probe {
        declared_fields(&describe).map_err(|reason| LaunchError::InvalidFields {
            reason: scrub(&reason, &secrets),
        })?;
        return Ok((describe, String::new()));
    }
    // The core checks the settings against the fields the plugin declared, and the plugin's own
    // validation in `Configure` covers the rest. A plugin that declares none isn't checked. One
    // that does gets the settings without the blank ones, so a setting left blank is as good as
    // one left out, whatever the plugin's own parser makes of an empty string.
    let mut config = instance.config.to_json();
    if let Some(fields) =
        declared_fields(&describe).map_err(|reason| LaunchError::InvalidFields {
            reason: scrub(&reason, &secrets),
        })?
    {
        validate_settings(&fields, &config).map_err(|errors| LaunchError::Settings {
            problems: errors.iter().map(ToString::to_string).collect(),
        })?;
        config = without_blank(&config);
    }

    // A remote plugin keeps the instance's state under its key. A launched plugin has a data
    // directory of its own, and an environment has no key.
    let instance_key = match instance.runtime {
        InstanceRuntime::Remote(_) => instance.instance_key.clone(),
        InstanceRuntime::Launched(_) => Vec::new(),
    };
    let request = ConfigureRequest {
        instance: instance.label.clone(),
        config_json: config.to_string(),
        instance_key,
    };
    let configured =
        tokio::time::timeout(CONFIGURE_TIMEOUT, connection.plugin().configure(request))
            .await
            .unwrap_or_else(|_| Err(timed_out(CONFIGURE_TIMEOUT)))
            .map_err(|status| rpc_error("Configure", status))?
            .into_inner();
    let namespace = configured.identity_namespace;
    if instance.spec.identity_namespace {
        validate_namespace(&instance.component, &namespace).map_err(|error| match error {
            // The namespace is plugin text built from config; scrub it like any other.
            NamespaceError::WrongComponent {
                component,
                namespace,
            } => NamespaceError::WrongComponent {
                component,
                namespace: scrub(&namespace, &secrets),
            },
            NamespaceError::Malformed { namespace } => NamespaceError::Malformed {
                namespace: scrub(&namespace, &secrets),
            },
        })?;
    }
    Ok((describe, namespace))
}

/// The plugin's stderr tail once it has ended (bounded).
async fn failed_stderr(process: &mut PluginProcess) -> Vec<String> {
    if process.exit_status().is_none() {
        let _ = process.kill().await;
    }
    process.stderr_closed(STDERR_DRAIN).await;
    process.stderr_tail()
}

fn timed_out(timeout: Duration) -> tonic::Status {
    tonic::Status::deadline_exceeded(format!("no answer within {timeout:?}"))
}

/// How a plugin that exited before its handshake line failed.
#[derive(Debug, PartialEq, Eq)]
enum EarlyExit {
    /// The trampoline (or macOS `sandbox-exec`) failed: don't retry.
    Sandbox,
    /// Exit status 76: no shared protocol.
    NoSharedProtocol,
    /// Anything else.
    Other,
}

fn classify_exit(status: ExitStatus, sandboxed: bool) -> EarlyExit {
    if status.code() == Some(EXIT_NO_SHARED_PROTOCOL) {
        EarlyExit::NoSharedProtocol
    } else if sandboxed && sandbox::is_trampoline_failure(status) {
        EarlyExit::Sandbox
    } else {
        EarlyExit::Other
    }
}

/// Reads one line of at most [`MAX_HANDSHAKE_LINE`] bytes. `None` at end-of-file.
async fn read_line(stdout: &mut BufReader<ChildStdout>) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    let read = stdout
        .take(MAX_HANDSHAKE_LINE)
        .read_until(b'\n', &mut line)
        .await?;
    Ok((read > 0).then(|| String::from_utf8_lossy(&line).into_owned()))
}

/// Creates the data directory and its `tmp/` (mode 0700), and refuses a data directory that is a
/// symbolic link, as the trampoline does.
pub(crate) fn prepare_data_dir(data_dir: &Path) -> Result<(), LaunchError> {
    fn prepare(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> LaunchError {
        let path = path.to_path_buf();
        move |source| LaunchError::Prepare {
            action,
            path,
            source,
        }
    }
    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(data_dir)
        .map_err(prepare("create the data directory", data_dir))?;
    let meta = fs::symlink_metadata(data_dir).map_err(prepare("inspect", data_dir))?;
    if !meta.is_dir() {
        return Err(prepare("use the data directory", data_dir)(
            io::Error::other("it is a symbolic link or not a directory"),
        ));
    }
    let tmp = data_dir.join(TMP_DIR_NAME);
    builder
        .create(&tmp)
        .map_err(prepare("create the temporary directory", &tmp))?;
    Ok(())
}

/// Writes `contents` to `path` atomically with mode 0600.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("no parent directory"))?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(contents)?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes)
}

/// A launched, configured plugin: what supervision and the `RemoteChannel` adapter
/// build on.
#[derive(Debug)]
#[non_exhaustive]
pub struct LaunchedPlugin {
    /// The kind of plugin.
    pub kind: Kind,
    /// The instance.
    pub instance: InstanceName,
    /// Its component, `<name>` of `doozers-<kind>-<name>`.
    pub component: String,
    /// The binary that runs, symlinks resolved.
    pub binary: PathBuf,
    /// Whether it runs in the sandbox.
    pub sandboxed: bool,
    /// Its `Describe` answer (kind and name already checked).
    pub describe: DescribeResponse,
    /// The identity namespace `Configure` returned, already checked.
    pub identity_namespace: String,
    /// The gRPC connection.
    pub connection: PluginConnection,
    /// The process (its stderr is being logged).
    pub process: PluginProcess,
    /// The instance's secret values and the launch token: scrub plugin-provided text with them
    /// ([`scrub`]) before logging it.
    pub secrets: Arc<[Secret]>,
    /// The `launch` span its logs belong under.
    pub span: tracing::Span,
}

impl LaunchedPlugin {
    /// Stops the plugin (PLAN section 7.5): `Shutdown` and closing stdin, up to `grace` for it to
    /// exit, then `SIGTERM` to its process group, [`TERM_GRACE`] later `SIGKILL`; whatever is left
    /// of the group is killed too, and the pid file removed.
    ///
    /// # Errors
    ///
    /// Signalling or waiting for the process failed.
    pub async fn stop(mut self, grace: Duration) -> io::Result<ExitStatus> {
        let span = self.span.clone();
        async move {
            let start = Instant::now();
            if self.process.exit_status().is_none() {
                let mut client = self.connection.plugin();
                let shutdown = client.shutdown(ShutdownRequest::default());
                match tokio::time::timeout(grace, shutdown).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(status)) => tracing::debug!(%status, "Shutdown failed"),
                    Err(_) => tracing::debug!("Shutdown timed out"),
                }
                self.process.close_stdin();
                let remaining = grace.saturating_sub(start.elapsed());
                let _ = tokio::time::timeout(remaining, self.process.wait()).await;
            }
            let status = self.process.terminate(TERM_GRACE).await?;
            info!(%status, "plugin stopped");
            Ok(status)
        }
        .instrument(span)
        .await
    }
}

/// Where launched channels go: the registry (lookups, replies) and the session manager (their
/// events), with the blob store for their attachments.
#[derive(Debug, Clone)]
pub struct ChannelWiring {
    /// The registry the channel is registered with.
    pub registry: Arc<Registry>,
    /// The session manager that consumes the channel's events.
    pub sessions: Sessions,
    /// Where inbound attachments are stored and outbound ones read from.
    pub blobs: BlobStore,
}

impl ChannelWiring {
    /// Builds `plugin`'s [`RemoteChannel`] (with `limits`: a plain number is the largest
    /// attachment in bytes), registers it, and attaches it to the session manager, replacing the
    /// channel of an earlier launch.
    ///
    /// # Errors
    ///
    /// The reason the channel can't be registered: its `Describe` capabilities are invalid, or
    /// the instance isn't configured.
    pub fn attach(
        &self,
        plugin: &LaunchedPlugin,
        limits: impl Into<ChannelLimits>,
    ) -> Result<(), String> {
        let channel = RemoteChannel::new(plugin, self.blobs.clone(), limits)
            .map_err(|error| error.to_string())?;
        self.register(&plugin.instance, &plugin.component, Arc::new(channel))
    }

    /// [`attach`](Self::attach) for a remote plugin, replacing the channel of an earlier
    /// connection.
    ///
    /// # Errors
    ///
    /// As for [`attach`](Self::attach).
    pub fn attach_remote(
        &self,
        plugin: &RemotePlugin,
        limits: impl Into<ChannelLimits>,
    ) -> Result<(), String> {
        let channel = RemoteChannel::from_remote(plugin, self.blobs.clone(), limits)
            .map_err(|error| error.to_string())?;
        self.register(&plugin.instance, &plugin.component, Arc::new(channel))
    }

    fn register(
        &self,
        instance: &InstanceName,
        component: &str,
        channel: Arc<dyn Channel>,
    ) -> Result<(), String> {
        self.registry
            .register_channel(instance, channel.clone())
            .map_err(|error| error.to_string())?;
        self.sessions
            .attach_channel(instance.clone(), component.to_owned(), channel);
        Ok(())
    }

    /// Stops the session manager consuming the events of the channel instance `instance` (it
    /// returns once the pump has finished its event), and withdraws the registered channel, so
    /// the plugin can be closed or replaced.
    async fn detach(&self, instance: &str) {
        self.sessions.detach_channel(instance).await;
    }

    /// Withdraws the registered channel of `instance`, after its plugin is gone.
    fn unregister(&self, instance: &InstanceName) {
        self.registry.unregister_channel(instance);
    }
}

/// The gRPC plugins of a running core, each supervised ([`supervisor`]): launched (or, if remote,
/// connected to), registered (a channel with the registry and the session manager, an
/// environment with the registry), health-checked, relaunched (or reconnected) with backoff, and
/// stopped (or disconnected) at shutdown. Its [`statuses`](Self::statuses) are what
/// `doozers status` shows.
///
/// Channel instances are added, replaced, and removed while Doozers runs
/// ([`start_channel`](Self::start_channel), [`remove_channel`](Self::remove_channel)), each keyed
/// by its instance id: its data directory is `data/channel/<id>/`, and its pid file and sandbox
/// spec are named by the id, so a rename moves nothing. Every instance has its own supervisor, so
/// its status, restart backoff, and the calls it makes are its own. Environments are still
/// configured in `doozers.toml` and started once ([`start_environments`](Self::start_environments)).
#[derive(Debug)]
pub struct PluginHost {
    launcher: Launcher,
    wiring: ChannelWiring,
    /// The credentials a remote plugin is connected with.
    plugins: Plugins,
    channels: Supervision,
    environments: Supervision,
    providers: Supervision,
    /// The first launch of each channel instance started since the last
    /// [`started`](Self::started), which waits for them.
    first_attempts: Mutex<Vec<tokio::sync::oneshot::Receiver<()>>>,
}

impl PluginHost {
    /// A host supervising nothing yet that hands launched channels to `wiring` (and launched
    /// environments to its registry), with the `Describe` caches of the launcher's data root.
    /// A remote plugin is connected with the credentials in `plugins`, and reconnected when they
    /// change.
    pub fn new(launcher: Launcher, wiring: ChannelWiring, plugins: Plugins) -> Self {
        let cache = |kind| DescribeCache::new(launcher.root(), kind);
        let (channels, environments, providers) = (
            Supervision::new(cache(Kind::Channel)),
            Supervision::new(cache(Kind::Environment)),
            Supervision::new(cache(Kind::Provider)),
        );
        Self {
            launcher,
            wiring,
            plugins,
            channels,
            environments,
            providers,
            first_attempts: Mutex::default(),
        }
    }

    /// Starts supervising every plugin environment in `config`, launched or remote, and returns
    /// once each has had its first launch (or connection) attempt: up and registered
    /// ([`Registry::register_environment`] once the plugin has answered `Info`), or failed
    /// (logged, and relaunched with backoff or once its binary changes; a remote plugin is always
    /// retried with backoff).
    ///
    /// Cancel-safe: dropping the future (a shutdown during startup) leaves supervision running
    /// until [`PluginHost::stop_all`], which also abandons launches in progress (killing their
    /// process groups).
    pub async fn start_environments(&self, config: &Config) {
        let attempts: Vec<_> = config
            .environments
            .values()
            .map(|instance| {
                let attach = Arc::new(EnvironmentAttach {
                    registry: self.wiring.registry.clone(),
                    instance: instance.name.clone(),
                });
                let environment = PluginInstance::environment(instance);
                self.supervise(&self.environments, environment, attach)
            })
            .collect();
        futures::future::join_all(attempts).await;
    }

    /// Starts the channel instance `id`, called `instance.name`, of the plugin `plugin` (the
    /// name of its `[channel.<plugin>]` table): launches its program or connects to it, with
    /// `limits` on the calls it makes, and registers its channel when it is up. An instance that
    /// is supervised already is replaced, which is how a change of settings reconnects:
    ///
    /// 1. The session manager stops consuming the old instance's events, after the event it is
    ///    handling, so nothing is stored and left unacked.
    /// 2. The old supervisor stops its plugin: `Shutdown`, then `SIGTERM`, then `SIGKILL` to its
    ///    process group.
    /// 3. Only then does the new supervisor launch, with the new settings, in the same data
    ///    directory. It registers its channel and attaches it to the session manager. Events the
    ///    old plugin sent and the core hadn't acked are sent again, and the inbox drops the ones
    ///    the core had stored, by event id. Sends the old plugin was making fail as unavailable,
    ///    and the outbox sends them again.
    ///
    /// `instance_key` is the stored instance's key ([`doozers_store::Instance::key`]), which a
    /// remote plugin keeps the instance's state under, so step 3 holds for a remote plugin too: it
    /// finds the files and the unacked events the instance had, whatever its settings now are. A
    /// launched plugin has a data directory of its own and isn't sent the key.
    ///
    /// Returns once step 1 is done and the new supervisor is started: the launch itself is the
    /// supervisor's, and shows in [`channel_status`](Self::channel_status). A built-in channel
    /// isn't a plugin and is refused.
    ///
    /// `described`, if there is one, is awaited with what the plugin reports in `Describe` each
    /// time the instance comes up and is registered, before its first launch counts as done
    /// ([`started`](Self::started)): it is how an instance that runs on the settings of
    /// `doozers.toml` gets them imported once its plugin answers. It runs inside the supervisor,
    /// so it must be quick.
    ///
    /// # Errors
    ///
    /// The reason `instance` isn't a plugin channel.
    pub async fn start_channel(
        &self,
        id: InstanceId,
        instance_key: InstanceKey,
        plugin: &InstanceName,
        instance: &ChannelInstance,
        limits: ChannelLimits,
        described: Option<DescribedHook>,
    ) -> Result<(), String> {
        let key = id.to_string();
        let launching = PluginInstance::channel_keyed(instance, key.clone(), plugin.clone())
            .ok_or_else(|| format!("the channel `{}` is built into Doozers", instance.name))?
            .with_instance_key(instance_key);
        if let Some(earlier) = self.channels.status_of(&key) {
            self.wiring.detach(earlier.instance.as_str()).await;
        }
        let attach = Arc::new(ChannelAttach {
            wiring: self.wiring.clone(),
            limits,
            described,
        });
        let first = self.supervise_keyed(&self.channels, key, launching, attach);
        self.track(first);
        Ok(())
    }

    /// Stops the channel instance `id` and forgets it: its events are no longer consumed, its
    /// plugin is stopped (or its connection closed), and its channel is unregistered. Returns
    /// when that is done. Does nothing for an instance that isn't supervised. Its data directory
    /// stays.
    ///
    /// With `forget`, the instance is being removed for good, and a remote plugin that is
    /// connected is told so in its `Shutdown`, so that it deletes the state it keeps for the
    /// instance. That is best effort: an instance that isn't connected when it is removed, or a
    /// plugin that can't be reached, leaves the state for the plugin's own sweep. An instance that
    /// isn't supervised is told by [`forget_channel`](Self::forget_channel).
    pub async fn remove_channel(&self, id: InstanceId, forget: bool) {
        let key = id.to_string();
        let Some(status) = self.channels.status_of(&key) else {
            return;
        };
        self.wiring.detach(status.instance.as_str()).await;
        self.channels.remove(&key, forget).await;
        self.wiring.unregister(&status.instance);
    }

    /// Tells the remote plugin of the channel instance `id`, which isn't supervised, to delete
    /// the state it keeps for the instance: connects once, configures the instance as a start
    /// does, sends `Shutdown` with `forget`, and disconnects. For an instance that was stopped
    /// before it was removed ([`remove_channel`](Self::remove_channel) finds nothing to tell).
    /// Does nothing for a launched plugin, whose data directory the core deletes. Best effort: a
    /// plugin that can't be reached leaves the state for its own sweep.
    pub async fn forget_channel(
        &self,
        id: InstanceId,
        instance_key: InstanceKey,
        plugin: &InstanceName,
        instance: &ChannelInstance,
    ) {
        let Some(forgotten) =
            PluginInstance::channel_keyed(instance, id.to_string(), plugin.clone())
                .filter(|forgotten| matches!(forgotten.runtime, InstanceRuntime::Remote(_)))
        else {
            return;
        };
        let forgotten = forgotten.with_instance_key(instance_key);
        let auth = match self
            .plugins
            .connection(forgotten.kind(), forgotten.plugin.as_str())
            .await
        {
            Ok(auth) => auth,
            Err(error) => {
                warn!(instance = %instance.name, %error, "cannot tell the plugin to forget a removed channel instance");
                return;
            }
        };
        match self.launcher.connect_remote_plugin(&forgotten, auth).await {
            Ok(remote) => remote.stop(REMOTE_SHUTDOWN_TIMEOUT, true).await,
            Err(error) => {
                warn!(instance = %instance.name, %error, "cannot tell the plugin to forget a removed channel instance");
            }
        }
    }

    /// Relaunches the channel instance `id` now, with the settings it has, skipping its backoff.
    /// `false` if it isn't supervised.
    pub fn restart_channel(&self, id: InstanceId) -> bool {
        self.channels.restart_key(&id.to_string())
    }

    /// The status of the supervised channel instance `id`.
    pub fn channel_status(&self, id: InstanceId) -> Option<PluginStatus> {
        self.channels.status_of(&id.to_string())
    }

    /// Starts the provider instance `id` of the plugin that `table` is the `[provider.<plugin>]`
    /// table of: launches its program or connects to it, with `limits` on its completions, and
    /// registers its provider (`settings`, which names the instance and says who owns it) when it
    /// is up and withdraws it with a reason when it goes. `label` is what the instance's logs
    /// and the plugin call it. An instance that is supervised already is replaced, as for a
    /// channel ([`start_channel`](Self::start_channel)): its plugin stops first, and the new one
    /// launches in the same data directory with the new settings. Completions the old plugin was
    /// making end as unavailable.
    ///
    /// `instance_key` is the stored instance's key, which a remote plugin keeps the instance's
    /// state under.
    ///
    /// Returns once the new supervisor is started: the launch itself is the supervisor's, and
    /// shows in [`provider_status`](Self::provider_status). Until the plugin is up, the provider
    /// isn't registered, and the registry says the plugin isn't running.
    ///
    /// # Errors
    ///
    /// The reason `table` isn't a plugin provider.
    pub fn start_provider(
        &self,
        id: InstanceId,
        instance_key: InstanceKey,
        label: String,
        table: &ProviderInstance,
        mut settings: ProviderSettings,
        limits: ProviderLimits,
    ) -> Result<(), String> {
        let key = id.to_string();
        settings.id = Some(id);
        let redacted = toml::Table::try_from(settings.config.redacted()).unwrap_or_default();
        let launching = PluginInstance::provider(
            table,
            supervised_name(&settings),
            label,
            key.clone(),
            settings.config.clone(),
            ConfigHash::of(&redacted),
        )
        .ok_or_else(|| format!("the provider `{}` is built into Doozers", table.name))?
        .with_instance_key(instance_key);
        let attach = Arc::new(ProviderAttach {
            registry: self.wiring.registry.clone(),
            blobs: self.wiring.blobs.clone(),
            settings,
            limits,
        });
        let first = self.supervise_keyed(&self.providers, key, launching, attach);
        self.track(first);
        Ok(())
    }

    /// Stops the provider instance `id` and forgets it: its plugin is stopped (or its connection
    /// closed) and returns when that is done. Does nothing for an instance that isn't
    /// supervised. Its provider stays registered, withdrawn with a reason ([`ProviderAttach`]);
    /// withdrawing it for good is the caller's. Its data directory stays.
    ///
    /// With `forget`, the instance is being removed for good: a remote plugin that is connected
    /// is told to delete the state it keeps for it, as for a channel
    /// ([`remove_channel`](Self::remove_channel)).
    pub async fn remove_provider(&self, id: InstanceId, forget: bool) {
        self.providers.remove(&id.to_string(), forget).await;
    }

    /// Tells the remote plugin of the provider instance `id`, which isn't supervised, to delete
    /// the state it keeps for the instance, as [`forget_channel`](Self::forget_channel) does for
    /// a channel: connects once, configures the instance as a start does (`label`, `settings`,
    /// and `instance_key` as for [`start_provider`](Self::start_provider)), sends `Shutdown`
    /// with `forget`, and disconnects. For an instance that was stopped before it was removed
    /// ([`remove_provider`](Self::remove_provider) finds nothing to tell). Does nothing for a
    /// launched plugin, whose data directory the core deletes. Best effort: a plugin that can't
    /// be reached leaves the state for its own sweep.
    pub async fn forget_provider(
        &self,
        id: InstanceId,
        instance_key: InstanceKey,
        label: String,
        table: &ProviderInstance,
        settings: &ProviderSettings,
    ) {
        let redacted = toml::Table::try_from(settings.config.redacted()).unwrap_or_default();
        let Some(forgotten) = PluginInstance::provider(
            table,
            supervised_name(settings),
            label,
            id.to_string(),
            settings.config.clone(),
            ConfigHash::of(&redacted),
        )
        .filter(|forgotten| matches!(forgotten.runtime, InstanceRuntime::Remote(_))) else {
            return;
        };
        let forgotten = forgotten.with_instance_key(instance_key);
        let auth = match self
            .plugins
            .connection(forgotten.kind(), forgotten.plugin.as_str())
            .await
        {
            Ok(auth) => auth,
            Err(error) => {
                warn!(instance = %settings.name, %error, "cannot tell the plugin to forget a removed provider instance");
                return;
            }
        };
        match self.launcher.connect_remote_plugin(&forgotten, auth).await {
            Ok(remote) => remote.stop(REMOTE_SHUTDOWN_TIMEOUT, true).await,
            Err(error) => {
                warn!(instance = %settings.name, %error, "cannot tell the plugin to forget a removed provider instance");
            }
        }
    }

    /// The status of the supervised provider instance `id`.
    pub fn provider_status(&self, id: InstanceId) -> Option<PluginStatus> {
        self.providers.status_of(&id.to_string())
    }

    /// What the provider plugin that `table` defines says it is: the settings an instance of it
    /// has. As [`describe_channel_plugin`](Self::describe_channel_plugin), for a provider.
    ///
    /// # Errors
    ///
    /// Why the plugin can't be asked or doesn't answer. Safe to show.
    pub async fn describe_provider_plugin(
        &self,
        table: &ProviderInstance,
    ) -> Result<DescribeInfo, String> {
        let probe = PluginInstance::provider_probe(table)
            .ok_or_else(|| format!("the provider `{}` is built into Doozers", table.name))?;
        self.describe_plugin(&self.providers, &probe).await
    }

    /// What the provider plugin `plugin` last reported, whatever its binary was then.
    pub fn last_described_provider_plugin(&self, plugin: &str) -> Option<DescribeInfo> {
        self.providers.cache().last_plugin(plugin)
    }

    /// Keeps the first launch attempt `first` for [`started`](Self::started) to wait for.
    fn track(&self, first: tokio::sync::oneshot::Receiver<()>) {
        // Attempts that are over need no waiting for: a core that runs for months restarts
        // instances all the time, and nothing but `started` would drain the list.
        let mut pending = lock(&self.first_attempts);
        pending.retain_mut(|attempt| {
            matches!(
                attempt.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            )
        });
        pending.push(first);
    }

    /// Waits until each channel or provider instance started since the last call has had its
    /// first launch (or connection) attempt, whatever its outcome. Not cancel-safe: a call that
    /// is dropped has taken the attempts it was waiting for, and the next call doesn't wait for
    /// them.
    pub async fn started(&self) {
        let pending = std::mem::take(&mut *lock(&self.first_attempts));
        futures::future::join_all(pending).await;
    }

    /// What the plugin that the table `table` defines says it is (its `Describe`, so the settings
    /// an instance of it has), without an instance: the answer recorded for the program (or, for
    /// a remote plugin, the address) as it is now, if there is one, and otherwise by starting the
    /// plugin (or connecting to it) and asking, which is then recorded. Nothing is configured.
    ///
    /// # Errors
    ///
    /// Why the plugin can't be asked or doesn't answer: a plugin that isn't installed, can't be
    /// sandboxed, a remote plugin with no credentials, and the rest of [`LaunchError`]. Safe to
    /// show.
    pub async fn describe_channel_plugin(
        &self,
        table: &ChannelInstance,
    ) -> Result<DescribeInfo, String> {
        let probe = PluginInstance::channel_probe(table)
            .ok_or_else(|| format!("the channel `{}` is built into Doozers", table.name))?;
        self.describe_plugin(&self.channels, &probe).await
    }

    /// [`describe_channel_plugin`](Self::describe_channel_plugin) for the plugin `probe` stands
    /// for, of the kind `supervision` supervises.
    async fn describe_plugin(
        &self,
        supervision: &Supervision,
        probe: &PluginInstance,
    ) -> Result<DescribeInfo, String> {
        let plugin = probe.plugin.as_str();
        let cache = supervision.cache();
        let fingerprint = self.plugin_fingerprint(probe).await?;
        if let Some(known) = cache.load_plugin(plugin, &fingerprint) {
            return Ok(known);
        }
        let described = match &probe.runtime {
            InstanceRuntime::Launched(_) => self.probe_launched(probe).await,
            InstanceRuntime::Remote(_) => self.probe_remote(probe).await,
        }?;
        if let Err(error) = cache.store_plugin(plugin, &fingerprint, &described) {
            warn!(%error, "cannot write the Describe cache");
        }
        Ok(described)
    }

    /// Records `described` as what the plugin that the table `table` defines says it is, as
    /// [`describe_channel_plugin`](Self::describe_channel_plugin) does when it asks: for a plugin
    /// that has answered `Describe` in an instance's launch, so that asking again starts nothing.
    /// Does nothing if the program can't be found.
    pub async fn record_channel_plugin(&self, table: &ChannelInstance, described: &DescribeInfo) {
        let Some(probe) = PluginInstance::channel_probe(table) else {
            return;
        };
        self.record_plugin(&self.channels, &probe, described).await;
    }

    /// [`record_channel_plugin`](Self::record_channel_plugin) for the plugin `probe` stands for,
    /// of the kind `supervision` supervises.
    async fn record_plugin(
        &self,
        supervision: &Supervision,
        probe: &PluginInstance,
        described: &DescribeInfo,
    ) {
        let Ok(fingerprint) = self.plugin_fingerprint(probe).await else {
            return;
        };
        if let Err(error) =
            supervision
                .cache()
                .store_plugin(probe.plugin.as_str(), &fingerprint, described)
        {
            warn!(%error, "cannot write the Describe cache");
        }
    }

    /// What names the program of `probe` (its SHA-256) or, for a remote plugin, its address.
    async fn plugin_fingerprint(&self, probe: &PluginInstance) -> Result<[u8; 32], String> {
        match &probe.runtime {
            InstanceRuntime::Launched(_) => {
                let launcher = self.launcher.clone();
                let (kind, component) = (probe.kind(), probe.component.clone());
                let found = tokio::task::spawn_blocking(move || {
                    let path = launcher.find_binary(kind, &component)?;
                    sha256_file(&path).ok()
                })
                .await
                .ok()
                .flatten();
                found.ok_or_else(|| {
                    format!(
                        "plugin binary {} not found in {} or on PATH",
                        plugin_binary(kind, &probe.component),
                        self.launcher.root().plugins_dir().display()
                    )
                })
            }
            InstanceRuntime::Remote(remote) => Ok(sha256_bytes(remote.url.as_str().as_bytes())),
        }
    }

    /// What the plugin last reported, whatever its binary was then: for an instance to keep
    /// running, with the settings it has, when the program can't be asked now.
    pub fn last_described_channel_plugin(&self, plugin: &str) -> Option<DescribeInfo> {
        self.channels.cache().last_plugin(plugin)
    }

    async fn probe_launched(&self, probe: &PluginInstance) -> Result<DescribeInfo, String> {
        let launched = self
            .launcher
            .launch_plugin(probe)
            .await
            .map_err(|error| error.to_string())?;
        let info = DescribeInfo::from_describe(&launched.describe);
        if let Err(error) = launched.stop(PROBE_STOP_GRACE).await {
            warn!(%error, "cannot stop the plugin that was asked what it is");
        }
        // Nothing of the probe is kept: it has no instance.
        let root = self.launcher.root();
        if let Ok(dir) = root.plugin_data_dir(probe.kind(), &probe.key) {
            let _ = fs::remove_dir_all(dir);
        }
        if let Ok(spec) = root.sandbox_spec_file(probe.kind(), &probe.key) {
            let _ = fs::remove_file(spec);
        }
        Ok(info)
    }

    async fn probe_remote(&self, probe: &PluginInstance) -> Result<DescribeInfo, String> {
        let auth = self
            .plugins
            .connection(probe.kind(), probe.plugin.as_str())
            .await
            .map_err(|error| error.to_string())?;
        let remote = self
            .launcher
            .connect_remote_plugin(probe, auth)
            .await
            .map_err(|error| error.to_string())?;
        let info = DescribeInfo::from_describe(&remote.describe);
        // Dropping it closes the connection; the plugin keeps serving.
        drop(remote);
        Ok(info)
    }

    /// Starts supervising `instance` in `supervision`, under its name, with `attach` registering
    /// it whenever it comes up.
    fn supervise(
        &self,
        supervision: &Supervision,
        instance: PluginInstance,
        attach: Arc<dyn Attach>,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let key = instance.key.clone();
        self.supervise_keyed(supervision, key, instance, attach)
    }

    /// Starts supervising `instance` in `supervision` under `key`, replacing what was.
    fn supervise_keyed(
        &self,
        supervision: &Supervision,
        key: String,
        instance: PluginInstance,
        attach: Arc<dyn Attach>,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (name, label, component, config_hash) = (
            instance.name.clone(),
            instance.label.clone(),
            instance.component.clone(),
            instance.config_hash,
        );
        let launcher = self.launcher.clone();
        let launch: Arc<dyn Launch> = match instance.runtime {
            InstanceRuntime::Launched(_) => Arc::new(PluginLaunch {
                launcher,
                instance,
                attach,
            }),
            InstanceRuntime::Remote(_) => Arc::new(RemoteLaunch {
                launcher,
                instance,
                attach,
                plugins: self.plugins.clone(),
                forget: Arc::default(),
            }),
        };
        supervision.supervise(key, name, &label, component, config_hash, launch)
    }

    /// The launcher.
    pub fn launcher(&self) -> &Launcher {
        &self.launcher
    }

    /// Every supervised instance's status, channels first, each kind by instance key.
    pub fn statuses(&self) -> Vec<PluginStatus> {
        let mut statuses = self.channels.statuses();
        statuses.extend(self.environments.statuses());
        statuses.extend(self.providers.statuses());
        statuses
    }

    /// The status of the supervised channel named `instance`.
    pub fn status(&self, instance: &str) -> Option<PluginStatus> {
        self.channels.status(instance)
    }

    /// The status of supervised environment `instance`.
    pub fn environment_status(&self, instance: &str) -> Option<PluginStatus> {
        self.environments.status(instance)
    }

    /// Stops supervision and every plugin concurrently ([`LaunchedPlugin::stop`] with
    /// [`STOP_GRACE`]), and waits for them. Nothing is relaunched afterwards.
    pub async fn stop_all(&self) {
        tokio::join!(
            self.channels.stop_all(),
            self.environments.stop_all(),
            self.providers.stop_all()
        );
    }
}

/// What the admin service's `Status`, `ListPlugins`, and `RestartPlugin` see of supervision.
impl PluginControl for PluginHost {
    fn plugins(&self) -> Vec<PluginRuntime> {
        self.statuses().into_iter().map(plugin_runtime).collect()
    }

    /// Relaunches the global channel, environment, or provider instance `instance` now: stops it
    /// if it runs, and skips the backoff or the wait for a new binary otherwise. A user's provider
    /// instance with the same name isn't restarted: the instance manager restarts those. A
    /// request during a launch takes effect once that launch is up. `false` if `instance` isn't
    /// one of those (as `kind` says); the host supervises no other kind.
    fn restart(&self, kind: Kind, instance: &str) -> bool {
        match kind {
            Kind::Channel => self.channels.restart(instance),
            Kind::Environment => self.environments.restart(instance),
            Kind::Provider => self.providers.restart(instance),
            Kind::Toolset => false,
        }
    }

    /// A channel plugin's instances are restarted through the instance manager, which also tries
    /// again the ones that aren't started: this restarts nothing for a channel.
    fn restart_plugin(&self, kind: Kind, plugin: &str) -> bool {
        match kind {
            Kind::Environment => self.environments.restart(plugin),
            Kind::Channel | Kind::Provider | Kind::Toolset => false,
        }
    }
}

/// What supervision, the admin's list, and a restart request call the provider instance
/// `settings` describes: its name, and `<owner>:<name>` for a user's, as for a channel. The
/// registry keeps the bare name, and a user's instance beside it.
fn supervised_name(settings: &ProviderSettings) -> InstanceName {
    match &settings.owner {
        Some(owner) => InstanceName::owned(owner, &settings.name),
        None => settings.name.clone(),
    }
}

/// A supervised instance's status as the admin service reports it.
fn plugin_runtime(status: PluginStatus) -> PluginRuntime {
    let state = match status.state {
        PluginState::Starting => PluginRunState::Starting,
        PluginState::Running { pid, since } => PluginRunState::Running { pid, since },
        PluginState::BackingOff { until } => PluginRunState::BackingOff { until },
        PluginState::Failed => PluginRunState::Failed,
        PluginState::Stopped => PluginRunState::Stopped,
    };
    let (version, requested_grants) = match status.describe {
        Some(describe) => {
            let grants = describe.requested_grants;
            (
                Some(describe.version),
                Some(SandboxGrants {
                    network_all: grants.network_all,
                    network_ports: grants.network_ports,
                    read: grants.read,
                    write: grants.write,
                    unix: grants.unix,
                }),
            )
        }
        None => (None, None),
    };
    PluginRuntime {
        kind: status.kind,
        instance: status.instance,
        binary: status.binary,
        state,
        restarts: status.restarts,
        last_error: status.last_error,
        version,
        requested_grants,
        tool_count: None,
    }
}

/// What a kind does with a plugin that came up: registers it where the core finds it.
#[async_trait]
trait Attach: Send + Sync {
    /// Registers the launched `plugin`, replacing the registration of an earlier launch. The
    /// error is why that isn't possible.
    async fn attach(&self, plugin: &LaunchedPlugin) -> Result<(), AttachError>;

    /// [`attach`](Self::attach) for a connected remote plugin.
    async fn attach_remote(&self, plugin: &RemotePlugin) -> Result<(), AttachError>;

    /// The plugin has gone: withdraws what `attach` registered that must not outlive it.
    fn detach(&self) {}
}

/// A plugin that came up can't be registered.
struct AttachError {
    /// Safe to log.
    reason: String,
    /// Whether launching again may help.
    retryable: bool,
}

impl From<String> for AttachError {
    /// A reason that launching again won't fix: the configuration or the plugin's answer is wrong.
    fn from(reason: String) -> Self {
        Self {
            reason,
            retryable: false,
        }
    }
}

/// Registers the plugin as the channel of one configured instance.
struct ChannelAttach {
    wiring: ChannelWiring,
    limits: ChannelLimits,
    described: Option<DescribedHook>,
}

impl ChannelAttach {
    async fn described(&self, describe: &DescribeResponse) {
        if let Some(hook) = &self.described {
            hook(DescribeInfo::from_describe(describe)).await;
        }
    }
}

#[async_trait]
impl Attach for ChannelAttach {
    async fn attach(&self, plugin: &LaunchedPlugin) -> Result<(), AttachError> {
        self.wiring.attach(plugin, self.limits)?;
        self.described(&plugin.describe).await;
        Ok(())
    }

    async fn attach_remote(&self, plugin: &RemotePlugin) -> Result<(), AttachError> {
        self.wiring.attach_remote(plugin, self.limits)?;
        self.described(&plugin.describe).await;
        Ok(())
    }
}

/// Registers the plugin as the provider of one stored instance, and withdraws it, with the reason,
/// when the plugin goes: a model on it then fails with that reason instead of calling a closed
/// connection.
struct ProviderAttach {
    registry: Arc<Registry>,
    blobs: BlobStore,
    settings: ProviderSettings,
    limits: ProviderLimits,
}

impl ProviderAttach {
    fn register(&self, provider: RemoteProvider) {
        self.registry
            .register_provider_settings(self.settings.clone(), Arc::new(provider));
    }
}

#[async_trait]
impl Attach for ProviderAttach {
    async fn attach(&self, plugin: &LaunchedPlugin) -> Result<(), AttachError> {
        self.register(RemoteProvider::new(plugin, self.blobs.clone(), self.limits));
        Ok(())
    }

    async fn attach_remote(&self, plugin: &RemotePlugin) -> Result<(), AttachError> {
        self.register(RemoteProvider::from_remote(
            plugin,
            self.blobs.clone(),
            self.limits,
        ));
        Ok(())
    }

    fn detach(&self) {
        let reason = Some(PLUGIN_DOWN.to_owned());
        match &self.settings.owner {
            None => self
                .registry
                .set_provider_disabled(&self.settings.name, reason),
            Some(owner) => {
                self.registry
                    .set_user_provider_disabled(owner, &self.settings.name, reason);
            }
        }
    }
}

/// What the core acts on in an environment plugin's `Describe` capabilities.
fn environment_capabilities(describe: &DescribeResponse) -> EnvironmentCapabilities {
    match &describe.capabilities {
        Some(describe_response::Capabilities::Environment(capabilities)) => {
            EnvironmentCapabilities::new(capabilities.ssh_relay)
        }
        _ => EnvironmentCapabilities::default(),
    }
}

/// Registers the plugin as the environment of one configured instance, after `Info`.
struct EnvironmentAttach {
    registry: Arc<Registry>,
    instance: InstanceName,
}

impl EnvironmentAttach {
    async fn register(
        &self,
        environment: RemoteEnvironment,
        describe: &DescribeResponse,
    ) -> Result<(), AttachError> {
        let capabilities = environment_capabilities(describe);
        let environment = Arc::new(environment);
        let info = match tokio::time::timeout(INFO_TIMEOUT, environment.info()).await {
            Err(_) => {
                return Err(AttachError {
                    reason: format!("Info: no answer within {INFO_TIMEOUT:?}"),
                    retryable: true,
                });
            }
            Ok(Err(error)) => {
                return Err(AttachError {
                    retryable: error.is_retryable(),
                    reason: error.to_string(),
                });
            }
            Ok(Ok(info)) => info,
        };
        self.registry
            .register_environment(&self.instance, environment, info, capabilities)
            .map(drop)
            .map_err(|error| error.to_string().into())
    }
}

#[async_trait]
impl Attach for EnvironmentAttach {
    async fn attach(&self, plugin: &LaunchedPlugin) -> Result<(), AttachError> {
        self.register(RemoteEnvironment::new(plugin), &plugin.describe)
            .await
    }

    async fn attach_remote(&self, plugin: &RemotePlugin) -> Result<(), AttachError> {
        self.register(RemoteEnvironment::from_remote(plugin), &plugin.describe)
            .await
    }

    fn detach(&self) {
        self.registry.unregister_environment(&self.instance);
    }
}

/// The launches of one configured launched plugin, for its supervisor.
struct PluginLaunch {
    launcher: Launcher,
    instance: PluginInstance,
    attach: Arc<dyn Attach>,
}

#[async_trait]
impl Launch for PluginLaunch {
    async fn binary(&self) -> Option<(PathBuf, [u8; 32])> {
        let path = self
            .launcher
            .find_binary(self.instance.kind(), &self.instance.component)?;
        tokio::task::spawn_blocking(move || {
            let hash = sha256_file(&path)
                .inspect_err(|error| {
                    warn!(path = %path.display(), %error, "cannot hash the plugin binary");
                })
                .ok()?;
            Some((path, hash))
        })
        .await
        .ok()
        .flatten()
    }

    async fn launch(&self) -> Result<Box<dyn Running>, LaunchFailure> {
        let plugin = self
            .launcher
            .launch_plugin(&self.instance)
            .await
            .map_err(|error| LaunchFailure {
                message: error.to_string(),
                retryable: error.is_retryable(),
                until_restart: false,
            })?;
        if let Err(error) = self.attach.attach(&plugin).await {
            if let Err(error) = plugin.stop(STOP_GRACE).await {
                warn!(%error, "cannot stop the plugin");
            }
            return Err(LaunchFailure {
                message: format!(
                    "cannot register the plugin's {}: {}",
                    self.instance.kind(),
                    error.reason
                ),
                retryable: error.retryable,
                until_restart: false,
            });
        }
        Ok(Box::new(Live {
            plugin,
            service: self.instance.spec.service,
        }))
    }

    async fn ended(&self) {
        self.attach.detach();
    }

    fn owned(&self) -> bool {
        self.instance.owned
    }
}

/// A launched plugin under supervision.
struct Live {
    plugin: LaunchedPlugin,
    /// The gRPC service whose health is checked.
    service: &'static str,
}

#[async_trait]
impl Running for Live {
    fn pid(&self) -> Option<u32> {
        Some(self.plugin.process.pid())
    }

    fn describe(&self) -> Option<DescribeInfo> {
        Some(DescribeInfo::from_describe(&self.plugin.describe))
    }

    async fn exited(&mut self) -> String {
        match self.plugin.process.wait().await {
            Ok(status) => format!("exited ({status})"),
            Err(error) => format!("can't be waited for: {error}"),
        }
    }

    async fn check_health(&self) -> Result<(), String> {
        check_health(&self.plugin.connection, self.service, &self.plugin.secrets).await
    }

    async fn stop(self: Box<Self>) {
        if let Err(error) = self.plugin.stop(STOP_GRACE).await {
            warn!(%error, "cannot stop the plugin");
        }
    }
}

/// The connections to one configured remote plugin, for its supervisor.
struct RemoteLaunch {
    launcher: Launcher,
    instance: PluginInstance,
    attach: Arc<dyn Attach>,
    plugins: Plugins,
    /// Set when the instance is removed, for the connection that is up (or the next).
    forget: Arc<AtomicBool>,
}

#[async_trait]
impl Launch for RemoteLaunch {
    /// None: the core doesn't run the plugin, so there is no binary or `Describe` cache.
    async fn binary(&self) -> Option<(PathBuf, [u8; 32])> {
        None
    }

    /// Connects with the credentials set in the web UI. A plugin with none isn't connected until
    /// an admin sets them, which restarts it. Every other failure is retried with backoff: whoever
    /// runs the plugin can fix it (start it, upgrade it, restart it with another config) without
    /// the core noticing.
    async fn launch(&self) -> Result<Box<dyn Running>, LaunchFailure> {
        let auth = match self
            .plugins
            .connection(self.instance.kind(), self.instance.plugin.as_str())
            .await
        {
            Ok(auth) => auth,
            Err(error) => {
                return Err(LaunchFailure {
                    message: error.to_string(),
                    retryable: true,
                    until_restart: matches!(error, ConnectionError::NeedsCredentials(_)),
                });
            }
        };
        let plugin = self
            .launcher
            .connect_remote_plugin(&self.instance, auth)
            .await
            .map_err(|error| LaunchFailure {
                message: error.to_string(),
                retryable: true,
                until_restart: false,
            })?;
        if let Err(error) = self.attach.attach_remote(&plugin).await {
            plugin.stop(REMOTE_SHUTDOWN_TIMEOUT, false).await;
            return Err(LaunchFailure {
                message: format!(
                    "cannot register the plugin's {}: {}",
                    self.instance.kind(),
                    error.reason
                ),
                retryable: true,
                until_restart: false,
            });
        }
        Ok(Box::new(Connected {
            plugin,
            service: self.instance.spec.service,
            forget: Arc::clone(&self.forget),
        }))
    }

    async fn ended(&self) {
        self.attach.detach();
    }

    fn forget(&self) {
        self.forget.store(true, Ordering::SeqCst);
    }

    fn owned(&self) -> bool {
        self.instance.owned
    }
}

/// A connected remote plugin under supervision.
struct Connected {
    plugin: RemotePlugin,
    /// The gRPC service whose health is checked.
    service: &'static str,
    /// Set when the instance is removed: its `Shutdown` then says to forget its state.
    forget: Arc<AtomicBool>,
}

#[async_trait]
impl Running for Connected {
    fn pid(&self) -> Option<u32> {
        None
    }

    fn describe(&self) -> Option<DescribeInfo> {
        Some(DescribeInfo::from_describe(&self.plugin.describe))
    }

    async fn exited(&mut self) -> String {
        self.plugin.closed().await;
        "disconnected".to_owned()
    }

    async fn check_health(&self) -> Result<(), String> {
        check_health(
            &self.plugin.connection,
            self.service,
            &self.plugin.secrets.get(),
        )
        .await
    }

    async fn stop(self: Box<Self>) {
        let forget = self.forget.load(Ordering::SeqCst);
        self.plugin.stop(REMOTE_SHUTDOWN_TIMEOUT, forget).await;
    }
}

/// One `grpc.health.v1` check of the plugin's `service`; the error (scrubbed with `secrets`)
/// says why it failed.
async fn check_health(
    connection: &PluginConnection,
    service: &str,
    secrets: &[Secret],
) -> Result<(), String> {
    let request = HealthCheckRequest {
        service: service.to_owned(),
    };
    let mut client = connection.health();
    match tokio::time::timeout(HEALTH_TIMEOUT, client.check(request)).await {
        Err(_) => Err(format!("no answer within {HEALTH_TIMEOUT:?}")),
        Ok(Err(status)) => {
            let secrets: Vec<&Secret> = secrets.iter().collect();
            Err(scrub(
                &format!("{:?}: {}", status.code(), status.message()),
                &secrets,
            ))
        }
        Ok(Ok(response)) => match response.into_inner().status() {
            ServingStatus::Serving => Ok(()),
            other => Err(format!("{service} is {}", other.as_str_name())),
        },
    }
}

/// The SHA-256 of a file's contents.
fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    use std::io::Read as _;

    use sha2::Digest as _;
    let mut file = fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(hasher.finalize().into()),
            n => hasher.update(&buf[..n]),
        }
    }
}

/// The SHA-256 of `bytes`.
fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).into()
}

#[cfg(test)]
mod settings_tests;

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;

    use super::*;

    fn exit(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn early_exits_are_classified() {
        assert_eq!(classify_exit(exit(76), true), EarlyExit::NoSharedProtocol);
        assert_eq!(classify_exit(exit(76), false), EarlyExit::NoSharedProtocol);
        assert_eq!(classify_exit(exit(125), true), EarlyExit::Sandbox);
        // Unsandboxed, nothing runs between the core and the plugin: 125 is the plugin's own.
        assert_eq!(classify_exit(exit(125), false), EarlyExit::Other);
        let expected = if cfg!(target_os = "macos") {
            EarlyExit::Sandbox
        } else {
            EarlyExit::Other
        };
        assert_eq!(classify_exit(exit(71), true), expected);
        assert_eq!(classify_exit(exit(1), true), EarlyExit::Other);
        assert_eq!(
            classify_exit(ExitStatus::from_raw(9), true),
            EarlyExit::Other
        );
    }

    #[test]
    fn an_environments_describe_gives_its_capabilities() {
        use doozers_proto::environment::v1::EnvironmentCapabilities as Reported;
        use doozers_proto::plugin::v1::PluginKind;
        let describe = |capabilities| DescribeResponse {
            kind: PluginKind::Environment.into(),
            name: "docker".into(),
            version: "1.0".into(),
            requested_grants: None,
            capabilities,
            ..DescribeResponse::default()
        };
        let environment = |ssh_relay| {
            Some(describe_response::Capabilities::Environment(Reported {
                ssh_relay,
            }))
        };
        assert!(environment_capabilities(&describe(environment(true))).ssh_relay);
        assert!(!environment_capabilities(&describe(environment(false))).ssh_relay);
        assert!(!environment_capabilities(&describe(None)).ssh_relay);
    }

    #[test]
    fn retryability_follows_the_failure() {
        let status = exit(1);
        assert!(
            LaunchError::Exited {
                status,
                stderr: vec![]
            }
            .is_retryable()
        );
        assert!(
            !LaunchError::Sandbox {
                status,
                stderr: vec![]
            }
            .is_retryable()
        );
        assert!(!LaunchError::NoSharedProtocol { stderr: vec![] }.is_retryable());
        let rpc = |call, code| LaunchError::Rpc {
            call,
            code,
            message: String::new(),
        };
        assert!(!rpc("Configure", tonic::Code::InvalidArgument).is_retryable());
        assert!(rpc("Configure", tonic::Code::Unavailable).is_retryable());
        assert!(rpc("Describe", tonic::Code::Internal).is_retryable());
    }

    #[test]
    fn errors_show_the_last_stderr_line() {
        let error = LaunchError::Sandbox {
            status: exit(125),
            stderr: vec!["Error: no sandbox".into(), String::new()],
        };
        assert!(
            error.to_string().ends_with("): Error: no sandbox"),
            "{error}"
        );
    }

    #[test]
    fn supervision_status_maps_onto_the_admin_runtime() {
        let until = doozers_types::Timestamp::UNIX_EPOCH;
        let status = PluginStatus {
            kind: Kind::Channel,
            instance: InstanceName::new("irc").unwrap(),
            component: "irc".into(),
            binary: Some(PathBuf::from("/plugins/doozers-channel-irc")),
            state: PluginState::BackingOff { until },
            restarts: 3,
            last_error: Some("the plugin exited (exit status: 1)".into()),
            describe: Some(DescribeInfo {
                version: "2.0".into(),
                requested_grants: RequestedGrants {
                    network_all: false,
                    network_ports: vec!["tcp:6697".into()],
                    read: vec!["/etc/ssl".into()],
                    write: vec!["/var/irc".into()],
                    unix: vec!["/run/irc.sock".into()],
                },
                instance_fields: None,
            }),
            describe_cached: true,
        };
        let runtime = plugin_runtime(status.clone());
        assert_eq!(runtime.state, PluginRunState::BackingOff { until });
        assert_eq!(runtime.restarts, 3);
        assert_eq!(runtime.binary, status.binary);
        assert_eq!(runtime.last_error, status.last_error);
        assert_eq!(runtime.version.as_deref(), Some("2.0"));
        assert_eq!(
            runtime.requested_grants,
            Some(SandboxGrants {
                network_all: false,
                network_ports: vec!["tcp:6697".into()],
                read: vec!["/etc/ssl".into()],
                write: vec!["/var/irc".into()],
                unix: vec!["/run/irc.sock".into()],
            })
        );

        let running = PluginStatus {
            state: PluginState::Running {
                pid: Some(42),
                since: until,
            },
            describe: None,
            ..status
        };
        let runtime = plugin_runtime(running);
        assert_eq!(
            runtime.state,
            PluginRunState::Running {
                pid: Some(42),
                since: until
            }
        );
        assert_eq!((runtime.version, runtime.requested_grants), (None, None));
    }
}
