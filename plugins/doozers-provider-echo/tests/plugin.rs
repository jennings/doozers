//! The echo provider plugin launched by the core's plugin host and used through the provider the
//! host registers: what a completion streams, media blobs, failures, cancelling, and a plugin that
//! restarts.

mod support;

use doozers_core::admin::PluginControl as _;
use doozers_core::config::{InstanceName, ModelRef};
use doozers_core::plugin_host::PluginState;
use doozers_core::registry::RegistryError;
use doozers_types::{
    Block, BlockKind, CompletionEvent, Error, Kind, MediaRef, StopReason, Timestamp,
};
use serde_json::json;

use self::support::{Home, complete, lines, request, script, sdk_files, text_of, wait_until};

/// A blob in the core's blob store, as a media reference.
async fn stored(core: &support::Core, bytes: &'static [u8], media_type: &str) -> MediaRef {
    let meta = doozers_store::BlobMeta {
        media_type: media_type.to_owned(),
        name: Some("pic.png".to_owned()),
    };
    core.runtime
        .blobs
        .put(bytes, 1000, meta, Timestamp::now())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_plugin_says_what_its_settings_are_without_an_instance() {
    let home = Home::launched();
    let core = home.start_core().await;
    let info = core
        .host
        .describe_provider_plugin(&home.table("echo"))
        .await
        .unwrap();
    let keys: Vec<String> = info
        .instance_fields
        .unwrap()
        .into_iter()
        .map(|field| field.key)
        .collect();
    assert_eq!(keys, ["models", "media_types", "token"]);
    // Asking again answers from the cache, and nothing of the probe is left behind.
    assert!(core.host.last_described_provider_plugin("echo").is_some());
    assert!(!home.data_dir("probe-echo").exists());
    core.stop().await;
}

#[tokio::test]
async fn a_launched_provider_lists_its_models_and_streams_an_echo() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(
            &home,
            "echo",
            "echo",
            None,
            json!({"models": ["m1", "m2"], "media_types": ["image/png"]}),
            &[],
        )
        .await;
    let provider = core.provider("echo").await;
    let models = provider.list_models().await.unwrap();
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["m1", "m2"]
    );
    assert!(models[0].accepts("image/png") && !models[0].accepts("text/plain"));
    assert!(models[0].reasoning);
    assert_eq!(models[0].context_window, Some(8192));

    let events = complete(provider.as_ref(), request("m2", "hello there"))
        .await
        .unwrap();
    // One block in two deltas, the whole block at its end, usage, and the stop.
    let deltas: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            CompletionEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas.len(), 2);
    assert_eq!(deltas.concat(), "echo: hello there");
    assert_eq!(text_of(&events), "echo: hello there");
    assert!(matches!(
        events.last(),
        Some(CompletionEvent::Stop(StopReason::EndTurn))
    ));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CompletionEvent::Usage(u) if u.input_tokens == 10))
    );

    // What the plugin saw, and how the completion ended.
    let data = home.data_dir(row.id);
    let requests = lines(&data, "requests.jsonl");
    assert_eq!(requests[0]["model"], "m2");
    assert_eq!(requests[0]["system"][0]["text"], "be brief");
    assert_eq!(
        requests[0]["messages"][0]["blocks"][0]["text"],
        "hello there"
    );
    wait_until(|| (lines(&data, "completions.jsonl").len() == 1).then_some(())).await;
    assert_eq!(lines(&data, "completions.jsonl")[0]["ended"], "done");

    // A model the instance doesn't serve is the request's fault.
    let error = provider
        .complete(request("nope", "hi"))
        .await
        .err()
        .expect("an error");
    assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
    core.stop().await;
}

