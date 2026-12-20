//! The echo provider plugin as a remote plugin (PLAN section 7.6) of a running core: the binary
//! runs on its own (`serve --listen 127.0.0.1:0`), the core opens one connection for each instance
//! of it, and the plugin keeps each instance's state under the key the core gave it.

mod support;

use doozers_core::config::{InstanceName, ModelRef};
use doozers_plugin_sdk::instance_data_dir;
use doozers_types::{Block, Timestamp};
use serde_json::json;

use self::support::{Core, Home, Remote, complete, lines, request, script, text_of, wait_until};

/// A home whose provider plugin `remote` is the running `remote`, and a core on it.
async fn remote_home(remote: &Remote) -> (Home, Core) {
    let home = Home::new(&format!(
        "[provider.remote]\ncomponent = \"echo\"\naddress = \"http://{}\"\n",
        remote.addr
    ));
    let core = home.start_core().await;
    (home, core)
}

#[tokio::test]
async fn a_remote_provider_streams_and_keeps_its_state_under_the_instance_key() {
    let server = tempfile::tempdir().unwrap();
    let remote = Remote::start(server.path()).await;
    let (home, core) = remote_home(&remote).await;
    let row = core
        .start_provider(
            &home,
            "remote",
            "remote",
            None,
            json!({"models": ["r1"]}),
            &[],
        )
        .await;
    let model: ModelRef = "remote/r1".parse().unwrap();
    let provider = wait_until(|| core.runtime.registry.resolve_model(None, &model).ok())
        .await
        .provider;
    let models = provider.list_models().await.unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "r1");

    // The core's blob is uploaded to the plugin over the connection, and read there.
    let meta = doozers_store::BlobMeta {
        media_type: "image/png".to_owned(),
        name: None,
    };
    let image = core
        .runtime
        .blobs
        .put(&b"remote-bytes"[..], 1000, meta, Timestamp::now())
        .await
        .unwrap();
    let mut request = request("r1", "look");
    request.messages[0]
        .content
        .push(Block::Image { media: image });
    let events = complete(provider.as_ref(), request).await.unwrap();
    assert_eq!(
        text_of(&events),
        "echo: look\n[image/png, 12 bytes: remote-bytes]"
    );

    // The plugin's files for the instance are under the key the core gave the row, not under its
    // name or its id.
    let state = instance_data_dir(server.path(), &row.key);
    assert_eq!(lines(&state, "requests.jsonl").len(), 1);
    wait_until(|| (lines(&state, "completions.jsonl").len() == 1).then_some(())).await;

    // A script the operator's side drops in is taken by the next completion.
    script(
        &state,
        "1",
        &json!({"blocks": [{"type": "text", "text": "scripted"}]}),
    );
    let events = complete(provider.as_ref(), support::request("r1", "hi"))
        .await
        .unwrap();
    assert_eq!(text_of(&events), "scripted");

    // Removing the instance for good tells the plugin to delete what it keeps for it.
    core.host.remove_provider(row.id, true).await;
    wait_until(|| (!state.exists()).then_some(())).await;
    core.stop().await;
}

#[tokio::test]
async fn each_instance_of_a_remote_plugin_has_its_own_connection_and_settings() {
    let server = tempfile::tempdir().unwrap();
    let remote = Remote::start(server.path()).await;
    let (home, core) = remote_home(&remote).await;
    let alice = doozers_types::UserId::try_from("alice".to_owned()).unwrap();
    let global = core
        .start_provider(
            &home,
            "remote",
            "echo",
            None,
            json!({"models": ["g1"]}),
            &[],
        )
        .await;
    // A user's instance with the same name is another instance, with another key and its own
    // state, though it is the same plugin server.
    let owned = core
        .start_provider(
            &home,
            "remote",
            "echo",
            Some(&alice),
            json!({"models": ["u1"]}),
            &[],
        )
        .await;
    assert_ne!(global.key, owned.key);

    let model: ModelRef = "echo/g1".parse().unwrap();
    let g = wait_until(|| core.runtime.registry.resolve_model(None, &model).ok())
        .await
        .provider;
    let user_model: ModelRef = "my:echo/u1".parse().unwrap();
    let u = wait_until(|| {
        core.runtime
            .registry
            .resolve_model(Some(&alice), &user_model)
            .ok()
    })
    .await
    .provider;
    assert_eq!(g.list_models().await.unwrap()[0].id, "g1");
    assert_eq!(u.list_models().await.unwrap()[0].id, "u1");

    complete(g.as_ref(), request("g1", "one")).await.unwrap();
    complete(u.as_ref(), request("u1", "two")).await.unwrap();
    let g_state = instance_data_dir(server.path(), &global.key);
    let u_state = instance_data_dir(server.path(), &owned.key);
    assert_eq!(
        lines(&g_state, "requests.jsonl")[0]["messages"][0]["blocks"][0]["text"],
        "one"
    );
    assert_eq!(
        lines(&u_state, "requests.jsonl")[0]["messages"][0]["blocks"][0]["text"],
        "two"
    );
    // Each is supervised under its own id, and logs under its own label.
    assert_eq!(core.host.statuses().len(), 2);
    assert!(core.host.provider_status(global.id).is_some());
    assert!(core.host.provider_status(owned.id).is_some());
    let names: Vec<InstanceName> = core
        .host
        .statuses()
        .into_iter()
        .map(|s| s.instance)
        .collect();
    // A user's instance is called `<owner>:<name>`, as a user's channel is.
    let echo = InstanceName::new("echo").unwrap();
    let alices = InstanceName::from_key("alice:echo").unwrap();
    assert_eq!(names, [echo, alices]);
    core.stop().await;
}

#[tokio::test]
async fn an_instance_that_was_stopped_is_told_to_forget_when_it_is_removed() {
    let server = tempfile::tempdir().unwrap();
    let remote = Remote::start(server.path()).await;
    let (home, core) = remote_home(&remote).await;
    let row = core
        .start_provider(
            &home,
            "remote",
            "kept",
            None,
            json!({"models": ["k1"]}),
            &[],
        )
        .await;
    let model: ModelRef = "kept/k1".parse().unwrap();
    let provider = wait_until(|| core.runtime.registry.resolve_model(None, &model).ok())
        .await
        .provider;
    complete(provider.as_ref(), request("k1", "hi"))
        .await
        .unwrap();
    let state = instance_data_dir(server.path(), &row.key);
    assert!(state.is_dir());

    // Stopped without `forget`, as a disabled owner's instance is: the plugin keeps its state,
    // and nothing supervised is left to tell it anything.
    core.host.remove_provider(row.id, false).await;
    assert!(core.host.provider_status(row.id).is_none());
    assert!(state.is_dir());

    // Removing it connects once more, to tell the plugin to delete what it keeps.
    core.host
        .forget_provider(
            row.id,
            row.key,
            Core::label_of(&row),
            &home.table(&row.plugin),
            &Core::settings_of(&home, &row, &[]),
        )
        .await;
    wait_until(|| (!state.exists()).then_some(())).await;
    core.stop().await;
}
