//! Remote-plugin credentials against a temporary database and secret store.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Mutex;

use super::*;
use crate::admin::PluginRuntime;
use crate::config::{InstanceName, LoadOptions};
use crate::paths::DataRoot;
use crate::secrets::{KeyFile, LocalSecrets};
use crate::sessions::SystemClock;

const MINIMAL: &str = "[owner]\nidentities = [\"web:owner\"]\n";

const REMOTE: &str =
    "[channel.mail]\ncomponent = \"email\"\naddress = \"https://mail.example.com:7443\"\n";

/// A data root with a database, a secret store, and a `doozers.toml`.
struct Home {
    dir: tempfile::TempDir,
    root: DataRoot,
    store: Store,
    secrets: Arc<LocalSecrets>,
}

impl Home {
    async fn new(doozers_toml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        let store = Store::open(root.database_file()).await.unwrap();
        let secrets = LocalSecrets::open(
            store.clone(),
            &KeyFile::new(&root, &root.secret_key_file()),
            Arc::new(SystemClock),
        )
        .await
        .unwrap();
        let home = Self {
            dir,
            root,
            store,
            secrets: Arc::new(secrets),
        };
        home.write("doozers.toml", doozers_toml);
        home
    }

    fn write(&self, name: &str, contents: &str) {
        std::fs::write(self.dir.path().join(name), contents).unwrap();
    }

