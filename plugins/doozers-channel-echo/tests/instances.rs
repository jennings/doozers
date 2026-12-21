//! Channel instances of a running core (PLAN section 7.5, `Docs/technical/instances.md`): added,
//! changed, and removed while Doozers runs, one failing while the others work, a change of settings
//! that reconnects without losing or repeating an event, and the import of the `[channel.<name>]`
//! tables with the move of an instance's files from its name to its id.

mod support;

use std::fs;

use doozers_core::admin::PluginControl as _;
use doozers_core::config::Kind;
use doozers_core::instances::{InstanceError, InstanceStatus, InstanceView, Settings};
use doozers_core::plugin_host::PluginState;
use doozers_core::routes::RouteSpec;
use doozers_plugin_sdk::doozers_types::{Timestamp, UserId};
use doozers_store::{NewUser, Role};
use serde_json::json;

use self::support::{Core, Home, owner_message, wait_until};

const TABLE: &str = "[channel.echo]\nunsandboxed = true\n";

fn settings(values: serde_json::Value) -> Settings {
    Settings {
        values,
        ..Settings::default()
    }
}

/// The pid of the instance `view` when it runs.
fn pid_of(core: &Core, view: &InstanceView) -> Option<u32> {
    match core.host.channel_status(view.id)?.state {
        PluginState::Running { pid, .. } => pid,
        _ => None,
    }
}

/// Adds the echo instance `name` with `values`, and waits until it runs.
async fn add(home: &Home, core: &Core, name: &str, values: serde_json::Value) -> InstanceView {
    let view = core
        .channels
        .manager
        .add("echo", name, settings(values))
        .await
        .unwrap();
    home.track(name, view.id);
    wait_until(|| pid_of(core, &view)).await;
    view
}

