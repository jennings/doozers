//! Router-level tests of the agent pages over the test configuration's registry.

use std::os::unix::fs::symlink;

use crate::agents::{
    AgentManager, AgentManagerOptions, CreateError, DEFAULT_SOUL, MAX_FILE_BYTES, MAX_FILES,
    NewAgent,
};
use crate::config::{Config, LoadOptions};
use crate::http::assets;
use crate::paths::DataRoot;

use super::*;

const XSS: &str = "<script>alert(1)</script>";

pub(super) fn guest() -> WebUser {
    WebUser {
        user: UserId::new("guest").unwrap(),
        role: doozers_store::Role::Member,
        sender: NativeId::new("guest").unwrap(),
        csrf: CSRF.into(),
        display_name: "Test user".into(),
        login: auth::Login::Test,
    }
}

/// Lists two models, `fake/listed-a` and `fake/listed-b`.
struct ListingProvider;

#[async_trait]
impl doozers_types::Provider for ListingProvider {
    async fn list_models(&self) -> doozers_types::Result<Vec<doozers_types::ModelInfo>> {
        Ok(["listed-b", "listed-a"]
            .into_iter()
            .map(|id| doozers_types::ModelInfo {
                id: id.into(),
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                media_types: Vec::new(),
                reasoning: false,
            })
            .collect())
    }

    async fn complete(
        &self,
        _: doozers_types::CompletionRequest,
    ) -> doozers_types::Result<
        BoxStream<'static, doozers_types::Result<doozers_types::CompletionEvent>>,
    > {
        Err(Error::InvalidRequest("not in this fake".into()))
    }
}

impl Env {
    pub(super) fn root(&self) -> &DataRoot {
        self.registry.root()
    }

    pub(super) fn agents_router(
        &self,
        manager: &Arc<AgentManager>,
        user: Option<WebUser>,
    ) -> axum::Router {
        let app = self
            .app
            .install_agents(self.app.install(RouterBuilder::new()), manager.clone())
            .build();
        match user {
            Some(user) => app.layer(Extension(user)),
            None => app,
        }
    }

    /// The routes the manager uses; route pages made from this object share its state.
    pub(super) async fn shared_routes(&self) -> Arc<crate::routes::Routes> {
        self.routes
            .get_or_init(async || {
                Arc::new(
                    crate::routes::Routes::open(
                        self.store.clone(),
                        self.registry.live_config().clone(),
                    )
                    .await
                    .unwrap(),
                )
            })
            .await
            .clone()
    }

    pub(super) async fn manager(&self) -> Arc<AgentManager> {
        Arc::new(AgentManager::new(AgentManagerOptions {
            registry: self.registry.clone(),
            store: self.store.clone(),
            memory_dbs: self.memory_dbs.clone(),
            routes: self.shared_routes().await,
            jobs: self.jobs.clone(),
            activity: self.activity.clone(),
            lock: Arc::default(),
        }))
    }

