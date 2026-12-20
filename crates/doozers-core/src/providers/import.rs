//! The one-time import of the `[provider.<name>]` tables of `doozers.toml` as provider instances
//! in the database (PLAN section 11.2, `Docs/technical/instances.md`).
//!
//! On the first start each table's `config` becomes the global instance `<name>` of the plugin
//! `<name>`, so agents' models, usage history, and names stay as they were. The values of the
//! plugin's secret fields (`api_key`, `headers`) are written to the secret store at the new
//! instance's own paths, whether the table had them as text or as a reference to `secrets.toml`
//! or the environment (the configuration has resolved the reference already). A reference outside
//! the secret fields (`base_url = { env = "…" }`) isn't imported: its value would be plain text in
//! the settings, so the instance lacks the setting and a warning says to enter it on the Model
//! providers page. A key the provider doesn't know isn't imported, and is logged. The secrets are
//! written before the rows and their marker, which are one transaction, so a start that stops in
//! between redoes the import.
//!
//! The marker makes it run once. After it, `config` is ignored: Doozers logs a warning at every
//! start for each table that still has one, since changing it no longer changes the provider.

use std::fmt;
use std::path::Path;

use doozers_store::Store;
use doozers_types::{Kind, SettingProblem, Timestamp, validate_settings};
use serde_json::Value;
use tracing::warn;

use super::{extra_setting_keys, instance_fields, unknown_keys};
use crate::config::{Config, InstanceName, KeyPath, ProviderRuntime, UnknownKey};
use crate::instances::settings::{
    covers, dotted_key, remove, secret_path, secret_text, secrets_root, split, without_keys,
};
use crate::secrets::{SecretError, SecretProvider};

/// The import failed. Nothing was recorded, so the next start tries again.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImportError {
    /// The database failed.
    #[error("cannot import the providers of doozers.toml: {0}")]
    Store(#[from] doozers_store::Error),
    /// The secret store failed.
    #[error("cannot keep the secrets of the providers of doozers.toml: {0}")]
    Secrets(#[from] SecretError),
    /// A `{ secret }` or `{ env }` reference in a table that has to be imported can't be
    /// resolved. Its value would be lost, so nothing is imported until it is fixed.
    #[error(
        "cannot import the providers of doozers.toml: {0}; fix the reference or write the value \
         instead, then start again"
    )]
    Unresolved(String),
}

/// A `[provider.<name>] config` that `doozers.toml` still has after the import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredConfig {
    /// The table's name.
    pub name: InstanceName,
}

impl fmt::Display for IgnoredConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`[provider.{0}] config` in doozers.toml is ignored: the settings of the provider \
             `{0}` are kept in the database and changed on the Model providers page. Remove \
             `config` from the table",
            self.name
        )
    }
}

/// What [`import_tables`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProviderImport {
    /// How many instances this start imported: `None` if the import had run before.
    pub imported: Option<usize>,
    /// The tables whose `config` is ignored. Empty on the start that imported them.
    pub ignored: Vec<IgnoredConfig>,
}