/// Injects a message into the instance `name`, and waits until its reply has been sent.
async fn say(home: &Home, name: &str, id: &str) {
    home.inject(name, id, &owner_message(id, id, &[]));
    wait_until(|| {
        home.lines(name, "sent.jsonl")
            .iter()
            .any(|line| line["message"]["markdown"] == format!("echo: {id}"))
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_channel_is_added_changed_and_removed_while_running() {
    let home = Home::serving(TABLE);
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let registry = &core.runtime.registry;

    // Added: it runs in its own process and directory, beside the imported `echo`.
    let view = add(&home, &core, "second", json!({ "echo_sender": "one" })).await;
    assert!(registry.channel("second").is_some());
    assert!(registry.config().channel_instances.contains_key("second"));
    let first_pid = pid_of(&core, &view).unwrap();
    assert!(
        home.data_dir("second")
            .ends_with(format!("channel/{}", view.id))
    );
    say(&home, "second", "one").await;
    core.turns.wait_for(1).await;

    // Changed: the plugin is stopped and launched again with the new settings.
    let changed = core
        .channels
        .manager
        .update(
            "second",
            settings(json!({ "echo_sender": "two" })),
            Some(view.updated_at),
        )
        .await
        .unwrap();
    assert_eq!(changed.id, view.id);
    let second_pid = wait_until(|| pid_of(&core, &view).filter(|&pid| pid != first_pid)).await;
    assert_ne!(first_pid, second_pid);
    say(&home, "second", "two").await;
    core.turns.wait_for(2).await;
    // The imported channel was left alone.
    say(&home, "echo", "other").await;

    // Removed: its plugin is stopped, it is forgotten, and what it kept is deleted.
    let dir = home.data_dir("second");
    let pid_file = home.pid_file("second");
    core.channels.manager.remove("second").await.unwrap();
    assert!(core.host.channel_status(view.id).is_none());
    assert!(registry.channel("second").is_none());
    assert!(!registry.config().channel_instances.contains_key("second"));
    assert!(!dir.exists());
    assert!(!pid_file.exists());
    assert!(registry.channel("echo").is_some());
    core.stop().await;
}

#[tokio::test]
async fn one_failing_instance_leaves_the_others_working() {
    let home = Home::serving(TABLE);
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let broken = add(&home, &core, "broken", json!({})).await;

    // Its plugin can't create its `inject` directory any more, so every launch fails.
    let data = home.data_dir("broken");
    fs::remove_dir_all(data.join("inject")).unwrap();
    fs::write(data.join("inject"), "not a directory").unwrap();
    assert!(core.host.restart_channel(broken.id));
    let state = wait_until(|| {
        let status = core.host.channel_status(broken.id)?;
        matches!(status.state, PluginState::BackingOff { .. }).then_some(status.state)
    })
    .await;
    assert!(matches!(state, PluginState::BackingOff { .. }));
    let view = core.channels.manager.get("broken").await.unwrap();
    let InstanceStatus::BackingOff { error, .. } = &view.status else {
        panic!("{:?}", view.status)
    };
    assert!(error.contains("Configure failed"), "{error}");

    // The imported instance neither noticed nor is it slower.
    assert!(matches!(
        core.channels.manager.get("echo").await.unwrap().status,
        InstanceStatus::Running
    ));
    say(&home, "echo", "still-here").await;
    assert_eq!(core.turns.wait_for(1).await[0].text, "still-here");

    // Fixing it and restarting just it brings it back.
    fs::remove_file(data.join("inject")).unwrap();
    core.channels.manager.restart("broken").await.unwrap();
    wait_until(|| pid_of(&core, &broken)).await;
    say(&home, "broken", "fixed").await;
    core.stop().await;
}

#[tokio::test]
async fn a_change_of_settings_reconnects_without_losing_or_repeating_an_event() {
    let home = Home::serving(TABLE);
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let view = core.channels.manager.get("echo").await.unwrap();
    let first_pid = pid_of(&core, &view).unwrap();

    // Messages arrive before, while, and after the plugin is replaced.
    for n in 0..3 {
        home.inject(
            "echo",
            &format!("a{n}"),
            &owner_message(&format!("a{n}"), &format!("a{n}"), &[]),
        );
    }
    core.channels
        .manager
        .update(
            "echo",
            settings(json!({ "echo_sender": "changed" })),
            Some(view.updated_at),
        )
        .await
        .unwrap();
    for n in 0..3 {
        home.inject(
            "echo",
            &format!("b{n}"),
            &owner_message(&format!("b{n}"), &format!("b{n}"), &[]),
        );
    }
    wait_until(|| pid_of(&core, &view).filter(|&pid| pid != first_pid)).await;

    core.turns.wait_for(6).await;
    // Nothing more comes late, and nothing came twice.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let mut texts: Vec<String> = core
        .turns
        .wait_for(6)
        .await
        .into_iter()
        .map(|message| message.text)
        .collect();
    texts.sort();
    assert_eq!(texts, ["a0", "a1", "a2", "b0", "b1", "b2"]);
    core.stop().await;
}

#[tokio::test]
async fn the_web_channel_is_locked_and_the_other_plugins_are_not() {
    let home = Home::serving(&format!("[channel.web]\n{TABLE}"));
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let manager = &core.channels.manager;

    // The import made the web channel an instance; it can't be removed, renamed, or added again.
    assert_eq!(manager.get("web").await.unwrap().plugin, "web");
    assert!(matches!(
        manager.remove("web").await,
        Err(InstanceError::Refused { reason }) if reason.contains("part of Doozers")
    ));
    assert!(matches!(
        manager.rename("web", "site").await,
        Err(InstanceError::Refused { .. })
    ));
    assert!(matches!(
        manager.add("web", "web2", settings(json!({}))).await,
        Err(InstanceError::Invalid { .. })
    ));
    assert!(manager.get("web").await.is_ok());

    // The others are not locked.
    let view = add(&home, &core, "extra", json!({})).await;
    let dir = home.data_dir("extra");
    manager.rename("extra", "renamed").await.unwrap();
    home.track("renamed", view.id);
    // A rename moves nothing, because the files are keyed by the id, and the channel answers to
    // the new name only.
    assert_eq!(home.data_dir("renamed"), dir);
    wait_until(|| pid_of(&core, &view)).await;
    assert!(core.runtime.registry.channel("extra").is_none());
    assert!(core.runtime.registry.channel("renamed").is_some());
    say(&home, "renamed", "after-rename").await;
    manager.remove("renamed").await.unwrap();
    core.stop().await;
}

/// The router's list names each route's channel, and a stored route refers to the instance by id,
/// so a rename has to make the list name the new name, or the channel's messages stop matching its
/// routes.
#[tokio::test]
async fn a_route_to_a_channel_follows_it_through_a_rename() {
    let home = Home::serving(&format!("[channel.web]\n{TABLE}"));
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let manager = &core.channels.manager;
    let view = add(&home, &core, "extra", json!({})).await;

    // A route for the channel, ahead of the catch-all route that the configuration imported.
    let routes = &core.runtime.routes;
    let catch_all = routes.view().await.unwrap()[0].id;
    let spec = RouteSpec {
        channel: "extra".to_owned(),
        kind: String::new(),
        conversation: String::new(),
        agent: "jeeves".to_owned(),
    };
    routes.add(&spec, Some(catch_all)).await.unwrap();
    let names = |name: &str| {
        routes
            .list()
            .get()
            .iter()
            .any(|route| route.channel.as_ref().is_some_and(|c| c.as_str() == name))
    };
    assert!(names("extra"));

    manager.rename("extra", "renamed").await.unwrap();
    home.track("renamed", view.id);
    assert!(names("renamed") && !names("extra"));

    manager.remove("renamed").await.unwrap();
    core.stop().await;
}

#[tokio::test]
async fn the_tables_become_instances_once_and_their_files_move_to_the_id() {
    let home = Home::serving(
        "[channel.echo]\nunsandboxed = true\n\
         config = { echo_sender = \"imported\", token = \"s3cret\" }\n",
    );
    home.install_echo_as("echo");
    // What an earlier release kept under the name.
    let old = home.root.plugin_data_dir(Kind::Channel, "echo").unwrap();
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("history"), "kept").unwrap();

    let core = home.start_core().await;
    let view = core.channels.manager.get("echo").await.unwrap();
    // The plugin's settings are in the row, and its secret is in the secret store.
    assert_eq!(view.settings, json!({ "echo_sender": "imported" }));
    assert_eq!(
        view.secrets_set.iter().collect::<Vec<_>>(),
        ["token"],
        "{view:?}"
    );
    let stored: Vec<String> = core
        .runtime
        .secrets
        .list(None)
        .await
        .unwrap()
        .into_iter()
        .map(|secret| secret.path.to_string())
        .collect();
    assert!(
        stored.contains(&format!("instances/{}/token", view.id)),
        "{stored:?}"
    );
    // The files moved, and the plugin runs in the new directory.
    let new = home.data_dir("echo");
    assert!(new.ends_with(format!("channel/{}", view.id)));
    assert!(!old.exists());
    assert_eq!(fs::read_to_string(new.join("history")).unwrap(), "kept");
    wait_until(|| pid_of(&core, &view)).await;
    assert!(home.pid_file("echo").exists());
    assert!(core.channels.ignored_config.is_empty());
    core.stop().await;

    // The next start doesn't import again, and says the table's `config` is ignored.
    let core = home.start_core().await;
    assert_eq!(core.channels.ignored_config.len(), 1);
    assert_eq!(core.channels.ignored_config[0].name.as_str(), "echo");
    assert_eq!(core.channels.manager.list().await.unwrap().len(), 1);
    core.stop().await;
}

const TABLE_WITH_CONFIG: &str = "[channel.echo]\nunsandboxed = true\n\
     config = { echo_sender = \"imported\", token = \"s3cret\" }\n";

/// Waits until the instance `view` isn't awaiting the import of its settings any more.
async fn wait_imported(core: &Core, view: &InstanceView) {
    for _ in 0..500 {
        if !core
            .runtime
            .store
            .instance_awaiting_import(view.id)
            .await
            .unwrap()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the import of {} never completed", view.name);
}

/// The paths of the secrets the instance `view` has in the secret store.
async fn secrets_of(core: &Core, view: &InstanceView) -> Vec<String> {
    let prefix = format!("instances/{}/", view.id);
    core.runtime
        .secrets
        .list(None)
        .await
        .unwrap()
        .into_iter()
        .map(|secret| secret.path.to_string())
        .filter(|path| path.starts_with(&prefix))
        .collect()
}

/// The instance of a table whose plugin isn't installed at the first start: it exists with no
/// settings and no secrets, and `config` isn't in the database.
async fn awaiting_instance(core: &Core) -> InstanceView {
    let view = core.channels.manager.get("echo").await.unwrap();
    assert_eq!(view.plugin, "echo");
    assert!(view.awaiting_import);
    assert_eq!(view.settings, json!({}));
    assert!(view.secrets_set.is_empty(), "{view:?}");
    assert!(secrets_of(core, &view).await.is_empty());
    assert!(
        core.runtime
            .store
            .instance_awaiting_import(view.id)
            .await
            .unwrap()
    );
    assert!(
        core.runtime
            .registry
            .config()
            .channel_instances
            .contains_key("echo")
    );
    view
}

#[tokio::test]
async fn a_table_whose_plugin_cannot_be_asked_is_supervised_and_imported_when_it_answers() {
    let home = Home::serving(TABLE_WITH_CONFIG);
    // The plugin isn't installed at the first start.
    let core = home.start_core().await;
    let view = awaiting_instance(&core).await;

    // It isn't disabled: it is supervised like any instance, and says what is wrong.
    wait_until(|| {
        let status = core.host.channel_status(view.id)?;
        matches!(
            status.state,
            PluginState::BackingOff { .. } | PluginState::Failed
        )
        .then_some(())
    })
    .await;
    let waiting = core.channels.manager.get("echo").await.unwrap();
    let error = match &waiting.status {
        InstanceStatus::BackingOff { error, .. } | InstanceStatus::Failed(error) => error.clone(),
        other => panic!("{other:?}"),
    };
    assert!(error.contains("doozers-channel-echo"), "{error}");
    assert_eq!(waiting.settings, json!({}));
    assert!(secrets_of(&core, &view).await.is_empty());

    // Once the plugin is installed, the instance's next launch asks it what its settings are:
    // they are imported, with the secret in the secret store, and it runs.
    home.install_echo_as("echo");
    assert!(core.host.restart_channel(view.id));
    wait_until(|| pid_of(&core, &view)).await;
    wait_imported(&core, &view).await;
    let view = core.channels.manager.get("echo").await.unwrap();
    assert_eq!(view.settings, json!({ "echo_sender": "imported" }));
    assert_eq!(view.secrets_set.iter().collect::<Vec<_>>(), ["token"]);
    assert_eq!(
        secrets_of(&core, &view).await,
        [format!("instances/{}/token", view.id)]
    );
    assert!(matches!(view.status, InstanceStatus::Running));
    assert!(!view.awaiting_import);
    core.stop().await;

    // The next start runs it from the database, and `config` is ignored.
    let core = home.start_core().await;
    assert_eq!(core.channels.ignored_config.len(), 1);
    let view = core.channels.manager.get("echo").await.unwrap();
    assert!(matches!(view.status, InstanceStatus::Running));
    wait_until(|| pid_of(&core, &view)).await;
    core.stop().await;
}

#[tokio::test]
async fn restarting_an_instance_that_awaits_its_import_asks_the_plugin_again() {
    let home = Home::serving(TABLE_WITH_CONFIG);
    let core = home.start_core().await;
    let view = awaiting_instance(&core).await;

    // Restarting it with the plugin still missing keeps it supervised, and awaiting.
    let view_after = core.channels.manager.restart("echo").await.unwrap();
    assert!(
        matches!(
            view_after.status,
            InstanceStatus::Starting
                | InstanceStatus::BackingOff { .. }
                | InstanceStatus::Failed(_)
        ),
        "{:?}",
        view_after.status
    );
    assert!(core.host.channel_status(view.id).is_some());
    assert_eq!(view_after.settings, json!({}));

    // With the plugin installed, the restart launches it at once, and its answer imports the
    // settings.
    home.install_echo_as("echo");
    let view = core.channels.manager.restart("echo").await.unwrap();
    wait_until(|| pid_of(&core, &view)).await;
    wait_imported(&core, &view).await;
    let view = core.channels.manager.get("echo").await.unwrap();
    assert_eq!(view.settings, json!({ "echo_sender": "imported" }));
    assert_eq!(view.secrets_set.iter().collect::<Vec<_>>(), ["token"]);
    assert!(matches!(view.status, InstanceStatus::Running));
    core.stop().await;
}

#[tokio::test]
async fn an_admins_restart_of_a_users_channel_by_its_name_leaves_the_global_one_alone() {
    let home = Home::serving(TABLE);
    home.install_echo_as("echo");
    let core = home.start_core().await;
    let alice = UserId::new("alice1").unwrap();
    let new = NewUser {
        id: alice.clone(),
        username: "alice".to_owned(),
        display_name: "Alice".to_owned(),
        role: Role::Member,
        timezone: None,
        default_identity: None,
    };
    core.runtime
        .users
        .create(new, vec![], Timestamp::now())
        .await
        .unwrap();
    let global = core.channels.manager.get("echo").await.unwrap();
    let mine = core
        .channels
        .manager
        .owned_by(&alice)
        .add("echo", "mine", settings(json!({})))
        .await
        .unwrap();
    home.track("alice1:mine", mine.id);
    let global_pid = wait_until(|| pid_of(&core, &global)).await;
    let mine_pid = wait_until(|| pid_of(&core, &mine)).await;
    assert_ne!(global_pid, mine_pid);

    // A request names an instance as the admin's list does, and a user's channel is called
    // `alice1:mine`: that name restarts it, and leaves the global instance alone.
    assert!(core.host.restart(Kind::Channel, "alice1:mine"));
    wait_until(|| pid_of(&core, &mine).filter(|&pid| pid != mine_pid)).await;
    assert_eq!(core.host.channel_status(global.id).unwrap().restarts, 0);
    assert_eq!(pid_of(&core, &global), Some(global_pid));
    // The global instance's name restarts the global instance, and not alice's.
    let mine_pid = pid_of(&core, &mine).unwrap();
    assert!(core.host.restart(Kind::Channel, "echo"));
    wait_until(|| pid_of(&core, &global).filter(|&pid| pid != global_pid)).await;
    assert_eq!(core.host.channel_status(mine.id).unwrap().restarts, 1);
    assert_eq!(pid_of(&core, &mine), Some(mine_pid));
    core.stop().await;
}
