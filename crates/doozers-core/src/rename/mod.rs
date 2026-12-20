//! An instance name is how the config, commands, and routes refer to an instance, and it can
//! change (PLAN section 7.2). The plugin's data directory and the config are stored under it; the
//! database refers to the instance by id, so its rows, and the group memories in the agents'
//! memory databases, don't need to move. This module renames one ([`rename_instance`], behind
//! `doozers channel rename`, `doozers environment rename`, and `doozers toolset rename <old> <new>`).
//! A provider instance is a row the web UI renames while Doozers runs, with the instance manager
//! (`Docs/technical/instance-rename.md`), so this module refuses one ([`RenameError::Provider`]).
//!
//! Docs/technical/instance-rename.md describes what a name keys, the order of the steps, and what
//! a failure leaves behind.

mod dirs;
mod edit;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use doozers_store::{BoxError, InstanceRows, RenamedRows, Store, StoredToolset};
use doozers_types::Timestamp;

use crate::admin::InstanceLock;
use crate::config::{Kind, ToolsetSpec, is_valid_name, resolve_secret_key_file};
use crate::instances::RESERVED_NAME as RESERVED_TOOLSET_NAME;
use crate::paths::DataRoot;
use crate::secrets::{KeyFile, LocalSecrets, SecretPath, SecretProvider};
use crate::sessions::SystemClock;
use crate::toolsets::credentials;

pub use edit::GlobChange;
pub(crate) use edit::{ToolsetGlobs, rename_model_references, rewrite_toolset_globs};

/// What [`rename_instance`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameReport {
    /// The instance's kind.
    pub kind: Kind,
    /// The database rows that moved to the new name.
    pub rows: RenamedRows,
    /// Whether the `[<kind>.<old>]` table of `doozers.toml` was renamed. `false` when the operator
    /// had already renamed it by hand.
    pub config_table: bool,
    /// Whether the plugin's connection credentials (its `plugins` row and its secrets) moved to
    /// the new name. Only a remote channel or environment has them.
    pub plugin_credentials: bool,
    /// Whether the instance is a toolset stored in the database: its row was renamed (or
    /// already was, by a run that stopped early), and `doozers.toml` has no table to rename.
    pub stored_toolset: bool,
    /// How many `[[routes]]` of `doozers.toml` named the old channel instance. Doozers imports
    /// those once and then ignores them; they are rewritten so a file not yet imported (the first
    /// start after an upgrade) imports the new name, and a leftover block stays consistent. The
    /// routes Doozers stores moved with the database rows ([`RenamedRows::routes`]).
    pub legacy_routes: usize,
    /// The `agent.toml` files rewritten, with the number of references changed in each.
    pub agent_files: Vec<(PathBuf, usize)>,
    /// The directories and files moved, `(from, to)`.
    pub moved: Vec<(PathBuf, PathBuf)>,
}

