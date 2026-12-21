//! The check of an instance's settings against the fields its plugin declares in `Describe`,
//! before `Configure` (PLAN section 8.2): a fake plugin served in this process over a socket
//! pair, so a test sees whether `Configure` was called and with what.

use std::ffi::OsString;
use std::fs;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex};

use doozers_plugin_sdk::convert::fields::instance_field_to_proto;
use doozers_proto::channel::v1::{ChannelCapabilities, OutputMode as PbOutputMode};
use doozers_proto::plugin::v1::plugin_service_server::{PluginService, PluginServiceServer};
use doozers_proto::plugin::v1::{
    ConfigureRequest, ConfigureResponse, DescribeRequest, DescribeResponse, GetBlobRequest,
    GetBlobResponse, PluginKind, PutBlobRequest, PutBlobResponse, ReleaseBlobRequest,
    ReleaseBlobResponse, ShutdownRequest, ShutdownResponse, describe_response,
};
use doozers_types::InstanceField;
use futures::stream::{self, BoxStream, StreamExt as _};
use tonic::{Request, Response, Status, Streaming};

use super::instance::PluginInstance;
use super::*;
use crate::config::LoadOptions;

/// A password-shaped value that must never appear in an error.
const SECRET: &str = "hunter2-the-secret";

#[derive(Clone)]
struct Fake {
    describe: DescribeResponse,
    /// The `config_json` of every `Configure`.
    configured: Arc<Mutex<Vec<String>>>,
    /// The `instance_key` of every `Configure`.
    keys: Arc<Mutex<Vec<Vec<u8>>>>,
}

#[tonic::async_trait]
impl PluginService for Fake {
    type GetBlobStream = BoxStream<'static, Result<GetBlobResponse, Status>>;

    async fn describe(
        &self,
        _: Request<DescribeRequest>,
    ) -> Result<Response<DescribeResponse>, Status> {
        Ok(Response::new(self.describe.clone()))
    }

    async fn configure(
        &self,
        request: Request<ConfigureRequest>,
    ) -> Result<Response<ConfigureResponse>, Status> {
        let request = request.into_inner();
        self.keys.lock().unwrap().push(request.instance_key);
        self.configured.lock().unwrap().push(request.config_json);
        Ok(Response::new(ConfigureResponse {
            identity_namespace: "fake".into(),
        }))
    }

    async fn shutdown(
        &self,
        _: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        Err(Status::unimplemented("not in this test"))
    }

    async fn put_blob(
        &self,
        _: Request<Streaming<PutBlobRequest>>,
    ) -> Result<Response<PutBlobResponse>, Status> {
        Err(Status::unimplemented("not in this test"))
    }

    async fn get_blob(
        &self,
        _: Request<GetBlobRequest>,
    ) -> Result<Response<Self::GetBlobStream>, Status> {
        Ok(Response::new(stream::empty().boxed()))
    }

    async fn release_blob(
        &self,
        _: Request<ReleaseBlobRequest>,
    ) -> Result<Response<ReleaseBlobResponse>, Status> {
        Err(Status::unimplemented("not in this test"))
    }
}

/// The fields of a plugin that has a required server, a port, a mode, and a secret password.
fn fields() -> Vec<InstanceField> {
    vec![
        InstanceField::string("server").label("Server").required(),
        InstanceField::integer("port").label("Port"),
        InstanceField::choice("mode", ["plain", "external"]).label("Mode"),
        InstanceField::string("password").label("Password").secret(),
        InstanceField::byte_size("max_blob").label("Largest attachment"),
        InstanceField::duration("window").label("Window"),
    ]
}

/// What a plugin says in `Describe`: `fields` declared (`None`: not announced).
fn describe(fields: Option<Vec<InstanceField>>) -> DescribeResponse {
    describe_with(
        fields
            .as_deref()
            .map(|fields| fields.iter().map(instance_field_to_proto).collect()),
    )
}

