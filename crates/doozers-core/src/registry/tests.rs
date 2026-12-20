//! Building registries from configurations in temporary data roots, with fake components.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use doozers_types::{
    CallContext, ChannelEvent, ChannelInfo, CompletionEvent, CompletionRequest, Error, EventId,
    MessageId, ModelInfo, OutboundMessage, OutputMode, Result, Skill, SkillSummary, ToolCall,
    ToolCallHandle, ToolSpec,
};
use futures::channel::mpsc;
use futures::stream::{BoxStream, StreamExt};
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::config::test_toolsets::add_toolsets;
use crate::config::{ChannelInstanceRecord, LoadOptions};
use crate::skills::SkillSource;

const MINIMAL: &str = "[owner]\nidentities = [\"web:owner\"]\n";

struct Home {
    dir: TempDir,
    root: DataRoot,
    /// Remote toolsets added to the configuration as stored ones, `(name, spec TOML)`.
    stored: Vec<(String, String)>,
}

impl Home {
    fn new(doozers_toml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        let home = Self {
            dir,
            root,
            stored: Vec::new(),
        };
        home.write("doozers.toml", &format!("{MINIMAL}{doozers_toml}"));
        home
    }

    /// This home with the remote toolset `name` at `url`, plus `more` keys of its spec.
    fn with_toolset(mut self, name: &str, url: &str, more: &str) -> Self {
        self.stored
            .push((name.to_owned(), format!("url = {url:?}\n{more}")));
        self
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, contents: &str) -> &Self {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
        self
    }

    fn agent(&self, name: &str, agent_toml: &str) -> &Self {
        self.write(&format!("agents/{name}/agent.toml"), agent_toml)
    }

    fn config(&self) -> Arc<Config> {
        let mut config = Config::load_with(
            &self.root,
            &LoadOptions {
                env: &|_| None,
                doozers_exe: None,
                ..LoadOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        add_toolsets(&self.root, &mut config, self.stored.iter().cloned());
        Arc::new(config)
    }

    /// [`Registry::from_config`] with a media source that has no blobs.
    fn build(&self) -> Result<Registry, RegistryError> {
        Registry::from_config(self.root.clone(), self.config())
    }

    /// An empty registry for this config.
    fn empty(&self) -> Registry {
        Registry::new(self.root.clone(), self.config())
    }
}

struct FakeProvider;

#[async_trait]
impl Provider for FakeProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(Vec::new())
    }

    async fn complete(
        &self,
        _req: CompletionRequest,
    ) -> Result<BoxStream<'static, Result<CompletionEvent>>> {
        Err(Error::unavailable("fake"))
    }
}

struct FakeChannel(ChannelInfo);

impl FakeChannel {
    fn new() -> Self {
        Self(ChannelInfo {
            identity_namespace: "irc:example".into(),
            output: OutputMode::Blocks,
            can_initiate: false,
        })
    }
}

#[async_trait]
impl Channel for FakeChannel {
    fn info(&self) -> &ChannelInfo {
        &self.0
    }

    async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>> {
        Ok(futures::stream::empty().boxed())
    }

    async fn ack(&self, _event: &EventId) -> Result<()> {
        Ok(())
    }

    async fn send(&self, _msg: OutboundMessage) -> Result<MessageId> {
        Err(Error::unavailable("fake"))
    }
}

/// A toolset whose `list_tools` answer is fixed and whose changes come from a channel. Records
/// which of `tool_changes` and `list_tools` were called, in order.
struct FakeToolset {
    tools: Result<Vec<ToolSpec>, String>,
    changes: Mutex<Option<mpsc::UnboundedReceiver<Vec<ToolSpec>>>>,
    calls: Mutex<Vec<&'static str>>,
}

impl FakeToolset {
    fn new(tools: &[&str]) -> Self {
        Self {
            tools: Ok(tools.iter().map(|n| spec(n)).collect()),
            changes: Mutex::new(None),
            calls: Mutex::default(),
        }
    }