/// A rename didn't happen.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RenameError {
    /// A name isn't `[a-zA-Z0-9-]+`.
    #[error("invalid instance name {name:?}: use only letters, digits, and `-`")]
    InvalidName {
        /// The name.
        name: String,
    },
    /// The instance is a provider, which the web UI renames while Doozers runs.
    #[error("provider instances are renamed on the Model providers page of the web UI")]
    Provider,
    /// The names are the same, or differ only in case.
    #[error(
        "{old:?} and {new:?} are the same name: instance names are compared ignoring case, \
         because a case-insensitive file system would give both one data directory"
    )]
    SameName {
        /// The old name.
        old: String,
        /// The new name.
        new: String,
    },
    /// The old name isn't configured as the kind and has no data of it.
    #[error("{}", unknown_instance_message(*.kind, .old, .elsewhere))]
    UnknownInstance {
        /// The kind being renamed.
        kind: Kind,
        /// The old name.
        old: String,
        /// The other kinds of which `doozers.toml` configures an instance with the old name.
        elsewhere: Vec<Kind>,
    },
    /// Both names are configured as the kind.
    #[error(
        "both [{kind}.{old}] and [{kind}.{new}] are in doozers.toml: remove or rename one of them \
         first; renaming never merges two instances"
    )]
    BothConfigured {
        /// The kind being renamed.
        kind: Kind,
        /// The old name.
        old: String,
        /// The new name.
        new: String,
    },
    /// The old name has data, but neither name is configured.
    #[error(
        "the {kind} {old:?} has data but is not configured, and neither is {new:?}: add it to \
         doozers.toml under the new name (`[{kind}.{new}]`, with the settings it had) and run this \
         command again to move the data"
    )]
    NotConfigured {
        /// The kind being renamed.
        kind: Kind,
        /// The old name.
        old: String,
        /// The new name.
        new: String,
    },
    /// The new name differs only in case from another configured instance of the kind.
    #[error(
        "{new:?} differs only in case from the configured {kind} {existing:?}; {kind} names are \
         unique ignoring case"
    )]
    CaseCollision {
        /// The kind being renamed.
        kind: Kind,
        /// The new name.
        new: String,
        /// The configured instance.
        existing: String,
    },
    /// A toolset stored in the database has the new name, which doozers.toml would gain.
    #[error(
        "{new:?} is the name of the toolset {existing:?} stored in the database; toolset names \
         are unique, ignoring case. Remove that toolset or choose another name"
    )]
    StoredToolset {
        /// The new name.
        new: String,
        /// The stored toolset's name.
        existing: String,
    },
    /// The stored toolset's secrets couldn't be read or moved. Nothing was changed.
    #[error("cannot move the stored toolset's secrets: {0}")]
    Secrets(String),
    /// A stored toolset can't have the new name: the web UI and the admin RPCs refuse it too.
    #[error("a stored toolset can't be named {new:?}: {reason}")]
    StoredToolsetName {
        /// The new name.
        new: String,
        /// Why.
        reason: String,
    },
    /// The new name is configured as the kind, so it can't take the data of the old one.
    #[error(
        "cannot rename the {kind} {old:?} to {new:?}: doozers.toml configures [{kind}.{new}], so \
         remove or rename that table first; renaming never merges two instances"
    )]
    NewIsConfigured {
        /// The kind being renamed.
        kind: Kind,
        /// The old name.
        old: String,
        /// The new name.
        new: String,
    },
    /// The new name already has data.
    #[error(
        "{new:?} already has data ({what}); renaming never merges two instances' data. Choose \
         another name, or move that data away first"
    )]
    NewHasData {
        /// The new name.
        new: String,
        /// Where the data is.
        what: String,
    },
    /// A file couldn't be read, or the configuration couldn't be edited.
    #[error("cannot rename in {}: {reason}", .path.display())]
    Edit {
        /// The file.
        path: PathBuf,
        /// Why.
        reason: String,
    },
    /// The data root couldn't be read.
    #[error("cannot read {}: {source}", .path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// Why.
        source: io::Error,
    },
    /// The database failed before any step was taken.
    #[error("database error: {0}")]
    Store(#[source] doozers_store::Error),
    /// A step failed. Everything done before it was undone, except what `undo_errors` lists.
    #[error("{}", failed_message(.step, .error, .undo_errors))]
    Failed {
        /// The step that failed.
        step: String,
        /// Why.
        error: String,
        /// Changes that couldn't be undone.
        undo_errors: Vec<String>,
    },
}

fn failed_message(step: &str, error: &str, undo_errors: &[String]) -> String {
    if undo_errors.is_empty() {
        format!("{step}: {error}. Nothing was changed.")
    } else {
        format!(
            "{step}: {error}. Undoing the earlier steps failed too, so the rename is partly \
             done; fix these by hand, then run the command again: {}",
            undo_errors.join("; ")
        )
    }
}

fn unknown_instance_message(kind: Kind, old: &str, elsewhere: &[Kind]) -> String {
    // Only a channel has routes, and only a channel's groups are under the agents' directories.
    let data = if kind == Kind::Channel {
        "no database rows or routes, no directory under data/channel/ or agents/*/groups/"
            .to_owned()
    } else {
        format!("no database rows, no directory under data/{kind}/")
    };
    let mut message = format!(
        "no {kind} named {old:?}: doozers.toml has no `[{kind}.{old}]` table and there is no {kind} \
         data under that name ({data})"
    );
    if !elsewhere.is_empty() {
        let tables: Vec<String> = elsewhere
            .iter()
            .map(|other| format!("`[{other}.{old}]`"))
            .collect();
        let commands: Vec<String> = elsewhere
            .iter()
            .map(|other| format!("`doozers {other} rename`"))
            .collect();
        message = format!(
            "{message} (doozers.toml has {}; use {})",
            tables.join(" and "),
            commands.join(" or ")
        );
    }
    message
}

