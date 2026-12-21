//! User agents over the test configuration's registry: who may have what, and what an owner change
//! checks again. The agents `jeeves` (with a job) and `bunter` are global.

use crate::agents::{AgentEdit, AgentForm, AgentManager, CreateError, EditError, NewAgent};

use super::*;

/// The users of the test registry and of the web channel: `owner` (an admin), and the members
/// `ann` and `bob`.
pub(super) fn with_users(env: &Env) {
    let users = || {
        let mut ann = User::member("ann", &["web:ann"]);
        ann.display_name = "Ann Example".to_owned();
        vec![
            User::admin("owner", &["web:owner"]),
            ann,
            User::member("bob", &["web:bob"]),
        ]
    };
    env.registry.users().set(users());
    env.channel.users().set(users());
}

pub(super) fn user(id: &str) -> UserId {
    UserId::new(id).unwrap()
}

/// A new agent on the test provider.
pub(super) fn new_agent(id: &str, owner: Option<&str>, tools: &[&str]) -> NewAgent {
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
        disabled: form.disabled,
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
async fn a_global_agent_is_refused_my_models_and_a_user_agent_uses_its_owners_provider() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let with_model = |id: &str, owner: Option<&str>| {
        let mut agent = new_agent(id, owner, &[]);
        agent.models = vec!["my:ollama/qwen3:8b".into()];
        agent
    };
    let Err(err @ CreateError::Invalid(_)) = manager.create(&with_model("helper", None)).await
    else {
        panic!("a global agent may not name a user's provider");
    };
    assert_eq!(
        err.form_message(),
        "models[0]: a global agent may use only global providers, and this names a user's own \
         provider"
    );
    assert_eq!(env.agent_dirs(), ["bunter", "jeeves"]);

    // A user agent may name its owner's provider; until it exists, the agent is flagged.
    let mine = manager
        .create(&with_model("ann-helper", Some("ann")))
        .await
        .unwrap();
    assert!(crate::agents::scope_problems(&mine).is_empty());
    let problems = manager.reference_problems(&mine);
    assert_eq!(problems.len(), 1);
    assert!(
        problems[0]
            .reason
            .starts_with("there is no provider `my:ollama`"),
        "{}",
        problems[0].reason
    );
    let register = |owner: &str| {
        env.registry.register_provider_settings(
            crate::providers::ProviderSettings {
                name: crate::config::InstanceName::new("ollama").unwrap(),
                owner: Some(user(owner)),
                id: None,
                component: "openai".to_owned(),
                config: crate::config::PluginConfig::from_settings(
                    serde_json::json!({}),
                    Default::default(),
                ),
            },
            Arc::new(SlowProvider),
        );
    };
    // Another user's provider of that name is no use to Ann.
    register("bob");
    assert_eq!(manager.reference_problems(&mine).len(), 1);
    register("ann");
    assert!(manager.reference_problems(&mine).is_empty());
    let model = "my:ollama/qwen3:8b".parse().unwrap();
    assert!(
        env.registry
            .resolve_model(Some(&user("ann")), &model)
            .is_ok()
    );
    assert!(env.registry.resolve_model(None, &model).is_err());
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

/// A signed-in member.
fn member(id: &str) -> WebUser {
    WebUser {
        user: user(id),
        role: doozers_store::Role::Member,
        sender: NativeId::new(id).unwrap(),
        csrf: CSRF.into(),
        display_name: id.to_uppercase(),
        login: auth::Login::Test,
    }
}

impl Env {
    /// `method path` as `user`: the status, body, and `Location`. Every answer is `no-store`.
    async fn agents_as(
        &self,
        manager: &Arc<AgentManager>,
        user: &WebUser,
        method: Method,
        path: &str,
        form: Option<&str>,
    ) -> (StatusCode, String, Option<String>) {
        let response = call(
            self.agents_router(manager, Some(user.clone())),
            method,
            path,
            &[],
            form,
        )
        .await;
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store", "{path}");
        let status = response.status();
        let location = response
            .headers()
            .get(LOCATION)
            .map(|l| l.to_str().unwrap().to_owned());
        (status, body_text(response).await, location)
    }
}

#[tokio::test]
async fn a_member_creates_and_edits_their_own_agent() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let ann = member("ann");

    // The form has no id field and no owner.
    let (status, html, _) = env
        .agents_as(&manager, &ann, Method::GET, "/agents/new", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"action="/agents""#), "{html}");
    assert!(!html.contains(r#"name="id""#), "{html}");
    assert!(!html.contains(r#"name="owner""#), "{html}");

    // The id comes from the name, whatever the post says, and the agent is the member's.
    let create = |name: &str| format!("csrf={CSRF}&name={name}&id=jeeves&models=fake%2Ftest-model");
    let (status, _, location) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/agents",
            Some(&create("Helper")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/agents/helper"));
    let toml = read_agent(&env, "helper");
    assert!(toml.contains("owner = \"ann\""), "{toml}");
    assert!(toml.contains("name = \"Helper\""), "{toml}");
    assert_eq!(
        env.registry.config().agents[&AgentId::new("helper").unwrap()].owner,
        Some(user("ann"))
    );

    // A taken id gets a number; so does the reserved `new`.
    for (name, id) in [
        ("Helper", "helper-2"),
        ("helper", "helper-3"),
        ("New", "new-2"),
    ] {
        let (status, _, location) = env
            .agents_as(&manager, &ann, Method::POST, "/agents", Some(&create(name)))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{name}");
        assert_eq!(location, Some(format!("/agents/{id}")), "{name}");
    }
    // A name that has no id is refused, and writes nothing.
    let before = env.agent_dirs();
    let (status, html, _) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/agents",
            Some(&create("%21%3F")),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        html.contains("give the agent a name with letters or digits"),
        "{html}"
    );
    assert_eq!(env.agent_dirs(), before);

    // The list holds hers, not the global ones, and the page links to what she may do.
    let (_, html, _) = env
        .agents_as(&manager, &ann, Method::GET, "/agents", None)
        .await;
    for expected in [
        r#"<a href="/agents/helper">Helper (helper)</a>"#,
        r#"href="/agents/helper/edit""#,
        r#"href="/agents/helper/remove""#,
        r#"<a href="/agents" aria-current="page">Agents</a>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(
        !html.contains("jeeves") && !html.contains("bunter"),
        "{html}"
    );
    let (status, html, _) = env
        .agents_as(&manager, &ann, Method::GET, "/agents/helper", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"href="/agents/helper/memory""#), "{html}");

    // She edits it. A posted owner changes nothing.
    let (status, html, _) = env
        .agents_as(&manager, &ann, Method::GET, "/agents/helper/edit", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"action="/agents/helper/edit""#), "{html}");
    let version = super::agent_edit::version_of(&html);
    let (status, _, location) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/agents/helper/edit",
            Some(&format!(
                "csrf={CSRF}&version={version}&name=Butler&models=fake%2Ftest-model&owner=bob"
            )),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/agents/helper"));
    let toml = read_agent(&env, "helper");
    assert!(toml.contains("name = \"Butler\""), "{toml}");
    assert!(toml.contains("owner = \"ann\""), "{toml}");

    // She removes it.
    let (status, html, _) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/agents/helper/remove",
            Some(&format!("csrf={CSRF}")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("Removed Butler (helper)"), "{html}");
    assert!(!env.agent_dirs().contains(&"helper".to_owned()));
}

#[tokio::test]
async fn another_users_agent_has_no_member_pages_for_anyone_else() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    manager
        .create(&new_agent("ann-helper", Some("ann"), &[]))
        .await
        .unwrap();
    let version = manager.edit_form("ann-helper").await.unwrap().version;
    let edit_form = format!("csrf={CSRF}&version={version}&name=Mine&models=fake%2Ftest-model");
    let csrf = format!("csrf={CSRF}");
    let calls = [
        (Method::GET, "/agents/ann-helper", None),
        (Method::GET, "/agents/ann-helper/edit", None),
        (Method::POST, "/agents/ann-helper/edit", Some(&edit_form)),
        (Method::GET, "/agents/ann-helper/remove", None),
        (Method::POST, "/agents/ann-helper/remove", Some(&csrf)),
        (Method::GET, "/agents/ann-helper/memory", None),
        // A global agent is no member's to manage either.
        (Method::GET, "/agents/jeeves", None),
        (Method::POST, "/agents/jeeves/remove", Some(&csrf)),
        (Method::GET, "/agents/jeeves/memory", None),
    ];
    for (method, path, form) in calls {
        for who in [member("bob"), owner()] {
            let (status, html, _) = env
                .agents_as(
                    &manager,
                    &who,
                    method.clone(),
                    path,
                    form.map(String::as_str),
                )
                .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {html}");
        }
    }
    // The agent is as it was.
    assert!(read_agent(&env, "ann-helper").contains("owner = \"ann\""));
    assert!(!read_agent(&env, "ann-helper").contains("Mine"));

    // Their own lists don't have it.
    for who in [member("bob"), owner()] {
        let (_, html, _) = env
            .agents_as(&manager, &who, Method::GET, "/agents", None)
            .await;
        assert!(!html.contains("ann-helper"), "{html}");
    }
    // An admin's list does, without a way to chat with it, and its page too.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents", None)
        .await;
    assert!(html.contains("ann-helper"), "{html}");
    assert!(
        !html.contains(r#"name="agent" value="ann-helper""#),
        "{html}"
    );
    assert!(html.contains(r#"name="agent" value="jeeves""#), "{html}");
    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/ann-helper", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("/chats/new"), "{html}");
    assert!(!html.contains("/memory"), "{html}");
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::GET,
            "/admin/agents/ann-helper/memory",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn another_user_is_refused_a_user_agent_in_web_chat() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    manager
        .create(&new_agent("ann-helper", Some("ann"), &[]))
        .await
        .unwrap();
    let agent = AgentId::new("ann-helper").unwrap();
    let chat = crate::channels::chat_ids::new_agent_chat_id(&agent);

    // The owner starts a chat with it and opens it.
    let response = call(
        env.router(Some(member("ann"))),
        Method::POST,
        "/chats/new",
        &[],
        Some(&format!("csrf={CSRF}&agent=ann-helper")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = call(
        env.router(Some(member("ann"))),
        Method::GET,
        &format!("/chats/{chat}"),
        &[],
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Another member, and an admin, are told there's no such agent: a new chat, an agent chat's
    // page, and a message posted to it.
    for who in [member("bob"), owner()] {
        let response = call(
            env.router(Some(who.clone())),
            Method::POST,
            "/chats/new",
            &[],
            Some(&format!("csrf={CSRF}&agent=ann-helper")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(body_text(response).await.contains("no agent `ann-helper`"));
        for (method, path, form) in [
            (Method::GET, format!("/chats/{chat}"), None),
            (
                Method::POST,
                format!("/chats/{chat}/messages"),
                Some(format!("csrf={CSRF}&text=hello")),
            ),
        ] {
            let response = call(
                env.router(Some(who.clone())),
                method.clone(),
                &path,
                &[],
                form.as_deref(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
        }
        // And the chat list doesn't offer it.
        let response = call(env.router(Some(who)), Method::GET, "/", &[], None).await;
        assert!(!body_text(response).await.contains("ann-helper"));
    }
}

#[tokio::test]
async fn a_removal_for_an_owner_is_refused_once_the_agent_has_another_owner() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    manager
        .create(&new_agent("ann-helper", Some("ann"), &[]))
        .await
        .unwrap();
    // The page checked ann as the owner; then an admin handed the agent to bob.
    let mut edit = edit_of(&manager, "ann-helper").await;
    edit.owner = Some(user("bob"));
    manager.edit(&edit).await.unwrap();
    let error = manager
        .remove_owned_by("ann-helper", &user("ann"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, crate::agents::RemoveError::NotFound(_)),
        "{error}"
    );
    assert!(env.root().agents_dir().join("ann-helper").exists());
    manager
        .remove_owned_by("ann-helper", &user("bob"))
        .await
        .unwrap();
    assert!(!env.root().agents_dir().join("ann-helper").exists());
}

#[tokio::test]
async fn the_admin_forms_have_an_owner_menu_and_the_list_shows_owners() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;

    // The new-agent form offers global and every user.
    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/new", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"<select id="owner" name="owner">"#,
        r#"<option value="" selected>Global: every user</option>"#,
        r#"<option value="ann">Ann Example (ann)</option>"#,
        r#"<option value="bob">bob</option>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }

    // An admin makes a user's agent, and a global one.
    let create = |id: &str, owner: &str| {
        format!("csrf={CSRF}&id={id}&models=fake%2Ftest-model&owner={owner}")
    };
    let (status, _, location) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&create("ann-one", "ann")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/agents/ann-one"));
    assert!(read_agent(&env, "ann-one").contains("owner = \"ann\""));
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&create("shared", "")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(!read_agent(&env, "shared").contains("owner"));
    // A user that doesn't exist is refused, and the form keeps what was chosen.
    let (status, html, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&create("zed-one", "zed")),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("owner: there is no user `zed`"), "{html}");
    assert!(
        html.contains(r#"<option value="zed" selected>zed (not a user)</option>"#),
        "{html}"
    );
    assert!(!env.agent_dirs().contains(&"zed-one".to_owned()));

    // The list has an Owner column, and the agent page an owner.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents", None)
        .await;
    assert!(html.contains("<th>Owner</th>"), "{html}");
    assert!(
        html.contains(r#"<td data-label="Owner" class="m-body">Ann Example (ann)</td>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<td data-label="Owner" class="m-body">Global</td>"#),
        "{html}"
    );
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/ann-one", None)
        .await;
    assert!(
        html.contains("<dt>Owner</dt>\n<dd>Ann Example (ann)</dd>"),
        "{html}"
    );
    // A user's own list has none.
    let (_, html, _) = env
        .agents_as(&manager, &member("ann"), Method::GET, "/agents", None)
        .await;
    assert!(!html.contains("Owner"), "{html}");
}

#[tokio::test]
async fn an_admin_changes_an_owner_on_the_edit_form_and_a_refusal_is_a_conflict() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let routes = env.shared_routes().await;
    let bunter = AgentId::new("bunter").unwrap();
    let owner_of = |env: &Env, agent: &AgentId| env.registry.config().agents[agent].owner.clone();
    let edit = |env: &Env, version: &str, owner: Option<&str>| {
        let _ = env;
        let owner = owner.map_or(String::new(), |owner| format!("&owner={owner}"));
        format!("csrf={CSRF}&version={version}&models=fake%2Ftest-model{owner}")
    };
    let version = |html: &str| super::agent_edit::version_of(html);

    // The form shows the current owner.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/bunter/edit", None)
        .await;
    assert!(
        html.contains(r#"<option value="" selected>Global: every user</option>"#),
        "{html}"
    );
    let stale = version(&html);

    // A post that has no owner leaves it alone.
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/bunter/edit",
            Some(&edit(&env, &stale, None)),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(owner_of(&env, &bunter), None);

    // A route names bunter, so it can't become a user's agent: 409, with the form again.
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
    let fresh = || async {
        let (_, html, _) = env
            .agents_call(&manager, Method::GET, "/admin/agents/bunter/edit", None)
            .await;
        version(&html)
    };
    let (status, html, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/bunter/edit",
            Some(&edit(&env, &fresh().await, Some("ann"))),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains("route 1 names this agent"), "{html}");
    assert!(
        html.contains(r#"<option value="ann" selected>Ann Example (ann)</option>"#),
        "{html}"
    );
    assert_eq!(owner_of(&env, &bunter), None);
    routes.remove(route).await.unwrap();

    // Another user's job on it is a conflict too.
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
    let (status, html, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/bunter/edit",
            Some(&edit(&env, &fresh().await, Some("ann"))),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains("scheduled job of other users"), "{html}");
    env.store.job_delete(job.id).await.unwrap();

    // A user that doesn't exist, and a name that is no id, are 400s. Nothing changed.
    for (owner, reason) in [("zed", "there is no user `zed`"), ("a%2Fb", "owner:")] {
        let (status, html, _) = env
            .agents_call(
                &manager,
                Method::POST,
                "/admin/agents/bunter/edit",
                Some(&edit(&env, &fresh().await, Some(owner))),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{owner}");
        assert!(html.contains(reason), "{owner}: {html}");
    }
    assert_eq!(owner_of(&env, &bunter), None);

    // Now it goes through, and back.
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/bunter/edit",
            Some(&edit(&env, &fresh().await, Some("ann"))),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(owner_of(&env, &bunter), Some(user("ann")));
    assert!(read_agent(&env, "bunter").contains("owner = \"ann\""));
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/bunter/edit",
            Some(&edit(&env, &fresh().await, Some(""))),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(owner_of(&env, &bunter), None);
    assert!(!read_agent(&env, "bunter").contains("owner"));

    // An agent with `[[jobs]]` can't have an owner: that is a 400, from its file.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/jeeves/edit", None)
        .await;
    let (status, html, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/jeeves/edit",
            Some(&edit(&env, &version(&html), Some("ann"))),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("a user agent has no `[[jobs]]`"), "{html}");
}

#[tokio::test]
async fn an_admin_disables_an_agent_and_nobody_can_start_a_chat_with_it() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let bunter = AgentId::new("bunter").unwrap();
    let disabled = |env: &Env| env.registry.config().agents[&bunter].disabled;
    let edit = |version: &str, extra: &str| {
        format!("csrf={CSRF}&version={version}&models=fake%2Ftest-model{extra}")
    };

    // The admin's form has a Disabled box, unticked.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/bunter/edit", None)
        .await;
    assert!(
        html.contains(r#"<input type="checkbox" name="disabled">"#),
        "{html}"
    );
    let version = super::agent_edit::version_of(&html);

    // Ticked and saved, the agent is off, in its file and the running configuration.
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/bunter/edit",
            Some(&edit(&version, "&disabled=on")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(disabled(&env));
    assert!(read_agent(&env, "bunter").contains("disabled = true"));

    // The list and the page say so, and offer no Chat.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents", None)
        .await;
    assert!(
        html.contains(r#"<span class="subtitle">Disabled</span>"#),
        "{html}"
    );
    assert!(!html.contains(r#"name="agent" value="bunter""#), "{html}");
    assert!(html.contains(r#"name="agent" value="jeeves""#), "{html}");
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/bunter", None)
        .await;
    assert!(html.contains("An admin disabled this agent."), "{html}");
    assert!(!html.contains("/chats/new"), "{html}");
    // The form is ticked when it is opened again.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/bunter/edit", None)
        .await;
    assert!(
        html.contains(r#"<input type="checkbox" name="disabled" checked>"#),
        "{html}"
    );
    let version = super::agent_edit::version_of(&html);

    // Nobody starts a chat with it, and the chat list doesn't offer it. A chat that exists still
    // opens, to read it.
    let response = env.start_chat(Some("bunter")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = env.get("/").await;
    assert!(!body_text(response).await.contains("bunter"));
    let chat = crate::channels::chat_ids::new_agent_chat_id(&bunter);
    let response = env.get(&format!("/chats/{chat}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body_text(response).await;
    assert!(page.contains("An admin disabled this agent."), "{page}");
    // A message or an approval posted in it is refused, not dropped without a word.
    let messages = format!("/chats/{chat}/messages");
    let response = env
        .request(
            Some(owner()),
            Method::POST,
            &messages,
            &[],
            Some(&format!("csrf={CSRF}&text=hello")),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        body_text(response)
            .await
            .contains("An admin disabled this agent.")
    );
    let shown = body_text(env.htmx_post(&messages, "text=hello").await).await;
    assert!(shown.contains("An admin disabled this agent."), "{shown}");
    assert!(
        shown.contains("hello"),
        "the text stays in the box: {shown}"
    );
    let response = env
        .request(
            Some(owner()),
            Method::POST,
            &format!("/chats/{chat}/approvals"),
            &[],
            Some(&format!("csrf={CSRF}&code=abcd&answer=yes")),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);

    // Unticked, it is on again.
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents/bunter/edit",
            Some(&edit(&version, "")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(!disabled(&env));
    assert!(!read_agent(&env, "bunter").contains("disabled"));
    assert_eq!(
        env.start_chat(Some("bunter")).await.status(),
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn a_user_cant_enable_the_agent_an_admin_disabled() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let ann = member("ann");
    manager
        .create(&new_agent("ann-helper", Some("ann"), &[]))
        .await
        .unwrap();
    let mut off = edit_of(&manager, "ann-helper").await;
    off.disabled = true;
    manager.edit(&off).await.unwrap();

    // She sees that it is disabled, has no Disabled box, and saving what she changes keeps it so,
    // whatever she posts.
    let (_, html, _) = env
        .agents_as(&manager, &ann, Method::GET, "/agents/ann-helper", None)
        .await;
    assert!(html.contains("An admin disabled this agent."), "{html}");
    let (_, html, _) = env
        .agents_as(&manager, &ann, Method::GET, "/agents/ann-helper/edit", None)
        .await;
    assert!(!html.contains(r#"name="disabled""#), "{html}");
    let version = super::agent_edit::version_of(&html);
    let (status, _, _) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/agents/ann-helper/edit",
            Some(&format!(
                "csrf={CSRF}&version={version}&name=Mine&models=fake%2Ftest-model"
            )),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let toml = read_agent(&env, "ann-helper");
    assert!(toml.contains("name = \"Mine\""), "{toml}");
    assert!(toml.contains("disabled = true"), "{toml}");
}

#[tokio::test]
async fn the_owner_of_a_user_agent_writes_shared_memories_and_no_one_else_does() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    let ann = member("ann");
    manager
        .create(&new_agent("ann-helper", Some("ann"), &[]))
        .await
        .unwrap();

    // Her page offers the *shared* box and takes a shared memory.
    let (status, html, _) = env
        .agents_as(
            &manager,
            &ann,
            Method::GET,
            "/agents/ann-helper/memory",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"name="shared""#), "{html}");
    assert!(!html.contains("Only an admin can"), "{html}");
    let (status, _, location) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/agents/ann-helper/memory",
            Some(&format!(
                "csrf={CSRF}&content=House%20rule.&core=on&shared=on"
            )),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location.as_deref(),
        Some("/agents/ann-helper/memory?done=added#memory-1")
    );
    let store = env.memory_dbs.get(&user_agent("ann-helper")).await.unwrap();
    let memories = store
        .list(
            &doozers_store::MemoryViewer::new(doozers_store::MemoryOwner::User(user("ann")), true),
            10,
        )
        .await
        .unwrap();
    assert_eq!(memories.len(), 1);
    assert!(memories[0].shared && memories[0].core);

    // The same member has no such right in a global agent.
    let (status, html, _) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/admin/agents/jeeves/memory",
            Some(&format!("csrf={CSRF}&content=Rule.&shared=on")),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{html}");
}

fn user_agent(id: &str) -> AgentId {
    AgentId::new(id).unwrap()
}

/// Ann's channel `mine`, with a route of hers that names her agent `ann-helper`.
async fn route_on_anns_channel(env: &Env, manager: &AgentManager) {
    manager
        .create(&new_agent("ann-helper", Some("ann"), &[]))
        .await
        .unwrap();
    env.store
        .instance_create_owned(
            doozers_types::Kind::Channel,
            &user("ann"),
            "mine",
            "irc",
            &serde_json::json!({}),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let name = InstanceName::owned(&user("ann"), &InstanceName::new("mine").unwrap());
    env.registry
        .live_config()
        .set_channel_instance(crate::config::ChannelInstanceRecord::new(
            name.clone(),
            InstanceName::new("mine").unwrap(),
            "irc",
        ));
    env.shared_routes()
        .await
        .of(&name)
        .add(
            &crate::routes::RouteSpec {
                channel: String::new(),
                kind: String::new(),
                conversation: "#giles".into(),
                agent: "ann-helper".into(),
            },
            None,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_member_removing_their_agent_sees_their_channel_routes_and_never_the_admin_routes() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    route_on_anns_channel(&env, &manager).await;
    let ann = member("ann");

    let (status, html, _) = env
        .agents_as(
            &manager,
            &ann,
            Method::GET,
            "/agents/ann-helper/remove",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    // The route is listed, with a link to the page of the channel it is on, and it doesn't stop
    // the removal.
    for expected in [
        "Leaves 1 route of your channels pointing at the agent",
        r##"<a href="/channels/mine/routes">Route 1</a>"##,
        "<code>mine</code>",
        "Remove agent",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("/admin/routes"), "{html}");

    // Removing leaves the route where it is.
    let (status, html, _) = env
        .agents_as(
            &manager,
            &ann,
            Method::POST,
            "/agents/ann-helper/remove",
            Some(&format!("csrf={CSRF}")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(!env.agent_dirs().contains(&"ann-helper".to_owned()));
}

#[tokio::test]
async fn an_admin_removing_a_users_agent_sees_whose_channel_routes_are_left_without_an_agent() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    route_on_anns_channel(&env, &manager).await;

    let (status, html, _) = env
        .agents_call(
            &manager,
            Method::GET,
            "/admin/agents/ann-helper/remove",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    for expected in [
        "Leaves 1 route of users' channels pointing at the agent",
        "an admin has no page for it",
        "Route 1 of the channel <code>mine</code> of Ann Example (ann): ",
        "Remove agent",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    // An admin has no page for it, so there is no link to one, and nothing in the list links to
    // the admin's routes either (the sidebar has its own link).
    assert!(!html.contains("/channels/mine/routes"), "{html}");
    assert!(!html.contains("/admin/routes#route-"), "{html}");
}

#[tokio::test]
async fn a_member_removing_their_agent_is_only_told_how_many_routes_are_on_other_users_channels() {
    let env = env().await;
    with_users(&env);
    let manager = env.manager().await;
    // Bob's channel routes to a global agent, which an admin then gives to Ann.
    manager
        .create(&new_agent("shared", None, &[]))
        .await
        .unwrap();
    env.store
        .instance_create_owned(
            doozers_types::Kind::Channel,
            &user("bob"),
            "secret-name",
            "irc",
            &serde_json::json!({}),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let name = InstanceName::owned(&user("bob"), &InstanceName::new("secret-name").unwrap());
    env.registry
        .live_config()
        .set_channel_instance(crate::config::ChannelInstanceRecord::new(
            name.clone(),
            InstanceName::new("secret-name").unwrap(),
            "irc",
        ));
    env.shared_routes()
        .await
        .of(&name)
        .add(
            &crate::routes::RouteSpec {
                channel: String::new(),
                kind: String::new(),
                conversation: "#bobs-private-room".into(),
                agent: "shared".into(),
            },
            None,
        )
        .await
        .unwrap();
    let mut edit = edit_of(&manager, "shared").await;
    edit.owner = Some(user("ann"));
    manager.edit(&edit).await.unwrap();

    let (status, html, _) = env
        .agents_as(
            &manager,
            &member("ann"),
            Method::GET,
            "/agents/shared/remove",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("Leaves 1 route on other users' channels pointing at the agent"),
        "{html}"
    );
    // Nothing of Bob's channel is shown to her: not its name, its rule, or a link to its page.
    for secret in ["secret-name", "bobs-private-room", "Bob", "/channels/"] {
        assert!(!html.contains(secret), "{secret}\n{html}");
    }
    assert!(!html.contains("of your channels"), "{html}");
    // An admin sees every route, with its channel and owner.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/shared/remove", None)
        .await;
    assert!(
        html.contains("<code>secret-name</code> of BOB (bob)")
            || html.contains("<code>secret-name</code> of bob"),
        "{html}"
    );
    assert!(!html.contains("on other users' channels"), "{html}");
}
