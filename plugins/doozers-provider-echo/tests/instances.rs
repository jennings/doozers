//! Provider plugin instances the way a daemon keeps them: stored by the instance manager, started
//! in the plugin host once it exists, and used by a real agent loop turn. Covers a launched and a
//! remote plugin, a global instance and a user's own (`my:`), who may use a global instance,
//! streaming, a tool round trip, media, a failure, and instances that were stored before a start.

mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use doozers_core::instances::{InstanceHost as _, InstanceStatus, Settings};
use doozers_core::registry::RegistryError;
use doozers_core::sessions::TurnOutcome;
use doozers_plugin_sdk::instance_data_dir;
use doozers_store::{Access, NewUser, Role, UserState};
use doozers_types::{MediaRef, Timestamp, UserId};
use serde_json::{Value, json};

use self::support::daemon::{Daemon, home, write_agent};
use self::support::{Home, Remote, WAIT, lines, script, sdk_files, wait_until};

fn settings(values: Value) -> Settings {
    Settings {
        values,
        ..Settings::default()
    }
}

fn user(id: &str) -> UserId {
    UserId::new(id).unwrap()
}

fn only(ids: &[&str]) -> Access {
    Access::Users(ids.iter().map(|id| user(id)).collect::<BTreeSet<_>>())
}

const LAUNCHED: &str = "[provider.echo]\nunsandboxed = true\n";

/// A home with the plugin `echo`, launched, and an agent whose model is `model`.
fn launched(agent: &str) -> Home {
    let home = home(LAUNCHED, false);
    home.install_echo_as("echo");
    write_agent(&home, agent);
    home
}

/// [`launched`] with every message of the channel routed to the agent.
fn launched_routed(agent: &str) -> Home {
    let home = home(LAUNCHED, true);
    home.install_echo_as("echo");
    write_agent(&home, agent);
    home
}

/// Waits until the model resolves for `who` (`None`: a global agent), which it does once the
/// instance's plugin is up and has registered its provider.
async fn ready(daemon: &Daemon, who: Option<&UserId>, model: &str) {
    let model = model.parse().unwrap();
    wait_until(|| daemon.runtime.registry.resolve_model(who, &model).ok()).await;
}

/// A blob in the daemon's blob store.
async fn stored(daemon: &Daemon, bytes: &'static [u8], media_type: &str) -> MediaRef {
    let meta = doozers_store::BlobMeta {
        media_type: media_type.to_owned(),
        name: Some("pic.png".to_owned()),
    };
    daemon
        .runtime
        .blobs
        .put(bytes, 1000, meta, Timestamp::now())
        .await
        .unwrap()
}