    fn failing() -> Self {
        Self {
            tools: Err("server unreachable".into()),
            changes: Mutex::new(None),
            calls: Mutex::default(),
        }
    }

    fn with_changes(mut self) -> (Self, mpsc::UnboundedSender<Vec<ToolSpec>>) {
        let (tx, rx) = mpsc::unbounded();
        self.changes = Mutex::new(Some(rx));
        (self, tx)
    }
}

#[async_trait]
impl Toolset for FakeToolset {
    async fn list_tools(&self) -> Result<Vec<ToolSpec>> {
        self.calls.lock().unwrap().push("list_tools");
        self.tools.clone().map_err(Error::unavailable)
    }

    fn tool_changes(&self) -> Option<BoxStream<'static, Vec<ToolSpec>>> {
        self.calls.lock().unwrap().push("tool_changes");
        self.changes.lock().unwrap().take().map(StreamExt::boxed)
    }

    async fn list_skills(&self) -> Result<Vec<SkillSummary>> {
        Ok(Vec::new())
    }

    async fn get_skill(&self, name: &str) -> Result<Skill> {
        Err(Error::NotFound(name.to_owned()))
    }

    async fn call(&self, _call: ToolCall, _ctx: CallContext) -> Result<ToolCallHandle> {
        Err(Error::InvalidRequest("fake".into()))
    }
}

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: String::new(),
        input_schema: json!({"type": "object"}),
    }
}

fn name(name: &str) -> InstanceName {
    InstanceName::new(name).unwrap()
}

fn tool_names(registry: &Registry) -> Vec<String> {
    registry
        .tools()
        .snapshot()
        .specs()
        .map(|s| s.name.clone())
        .collect()
}

