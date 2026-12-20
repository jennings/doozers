//! Supervision of the echo plugin in a running core (unsandboxed): a crash relaunches it and its
//! new channel takes over, a restart request does the same, a failure that won't pass waits, and
//! the `Describe` cache. Backoff timing, health checks, and binary changes are tested in paused
//! time against fakes in `crates/doozers-core/src/plugin_host/supervisor/tests.rs`.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use std::sync::Arc;

use doozers_core::admin::{
    self, AdminListener, AdminOptions, AdminService, InstanceLock, PluginControl,
};
use doozers_core::config::Kind;
use doozers_core::instances::InstanceStatus;
use doozers_core::plugin_host::{PluginState, PluginStatus};
use doozers_core::sessions::SystemClock;
use doozers_plugin_sdk::doozers_types::Timestamp;
use doozers_proto::admin::v1 as pb;
use tokio_util::sync::CancellationToken;

use self::support::{Core, Home, owner_message, wait_until};

/// The pid of the running echo plugin.
fn running_pid(core: &Core) -> Option<u32> {
    match core.host.status("echo")?.state {
        PluginState::Running { pid, .. } => pid,
        _ => None,
    }
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks whether the process exists.
    #[allow(unsafe_code)]
    let alive = unsafe { libc::kill(i32::try_from(pid).unwrap(), 0) } == 0;
    alive
}