#[tokio::test]
async fn a_tool_use_streams_its_input_and_the_result_comes_back_in_the_next_request() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(&home, "echo", "echo", None, json!({}), &[])
        .await;
    let provider = core.provider("echo").await;
    let data = home.data_dir(row.id);
    script(
        &data,
        "1",
        &json!({"blocks": [
            {"type": "text", "text": "Checking."},
            {"type": "tool_use", "id": "t1", "name": "met__weather", "input": {"city": "Oslo"}},
        ]}),
    );
    let events = complete(provider.as_ref(), request("echo-1", "weather?"))
        .await
        .unwrap();
    let starts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CompletionEvent::BlockStart { index, kind, tool } => {
                Some((*index, *kind, tool.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        [
            (0, BlockKind::Text, None),
            (
                1,
                BlockKind::ToolUse,
                Some(("t1".to_owned(), "met__weather".to_owned()))
            ),
        ]
    );
    let input: String = events
        .iter()
        .filter_map(|event| match event {
            CompletionEvent::ToolInputDelta { partial_json, .. } => Some(partial_json.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(input, r#"{"city":"Oslo"}"#);
    // The stored block is the complete one, whatever the deltas were.
    assert!(events.iter().any(|event| matches!(
        event,
        CompletionEvent::BlockStop { block: Block::ToolUse { input, .. }, .. }
            if *input == json!({"city": "Oslo"})
    )));
    assert!(matches!(
        events.last(),
        Some(CompletionEvent::Stop(StopReason::ToolUse))
    ));

    // The next request carries the call and its result back.
    let mut next = request("echo-1", "weather?");
    next.messages.push(doozers_types::Message {
        role: doozers_types::Role::Assistant,
        content: vec![Block::ToolUse {
            id: "t1".into(),
            name: "met__weather".into(),
            input: json!({"city": "Oslo"}),
        }],
        meta: doozers_types::MessageMeta::new(Timestamp::now()),
    });
    next.messages.push(doozers_types::Message {
        role: doozers_types::Role::User,
        content: vec![Block::ToolResult {
            tool_use_id: "t1".into(),
            content: vec![Block::text("drizzle")],
            is_error: false,
        }],
        meta: doozers_types::MessageMeta::new(Timestamp::now()),
    });
    next.tools.push(doozers_types::ToolSpec {
        name: "met__weather".into(),
        description: "Weather.".into(),
        input_schema: json!({"type": "object"}),
    });
    complete(provider.as_ref(), next).await.unwrap();
    let requests = lines(&data, "requests.jsonl");
    assert_eq!(requests[1]["tools"], json!(["met__weather"]));
    let result = &requests[1]["messages"][2]["blocks"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["content"][0]["text"], "drizzle");
    core.stop().await;
}

#[tokio::test]
async fn media_blobs_reach_the_plugin_and_are_gone_when_the_call_ends() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(&home, "echo", "echo", None, json!({}), &[])
        .await;
    let provider = core.provider("echo").await;
    let image = stored(&core, b"png-bytes", "image/png").await;
    let mut request = request("echo-1", "look");
    request.messages[0]
        .content
        .push(Block::Image { media: image });
    let events = complete(provider.as_ref(), request).await.unwrap();
    // The plugin read the bytes the core uploaded.
    assert_eq!(
        text_of(&events),
        "echo: look\n[image/png, 9 bytes: png-bytes]"
    );
    let data = home.data_dir(row.id);
    let recorded = &lines(&data, "requests.jsonl")[0]["messages"][0]["blocks"][1];
    assert_eq!(recorded["type"], "image");
    assert_eq!(recorded["text"], "png-bytes");
    // The SDK deletes the core's blobs once the call has ended.
    wait_until(|| sdk_files(&data, "outbound").is_empty().then_some(())).await;
    core.stop().await;
}

#[tokio::test]
async fn failures_keep_their_meaning_and_never_show_the_instances_secret() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(
            &home,
            "echo",
            "echo",
            None,
            json!({"token": "sk-hunter2"}),
            &["token"],
        )
        .await;
    let provider = core.provider("echo").await;
    let data = home.data_dir(row.id);

    // Rate limited: a retryable error, with the secret scrubbed.
    script(
        &data,
        "1",
        &json!({"fail": {"kind": "unavailable", "message": "busy, key sk-hunter2"}}),
    );
    let error = provider
        .complete(request("echo-1", "hi"))
        .await
        .err()
        .expect("an error");
    assert!(error.is_retryable(), "{error:?}");
    let text = error.to_string();
    assert!(
        text.contains("busy") && !text.contains("sk-hunter2"),
        "{text}"
    );

    // A refused key is the plugin's own failure: not retried.
    script(
        &data,
        "2",
        &json!({"fail": {"kind": "other", "message": "the key is refused"}}),
    );
    let error = provider
        .complete(request("echo-1", "hi"))
        .await
        .err()
        .expect("an error");
    assert!(!error.is_retryable(), "{error:?}");
    assert!(error.to_string().contains("the key is refused"), "{error}");

    script(
        &data,
        "3",
        &json!({"fail": {"kind": "invalid", "message": "bad request"}}),
    );
    let error = provider
        .complete(request("echo-1", "hi"))
        .await
        .err()
        .expect("an error");
    assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");

    // A failure after the stream has begun ends the stream, and the plugin can still be used.
    script(
        &data,
        "4",
        &json!({"fail": {"kind": "unavailable", "message": "cut off", "after_text": "par"}}),
    );
    let mut stream = provider.complete(request("echo-1", "hi")).await.unwrap();
    use futures::StreamExt as _;
    let mut seen = Vec::new();
    while let Some(item) = stream.next().await {
        seen.push(item);
    }
    assert!(
        matches!(seen[1], Ok(CompletionEvent::TextDelta { .. })),
        "{seen:?}"
    );
    assert!(
        matches!(seen.last(), Some(Err(e)) if e.is_retryable()),
        "{seen:?}"
    );
    let events = complete(provider.as_ref(), request("echo-1", "again"))
        .await
        .unwrap();
    assert_eq!(text_of(&events), "echo: again");
    core.stop().await;
}

#[tokio::test]
async fn dropping_a_completion_cancels_it_in_the_plugin() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(&home, "echo", "echo", None, json!({}), &[])
        .await;
    let provider = core.provider("echo").await;
    let data = home.data_dir(row.id);
    script(&data, "1", &json!({"hang": true}));
    let mut stream = provider.complete(request("echo-1", "hi")).await.unwrap();
    use futures::StreamExt as _;
    assert!(matches!(
        stream.next().await,
        Some(Ok(CompletionEvent::BlockStart { .. }))
    ));
    drop(stream);
    wait_until(|| (!lines(&data, "completions.jsonl").is_empty()).then_some(())).await;
    assert_eq!(lines(&data, "completions.jsonl")[0]["ended"], "dropped");
    core.stop().await;
}

#[tokio::test]
async fn settings_the_plugin_refuses_fail_the_launch_with_the_reason() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(
            &home,
            "echo",
            "echo",
            None,
            json!({"models": "not-a-list"}),
            &[],
        )
        .await;
    let status = wait_until(|| {
        core.host
            .provider_status(row.id)
            .filter(|status| status.state == PluginState::Failed)
    })
    .await;
    let error = status.last_error.unwrap();
    assert!(error.contains("models"), "{error}");
    // Nothing is registered for it, and the registry says so.
    let model: ModelRef = "echo/echo-1".parse().unwrap();
    assert!(matches!(
        core.runtime.registry.resolve_model(None, &model),
        Err(RegistryError::UnknownProvider(_))
    ));
    core.stop().await;
}

#[tokio::test]
async fn a_plugin_that_dies_is_withdrawn_with_a_reason_and_comes_back() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(&home, "echo", "echo", None, json!({}), &[])
        .await;
    let first = core.provider("echo").await;
    let status = core.host.provider_status(row.id).unwrap();
    let PluginState::Running { pid: Some(pid), .. } = status.state else {
        panic!("not running: {status:?}");
    };
    assert!(
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    // The provider is withdrawn with the reason, so a turn on it says why it fails.
    let model: ModelRef = "echo/echo-1".parse().unwrap();
    wait_until(|| {
        matches!(
            core.runtime.registry.resolve_model(None, &model),
            Err(RegistryError::ProviderDisabled { .. })
        )
        .then_some(())
    })
    .await;
    // A completion that held the old provider fails as retryable.
    let error = first
        .complete(request("echo-1", "hi"))
        .await
        .err()
        .expect("an error");
    assert!(error.is_retryable(), "{error:?}");
    // The supervisor relaunches it, and it serves again.
    let second = core.provider("echo").await;
    let events = complete(second.as_ref(), request("echo-1", "back"))
        .await
        .unwrap();
    assert_eq!(text_of(&events), "echo: back");
    assert_eq!(core.host.provider_status(row.id).unwrap().restarts, 1);
    core.stop().await;
}

#[tokio::test]
async fn a_restart_request_replaces_the_provider_and_removing_it_stops_the_plugin() {
    let home = Home::launched();
    let core = home.start_core().await;
    let row = core
        .start_provider(&home, "echo", "echo", None, json!({}), &[])
        .await;
    core.provider("echo").await;
    let before = core.host.provider_status(row.id).unwrap();
    assert!(core.host.restart(Kind::Provider, "echo"));
    wait_until(|| {
        let status = core.host.provider_status(row.id)?;
        (status.restarts == 1 && status.state != before.state).then_some(())
    })
    .await;
    assert_eq!(core.host.statuses().len(), 1);
    assert_eq!(core.host.statuses()[0].kind, Kind::Provider);
    assert_eq!(
        core.host.statuses()[0].instance,
        InstanceName::new("echo").unwrap()
    );

    core.host.remove_provider(row.id, false).await;
    assert!(core.host.provider_status(row.id).is_none());
    let pid_file = home
        .root
        .pid_file(Kind::Provider, &row.id.to_string())
        .unwrap();
    assert!(!pid_file.exists());
    core.stop().await;
}

#[tokio::test]
async fn a_restart_request_by_name_restarts_the_global_instance_and_not_a_users_of_that_name() {
    let home = Home::launched();
    let core = home.start_core().await;
    let alice = doozers_types::UserId::try_from("alice".to_owned()).unwrap();
    let global = core
        .start_provider(&home, "echo", "home", None, json!({}), &[])
        .await;
    let mine = core
        .start_provider(&home, "echo", "home", Some(&alice), json!({}), &[])
        .await;
    let pid_of = |id| match core.host.provider_status(id)?.state {
        PluginState::Running { pid, .. } => pid,
        _ => None,
    };
    let (global_pid, mine_pid) = wait_until(|| Some((pid_of(global.id)?, pid_of(mine.id)?))).await;
    assert_ne!(global_pid, mine_pid);

    assert!(core.host.restart(Kind::Provider, "home"));
    wait_until(|| (pid_of(global.id)? != global_pid).then_some(())).await;
    // Time for a restart of the other one to show, which it must not.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(core.host.provider_status(global.id).unwrap().restarts, 1);
    assert_eq!(core.host.provider_status(mine.id).unwrap().restarts, 0);
    assert_eq!(pid_of(mine.id), Some(mine_pid));
    // Only a user's instance has this name: there is nothing to restart by it.
    core.host.remove_provider(global.id, false).await;
    assert!(!core.host.restart(Kind::Provider, "home"));
    assert_eq!(pid_of(mine.id), Some(mine_pid));
    core.stop().await;
}

#[tokio::test]
async fn an_admins_restart_of_a_users_instance_leaves_the_global_one_alone_and_lists_it_as_owned() {
    let home = Home::launched();
    let core = home.start_core().await;
    let alice = doozers_types::UserId::try_from("alice".to_owned()).unwrap();
    let global = core
        .start_provider(&home, "echo", "home", None, json!({}), &[])
        .await;
    let mine = core
        .start_provider(&home, "echo", "home", Some(&alice), json!({}), &[])
        .await;
    let pid_of = |id| match core.host.provider_status(id)?.state {
        PluginState::Running { pid, .. } => pid,
        _ => None,
    };
    let (global_pid, mine_pid) = wait_until(|| Some((pid_of(global.id)?, pid_of(mine.id)?))).await;

    // The admin's list shows the user's instance under its owner's name, which is what the
    // admin's restart button sends. The list hides what a user's instance said when it failed.
    let listed: Vec<_> = core
        .host
        .plugins()
        .into_iter()
        .map(|runtime| (runtime.instance.to_string(), runtime.instance.is_owned()))
        .collect();
    assert!(listed.contains(&("home".to_owned(), false)), "{listed:?}");
    assert!(
        listed.contains(&("alice:home".to_owned(), true)),
        "{listed:?}"
    );

    assert!(core.host.restart(Kind::Provider, "alice:home"));
    wait_until(|| (pid_of(mine.id)? != mine_pid).then_some(())).await;
    // Time for a restart of the other one to show, which it must not.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(core.host.provider_status(mine.id).unwrap().restarts, 1);
    assert_eq!(core.host.provider_status(global.id).unwrap().restarts, 0);
    assert_eq!(pid_of(global.id), Some(global_pid));
    core.stop().await;
}