    fn secrets_toml(&self, contents: &str) {
        self.write("secrets.toml", contents);
        std::fs::set_permissions(
            self.dir.path().join("secrets.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }

    fn config(&self) -> Arc<Config> {
        let options = LoadOptions {
            env: &|_| None,
            doozers_exe: None,
            ..LoadOptions::default()
        };
        Arc::new(Config::load_with(&self.root, &options).unwrap_or_else(|e| panic!("{e}")))
    }

    /// Makes this an install that ran before: `[owner]` was imported.
    async fn upgrading(&self) {
        self.store
            .users_import(None, Timestamp::now())
            .await
            .unwrap();
    }

    async fn try_open(&self) -> Result<Plugins, PluginsError> {
        Plugins::open(
            self.store.clone(),
            self.secrets.clone(),
            self.config(),
            Arc::new(SystemClock),
        )
        .await
    }

    async fn open(&self) -> Plugins {
        self.try_open().await.unwrap()
    }

    /// Whether the secret at `path` exists.
    async fn has(&self, path: &str) -> bool {
        self.secrets
            .metadata(&SecretPath::new(path).unwrap())
            .await
            .unwrap()
            .is_some()
    }

    async fn value(&self, path: &str) -> String {
        self.secrets
            .get(&SecretPath::new(path).unwrap())
            .await
            .unwrap()
            .unwrap()
            .expose()
            .to_owned()
    }
}

/// A plugin host that records the restarts it is asked for.
#[derive(Default)]
struct Restarts(Mutex<Vec<String>>);

impl PluginControl for Restarts {
    fn plugins(&self) -> Vec<PluginRuntime> {
        Vec::new()
    }

    fn restart(&self, kind: Kind, instance: &str) -> bool {
        self.0.lock().unwrap().push(format!("{kind}/{instance}"));
        true
    }
}

fn bearer(token: &str) -> ConnectionUpdate {
    ConnectionUpdate {
        bearer_token: Some(token.to_owned()),
        ..ConnectionUpdate::new(AuthMethod::Bearer)
    }
}

fn oauth(secret: Option<&str>) -> ConnectionUpdate {
    ConnectionUpdate {
        oauth: Some(OAuthUpdate {
            token_url: "https://auth.example.com/token".to_owned(),
            client_id: "doozers".to_owned(),
            client_secret: secret.map(str::to_owned),
            scopes: vec!["chat".to_owned(), " ".to_owned(), "admin".to_owned()],
        }),
        ..ConnectionUpdate::new(AuthMethod::OAuth)
    }
}

#[tokio::test]
async fn a_bearer_token_is_imported_from_doozers_toml_and_secrets_toml() {
    let home = Home::new(&format!(
        "{MINIMAL}{REMOTE}auth = {{ bearer = {{ secret = \"mail\" }} }}\n"
    ))
    .await;
    home.secrets_toml("mail = \"s3cret-token\"\n");
    let plugins = home.open().await;

    // The token is in the secret store, where the web UI's credentials are kept.
    assert_eq!(
        home.value("plugins/channel/mail/bearer-token").await,
        "s3cret-token"
    );
    assert_eq!(
        plugins.connection(Kind::Channel, "mail").await,
        Ok(Some(Auth::Bearer(Secret::new("s3cret-token"))))
    );
    let view = plugins.view(Kind::Channel, "mail").await.unwrap();
    assert_eq!(view.method, Some(AuthMethod::Bearer));
    assert!(view.bearer_token_set && !view.client_secret_set);
    assert!(!view.needs_credentials());
    // The first start has nothing to warn about.
    assert!(plugins.ignored_auth().is_empty());

    // The row holds no secret.
    let row = home
        .store
        .plugin(Kind::Channel, "mail")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.connection, r#"{"auth":"bearer"}"#);
}

#[tokio::test]
async fn oauth_client_credentials_are_imported() {
    let home = Home::new(&format!(
        "{MINIMAL}{REMOTE}auth = {{ oauth = {{ token_url = \"https://auth.example.com/token\", \
         client_id = \"doozers\", client_secret = {{ secret = \"mail-oauth\" }}, \
         scopes = [\"chat\", \"admin\"] }} }}\n\
         [environment.docker]\naddress = \"http://127.0.0.1:7443\"\n"
    ))
    .await;
    home.secrets_toml("mail-oauth = \"client-secret\"\n");
    home.upgrading().await;
    let plugins = home.open().await;

    assert_eq!(
        home.value("plugins/channel/mail/oauth-client-secret").await,
        "client-secret"
    );
    let Ok(Some(Auth::OAuth(credentials))) = plugins.connection(Kind::Channel, "mail").await else {
        panic!("{:?}", plugins.connection(Kind::Channel, "mail").await)
    };
    assert_eq!(
        credentials.token_url.as_str(),
        "https://auth.example.com/token"
    );
    assert_eq!(credentials.client_id, "doozers");
    assert_eq!(credentials.client_secret.expose(), "client-secret");
    assert_eq!(credentials.scopes, ["chat", "admin"]);
    let view = plugins.view(Kind::Channel, "mail").await.unwrap();
    assert_eq!(view.method, Some(AuthMethod::OAuth));
    assert_eq!(view.token_url, "https://auth.example.com/token");
    assert_eq!(view.client_id, "doozers");
    assert!(view.client_secret_set && !view.bearer_token_set);

    // A table with no `auth` is imported as "no authentication", which is how it connected before
    // (this install has run before).
    assert_eq!(
        plugins.connection(Kind::Environment, "docker").await,
        Ok(None)
    );
    let view = plugins.view(Kind::Environment, "docker").await.unwrap();
    assert_eq!(view.method, Some(AuthMethod::None));
    assert!(!view.needs_credentials());
}

#[tokio::test]
async fn a_remote_plugin_with_no_credentials_is_not_connected_and_says_why() {
    let home = Home::new(&format!("{MINIMAL}{REMOTE}")).await;
    // The import ran before this table was added: it has no row.
    home.store
        .plugins_import(Vec::new(), Timestamp::now())
        .await
        .unwrap();
    let plugins = home.open().await;

    let error = plugins.connection(Kind::Channel, "mail").await.unwrap_err();
    let ConnectionError::NeedsCredentials(reason) = &error else {
        panic!("{error:?}")
    };
    assert!(
        reason.starts_with("needs connection credentials"),
        "{reason}"
    );
    assert!(reason.contains("Admin → Plugins"), "{reason}");
    let view = plugins.view(Kind::Channel, "mail").await.unwrap();
    assert_eq!(view.method, None);
    assert!(view.needs_credentials());

    // A method whose secret was deleted needs credentials too, whatever the row says.
    plugins
        .set(Kind::Channel, "mail", bearer("t0ken"), None)
        .await
        .unwrap();
    home.secrets
        .delete(&SecretPath::new("plugins/channel/mail/bearer-token").unwrap())
        .await
        .unwrap();
    let error = plugins.connection(Kind::Channel, "mail").await.unwrap_err();
    assert!(
        matches!(&error, ConnectionError::NeedsCredentials(reason) if reason.contains("bearer token is missing")),
        "{error:?}"
    );
    assert!(
        plugins
            .view(Kind::Channel, "mail")
            .await
            .unwrap()
            .needs_credentials()
    );
}

#[tokio::test]
async fn auth_left_in_doozers_toml_is_ignored_with_a_warning_after_the_import() {
    let home = Home::new(&format!(
        "{MINIMAL}{REMOTE}auth = {{ bearer = \"first\" }}\n"
    ))
    .await;
    assert!(home.open().await.ignored_auth().is_empty());

    // The next start, with another token in the file (and one in a table added since).
    home.write(
        "doozers.toml",
        &format!(
            "{MINIMAL}{REMOTE}auth = {{ bearer = \"second\" }}\n\
             [channel.late]\ncomponent = \"irc\"\naddress = \"https://late.example.com\"\n\
             auth = {{ bearer = \"late\" }}\n"
        ),
    );
    let plugins = home.open().await;
    assert_eq!(
        plugins.connection(Kind::Channel, "mail").await,
        Ok(Some(Auth::Bearer(Secret::new("first")))),
        "the file's `auth` is not read again"
    );
    assert!(matches!(
        plugins.connection(Kind::Channel, "late").await,
        Err(ConnectionError::NeedsCredentials(_))
    ));
    let keys: Vec<String> = plugins
        .ignored_auth()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert!(
        keys[0].starts_with("doozers.toml: channel.late.auth is ignored"),
        "{keys:?}"
    );
    assert!(
        keys[1].starts_with("doozers.toml: channel.mail.auth is ignored"),
        "{keys:?}"
    );
    assert!(keys[1].contains("web UI"), "{keys:?}");

    // Once imported, an `auth` that can't be resolved doesn't stop the start: it's ignored too.
    home.write(
        "doozers.toml",
        &format!("{MINIMAL}{REMOTE}auth = {{ bearer = {{ secret = \"gone\" }} }}\n"),
    );
    let plugins = home.open().await;
    assert_eq!(plugins.ignored_auth().len(), 1);
}

#[tokio::test]
async fn an_auth_that_cant_be_imported_fails_the_first_start_and_imports_nothing() {
    let home = Home::new(&format!(
        "{MINIMAL}{REMOTE}auth = {{ bearer = {{ secret = \"gone\" }} }}\n"
    ))
    .await;
    let error = home.try_open().await.unwrap_err();
    let PluginsError::Import { key, reason } = &error else {
        panic!("{error:?}")
    };
    assert_eq!(key, "channel.mail.auth");
    assert!(reason.contains("gone"), "{reason}");
    assert!(!home.store.plugins_imported().await.unwrap());
    assert!(home.store.plugins().await.unwrap().is_empty());

    // Fixing the file lets the next start import it.
    home.secrets_toml("gone = \"back\"\n");
    let plugins = home.open().await;
    assert_eq!(
        plugins.connection(Kind::Channel, "mail").await,
        Ok(Some(Auth::Bearer(Secret::new("back"))))
    );
}

#[tokio::test]
async fn a_remote_provider_plugin_has_credentials_too() {
    let home = Home::new(&format!(
        "{MINIMAL}[provider.far]\ncomponent = \"echo\"\naddress = \"https://far.example.com:7443\"\n"
    ))
    .await;
    let plugins = home.open().await;
    let host = Arc::new(Restarts::default());
    plugins.reconnect_through(Arc::downgrade(&host) as Weak<dyn PluginControl>);

    // It has no credentials until an admin sets them.
    assert!(plugins.connection(Kind::Provider, "far").await.is_err());
    plugins
        .set(Kind::Provider, "far", bearer("tok"), None)
        .await
        .unwrap();
    assert_eq!(
        plugins.connection(Kind::Provider, "far").await,
        Ok(Some(Auth::Bearer(Secret::new("tok"))))
    );
    assert_eq!(home.value("plugins/provider/far/bearer-token").await, "tok");
    assert_eq!(*host.0.lock().unwrap(), ["provider/far"]);
}

#[tokio::test]
async fn a_credential_change_stores_the_secret_and_reconnects_the_plugin() {
    let home = Home::new(&format!("{MINIMAL}{REMOTE}")).await;
    let plugins = home.open().await;
    let host = Arc::new(Restarts::default());
    plugins.reconnect_through(Arc::downgrade(&host) as Weak<dyn PluginControl>);
    let by = UserId::new("owner").unwrap();

    plugins
        .set(Kind::Channel, "MAIL", bearer("new-token"), Some(&by))
        .await
        .unwrap();
    assert_eq!(
        plugins.connection(Kind::Channel, "mail").await,
        Ok(Some(Auth::Bearer(Secret::new("new-token"))))
    );
    let meta = home
        .secrets
        .metadata(&SecretPath::new("plugins/channel/mail/bearer-token").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.updated_by, Some(by.clone()));
    // The plugin host is asked to reconnect the plugin, by its name in doozers.toml.
    assert_eq!(*host.0.lock().unwrap(), ["channel/mail"]);

    // A blank token keeps the stored one; a new one replaces it. Each change reconnects.
    plugins
        .set(
            Kind::Channel,
            "mail",
            ConnectionUpdate::new(AuthMethod::Bearer),
            Some(&by),
        )
        .await
        .unwrap();
    assert_eq!(
        home.value("plugins/channel/mail/bearer-token").await,
        "new-token"
    );
    plugins
        .set(Kind::Channel, "mail", bearer("newer"), Some(&by))
        .await
        .unwrap();
    assert_eq!(
        home.value("plugins/channel/mail/bearer-token").await,
        "newer"
    );
    assert_eq!(host.0.lock().unwrap().len(), 3);

    // Switching to OAuth deletes the token and keeps nothing the method doesn't use.
    plugins
        .set(Kind::Channel, "mail", oauth(Some("cs")), Some(&by))
        .await
        .unwrap();
    assert!(!home.has("plugins/channel/mail/bearer-token").await);
    assert_eq!(
        home.value("plugins/channel/mail/oauth-client-secret").await,
        "cs"
    );
    let view = plugins.view(Kind::Channel, "mail").await.unwrap();
    assert_eq!(view.method, Some(AuthMethod::OAuth));
    assert_eq!(view.scopes, ["chat", "admin"]);
    // A blank client secret keeps it, and `None` removes both.
    plugins
        .set(Kind::Channel, "mail", oauth(None), Some(&by))
        .await
        .unwrap();
    assert_eq!(
        home.value("plugins/channel/mail/oauth-client-secret").await,
        "cs"
    );
    plugins
        .set(
            Kind::Channel,
            "mail",
            ConnectionUpdate::new(AuthMethod::None),
            Some(&by),
        )
        .await
        .unwrap();
    assert!(!home.has("plugins/channel/mail/oauth-client-secret").await);
    assert_eq!(plugins.connection(Kind::Channel, "mail").await, Ok(None));
    assert_eq!(host.0.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn values_that_are_not_valid_change_nothing() {
    let home = Home::new(&format!("{MINIMAL}{REMOTE}")).await;
    let plugins = home.open().await;
    let host = Arc::new(Restarts::default());
    plugins.reconnect_through(Arc::downgrade(&host) as Weak<dyn PluginControl>);
    plugins
        .set(Kind::Channel, "mail", bearer("good"), None)
        .await
        .unwrap();
    host.0.lock().unwrap().clear();

    let bad_oauth = |change: fn(&mut OAuthUpdate)| {
        let mut update = oauth(Some("cs"));
        change(update.oauth.as_mut().unwrap());
        update
    };
    let cases = [
        (ConnectionUpdate::new(AuthMethod::OAuth), "token_url"),
        (bad_oauth(|o| o.token_url = "  ".into()), "token_url"),
        (bad_oauth(|o| o.token_url = "ftp://x".into()), "token_url"),
        (
            bad_oauth(|o| o.token_url = "http://auth.example.com/t".into()),
            "token_url",
        ),
        (bad_oauth(|o| o.client_id = " ".into()), "client_id"),
        (bad_oauth(|o| o.client_secret = None), "client_secret"),
        (bearer("two\nlines"), "bearer_token"),
    ];
    for (update, field) in cases {
        let error = plugins
            .set(Kind::Channel, "mail", update, None)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, PluginsError::Invalid { field: f, .. } if *f == field),
            "{field}: {error:?}"
        );
    }
    // A bearer token with none stored is refused too.
    let other = Home::new(&format!("{MINIMAL}{REMOTE}")).await;
    let error = other
        .open()
        .await
        .set(
            Kind::Channel,
            "mail",
            ConnectionUpdate::new(AuthMethod::Bearer),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            PluginsError::Invalid {
                field: "bearer_token",
                ..
            }
        ),
        "{error:?}"
    );

    // Nothing was changed or reconnected, and no reason quotes a credential.
    assert_eq!(
        plugins.connection(Kind::Channel, "mail").await,
        Ok(Some(Auth::Bearer(Secret::new("good"))))
    );
    assert!(host.0.lock().unwrap().is_empty());
    let error = plugins
        .set(Kind::Channel, "mail", bearer("two\nlines"), None)
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("two"), "{error}");
}

#[tokio::test]
async fn only_remote_plugins_have_credentials() {
    let home = Home::new(&format!(
        "{MINIMAL}{REMOTE}[channel.libera]\ncomponent = \"irc\"\n[provider.anthropic]\n\
         [toolset.files]\ncommand = \"/x\"\n"
    ))
    .await;
    let plugins = home.open().await;
    for (kind, name) in [
        (Kind::Channel, "libera"),
        (Kind::Channel, "web"),
        (Kind::Channel, "nope"),
        (Kind::Environment, "mail"),
        (Kind::Provider, "anthropic"),
        (Kind::Toolset, "files"),
    ] {
        let error = plugins
            .set(kind, name, ConnectionUpdate::new(AuthMethod::None), None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, PluginsError::NotRemote { .. }),
            "{kind} {name}: {error:?}"
        );
        let error = plugins.view(kind, name).await.unwrap_err();
        assert!(
            matches!(error, PluginsError::NotRemote { .. }),
            "{kind} {name}: {error:?}"
        );
    }
    assert!(
        home.store
            .plugins()
            .await
            .unwrap()
            .iter()
            .all(|p| p.name == "mail")
    );
}

