//! User agents over the test configuration's registry: who may have what, and what an owner change
//! checks again. The agents `jeeves` (with a job) and `bunter` are global.

use crate::agents::{AgentEdit, AgentForm, AgentManager, CreateError, EditError, NewAgent};

use super::*;

/// The users of the test registry: `owner` (an admin), and the members `ann` and `bob`.
fn with_users(env: &Env) {
    env.registry.users().set(vec![
        User::admin("owner", &["web:owner"]),
        User::member("ann", &["web:ann"]),
        User::member("bob", &["web:bob"]),
    ]);
}

fn user(id: &str) -> UserId {
    UserId::new(id).unwrap()
}

/// A new agent on the test provider.
fn new_agent(id: &str, owner: Option<&str>, tools: &[&str]) -> NewAgent {
    NewAgent {
        id: id.into(),
        owner: owner.map(user),
        models: vec!["fake/test-model".into()],
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        ..NewAgent::default()
    }
}

/// The edit that saves `form` as it is.
fn unchanged(form: AgentForm) -> AgentEdit {
    AgentEdit {
        id: form.id,
        name: form.name,
        owner: form.owner,
        models: form.models,
        tools: form.tools,
        ask: form.ask,
        environments: form.environments,
        advanced: form.advanced,
        soul: form.soul,
        version: form.version,
    }
}

async fn edit_of(manager: &AgentManager, agent: &str) -> AgentEdit {
    unchanged(manager.edit_form(agent).await.unwrap())
}

fn read_agent(env: &Env, agent: &str) -> String {
    std::fs::read_to_string(env.root().agents_dir().join(agent).join("agent.toml")).unwrap()
}

#[tokio::test]
async fn a_global_agent_is_refused_a_reference_that_isnt_global_and_a_user_agent_may_have_it() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;

    let by_tool = new_agent("helper", None, &["my_gmail__search_mail"]);
    let mut by_ask = new_agent("helper", None, &[]);
    by_ask.ask = vec!["my_gmail__*".into()];
    for (global, key) in [(by_tool, "tools[0]"), (by_ask, "ask[0]")] {
        let Err(err @ CreateError::Invalid(_)) = manager.create(&global).await else {
            panic!("a global agent may not name a user's toolset");
        };
        assert_eq!(
            err.form_message(),
            format!(
                "{key}: a global agent may use only global toolsets, and this names a user's \
                 toolset"
            )
        );
    }
    // Nothing was written for either.
    assert_eq!(env.agent_dirs(), ["bunter", "jeeves"]);
    // Names that are not a user's toolset are fine: a global one, and a core tool.
    manager
        .create(&new_agent("helper", None, &["github__*", "memory_*"]))
        .await
        .unwrap();

    // The same glob in a user agent is its owner's to use, and the agent isn't flagged.
    let mine = manager
        .create(&new_agent("ann-helper", Some("ann"), &["my_gmail__*"]))
        .await
        .unwrap();
    assert_eq!(mine.owner, Some(user("ann")));
    assert!(crate::agents::scope_problems(&mine).is_empty());
    assert!(read_agent(&env, "ann-helper").contains("owner = \"ann\""));
}

#[tokio::test]
async fn an_owner_must_be_a_user() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let Err(err @ CreateError::Invalid(_)) = manager
        .create(&new_agent("zed-helper", Some("zed"), &[]))
        .await
    else {
        panic!("there is no user zed");
    };
    assert_eq!(err.form_message(), "owner: there is no user `zed`");
    assert_eq!(env.agent_dirs(), ["bunter", "jeeves"]);

    let mut edit = edit_of(&manager, "bunter").await;
    edit.owner = Some(user("zed"));
    let err = manager.edit(&edit).await.unwrap_err();
    assert_eq!(err.form_message(), "owner: there is no user `zed`");
    assert!(env.registry.config().agents[&AgentId::new("bunter").unwrap()].is_global());
}