/// Sends a message through the plugin and waits for the turn and its reply.
async fn round_trip(home: &Home, core: &Core, id: &str, count: usize) {
    home.inject("echo", id, &owner_message(id, id, &[]));
    let messages = core.turns.wait_for(count).await;
    assert_eq!(messages[count - 1].text, id);
    wait_until(|| {
        home.lines("echo", "sent.jsonl")
            .iter()
            .any(|line| line["message"]["markdown"] == format!("echo: {id}"))
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_crashed_plugin_is_relaunched_and_its_new_channel_takes_over() {
    let home = Home::serving("[channel.echo]\nunsandboxed = true\n");
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let first = running_pid(&core).unwrap();
    round_trip(&home, &core, "before", 1).await;

    // SAFETY: SIGKILL to the plugin this test launched.
    #[allow(unsafe_code)]
    let killed = unsafe { libc::kill(i32::try_from(first).unwrap(), libc::SIGKILL) };
    assert_eq!(killed, 0);
    let second = wait_until(|| running_pid(&core).filter(|&pid| pid != first)).await;
    assert!(!alive(first));
    let status = core.host.status("echo").unwrap();
    assert_eq!(status.restarts, 1);
    let error = status.last_error.unwrap();
    assert!(error.starts_with("the plugin exited"), "{error}");

    // The relaunched plugin's channel is registered and attached: events and replies flow.
    round_trip(&home, &core, "after", 2).await;
    assert!(alive(second));
    core.stop().await;
    assert!(!alive(second));
}

#[tokio::test]
async fn a_restart_request_relaunches_the_plugin() {
    let home = Home::serving("[channel.echo]\nunsandboxed = true\n");
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let first = running_pid(&core).unwrap();
    assert!(core.host.restart(Kind::Channel, "echo"));
    assert!(!core.host.restart(Kind::Channel, "nope"));
    // The host supervises channels, so a toolset of that name is not it.
    assert!(!core.host.restart(Kind::Toolset, "echo"));
    let second = wait_until(|| running_pid(&core).filter(|&pid| pid != first)).await;
    assert!(!alive(first));
    assert!(alive(second));
    assert_eq!(core.host.status("echo").unwrap().restarts, 1);
    round_trip(&home, &core, "after", 1).await;
    core.stop().await;
}

#[tokio::test]
async fn the_admin_service_shows_and_restarts_a_running_plugin() {
    let home = Home::serving("[channel.echo]\nunsandboxed = true\n");
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let first = running_pid(&core).unwrap();

    // The admin service as `doozers serve` wires it, on `run/admin.sock`.
    let lock = InstanceLock::acquire(&home.root).unwrap();
    let listener = AdminListener::bind(&home.root, &lock).unwrap();
    let admin = AdminService::new(AdminOptions {
        config: core.runtime.registry.live_config().clone(),
        root: home.root.clone(),
        blobs: core.runtime.blobs.clone(),
        store: core.runtime.store.clone(),
        sandbox: Err("not checked in this test".into()),
        started_at: Timestamp::now(),
        channels: Arc::new(core.sessions.clone()),
        plugins: Some(core.host.clone() as Arc<dyn PluginControl>),
        invite_links: None,
        users: core.runtime.users.clone(),
        toolsets: None,
        clock: Arc::new(SystemClock),
    });
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(listener.serve(Arc::new(admin), shutdown.clone()));
    let mut client = admin::connect(&home.root).await.unwrap();

    // `doozers status` lists every plugin with what supervision knows.
    let status = client
        .status(pb::StatusRequest {})
        .await
        .unwrap()
        .into_inner();
    let [echo] = &status.plugins[..] else {
        panic!("{:?}", status.plugins);
    };
    assert_eq!(echo.instance, "echo");
    assert_eq!(echo.state(), pb::PluginState::Running);
    assert_eq!(echo.pid, Some(first));
    assert_eq!(echo.restarts, 0);
    assert_eq!(echo.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert!(echo.requested_grants.is_some());
    let binary = std::path::Path::new(support::ECHO).canonicalize().unwrap();
    assert_eq!(echo.location, binary.display().to_string());

    // `RestartPlugin` relaunches it.
    client
        .restart_plugin(pb::RestartPluginRequest {
            instance: "echo".into(),
            kind: pb::InstanceKind::Channel.into(),
        })
        .await
        .unwrap();
    let second = wait_until(|| running_pid(&core).filter(|&pid| pid != first)).await;
    assert!(!alive(first));
    let plugins = client
        .list_plugins(pb::ListPluginsRequest {})
        .await
        .unwrap()
        .into_inner()
        .plugins;
    assert_eq!(plugins[0].pid, Some(second));
    assert_eq!(plugins[0].restarts, 1);
    let unknown = client
        .restart_plugin(pb::RestartPluginRequest {
            instance: "nope".into(),
            kind: pb::InstanceKind::Channel.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), tonic::Code::NotFound);
    // The plugin is a channel: a toolset of that name doesn't exist, and a restart needs a kind.
    let wrong_kind = client
        .restart_plugin(pb::RestartPluginRequest {
            instance: "echo".into(),
            kind: pb::InstanceKind::Toolset.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(wrong_kind.code(), tonic::Code::NotFound);
    let no_kind = client
        .restart_plugin(pb::RestartPluginRequest {
            instance: "echo".into(),
            kind: pb::InstanceKind::Unspecified.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(no_kind.code(), tonic::Code::InvalidArgument);

    shutdown.cancel();
    server.await.unwrap().unwrap();
    drop(lock);
    core.stop().await;
}

#[tokio::test]
async fn an_instance_whose_plugin_fails_to_start_is_supervised_and_a_restart_retries_at_once() {
    let home = Home::serving("[channel.echo]\nunsandboxed = true\n");
    // No shared protocol (exit status 76): the plugin can't be launched, so Doozers can't ask it
    // what its settings are either.
    let script = home.root.plugins_dir().join("doozers-channel-echo");
    fs::write(
        &script,
        "#!/bin/sh\necho 'no shared protocol' >&2\nexit 76\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let core = home.start_core().await;
    // The instance isn't disabled: it is supervised, and says why it isn't up.
    let view = core.channels.manager.get("echo").await.unwrap();
    let InstanceStatus::Failed(reason) = &view.status else {
        panic!("{:?}", view.status)
    };
    assert!(reason.contains("shares no protocol version"), "{reason}");
    assert_eq!(core.host.status("echo").unwrap().state, PluginState::Failed);
    assert!(core.runtime.registry.channel("echo").is_none());

    // The operator installs a working binary and restarts the instance on its page.
    fs::remove_file(&script).unwrap();
    home.install_echo_as("echo");
    let view = core.channels.manager.restart("echo").await.unwrap();
    assert!(
        !matches!(view.status, InstanceStatus::Disabled(_)),
        "{view:?}"
    );
    wait_until(|| running_pid(&core)).await;
    assert!(core.runtime.registry.channel("echo").is_some());
    round_trip(&home, &core, "works", 1).await;
    core.stop().await;
}

#[tokio::test]
async fn a_failure_is_retried_with_backoff_and_a_restart_retries_at_once() {
    let home = Home::serving("[channel.echo]\nunsandboxed = true\n");
    home.install_echo_as("echo");
    // The plugin can't create its `inject` directory, which fails `Configure`, and the same
    // failure comes again until something changes.
    let core = home.start_core().await;
    core.stop().await;
    let data = home.data_dir("echo");
    fs::remove_dir_all(data.join("inject")).unwrap();
    fs::write(data.join("inject"), "not a directory").unwrap();

    let core = home.start_core().await;
    let status = core.host.status("echo").unwrap();
    assert!(
        matches!(status.state, PluginState::BackingOff { .. }),
        "{status:?}"
    );
    let error = status.last_error.unwrap();
    assert!(error.contains("Configure failed"), "{error}");
    assert!(core.runtime.registry.channel("echo").is_none());

    // The operator fixes it and asks for a restart (the admin service's `RestartPlugin`), which
    // doesn't wait for the backoff.
    fs::remove_file(data.join("inject")).unwrap();
    assert!(core.host.restart(Kind::Channel, "echo"));
    wait_until(|| running_pid(&core)).await;
    assert!(core.runtime.registry.channel("echo").is_some());
    round_trip(&home, &core, "works", 1).await;
    core.stop().await;
}

#[tokio::test]
async fn describe_answers_are_cached_for_status() {
    let home = Home::serving("[channel.echo]\nunsandboxed = true\n");
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let PluginStatus {
        describe,
        describe_cached,
        ..
    } = core.host.status("echo").unwrap();
    let describe = describe.unwrap();
    assert!(!describe_cached);
    assert_eq!(describe.version, env!("CARGO_PKG_VERSION"));
    core.stop().await;
    // The entry is the instance's, by its id.
    let cached = home.describe_cache_file("echo");
    let entry: serde_json::Value = serde_json::from_slice(&fs::read(cached).unwrap()).unwrap();
    assert_eq!(entry["describe"]["version"], env!("CARGO_PKG_VERSION"));

    // The first start ran the instance on its table and imported its settings. From the next
    // start it runs on those, which are another configuration of the same binary, so its entry
    // is rewritten once more.
    let core = home.start_core().await;
    wait_until(|| running_pid(&core)).await;
    core.stop().await;

    // The same binary and settings fail to start now (the plugin can't create its `inject`
    // directory); status still shows what this binary reported.
    let data = home.data_dir("echo");
    fs::remove_dir_all(data.join("inject")).unwrap();
    fs::write(data.join("inject"), "not a directory").unwrap();
    let core = home.start_core().await;
    let status = core.host.status("echo").unwrap();
    assert!(
        matches!(status.state, PluginState::BackingOff { .. }),
        "{status:?}"
    );
    assert_eq!(status.describe, Some(describe));
    assert!(status.describe_cached);
    core.stop().await;
}