/// The same, with the fields already on the wire.
fn describe_with(
    fields: Option<Vec<doozers_proto::plugin::v1::InstanceField>>,
) -> DescribeResponse {
    DescribeResponse {
        kind: PluginKind::Channel.into(),
        name: "fake".into(),
        version: "1.0".into(),
        capabilities: Some(describe_response::Capabilities::Channel(
            ChannelCapabilities {
                output: PbOutputMode::Blocks.into(),
                can_initiate: false,
            },
        )),
        declares_instance_fields: fields.is_some(),
        instance_fields: fields.unwrap_or_default(),
        ..DescribeResponse::default()
    }
}

/// The instance `fake`, with `config` as its `config` table (TOML text) and `PASSWORD` in the
/// environment for references.
fn instance(config: &str) -> (tempfile::TempDir, PluginInstance) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = DataRoot::new(base.join("home"), Path::new("/tmp")).unwrap();
    root.create_layout().unwrap();
    fs::write(
        root.config_file(),
        format!(
            "[owner]\nidentities = [\"web:owner\"]\n\n\
             [channel.fake]\nunsandboxed = true\nconfig = {{ {config} }}\n"
        ),
    )
    .unwrap();
    let env = |name: &str| (name == "PASSWORD").then(|| OsString::from(SECRET));
    let options = LoadOptions {
        env: &env,
        ..LoadOptions::default()
    };
    let config = Config::load_with(&root, &options).unwrap();
    let instance = PluginInstance::channel(&config.channels["fake"]).unwrap();
    (dir, instance)
}

/// Runs `describe_and_configure` for an instance with `config` against a plugin that describes
/// itself with `fields`. Returns the outcome and the `config_json` of each `Configure`.
async fn run(
    fields: Option<Vec<InstanceField>>,
    config: &str,
) -> (Result<(), LaunchError>, Vec<String>) {
    run_describing(describe(fields), config).await
}

/// The same, against a plugin whose `Describe` answers `describe`.
async fn run_describing(
    describe: DescribeResponse,
    config: &str,
) -> (Result<(), LaunchError>, Vec<String>) {
    let (_dir, instance) = instance(config);
    let (core_end, plugin_end) = StdUnixStream::pair().unwrap();
    plugin_end.set_nonblocking(true).unwrap();
    let io = tokio::net::UnixStream::from_std(plugin_end).unwrap();
    let fake = Fake {
        describe,
        configured: Arc::default(),
        keys: Arc::default(),
    };
    let configured = Arc::clone(&fake.configured);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PluginServiceServer::new(fake))
            .serve_with_incoming(
                stream::iter([Ok::<_, std::io::Error>(io)]).chain(stream::pending()),
            ),
    );
    let connection = PluginConnection::connect(core_end, &Secret::new("token"))
        .await
        .unwrap();
    let secrets: Vec<Secret> = instance.config.secrets().cloned().collect();
    let outcome = describe_and_configure(&connection, &instance, &secrets)
        .await
        .map(|_| ());
    let configured = configured.lock().unwrap().clone();
    (outcome, configured)
}

/// The problems of a refusal, which must be [`LaunchError::Settings`].
fn problems(outcome: Result<(), LaunchError>) -> Vec<String> {
    match outcome {
        Err(LaunchError::Settings { problems }) => problems,
        other => panic!("not a settings error: {other:?}"),
    }
}

#[tokio::test]
async fn settings_that_fit_reach_configure_with_secrets_resolved() {
    let (outcome, configured) = run(
        Some(fields()),
        r#"server = "irc.example.com", port = 6697, mode = "plain", password = { env = "PASSWORD" }"#,
    )
    .await;
    outcome.unwrap();
    assert_eq!(configured.len(), 1);
    let config: serde_json::Value = serde_json::from_str(&configured[0]).unwrap();
    assert_eq!(config["password"], SECRET);
    assert_eq!(config["port"], 6697);
}

