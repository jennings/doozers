//! Router-level tests of a member's own MCP server pages (`/mcp-servers`), their sign-in routes on
//! the Connections page, and the boxes for them on their agent forms, over the same harness as
//! the admin's pages (`toolsets.rs`). The members are `guest` and `bob`.

use serde_json::json;

use super::agents::guest;
use super::toolsets::settings;
use super::*;
use crate::secrets::SecretPath;

/// A remote server a member may add: HTTPS, and a name that never resolves, so the connection the
/// core tries in the background fails at once.
const URL: &str = "https://mcp.example.invalid/mcp";

fn me() -> WebUser {
    guest()
}

fn bob() -> WebUser {
    WebUser {
        user: UserId::new("bob").unwrap(),
        sender: NativeId::new("bob").unwrap(),
        display_name: "Bob".into(),
        ..guest()
    }
}

fn read_agent(env: &Env, agent: &str) -> String {
    std::fs::read_to_string(env.root().agents_dir().join(agent).join("agent.toml")).unwrap()
}

/// The form that adds the remote server `name`.
fn add_form(name: &str) -> Vec<(&str, &str)> {
    vec![("plugin", "mcp"), ("name", name), ("f.url", URL)]
}

#[tokio::test]
async fn a_member_has_their_own_mcp_servers_page_in_the_you_group_and_no_admin_one() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.set_members(&["guest", "bob"]);

    let (status, html, _) = t.send_as(me(), Method::GET, "/mcp-servers", None).await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"<a href="/mcp-servers" aria-current="page">MCP servers</a>"#,
        r#"<a class="button button-primary" href="/mcp-servers/new">New MCP server</a>"#,
        "No MCP servers yet.",
        "my_&lt;server&gt;__&lt;tool&gt;",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("/admin"), "{html}");

    // The shared servers' pages stay the admin's, on every method.
    for (method, path) in [
        (Method::GET, "/admin/mcp-servers"),
        (Method::GET, "/admin/mcp-servers/new"),
        (Method::POST, "/admin/mcp-servers"),
    ] {
        let pairs: Option<&[(&str, &str)]> = (method == Method::POST).then_some(&[]);
        let (status, _, _) = t.send_as(me(), method, path, pairs).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    // An admin sees both pages in their navigation, and the shared one is the one marked current.
    let (_, html, _) = t
        .send_as(owner(), Method::GET, "/admin/mcp-servers", None)
        .await;
    assert!(
        html.contains(r#"<a href="/mcp-servers">MCP servers</a>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<a href="/admin/mcp-servers" aria-current="page">MCP servers<span class="sr-only"> (shared by all users)</span></a>"#),
        "{html}"
    );
}

#[tokio::test]
async fn a_member_adds_edits_renames_and_removes_their_own_server_and_nobody_else_sees_it() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.set_members(&["guest", "bob"]);

    // The form leaves out what a member's server can't have: skill directories of this machine,
    // and a plain `http` URL.
    let (status, html, _) = t
        .send_as(me(), Method::GET, "/mcp-servers/new?plugin=mcp", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"action="/mcp-servers""#,
        r#"name="f.url""#,
        "my_notes__query",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    for left_out in ["f.skills", "f.insecure"] {
        assert!(!html.contains(left_out), "{left_out}\n{html}");
    }

    // A posted `skills` or `insecure` is not stored either.
    let mut form = add_form("notes");
    form.extend([("f.skills", "/etc"), ("f.insecure", "true")]);
    let (status, _, location) = t
        .send_as(me(), Method::POST, "/mcp-servers", Some(&form))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/mcp-servers/notes"));
    let stored = t.manager.owned_by(&me().user).get("notes").await.unwrap();
    assert_eq!(stored.settings["url"], json!(URL));
    assert!(stored.settings.get("skills").is_none(), "{stored:?}");
    assert!(stored.settings.get("insecure").is_none(), "{stored:?}");
    assert!(
        t.names().await.is_empty(),
        "it is not a shared server: {:?}",
        t.names().await
    );

    // Its page lists it with the tool prefix an agent uses.
    let (_, html, _) = t.send_as(me(), Method::GET, "/mcp-servers", None).await;
    assert!(
        html.contains(r#"<a href="/mcp-servers/notes">notes</a>"#),
        "{html}"
    );
    let (status, html, _) = t
        .send_as(me(), Method::GET, "/mcp-servers/notes", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("<code>my_notes__&lt;tool&gt;</code>"),
        "{html}"
    );
    assert!(html.contains(URL), "{html}");

    // No one else has it: not another member, not the admin's list of shared servers.
    let (_, html, _) = t.send_as(bob(), Method::GET, "/mcp-servers", None).await;
    assert!(!html.contains("notes"), "{html}");
    let (_, html, _) = t
        .send_as(owner(), Method::GET, "/admin/mcp-servers", None)
        .await;
    assert!(!html.contains(r#"id="toolset-notes""#), "{html}");
    for (method, path) in [
        (Method::GET, "/mcp-servers/notes"),
        (Method::GET, "/mcp-servers/notes/edit"),
        (Method::GET, "/mcp-servers/notes/rename?new=wiki"),
        (Method::GET, "/mcp-servers/notes/remove"),
    ] {
        let (status, _, _) = t.send_as(bob(), method, path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    for path in [
        "/mcp-servers/notes/edit",
        "/mcp-servers/notes/rename",
        "/mcp-servers/notes/remove",
        "/mcp-servers/notes/restart",
    ] {
        let (status, _, _) = t
            .send_as(bob(), Method::POST, path, Some(&[("new", "wiki")]))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    assert!(t.manager.owned_by(&me().user).get("notes").await.is_ok());
    // The name is free for each member.
    let (status, _, _) = t
        .send_as(
            bob(),
            Method::POST,
            "/mcp-servers",
            Some(&add_form("notes")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // Editing replaces the settings and keeps the member on their own pages.
    let (status, html, _) = t
        .send_as(me(), Method::GET, "/mcp-servers/notes/edit", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"action="/mcp-servers/notes/edit""#),
        "{html}"
    );
    let updated_at = stored.updated_at.to_string();
    let edit = [
        ("updated_at", updated_at.as_str()),
        ("f.url", "https://mcp.example.invalid/v2"),
    ];
    let (status, _, location) = t
        .send_as(me(), Method::POST, "/mcp-servers/notes/edit", Some(&edit))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/mcp-servers/notes"));
    let stored = t.manager.owned_by(&me().user).get("notes").await.unwrap();
    assert_eq!(
        stored.settings["url"],
        json!("https://mcp.example.invalid/v2")
    );
    // Bob's server is untouched.
    let theirs = t.manager.owned_by(&bob().user).get("notes").await.unwrap();
    assert_eq!(theirs.settings["url"], json!(URL));

    // An agent of the member's that uses the server: ticking its box on the agent form writes
    // `my_notes__*`.
    let (status, html, _) = t
        .agents_as(&env, me(), Method::GET, "/agents/new", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"<input type="checkbox" name="tool:my_notes__*">"#),
        "{html}"
    );
    let create = [
        ("name", "Helper"),
        ("models", "fake/test-model"),
        ("tool:my_notes__*", "on"),
    ];
    let (status, _, location) = t
        .agents_as(&env, me(), Method::POST, "/agents", Some(&create))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/agents/helper"));
    assert!(
        read_agent(&env, "helper").contains(r#"tools = ["my_notes__*"]"#),
        "{}",
        read_agent(&env, "helper")
    );

    // Renaming previews the member's agents whose globs change, then rewrites them.
    let (status, html, _) = t
        .send_as(
            me(),
            Method::GET,
            "/mcp-servers/notes/rename?new=wiki",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"<a href="/agents/helper/edit">"#,
        "<code>my_notes__*</code> becomes <code>my_wiki__*</code>",
        r#"action="/mcp-servers/notes/rename""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    let (status, _, location) = t
        .send_as(
            me(),
            Method::POST,
            "/mcp-servers/notes/rename",
            Some(&[("new", "wiki")]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/mcp-servers/wiki"));
    assert!(
        read_agent(&env, "helper").contains(r#"tools = ["my_wiki__*"]"#),
        "{}",
        read_agent(&env, "helper")
    );
    // A name that another of the member's servers has is refused, and bob's `notes` is no
    // obstacle.
    let (status, _, _) = t
        .send_as(me(), Method::POST, "/mcp-servers", Some(&add_form("docs")))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, html, _) = t
        .send_as(me(), Method::POST, "/mcp-servers", Some(&add_form("DOCS")))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{html}");

    // Removing lists the agents that mention it, then removes it and its secrets.
    let (status, html, _) = t
        .send_as(me(), Method::GET, "/mcp-servers/wiki/remove", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"<a href="/agents/helper/edit">"#), "{html}");
    assert!(html.contains("<code>my_wiki__*</code>"), "{html}");
    let (status, _, location) = t
        .send_as(me(), Method::POST, "/mcp-servers/wiki/remove", Some(&[]))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/mcp-servers"));
    let mut left: Vec<String> = t
        .manager
        .owned_by(&me().user)
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|view| view.name)
        .collect();
    left.sort();
    assert_eq!(left, ["docs"]);
    assert!(t.manager.owned_by(&bob().user).get("notes").await.is_ok());
}

#[tokio::test]
async fn a_member_cannot_point_a_server_at_an_address_users_may_not_reach() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.set_members(&["guest"]);
    for (url, why) in [
        ("http://mcp.example.invalid/mcp", "https"),
        ("https://127.0.0.1/mcp", "127.0.0.1"),
        ("https://localhost/mcp", "localhost"),
        ("https://192.168.1.5/mcp", "192.168.1.5"),
        ("https://169.254.169.254/mcp", "169.254.169.254"),
    ] {
        let form = [("plugin", "mcp"), ("name", "bad"), ("f.url", url)];
        let (status, html, _) = t
            .send_as(me(), Method::POST, "/mcp-servers", Some(&form))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}\n{html}");
        // The reason says what is wrong, next to the box, and the box keeps what was typed.
        assert!(html.contains(why), "{url}: {why}\n{html}");
        assert!(html.contains(&format!(r#"value="{url}""#)), "{url}\n{html}");
    }
    assert!(
        t.manager
            .owned_by(&me().user)
            .list()
            .await
            .unwrap()
            .is_empty()
    );

    // Editing a server to such an address is refused the same way, and keeps the stored one.
    let (status, _, _) = t
        .send_as(me(), Method::POST, "/mcp-servers", Some(&add_form("ok")))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let edit = [("f.url", "https://10.0.0.1/mcp")];
    let (status, _, _) = t
        .send_as(me(), Method::POST, "/mcp-servers/ok/edit", Some(&edit))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let stored = t.manager.owned_by(&me().user).get("ok").await.unwrap();
    assert_eq!(stored.settings["url"], json!(URL));
}

#[tokio::test]
async fn a_member_may_use_an_instance_of_a_stdio_plugin_the_admin_configured() {
    let env = env().await;
    let t = env.toolsets(super::toolsets::FILES_FIELDS).await;
    t.set_members(&["guest"]);
    // The pick page offers the plugin; the form is the plugin's own fields.
    let (status, html, _) = t.send_as(me(), Method::GET, "/mcp-servers/new", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"<option value="files">files</option>"#),
        "{html}"
    );
    let (status, html, _) = t
        .send_as(me(), Method::GET, "/mcp-servers/new?plugin=files", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    for field in ["f.TOKEN", "f.MODE", "f.ORG"] {
        assert!(html.contains(field), "{field}\n{html}");
    }
    let form = [("plugin", "files"), ("name", "work"), ("f.TOKEN", "t-work")];
    let (status, _, location) = t
        .send_as(me(), Method::POST, "/mcp-servers", Some(&form))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/mcp-servers/work"));
    let view = t.manager.owned_by(&me().user).get("work").await.unwrap();
    assert_eq!(view.plugin, "files");
    assert!(t.names().await.is_empty());
    // The token is a secret of the member's, kept out of the page.
    let (_, html, _) = t
        .send_as(me(), Method::GET, "/mcp-servers/work", None)
        .await;
    assert!(!html.contains("t-work"), "{html}");
}

#[tokio::test]
async fn an_oauth_server_of_a_member_shows_its_own_callback_and_signs_only_that_member_in() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.set_members(&["guest", "bob"]);
    t.manager
        .owned_by(&me().user)
        .add(
            "mcp",
            "notes",
            settings(json!({
                "url": URL,
                "auth_method": "oauth",
                "oauth": { "client_id": "doozers" },
            })),
        )
        .await
        .unwrap();
    // A shared server of the same name is a different server.
    t.manager
        .add(
            "mcp",
            "notes",
            settings(json!({
                "url": "http://127.0.0.1:9/mcp",
                "auth_method": "oauth",
                "oauth": { "client_id": "shared" },
            })),
        )
        .await
        .unwrap();
    let id = t
        .manager
        .owned_by(&me().user)
        .get("notes")
        .await
        .unwrap()
        .id;

    // The redirect URI to register is on the page, in a read-only box with a copy button.
    let (_, html, _) = t
        .send_as(me(), Method::GET, "/mcp-servers/notes", None)
        .await;
    let callback = "/connections/my_notes/callback";
    for expected in [
        r#"<input id="callback" class="mono" readonly value=""#,
        r#"<button type="button" class="input-group-button" data-copy-from="callback""#,
        callback,
        "copy-button",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("/connections/notes/callback"), "{html}");

    // The Connections page lists the shared server by its name and the member's as `my_notes`,
    // each with its own routes.
    let (_, html, _) = t.send_as(me(), Method::GET, "/connections", None).await;
    for expected in [
        r#"<code>notes</code>"#,
        r#"<code>my_notes</code>"#,
        &format!(r#"href="/connections/notes/sign-in?csrf={CSRF}""#),
        &format!(r#"href="/connections/my_notes/sign-in?csrf={CSRF}""#),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    // Another member sees the shared one only.
    let (_, html, _) = t.send_as(bob(), Method::GET, "/connections", None).await;
    assert!(html.contains("<code>notes</code>"), "{html}");
    assert!(!html.contains("my_notes"), "{html}");
    // And can't reach the member's sign-in routes: for them `my_notes` is a server they don't have.
    let sign_in = format!("/connections/my_notes/sign-in?csrf={CSRF}");
    let (status, _, _) = t.send_as(bob(), Method::GET, &sign_in, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A callback needs a sign-in that bob started, and he can't start one.
    let (status, _, _) = t
        .send_as(
            bob(),
            Method::GET,
            "/connections/my_notes/callback?code=c&state=made-up",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let (status, _, _) = t
        .send_as(
            bob(),
            Method::POST,
            "/connections/my_notes/sign-out",
            Some(&[]),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Another sign-in's state can't finish this one.
    let (status, html, _) = t
        .send_as(
            me(),
            Method::GET,
            "/connections/my_notes/callback?code=c&state=made-up",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(html.contains("expired"), "{html}");
    // The sign-in link needs the token.
    let (status, _, _) = t
        .send_as(me(), Method::GET, "/connections/my_notes/sign-in", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Signed in, the member's tokens are in their own space under the instance's id, and signing
    // out deletes them and nothing else.
    let path = SecretPath::new(format!("users/guest/instances/{id}/oauth-token")).unwrap();
    t.secrets
        .put(&path, &crate::config::Secret::new("{}"), None)
        .await
        .unwrap();
    let (_, html, _) = t.send_as(me(), Method::GET, "/connections", None).await;
    assert!(
        html.contains(r#"action="/connections/my_notes/sign-out""#),
        "{html}"
    );
    assert!(
        html.contains(r#"aria-label="Sign out of my_notes">Sign out</button>"#),
        "{html}"
    );
    let (status, _, location) = t
        .send_as(
            me(),
            Method::POST,
            "/connections/my_notes/sign-out",
            Some(&[]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location.as_deref(),
        Some("/connections?signed_out=my_notes")
    );
    assert!(t.secrets.get(&path).await.unwrap().is_none());
}

#[tokio::test]
async fn only_the_agents_of_the_owner_have_a_box_for_a_members_server() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.set_members(&["guest", "bob"]);
    t.manager
        .owned_by(&me().user)
        .add("mcp", "notes", settings(json!({ "url": URL })))
        .await
        .unwrap();
    t.manager
        .owned_by(&bob().user)
        .add("mcp", "wiki", settings(json!({ "url": URL })))
        .await
        .unwrap();
    t.add_box("box").await;

    let has = |html: &str, entry: &str| html.contains(&format!(r#"name="tool:{entry}""#));
    // Each member's form has the shared servers and their own.
    let (_, mine, _) = t
        .agents_as(&env, me(), Method::GET, "/agents/new", None)
        .await;
    assert!(has(&mine, "box__*"), "{mine}");
    assert!(has(&mine, "my_notes__*"), "{mine}");
    assert!(!has(&mine, "my_wiki__*"), "{mine}");
    assert!(mine.contains("Your MCP servers"), "{mine}");
    let (_, bobs, _) = t
        .agents_as(&env, bob(), Method::GET, "/agents/new", None)
        .await;
    assert!(has(&bobs, "my_wiki__*"), "{bobs}");
    assert!(!has(&bobs, "my_notes__*"), "{bobs}");
    // The admin's new agent form has a global agent's boxes only.
    let admin = t.agent_form(&env).await;
    assert!(has(&admin, "box__*"), "{admin}");
    assert!(!has(&admin, "my_notes__*"), "{admin}");
    assert!(!admin.contains("Your MCP servers"), "{admin}");

    // Ticked, a box is ticked again when the agent is edited, and unticking it takes the entry out.
    let create = [
        ("name", "Helper"),
        ("models", "fake/test-model"),
        ("tool:box__*", "on"),
        ("tool:my_notes__*", "on"),
    ];
    let (status, _, _) = t
        .agents_as(&env, me(), Method::POST, "/agents", Some(&create))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        read_agent(&env, "helper").contains(r#"tools = ["box__*", "my_notes__*"]"#),
        "{}",
        read_agent(&env, "helper")
    );
    let (_, html, _) = t
        .agents_as(&env, me(), Method::GET, "/agents/helper/edit", None)
        .await;
    assert!(
        html.contains(r#"<input type="checkbox" name="tool:my_notes__*" checked>"#),
        "{html}"
    );
    // The admin editing the member's agent sees the owner's boxes, labeled as the owner's.
    let (_, html, _) = t
        .agents_as(
            &env,
            owner(),
            Method::GET,
            "/admin/agents/helper/edit",
            None,
        )
        .await;
    assert!(
        html.contains(r#"<input type="checkbox" name="tool:my_notes__*" checked>"#),
        "{html}"
    );
    assert!(html.contains("The owner's MCP servers"), "{html}");
    assert!(!has(&html, "my_wiki__*"), "{html}");
}

#[tokio::test]
async fn an_admin_lists_disables_enables_and_deletes_members_servers_and_no_member_can() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.set_members(&["guest", "bob"]);
    for who in [me(), bob()] {
        let (status, _, _) = t
            .send_as(who, Method::POST, "/mcp-servers", Some(&add_form("notes")))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    let guest_id = me().user;
    let state = || async { t.manager.owned_by(&guest_id).get("notes").await.unwrap() };

    // Listed with their owners, and nothing the owners typed.
    let (status, html) = t.get("/admin/mcp-servers").await;
    assert_eq!(status, StatusCode::OK);
    let (_, users) = html.split_once("Users' MCP servers").expect(&html);
    for expected in [
        r#"id="user-instance-guest-notes""#,
        r#"id="user-instance-bob-notes""#,
        "/admin/mcp-servers/users/guest/notes/disable",
        "/admin/mcp-servers/users/bob/notes/remove",
    ] {
        assert!(users.contains(expected), "{expected}\n{html}");
    }
    assert!(!users.contains("mcp.example.invalid"), "{html}");
    let (_, html, _) = t.send_as(me(), Method::GET, "/mcp-servers", None).await;
    assert!(!html.contains("Users' MCP servers"), "{html}");

    // Only an admin, with the token.
    for (method, action) in [
        (Method::GET, "remove"),
        (Method::POST, "disable"),
        (Method::POST, "enable"),
        (Method::POST, "remove"),
    ] {
        let path = format!("/admin/mcp-servers/users/guest/notes/{action}");
        for who in [me(), bob()] {
            let pairs: Option<&[(&str, &str)]> = (method == Method::POST).then_some(&[]);
            let (status, _, _) = t.send_as(who, method.clone(), &path, pairs).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
        if method == Method::POST {
            let response = call(
                t.router(Some(owner())),
                Method::POST,
                &path,
                &[],
                Some("csrf=wrong"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }
    }
    assert!(!state().await.admin_disabled);

    // Disabled: the owner's page says an admin did it, and her restart doesn't undo it.
    let (status, _, location) = t
        .post("/admin/mcp-servers/users/guest/notes/disable", &[])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location.as_deref(),
        Some("/admin/mcp-servers#user-instances")
    );
    assert!(state().await.admin_disabled);
    for path in ["/mcp-servers", "/mcp-servers/notes"] {
        let (_, html, _) = t.send_as(me(), Method::GET, path, None).await;
        assert!(
            html.contains(crate::instances::ADMIN_DISABLED),
            "{path}\n{html}"
        );
    }
    let (status, _, _) = t
        .send_as(me(), Method::POST, "/mcp-servers/notes/restart", Some(&[]))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(matches!(
        state().await.status,
        crate::instances::InstanceStatus::Disabled(ref reason) if reason == crate::instances::ADMIN_DISABLED
    ));
    let bobs = t.manager.owned_by(&bob().user).get("notes").await.unwrap();
    assert!(!bobs.admin_disabled);
    let (_, html) = t.get("/admin/mcp-servers").await;
    assert!(
        html.contains("/admin/mcp-servers/users/guest/notes/enable"),
        "{html}"
    );

    // Enabled, and then deleted as the owner's Remove does.
    let (status, _, _) = t
        .post("/admin/mcp-servers/users/guest/notes/enable", &[])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(!state().await.admin_disabled);
    let (status, html) = t.get("/admin/mcp-servers/users/guest/notes/remove").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Delete guest's notes?"), "{html}");
    let (status, _, location) = t
        .post("/admin/mcp-servers/users/guest/notes/remove", &[])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location.as_deref(),
        Some("/admin/mcp-servers#user-instances")
    );
    assert!(
        t.manager
            .owned_by(&guest_id)
            .list()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(t.manager.list_user_instances().await.unwrap().len(), 1);

    let (status, _, _) = t
        .post("/admin/mcp-servers/users/guest/notes/disable", &[])
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