/// Imports the provider tables of `config` if that never happened (recorded in `store`, the
/// secrets in `secrets`; `file` is `doozers.toml`, to place the keys it logs), and lists the `config` tables that are ignored.
///
/// # Errors
///
/// [`ImportError`] if the database or the secret store fails.
pub async fn import_tables(
    store: &Store,
    secrets: &dyn SecretProvider,
    config: &Config,
    file: &Path,
) -> Result<ProviderImport, ImportError> {
    let with_config = || {
        config.providers.values().filter(|table| {
            table
                .config
                .to_json()
                .as_object()
                .is_some_and(|c| !c.is_empty())
        })
    };
    if store.instances_imported(Kind::Provider).await? {
        return Ok(ProviderImport {
            imported: None,
            ignored: with_config()
                .map(|table| IgnoredConfig {
                    name: table.name.clone(),
                })
                .collect(),
        });
    }
    for table in config.providers.values() {
        if let Some(unresolved) = table.config.unresolved().first() {
            return Err(ImportError::Unresolved(unresolved.to_string()));
        }
    }
    // Only to give the keys positions; without the file they are logged without one.
    let source = || std::fs::read_to_string(file).unwrap_or_default();
    let mut rows = Vec::new();
    for table in config.providers.values() {
        // A provider plugin is new: it has no earlier settings to keep, and its instances are
        // added on the Model providers page.
        if !matches!(table.runtime, ProviderRuntime::BuiltIn) {
            continue;
        }
        let name = table.name.as_str();
        let Some(fields) = instance_fields(&table.component) else {
            warn!(
                provider = name,
                component = %table.component,
                "the provider isn't imported: this doozers has no such provider component; add \
                 it on the Model providers page",
            );
            continue;
        };
        // An instance that exists already isn't touched: nothing but this import adds one
        // before it has run, so this is a start that was interrupted after the rows.
        let row = store.ensure_instance(Kind::Provider, name).await?;
        if !row.plugin.is_empty() {
            continue;
        }
        let json = table.config.to_json();
        let (mut settings, secret_values) = split(&fields, &json);
        // A key the provider doesn't declare would disable the instance: it isn't imported.
        let declared = without_keys(&settings, extra_setting_keys(&table.component));
        for problem in validate_settings(&fields, &declared)
            .err()
            .unwrap_or_default()
            .iter()
            .filter(|problem| matches!(problem.problem, SettingProblem::Unknown))
        {
            remove(&mut settings, &problem.key);
        }
        // A reference outside the secret fields would put its resolved value in the row as plain
        // text, so the value isn't imported: the admin enters it on the page.
        for path in table.config.secret_paths() {
            let key = dotted_key(path);
            if fields
                .iter()
                .any(|field| field.secret && covers(&field.key, &key))
            {
                continue;
            }
            remove(&mut settings, &key);
            warn!(
                "{} is a reference outside the provider's secret settings, so its value isn't \
                 imported: enter the setting on the Model providers page",
                KeyPath::root()
                    .key("provider")
                    .key(name)
                    .key("config")
                    .join(path),
            );
        }
        // Logged like the unknown keys of the rest of `doozers.toml`, once: the import runs once.
        let at = KeyPath::root().key("provider").key(name).key("config");
        for key in unknown_keys(&table.component, &json) {
            warn!("{}", UnknownKey::new(file, &source(), at.join(&key)));
        }
        // What an interrupted earlier start left at this instance's paths isn't what this table
        // says now.
        if let Some(root) = secrets_root(None, row.id) {
            for stale in secrets.list(Some(&root)).await? {
                secrets.delete(&stale.path).await?;
            }
        }
        for (key, value) in &secret_values {
            let path = secret_path(None, row.id, key)
                .map_err(|reason| SecretError::Unavailable(reason.into()))?;
            secrets.put(&path, &secret_text(value), None).await?;
        }
        rows.push(doozers_store::NewInstance {
            name: name.to_owned(),
            plugin: name.to_owned(),
            settings: if settings.is_object() {
                settings
            } else {
                Value::Object(serde_json::Map::new())
            },
        });
    }
    let imported = store
        .instances_import(Kind::Provider, rows, Timestamp::now())
        .await?;
    Ok(ProviderImport {
        imported,
        ignored: Vec::new(),
    })
}