#[tokio::test]
async fn a_size_is_a_number_of_bytes_or_text_and_a_duration_is_text() {
    // The sizes the plugins' own parsers accept, including the plain integer.
    for size in ["4096", r#""4096B""#, r#""50 MiB""#] {
        let config = format!(r#"server = "s", max_blob = {size}, window = "1h30m""#);
        let (outcome, configured) = run(Some(fields()), &config).await;
        outcome.unwrap();
        assert_eq!(configured.len(), 1, "{size}");
        assert!(configured[0].contains("max_blob"), "{}", configured[0]);
    }
    let (outcome, configured) = run(
        Some(fields()),
        r#"server = "s", max_blob = "50MB", window = 30"#,
    )
    .await;
    let problems = problems(outcome);
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].starts_with("max_blob: must be a number of bytes"));
    assert!(problems[1].starts_with("window: must be a duration"));
    assert!(configured.is_empty());
}

#[tokio::test]
async fn a_blank_setting_is_unset_and_the_plugin_doesnt_see_it() {
    let (outcome, configured) = run(
        Some(fields()),
        r#"server = "s", mode = " ", max_blob = "", window = "", password = "", port = 6697"#,
    )
    .await;
    outcome.unwrap();
    let sent: serde_json::Value = serde_json::from_str(&configured[0]).unwrap();
    assert_eq!(sent, serde_json::json!({ "port": 6697, "server": "s" }));
    assert_eq!(configured.len(), 1);
    // A blank required field is missing.
    let (outcome, configured) = run(Some(fields()), r#"server = "  ""#).await;
    assert_eq!(problems(outcome), ["server: is required"]);
    assert!(configured.is_empty());
}

#[tokio::test]
async fn a_field_of_a_type_the_core_doesnt_know_is_not_type_checked() {
    let mut wire: Vec<_> = fields().iter().map(instance_field_to_proto).collect();
    wire.push(doozers_proto::plugin::v1::InstanceField {
        key: "oauth".into(),
        label: "OAuth".into(),
        r#type: 99,
        ..Default::default()
    });
    wire.push(doozers_proto::plugin::v1::InstanceField {
        key: "newer".into(),
        label: "Newer".into(),
        required: true,
        r#type: 98,
        ..Default::default()
    });
    let (outcome, configured) = run_describing(
        describe_with(Some(wire.clone())),
        r#"server = "s", oauth = { anything = [1, 2] }, newer = 5"#,
    )
    .await;
    outcome.unwrap();
    assert_eq!(configured.len(), 1);
    // It can still be required, and other keys are still unknown.
    let (outcome, _) =
        run_describing(describe_with(Some(wire)), r#"server = "s", bogus = 1"#).await;
    assert_eq!(
        problems(outcome),
        [
            "newer: is required",
            "bogus: is not a setting of this plugin"
        ]
    );
}

#[tokio::test]
async fn a_list_of_fields_counts_as_declared_without_the_announcement() {
    let mut wire = describe(Some(fields()));
    wire.declares_instance_fields = false;
    let (outcome, configured) = run_describing(wire, r#"server = "s", bogus = 1"#).await;
    assert_eq!(
        problems(outcome),
        ["bogus: is not a setting of this plugin"]
    );
    assert!(configured.is_empty());
}

#[tokio::test]
async fn a_missing_required_field_is_refused_before_configure() {
    let (outcome, configured) = run(Some(fields()), "port = 6697").await;
    assert_eq!(problems(outcome), ["server: is required"]);
    assert!(
        configured.is_empty(),
        "Configure was called: {configured:?}"
    );
}

#[tokio::test]
async fn a_value_of_the_wrong_type_is_refused_before_configure() {
    let (outcome, configured) = run(
        Some(fields()),
        r#"server = "s", port = "6697", mode = "tls""#,
    )
    .await;
    assert_eq!(
        problems(outcome),
        [
            "port: must be a whole number",
            "mode: must be one of \"plain\", \"external\"",
        ]
    );
    assert!(configured.is_empty());
}

#[tokio::test]
async fn an_unknown_key_is_refused_before_configure() {
    let (outcome, configured) = run(Some(fields()), r#"server = "s", bogus = 1"#).await;
    assert_eq!(
        problems(outcome),
        ["bogus: is not a setting of this plugin"]
    );
    assert!(configured.is_empty());
}

#[tokio::test]
async fn a_secret_never_appears_in_a_refusal() {
    // The secret is in a field the plugin doesn't declare, and `server` is missing.
    let (outcome, configured) = run(
        Some(fields()),
        r#"password = { env = "PASSWORD" }, token = { env = "PASSWORD" }, port = true"#,
    )
    .await;
    let error = outcome.unwrap_err();
    assert!(!error.is_retryable());
    let text = error.to_string();
    assert!(!text.contains(SECRET), "{text}");
    assert_eq!(
        text,
        "the instance's settings don't fit what the plugin declares: server: is required; \
         port: must be a whole number; token: is not a setting of this plugin"
    );
    assert!(configured.is_empty());
}

#[tokio::test]
async fn a_plugin_that_declares_nothing_is_not_checked() {
    let (outcome, configured) = run(None, "bogus = 1").await;
    outcome.unwrap();
    assert_eq!(configured, [r#"{"bogus":1}"#]);
}

#[tokio::test]
async fn declaring_an_empty_list_means_no_settings() {
    let (outcome, configured) = run(Some(Vec::new()), "").await;
    outcome.unwrap();
    assert_eq!(configured, ["{}"]);
    let (outcome, configured) = run(Some(Vec::new()), "bogus = 1").await;
    assert_eq!(
        problems(outcome),
        ["bogus: is not a setting of this plugin"]
    );
    assert!(configured.is_empty());
}

#[tokio::test]
async fn malformed_declarations_are_refused_before_configure() {
    let twice = vec![
        InstanceField::string("a").label("A"),
        InstanceField::string("a").label("A again"),
    ];
    let (outcome, configured) = run(Some(twice), "").await;
    let error = outcome.unwrap_err();
    assert!(
        matches!(&error, LaunchError::InvalidFields { reason } if reason.contains("declared twice")),
        "{error}"
    );
    assert!(!error.is_retryable());
    assert!(configured.is_empty());

    // A default that isn't JSON.
    let mut wire = describe(Some(vec![InstanceField::string("a").label("A")]));
    wire.instance_fields[0].default_json = "{not json".into();
    assert!(declared_fields(&wire).is_err());
}

/// The `instance_key` the plugin got in the `Configure` of `instance`.
async fn key_sent_for(instance: PluginInstance) -> Vec<u8> {
    let (core_end, plugin_end) = StdUnixStream::pair().unwrap();
    plugin_end.set_nonblocking(true).unwrap();
    let io = tokio::net::UnixStream::from_std(plugin_end).unwrap();
    let fake = Fake {
        describe: describe(None),
        configured: Arc::default(),
        keys: Arc::default(),
    };
    let keys = Arc::clone(&fake.keys);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PluginServiceServer::new(fake))
            .serve_with_incoming(
                stream::iter([Ok::<_, std::io::Error>(io)]).chain(stream::pending()),
            ),
    );
    let connection = PluginConnection::connect(core_end, &Secret::new("token"))
        .await
        .unwrap();
    describe_and_configure(&connection, &instance, &[])
        .await
        .unwrap();
    let keys = keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 1);
    keys[0].clone()
}

#[tokio::test]
async fn a_remote_instance_is_configured_with_its_key_and_a_launched_one_with_none() {
    use crate::config::RemoteAddress;

    let key = [7_u8; 16];
    let (_dir, launched) = instance("");
    let launched = launched.with_instance_key(key);
    assert_eq!(key_sent_for(launched.clone()).await, Vec::<u8>::new());

    let mut remote = launched;
    remote.runtime = InstanceRuntime::Remote(RemoteAddress {
        url: "http://127.0.0.1:1".parse().unwrap(),
        insecure: false,
    });
    assert_eq!(key_sent_for(remote).await, key);
}