    /// `method path` as the owner; the status and body. Every answer is `no-store`.
    pub(super) async fn agents_call(
        &self,
        manager: &Arc<AgentManager>,
        method: Method,
        path: &str,
        form: Option<&str>,
    ) -> (StatusCode, String, Option<String>) {
        let response = call(
            self.agents_router(manager, Some(owner())),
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

    /// The names in `agents/`.
    pub(super) fn agent_dirs(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.root().agents_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

/// The create form for agent `id` with model `model`, plus `extra` fields.
fn form(id: &str, model: &str, extra: &str) -> String {
    format!("csrf={CSRF}&id={id}&models={model}{extra}")
}

#[tokio::test]
async fn only_an_admin_gets_the_agent_pages() {
    let env = env().await;
    let manager = env.manager().await;
    let cases = [
        (Method::GET, "/admin/agents"),
        (Method::GET, "/admin/agents/new"),
        (Method::GET, "/admin/agents/jeeves"),
        (Method::POST, "/admin/agents"),
    ];
    for (method, path) in cases {
        for (user, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(guest()), StatusCode::FORBIDDEN),
        ] {
            let response = call(
                env.agents_router(&manager, user),
                method.clone(),
                path,
                &[("x-csrf-token", CSRF)],
                Some(&form("butler", "fake/m", "")),
            )
            .await;
            assert_eq!(response.status(), expected, "{method} {path}");
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
            let html = body_text(response).await;
            assert!(!html.contains("Jeeves"), "{html}");
        }
    }
    assert_eq!(env.agent_dirs(), ["bunter", "jeeves"]);
}

#[tokio::test]
async fn the_list_shows_every_agent_with_its_models_and_links() {
    let env = env().await;
    let manager = env.manager().await;
    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"<a href="/admin/agents/jeeves">Jeeves (jeeves)</a>"#,
        r#"<a href="/admin/agents/bunter">bunter</a>"#,
        "<code>fake/test-model</code>",
        concat!(
            r#"<form method="post" action="/chats/new"><input type="hidden" name="csrf" value="csrf-token-for-tests">"#,
            r#"<input type="hidden" name="agent" value="jeeves">"#,
            r#"<button type="submit" class="button-small" aria-label="Chat with Jeeves (jeeves)">Chat</button></form>"#
        ),
        r#"<a href="/admin/agents" aria-current="page">Agents</a>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
}

#[tokio::test]
async fn an_agents_page_flags_a_model_whose_provider_is_missing() {
    let env = env().await;
    env.registry
        .register_provider(
            &InstanceName::new("fake").unwrap(),
            Arc::new(ListingProvider),
        )
        .unwrap();
    let manager = env.manager().await;
    let source = "models = [\"gone/m\", \"fake/test-model\"]\ncompaction_model = \"gone/n\"\n\
                  [[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt = \"p\"\nmodel = \"other/m\"\n";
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
        html.contains("Some models of this agent can't be used"),
        "{html}"
    );
    for model in ["gone/m", "gone/n", "other/m"] {
        assert!(
            html.contains(&format!("<code>{model}</code>: there is no provider")),
            "{model}\n{html}"
        );
    }
    assert!(!html.contains("<code>fake/test-model</code>: "), "{html}");
    // An agent whose providers all exist has no flag.
    let (_, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/bunter", None)
        .await;
    assert!(!html.contains("can't be used"), "{html}");
}

#[tokio::test]
async fn an_agents_page_shows_its_files_escaped_and_refuses_links() {
    let env = env().await;
    let manager = env.manager().await;
    let dir = env.root().agents_dir().join("jeeves");
    let write = |relative: &str, contents: &[u8]| {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    write("SOUL.md", format!("You are Jeeves. {XSS}").as_bytes());
    // Memories are in `memory.db` now: a leftover `MEMORY.md` is a file like any other, with
    // no label, wherever it is, and its text is escaped like any file's.
    write(
        "MEMORY.md",
        format!("The owner likes tea. {XSS}").as_bytes(),
    );
    write("users/owner/MEMORY.md", b"Prefers Earl Grey.");
    write("groups/libera/%23giles/MEMORY.md", b"The channel is quiet.");
    write("memory.db", b"SQLite format 3\0\x01\x02");
    write("skills/greet/SKILL.md", b"---\nname: greet\n---\nSay hi.");
    write("photo.png", &[0x89, b'P', b'N', b'G', 0, 1, 2]);
    write("big.md", &vec![b'x'; MAX_FILE_BYTES as usize + 10]);
    write(".hidden", b"not listed");
    // Outside the agent's directory: a link to it is listed, never followed.
    let outside = env.root().root().join("outside-secret.txt");
    std::fs::write(&outside, "TOP SECRET").unwrap();
    symlink(&outside, dir.join("link.md")).unwrap();
    symlink(env.root().root(), dir.join("linked-dir")).unwrap();

    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/jeeves", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "<h1>Jeeves (jeeves)</h1>",
        "<code>memory</code>",
        "<code>agent.toml</code> <span class=\"subtitle\">Configuration</span>",
        "name = &#34;Jeeves&#34;",
        "You are Jeeves. &#60;script&#62;alert(1)&#60;/script&#62;",
        "<code>MEMORY.md</code>",
        "The owner likes tea. &#60;script&#62;alert(1)&#60;/script&#62;",
        "<code>users/owner/MEMORY.md</code>",
        "Prefers Earl Grey.",
        "<code>groups/libera/%23giles/MEMORY.md</code>",
        "The channel is quiet.",
        "<code>memory.db</code>",
        "18 bytes, not text: not shown",
        "Prompt of job morning",
        "Plan my day.",
        "Skill greet",
        "7 bytes, not text: not shown",
        "only the first 64 KiB are shown",
        "<code>link.md</code>",
        "<code>linked-dir</code>",
        "a symbolic link: not followed",
        concat!(
            r#"<form method="post" action="/chats/new"><input type="hidden" name="csrf" value="csrf-token-for-tests">"#,
            r#"<input type="hidden" name="agent" value="jeeves"><button type="submit" class="button-primary">Chat</button></form>"#
        ),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains(XSS), "{html}");
    for label in [
        "Agent-wide memory",
        "Memory about user",
        "Memory from group",
    ] {
        assert!(!html.contains(label), "{label}\n{html}");
    }
    // Ordinary files carry no label.
    assert!(!html.contains("<code>MEMORY.md</code> <span"), "{html}");
    assert!(!html.contains("TOP SECRET"), "{html}");
    assert!(!html.contains(".hidden"), "{html}");
    assert!(!html.contains("doozers.toml"), "{html}");
    // The cut-off file shows exactly the cap.
    assert!(html.contains(&"x".repeat(MAX_FILE_BYTES as usize)));
    assert!(!html.contains(&"x".repeat(MAX_FILE_BYTES as usize + 1)));
    // agent.toml comes first.
    assert!(html.find("agent.toml").unwrap() < html.find("SOUL.md").unwrap());

    // Only configured agents have pages: no paths, no `..`.
    for path in [
        "/admin/agents/nope",
        "/admin/agents/..",
        "/admin/agents/%2E%2E",
        "/admin/agents/..%2Fjeeves",
        "/admin/agents/jeeves%2F..%2F..",
    ] {
        let (status, html, _) = env.agents_call(&manager, Method::GET, path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(!html.contains("agent.toml"), "{path}\n{html}");
    }
}

#[tokio::test]
async fn a_page_lists_at_most_max_files() {
    let env = env().await;
    let manager = env.manager().await;
    let notes = env.root().agents_dir().join("bunter/notes");
    std::fs::create_dir_all(&notes).unwrap();
    for i in 0..MAX_FILES + 5 {
        std::fs::write(notes.join(format!("{i:04}.md")), "note").unwrap();
    }
    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/bunter", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        html.matches("class=\"card item agent-file\"").count(),
        MAX_FILES
    );
    assert!(html.contains("Not every file is listed"), "{html}");
    // agent.toml is listed ahead of the notes.
    assert!(html.contains("<code>agent.toml</code>"), "{html}");
}

#[tokio::test]
async fn creating_an_agent_writes_files_that_load_and_makes_it_usable_at_once() {
    let env = env().await;
    env.registry
        .register_provider(
            &InstanceName::new("fake").unwrap(),
            Arc::new(ListingProvider),
        )
        .unwrap();
    let manager = env.manager().await;
    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/new", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"<option value="fake/listed-a"></option>"#),
        "{html}"
    );
    assert!(html.contains(&format!(r#"name="csrf" value="{CSRF}""#)));

    let soul = "You are Butler.\nBe brief.";
    let fields = format!(
        "&name=The%20Butler&tools=memory_add%2C+load_skill&ask=memory_add\
         &compaction_model=fake%2Flisted-b&max_iterations=40&max_iterations_jobs=&busy_mode=queue\
         &memory_cap=3000&approval_timeout=2m&idle_reset=1d&soul={}",
        soul.replace(' ', "+").replace('\n', "%0A")
    );
    let (status, _, location) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&form("butler", "fake/listed-a", &fields)),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/agents/butler"));

    // The files, loaded as at startup.
    let dir = env.root().agents_dir().join("butler");
    assert_eq!(std::fs::read_to_string(dir.join("SOUL.md")).unwrap(), soul);
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "no temporary files are left: {names:?}");
    let reloaded = Config::load_with(
        env.root(),
        &LoadOptions {
            env: &|_| None,
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let butler = &reloaded.agents[&AgentId::new("butler").unwrap()];
    assert_eq!(butler.name.as_deref(), Some("The Butler"));
    assert_eq!(butler.models[0].to_string(), "fake/listed-a");
    assert_eq!(butler.tools, ["memory_add", "load_skill"]);
    assert_eq!(butler.ask, ["memory_add"]);
    assert_eq!(
        butler.compaction_model.as_ref().unwrap().to_string(),
        "fake/listed-b"
    );
    assert_eq!(butler.max_iterations, Some(40));
    assert_eq!(
        butler.max_iterations_jobs,
        crate::config::DEFAULT_MAX_ITERATIONS_JOBS
    );
    assert_eq!(butler.busy_mode, crate::config::BusyMode::Queue);
    assert_eq!(butler.memory_cap, 3000);
    assert_eq!(butler.approval_timeout, Duration::from_secs(2 * 60));
    assert_eq!(butler.idle_reset, Some(Duration::from_secs(24 * 60 * 60)));
    let toml = std::fs::read_to_string(dir.join("agent.toml")).unwrap();
    assert!(!toml.contains("max_iterations_jobs"), "{toml}");

    // Running: listed, with a page, and a chat can be started with it.
    assert!(env.registry.config().agents.contains_key(&butler.id));
    let (_, list, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents", None)
        .await;
    assert!(list.contains("The Butler (butler)"), "{list}");
    let (status, page, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/butler", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Be brief."), "{page}");
    let chats = body_text(env.get(&format!("/chats/{}", chat())).await).await;
    assert!(
        chats.contains(r#"<option value="butler">The Butler (butler)</option>"#),
        "{chats}"
    );
    let response = env.start_chat(Some("butler")).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn the_new_form_asks_for_the_name_before_the_id_and_starts_the_soul() {
    let env = env().await;
    let manager = env.manager().await;
    let (status, html, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents/new", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let name = html.find(r#"<input id="name" name="name" value="">"#);
    let id = html.find(r#"<input id="id" name="id" value="""#);
    assert!(name.unwrap() < id.unwrap(), "{html}");
    // The id can stay empty (no script: the server derives it), but is still a valid id when typed.
    assert!(
        html.contains(r#"<input id="id" name="id" value="" pattern="[a-zA-Z0-9-]+" class="mono">"#),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<textarea id="soul" name="soul" rows="12" class="mono">{DEFAULT_SOUL}</textarea>"#
        )),
        "{html}"
    );
    assert!(html.contains("a helpful personal assistant.\n</textarea>"));
}

#[tokio::test]
async fn the_new_form_loads_its_script_from_an_embedded_asset_the_policy_allows() {
    let env = env().await;
    let manager = env.manager().await;
    let page = call(
        env.agents_router(&manager, Some(owner())),
        Method::GET,
        "/admin/agents/new",
        &[],
        None,
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let policy = page.headers()[CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(policy.contains("script-src 'self';"), "{policy}");
    assert!(!policy.contains("unsafe-inline"), "{policy}");
    let html = body_text(page).await;

    // Every script is an external file (no inline script the policy would block), and one of them
    // is the form's, loaded after parsing so the fields exist.
    let script = assets::agent_form_script();
    assert!(
        html.contains(&format!(r#"<script src="{}" defer></script>"#, script.path)),
        "{html}"
    );
    assert_eq!(
        html.matches("<script").count(),
        html.matches("<script src=").count(),
        "{html}"
    );
    assert!(
        !html.contains(" onchange=") && !html.contains(" oninput="),
        "{html}"
    );

    // The asset is served from the binary with a JavaScript type.
    let asset = call(
        env.agents_router(&manager, Some(owner())),
        Method::GET,
        script.path,
        &[],
        None,
    )
    .await;
    assert_eq!(asset.status(), StatusCode::OK);
    assert_eq!(
        asset.headers()[CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(body_text(asset).await.as_bytes(), script.body);
}

#[tokio::test]
async fn a_post_without_an_id_derives_it_from_the_name() {
    let env = env().await;
    let manager = env.manager().await;
    // No id and no soul field, as a client without scripts (or curl) might post.
    let (status, _, location) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&format!("csrf={CSRF}&name=The+Butler%21&models=fake/m")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/agents/the-butler"));
    let dir = env.root().agents_dir().join("the-butler");
    assert_eq!(
        std::fs::read_to_string(dir.join("SOUL.md")).unwrap(),
        DEFAULT_SOUL
    );
    let toml = std::fs::read_to_string(dir.join("agent.toml")).unwrap();
    assert!(toml.contains("name = \"The Butler!\""), "{toml}");

    // A typed id wins over the name, and a soul the owner emptied stays empty.
    let (status, _, location) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&form("jarvis", "fake/m", "&name=Not+Used&soul=")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/agents/jarvis"));
    let soul = std::fs::read_to_string(env.root().agents_dir().join("jarvis/SOUL.md")).unwrap();
    assert_eq!(soul, "");
}

#[tokio::test]
async fn a_form_posted_without_an_id_comes_back_with_the_derived_id_and_what_was_typed() {
    let env = env().await;
    let manager = env.manager().await;
    let cases = [
        // No model: the derived id is shown, the soul as typed (here: emptied).
        (
            "Dr.+Who%3F",
            "",
            "&soul=",
            StatusCode::BAD_REQUEST,
            "dr-who",
        ),
        // The derived id is `jeeves`, which exists.
        (
            "JEEVES",
            "fake/m",
            "&soul=Mine",
            StatusCode::CONFLICT,
            "jeeves",
        ),
        // The derived id is `new`, which is reserved.
        ("New", "fake/m", "", StatusCode::BAD_REQUEST, "new"),
        // Nothing is left of the name: the id stays empty and is refused.
        ("%21%21%21", "fake/m", "", StatusCode::BAD_REQUEST, ""),
    ];
    for (name, model, extra, expected, id) in cases {
        let (status, html, _) = env
            .agents_call(
                &manager,
                Method::POST,
                "/admin/agents",
                Some(&format!("csrf={CSRF}&name={name}&models={model}{extra}")),
            )
            .await;
        assert_eq!(status, expected, "{name}\n{html}");
        assert!(
            html.contains(&format!(r#"<input id="id" name="id" value="{id}""#)),
            "{name}\n{html}"
        );
        if extra == "&soul=" {
            assert!(
                html.contains(
                    r#"<textarea id="soul" name="soul" rows="12" class="mono"></textarea>"#
                ),
                "{html}"
            );
        }
    }
    assert_eq!(env.agent_dirs(), ["bunter", "jeeves"]);
}

#[tokio::test]
async fn a_browsers_crlf_line_breaks_in_the_soul_are_stored_as_lf() {
    let env = env().await;
    let manager = env.manager().await;
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&form(
                "butler",
                "fake/m",
                "&soul=One.%0D%0A%0D%0ATwo.%0D%0A",
            )),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let soul = std::fs::read_to_string(env.root().agents_dir().join("butler/SOUL.md")).unwrap();
    assert_eq!(soul, "One.\n\nTwo.\n");
}

#[tokio::test]
async fn an_invalid_form_is_shown_again_and_writes_nothing() {
    let env = env().await;
    let manager = env.manager().await;
    let cases = [
        ("Bad%20Id", "fake/m", "", StatusCode::BAD_REQUEST, "invalid"),
        ("..%2Fx", "fake/m", "", StatusCode::BAD_REQUEST, "invalid"),
        ("", "fake/m", "", StatusCode::BAD_REQUEST, "invalid"),
        ("new", "fake/m", "", StatusCode::BAD_REQUEST, "reserved"),
        (
            "jeeves",
            "fake/m",
            "",
            StatusCode::CONFLICT,
            "already an agent `jeeves`",
        ),
        (
            "JEEVES",
            "fake/m",
            "",
            StatusCode::CONFLICT,
            "already an agent `jeeves`",
        ),
        (
            "butler",
            "",
            "",
            StatusCode::BAD_REQUEST,
            "at least one model",
        ),
        (
            "butler",
            "fake/m",
            "&tools=bad%07glob",
            StatusCode::BAD_REQUEST,
            "tools[0]: invalid tool glob",
        ),
        (
            "butler",
            "fake/m",
            "&max_iterations=12.5",
            StatusCode::BAD_REQUEST,
            "max_iterations: must be a number of at least 1",
        ),
        (
            "butler",
            "fake/m",
            "&idle_reset=forever",
            StatusCode::BAD_REQUEST,
            "idle_reset: invalid duration",
        ),
        (
            "butler",
            "fake/m",
            &format!("&name={}", "%3Cb%3E"),
            StatusCode::SEE_OTHER,
            "",
        ),
    ];
    for (id, model, extra, expected, message) in cases {
        let (status, html, _) = env
            .agents_call(
                &manager,
                Method::POST,
                "/admin/agents",
                Some(&form(id, model, extra)),
            )
            .await;
        assert_eq!(status, expected, "{id} {model} {extra}\n{html}");
        if expected == StatusCode::SEE_OTHER {
            continue;
        }
        assert!(html.contains(message), "{message}\n{html}");
        // The form keeps what was typed, escaped.
        assert!(html.contains(r#"<form class="form-sections""#), "{html}");
        assert!(
            !html.contains("/var/") && !html.contains("/tmp/"),
            "no paths: {html}"
        );
        assert_eq!(env.agent_dirs(), ["bunter", "jeeves"], "{id}");
    }
    // The last case was valid; the name stays text.
    let page = std::fs::read_to_string(env.root().agents_dir().join("butler/agent.toml")).unwrap();
    assert!(page.contains("name = \"<b>\""), "{page}");

    // A typed name is shown escaped when the form comes back.
    let (_, html, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&form("other", "", "&name=%22%3E%3Cscript%3E")),
        )
        .await;
    assert!(html.contains("&#34;&#62;&#60;script&#62;"), "{html}");
    assert!(!html.contains("\"><script>"), "{html}");
}

#[tokio::test]
async fn creating_an_agent_needs_the_csrf_token() {
    let env = env().await;
    let manager = env.manager().await;
    for (headers, form) in [
        (&[][..], "id=butler&models=fake/m".to_owned()),
        (&[][..], "csrf=wrong&id=butler&models=fake/m".to_owned()),
        (
            &[("x-csrf-token", "wrong")][..],
            "id=butler&models=fake/m".to_owned(),
        ),
    ] {
        let response = call(
            env.agents_router(&manager, Some(owner())),
            Method::POST,
            "/admin/agents",
            headers,
            Some(&form),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{form}");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    }
    assert_eq!(env.agent_dirs(), ["bunter", "jeeves"]);
    let response = call(
        env.agents_router(&manager, Some(owner())),
        Method::POST,
        "/admin/agents",
        &[("x-csrf-token", CSRF)],
        Some("id=butler&models=fake/m"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn of_two_creations_with_the_same_id_one_wins() {
    let env = env().await;
    let manager = env.manager().await;
    let agent = |soul: &str| NewAgent {
        id: "butler".into(),
        models: vec!["fake/m".into()],
        soul: soul.into(),
        ..NewAgent::default()
    };
    let (first, second) = (agent("first"), agent("second"));
    let (a, b) = tokio::join!(manager.create(&first), manager.create(&second));
    let (won, lost) = match (a, b) {
        (Ok(_), Err(lost)) => ("first", lost),
        (Err(lost), Ok(_)) => ("second", lost),
        other => panic!("{other:?}"),
    };
    assert!(matches!(lost, CreateError::Exists(_)), "{lost}");
    let soul = std::fs::read_to_string(env.root().agents_dir().join("butler/SOUL.md")).unwrap();
    assert_eq!(soul, won);
    assert_eq!(env.agent_dirs(), ["bunter", "butler", "jeeves"]);
    assert_eq!(env.registry.config().agents.len(), 3);

    // A second manager over the same registry (another page) can't take it either, and neither
    // can a directory someone made by hand.
    let other = env.manager().await;
    assert!(matches!(
        other.create(&agent("again")).await,
        Err(CreateError::Exists(_))
    ));
    std::fs::create_dir(env.root().agents_dir().join("manual")).unwrap();
    let manual = NewAgent {
        id: "manual".into(),
        ..agent("x")
    };
    assert!(matches!(
        manager.create(&manual).await,
        Err(CreateError::Exists(_))
    ));
    assert!(!env.root().agents_dir().join("manual/SOUL.md").exists());
}

/// A creation cut off by a crash leaves only its staging directory, which doesn't stop startup
/// and is removed when the next daemon's manager is built.
#[tokio::test]
async fn a_staging_directory_left_by_a_crash_breaks_nothing() {
    let env = env().await;
    let stale = env.root().agents_dir().join(".butler.creating");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("SOUL.md"), "half").unwrap();
    std::fs::write(stale.join(".agent.toml.tmp"), "models = [").unwrap();

    let loaded = Config::load_with(
        env.root(),
        &LoadOptions {
            env: &|_| None,
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(loaded.agents.len(), 2);

    let manager = env.manager().await;
    assert!(!stale.exists());
    let (_, list, _) = env
        .agents_call(&manager, Method::GET, "/admin/agents", None)
        .await;
    assert!(!list.contains("creating"), "{list}");
    let (status, _, _) = env
        .agents_call(
            &manager,
            Method::POST,
            "/admin/agents",
            Some(&form("butler", "fake/m", "")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(env.agent_dirs(), ["bunter", "butler", "jeeves"]);
}
