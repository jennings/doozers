//! Connecting to one toolset: launching a stdio server in its sandbox, or reaching a remote one.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use doozers_store::BlobStore;
use doozers_types::{Error, Result};
use tokio::process::Command;
use tracing::{info, warn};

use super::grants::{self, Plan, Protect};
use super::oauth::{OAuthContext, UserOAuthToolset};
use crate::config::{
    Auth, InstanceName, Kind, NetworkGrant, Remote, StdioServer, ToolsetInstance, ToolsetTransport,
    UserOAuth, find_program,
};
use crate::mcp::{HttpAuth, HttpServer, McpMedia, McpToolset};
use crate::net::AddressPolicy;
use crate::paths::DataRoot;
use crate::plugin_host::{prepare_data_dir, write_private};
use crate::sandbox::{self, Network, Spec};
use crate::secrets::SecretProvider;

/// Looks up an environment variable of the operator's environment (for `PATH`).
type EnvFn = dyn Fn(&str) -> Option<OsString> + Send + Sync;

/// Connects to the toolsets of one data root: launches stdio servers through the sandbox
/// trampoline and connects to remote ones (PLAN section 7.10).
#[derive(Clone)]
pub struct ToolsetLauncher {
    root: DataRoot,
    secret_key_file: PathBuf,
    /// Each user's OAuth sign-in to a remote server.
    oauth: Arc<OAuthContext>,
    trampoline: PathBuf,
    sandbox: std::result::Result<(), String>,
    blobs: BlobStore,
    env: Arc<EnvFn>,
}

impl std::fmt::Debug for ToolsetLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolsetLauncher")
            .field("root", &self.root)
            .field("trampoline", &self.trampoline)
            .field("sandbox", &self.sandbox)
            .finish_non_exhaustive()
    }
}

/// A stdio server's program, found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProgram {
    /// Where it was found: `command` as given if absolute, else on the operator's `PATH`.
    pub found: PathBuf,
    /// The same with symbolic links resolved: the file that runs, and whose SHA-256 keys the
    /// tool-list cache (PLAN section 7.9).
    pub program: PathBuf,
}

impl ToolsetLauncher {
    /// A launcher for `root` whose sandbox trampoline is `trampoline` (the `doozers` binary, run as
    /// `doozers sandbox-exec`). No server is granted `secret_key_file`, the secret store's key
    /// file, or a directory holding it. Users' OAuth tokens for remote servers are in `secrets`. `sandbox` is the host's sandbox check ([`sandbox::check_host`],
    /// run once by `serve`): an error refuses every sandboxed server with that message. Media
    /// the servers' tools return is stored in `blobs`. Programs are looked up on the process's
    /// `PATH`.
    pub fn new(
        root: DataRoot,
        secret_key_file: PathBuf,
        secrets: Arc<dyn SecretProvider>,
        trampoline: PathBuf,
        sandbox: std::result::Result<(), String>,
        blobs: BlobStore,
    ) -> Self {
        Self {
            root,
            secret_key_file,
            oauth: Arc::new(OAuthContext::new(secrets)),
            trampoline,
            sandbox,
            blobs,
            env: Arc::new(|name| std::env::var_os(name)),
        }
    }

    /// Looks up `PATH` with `env` instead of the process environment.
    #[must_use]
    pub fn env(mut self, env: impl Fn(&str) -> Option<OsString> + Send + Sync + 'static) -> Self {
        self.env = Arc::new(env);
        self
    }

    /// The data root.
    pub fn root(&self) -> &DataRoot {
        &self.root
    }

    /// Finds the program of the stdio server `server` of `instance`: its `command`, with the
    /// operator's `PATH`.
    ///
    /// # Errors
    ///
    /// [`Error::Unavailable`] if it isn't found (it may be installed later) or its links can't be
    /// resolved.
    pub fn resolve(
        &self,
        instance: &InstanceName,
        server: &StdioServer,
    ) -> Result<ResolvedProgram> {
        let command = &server.command;
        let found = find_program(command, &*self.env).ok_or_else(|| {
            unavailable(
                instance,
                format_args!("command {command:?} not found (or not executable) on PATH"),
            )
        })?;
        let program = fs::canonicalize(&found).map_err(|error| {
            unavailable(
                instance,
                format_args!("cannot resolve {}: {error}", found.display()),
            )
        })?;
        Ok(ResolvedProgram { found, program })
    }