/// Renames the `kind` instance `old` to `new`: the database rows, the directories, and the
/// instance's table and references in the configuration. The caller proves the core is stopped by
/// holding `lock`, the data root's single-instance lock.
///
/// `old` is the name in `doozers.toml` (`[<kind>.<old>]`), or, if the operator already renamed the
/// table by hand, the name the data of that kind still has; `new` must not have any data of that
/// kind. A toolset stored in the database (made in the web UI) is renamed too, when `kind` is
/// [`Kind::Toolset`] and `doozers.toml` doesn't configure `old`: its row is renamed instead of a
/// table, `old` may differ from the stored name in case, and `new` may differ from it in case
/// only. The database changes in one transaction (the instance's row gets the new name; nothing
/// else in it or in the memory databases names the instance), and the file changes happen inside
/// it before it commits. A failure at any step undoes the earlier ones and changes nothing.
///
/// Only `kind`'s rows, directories and references are looked at or changed. Another kind's
/// instance of the same name is a different instance and is left alone.
///
/// # Errors
///
/// A [`RenameError`]; every error but [`RenameError::Failed`] with `undo_errors` leaves the data
/// root as it was.
pub async fn rename_instance(
    root: &DataRoot,
    store: &Store,
    _lock: &InstanceLock,
    kind: Kind,
    old: &str,
    new: &str,
) -> Result<RenameReport, RenameError> {
    if kind == Kind::Provider {
        return Err(RenameError::Provider);
    }
    for name in [old, new] {
        if !is_valid_name(name) {
            return Err(RenameError::InvalidName {
                name: name.to_owned(),
            });
        }
    }
    if old == new {
        return Err(RenameError::SameName {
            old: old.to_owned(),
            new: new.to_owned(),
        });
    }

    let config_path = root.config_file();
    let config_text = fs::read_to_string(&config_path).map_err(|source| RenameError::Io {
        path: config_path.clone(),
        source,
    })?;
    let doc = edit::parse(&config_text).map_err(|e| RenameError::Edit {
        path: config_path.clone(),
        reason: e.to_string(),
    })?;
    let configured = edit::configured(&doc);
    // Whether `doozers.toml` configures `name` as an instance of `kind`. Another kind's instance of
    // the same name is another instance, so it is never looked at.
    let configured_as = |name: &str| configured.contains(&(kind, name.to_owned()));
    // The other kinds `doozers.toml` configures an instance named `name` of, for the error that
    // says `name` isn't an instance of `kind`.
    let elsewhere = |name: &str| -> Vec<Kind> {
        Kind::ALL
            .into_iter()
            .filter(|other| {
                // A provider has no command: it is renamed in the web UI.
                *other != kind
                    && *other != Kind::Provider
                    && configured.contains(&(*other, name.to_owned()))
            })
            .collect()
    };
    // A name that differs from `old` in case only is the same name, which is reported below.
    if let Some((_, existing)) = configured.iter().find(|(k, name)| {
        *k == kind
            && name.eq_ignore_ascii_case(new)
            && name != new
            && !name.eq_ignore_ascii_case(old)
    }) {
        return Err(RenameError::CaseCollision {
            kind,
            new: new.to_owned(),
            existing: existing.clone(),
        });
    }

    let stored = store.toolsets().await.map_err(RenameError::Store)?;
    let rows = store
        .instance_rows(kind)
        .await
        .map_err(RenameError::Store)?;
    let dirs = dirs::scan_dirs(root).map_err(|(path, source)| RenameError::Io { path, source })?;
    let kind_dirs = dirs::of_kind(&dirs, kind);
    // Routes name a channel instance without being data, but a name only they use is still worth
    // renaming.
    let routes = if kind == Kind::Channel {
        store.instance_routes().await.map_err(RenameError::Store)?
    } else {
        BTreeMap::new()
    };
    let has_data = |name: &str| {
        rows.contains_key(name) || kind_dirs.contains_key(name) || routes.contains_key(name)
    };

    // The stored toolsets are instances too. The row is renamed before the agents' files are
    // rewritten, so a run that stopped in between left the row with `new` and the agents' globs
    // with `old`; running the command again finishes it. The names are compared exactly, and a
    // rename that only changes the case can't be told from a finished one, so it isn't resumed.
    let stored_resumed = kind == Kind::Toolset
        && !configured_as(old)
        && !configured_as(new)
        && !old.eq_ignore_ascii_case(new)
        && stored.iter().any(|t| t.name == new)
        && !stored
            .iter()
            .any(|t| t.name != new && t.name.eq_ignore_ascii_case(old));
    // Unless `doozers.toml` configures `old`, a stored toolset of that name (ignoring case) is the
    // one to rename.
    let stored_old = if kind == Kind::Toolset && !configured_as(old) && !stored_resumed {
        stored.iter().find(|t| t.name.eq_ignore_ascii_case(old))
    } else {
        None
    };
    let stored_toolset = stored_old.is_some() || stored_resumed;
    let old_configured = configured_as(old);
    // From here on the name as stored.
    let old = stored_old.map_or(old, |row| row.name.as_str());
    // Names that differ only in case are the same name, but a stored toolset can change its case.
    if old == new || (old.eq_ignore_ascii_case(new) && !stored_toolset) {
        return Err(RenameError::SameName {
            old: old.to_owned(),
            new: new.to_owned(),
        });
    }
    if stored_old.is_some() && configured_as(new) {
        return Err(RenameError::NewIsConfigured {
            kind,
            old: old.to_owned(),
            new: new.to_owned(),
        });
    }
    // The rules a stored toolset's name has anywhere else. A resumed rename already passed them.
    if stored_old.is_some() && new.eq_ignore_ascii_case(RESERVED_TOOLSET_NAME) {
        return Err(RenameError::StoredToolsetName {
            new: new.to_owned(),
            reason: format!(
                "it is the address of the web form for a new toolset ({RESERVED_TOOLSET_NAME:?} \
                 in any case)"
            ),
        });
    }
    // A name a stored toolset has can't be given to a table of `doozers.toml` (which would take the
    // name from it at the next start), or to another stored toolset.
    if kind == Kind::Toolset
        && !configured_as(new)
        && !stored_resumed
        && let Some(existing) = stored.iter().find(|t| {
            t.name.eq_ignore_ascii_case(new) && stored_old.is_none_or(|row| row.name != t.name)
        })
    {
        return Err(RenameError::StoredToolset {
            new: new.to_owned(),
            existing: existing.name.clone(),
        });
    }

    if !stored_toolset {
        if old_configured {
            if configured_as(new) {
                return Err(RenameError::BothConfigured {
                    kind,
                    old: old.to_owned(),
                    new: new.to_owned(),
                });
            }
        } else if !has_data(old) {
            return Err(RenameError::UnknownInstance {
                kind,
                old: old.to_owned(),
                elsewhere: elsewhere(old),
            });
        } else if !configured_as(new) {
            return Err(RenameError::NotConfigured {
                kind,
                old: old.to_owned(),
                new: new.to_owned(),
            });
        }
    }

    // `new` must have no data. The one exception is a rename that stopped part-way and is run
    // again: the database still has rows under `old`, and some directories already moved.
    if rows.contains_key(new) {
        return Err(RenameError::NewHasData {
            new: new.to_owned(),
            what: describe_rows(rows.get(new).copied().unwrap_or_default()),
        });
    }
    // An interrupted run rewrote `doozers.toml` before it moved any directory, so only then are
    // directories already at their new path ours. While `old` is still configured as `kind`, a
    // directory named `new` belongs to something else. Rows and directories are per kind, so
    // `old` being configured as another kind doesn't matter.
    let resuming = rows.contains_key(old) && !configured_as(old);
    if let (Some(found), false) = (kind_dirs.get(new), resuming) {
        return Err(RenameError::NewHasData {
            new: new.to_owned(),
            what: describe_dirs(found),
        });
    }

    let plan = Plan::build(
        root,
        old,
        new,
        kind,
        (!stored_toolset).then_some(config_text.as_str()),
        &kind_dirs,
    )?;
    // A stored toolset that already has `new` is only a rename to finish if something is left
    // under `old`: data, or agents that still name it. Otherwise `old` is no instance.
    if stored_resumed && !has_data(old) && plan.files.is_empty() && plan.moves.is_empty() {
        return Err(RenameError::UnknownInstance {
            kind,
            old: old.to_owned(),
            elsewhere: elsewhere(old),
        });
    }
    // A stored toolset's secrets and the references to them move with its name.
    let secrets = match stored_old {
        Some(row) => StoredSecrets::plan(root, &config_text, store, row, new).await?,
        None => None,
    };
    // The row goes first, as `doozers.toml` is rewritten before the agents' files and directories.
    if let Some(row) = stored_old {
        rename_stored_toolset(store, row, new, secrets.as_ref()).await?;
    }
    // A memory database from before the groups' instances were ids names them, and is migrated
    // against the instance table as it is now: do it before the name changes.
    crate::memory_dbs::migrate_all(root, store, None)
        .await
        .map_err(RenameError::Store)?;
    // A remote plugin's connection credentials move with its name, after the stored toolset's row
    // (a plugin is never both).
    let credentials = PluginCredentials::plan(root, &config_text, store, kind, old, new).await?;
    if let Some(credentials) = &credentials {
        credentials.apply(store).await?;
    }
    let journal = Journal::default();
    let hook = {
        let (plan, journal) = (plan.clone(), journal.clone());
        move |_: &RenamedRows| -> Result<(), BoxError> {
            plan.apply(&journal).map_err(|(step, error)| {
                Box::new(Failure {
                    step,
                    error,
                    undo_errors: journal.undo(),
                }) as BoxError
            })
        }
    };
    let mut result = match store
        .rename_instance(kind, old, new, Timestamp::now(), hook)
        .await
    {
        Ok(rows) => Ok(RenameReport {
            kind,
            rows,
            plugin_credentials: credentials.is_some(),
            config_table: plan.config_table,
            stored_toolset,
            legacy_routes: plan.routes,
            agent_files: plan.agent_files.clone(),
            moved: plan
                .moves
                .iter()
                .map(|m| (m.from.clone(), m.to.clone()))
                .collect(),
        }),
        Err(doozers_store::Error::Hook(error)) => match error.downcast::<Failure>() {
            Ok(failure) => Err(RenameError::Failed {
                step: failure.step,
                error: failure.error,
                undo_errors: failure.undo_errors,
            }),
            Err(other) => Err(RenameError::Failed {
                step: "renaming".to_owned(),
                error: other.to_string(),
                undo_errors: journal.undo(),
            }),
        },
        Err(doozers_store::Error::Conflict(what)) => Err(RenameError::NewHasData {
            new: new.to_owned(),
            what,
        }),
        // A failure of the commit itself comes after the hook did its work.
        Err(error) => {
            let touched = !journal.is_untouched();
            Err(store_failure(error, touched, journal.undo()))
        }
    };
    if let (Some(row), Err(error)) = (stored_old, &mut result) {
        let mut notes: Vec<String> = store
            .toolset_restore(new, row)
            .await
            .err()
            .map(|e| format!("put the stored toolset {:?} back: {e}", row.name))
            .into_iter()
            .collect();
        if let Some(secrets) = &secrets {
            notes.extend(secrets.delete_copies().await);
        }
        if !notes.is_empty() {
            match error {
                RenameError::Failed { undo_errors, .. } => undo_errors.extend(notes),
                other => {
                    *other = RenameError::Failed {
                        step: "renaming the database rows".to_owned(),
                        error: other.to_string(),
                        undo_errors: notes,
                    };
                }
            }
        }
    }
    if let (Some(credentials), Err(error)) = (&credentials, &mut result) {
        let notes = credentials.undo(store).await;
        if !notes.is_empty() {
            match error {
                RenameError::Failed { undo_errors, .. } => undo_errors.extend(notes),
                other => {
                    *other = RenameError::Failed {
                        step: "renaming the database rows".to_owned(),
                        error: other.to_string(),
                        undo_errors: notes,
                    };
                }
            }
        }
    }
    if result.is_ok() {
        if let Some(secrets) = &secrets {
            secrets.delete_originals().await;
        }
        if let Some(credentials) = &credentials {
            credentials.delete_originals().await;
        }
    }
    result
}

