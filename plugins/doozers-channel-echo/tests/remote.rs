//! The echo plugin as a remote plugin (PLAN section 7.6) of a running core: the binary runs on
//! its own (`serve --listen 127.0.0.1:...`), and the core connects to it with a bearer token, OAuth
//! client credentials from a fake token endpoint, or TLS with a test certificate authority. A
//! wrong token, a refused token request, or an untrusted certificate leaves it backing off; an
//! unreachable plugin is retried until it comes up, and again after it goes away; stopping the
//! core only disconnects, which ends the plugin's channel for it; a restart closes the old
//! connection for good, even though its channel object is still referenced; and one plugin serves
//! several instances, a connection and a channel each.

mod support;

use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use doozers_core::admin::PluginControl as _;
use doozers_core::config::Kind;
use doozers_core::instances::{InstanceView, Settings};
use doozers_core::plugin_host::PluginState;
use doozers_core::plugins::{AuthMethod, ConnectionUpdate};
use doozers_plugin_sdk::doozers_types::{ConversationId, NativeId, OutboundMessage, SendTarget};
use doozers_plugin_sdk::tls::rustls::RootCertStore;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

use self::support::{Core, ECHO, Home, WAIT, owner_message, wait_until};

/// The echo binary running as a remote plugin.
struct Remote {
    child: Child,
    addr: SocketAddr,
}

impl Remote {
    /// Starts it listening on `listen` with data directory `data`, accepting `token` (any call
    /// without one), serving TLS with `tls`'s certificate if given.
    async fn start(listen: &str, data: &Path, token: Option<&str>, tls: Option<&Pki>) -> Self {
        let mut command = Command::new(ECHO);
        command
            .args(["serve", "--listen", listen, "--data"])
            .arg(data)
            .env_remove("DOOZERS_CHANNEL_ECHO_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match token {
            Some(token) => command.env("DOOZERS_CHANNEL_ECHO_TOKEN", token),
            None => command.arg("--no-auth"),
        };
        if let Some(pki) = tls {
            command
                .arg("--tls-cert")
                .arg(pki.dir.path().join("chain.pem"))
                .arg("--tls-key")
                .arg(pki.dir.path().join("key.pem"));
        }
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

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    async fn kill(mut self) {
        self.child.kill().await.unwrap();
    }
}

/// A test certificate authority and a certificate for `localhost` it issued, as PEM files.
struct Pki {
    dir: tempfile::TempDir,
    roots: RootCertStore,
}

impl Pki {
    fn new() -> Self {
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("chain.pem"),
            format!("{}{}", cert.pem(), ca.pem()),
        )
        .unwrap();
        std::fs::write(dir.path().join("key.pem"), key.serialize_pem()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        Self { dir, roots }
    }
}

/// A fake OAuth token endpoint on `127.0.0.1` answering every request with `status` and the JSON
/// `body`. Returns its URL and the `authorization` header of each request.
async fn token_endpoint(
    status: &'static str,
    body: &'static str,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let (url, seen, _) = switching_token_endpoint((status, body), (status, body)).await;
    (url, seen)
}

/// A token endpoint that answers with `good` until the returned flag is set, and with `bad` after.
async fn switching_token_endpoint(
    good: (&'static str, &'static str),
    bad: (&'static str, &'static str),
) -> (String, Arc<Mutex<Vec<String>>>, Arc<AtomicBool>) {
    let refusing = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&refusing);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let requests = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let requests = Arc::clone(&requests);
            let (status, body) = if flag.load(Ordering::SeqCst) {
                bad
            } else {
                good
            };
            tokio::spawn(async move {
                // Read the head and the body (`content-length`), then answer and close.
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                let head = loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0, "the request ended early");
                    request.extend_from_slice(&buf[..n]);
                    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&request[..end]).into_owned();
                    let length: usize =
                        header(&head, "content-length").map_or(0, |value| value.parse().unwrap());
                    if request.len() >= end + 4 + length {
                        break head;
                    }
                };
                requests
                    .lock()
                    .unwrap()
                    .push(header(&head, "authorization").unwrap_or_default());
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            });
        }
    });
    (url, seen, refusing)
}