#[tokio::test]
async fn an_owner_change_checks_the_references_again() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let routes = env.shared_routes().await;
    let bunter = AgentId::new("bunter").unwrap();
    let owner_of = |env: &Env| env.registry.config().agents[&bunter].owner.clone();

    // A user agent that names a user's toolset can't be made global.
    let mine = manager
        .create(&new_agent("ann-helper", Some("ann"), &["my_gmail__*"]))
        .await
        .unwrap();
    let mut edit = edit_of(&manager, "ann-helper").await;
    edit.owner = None;
    let err = manager.edit(&edit).await.unwrap_err();
    assert!(matches!(err, EditError::Invalid(_)), "{err}");
    assert_eq!(
        err.form_message(),
        "tools[0]: a global agent may use only global toolsets, and this names a user's toolset"
    );
    assert_eq!(
        env.registry.config().agents[&mine.id].owner,
        Some(user("ann"))
    );
    // Without it, it can.
    edit.tools.clear();
    edit.owner = None;
    let made_global = manager.edit(&edit).await.unwrap();
    assert!(made_global.is_global());
    assert!(!read_agent(&env, "ann-helper").contains("owner"));

    // A route names bunter, and a route may name only a global agent.
    let route = routes
        .add(
            &crate::routes::RouteSpec {
                channel: String::new(),
                kind: String::new(),
                conversation: "#giles".into(),
                agent: "bunter".into(),
            },
            None,
        )
        .await
        .unwrap();
    let mut edit = edit_of(&manager, "bunter").await;
    edit.owner = Some(user("ann"));
    let err = manager.edit(&edit).await.unwrap_err();
    assert!(matches!(err, EditError::OwnerChange(_)), "{err}");
    assert!(
        err.to_string().contains("route 1 names this agent"),
        "{err}"
    );
    assert_eq!(owner_of(&env), None);
    routes.remove(route).await.unwrap();

    // Another user's scheduled job on it would be left with an agent it can't use.
    let job = env
        .store
        .job_create(
            bunter.clone(),
            user("bob"),
            serde_json::json!({"prompt": "hi", "cron": "0 8 * * *"}),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let err = manager.edit(&edit).await.unwrap_err();
    assert!(matches!(err, EditError::OwnerChange(_)), "{err}");
    assert!(
        err.to_string()
            .contains("1 scheduled job of other users targets this agent"),
        "{err}"
    );
    assert_eq!(owner_of(&env), None);

    // The owner's own jobs stay, and the change goes through.
    env.store.job_delete(job.id).await.unwrap();
    env.store
        .job_create(
            bunter.clone(),
            user("ann"),
            serde_json::json!({"prompt": "hi", "cron": "0 8 * * *"}),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let changed = manager.edit(&edit).await.unwrap();
    assert_eq!(changed.owner, Some(user("ann")));
    assert!(read_agent(&env, "bunter").contains("owner = \"ann\""));
    // An agent with `[[jobs]]` can't become a user agent.
    let mut jeeves = edit_of(&manager, "jeeves").await;
    jeeves.owner = Some(user("ann"));
    let err = manager.edit(&jeeves).await.unwrap_err();
    assert_eq!(
        err.form_message(),
        "jobs: a user agent has no `[[jobs]]`: its owner schedules jobs in the web UI"
    );
}

#[tokio::test]
async fn an_agents_page_flags_a_reference_its_owner_doesnt_allow() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let source = "models = [\"fake/test-model\"]\ntools = [\"my_gmail__*\", \"memory_*\"]\n";
    let dir = env.root().agents_dir().join("wooster");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("agent.toml"), source).unwrap();
    let agent = env
        .registry
        .config()
        .validate_agent(env.root(), "wooster", source)
        .unwrap();
    env.registry.live_config().add_agent(agent).unwrap();

    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/wooster", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(
            "<code>my_gmail__*</code>: a global agent may use only global toolsets, and this \
             names a user&#x27;s toolset"
        ) || html.contains("<code>my_gmail__*</code>: a global agent may use only global"),
        "{html}"
    );
    assert!(!html.contains("<code>memory_*</code>: "), "{html}");
}