/// Opens the local secret store with the key file `doozers.toml` (`config_text`) names.
async fn open_secrets(
    root: &DataRoot,
    config_text: &str,
    store: &Store,
) -> Result<LocalSecrets, RenameError> {
    let configured = toml::from_str::<toml::Table>(config_text)
        .ok()
        .and_then(|table| {
            table
                .get("core")?
                .get("secret_key_file")?
                .as_str()
                .map(PathBuf::from)
        });
    let key_file = KeyFile::new(root, &resolve_secret_key_file(root, configured.as_deref()));
    LocalSecrets::open(store.clone(), &key_file, Arc::new(SystemClock))
        .await
        .map_err(|error| RenameError::Secrets(error.to_string()))
}

/// What renaming a remote plugin does to its connection credentials ([`crate::plugins`]): the
/// `plugins` row and the secrets at `plugins/<kind>/<name>/...` are keyed by the plugin's name, so
/// they move with it. The secrets are copied to the new name's paths, the row is renamed, and the
/// old secrets are deleted once the whole rename is done; a failure puts the row back and deletes
/// the copies, as for a stored toolset's secrets.
struct PluginCredentials {
    kind: Kind,
    old: String,
    new: String,
    /// `None` until the secret store is opened: only a plugin with a row needs it.
    secrets: LocalSecrets,
    moves: Vec<(SecretPath, SecretPath)>,
}