#[cfg(all(test, feature = "provider-anthropic", feature = "provider-openai"))]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::config::LoadOptions;
    use crate::paths::DataRoot;
    use crate::secrets::{KeyFile, LocalSecrets, SecretPath};
    use crate::sessions::SystemClock;

    const TABLES: &str = "[owner]\nidentities = [\"web:owner\"]\n\
        [provider.anthropic]\nconfig = { api_key = { secret = \"anthropic\" } }\n\
        [provider.router]\ncomponent = \"openai\"\n\
        config = { api_key = { env = \"ROUTER_KEY\" }, base_url = \"https://r.example/v1\", \
        headers = { X-Title = { env = \"ROUTER_TITLE\" } }, nope = 1 }\n\
        [provider.bare]\ncomponent = \"openai\"\n";

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        secrets: Arc<dyn SecretProvider>,
        config: Config,
        file: std::path::PathBuf,
    }

    async fn fixture() -> Fixture {
        fixture_of(TABLES).await
    }

    async fn fixture_of(tables: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), std::path::Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        std::fs::write(root.config_file(), tables).unwrap();
        std::fs::write(root.secrets_file(), "anthropic = \"sk-ant\"\n").unwrap();
        std::fs::set_permissions(root.secrets_file(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let env = |name: &str| match name {
            "ROUTER_KEY" => Some(OsString::from("sk-router")),
            "ROUTER_TITLE" => Some(OsString::from("Doozers")),
            "ROUTER_URL" => Some(OsString::from("https://env.example/v1")),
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
            file: root.config_file(),
            _dir: dir,
            store,
            secrets,
            config,
        }
    }

    async fn secret(fixture: &Fixture, id: doozers_store::InstanceId, key: &str) -> Option<String> {
        let path = SecretPath::new(format!("instances/{id}/{key}")).unwrap();
        let found = fixture.secrets.get(&path).await.unwrap();
        found.map(|secret| secret.expose().to_owned())
    }

    #[tokio::test]
    async fn the_tables_become_instances_with_their_secrets_from_secrets_toml_and_the_environment()
    {
        let f = fixture().await;
        let imported = import_tables(&f.store, f.secrets.as_ref(), &f.config, &f.file)
            .await
            .unwrap();
        assert_eq!(
            imported,
            ProviderImport {
                imported: Some(3),
                ignored: Vec::new()
            }
        );

        let rows = f.store.managed_instances(Kind::Provider).await.unwrap();
        let by_name = |name: &str| rows.iter().find(|row| row.name == name).unwrap().clone();
        let (anthropic, router, bare) = (by_name("anthropic"), by_name("router"), by_name("bare"));
        // The plugin is the table's name, and the settings are the declared ones that aren't
        // secrets: the key the provider doesn't know isn't imported.
        assert_eq!(anthropic.plugin, "anthropic");
        assert_eq!(router.plugin, "router");
        assert_eq!(anthropic.settings, json!({}));
        assert_eq!(
            router.settings,
            json!({ "base_url": "https://r.example/v1" })
        );
        assert_eq!(bare.settings, json!({}));
        // `secrets.toml`, the environment, and a table of environment references.
        assert_eq!(
            secret(&f, anthropic.id, "api_key").await.as_deref(),
            Some("sk-ant")
        );
        assert_eq!(
            secret(&f, router.id, "api_key").await.as_deref(),
            Some("sk-router")
        );
        assert_eq!(
            secret(&f, router.id, "headers").await.as_deref(),
            Some(r#"{"X-Title":"Doozers"}"#)
        );
        assert_eq!(secret(&f, bare.id, "api_key").await, None);
        assert!(
            !rows
                .iter()
                .any(|row| row.settings.to_string().contains("sk-"))
        );

        // Once: the second call imports nothing, and lists the tables that still have a `config`.
        let again = import_tables(&f.store, f.secrets.as_ref(), &f.config, &f.file)
            .await
            .unwrap();
        assert_eq!(again.imported, None);
        let ignored: Vec<_> = again.ignored.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(ignored, ["anthropic", "router"]);
        assert_eq!(
            f.store.managed_instances(Kind::Provider).await.unwrap(),
            rows
        );
    }

    #[tokio::test]
    async fn a_name_a_managed_instance_has_is_left_alone() {
        let f = fixture().await;
        let existing = f
            .store
            .instance_create(
                Kind::Provider,
                "router",
                "openai",
                &json!({}),
                Timestamp::now(),
            )
            .await
            .unwrap();
        let imported = import_tables(&f.store, f.secrets.as_ref(), &f.config, &f.file)
            .await
            .unwrap();
        assert_eq!(imported.imported, Some(2));
        let router = f.store.instance_by_id(existing.id).await.unwrap().unwrap();
        assert_eq!(
            (router.plugin.as_str(), router.settings),
            ("openai", json!({}))
        );
        assert_eq!(secret(&f, existing.id, "api_key").await, None);
    }

    /// A reference to anything but a secret field would leave its value in the row as plain text.
    #[tokio::test]
    async fn a_reference_outside_the_secret_fields_is_not_imported() {
        let f = fixture_of(
            "[owner]\nidentities = [\"web:owner\"]\n\
             [provider.router]\ncomponent = \"openai\"\n\
             config = { api_key = { env = \"ROUTER_KEY\" }, base_url = { env = \"ROUTER_URL\" } }\n",
        )
        .await;
        let imported = import_tables(&f.store, f.secrets.as_ref(), &f.config, &f.file)
            .await
            .unwrap();
        assert_eq!(imported.imported, Some(1));

        let rows = f.store.managed_instances(Kind::Provider).await.unwrap();
        let router = &rows[0];
        // The setting is missing, not stored as text, and the secret field is imported.
        assert_eq!(router.settings, json!({}));
        assert!(!router.settings.to_string().contains("env.example"));
        assert_eq!(
            secret(&f, router.id, "api_key").await.as_deref(),
            Some("sk-router")
        );
        assert_eq!(secret(&f, router.id, "base_url").await, None);
    }

    /// An import that stopped after writing its secrets leaves them where the retry looks, and the
    /// table may have changed since.
    #[tokio::test]
    async fn a_secret_an_interrupted_import_left_behind_is_removed() {
        let f = fixture().await;
        let row = f
            .store
            .ensure_instance(Kind::Provider, "anthropic")
            .await
            .unwrap();
        let old = SecretPath::new(format!("instances/{}/leftover", row.id)).unwrap();
        f.secrets
            .put(&old, &secret_text(&json!("sk-old")), None)
            .await
            .unwrap();

        import_tables(&f.store, f.secrets.as_ref(), &f.config, &f.file)
            .await
            .unwrap();

        assert_eq!(secret(&f, row.id, "leftover").await, None);
        assert_eq!(
            secret(&f, row.id, "api_key").await.as_deref(),
            Some("sk-ant")
        );
    }

    /// A reference that has no value would drop the secret, so the import waits for a fix.
    #[tokio::test]
    async fn a_reference_that_cannot_be_resolved_stops_the_import_and_records_nothing() {
        let f = fixture_of(
            "[owner]\nidentities = [\"web:owner\"]\n\
             [provider.anthropic]\nconfig = { api_key = { secret = \"missing\" } }\n",
        )
        .await;
        let error = import_tables(&f.store, f.secrets.as_ref(), &f.config, &f.file)
            .await
            .unwrap_err();
        assert!(matches!(error, ImportError::Unresolved(_)), "{error}");
        let message = error.to_string();
        assert!(
            message.contains("provider.anthropic.config.api_key"),
            "{message}"
        );
        assert!(message.contains("missing"), "{message}");
        // Nothing was recorded, so the next start imports it once the secret is back.
        assert!(!f.store.instances_imported(Kind::Provider).await.unwrap());
        assert!(
            f.store
                .managed_instances(Kind::Provider)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(f.secrets.list(None).await.unwrap().is_empty());
    }
}