/// The value of header `name` in an HTTP/1.1 request head.
fn header(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// The table of the remote echo plugin at `url`, whose test files are in `files`, followed by
/// `extra` lines.
fn table(url: &str, files: &Path, extra: &str) -> String {
    format!(
        "[channel.echo]\naddress = \"{url}\"\nconfig = {{ files = \"{}\" }}\n{extra}",
        files.display()
    )
}

/// The echo instance's state.
fn state(core: &Core) -> PluginState {
    core.host.status("echo").unwrap().state
}

fn last_error(core: &Core) -> String {
    core.host
        .status("echo")
        .unwrap()
        .last_error
        .unwrap_or_default()
}

/// Waits until the echo instance is running.
async fn running(core: &Core) {
    wait_until(|| {
        let status = core.host.status("echo")?;
        matches!(status.state, PluginState::Running { .. }).then_some(())
    })
    .await;
}

/// Waits until the echo instance is backing off after a failure, and returns the failure.
async fn backing_off(core: &Core) -> String {
    wait_until(|| {
        let status = core.host.status("echo")?;
        matches!(status.state, PluginState::BackingOff { .. })
            .then(|| status.last_error.unwrap_or_default())
    })
    .await
}

/// Sends a message through the plugin and waits for the turn (the `count`th of this core) and
/// its reply.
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

/// How many connections of the plugin whose data directory is `data` have a channel's state now.
fn connections(data: &Path) -> usize {
    std::fs::read_dir(data.join("connections")).map_or(0, Iterator::count)
}

#[tokio::test]
async fn a_remote_plugin_carries_messages_and_a_stopping_core_only_disconnects() {
    let mut home = Home::serving("");
    let data = home.remote_data_dir("echo");
    let mut plugin = Remote::start("127.0.0.1:0", &data, Some("s3cret-token"), None).await;
    home.add_channels(&table(
        &format!("http://{}", plugin.addr),
        &data,
        "auth = { bearer = { env = \"ECHO_TOKEN\" } }",
    ));
    home.set_env("ECHO_TOKEN", "s3cret-token");

    let core = home.start_core().await;
    let status = core.host.status("echo").unwrap();
    assert!(
        matches!(status.state, PluginState::Running { pid: None, .. }),
        "{status:?}"
    );
    assert_eq!(status.binary, None);
    assert_eq!(status.describe.unwrap().version, env!("CARGO_PKG_VERSION"));
    round_trip(&home, &core, "first", 1).await;

    // Stopping the core disconnects; the plugin keeps running, and the connection's channel and
    // data directory are gone with it.
    assert_eq!(connections(&data), 1);
    core.stop().await;
    assert!(plugin.alive());
    wait_until(|| (connections(&data) == 0).then_some(())).await;

    // A message that arrives while no core is connected waits for the next connection: the
    // plugin has no channel to read it.
    home.inject("echo", "between", &owner_message("between", "between", &[]));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(data.join("inject/between.json").exists());

    // The next core connects (configuring a channel again) and gets it.
    let core = home.start_core().await;
    assert!(matches!(state(&core), PluginState::Running { .. }));
    let messages = core.turns.wait_for(1).await;
    assert_eq!(messages[0].text, "between");
    round_trip(&home, &core, "second", 2).await;
    core.stop().await;
    assert!(plugin.alive());
    plugin.kill().await;
}

#[tokio::test]
async fn a_restart_closes_the_old_connection_for_good() {
    let home = Home::serving("");
    let data = home.remote_data_dir("echo");
    let plugin = Remote::start("127.0.0.1:0", &data, None, None).await;
    home.add_channels(&table(&format!("http://{}", plugin.addr), &data, ""));
    let core = home.start_core().await;
    round_trip(&home, &core, "before", 1).await;

    // Someone (a session, the outbox) still holds the first connection's channel.
    let old = core.runtime.registry.channel("echo").unwrap();
    assert!(core.host.restart(Kind::Channel, "echo"));
    wait_until(|| {
        let current = core.runtime.registry.channel("echo")?;
        (!Arc::ptr_eq(&current, &old) && matches!(state(&core), PluginState::Running { .. }))
            .then_some(())
    })
    .await;

    // Calls through it fail: its connection is closed, not just abandoned.
    let stale = OutboundMessage {
        target: SendTarget::Conversation(ConversationId::new("c1").unwrap()),
        markdown: "stale".into(),
        attachments: Vec::new(),
        reply_to: None,
    };
    assert!(old.send(stale).await.is_err());
    assert!(old.events().await.is_err());
    assert!(
        !home
            .lines("echo", "sent.jsonl")
            .iter()
            .any(|line| line["message"]["markdown"] == "stale")
    );

    // The new connection carries the traffic.
    round_trip(&home, &core, "after", 2).await;
    core.stop().await;
    plugin.kill().await;
}

#[tokio::test]
async fn a_wrong_bearer_token_is_refused_and_retried() {
    let mut home = Home::serving("");
    let data = home.remote_data_dir("echo");
    let plugin = Remote::start("127.0.0.1:0", &data, Some("right"), None).await;
    home.add_channels(&table(
        &format!("http://{}", plugin.addr),
        &data,
        "auth = { bearer = { env = \"ECHO_TOKEN\" } }",
    ));
    home.set_env("ECHO_TOKEN", "right");
    // The first start imports the channel and connects. The plugin's answer imports its settings,
    // and Doozers remembers it.
    let core = home.start_core().await;
    running(&core).await;
    // The token is changed in the web UI to one the plugin refuses.
    core.runtime
        .plugins
        .set(Kind::Channel, "echo", bearer("wrong-token"), None)
        .await
        .unwrap();
    backing_off(&core).await;
    core.stop().await;

    // The next start knows the plugin's settings without asking, so it starts the instance and
    // the plugin's refusal leaves it backing off.
    let core = home.start_core().await;
    let error = backing_off(&core).await;
    assert!(
        error.starts_with("Describe failed: Unauthenticated"),
        "{error}"
    );
    assert!(!error.contains("wrong-token"), "{error}");
    assert!(core.runtime.registry.channel("echo").is_none());
    core.stop().await;
    plugin.kill().await;
}

/// A bearer token as the form would post it.
fn bearer(token: &str) -> ConnectionUpdate {
    ConnectionUpdate {
        bearer_token: Some(token.to_owned()),
        ..ConnectionUpdate::new(AuthMethod::Bearer)
    }
}

#[tokio::test]
async fn a_plugin_with_no_credentials_stays_unconnected_and_a_credential_change_reconnects_it() {
    // The first start imports the `auth` of the tables there are, which are none.
    let home = Home::serving("");
    home.start_core().await.stop().await;

    // A remote plugin added since has no credentials, and `auth` in its table is ignored.
    let data = home.remote_data_dir("echo");
    let mut plugin = Remote::start("127.0.0.1:0", &data, Some("right"), None).await;
    home.add_channels(&table(
        &format!("http://{}", plugin.addr),
        &data,
        "auth = { bearer = \"right\" }",
    ));
    let core = home.start_core_without_credentials().await;
    let keys: Vec<String> = core
        .runtime
        .plugins
        .ignored_auth()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert!(
        keys[0].starts_with("doozers.toml: channel.echo.auth is ignored"),
        "{keys:?}"
    );

    // It isn't connected, whatever the file says, and it has no instance: the first start
    // imported the channels there were, which are none, and an admin adds an instance on the
    // Channels page. Doozers can't ask a plugin with no credentials what its settings are, so the
    // page says why it can't build the form.
    let manager = &core.channels.manager;
    manager.refresh("echo").await;
    let reason = manager.fields("echo").unwrap_err();
    assert!(reason.contains("needs connection credentials"), "{reason}");
    assert!(reason.contains("Admin → Plugins"), "{reason}");
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(core.host.status("echo").is_none());
    assert!(core.runtime.registry.channel("echo").is_none());

    // Setting the credentials lets Doozers ask, and an instance added then connects at once.
    let plugins = &core.runtime.plugins;
    plugins
        .set(Kind::Channel, "echo", bearer("right"), None)
        .await
        .unwrap();
    // The change makes the host forget that asking failed; until it has, the answer is the old one.
    let waited = std::time::Instant::now();
    loop {
        manager.refresh("echo").await;
        if manager.fields("echo").is_ok() {
            break;
        }
        assert!(waited.elapsed() < WAIT, "{:?}", manager.fields("echo"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    manager
        .add(
            "echo",
            "echo",
            Settings {
                values: serde_json::json!({ "files": data }),
                ..Settings::default()
            },
        )
        .await
        .unwrap();
    running(&core).await;
    round_trip(&home, &core, "connected", 1).await;

    // A change reconnects with the new credentials: a wrong token is refused...
    plugins
        .set(Kind::Channel, "echo", bearer("wrong"), None)
        .await
        .unwrap();
    let error = backing_off(&core).await;
    assert!(
        error.starts_with("Describe failed: Unauthenticated"),
        "{error}"
    );
    assert!(!error.contains("wrong"), "{error}");

    // ... and the right one connects again, without waiting for the backoff.
    plugins
        .set(Kind::Channel, "echo", bearer("right"), None)
        .await
        .unwrap();
    running(&core).await;
    round_trip(&home, &core, "reconnected", 2).await;
    assert!(plugin.alive());
    core.stop().await;
    plugin.kill().await;
}

#[tokio::test]
async fn an_unreachable_plugin_is_retried_until_it_comes_up_and_after_it_goes_away() {
    let home = Home::serving("");
    let data = home.remote_data_dir("echo");
    let plugin = Remote::start("127.0.0.1:0", &data, None, None).await;
    let addr = plugin.addr;
    home.add_channels(&table(&format!("http://{addr}"), &data, ""));
    // The first start imports the channel and connects, and the plugin's answer imports its
    // settings, which Doozers remembers.
    home.start_core().await.stop().await;
    plugin.kill().await;

    // The plugin is gone, but the instance is known: it is retried, not disabled.
    let core = home.start_core().await;
    let error = backing_off(&core).await;
    assert!(error.starts_with("cannot connect to the plugin"), "{error}");

    // It comes up: the next attempt (after 1 s, then 2 s) connects.
    let plugin = Remote::start(&addr.to_string(), &data, None, None).await;
    running(&core).await;
    round_trip(&home, &core, "up", 1).await;

    // It goes away: the core notices the closed connection, and reconnects once it's back.
    plugin.kill().await;
    let error = wait_until(|| {
        (!matches!(state(&core), PluginState::Running { .. })).then(|| last_error(&core))
    })
    .await;
    assert_eq!(error, "the plugin disconnected");
    let plugin = Remote::start(&addr.to_string(), &data, None, None).await;
    running(&core).await;
    assert!(core.host.status("echo").unwrap().restarts >= 2);
    round_trip(&home, &core, "back", 2).await;
    core.stop().await;
    plugin.kill().await;
}

#[tokio::test]
async fn oauth_client_credentials_get_the_bearer_token() {
    let (token_url, requests) = token_endpoint(
        "200 OK",
        r#"{"access_token":"issued-token","token_type":"Bearer","expires_in":3600}"#,
    )
    .await;
    let mut home = Home::serving("");
    let data = home.remote_data_dir("echo");
    let plugin = Remote::start("127.0.0.1:0", &data, Some("issued-token"), None).await;
    home.add_channels(&table(
        &format!("http://{}", plugin.addr),
        &data,
        &format!(
            "\n[channel.echo.auth.oauth]\ntoken_url = \"{token_url}\"\nclient_id = \"doozers\"\n\
             client_secret = {{ env = \"CLIENT_SECRET\" }}\nscopes = [\"echo\"]"
        ),
    ));
    home.set_env("CLIENT_SECRET", "client-s3cret");
    let core = home.start_core().await;
    running(&core).await;
    round_trip(&home, &core, "oauth", 1).await;
    // Basic base64("doozers:client-s3cret"), once to ask the plugin what its settings are and once
    // to connect it.
    let requests = requests.lock().unwrap().clone();
    assert!(!requests.is_empty());
    assert!(
        requests
            .iter()
            .all(|header| header == "Basic ZG9vemVyczpjbGllbnQtczNjcmV0"),
        "{requests:?}"
    );
    core.stop().await;
    plugin.kill().await;
}

#[tokio::test]
async fn a_refused_token_request_leaves_the_plugin_backing_off() {
    let (token_url, requests, refusing) = switching_token_endpoint(
        (
            "200 OK",
            r#"{"access_token":"issued-token","token_type":"Bearer","expires_in":3600}"#,
        ),
        (
            "401 Unauthorized",
            r#"{"error":"invalid_client","error_description":"client-s3cret is wrong"}"#,
        ),
    )
    .await;
    let mut home = Home::serving("");
    let data = home.remote_data_dir("echo");
    let plugin = Remote::start("127.0.0.1:0", &data, Some("issued-token"), None).await;
    home.add_channels(&table(
        &format!("http://{}", plugin.addr),
        &data,
        &format!(
            "\n[channel.echo.auth.oauth]\ntoken_url = \"{token_url}\"\nclient_id = \"doozers\"\n\
             client_secret = {{ env = \"CLIENT_SECRET\" }}"
        ),
    ));
    home.set_env("CLIENT_SECRET", "client-s3cret");
    // The first start imports the channel and connects, and the plugin's answer imports its
    // settings.
    let core = home.start_core().await;
    running(&core).await;
    core.stop().await;

    // The endpoint refuses the next token request.
    refusing.store(true, Ordering::SeqCst);
    let core = home.start_core().await;
    let error = backing_off(&core).await;
    assert_eq!(
        error,
        "cannot authenticate to the plugin: the token endpoint answered 401 Unauthorized: \
         invalid_client (<redacted> is wrong)"
    );
    assert!(!requests.lock().unwrap().is_empty());
    core.stop().await;
    plugin.kill().await;
}

#[tokio::test]
async fn tls_connects_to_a_trusted_certificate_only() {
    let pki = Pki::new();
    let home = Home::serving("");
    let data = home.remote_data_dir("echo");
    let plugin = Remote::start("127.0.0.1:0", &data, None, Some(&pki)).await;
    home.add_channels(&table(
        &format!("https://localhost:{}", plugin.addr.port()),
        &data,
        "",
    ));

    // The test authority is trusted: the first start imports the channel and connects, and the
    // plugin's answer imports its settings.
    let launcher = || {
        home.launcher("/nonexistent/doozers".into())
            .remote_tls_roots(pki.roots.clone())
    };
    let core = home.start_core_with(launcher()).await;
    running(&core).await;
    round_trip(&home, &core, "tls", 1).await;
    core.stop().await;

    // The bundled roots don't know it.
    let core = home.start_core().await;
    let error = backing_off(&core).await;
    assert!(error.contains("certificate"), "{error}");
    core.stop().await;

    let core = home.start_core_with(launcher()).await;
    running(&core).await;
    core.stop().await;
    plugin.kill().await;
}

fn settings(values: serde_json::Value) -> Settings {
    Settings {
        values,
        ..Settings::default()
    }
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

/// Waits until the channel instance `view` is running.
async fn instance_running(core: &Core, view: &InstanceView) {
    wait_until(|| {
        let status = core.host.channel_status(view.id)?;
        matches!(status.state, PluginState::Running { .. }).then_some(())
    })
    .await;
}

#[tokio::test]
async fn one_remote_plugin_serves_an_instance_on_each_connection() {
    let home = Home::serving("");
    // The first start imports the tables there are, which are none.
    home.start_core().await.stop().await;
    let server = home.remote_data_dir("server");
    let mut plugin = Remote::start("127.0.0.1:0", &server, None, None).await;
    // Two plugin names for the one server, so that asking about the second goes through a
    // connection of its own while instances of the first run.
    home.add_channels(&format!(
        "[channel.echo]\naddress = \"http://{0}\"\n\n\
         [channel.echo2]\ncomponent = \"echo\"\naddress = \"http://{0}\"",
        plugin.addr
    ));
    let core = home.start_core().await;
    let manager = &core.channels.manager;
    manager.refresh("echo").await;
    wait_until(|| (connections(&server) == 0).then_some(())).await;

    // Two instances with different settings run on one server, a connection each.
    let one_files = home.remote_data_dir("one");
    let two_files = home.remote_data_dir("two");
    let one = manager
        .add(
            "echo",
            "one",
            settings(serde_json::json!({ "files": one_files, "unavailable": ["bob"] })),
        )
        .await
        .unwrap();
    let two = manager
        .add(
            "echo",
            "two",
            settings(serde_json::json!({ "files": two_files })),
        )
        .await
        .unwrap();
    instance_running(&core, &one).await;
    instance_running(&core, &two).await;
    wait_until(|| (connections(&server) == 2).then_some(())).await;

    // Each has the settings it was added with.
    let registry = &core.runtime.registry;
    let to_bob = || OutboundMessage {
        target: SendTarget::Recipient(NativeId::new("bob").unwrap()),
        markdown: "hi".into(),
        attachments: Vec::new(),
        reply_to: None,
    };
    assert!(
        registry
            .channel("one")
            .unwrap()
            .send(to_bob())
            .await
            .is_err()
    );
    registry
        .channel("two")
        .unwrap()
        .send(to_bob())
        .await
        .unwrap();
    assert!(home.lines("one", "sent.jsonl").is_empty());
    assert_eq!(home.lines("two", "sent.jsonl").len(), 1);

    // Each has its own events: a message injected into one is answered through that one.
    say(&home, "one", "m1").await;
    say(&home, "two", "m2").await;
    let sent_by = |name: &str| -> Vec<String> {
        home.lines(name, "sent.jsonl")
            .iter()
            .map(|line| line["message"]["markdown"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(sent_by("one"), ["echo: m1"]);
    assert_eq!(sent_by("two"), ["hi", "echo: m2"]);

    // Asking about the plugin again, as an admin opening a form for another table of it does,
    // opens a connection that is closed again, and disturbs neither instance.
    manager.refresh("echo2").await;
    manager.fields("echo2").unwrap();
    wait_until(|| (connections(&server) == 2).then_some(())).await;
    say(&home, "one", "m3").await;
    say(&home, "two", "m4").await;
    assert!(plugin.alive());

    // A third instance, of the other table, takes a third connection.
    let three_files = home.remote_data_dir("three");
    let three = manager
        .add(
            "echo2",
            "three",
            settings(serde_json::json!({ "files": three_files })),
        )
        .await
        .unwrap();
    instance_running(&core, &three).await;
    wait_until(|| (connections(&server) == 3).then_some(())).await;
    say(&home, "three", "m5").await;

    // Removing one closes its connection and destroys its channel. The others keep working.
    manager.remove("one").await.unwrap();
    wait_until(|| (connections(&server) == 2).then_some(())).await;
    say(&home, "two", "m6").await;
    say(&home, "three", "m7").await;

    // Restarting one is a new connection that configures the instance again.
    let first = home.lines("two", "sent.jsonl").len();
    manager.restart("two").await.unwrap();
    instance_running(&core, &two).await;
    wait_until(|| (connections(&server) == 2).then_some(())).await;
    say(&home, "two", "m8").await;
    say(&home, "three", "m9").await;
    assert!(home.lines("two", "sent.jsonl").len() > first);
    core.stop().await;
    wait_until(|| (connections(&server) == 0).then_some(())).await;
    plugin.kill().await;
}
