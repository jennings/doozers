//! The import of the stdio `[toolset.<name>]` tables and the stored MCP servers as instances.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use doozers_types::UserId;
use serde_json::json;

use super::*;
use crate::config::{LoadOptions, Purpose, Secret};
use crate::secrets::{KeyFile, LocalSecrets};
use crate::sessions::SystemClock;

const TABLES: &str = "[owner]\nidentities = [\"web:owner\"]\n\
    [toolset.files]\ncommand = \"/nonexistent/files\"\n\
    env = { TOKEN = { secret = \"gh\" }, MODE = \"slow\", LOG = \"debug\", \
    LEGACY = { env = \"LEGACY_VALUE\" }, ORG = { env = \"ORG_VALUE\" } }\n\
    [toolset.files.fields.TOKEN]\nsecret = true\n\
    [toolset.files.fields.MODE]\ndefault = \"fast\"\n\
    [toolset.files.fields.ORG]\nrequired = false\n\
    [toolset.shell]\ncommand = \"/nonexistent/shell\"\n";

struct Fixture {
    _dir: tempfile::TempDir,
    root: DataRoot,
    store: Store,
    secrets: Arc<dyn SecretProvider>,
    config: Config,
}

async fn fixture(tables: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = DataRoot::new(dir.path(), std::path::Path::new("/tmp")).unwrap();
    root.create_layout().unwrap();
    std::fs::write(root.config_file(), tables).unwrap();
    std::fs::write(
        root.secrets_file(),
        "gh = \"ghp-1\"\nclient = \"cs-1\"\nold = \"bearer-from-file\"\n",
    )
    .unwrap();
    std::fs::set_permissions(root.secrets_file(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let env = |name: &str| match name {
        "LEGACY_VALUE" => Some(OsString::from("legacy-1")),
        "ORG_VALUE" => Some(OsString::from("acme")),
        _ => None,
    };
    let config = Config::load_with(
        &root,
        &LoadOptions {
            env: &env,
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let store = Store::open(root.database_file()).await.unwrap();
    let secrets: Arc<dyn SecretProvider> = Arc::new(
        LocalSecrets::open(
            store.clone(),
            &KeyFile::new(&root, &root.secret_key_file()),
            Arc::new(SystemClock),
        )
        .await
        .unwrap(),
    );
    Fixture {
        _dir: dir,
        root,
        store,
        secrets,
        config,
    }
}

impl Fixture {
    async fn secret(&self, path: &str) -> Option<String> {
        self.secrets
            .get(&SecretPath::new(path).unwrap())
            .await
            .unwrap()
            .map(|secret| secret.expose().to_owned())
    }

    async fn stored(&self, name: &str, spec: serde_json::Value) {
        self.store
            .toolset_insert(name, &spec.to_string(), Timestamp::now())
            .await
            .unwrap();
    }

    async fn import(&self) -> ToolsetImport {
        import(&self.store, self.secrets.as_ref(), &self.config, &self.root)
            .await
            .unwrap()
    }

    async fn row(&self, name: &str) -> doozers_store::Instance {
        self.store
            .managed_instances(Kind::Toolset)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("no instance {name}"))
    }
}

#[tokio::test]
async fn a_stdio_table_becomes_an_instance_with_its_env_as_field_values() {
    let f = fixture(TABLES).await;
    // The server's data directory, which the import moves under the instance's id.
    let old_dir = f.root.plugin_data_dir(Kind::Toolset, "files").unwrap();
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(old_dir.join("state"), "kept").unwrap();

    let imported = f.import().await;
    assert_eq!(imported.imported, Some(2));

    let files = f.row("files").await;
    assert_eq!((files.plugin.as_str(), &files.owner), ("files", &None));
    // A text value of a field is a setting; a reference to a secret field is in the secret store;
    // a reference to a field that isn't a secret isn't imported (its value would be plain text);
    // an `env` entry no field declares stays with the plugin, unless it is a reference, which
    // nothing reads any more.
    assert_eq!(files.settings, json!({ "MODE": "slow" }));
    assert_eq!(
        f.secret(&format!("instances/{}/token", files.id))
            .await
            .as_deref(),
        Some("ghp-1")
    );
    assert!(!files.settings.to_string().contains("acme"));
    let plugin = &f.config.toolset_plugins["files"];
    let env: Vec<_> = plugin.server.env.keys().cloned().collect();
    assert_eq!(env, ["LOG"]);
    let references: Vec<_> = f
        .config
        .legacy_references
        .iter()
        .map(|reference| (reference.key.to_string(), reference.purpose))
        .collect();
    assert_eq!(
        references,
        [
            ("toolset.files.env.TOKEN".to_owned(), Purpose::Import),
            ("toolset.files.env.LEGACY".to_owned(), Purpose::Ignored),
            ("toolset.files.env.ORG".to_owned(), Purpose::Import),
        ]
    );

    let shell = f.row("shell").await;
    assert_eq!(
        (shell.plugin.as_str(), shell.settings),
        ("shell", json!({}))
    );

    // The data directory is keyed by the id now.
    let new_dir = f
        .root
        .plugin_data_dir(Kind::Toolset, &files.id.to_string())
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(new_dir.join("state")).unwrap(),
        "kept"
    );
    assert!(!old_dir.exists());

    // The entries a field declares are ignored after the first start, as text. The references
    // are warned about with the others, and not here.
    assert!(imported.warnings.is_empty(), "{:?}", imported.warnings);
    let again = f.import().await;
    assert_eq!(again.imported, None);
    assert_eq!(again.warnings.len(), 1, "{:?}", again.warnings);
    assert!(
        again.warnings[0].contains("env.MODE"),
        "{:?}",
        again.warnings
    );
}

#[tokio::test]
async fn a_reference_that_cannot_be_resolved_stops_the_import_and_loses_nothing() {
    // The secret `gh` is gone from `secrets.toml`: importing without it would drop the token.
    let f = fixture(TABLES).await;
    std::fs::write(f.root.secrets_file(), "client = \"cs-1\"\n").unwrap();
    let config = Config::load_with(
        &f.root,
        &LoadOptions {
            env: &|name| (name == "ORG_VALUE").then(|| "acme".into()),
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap();
    let error = import(&f.store, f.secrets.as_ref(), &config, &f.root)
        .await
        .unwrap_err();
    assert!(matches!(error, ImportError::Unresolved(_)), "{error}");
    assert!(
        error.to_string().contains("toolset.files.env.TOKEN"),
        "{error}"
    );
    // Nothing was recorded, so the next start imports it once the secret is back.
    assert!(!f.store.instances_imported(Kind::Toolset).await.unwrap());
    std::fs::write(f.root.secrets_file(), "gh = \"ghp-1\"\n").unwrap();
    let config = Config::load_with(
        &f.root,
        &LoadOptions {
            env: &|name| (name == "ORG_VALUE").then(|| "acme".into()),
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap();
    let imported = import(&f.store, f.secrets.as_ref(), &config, &f.root)
        .await
        .unwrap();
    assert_eq!(imported.imported, Some(2));
    let files = f.row("files").await;
    assert_eq!(
        f.secret(&format!("instances/{}/token", files.id))
            .await
            .as_deref(),
        Some("ghp-1")
    );
}

#[tokio::test]
async fn an_unresolved_reference_in_a_field_that_is_not_a_secret_does_not_stop_the_import() {
    // `ORG` is not a secret field, so its reference would be dropped even if it resolved.
    let f = fixture(TABLES).await;
    let config = Config::load_with(
        &f.root,
        &LoadOptions {
            env: &|_| None,
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap();
    let imported = import(&f.store, f.secrets.as_ref(), &config, &f.root)
        .await
        .unwrap();
    assert_eq!(imported.imported, Some(2));
    let files = f.row("files").await;
    assert_eq!(files.settings, json!({ "MODE": "slow" }));
    assert_eq!(
        f.secret(&format!("instances/{}/token", files.id))
            .await
            .as_deref(),
        Some("ghp-1")
    );
}

#[tokio::test]
async fn stored_remote_servers_keep_their_names_and_ids_and_move_their_credentials() {
    let f = fixture(TABLES).await;
    // A row that only names the instance, with history: the import adopts it, so the id stays.
    let named = f.store.ensure_instance(Kind::Toolset, "gh").await.unwrap();
    f.stored(
        "gh",
        json!({ "url": "https://api.example.com/mcp", "parallel": true, "deadline": "300000ms",
                "skills": ["/srv/skills"],
                "auth": { "bearer": { "secret": "toolsets/gh/bearer-token" } } }),
    )
    .await;
    f.stored(
        "Box",
        json!({ "url": "http://127.0.0.1:9/mcp", "insecure": true,
                "auth": { "basic": { "username": "alice", "password": "pw-literal" } } }),
    )
    .await;
    f.stored(
        "drive",
        json!({ "url": "https://drive.example.com/mcp",
                "auth": { "oauth": { "client_id": "doozers", "client_secret": { "secret": "client" },
                                     "scopes": ["read", "write"] } } }),
    )
    .await;
    f.stored(
        "old",
        json!({ "url": "https://old.example.com/mcp", "auth": { "bearer": { "secret": "old" } } }),
    )
    .await;
    let own = |path: &str| SecretPath::new(path).unwrap();
    f.secrets
        .put(
            &own("toolsets/gh/bearer-token"),
            &Secret::new("ghp-bearer"),
            None,
        )
        .await
        .unwrap();
    let owner = UserId::new("owner").unwrap();
    for (user, toolset, tokens) in [
        ("owner", "drive", "{\"t\":1}"),
        ("owner", "gh", "{\"t\":2}"),
    ] {
        let user = UserId::new(user).unwrap();
        f.secrets
            .put(
                &own(&format!("users/{user}/toolsets/{toolset}/oauth-token")),
                &Secret::new(tokens),
                Some(&user),
            )
            .await
            .unwrap();
    }

    let imported = f.import().await;
    assert_eq!(imported.imported, Some(6));

    let gh = f.row("gh").await;
    assert_eq!(gh.id, named.id, "the id is kept");
    assert_eq!(gh.plugin, "mcp");
    assert_eq!(
        gh.settings,
        json!({ "url": "https://api.example.com/mcp", "parallel": true, "deadline": "5m",
                "skills": ["/srv/skills"], "auth_method": "bearer" })
    );
    assert_eq!(
        f.secret(&format!("instances/{}/bearer_token", gh.id))
            .await
            .as_deref(),
        Some("ghp-bearer")
    );
    // The old paths are gone.
    assert_eq!(f.secret("toolsets/gh/bearer-token").await, None);

    // Basic authentication: the user name is a setting, and #230's password moves with it.
    let boxed = f.row("Box").await;
    assert_eq!(
        boxed.settings,
        json!({ "url": "http://127.0.0.1:9/mcp", "insecure": true,
                "basic": { "username": "alice" }, "auth_method": "basic" })
    );
    assert_eq!(
        f.secret(&format!("instances/{}/basic.password", boxed.id))
            .await
            .as_deref(),
        Some("pw-literal")
    );

    // A client secret that was a name in secrets.toml, and the old way of a bearer token.
    let drive = f.row("drive").await;
    assert_eq!(
        drive.settings,
        json!({ "url": "https://drive.example.com/mcp", "auth_method": "oauth",
                "oauth": { "client_id": "doozers", "scopes": ["read", "write"] } })
    );
    assert_eq!(
        f.secret(&format!("instances/{}/oauth.client_secret", drive.id))
            .await
            .as_deref(),
        Some("cs-1")
    );
    let old = f.row("old").await;
    assert_eq!(
        f.secret(&format!("instances/{}/bearer_token", old.id))
            .await
            .as_deref(),
        Some("bearer-from-file")
    );

    // Each user's tokens move to the instance's id, and the old ones go.
    for (toolset, id) in [("drive", drive.id), ("gh", gh.id)] {
        let path = format!("users/{owner}/instances/{id}/oauth-token");
        assert!(f.secret(&path).await.is_some(), "{toolset}");
        assert_eq!(
            f.secret(&format!("users/{owner}/toolsets/{toolset}/oauth-token"))
                .await,
            None
        );
    }
    // What the import replaced is gone, and nothing reads it again.
    assert!(f.store.toolsets().await.unwrap().is_empty());
    assert_eq!(f.import().await.imported, None);
}

#[tokio::test]
async fn a_stored_server_whose_name_an_instance_has_or_whose_spec_is_damaged_is_kept_and_reported()
{
    let f = fixture(TABLES).await;
    f.stored("Files", json!({ "url": "https://x.example/mcp" }))
        .await;
    f.stored("good", json!({ "url": "https://g.example/mcp" }))
        .await;
    f.store
        .toolset_insert("broken", "{ not json", Timestamp::now())
        .await
        .unwrap();

    let imported = f.import().await;
    assert_eq!(imported.imported, Some(3), "files, shell, good");
    // The table's instance has the name; the stored server and the damaged one stay where they
    // were.
    assert_eq!(f.row("files").await.plugin, "files");
    let left: Vec<_> = f
        .store
        .toolsets()
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(left, ["broken", "Files"]);
    assert_eq!(f.row("good").await.plugin, "mcp");

    // Each is reported, with how to fix it, in the warnings and for the page.
    let names: Vec<_> = imported
        .not_imported
        .iter()
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(names, ["broken", "Files"]);
    assert!(imported.not_imported[0].reason.contains("can't be read"));
    assert!(
        imported.not_imported[1]
            .reason
            .contains("Rename that instance")
    );
    for name in ["broken", "Files"] {
        assert!(
            imported
                .warnings
                .iter()
                .any(|w| w.contains(&format!("`{name}` isn't imported"))),
            "{name}: {:?}",
            imported.warnings
        );
    }

    // Every later start says it again, and imports nothing while the name is taken.
    let again = f.import().await;
    assert_eq!(again.imported, None);
    assert_eq!(again.not_imported, imported.not_imported);
    let said = again
        .warnings
        .iter()
        .filter(|w| w.contains("isn't imported"))
        .count();
    assert_eq!(said, 2, "{:?}", again.warnings);

    // Once the instance that has the name is gone, the next start imports the server.
    f.store
        .remove_instance(Kind::Toolset, "files", Timestamp::now())
        .await
        .unwrap();
    let later = f.import().await;
    assert_eq!(later.imported, Some(1));
    let names: Vec<_> = later.not_imported.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, ["broken"]);
    let files = f.row("Files").await;
    assert_eq!(files.plugin, "mcp");
    assert_eq!(files.settings, json!({ "url": "https://x.example/mcp" }));
    assert_eq!(f.store.toolsets().await.unwrap().len(), 1);
    assert_eq!(f.import().await.imported, None);
}

#[tokio::test]
async fn an_import_that_stopped_after_writing_secrets_is_redone() {
    let f = fixture(TABLES).await;
    let row = f
        .store
        .ensure_instance(Kind::Toolset, "files")
        .await
        .unwrap();
    let stale = SecretPath::new(format!("instances/{}/leftover", row.id)).unwrap();
    f.secrets
        .put(&stale, &Secret::new("old"), None)
        .await
        .unwrap();

    f.import().await;
    assert_eq!(
        f.secret(&format!("instances/{}/leftover", row.id)).await,
        None
    );
    assert_eq!(
        f.secret(&format!("instances/{}/token", row.id))
            .await
            .as_deref(),
        Some("ghp-1")
    );
}

#[tokio::test]
async fn a_data_directory_moves_with_the_import_and_stays_moved_when_the_import_is_redone() {
    let f = fixture(TABLES).await;
    let files = f
        .store
        .ensure_instance(Kind::Toolset, "files")
        .await
        .unwrap();
    let shell = f
        .store
        .ensure_instance(Kind::Toolset, "shell")
        .await
        .unwrap();
    let dir = |name: &str| f.root.plugin_data_dir(Kind::Toolset, name).unwrap();
    for name in ["files", "shell"] {
        std::fs::create_dir_all(dir(name)).unwrap();
        std::fs::write(dir(name).join("state"), name).unwrap();
    }

    // A run that stopped after moving one directory and before it stored the marker.
    move_data_dirs(&f.root, &[("files".to_owned(), files.id)]).await;
    assert!(!f.store.instances_imported(Kind::Toolset).await.unwrap());

    f.import().await;
    for (name, id) in [("files", files.id), ("shell", shell.id)] {
        assert!(!dir(name).exists(), "{name}");
        let moved = std::fs::read_to_string(dir(&id.to_string()).join("state")).unwrap();
        assert_eq!(moved, name);
    }
}

#[tokio::test]
async fn the_old_secrets_of_an_import_that_stopped_before_deleting_them_are_deleted_at_the_next_start()
 {
    let f = fixture(TABLES).await;
    let put = async |path: &str| {
        f.secrets
            .put(&SecretPath::new(path).unwrap(), &Secret::new("x"), None)
            .await
            .unwrap();
    };
    // `gone` was imported and its row deleted, but the commit was the last thing that happened.
    // `kept` is a stored server that stays in the table.
    put("toolsets/gone/bearer-token").await;
    put("users/owner/toolsets/gone/oauth-token").await;
    put("toolsets/kept/bearer-token").await;
    put("users/owner/toolsets/kept/oauth-token").await;
    f.stored("Kept", json!(5)).await;

    f.import().await;
    for path in [
        "toolsets/gone/bearer-token",
        "users/owner/toolsets/gone/oauth-token",
    ] {
        assert_eq!(f.secret(path).await, None, "{path}");
    }
    for path in [
        "toolsets/kept/bearer-token",
        "users/owner/toolsets/kept/oauth-token",
    ] {
        assert_eq!(f.secret(path).await.as_deref(), Some("x"), "{path}");
    }
}