    /// Connects to `instance`: launches its stdio server (sandboxed unless `unsandboxed = true`)
    /// or connects to its remote server, whose connections the instance's `addresses` limit
    /// ([`AddressPolicy::unrestricted`] for a toolset an admin created, and the user policy for one
    /// a user created). Returns once the server has answered `initialize`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] for what retrying won't fix: the host can't sandbox, an invalid
    /// sandbox spec, rejected credentials, a remote address the policy refuses.
    /// [`Error::Unavailable`] for the rest: the program isn't found, the server failed to start or
    /// answer, a remote server is unreachable.
    pub async fn connect(&self, instance: &ToolsetInstance) -> Result<McpToolset> {
        match &instance.transport {
            ToolsetTransport::Stdio(server) => {
                let resolved = self.resolve(&instance.name, server)?;
                self.launch(instance, server, &resolved).await
            }
            ToolsetTransport::Http(remote) => {
                connect_remote(
                    &instance.name,
                    remote,
                    &instance.addresses,
                    self.blobs.clone(),
                )
                .await
            }
        }
    }

    /// Connects to the remote server `remote` of `instance`, which signs each user in with
    /// `oauth`, under the limits the instance's `addresses` put on its connections and OAuth
    /// requests.
    ///
    /// # Errors
    ///
    /// [`Error::Unavailable`] if no user has signed in yet, or none's connection works.
    pub(crate) async fn connect_oauth(
        &self,
        instance: &ToolsetInstance,
        remote: &Remote,
        oauth: &UserOAuth,
    ) -> Result<UserOAuthToolset> {
        UserOAuthToolset::connect(
            instance,
            remote,
            oauth,
            self.oauth.clone(),
            self.blobs.clone(),
        )
        .await
    }

    /// Launches the stdio server `server` of `instance` as `resolved`.
    ///
    /// # Errors
    ///
    /// As [`ToolsetLauncher::connect`].
    pub async fn launch(
        &self,
        toolset: &ToolsetInstance,
        server: &StdioServer,
        resolved: &ResolvedProgram,
    ) -> Result<McpToolset> {
        let instance = &toolset.name;
        let name = instance.as_str();
        // Everything on disk is keyed by the id, so a rename moves nothing.
        let key = toolset.id.to_string();
        let own = InstanceName::new(key.as_str()).map_err(|error| invalid(instance, error))?;
        let sandboxed = !server.sandbox.unsandboxed;
        if sandboxed && let Err(reason) = &self.sandbox {
            return Err(invalid(
                instance,
                format_args!("this host can't sandbox it: {reason}"),
            ));
        }
        let env = &*self.env;
        let home = env("HOME").map(PathBuf::from);
        let protect = Protect {
            root: &self.root,
            secret_key_file: &self.secret_key_file,
            instance: &own,
            home: home.as_deref(),
        };
        let plan = grants::plan(&protect, &resolved.found, &resolved.program, &|program| {
            find_program(program, env)
        });
        let data_dir = self
            .root
            .plugin_data_dir(Kind::Toolset, &key)
            .map_err(|error| invalid(instance, error))?;
        prepare_data_dir(&data_dir).map_err(|error| unavailable(instance, error))?;
        let spec = stdio_spec(&data_dir, &plan, server);
        let json = spec.to_json().map_err(|error| invalid(instance, error))?;
        let secrets = server.env.values().cloned().collect();

        let command = if sandboxed {
            let spec_file = self
                .root
                .sandbox_spec_file(Kind::Toolset, &key)
                .map_err(|error| invalid(instance, error))?;
            write_private(&spec_file, json.as_bytes()).map_err(|error| {
                unavailable(
                    instance,
                    format_args!(
                        "cannot write the sandbox spec {}: {error}",
                        spec_file.display()
                    ),
                )
            })?;
            let mut command = Command::new(&self.trampoline);
            command
                .arg("sandbox-exec")
                .arg(&spec_file)
                .arg("--")
                .arg(&resolved.program)
                .args(&server.args);
            // Named in the spec's `inherit_env`, so the values never touch the spec file.
            for (variable, value) in &server.env {
                command.env(variable, value.expose());
            }
            command
        } else {
            warn!(
                toolset = %instance,
                program = %resolved.program.display(),
                "running the toolset unsandboxed (`unsandboxed = true`)",
            );
            // What the trampoline would do, without the sandbox.
            let inherited = |variable: &str| match server.env.get(variable) {
                Some(value) => Some(value.expose().into()),
                None => (variable == "LANG")
                    .then(|| std::env::var_os("LANG"))
                    .flatten(),
            };
            let mut command = Command::new(&resolved.program);
            command
                .args(&server.args)
                .env_clear()
                .envs(sandbox::scrubbed_env(&spec, &inherited))
                .current_dir(&data_dir);
            command
        };
        info!(
            toolset = %instance,
            program = %resolved.program.display(),
            sandboxed,
            "starting the toolset",
        );
        // `$media` inputs go to the server's `TMPDIR`, inside the data directory it may read.
        let media = McpMedia::new(self.blobs.clone()).files_in(spec.tmp_dir());
        McpToolset::connect_stdio(name, command, secrets, sandboxed, media).await
    }
}