/// Three turns of the agent `jeeves` (whose tools are `met__*`) on the instance whose state is in
/// `data`: a plain one, one with a tool round trip, and one with an attachment.
async fn exercise(daemon: &mut Daemon, data: &Path) {
    let base = lines(data, "requests.jsonl").len();
    // The reply is the echo, streamed in two deltas and assembled by the loop.
    let ran = daemon.turn("hello", Vec::new()).await;
    assert_eq!(ran.outcome, TurnOutcome::Completed, "{ran:?}");
    assert_eq!(ran.reply, "echo: [Thu 2026-10-22 16:30 UTC] hello");
    let requests = lines(data, "requests.jsonl");
    assert_eq!(requests.len(), base + 1);
    assert_eq!(requests[base]["model"], "echo-1");
    assert!(
        requests[base]["system"][0]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("You are Jeeves.")),
        "{:?}",
        requests[base]["system"]
    );
    assert_eq!(requests[base]["tools"], json!(["met__weather"]));

    // The plugin asks for a tool, the core runs it, and the result comes back in the next request.
    script(
        data,
        "1",
        &json!({"blocks": [
            {"type": "text", "text": "Checking."},
            {"type": "tool_use", "id": "t1", "name": "met__weather", "input": {}},
        ]}),
    );
    script(
        data,
        "2",
        &json!({"blocks": [{"type": "text", "text": "Drizzle, 12 °C."}]}),
    );
    let ran = daemon.turn("Weather?", Vec::new()).await;
    assert_eq!(ran.outcome, TurnOutcome::Completed, "{ran:?}");
    assert_eq!(ran.reply, "Drizzle, 12 °C.");
    assert_eq!(daemon.toolset.calls.lock().unwrap().len(), 1);
    let requests = lines(data, "requests.jsonl");
    assert_eq!(requests.len(), base + 3);
    let result = requests[base + 2]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["blocks"][0]
        .clone();
    assert_eq!(result["type"], "tool_result");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("drizzle, 12 °C")),
        "{result}"
    );

    // An attachment the model takes is uploaded to the plugin and read there.
    let image = stored(daemon, b"png bytes", "image/png").await;
    let ran = daemon.turn("look", vec![image]).await;
    assert_eq!(ran.outcome, TurnOutcome::Completed, "{ran:?}");
    assert!(
        ran.reply.contains("[image/png, 9 bytes: png bytes]"),
        "{ran:?}"
    );
    // The SDK deletes the core's blobs once the call has ended.
    wait_until(|| sdk_files(data, "outbound").is_empty().then_some(())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_runs_on_a_launched_global_instance() {
    let home = launched_routed("models = [\"main/echo-1\"]\ntools = [\"met__*\"]\n");
    let mut daemon = Daemon::start(&home).await;
    let view = daemon
        .runtime
        .providers
        .add("echo", "main", settings(json!({"models": ["echo-1"]})))
        .await
        .unwrap();
    ready(&daemon, None, "main/echo-1").await;
    wait_until(|| {
        let status = daemon
            .runtime
            .providers
            .host()
            .status(view.id)
            .expect("the plugin host's status");
        matches!(status, InstanceStatus::Running).then_some(())
    })
    .await;

    // A message of the channel is routed to the agent, and its reply goes back to the channel.
    assert_eq!(
        daemon.say("hi there").await,
        "echo: [Thu 2026-10-22 16:30 UTC] hi there"
    );
    exercise(&mut daemon, &home.data_dir(view.id)).await;

    // Removing the instance stops its plugin and deletes what the core kept for it.
    daemon.runtime.providers.remove("main").await.unwrap();
    assert!(daemon.host.provider_status(view.id).is_none());
    assert!(!home.data_dir(view.id).exists());
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_runs_on_a_users_own_instance_that_only_they_can_use() {
    let home = launched("owner = \"owner\"\nmodels = [\"my:mine/echo-1\"]\ntools = [\"met__*\"]\n");
    let mut daemon = Daemon::start(&home).await;
    let owner = doozers_core::identity::owner();
    // A global instance of the same name is another instance.
    let global = daemon
        .runtime
        .providers
        .add("echo", "mine", settings(json!({"models": ["global-1"]})))
        .await
        .unwrap();
    let view = daemon
        .runtime
        .providers
        .owned_by(&owner)
        .add("echo", "mine", settings(json!({"models": ["echo-1"]})))
        .await
        .unwrap();
    assert_ne!(view.id, global.id);
    ready(&daemon, Some(&owner), "my:mine/echo-1").await;
    ready(&daemon, None, "mine/global-1").await;

    exercise(&mut daemon, &home.data_dir(view.id)).await;
    // The global instance was not asked.
    assert!(lines(&home.data_dir(global.id), "requests.jsonl").is_empty());
    // Nobody else resolves the user's model.
    let other = user("bob");
    assert!(
        daemon
            .runtime
            .registry
            .resolve_model(Some(&other), &"my:mine/echo-1".parse().unwrap())
            .is_err()
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_may_use_a_global_instance_is_kept_through_restarts_and_edits() {
    let home = launched("owner = \"owner\"\nmodels = [\"shared/echo-1\"]\ntools = []\n");
    let mut daemon = Daemon::start(&home).await;
    let owner = doozers_core::identity::owner();
    daemon
        .runtime
        .providers
        .add_with_access("echo", "shared", settings(json!({})), only(&["bob"]))
        .await
        .unwrap();
    ready(&daemon, None, "shared/echo-1").await;

    // The owner's own agent is refused an instance that is open to bob alone, with the reason.
    let ran = daemon.turn("hello", Vec::new()).await;
    assert!(
        matches!(&ran.outcome, TurnOutcome::Failed(reason) if reason.contains("shared")),
        "{ran:?}"
    );
    assert!(matches!(
        daemon
            .runtime
            .registry
            .resolve_model(Some(&owner), &"shared/echo-1".parse().unwrap()),
        Err(RegistryError::ProviderNotAllowed(_))
    ));

    // An edit restarts the plugin and registers its provider again: the list holds.
    daemon
        .runtime
        .providers
        .update(
            "shared",
            settings(json!({"models": ["echo-1", "e2"]})),
            None,
        )
        .await
        .unwrap();
    ready(&daemon, None, "shared/e2").await;
    assert!(
        daemon
            .runtime
            .registry
            .resolve_model(Some(&owner), &"shared/echo-1".parse().unwrap())
            .is_err()
    );
    // So does a restart of the instance, and of its plugin.
    daemon.runtime.providers.restart("shared").await.unwrap();
    ready(&daemon, None, "shared/echo-1").await;
    assert!(
        daemon
            .runtime
            .registry
            .resolve_model(Some(&owner), &"shared/echo-1".parse().unwrap())
            .is_err()
    );
    daemon
        .runtime
        .providers
        .restart_plugin("echo")
        .await
        .unwrap();
    ready(&daemon, None, "shared/echo-1").await;
    assert!(
        daemon
            .runtime
            .registry
            .resolve_model(Some(&owner), &"shared/echo-1".parse().unwrap())
            .is_err()
    );

    // Opened to the owner, the turn runs.
    daemon
        .runtime
        .providers
        .set_access("shared", only(&["bob", "owner"]))
        .await
        .unwrap();
    let ran = daemon.turn("hello again", Vec::new()).await;
    assert_eq!(ran.outcome, TurnOutcome::Completed, "{ran:?}");
    assert_eq!(ran.reply, "echo: [Thu 2026-10-22 16:30 UTC] hello again");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_of_the_plugin_ends_the_turn_without_the_instances_secret() {
    let home = launched("models = [\"keyed/echo-1\"]\ntools = []\n");
    let mut daemon = Daemon::start(&home).await;
    let view = daemon
        .runtime
        .providers
        .add("echo", "keyed", settings(json!({"token": "sk-hunter2"})))
        .await
        .unwrap();
    assert!(view.secrets_set.contains("token"));
    ready(&daemon, None, "keyed/echo-1").await;
    let data = home.data_dir(view.id);

    // The plugin refuses the key: the plugin's own failure, which no fallback would retry.
    script(
        &data,
        "1",
        &json!({"fail": {"kind": "other", "message": "the key sk-hunter2 is refused"}}),
    );
    let ran = daemon.turn("hello", Vec::new()).await;
    assert!(
        matches!(&ran.outcome, TurnOutcome::Failed(reason)
            if reason.contains("is refused") && !reason.contains("sk-hunter2")),
        "{ran:?}"
    );
    // The plugin is still up, and the next turn works.
    let ran = daemon.turn("again", Vec::new()).await;
    assert_eq!(ran.reply, "echo: [Thu 2026-10-22 16:30 UTC] again");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instances_stored_before_a_start_come_up_when_the_plugin_host_exists() {
    let home = launched("owner = \"owner\"\nmodels = [\"main/echo-1\"]\ntools = []\n");
    let owner = doozers_core::identity::owner();
    let daemon = Daemon::start(&home).await;
    let global = daemon
        .runtime
        .providers
        .add_with_access("echo", "main", settings(json!({})), only(&["bob"]))
        .await
        .unwrap();
    let mine = daemon
        .runtime
        .providers
        .owned_by(&owner)
        .add("echo", "mine", settings(json!({})))
        .await
        .unwrap();
    ready(&daemon, None, "main/echo-1").await;
    daemon.stop().await;

    // The next start has no plugin host while the manager starts, so the instances wait, and a
    // model on one says why.
    let mut daemon = Daemon::start_unbound(&home, home.launcher()).await;
    for name in ["main"] {
        let view = daemon.runtime.providers.get(name).await.unwrap();
        assert_eq!(view.status, InstanceStatus::Starting);
    }
    let waiting = daemon
        .runtime
        .registry
        .resolve_model(None, &"main/echo-1".parse().unwrap())
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(waiting.contains("its plugin is starting"), "{waiting}");
    assert!(daemon.host.provider_status(global.id).is_none());

    daemon.bind().await;
    ready(&daemon, None, "main/echo-1").await;
    ready(&daemon, Some(&owner), "my:mine/echo-1").await;
    assert!(daemon.host.provider_status(global.id).is_some());
    assert!(daemon.host.provider_status(mine.id).is_some());
    // The list of who may use the instance came back with it.
    assert!(
        daemon
            .runtime
            .registry
            .resolve_model(Some(&owner), &"main/echo-1".parse().unwrap())
            .is_err()
    );
    wait_until(|| {
        matches!(
            daemon.runtime.providers.host().status(global.id),
            Some(InstanceStatus::Running)
        )
        .then_some(())
    })
    .await;
    let view = daemon.runtime.providers.get("main").await.unwrap();
    assert_eq!(view.status, InstanceStatus::Running);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_of_a_plugin_that_is_not_installed_is_disabled_with_the_reason() {
    // No binary `doozers-provider-echo` in the plugins directory.
    let home = home(LAUNCHED, false);
    write_agent(&home, "models = [\"main/echo-1\"]\ntools = []\n");
    let daemon = Daemon::start(&home).await;
    // The plugin can't be asked what its settings are, so the add is refused with the reason.
    let error = daemon
        .runtime
        .providers
        .add("echo", "main", settings(json!({})))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("settings"), "{error}");
    // What is not a provider plugin at all is refused too.
    assert!(
        daemon
            .runtime
            .providers
            .add("nope", "main", settings(json!({})))
            .await
            .is_err()
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_runs_on_remote_instances_with_their_own_state() {
    let server = tempfile::tempdir().unwrap();
    let remote = Remote::start(server.path()).await;
    let home = home(
        &format!(
            "[provider.remote]\ncomponent = \"echo\"\naddress = \"http://{}\"\n",
            remote.addr
        ),
        false,
    );
    write_agent(
        &home,
        "owner = \"owner\"\nmodels = [\"my:mine/echo-1\"]\ntools = [\"met__*\"]\n",
    );
    let mut daemon = Daemon::start(&home).await;
    let owner = doozers_core::identity::owner();
    let global = daemon
        .runtime
        .providers
        .add("remote", "main", settings(json!({"models": ["g-1"]})))
        .await
        .unwrap();
    let mine = daemon
        .runtime
        .providers
        .owned_by(&owner)
        .add("remote", "mine", settings(json!({"models": ["echo-1"]})))
        .await
        .unwrap();
    ready(&daemon, None, "main/g-1").await;
    ready(&daemon, Some(&owner), "my:mine/echo-1").await;

    // The plugin keeps each instance's state under the key the core gave its row.
    let key = |id| {
        let store = daemon.runtime.store.clone();
        async move { store.instance_by_id(id).await.unwrap().unwrap().key }
    };
    let (global_key, mine_key) = (key(global.id).await, key(mine.id).await);
    assert_ne!(global_key, mine_key);
    let state = instance_data_dir(server.path(), &mine_key);
    exercise(&mut daemon, &state).await;
    assert!(
        lines(
            &instance_data_dir(server.path(), &global_key),
            "requests.jsonl"
        )
        .is_empty()
    );

    // Removing the instance for good tells the plugin to delete what it keeps for it.
    daemon
        .runtime
        .providers
        .owned_by(&owner)
        .remove("mine")
        .await
        .unwrap();
    wait_until(|| (!state.exists()).then_some(())).await;
    assert!(instance_data_dir(server.path(), &global_key).exists());
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_sent_before_the_plugins_start_is_answered_once_they_have() {
    let home = launched_routed("models = [\"main/echo-1\"]\ntools = []\n");
    let daemon = Daemon::start(&home).await;
    daemon
        .runtime
        .providers
        .add("echo", "main", settings(json!({})))
        .await
        .unwrap();
    ready(&daemon, None, "main/echo-1").await;
    daemon.stop().await;

    // The next start has no plugin host yet, so the model isn't registered. The turn the message
    // starts waits for it, and doesn't fail.
    let mut daemon = Daemon::start_unbound(&home, home.launcher()).await;
    daemon.send("hello", Vec::new());
    assert_eq!(
        daemon.reply_within(Duration::from_millis(500)).await,
        None,
        "the turn ran before the plugins were started"
    );

    daemon.bind().await;
    let reply = daemon.reply().await;
    assert!(reply.starts_with("echo: "), "{reply}");
    assert!(reply.ends_with("hello"), "{reply}");
    daemon.stop().await;
}

fn member(id: &UserId) -> NewUser {
    NewUser {
        id: id.clone(),
        username: id.as_str().to_owned(),
        display_name: id.as_str().to_owned(),
        role: Role::Member,
        timezone: None,
        default_identity: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_users_plugin_instance_does_not_launch_and_stops_with_the_user() {
    let home = launched("owner = \"owner\"\nmodels = [\"my:mine/echo-1\"]\ntools = []\n");
    let daemon = Daemon::start(&home).await;
    let (alice, bob) = (user("alice"), user("bob"));
    for who in [&alice, &bob] {
        daemon
            .runtime
            .users
            .create(member(who), vec![], Timestamp::now())
            .await
            .unwrap();
    }
    let add = |who: UserId| {
        let providers = daemon.runtime.providers.clone();
        async move {
            providers
                .owned_by(&who)
                .add("echo", "mine", settings(json!({})))
                .await
                .unwrap()
        }
    };
    let (mine, theirs) = (add(alice.clone()).await, add(bob.clone()).await);
    ready(&daemon, Some(&alice), "my:mine/echo-1").await;
    ready(&daemon, Some(&bob), "my:mine/echo-1").await;
    let running = |id| daemon.host.provider_status(id).is_some();
    assert!(running(mine.id) && running(theirs.id));

    // Disabling a user stops their plugin and says why, and leaves everyone else's alone.
    daemon
        .runtime
        .users
        .set_state(&alice, UserState::Disabled, Timestamp::now())
        .await
        .unwrap();
    // Stopping the plugin and recording why are separate steps, so wait for both.
    let disabled = InstanceStatus::Disabled("its owner is disabled".to_owned());
    tokio::time::timeout(WAIT, async {
        loop {
            let view = daemon
                .runtime
                .providers
                .owned_by(&alice)
                .get("mine")
                .await
                .unwrap();
            if view.status == disabled && !running(mine.id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("alice's instance is shown disabled");
    assert!(running(theirs.id));
    assert!(
        daemon
            .runtime
            .registry
            .resolve_model(Some(&alice), &"my:mine/echo-1".parse().unwrap())
            .is_err()
    );

    // The next start doesn't launch it, whether it waits for the plugin host or not, and an
    // instance of a disabled user isn't shown as starting.
    daemon.stop().await;
    let mut daemon = Daemon::start_unbound(&home, home.launcher()).await;
    let view = daemon
        .runtime
        .providers
        .owned_by(&alice)
        .get("mine")
        .await
        .unwrap();
    assert_eq!(
        view.status,
        InstanceStatus::Disabled("its owner is disabled".to_owned())
    );
    daemon.bind().await;
    assert!(daemon.host.provider_status(mine.id).is_none());
    assert!(daemon.host.provider_status(theirs.id).is_some());

    // Enabling the user starts it again.
    daemon
        .runtime
        .users
        .set_state(&alice, UserState::Active, Timestamp::now())
        .await
        .unwrap();
    ready(&daemon, Some(&alice), "my:mine/echo-1").await;
    assert!(daemon.host.provider_status(mine.id).is_some());
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_the_remote_instance_of_a_disabled_user_still_tells_the_plugin_to_forget() {
    let server = tempfile::tempdir().unwrap();
    let remote = Remote::start(server.path()).await;
    let home = home(
        &format!(
            "[provider.remote]\ncomponent = \"echo\"\naddress = \"http://{}\"\n",
            remote.addr
        ),
        false,
    );
    write_agent(&home, "models = [\"main/echo-1\"]\ntools = []\n");
    let daemon = Daemon::start(&home).await;
    let alice = user("alice");
    daemon
        .runtime
        .users
        .create(member(&alice), vec![], Timestamp::now())
        .await
        .unwrap();
    let mine = daemon
        .runtime
        .providers
        .owned_by(&alice)
        .add("remote", "mine", settings(json!({"models": ["echo-1"]})))
        .await
        .unwrap();
    ready(&daemon, Some(&alice), "my:mine/echo-1").await;
    let key = daemon
        .runtime
        .store
        .instance_by_id(mine.id)
        .await
        .unwrap()
        .unwrap()
        .key;
    let state = instance_data_dir(server.path(), &key);
    assert!(state.is_dir());

    // Disabling the user stops the instance, and the plugin keeps what it has.
    daemon
        .runtime
        .users
        .set_state(&alice, UserState::Disabled, Timestamp::now())
        .await
        .unwrap();
    wait_until(|| daemon.host.provider_status(mine.id).is_none().then_some(())).await;
    assert!(state.is_dir());

    // Removing it connects once more, to tell the plugin to forget it.
    daemon
        .runtime
        .providers
        .owned_by(&alice)
        .remove("mine")
        .await
        .unwrap();
    wait_until(|| (!state.exists()).then_some(())).await;
    daemon.stop().await;
}