#[test]
fn updates_never_show_their_secrets() {
    let update = ConnectionUpdate {
        bearer_token: Some("tok-123456".into()),
        ..oauth(Some("sec-123456"))
    };
    let shown = format!("{update:?}");
    assert!(!shown.contains("123456"), "{shown}");
    assert!(shown.contains("<redacted>"), "{shown}");
}

#[test]
fn a_plugin_that_cant_name_a_secret_says_so() {
    assert_eq!(
        secret_path(Kind::Channel, "Mail", "bearer-token")
            .unwrap()
            .as_str(),
        "plugins/channel/mail/bearer-token"
    );
    let reason = secret_path(Kind::Channel, "-mail", "bearer-token").unwrap_err();
    assert!(reason.contains("starts with `-`"), "{reason}");
    assert!(InstanceName::new("-mail").is_ok());
}

#[tokio::test]
async fn a_table_without_auth_imports_as_no_authentication_only_when_upgrading() {
    let toml = format!("{MINIMAL}{REMOTE}");

    // A fresh install has no credentials for it yet: no row, so it isn't connected.
    let fresh = Home::new(&toml).await;
    let plugins = fresh.open().await;
    assert!(fresh.store.plugins().await.unwrap().is_empty());
    assert!(matches!(
        plugins.connection(Kind::Channel, "mail").await,
        Err(ConnectionError::NeedsCredentials(_))
    ));
    assert!(
        plugins
            .view(Kind::Channel, "mail")
            .await
            .unwrap()
            .needs_credentials()
    );
    // The import ran: the table is not imported later, and an `auth` added now is ignored.
    assert!(fresh.store.plugins_imported().await.unwrap());

    // An install that ran before connected without authentication, so it keeps doing that.
    let upgraded = Home::new(&toml).await;
    upgraded.upgrading().await;
    let plugins = upgraded.open().await;
    assert_eq!(plugins.connection(Kind::Channel, "mail").await, Ok(None));

    // A table with `auth` imports on either.
    let fresh = Home::new(&format!("{toml}auth = {{ bearer = \"t0ken-1\" }}\n")).await;
    let plugins = fresh.open().await;
    assert_eq!(
        plugins.connection(Kind::Channel, "mail").await,
        Ok(Some(Auth::Bearer(Secret::new("t0ken-1"))))
    );
}