impl PluginCredentials {
    /// The move for renaming the `kind` plugin `old` to `new`, or `None` if `old` has no stored
    /// credentials (or a run that stopped early already moved them).
    async fn plan(
        root: &DataRoot,
        config_text: &str,
        store: &Store,
        kind: Kind,
        old: &str,
        new: &str,
    ) -> Result<Option<Self>, RenameError> {
        if !matches!(kind, Kind::Channel | Kind::Environment) {
            return Ok(None);
        }
        let row = store.plugin(kind, old).await.map_err(RenameError::Store)?;
        if row.is_none() {
            return Ok(None);
        }
        // A name that differs only in case is the same plugin: the row only changes its spelling.
        if !old.eq_ignore_ascii_case(new)
            && store
                .plugin(kind, new)
                .await
                .map_err(RenameError::Store)?
                .is_some()
        {
            return Err(RenameError::Secrets(format!(
                "the {kind} plugin {new:?} has connection credentials already; a rename never \
                 merges two plugins"
            )));
        }
        let path = |name: &str, leaf: &str| {
            crate::plugins::secret_path(kind, name, leaf).map_err(RenameError::Secrets)
        };
        let secrets = open_secrets(root, config_text, store).await?;
        let mut moves = Vec::new();
        for leaf in crate::plugins::SECRET_LEAVES {
            let (from, to) = (path(old, leaf)?, path(new, leaf)?);
            if from != to {
                moves.push((from, to));
            }
        }
        Ok(Some(Self {
            kind,
            old: old.to_owned(),
            new: new.to_owned(),
            secrets,
            moves,
        }))
    }