/// The sandbox spec of a stdio server: its configured grants, plus the planned install prefixes
/// readable and executable, its `env` names inherited, and the planned `PATH`.
fn stdio_spec(data_dir: &Path, plan: &Plan, server: &StdioServer) -> Spec {
    let grants = &server.sandbox.grants;
    let mut spec = Spec::new(data_dir);
    spec.read.clone_from(&plan.grants);
    spec.read.extend(grants.read.iter().cloned());
    spec.execute.clone_from(&plan.grants);
    spec.write.clone_from(&grants.write);
    spec.unix.clone_from(&grants.unix);
    spec.network = match &grants.network {
        NetworkGrant::None => Network::Off,
        NetworkGrant::All => Network::All,
        NetworkGrant::TcpPorts(ports) => Network::Tcp(ports.iter().copied().collect()),
    };
    spec.min_abi = grants.min_abi;
    spec.unsandboxed = server.sandbox.unsandboxed;
    spec.inherit_env = server.env.keys().cloned().collect();
    spec.path = Some(plan.path.clone());
    spec
}

/// Connects to a remote server with its credentials, if any, under the limits of `addresses`,
/// storing the media its tools return in `blobs`.
async fn connect_remote(
    instance: &InstanceName,
    remote: &Remote,
    addresses: &AddressPolicy,
    blobs: BlobStore,
) -> Result<McpToolset> {
    let mut server = HttpServer::new(remote.url.clone(), addresses.clone());
    server.auth = match &remote.auth {
        None => None,
        Some(Auth::Bearer(token)) => Some(HttpAuth::Bearer(token.clone())),
        Some(Auth::Basic { username, password }) => Some(HttpAuth::Basic {
            username: username.clone(),
            password: password.clone(),
        }),
        // A toolset that signs users in is connected by `connect_oauth`, and config loading
        // refuses client credentials for toolsets.
        Some(_) => {
            return Err(invalid(
                instance,
                "connect with each user's sign-in, not with one token",
            ));
        }
    };
    McpToolset::connect_http(instance.as_str(), &server, blobs).await
}

fn unavailable(instance: &InstanceName, message: impl std::fmt::Display) -> Error {
    Error::unavailable(format!("toolset {instance}: {message}"))
}

fn invalid(instance: &InstanceName, message: impl std::fmt::Display) -> Error {
    Error::InvalidRequest(format!("toolset {instance}: {message}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::{Grants, Sandbox, Secret};

    fn server(env: &[(&str, &str)], grants: Grants) -> StdioServer {
        StdioServer {
            command: "x".into(),
            args: Vec::new(),
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), Secret::new(*v)))
                .collect::<BTreeMap<_, _>>(),
            idle_stop: None,
            sandbox: Sandbox {
                unsandboxed: false,
                grants,
            },
        }
    }

    #[test]
    fn the_spec_grants_the_plan_and_inherits_env_by_name() {
        let plan = Plan {
            grants: vec!["/opt/homebrew".into()],
            path: "/opt/homebrew/bin:/usr/bin:/bin".into(),
        };
        let grants = Grants {
            read: vec!["/Users/me/Documents".into()],
            network: NetworkGrant::TcpPorts(vec![443]),
            ..Grants::default()
        };
        let server = server(&[("GITHUB_TOKEN", "ghp_secret")], grants);
        let spec = stdio_spec(Path::new("/g/data/toolset/files"), &plan, &server);
        assert_eq!(
            spec.read,
            [Path::new("/opt/homebrew"), Path::new("/Users/me/Documents")]
        );
        assert_eq!(spec.execute, [Path::new("/opt/homebrew")]);
        assert_eq!(spec.network, Network::Tcp([443].into()));
        assert_eq!(spec.search_path(), "/opt/homebrew/bin:/usr/bin:/bin");
        assert_eq!(spec.inherit_env, ["GITHUB_TOKEN".to_owned()].into());
        assert!(spec.env.is_empty());
        let json = spec.to_json().unwrap();
        assert!(!json.contains("ghp_secret"), "{json}");
    }

    #[test]
    fn network_is_off_without_a_grant() {
        let plan = Plan {
            grants: Vec::new(),
            path: "/usr/bin:/bin".into(),
        };
        let spec = stdio_spec(Path::new("/d"), &plan, &server(&[], Grants::default()));
        assert_eq!(spec.network, Network::Off);
        assert!(!spec.unsandboxed);
    }
}