/// The error of `result`, whose `Ok` type needn't be `Debug`.
#[track_caller]
fn expect_err<T>(result: Result<T, RegistryError>) -> RegistryError {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

/// Asserts `err` is a config error in `file` at `key` (found at `line`:`column`) whose reason
/// contains `reason`.
#[track_caller]
#[cfg(not(feature = "channel-web"))]
fn assert_config_error(
    err: &RegistryError,
    file: &Path,
    (line, column): (usize, usize),
    key: &str,
    reason: &str,
) {
    let RegistryError::Config(config) = err else {
        panic!("expected a config error, got {err}");
    };
    assert_eq!(config.file, file, "{err}");
    let position = config.position.as_ref().expect("the error has a position");
    assert_eq!((position.line, position.column), (line, column), "{err}");
    assert!(
        err.to_string()
            .starts_with(&format!("{}:{line}:{column}: {key}: ", file.display())),
        "{err}"
    );
    assert_eq!(config.key.to_string(), key, "{err}");
    assert!(config.reason.contains(reason), "{err}");
}

#[cfg(feature = "provider-anthropic")]
#[test]
fn from_config_builds_no_provider_and_models_resolve_through_registered_ones() {
    // The provider tables of `doozers.toml` define plugins; the instances are in the database,
    // registered by the instance manager. An agent loads whether or not its provider exists.
    let home = Home::new(
        "[provider.anthropic]\nconfig = { api_key = \"sk-test\" }\n\
         [provider.cheap]\ncomponent = \"anthropic\"\n",
    );
    home.agent(
        "jeeves",
        "models = [\"anthropic/claude-sonnet-4-5\", \"cheap/claude-haiku-4-5\"]\n",
    )
    .agent(
        "bunter",
        "models = [\"cheap/claude-haiku-4-5\"]\ncompaction_model = \"anthropic/claude-x\"\n",
    );
    let registry = home.build().unwrap();
    assert!(registry.providers().is_empty());
    let config = registry.config();
    let jeeves = &config.agents[&AgentId::new("jeeves").unwrap()];
    assert!(matches!(
        expect_err(registry.agent_model(jeeves)),
        RegistryError::UnknownProvider(n) if n.as_str() == "anthropic"
    ));

    registry.register_provider(&name("anthropic"), Arc::new(FakeProvider));
    registry.register_provider(&name("cheap"), Arc::new(FakeProvider));
    let model = registry.agent_model(jeeves).unwrap();
    assert_eq!(model.instance, name("anthropic"));
    assert_eq!(model.model, "claude-sonnet-4-5");
    assert!(Arc::ptr_eq(
        &model.provider,
        &registry.provider("anthropic").unwrap()
    ));
    // No compaction_model: the first model.
    assert_eq!(
        registry.compaction_model(jeeves).unwrap().model,
        "claude-sonnet-4-5"
    );

    let bunter = &config.agents[&AgentId::new("bunter").unwrap()];
    let compaction = registry.compaction_model(bunter).unwrap();
    assert_eq!(compaction.instance, name("anthropic"));
    assert_eq!(compaction.model, "claude-x");

    let err = expect_err(registry.resolve_model(None, &"other/m".parse().unwrap()));
    assert!(
        matches!(&err, RegistryError::UnknownProvider(n) if n.as_str() == "other"),
        "{err}"
    );
}

#[cfg(not(feature = "channel-web"))]
#[test]
fn the_web_channel_needs_its_feature() {
    let home = Home::new("[channel.web]\n");
    let err = home.build().unwrap_err();
    assert_config_error(
        &err,
        &home.path("doozers.toml"),
        // No `component` key: the position of the instance's table name.
        (3, 10),
        "channel.web.component",
        "built without the `channel-web` feature",
    );
}

#[cfg(feature = "channel-web")]
#[test]
fn builds_the_web_channel_once() {
    let home = Home::new("[channel.chat]\ncomponent = \"web\"\n");
    let registry = home.build().unwrap();
    let channel = registry.channel("chat").unwrap();
    assert_eq!(channel.info().identity_namespace, "web");
    assert_eq!(channel.info().output, OutputMode::Deltas);
    assert!(!channel.info().can_initiate);
    assert!(channel.deltas().is_some());
    assert_eq!(registry.web_channel().unwrap().instance().as_str(), "chat");
    assert!(registry.pending().is_empty());

    // An unknown key in `proxy`, like anywhere else in the table, is ignored (and logged).
    let home = Home::new(
        "[channel.web]\nconfig = { proxy = { identity_header = \"x-user\", lisen = 1 } }\n",
    );
    let registry = home.build().unwrap();
    assert!(registry.web_channel().unwrap().config().proxy.is_some());

    let home = Home::new("[channel.web]\n[channel.chat]\ncomponent = \"web\"\n");
    let err = home.build().unwrap_err();
    assert!(
        err.to_string()
            .contains("only one web channel instance is allowed"),
        "{err}"
    );
    assert!(Home::new("").build().unwrap().web_channel().is_none());
}

#[test]
fn plugin_instances_stay_pending_until_registered() {
    let home = Home::new(
        "[channel.libera]\ncomponent = \"irc\"\n\
         [channel.mail]\ncomponent = \"email\"\naddress = \"https://mail.example.com\"\n",
    )
    .with_toolset("github", "https://example.com/mcp", "");
    let registry = home.build().unwrap();
    let pending: Vec<_> = registry
        .pending()
        .into_iter()
        .map(|p| (p.kind, p.name.to_string(), p.reason))
        .collect();
    assert_eq!(pending.len(), 3, "{pending:?}");
    assert_eq!(pending[0].0, Kind::Channel);
    assert_eq!(pending[0].1, "libera");
    assert!(pending[0].2.contains("plugin host"), "{pending:?}");
    assert_eq!(pending[1].1, "mail");
    assert!(
        pending[1].2.contains("connected to the plugin"),
        "{pending:?}"
    );
    assert_eq!(pending[2].0, Kind::Toolset);
    assert!(pending[2].2.contains("toolset host"), "{pending:?}");

    let old = registry
        .register_channel(&name("libera"), Arc::new(FakeChannel::new()))
        .unwrap();
    assert!(old.is_none());
    assert_eq!(
        registry
            .channel("libera")
            .unwrap()
            .info()
            .identity_namespace,
        "irc:example"
    );
    let still: Vec<_> = registry.pending().into_iter().map(|p| p.name).collect();
    assert_eq!(still, [name("mail"), name("github")]);
    // Registering again replaces and returns the earlier object.
    let old = registry
        .register_channel(&name("libera"), Arc::new(FakeChannel::new()))
        .unwrap();
    assert!(old.is_some());
}

#[test]
fn a_channel_instance_is_registered_only_while_the_configuration_lists_it() {
    let home = Home::new("[channel.libera]\ncomponent = \"irc\"\n");
    let registry = home.build().unwrap();
    let work = ChannelInstanceRecord::new(name("work"), name("libera"), "irc");
    // An instance added at runtime names one of the plugins and can be registered.
    assert!(
        registry
            .register_channel(&name("work"), Arc::new(FakeChannel::new()))
            .is_err()
    );
    registry.live_config().set_channel_instance(work);
    assert!(
        registry
            .register_channel(&name("work"), Arc::new(FakeChannel::new()))
            .is_ok()
    );
    assert!(registry.channel("work").is_some());
    // Withdrawing it leaves nothing registered, and says what it was.
    assert!(registry.unregister_channel(&name("work")).is_some());
    assert!(registry.channel("work").is_none());
    assert!(registry.unregister_channel(&name("work")).is_none());
    // It is pending again, until the instance is removed from the configuration.
    let pending: Vec<_> = registry.pending().into_iter().map(|p| p.name).collect();
    assert_eq!(pending, [name("libera"), name("work")]);
    assert!(
        registry
            .live_config()
            .remove_channel_instance(&name("work"))
    );
    assert!(
        !registry
            .live_config()
            .remove_channel_instance(&name("work"))
    );
    let pending: Vec<_> = registry.pending().into_iter().map(|p| p.name).collect();
    assert_eq!(pending, [name("libera")]);
}

#[tokio::test]
async fn registering_a_channel_or_toolset_needs_a_configured_instance_of_that_kind() {
    let home = Home::new("[channel.libera]\ncomponent = \"irc\"\n");
    let registry = home.build().unwrap();
    let err = expect_err(registry.register_channel(&name("oftc"), Arc::new(FakeChannel::new())));
    assert!(
        matches!(&err, RegistryError::NotConfigured { kind: Kind::Channel, name: n } if n.as_str() == "oftc"),
        "{err}"
    );
    assert_eq!(
        err.to_string(),
        "there is no configured channel instance `oftc`"
    );
    let err = expect_err(
        registry
            .register_toolset(&name("libera"), Arc::new(FakeToolset::new(&[])))
            .await,
    );
    assert!(
        matches!(
            err,
            RegistryError::NotConfigured {
                kind: Kind::Toolset,
                ..
            }
        ),
        "{err}"
    );
    assert!(registry.toolsets().is_empty());
}

#[tokio::test]
async fn registered_toolsets_feed_the_tool_index() {
    let home = Home::new("")
        .with_toolset("github", "https://example.com/mcp", "")
        .with_toolset("fs", "https://example.com/fs", "")
        .with_toolset("down", "https://example.com/down", "");
    let registry = home.build().unwrap();
    registry.tools().set_core_tool(spec("memory_add")).unwrap();
    let long = "x".repeat(60);
    registry
        .register_toolset(
            &name("github"),
            Arc::new(FakeToolset::new(&[
                "search",
                "create_issue",
                &long,
                "bad name",
            ])),
        )
        .await
        .unwrap();
    let (fs, changes) = FakeToolset::new(&["read"]).with_changes();
    let fs = Arc::new(fs);
    registry
        .register_toolset(&name("fs"), fs.clone())
        .await
        .unwrap();
    // Subscribed before listing, so no change between the two can be missed.
    assert_eq!(*fs.calls.lock().unwrap(), ["tool_changes", "list_tools"]);
    registry
        .register_toolset(&name("down"), Arc::new(FakeToolset::failing()))
        .await
        .unwrap();
    assert!(registry.toolset("down").is_some());
    assert!(registry.pending().is_empty());

    let session = registry.tools().snapshot();
    assert_eq!(
        tool_names(&registry),
        [
            "fs__read",
            "github__create_issue",
            "github__search",
            "memory_add"
        ]
    );
    assert_eq!(
        session.get("github__search").unwrap().target,
        ToolTarget::Toolset {
            owner: None,
            instance: name("github"),
            tool: "search".into()
        }
    );

    changes
        .unbounded_send(vec![spec("read"), spec("write")])
        .unwrap();
    for _ in 0..500 {
        if tool_names(&registry).contains(&"fs__write".to_owned()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        tool_names(&registry),
        [
            "fs__read",
            "fs__write",
            "github__create_issue",
            "github__search",
            "memory_add"
        ]
    );
    // The session's snapshot is unchanged.
    assert_eq!(session.len(), 4);
    assert!(session.get("fs__write").is_none());

    // A replacement object's list replaces the old one; the old change stream no longer counts.
    registry
        .register_toolset(&name("fs"), Arc::new(FakeToolset::new(&["stat"])))
        .await
        .unwrap();
    // Whether or not the aborted watcher has dropped its receiver yet, this must not apply.
    let _ = changes.unbounded_send(vec![spec("stale")]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        tool_names(&registry),
        [
            "fs__stat",
            "github__create_issue",
            "github__search",
            "memory_add"
        ]
    );
}

#[tokio::test]
async fn toolsets_added_and_removed_at_runtime_follow_the_live_configuration() {
    let home = Home::new("").with_toolset("github", "https://example.com/mcp", "");
    let registry = home.build().unwrap();
    let mut extra = registry.config().toolsets["github"].clone();
    extra.name = name("extra");

    // Registering needs the instance in the live configuration.
    let err = expect_err(
        registry
            .register_toolset(&name("extra"), Arc::new(FakeToolset::new(&["a"])))
            .await,
    );
    assert!(
        matches!(
            err,
            RegistryError::NotConfigured {
                kind: Kind::Toolset,
                ..
            }
        ),
        "{err}"
    );
    registry.live_config().add_toolset(extra).unwrap();
    let pending: Vec<_> = registry.pending().into_iter().map(|p| p.name).collect();
    assert_eq!(pending, [name("extra"), name("github")]);
    let (extra_toolset, changes) = FakeToolset::new(&["a"]).with_changes();
    registry
        .register_toolset(&name("extra"), Arc::new(extra_toolset))
        .await
        .unwrap();
    assert_eq!(tool_names(&registry), ["extra__a"]);
    let session = registry.tools().snapshot();

    // Unregistering removes the object and withdraws its tools from new snapshots only.
    assert!(registry.unregister_toolset(&name("extra")).is_some());
    assert!(registry.toolset("extra").is_none());
    assert!(tool_names(&registry).is_empty());
    assert!(session.get("extra__a").is_some());
    // Its change watcher is gone: a late list changes nothing.
    let _ = changes.unbounded_send(vec![spec("late")]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(tool_names(&registry).is_empty());
    assert!(registry.unregister_toolset(&name("extra")).is_none());

    // A toolset taken out of the live configuration can't be registered any more.
    registry
        .live_config()
        .remove_toolset(&name("extra"))
        .unwrap();
    let err = expect_err(
        registry
            .register_toolset(&name("extra"), Arc::new(FakeToolset::new(&["a"])))
            .await,
    );
    assert!(matches!(err, RegistryError::NotConfigured { .. }), "{err}");
}

#[tokio::test]
async fn agent_skills_combine_toolset_global_and_agent_sources() {
    let tools_dir = tempfile::tempdir().unwrap();
    let skill = |dir: &Path, name: &str, description: &str| {
        let path = dir.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nBody of {name}.\n"),
        )
        .unwrap();
    };
    skill(tools_dir.path(), "review", "Review a pull request.");
    skill(tools_dir.path(), "pdf", "The toolset's PDF skill.");
    let home = Home::new("[provider.anthropic]\nconfig = { api_key = \"k\" }\n").with_toolset(
        "github",
        "https://example.com/mcp",
        &format!("skills = [{:?}]\n", tools_dir.path().display().to_string()),
    );
    home.agent("jeeves", "models = [\"anthropic/a\"]\n");
    skill(&home.path("skills"), "pdf", "Global PDF skill.");
    skill(&home.path("skills"), "notes", "Global notes skill.");
    skill(
        &home.path("agents/jeeves/skills"),
        "pdf",
        "Jeeves' PDF skill.",
    );
    let registry = home.empty();
    let jeeves = AgentId::new("jeeves").unwrap();

    let sources = registry.skill_sources(&jeeves).unwrap();
    assert_eq!(
        sources,
        [
            SkillSource {
                dir: tools_dir.path().to_owned(),
                prefix: Some("github".into())
            },
            SkillSource::local(home.root.skills_dir()),
            SkillSource::local(home.root.agent_dir("jeeves").unwrap().join("skills")),
        ]
    );

    let skills = registry.agent_skills(&jeeves).await.unwrap();
    let names: Vec<_> = skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["github__pdf", "github__review", "notes", "pdf"]);
    assert_eq!(skills.get("pdf").unwrap().description, "Jeeves' PDF skill.");
    assert_eq!(
        skills.get("github__pdf").unwrap().description,
        "The toolset's PDF skill."
    );
}

#[test]
fn a_provider_is_registered_replaced_and_withdrawn_at_runtime() {
    // A provider instance is a row of the database: the configuration names none.
    let registry = Home::new("").empty();
    let model = || registry.resolve_model(None, &"cloud/m".parse().unwrap());
    assert!(matches!(
        expect_err(model()),
        RegistryError::UnknownProvider(n) if n.as_str() == "cloud"
    ));

    registry.register_provider(&name("cloud"), Arc::new(FakeProvider));
    let first = model().unwrap();
    assert_eq!(first.model, "m");
    assert!(first.settings.is_none());
    assert_eq!(
        registry.model_problem(None, &"cloud/m".parse().unwrap()),
        None
    );

    // Registering again replaces the provider and gives the registration a new generation.
    registry.register_provider(&name("cloud"), Arc::new(FakeProvider));
    let second = model().unwrap();
    assert!(!Arc::ptr_eq(&first.provider, &second.provider));
    assert!(second.generation > first.generation);

    assert!(registry.unregister_provider(&name("cloud")).is_some());
    assert!(registry.unregister_provider(&name("cloud")).is_none());
    assert!(registry.providers().is_empty());
}

#[test]
fn a_disabled_provider_fails_a_model_with_the_reason_until_it_is_registered() {
    let registry = Home::new("").empty();
    registry.set_provider_disabled(&name("cloud"), Some("its plugin is gone".to_owned()));
    let err = expect_err(registry.resolve_model(None, &"cloud/m".parse().unwrap()));
    assert_eq!(
        err.to_string(),
        "the provider `cloud` is disabled: its plugin is gone"
    );
    assert_eq!(
        registry.model_problem(None, &"cloud/m".parse().unwrap()),
        Some(err.to_string())
    );
    // Another provider that isn't known stays unknown.
    assert!(matches!(
        expect_err(registry.resolve_model(None, &"other/m".parse().unwrap())),
        RegistryError::UnknownProvider(_)
    ));

    registry.register_provider(&name("cloud"), Arc::new(FakeProvider));
    assert!(
        registry
            .resolve_model(None, &"cloud/m".parse().unwrap())
            .is_ok()
    );
    assert_eq!(
        registry.model_problem(None, &"cloud/m".parse().unwrap()),
        None
    );

    registry.unregister_provider(&name("cloud"));
    registry.set_provider_disabled(&name("cloud"), None);
    assert!(matches!(
        expect_err(registry.resolve_model(None, &"cloud/m".parse().unwrap())),
        RegistryError::UnknownProvider(_)
    ));
}