    /// Copies each secret to its new path, then renames the row. A failure undoes what was done.
    async fn apply(&self, store: &Store) -> Result<(), RenameError> {
        let mut failure = None;
        for (from, to) in &self.moves {
            let copied = async {
                if let Some(value) = self.secrets.get(from).await? {
                    self.secrets.put(to, &value, None).await?;
                }
                Ok::<_, crate::secrets::SecretError>(())
            };
            if let Err(error) = copied.await {
                failure = Some(error.to_string());
                break;
            }
        }
        if failure.is_none()
            && let Err(error) = store
                .plugin_rename(self.kind, &self.old, &self.new, Timestamp::now())
                .await
        {
            failure = Some(error.to_string());
        }
        let Some(error) = failure else {
            return Ok(());
        };
        let undo_errors = self.delete_copies().await;
        Err(if undo_errors.is_empty() {
            RenameError::Secrets(error)
        } else {
            RenameError::Failed {
                step: "moving the plugin's connection credentials".to_owned(),
                error,
                undo_errors,
            }
        })
    }

    /// Puts the row back under the old name and deletes the copies. Returns what couldn't be undone.
    async fn undo(&self, store: &Store) -> Vec<String> {
        let mut errors: Vec<String> = store
            .plugin_rename(self.kind, &self.new, &self.old, Timestamp::now())
            .await
            .err()
            .map(|e| format!("put the plugin's connection credentials back: {e}"))
            .into_iter()
            .collect();
        errors.extend(self.delete_copies().await);
        errors
    }

    async fn delete_copies(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for (_, to) in &self.moves {
            if let Err(error) = self.secrets.delete(to).await {
                errors.push(format!("delete the copied secret {to}: {error}"));
            }
        }
        errors
    }

    /// Deletes the secrets at the old paths, once the rename is done.
    async fn delete_originals(&self) {
        for (from, _) in &self.moves {
            if let Err(error) = self.secrets.delete(from).await {
                tracing::warn!(secret = %from, %error, "cannot delete a renamed plugin's old secret");
            }
        }
    }
}

/// What renaming a stored toolset does to its secrets: where each one it owns moves, and the spec
/// with its references moved too.
struct StoredSecrets {
    secrets: LocalSecrets,
    moves: Vec<(SecretPath, SecretPath)>,
    /// The spec to store under the new name, if its references changed.
    spec: Option<String>,
}

impl StoredSecrets {
    /// The moves for renaming `row` to `new`, or `None` if the toolset owns no secret and its
    /// spec refers to none. Opens the secret store only if there are secrets to move, with the
    /// key file `doozers.toml` (`config_text`) names.
    async fn plan(
        root: &DataRoot,
        config_text: &str,
        store: &Store,
        row: &StoredToolset,
        new: &str,
    ) -> Result<Option<Self>, RenameError> {
        let old = row.name.as_str();
        let mut moves = Vec::new();
        for record in store
            .secret_records(None)
            .await
            .map_err(RenameError::Store)?
        {
            let Ok(path) = SecretPath::new(record.path.as_str()) else {
                continue;
            };
            // `moved` to the same name finds the paths the toolset owns.
            if credentials::legacy::moved(&path, old, old).is_none() {
                continue;
            }
            let Some(to) = credentials::legacy::moved(&path, old, new) else {
                return Err(RenameError::StoredToolsetName {
                    new: new.to_owned(),
                    reason: format!(
                        "the toolset's secrets can't be moved to it ({path}); a name starting \
                         with `-` can't name a secret"
                    ),
                });
            };
            if to != path {
                moves.push((path, to));
            }
        }
        let spec = ToolsetSpec::from_json(&row.spec)
            .ok()
            .map(|spec| (credentials::legacy::retarget(&spec, old, new), spec))
            .filter(|(moved, spec)| moved != spec)
            .map(|(moved, _)| serde_json::to_string(&moved))
            .transpose()
            .map_err(|error| RenameError::Secrets(error.to_string()))?;
        if moves.is_empty() && spec.is_none() {
            return Ok(None);
        }
        let secrets = open_secrets(root, config_text, store).await?;
        Ok(Some(Self {
            secrets,
            moves,
            spec,
        }))
    }

    /// Copies each secret to its new path. On a failure, deletes the copies made.
    async fn copy(&self) -> Result<(), RenameError> {
        for (from, to) in &self.moves {
            let copied = async {
                if let Some(value) = self.secrets.get(from).await? {
                    self.secrets.put(to, &value, None).await?;
                }
                Ok::<_, crate::secrets::SecretError>(())
            };
            if let Err(error) = copied.await {
                let undo_errors = self.delete_copies().await;
                return Err(if undo_errors.is_empty() {
                    RenameError::Secrets(error.to_string())
                } else {
                    RenameError::Failed {
                        step: "moving the stored toolset's secrets".to_owned(),
                        error: error.to_string(),
                        undo_errors,
                    }
                });
            }
        }
        Ok(())
    }

    /// Deletes the copies at the new paths. Returns what couldn't be deleted.
    async fn delete_copies(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for (_, to) in &self.moves {
            if let Err(error) = self.secrets.delete(to).await {
                errors.push(format!("delete the copied secret {to}: {error}"));
            }
        }
        errors
    }

