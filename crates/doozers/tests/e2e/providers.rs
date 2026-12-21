//! An agent whose model is an instance of a provider plugin: the instance is stored in the
//! database, `doozers serve` starts it once its plugin host exists, and a turn runs through the
//! echo provider plugin (`plugins/doozers-provider-echo`), which answers `echo: <the message>`.

use std::fs;

use serde_json::json;

use crate::harness::{Daemon, Home, PROVIDER_INSTANCE, wait_until};
use crate::provider::FakeProvider;

#[test]
fn a_message_is_answered_by_an_instance_of_a_provider_plugin_across_restarts() {
    // The built-in fake provider is configured but never asked: the agent's model is the plugin's.
    let provider = FakeProvider::start();
    let home = Home::with_provider_plugin(&provider, "");
    home.add_provider_instance(PROVIDER_INSTANCE, "echo", &json!({"models": ["echo-1"]}));
    let daemon = Daemon::start(&home);

    home.say("Good morning");
    let reply = home.wait_sent("Good morning");
    let text = reply["message"]["markdown"].as_str().unwrap();
    assert!(text.starts_with("echo: "), "{text}");

    // The plugin saw the request, with the agent's system prompt, on the data directory the core
    // keeps for the instance.
    let requests = wait_until("the plugin's request record", || {
        let text =
            fs::read_to_string(home.provider_dir(PROVIDER_INSTANCE).join("requests.jsonl")).ok()?;
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map_while(|line| serde_json::from_str(line).ok())
            .collect();
        (!lines.is_empty()).then_some(lines)
    });
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "echo-1");
    let log = daemon.stop();
    assert!(!log.contains("instance disabled"), "{log}");

    // The instance is started again by the next start, which has the same wait for the plugin
    // host, and the conversation goes on.
    let sent = home.sent().len();
    let daemon = Daemon::start(&home);
    home.say("And again");
    let reply = home.wait_sent_after(sent, "And again");
    assert!(
        reply["message"]["markdown"]
            .as_str()
            .unwrap()
            .starts_with("echo: "),
        "{reply}"
    );
    let log = daemon.stop();
    assert!(!log.contains("instance disabled"), "{log}");
    provider.assert_no_surprises();
}
