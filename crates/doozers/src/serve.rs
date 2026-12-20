//! `doozers serve`: the daemon.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use doozers_core::admin::{
    AdminListener, AdminOptions, AdminService, InstanceLock, MergedControl, PluginControl,
    ToolsetAdmin,
};
use doozers_core::agent_loop::AgentLoop;
use doozers_core::approvals::{ApprovalBoard, ChannelPresenter};
use doozers_core::channels::PluginRestarts;
use doozers_core::config::Config;
use doozers_core::http;
use doozers_core::instances::{InstanceManager, InstanceManagerOptions};
use doozers_core::paths::DataRoot;
use doozers_core::plugin_host::{ChannelWiring, Launcher, PluginHost};
use doozers_core::runtime::Runtime;
use doozers_core::sandbox::{self, HostReport};
use doozers_core::sessions::{HeldRunner, SystemClock};
use doozers_core::toolsets::{SignIns, ToolsetHost, ToolsetInstanceHost, ToolsetLauncher};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::cli::ServeArgs;
use crate::shutdown;

/// Resolves and creates the data root, takes its single-instance lock, loads the configuration,
/// then runs the daemon until SIGINT or SIGTERM. A second daemon on the same data root and an
/// invalid configuration fail before anything starts.
pub fn run(home: Option<&Path>, _args: &ServeArgs) -> anyhow::Result<()> {
    let root = DataRoot::from_env(home)?;
    root.create_layout()?;
    let lock = InstanceLock::acquire(&root)?;
    let config = Config::load(&root)?;
    // Once, here: the configuration is read only at startup.
    for unknown in &config.unknown_keys {
        warn!("{unknown}");
    }
    for ignored in config.ignored_toolset_tables() {
        warn!("{ignored}");
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")?
        .block_on(serve(root, config, lock))
}

async fn serve(root: DataRoot, config: Config, lock: InstanceLock) -> anyhow::Result<()> {
    let started_at = jiff::Timestamp::now();
    let shutdown = CancellationToken::new();
    shutdown::cancel_on_signal(shutdown.clone()).context("cannot install signal handlers")?;

    if root.uses_socket_fallback() {
        warn!(
            socket_dir = %root.socket_dir().display(),
            "the data root path is too long for Unix sockets; they go in a private temporary \
             directory instead",
        );
    }
    let sandbox = check_sandbox();
    // The sandbox trampoline is this binary, run as `doozers sandbox-exec`.
    let doozers_exe = std::env::current_exe().context("cannot find the doozers binary")?;
    // The database, the blob store, and every component the configuration names.
    let config = Arc::new(config);
    let runtime = Runtime::start(root.clone(), config.clone()).await?;
    // Every toolset, registered now with its cached tools (so resumed turns see them) and started
    // in the background.
    let toolsets = Arc::new(
        ToolsetHost::start(
            ToolsetLauncher::new(
                root.clone(),
                config.core.secret_key_file.clone(),
                runtime.secrets.clone(),
                doozers_exe.clone(),
                sandbox.clone().map(drop),
                runtime.blobs.clone(),
            ),
            &runtime.registry,
        )
        .await,
    );
    // The toolset instances stored in the database (the stdio `[toolset.<name>]` tables and the
    // MCP servers of earlier versions were imported as instances at startup), started in the
    // toolset host. One that can't run is disabled with the reason and doesn't stop startup. The
    // manager is also what changes them while Doozers runs. A rename rewrites agents' files, so it
    // holds the lock that the agent manager holds for a change to an agent.
    let agent_lock = runtime.agent_lock.clone();
    let toolset_host = ToolsetInstanceHost::new(
        runtime.registry.clone(),
        toolsets.clone(),
        root.clone(),
        runtime.secrets.clone(),
    );
    let toolset_instances = InstanceManager::start(InstanceManagerOptions {
        store: runtime.store.clone(),
        root: root.clone(),
        secrets: runtime.secrets.clone(),
        config: runtime.registry.live_config().clone(),
        host: toolset_host.clone(),
        agent_lock: agent_lock.clone(),
    })
    .await
    .context("cannot read the stored toolsets")?;
    toolset_host.bind(&toolset_instances);
    // A disabled user's MCP servers stop, and start again when the user is active.
    toolset_host.follow_users();
    // Each user's OAuth sign-in to the toolsets that need one.
    let sign_ins = SignIns::new(
        toolset_instances.clone(),
        runtime.registry.clone(),
        runtime.secrets.clone(),
        toolsets.clone(),
    );
    // What doozers.toml still says that the toolset instances replaced.
    for warning in &runtime.toolset_warnings {
        warn!("{warning}");
    }
    // What is left of the remote plugins' `auth` after the import is ignored, at every start.
    for ignored in runtime.plugins.ignored_auth() {
        warn!("{ignored}");
    }
    // The providers were imported on an earlier start, so the `config` of their tables is ignored.
    for ignored in &runtime.ignored_provider_config {
        warn!("{ignored}");
    }
    runtime.registry.log_summary();

    let listener = http::bind(config.core.http_listen).await?;
    let http_addr = listener
        .local_addr()
        .context("cannot read the HTTP listener's address")?;
    // Invite and recovery links point at the address actually bound (`http_listen` may say port 0).
    #[cfg(feature = "channel-web")]
    if let Some(web) = runtime.registry.web_channel() {
        web.set_listen_addr(http_addr);
    }
    // The web channel's pages and its trusted-proxy listener, if `doozers.toml` configures them.
    #[cfg(feature = "channel-web")]
    let web = doozers_core::channels::web::WebApp::from_runtime(&runtime, shutdown.clone());
    #[cfg(feature = "channel-web")]
    let proxy = match &web {
        Some(web) => match web.bind_proxy(&root).await? {
            Some(listener) => {
                info!(at = %listener.describe(), "trusted-proxy listener open");
                if matches!(listener, doozers_core::channels::web::ProxyListener::Tcp(_))
                    && !doozers_core::channels::web::secret_is_set(runtime.secrets.as_ref())
                        .await
                        .context("cannot look up the trusted proxy's shared secret")?
                {
                    warn!(
                        "the trusted-proxy listener refuses every request until an admin sets its \
                         shared secret on the Trusted proxy page of the web UI \
                         (`doozers admin login-link` still gets you in)"
                    );
                }
                Some((listener, web.clone()))
            }
            None => None,
        },
        None => None,
    };
    // A fresh admin token and the admin socket (a stale one is safe to replace: we hold the lock).
    let admin_listener = AdminListener::bind(&root, &lock)?;
    // The outbox's sender: drops the approval prompts the previous process left (their approvals
    // died with it), then delivers proactive sends as their channels come up.
    runtime.start_outbox(shutdown.clone()).await?;
    // Startup recovery, then every registered channel's events. The last step that can fail:
    // recovery changes state and resumed turns run, so nothing may abort startup after it.
    // Approval prompts get buttons in web chats and are sent as text everywhere else.
    let approvals = Arc::new(ApprovalBoard::new(Arc::new(ChannelPresenter::new(
        runtime.registry.clone(),
    ))));
    let runner = Arc::new(AgentLoop::from_runtime(&runtime, approvals.clone()));
    // Turns wait until the plugins have been started (below): resumed turns and the scheduler's
    // first runs would find the models of the provider plugins not registered yet.
    let turns = Arc::new(HeldRunner::new(runner.clone()));
    let sessions = runtime
        .start_sessions(turns.clone(), approvals.clone(), shutdown.clone())
        .await?;
    // Config and runtime jobs; their replies and approval prompts go through the outbox.
    let scheduler = runtime.start_scheduler(sessions.clone(), turns.clone(), shutdown.clone());
    // Removal of blobs nothing references any more, first a minute from now.
    let blob_sweep = runtime.start_blob_sweep(shutdown.clone());
    // Environment workspaces: idle ones stopped, abandoned ones deleted, and each plugin
    // reconciled as it connects. It calls the plugins, so it stops before them.
    let workspace_sweep = runtime.start_workspace_sweep(shutdown.clone());
    // Plugin supervision (started below) and the admin service, built before the HTTP application:
    // the web admin pages call the same service the admin socket serves.
    let wiring = ChannelWiring {
        registry: runtime.registry.clone(),
        sessions: sessions.clone(),
        blobs: runtime.blobs.clone(),
    };
    let plugins = Arc::new(PluginHost::new(
        Launcher::new(root.clone(), doozers_exe, sandbox.clone().map(drop)),
        wiring,
        runtime.plugins.clone(),
    ));
    // The channels of `doozers.toml` become instances of the database on the first start. Every
    // stored instance is started (or disabled with its reason) in the plugin host, which supervises
    // it. The manager is also what changes them while Doozers runs.
    // A plugin that hangs in its handshake delays this, so a shutdown stops waiting for it and
    // stops the plugins that were started.
    let channels = tokio::select! {
        channels = runtime.start_channels(plugins.clone()) => channels?,
        () = shutdown.cancelled() => {
            plugins.stop_all().await;
            return Ok(());
        }
    };
    // A table whose `config` isn't read, or is no longer, is warned about at every start.
    for ignored in &channels.ignored_config {
        warn!("{ignored}");
    }
    // What is left of the old credential sources. Known only now, which channels still await the
    // import of their table: they run on its references and on `secrets.toml`.
    for warning in config.legacy_warnings(&channels.awaiting_import) {
        warn!("{warning}");
    }
    // The instances of provider plugins wait for the plugin host, which exists now. Their plugins
    // are launched here, and a plugin that hangs in its handshake is stopped with the others.
    runtime
        .providers
        .host()
        .bind_plugins(plugins.clone(), runtime.store.clone());
    tokio::select! {
        () = runtime.providers.start_deferred() => {}
        () = shutdown.cancelled() => {
            plugins.stop_all().await;
            return Ok(());
        }
    }
    // A change to a remote plugin's credentials in the web UI reconnects its instances.
    let restarts = Arc::new(PluginRestarts::new(
        plugins.clone(),
        channels.manager.clone(),
        runtime.providers.clone(),
    ));
    runtime
        .plugins
        .reconnect_through(Arc::downgrade(&restarts) as std::sync::Weak<dyn PluginControl>);
    // The built-in web channel, if one is configured, says where invite and recovery links point.
    #[cfg(feature = "channel-web")]
    let invite_links = runtime
        .registry
        .web_channel()
        .map(|web| web as Arc<dyn doozers_core::admin::InviteLinks>);
    #[cfg(not(feature = "channel-web"))]
    let invite_links = None;
    let admin = Arc::new(AdminService::new(AdminOptions {
        config: runtime.registry.live_config().clone(),
        root: root.clone(),
        blobs: runtime.blobs.clone(),
        store: runtime.store.clone(),
        sandbox,
        started_at,
        channels: Arc::new(sessions.clone()),
        // The plugin host's channel plugins, the toolset host's toolsets, and the toolset
        // instances that are disabled, as one.
        plugins: Some(Arc::new(MergedControl::new(vec![
            plugins.clone() as Arc<dyn PluginControl>,
            toolsets.clone() as Arc<dyn PluginControl>,
            toolset_host.clone() as Arc<dyn PluginControl>,
        ]))),
        invite_links,
        users: runtime.users.clone(),
        // Every toolset RPC goes through the instance manager, as the web pages do.
        toolsets: Some(toolset_instances.clone() as Arc<dyn ToolsetAdmin>),
        clock: Arc::new(SystemClock),
    }));
    let builder = http::RouterBuilder::new();
    // The web channel's pages, with deleting a chat (refused while the session manager is working
    // in it; it deletes the chat's workspaces), the admin pages over the admin service, the agent
    // pages, which create, edit, and remove agents in the running configuration (the registry's,
    // which the web app also reads), the route pages, which change the routes the router reads, and
    // the Providers pages, which change the stored providers through their manager, the Channels
    // pages, which add, change, and stop the stored channels through theirs while the plugin host
    // runs them, the toolset
    // pages, which change the stored toolsets through the manager and show how each is doing from
    // the admin service, the workspaces page, which lists, stops, and deletes
    // environment workspaces, and the user pages, which list users and forget one (refused while the
    // session manager is working for them).
    #[cfg(feature = "channel-web")]
    let builder = match &web {
        Some(web) => {
            let manager = Arc::new(doozers_core::agents::AgentManager::new(
                doozers_core::agents::AgentManagerOptions {
                    registry: runtime.registry.clone(),
                    store: runtime.store.clone(),
                    memory_dbs: runtime.memory_dbs.clone(),
                    routes: runtime.routes.clone(),
                    jobs: runtime.jobs.clone(),
                    activity: Arc::new(doozers_core::agents::DaemonActivity {
                        sessions: sessions.clone(),
                        scheduler: scheduler.clone(),
                    }),
                    lock: agent_lock.clone(),
                },
            ));
            let builder = web.install_chat_deletion(
                web.install(builder),
                Arc::new(sessions.clone()),
                runtime.workspaces.clone(),
            );
            let builder = web.install_agents(
                web.install_admin(builder, admin.clone(), runtime.plugins.clone()),
                manager,
            );
            let builder = web.install_routes(builder, runtime.routes.clone());
            let builder = web.install_oidc(builder, runtime.secrets.clone());
            let builder = web.install_trusted_proxy(builder, runtime.secrets.clone());
            let builder = web.install_connections(builder, sign_ins.clone());
            let builder = web.install_providers(builder, runtime.providers.clone());
            let builder = web.install_channels(
                builder,
                channels.manager.clone(),
                runtime.routes.clone(),
                runtime.users.clone(),
                Arc::new(sessions.clone()),
            );
            let builder = web.install_toolsets(
                builder,
                toolset_instances.clone(),
                admin.clone(),
                runtime.registry.clone(),
                runtime.toolsets_not_imported.clone(),
            );
            let builder = web.install_ssh_keys(builder, runtime.ssh_keys.clone());
            let builder = web.install_identities(builder, runtime.links.clone());
            let builder = web.install_account(builder, runtime.users.clone());
            let forgetter =
                doozers_core::forget::Forgetter::new(doozers_core::forget::ForgetOptions {
                    store: runtime.store.clone(),
                    users: runtime.users.clone(),
                    root: runtime.root.clone(),
                    memory_dbs: runtime.memory_dbs.clone(),
                    registry: runtime.registry.clone(),
                    agent_lock: agent_lock.clone(),
                    secrets: runtime.secrets.clone(),
                    providers: runtime.providers.clone(),
                    workspaces: runtime.workspaces.clone(),
                    approvals: approvals.clone(),
                    jobs: runtime.jobs.clone(),
                    instances: vec![
                        toolset_instances.clone()
                            as Arc<dyn doozers_core::instances::UserInstances>,
                        channels.manager.clone() as Arc<dyn doozers_core::instances::UserInstances>,
                    ],
                    activity: Arc::new(doozers_core::forget::DaemonUserActivity {
                        sessions: sessions.clone(),
                        scheduler: scheduler.clone(),
                    }),
                    summaries: runner.clone(),
                    clock: Arc::new(SystemClock),
                });
            let builder = web.install_users(builder, runtime.users.clone(), forgetter);
            let builder = web.install_ssh_hosts(builder, runtime.workspaces.known_hosts().clone());
            web.install_workspaces(builder, runtime.workspaces.clone())
        }
        None => builder,
    };
    let app = builder.build();
    // One task serves every listener. It returns when all have stopped (on shutdown), or at the
    // first failure.
    #[cfg(feature = "channel-web")]
    let proxy_server = {
        let (app, shutdown, secrets) = (app.clone(), shutdown.clone(), runtime.secrets.clone());
        async move {
            match proxy {
                Some((listener, web)) => listener
                    .serve(web.proxy_app(app, secrets), shutdown)
                    .await
                    .context("the trusted-proxy listener failed"),
                None => Ok(()),
            }
        }
    };
    #[cfg(not(feature = "channel-web"))]
    let proxy_server = async { anyhow::Ok(()) };
    let main_server = {
        let shutdown = shutdown.clone();
        async move {
            http::serve(listener, app, shutdown)
                .await
                .context("the HTTP server failed")
        }
    };
    let mut http_server =
        tokio::spawn(async move { tokio::try_join!(main_server, proxy_server).map(|_| ()) });
    let admin_server = tokio::spawn(admin_listener.serve(admin, shutdown.clone()));
    // Every configured plugin environment, supervised beside the channel instances started above:
    // a channel is registered and attached to the sessions as it comes up, an environment is
    // registered once it has answered `Info`, and both are relaunched with backoff when they fail.
    // Startup waits for each first attempt and for the first start of each toolset of
    // `doozers.toml` (a failed toolset retries in the background; stored toolsets start in the
    // background); a shutdown during startup stops waiting, and `stop_all` abandons the launches
    // still running (killing their plugins).
    tokio::select! {
        _ = async {
            tokio::join!(plugins.start_environments(&config), toolsets.started());
            plugins.started().await;
        } => {}
        () = shutdown.cancelled() => {}
    }
    // The plugins have had their first attempt, so a model of a plugin's provider is registered
    // (or says why it isn't): the turns held at the start, a message queued before the restart and
    // a job that is due, run now.
    turns.open();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        root = %root.root().display(),
        admin_socket = %root.admin_socket().display(),
        http = %format_args!("http://{http_addr}/"),
        agents = config.agents.len(),
        providers = runtime.registry.providers().len(),
        channels = runtime.registry.config().channel_instances.len(),
        environments = config.environments.len(),
        toolsets = runtime.registry.config().toolsets.len(),
        "doozers started",
    );

    // `biased`: once the token is cancelled the server returns promptly, so both branches can be
    // ready together; that is a normal stop, not an early exit.
    let early_exit = tokio::select! {
        biased;
        () = shutdown.cancelled() => None,
        result = &mut http_server => Some(result),
    };
    if let Some(result) = early_exit {
        // The server only returns on shutdown; stop everything else with it.
        shutdown.cancel();
        workspace_sweep.closed().await;
        plugins.stop_all().await;
        toolsets.stop().await;
        stop_admin(admin_server).await;
        result.context("the HTTP server panicked")??;
        anyhow::bail!("the HTTP server stopped unexpectedly");
    }
    http_server.await.context("the HTTP server panicked")??;
    // Running turns and job runs are cancelled with the token; wait for them, the channel pumps,
    // the outbox's sender, the blob sweep, and the workspace sweep (which calls the environment
    // plugins), then stop the plugins and their supervision, and the toolsets.
    scheduler.closed().await;
    sessions.closed().await;
    runtime.outbox.closed().await;
    blob_sweep.closed().await;
    workspace_sweep.closed().await;
    plugins.stop_all().await;
    toolsets.stop().await;
    stop_admin(admin_server).await;
    info!("doozers stopped");
    // Held until here, so a new core can't start while this one still runs plugins.
    drop(lock);
    Ok(())
}

/// Waits for the admin server, which stops with the shutdown token (and removes its socket and
/// token file). A failure only gets logged: the core is stopping anyway.
async fn stop_admin(server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>) {
    match server.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!(error = %err, "the admin server failed"),
        Err(err) => warn!(error = %err, "the admin server panicked"),
    }
}

/// Checks and logs whether this host can sandbox plugins (PLAN section 12.1). Only a warning:
/// unsandboxed instances still start, and the plugin host refuses each sandboxed one with this
/// error. The admin service's `Status` reports the result.
fn check_sandbox() -> Result<HostReport, String> {
    match sandbox::check_host() {
        Ok(report) => {
            info!(%report, "plugin sandbox available");
            Ok(report)
        }
        Err(err) => {
            warn!(
                error = %err,
                "plugin sandbox unavailable on this host; sandboxed plugins will not start",
            );
            Err(err.to_string())
        }
    }
}