    /// Deletes the secrets at the old paths, once the rename is done. A failure leaves a copy
    /// behind, which is logged.
    async fn delete_originals(&self) {
        for (from, _) in &self.moves {
            if let Err(error) = self.secrets.delete(from).await {
                tracing::warn!(secret = %from, %error, "cannot delete a renamed toolset's old secret");
            }
        }
    }
}

/// Renames the stored toolset `row` to `new`, with its secrets copied to the new name's paths and
/// its spec referring to them, and puts everything back if that fails part-way. The old secrets
/// are deleted once the whole rename is done.
async fn rename_stored_toolset(
    store: &Store,
    row: &StoredToolset,
    new: &str,
    secrets: Option<&StoredSecrets>,
) -> Result<(), RenameError> {
    if let Some(secrets) = secrets {
        secrets.copy().await?;
    }
    let mut current = row.name.as_str();
    let renamed = async {
        store
            .toolset_rename(&row.name, new, Timestamp::now())
            .await?;
        current = new;
        if let Some(spec) = secrets.and_then(|secrets| secrets.spec.as_deref()) {
            store
                .toolset_update(new, spec, None, Timestamp::now())
                .await?;
        }
        Ok::<_, doozers_store::Error>(())
    };
    match renamed.await {
        Ok(()) => Ok(()),
        Err(error) => {
            let mut undo_errors: Vec<String> = store
                .toolset_restore(current, row)
                .await
                .err()
                .map(|e| format!("put the stored toolset {:?} back: {e}", row.name))
                .into_iter()
                .collect();
            if let Some(secrets) = secrets {
                undo_errors.extend(secrets.delete_copies().await);
            }
            Err(store_failure(error, false, undo_errors))
        }
    }
}

/// The error for a database failure that isn't a refusal: [`RenameError::Store`] if no step had
/// been taken, else a failed step (the commit), with what couldn't be undone.
fn store_failure(
    error: doozers_store::Error,
    touched: bool,
    undo_errors: Vec<String>,
) -> RenameError {
    if touched || !undo_errors.is_empty() {
        RenameError::Failed {
            step: "committing the database".to_owned(),
            error: error.to_string(),
            undo_errors,
        }
    } else {
        RenameError::Store(error)
    }
}

fn describe_rows(rows: InstanceRows) -> String {
    format!(
        "{} sessions, {} inbox rows, {} outbox rows, {} workspaces, {} usage rows, {} known SSH hosts in the database",
        rows.sessions, rows.inbox, rows.outbox, rows.workspaces, rows.usage, rows.known_hosts
    )
}

fn describe_dirs(dirs: &[dirs::DataDir]) -> String {
    let paths: Vec<_> = dirs.iter().map(|d| d.path.display().to_string()).collect();
    format!("directories {}", paths.join(", "))
}

/// A step failed inside the database transaction; carried through the store's hook error.
#[derive(Debug)]
struct Failure {
    step: String,
    error: String,
    undo_errors: Vec<String>,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step, self.error)
    }
}

impl std::error::Error for Failure {}

/// A file whose text changes.
#[derive(Debug, Clone)]
struct StagedFile {
    path: PathBuf,
    original: String,
    text: String,
    /// References changed in it (for the report).
    changes: usize,
}

/// A directory or file that moves.
#[derive(Debug, Clone)]
struct Move {
    from: PathBuf,
    to: PathBuf,
}

/// Everything a rename will do to the files, decided before anything changes.
#[derive(Debug, Clone)]
struct Plan {
    /// `agent.toml` files first, `doozers.toml` last.
    files: Vec<StagedFile>,
    moves: Vec<Move>,
    /// The agent files in `files`, with the references changed in each.
    agent_files: Vec<(PathBuf, usize)>,
    config_table: bool,
    routes: usize,
}

impl Plan {
    fn build(
        root: &DataRoot,
        old: &str,
        new: &str,
        kind: Kind,
        config_text: Option<&str>,
        dirs: &BTreeMap<String, Vec<dirs::DataDir>>,
    ) -> Result<Self, RenameError> {
        let config_path = root.config_file();
        let edit_error = |path: &Path, e: edit::EditError| RenameError::Edit {
            path: path.to_owned(),
            reason: e.to_string(),
        };
        let mut files = Vec::new();

        // Agents that name the instance.
        let agents = root.agents_dir();
        for (_, dir) in sorted_dirs(&agents)? {
            let path = dir.join("agent.toml");
            let original = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => return Err(RenameError::Io { path, source }),
            };
            if let Some((text, changes)) = edit::rename_in_agent_toml(&original, kind, old, new)
                .map_err(|e| edit_error(&path, e))?
            {
                files.push(StagedFile {
                    path,
                    original,
                    text,
                    changes,
                });
            }
        }

        let agent_files = files.iter().map(|f| (f.path.clone(), f.changes)).collect();

        // The configuration last. A stored toolset has no table in it (`config_text` is `None`):
        // its row is renamed in the database.
        let (mut config_table, mut routes) = (false, 0);
        if let Some(config_text) = config_text {
            let doozers = edit::rename_in_doozers_toml(config_text, kind, old, new)
                .map_err(|e| edit_error(&config_path, e))?;
            let reparsed = edit::parse(&doozers.text).map_err(|e| edit_error(&config_path, e))?;
            let after = edit::configured(&reparsed);
            if !after.contains(&(kind, new.to_owned())) || after.contains(&(kind, old.to_owned())) {
                return Err(RenameError::Edit {
                    path: config_path,
                    reason: format!(
                        "could not rename [{kind}.{old}] to [{kind}.{new}] without changing \
                         anything else: it is written in a form this command doesn't edit; \
                         rename it by hand, then run the command again to move the data"
                    ),
                });
            }
            if doozers.text != config_text {
                files.push(StagedFile {
                    path: config_path,
                    original: config_text.to_owned(),
                    text: doozers.text,
                    changes: doozers.routes,
                });
            }
            (config_table, routes) = (doozers.table_renamed, doozers.routes);
        }

        let mut moves = Vec::new();
        for dir in dirs.get(old).into_iter().flatten() {
            let to = dir.path.with_file_name(new);
            if to.symlink_metadata().is_ok() {
                return Err(RenameError::NewHasData {
                    new: new.to_owned(),
                    what: describe_dirs(&[dirs::DataDir {
                        path: to,
                        kind: dir.kind,
                    }]),
                });
            }
            moves.push(Move {
                from: dir.path.clone(),
                to,
            });
        }
        // Disposable files named after the instance: moved if present, never a conflict.
        let cache = root.cache_dir();
        let describe = cache.join("describe").join(kind.as_str());
        let mut soft = vec![(
            describe.join(format!("{old}.json")),
            describe.join(format!("{new}.json")),
        )];
        if kind == Kind::Toolset {
            let tools = cache.join("toolsets");
            soft.push((
                tools.join(format!("{old}.json")),
                tools.join(format!("{new}.json")),
            ));
        }
        if let (Ok(from), Ok(to)) = (root.pid_file(kind, old), root.pid_file(kind, new)) {
            soft.push((from, to));
        }
        for (from, to) in soft {
            if from.symlink_metadata().is_ok() && to.symlink_metadata().is_err() {
                moves.push(Move { from, to });
            }
        }

        Ok(Self {
            agent_files,
            files,
            moves,
            config_table,
            routes,
        })
    }

    /// Does every step, recording each in `journal` as it completes. On failure returns the
    /// step's description and the error; the caller undoes the journal.
    fn apply(&self, journal: &Journal) -> Result<(), (String, String)> {
        for file in &self.files {
            write_atomic(&file.path, &file.text)
                .map_err(|e| (format!("rewriting {}", file.path.display()), e.to_string()))?;
            journal.push(Applied::File {
                path: file.path.clone(),
                original: file.original.clone(),
            });
        }
        for step in &self.moves {
            fs::rename(&step.from, &step.to).map_err(|e| {
                (
                    format!("moving {} to {}", step.from.display(), step.to.display()),
                    e.to_string(),
                )
            })?;
            journal.push(Applied::Move {
                from: step.from.clone(),
                to: step.to.clone(),
            });
        }
        Ok(())
    }
}

/// A completed step, enough to take it back.
#[derive(Debug)]
enum Applied {
    File { path: PathBuf, original: String },
    Move { from: PathBuf, to: PathBuf },
}

/// The steps taken so far, shared between the hook that takes them and the code that undoes them
/// when the commit after the hook fails.
#[derive(Debug, Clone, Default)]
struct Journal(Arc<Mutex<Vec<Applied>>>);

impl Journal {
    fn push(&self, step: Applied) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(step);
    }

    fn is_untouched(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// Takes every recorded step back, newest first, and returns what couldn't be undone.
    fn undo(&self) -> Vec<String> {
        let steps = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        let mut errors = Vec::new();
        for step in steps.into_iter().rev() {
            match step {
                Applied::File { path, original } => {
                    if let Err(e) = write_atomic(&path, &original) {
                        errors.push(format!("restore {}: {e}", path.display()));
                    }
                }
                Applied::Move { from, to } => {
                    if let Err(e) = fs::rename(&to, &from) {
                        errors.push(format!(
                            "move {} back to {}: {e}",
                            to.display(),
                            from.display()
                        ));
                    }
                }
            }
        }
        errors
    }
}

/// Replaces `path` with `contents` all at once (a temporary file in the same directory, renamed
/// over it), keeping its permissions.
fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(contents.as_bytes())?;
    file.as_file().sync_all()?;
    if let Ok(meta) = fs::metadata(path) {
        file.as_file().set_permissions(meta.permissions())?;
    }
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The sub-directories of `dir`, by name; none if `dir` doesn't exist.
fn sorted_dirs(dir: &Path) -> Result<Vec<(String, PathBuf)>, RenameError> {
    dirs::list_dirs(dir).map_err(|source| RenameError::Io {
        path: dir.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests;
