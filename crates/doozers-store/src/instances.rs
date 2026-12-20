//! Plugin instances in the database (PLAN 7.2): the `instances` table, which gives every instance
//! an id that is never reused, and the rows that refer to it.
//!
//! Names are what people see, and they can change (`doozers <kind> rename`). Rows that belong to
//! an instance refer to its id, so a rename is one update of one row, and a removed instance keeps
//! a tombstone (`deleted_at`) so its history keeps its key and its name is free again. The store's
//! methods still take and return names; a name means the live global instance of that name. The
//! instances users own (`owner`) have names of their own, and are found by owner and name.
//!
//! The kinds of instance have separate namespaces, so every operation here takes the [`Kind`]. A
//! provider and a channel that share a name are two instances with their own rows.
//!
//! - A channel is referred to by `sessions.channel_instance_id`, `inbox.instance_id`,
//!   `outbox.instance_id`, `workspaces.channel_instance_id` (the owner of a conversation's
//!   workspace), `routes.channel_instance_id`, `archived_conversations.channel_instance_id` and
//!   `conversation_titles.channel_instance_id` (the chats their user archived or named), and
//!   `jobs.channel_instance_id` (the conversation a runtime job was scheduled in).
//! - A provider is referred to by `usage.provider_instance_id` and
//!   `messages.provider_instance_id` (the provider of an assistant message).
//! - An environment is referred to by `workspaces.environment_instance_id` and
//!   `ssh_known_hosts.environment_instance_id` (the host keys its workspaces trust).
//! - A toolset is referred to by none of them, and the agents' files that mention it aren't the
//!   database's.
//!
//! A memory database refers to the channel instance of a group in `memories.owner_instance`
//! ([`crate::MemoryStore`]). No other column or JSON payload holds an instance
//! (Docs/technical/instance-rename.md has the audit).
//!
//! Routes refer to a channel instance by its id, but aren't data: [`Store::instance_rows`] doesn't
//! count them, so a route to a removed instance (kept on purpose) doesn't count as data to merge in
//! a rename, and a rename keeps them with the instance.

use std::collections::BTreeMap;

use doozers_types::{Kind, Timestamp, UserId};
use rusqlite::{Connection, Row, params};

use crate::time::to_millis;
use crate::{
    BoxError, Error, Result, Store, get_opt_time, get_time, parse_id, query_all, query_opt, row_id,
};

/// Rows that refer to an instance, for [`Store::instance_rows`]. Only the columns of the kind
/// asked for are filled in; the others are zero. Messages are not counted: every assistant message
/// with a provider has a `usage` row, so they add no information.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstanceRows {
    /// Sessions of the channel instance (`sessions.channel_instance_id`).
    pub sessions: u64,
    /// Inbound events of the channel instance (`inbox.instance_id`).
    pub inbox: u64,
    /// Proactive sends through the channel instance (`outbox.instance_id`).
    pub outbox: u64,
    /// Workspaces of the environment instance (`workspaces.environment_instance_id`), or owned
    /// by a conversation on the channel instance (`workspaces.channel_instance_id`), in any
    /// state.
    pub workspaces: u64,
    /// Provider requests to the provider instance (`usage.provider_instance_id`).
    pub usage: u64,
    /// Host keys the environment instance's workspaces trust
    /// (`ssh_known_hosts.environment_instance_id`).
    pub known_hosts: u64,
}

/// What [`Store::rename_instance`] moved: the rows that refer to the renamed instance. They don't
/// change; the instance's name does, in one update.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenamedRows {
    /// `sessions` rows.
    pub sessions: u64,
    /// `inbox` rows.
    pub inbox: u64,
    /// `outbox` rows.
    pub outbox: u64,
    /// `workspaces` rows.
    pub workspaces: u64,
    /// `usage` rows.
    pub usage: u64,
    /// `ssh_known_hosts` rows.
    pub known_hosts: u64,
    /// Assistant messages written by the provider instance.
    pub messages: u64,
    /// Runtime jobs scheduled in a conversation on the channel instance.
    pub jobs: u64,
    /// `archived_conversations` rows of conversations on the channel instance.
    pub archived_conversations: u64,
    /// `conversation_titles` rows of conversations on the channel instance.
    pub titles: u64,
}

impl RenamedRows {
    /// The total number of rows moved.
    pub fn total(&self) -> u64 {
        self.sessions
            + self.inbox
            + self.outbox
            + self.workspaces
            + self.usage
            + self.known_hosts
            + self.messages
            + self.jobs
            + self.archived_conversations
            + self.titles
    }
}

impl From<InstanceRows> for RenamedRows {
    fn from(rows: InstanceRows) -> Self {
        Self {
            sessions: rows.sessions,
            inbox: rows.inbox,
            outbox: rows.outbox,
            workspaces: rows.workspaces,
            usage: rows.usage,
            known_hosts: rows.known_hosts,
            ..Self::default()
        }
    }
}

/// A column that refers to an instance, and the count it feeds.
struct InstanceColumn {
    table: &'static str,
    column: &'static str,
    field: fn(&mut InstanceRows) -> &mut u64,
}

const CHANNEL_COLUMNS: [InstanceColumn; 4] = [
    InstanceColumn {
        table: "sessions",
        column: "channel_instance_id",
        field: |rows| &mut rows.sessions,
    },
    InstanceColumn {
        table: "inbox",
        column: "instance_id",
        field: |rows| &mut rows.inbox,
    },
    InstanceColumn {
        table: "outbox",
        column: "instance_id",
        field: |rows| &mut rows.outbox,
    },
    InstanceColumn {
        table: "workspaces",
        column: "channel_instance_id",
        field: |rows| &mut rows.workspaces,
    },
];

const PROVIDER_COLUMNS: [InstanceColumn; 1] = [InstanceColumn {
    table: "usage",
    column: "provider_instance_id",
    field: |rows| &mut rows.usage,
}];

const ENVIRONMENT_COLUMNS: [InstanceColumn; 2] = [
    InstanceColumn {
        table: "workspaces",
        column: "environment_instance_id",
        field: |rows| &mut rows.workspaces,
    },
    InstanceColumn {
        table: "ssh_known_hosts",
        column: "environment_instance_id",
        field: |rows| &mut rows.known_hosts,
    },
];

/// The columns that count as data for `kind`: where a rename of it looks for rows to refuse a
/// merge, and what [`Store::instance_rows`] lists. Routes, messages, jobs, archived chats, and
/// chat titles aren't among them (an archived or named chat has sessions, which are).
fn data_columns(kind: Kind) -> &'static [InstanceColumn] {
    match kind {
        Kind::Channel => &CHANNEL_COLUMNS,
        Kind::Provider => &PROVIDER_COLUMNS,
        Kind::Environment => &ENVIRONMENT_COLUMNS,
        Kind::Toolset => &[],
    }
}

row_id!(
    /// A row in `instances`. Never reused, so it names the same instance for as long as the
    /// database exists, even after the instance is removed.
    InstanceId
);

/// An instance's key: 128 random bits.
pub type InstanceKey = [u8; 16];

/// A row in `instances`: one plugin instance of a [`Kind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// The row id, the key rows that belong to the instance refer to.
    pub id: InstanceId,
    /// The kind of instance.
    pub kind: Kind,
    /// The name people see.
    pub name: String,
    /// The name of the plugin the instance is of. Empty for a row that only names an instance: the
    /// history of one that is configured elsewhere, or that no longer exists. A row with a plugin
    /// is a managed instance ([`Store::managed_instances`]).
    pub plugin: String,
    /// The user who created the instance, or `None` for a global one.
    pub owner: Option<UserId>,
    /// The settings that aren't secrets, a JSON object. Empty for a row without a plugin and for a
    /// tombstone.
    pub settings: serde_json::Value,
    /// When the instance was added, or `0` for a row that only names an instance.
    pub created_at: Timestamp,
    /// When the instance was last changed (settings or name), or `0` if it never was: the token
    /// that tells an edit the instance is no longer what the form showed.
    pub updated_at: Timestamp,
    /// The instance's key: 128 random bits given to the row when it was created, never changed,
    /// and never another instance's. What a remote plugin keeps the instance's state under.
    pub key: InstanceKey,
    /// When the instance was removed. A removed instance is a tombstone: it keeps its row so the
    /// rows that refer to it still resolve, and its name is free again.
    pub deleted_at: Option<Timestamp>,
}

fn parse_kind(value: &str) -> Result<Kind> {
    Kind::ALL
        .into_iter()
        .find(|kind| kind.as_str() == value)
        .ok_or_else(|| Error::corrupt(format!("instance kind {value:?}")))
}

pub(crate) const SELECT_INSTANCE: &str = "SELECT id, kind, name, deleted_at, plugin, owner, \
     settings, created_at, updated_at, instance_key FROM instances";

pub(crate) fn instance_from_row(row: &Row<'_>) -> Result<Instance> {
    let key: Vec<u8> = row.get::<_, Option<Vec<u8>>>(9)?.unwrap_or_default();
    Ok(Instance {
        id: row.get(0)?,
        kind: parse_kind(&row.get::<_, String>(1)?)?,
        name: row.get(2)?,
        deleted_at: get_opt_time(row, 3)?,
        plugin: row.get(4)?,
        owner: row
            .get::<_, Option<String>>(5)?
            .map(|id| parse_id(id, UserId::new))
            .transpose()?,
        settings: serde_json::from_str(&row.get::<_, String>(6)?)?,
        created_at: get_time(row, 7)?,
        updated_at: get_time(row, 8)?,
        key: InstanceKey::try_from(key.as_slice())
            .map_err(|_| Error::corrupt("an instance without a 16-byte key"))?,
    })
}

/// The live global instance of `kind` called `name` (ignoring case), if there is one.
pub(crate) fn find_live(conn: &Connection, kind: Kind, name: &str) -> Result<Option<Instance>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SELECT_INSTANCE}
         WHERE kind = ?1 AND name = ?2 COLLATE NOCASE AND owner IS NULL AND deleted_at IS NULL"
    ))?;
    query_opt(&mut stmt, params![kind.as_str(), name], instance_from_row)
}

/// The live instance of `kind` that `owner` owns, called `name` (ignoring case), if there is one.
pub(crate) fn find_owned(
    conn: &Connection,
    kind: Kind,
    owner: &UserId,
    name: &str,
) -> Result<Option<Instance>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SELECT_INSTANCE}
         WHERE kind = ?1 AND name = ?2 COLLATE NOCASE AND owner = ?3 AND deleted_at IS NULL"
    ))?;
    query_opt(
        &mut stmt,
        params![kind.as_str(), name, owner.as_str()],
        instance_from_row,
    )
}

/// Splits the qualified name of a user's instance, `<owner>:<name>`, into the owner and the name.
/// `None` for a global instance's name, which never contains `:`. The owner may itself contain
/// `:`, so the split is at the last one.
pub(crate) fn split_qualified(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once(':')
        .filter(|(owner, name)| !owner.is_empty() && !name.is_empty())
}

/// The SQL for the name an instance's rows are written under and read back as, for the table alias
/// `$alias`: the name of a global instance, and `<owner>:<name>` for a user's. An instance's
/// rows are found and listed by this name, so a user's `discord` and the global `discord` are two
/// channels.
macro_rules! qualified_name_sql {
    ($alias:literal) => {
        concat!(
            "(CASE WHEN ",
            $alias,
            ".owner IS NULL THEN ",
            $alias,
            ".name ELSE ",
            $alias,
            ".owner || ':' || ",
            $alias,
            ".name END)"
        )
    };
}
pub(crate) use qualified_name_sql;

/// The id of the live instance of `kind` that rows call `name` (ignoring case), if there is one:
/// what a query for the rows of that instance filters by. A global instance is called by its
/// name, and a user's by `<owner>:<name>` ([`split_qualified`]). `None` matches no row, since no
/// row refers to an instance that doesn't exist.
pub(crate) fn live_id(conn: &Connection, kind: Kind, name: &str) -> Result<Option<InstanceId>> {
    if let Some((owner, name)) = split_qualified(name) {
        let mut stmt = conn.prepare_cached(
            "SELECT id FROM instances
             WHERE kind = ?1 AND name = ?2 COLLATE NOCASE AND owner = ?3 AND deleted_at IS NULL",
        )?;
        return query_opt(&mut stmt, params![kind.as_str(), name, owner], |row| {
            Ok(row.get(0)?)
        });
    }
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM instances
         WHERE kind = ?1 AND name = ?2 COLLATE NOCASE AND owner IS NULL AND deleted_at IS NULL",
    )?;
    query_opt(&mut stmt, params![kind.as_str(), name], |row| {
        Ok(row.get(0)?)
    })
}

/// The live instance of `kind` called `name`, created if there is none.
pub(crate) fn ensure_live(conn: &Connection, kind: Kind, name: &str) -> Result<Instance> {
    if let Some(found) = find_live(conn, kind, name)? {
        return Ok(found);
    }
    if name.is_empty() {
        return Err(Error::invalid("an instance needs a name"));
    }
    conn.prepare_cached("INSERT INTO instances (kind, name) VALUES (?1, ?2)")?
        .execute(params![kind.as_str(), name])?;
    find_live(conn, kind, name)?
        .ok_or_else(|| Error::corrupt("an instance vanished after it was inserted"))
}

/// The id of the live instance of `kind` that rows call `name`, created if there is none: what a
/// row written for that instance refers to. A user's instance (`<owner>:<name>`) is never created
/// this way, because its owner makes it: one that isn't there is [`Error::NoSuchInstance`].
pub(crate) fn ensure_id(conn: &Connection, kind: Kind, name: &str) -> Result<InstanceId> {
    if split_qualified(name).is_some() {
        return live_id(conn, kind, name)?.ok_or(Error::NoSuchInstance);
    }
    ensure_live(conn, kind, name).map(|instance| instance.id)
}

/// The id of the provider instance that a row is written for: `instance` if it is given (a
/// rename or a removal since the request began doesn't change it), or else the global one called
/// `name`, created if there is none.
///
/// # Errors
///
/// [`Error::NoSuchInstance`] if `instance` isn't a provider instance, live or removed.
pub(crate) fn provider_id(
    conn: &Connection,
    instance: Option<InstanceId>,
    name: &str,
) -> Result<InstanceId> {
    let Some(id) = instance else {
        return ensure_id(conn, Kind::Provider, name);
    };
    let found: i64 = conn
        .prepare_cached("SELECT count(*) FROM instances WHERE id = ?1 AND kind = ?2")?
        .query_row(params![id, Kind::Provider.as_str()], |row| row.get(0))?;
    if found == 1 {
        Ok(id)
    } else {
        Err(Error::NoSuchInstance)
    }
}

fn count(conn: &Connection, sql: &str, id: InstanceId) -> Result<u64> {
    let n: i64 = conn.query_row(sql, [id], |row| row.get(0))?;
    u64::try_from(n).map_err(|_| Error::corrupt("a negative row count"))
}

/// The number of rows that refer to instance `id` of `kind`, by table. Provider messages, a
/// channel's runtime jobs, archived chats, and chat titles are counted by their own tables.
fn rows_using(conn: &Connection, kind: Kind, id: InstanceId) -> Result<RenamedRows> {
    let mut counts = InstanceRows::default();
    for InstanceColumn {
        table,
        column,
        field,
    } in data_columns(kind)
    {
        *field(&mut counts) = count(
            conn,
            &format!("SELECT count(*) FROM {table} WHERE {column} = ?1"),
            id,
        )?;
    }
    let mut rows = RenamedRows::from(counts);
    match kind {
        Kind::Provider => {
            rows.messages = count(
                conn,
                "SELECT count(*) FROM messages WHERE provider_instance_id = ?1",
                id,
            )?;
        }
        Kind::Channel => {
            rows.jobs = count(
                conn,
                "SELECT count(*) FROM jobs WHERE channel_instance_id = ?1",
                id,
            )?;
            rows.archived_conversations = count(
                conn,
                "SELECT count(*) FROM archived_conversations WHERE channel_instance_id = ?1",
                id,
            )?;
            rows.titles = count(
                conn,
                "SELECT count(*) FROM conversation_titles WHERE channel_instance_id = ?1",
                id,
            )?;
        }
        Kind::Toolset | Kind::Environment => {}
    }
    Ok(rows)
}

impl Store {
    /// The live global instance of `kind` called `name` (ignoring case): the one rows by that name
    /// belong to. `None` if there is none, or only a tombstone.
    pub async fn instance(&self, kind: Kind, name: &str) -> Result<Option<Instance>> {
        let name = name.to_owned();
        self.read(move |conn| find_live(conn, kind, &name)).await
    }

    /// The live instance of `kind` that `owner` owns, called `name` (ignoring case).
    pub async fn instance_owned(
        &self,
        kind: Kind,
        owner: &UserId,
        name: &str,
    ) -> Result<Option<Instance>> {
        let (owner, name) = (owner.clone(), name.to_owned());
        self.read(move |conn| find_owned(conn, kind, &owner, &name))
            .await
    }

    /// Every instance, tombstones included, by id.
    pub async fn instances(&self) -> Result<Vec<Instance>> {
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(&format!("{SELECT_INSTANCE} ORDER BY id"))?;
            query_all(&mut stmt, [], instance_from_row)
        })
        .await
    }

    /// The live instance of `kind` called `name`, created if there is none.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] if `name` is empty.
    pub async fn ensure_instance(&self, kind: Kind, name: &str) -> Result<Instance> {
        let mut all = self.ensure_instances(vec![(kind, name.to_owned())]).await?;
        Ok(all.remove(0))
    }

    /// [`ensure_instance`](Self::ensure_instance) for each of `instances`, in one transaction.
    /// Returns them in the same order. This is how Doozers gives every configured instance a row
    /// when it starts.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] if a name is empty; nothing is created then.
    pub async fn ensure_instances(&self, instances: Vec<(Kind, String)>) -> Result<Vec<Instance>> {
        self.write(move |conn| {
            instances
                .iter()
                .map(|(kind, name)| ensure_live(conn, *kind, name))
                .collect()
        })
        .await
    }

    /// Removes the live global instance of `kind` called `name` at `at`: its row stays as a
    /// tombstone, so the rows that refer to it keep their key, and the name can be given to a new
    /// instance. Its access list ([`Store::instance_access`]) is forgotten. Returns `false` if
    /// there is no such instance.
    pub async fn remove_instance(&self, kind: Kind, name: &str, at: Timestamp) -> Result<bool> {
        let name = name.to_owned();
        self.write(move |conn| {
            let id = live_id(conn, kind, &name)?;
            let removed = conn
                .prepare_cached(
                    "UPDATE instances SET deleted_at = ?3, settings = '{}', state = NULL
                     WHERE kind = ?1 AND name = ?2 COLLATE NOCASE AND owner IS NULL
                       AND deleted_at IS NULL",
                )?
                .execute(params![kind.as_str(), name, to_millis(at)])?;
            if let Some(id) = id.filter(|_| removed == 1) {
                crate::instance_access::clear_access(conn, id)?;
            }
            Ok(removed == 1)
        })
        .await
    }

    /// [`remove_instance`](Self::remove_instance) for the live instance of `kind` that `owner`
    /// owns. The tombstone keeps its owner, so the history shows whose it was. The identities
    /// linked through a channel instance ([`Store::user_channel_identities`]) are deleted.
    pub async fn remove_owned_instance(
        &self,
        kind: Kind,
        owner: &UserId,
        name: &str,
        at: Timestamp,
    ) -> Result<bool> {
        let (owner_id, owner, name) = (owner.clone(), owner.to_string(), name.to_owned());
        self.write(move |conn| {
            let id = find_owned(conn, kind, &owner_id, &name)?.map(|found| found.id);
            let removed = conn
                .prepare_cached(
                    "UPDATE instances
                     SET deleted_at = ?4, settings = '{}', state = NULL, admin_disabled = 0
                     WHERE kind = ?1 AND name = ?2 COLLATE NOCASE AND owner = ?3
                       AND deleted_at IS NULL",
                )?
                .execute(params![kind.as_str(), name, owner, to_millis(at)])?;
            if let Some(id) = id.filter(|_| removed == 1) {
                crate::user_channel_identities::clear_channel(conn, id)?;
            }
            Ok(removed == 1)
        })
        .await
    }

    /// Every name of a live global instance of `kind` that rows refer to, with how many rows
    /// refer to it, sorted by name. Reads one snapshot. A toolset has no rows, so the result is
    /// empty. The rows of a removed instance don't count: its name is free.
    pub async fn instance_rows(&self, kind: Kind) -> Result<BTreeMap<String, InstanceRows>> {
        self.read(move |conn| {
            let mut names: BTreeMap<String, InstanceRows> = BTreeMap::new();
            for InstanceColumn {
                table,
                column,
                field,
            } in data_columns(kind)
            {
                let mut stmt = conn.prepare(&format!(
                    "SELECT i.name, count(*) FROM {table} t JOIN instances i ON i.id = t.{column}
                     WHERE i.kind = ?1 AND i.owner IS NULL AND i.deleted_at IS NULL
                     GROUP BY i.id"
                ))?;
                let rows = query_all(&mut stmt, [kind.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?;
                for (name, n) in rows {
                    let n = u64::try_from(n).map_err(|_| Error::corrupt("a negative count"))?;
                    let entry = names.entry(name).or_default();
                    *field(entry) = n;
                }
            }
            Ok(names)
        })
        .await
    }

    /// Renames the instance `old` of `kind` to `new`, and runs `hook` in the same transaction
    /// before committing. Every row that refers to the instance refers to its id, so the rename is
    /// one update of its `instances` row. If `hook` fails, or the commit does, nothing changes.
    ///
    /// The result says how many rows refer to the instance, for the report of the command. An
    /// instance no row refers to, or one that has no row at all (a toolset has none), moves
    /// nothing, and `hook` still runs.
    ///
    /// An instance of `kind` that already has the name `new` and no data is replaced: it becomes a
    /// tombstone at `now`, and the routes that named it name the renamed instance.
    ///
    /// `hook` is where the caller does the work that must succeed together with the rename (the
    /// files and directories); an `Err` from it comes back as [`Error::Hook`] with the original
    /// error inside. The caller undoes its own work on any error: the hook may already have run
    /// when the commit fails.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] if the names are equal or empty; [`Error::Conflict`] if rows of
    /// `kind` already refer to an instance named `new`: renaming never merges two instances'
    /// data.
    pub async fn rename_instance(
        &self,
        kind: Kind,
        old: &str,
        new: &str,
        now: Timestamp,
        hook: impl FnOnce(&RenamedRows) -> std::result::Result<(), BoxError> + Send + 'static,
    ) -> Result<RenamedRows> {
        if old.is_empty() || new.is_empty() || old == new {
            return Err(Error::invalid(
                "an instance rename needs two different, non-empty names",
            ));
        }
        let (old, new) = (old.to_owned(), new.to_owned());
        self.write(move |conn| {
            let old_id = live_id(conn, kind, &old)?;
            let taken = live_id(conn, kind, &new)?.filter(|taken| Some(*taken) != old_id);
            if let Some(taken) = taken {
                let existing = rows_using(conn, kind, taken)?;
                if existing.total() > 0 {
                    return Err(Error::conflict(format!(
                        "{new:?} already has data in the database ({} sessions, {} inbox rows, {} \
                         outbox rows, {} workspaces, {} usage rows, {} known SSH hosts, {} \
                         messages, {} jobs, {} archived chats, {} chat titles); renaming doesn't \
                         merge instances",
                        existing.sessions,
                        existing.inbox,
                        existing.outbox,
                        existing.workspaces,
                        existing.usage,
                        existing.known_hosts,
                        existing.messages,
                        existing.jobs,
                        existing.archived_conversations,
                        existing.titles,
                    )));
                }
            }
            let moved = match old_id {
                Some(old_id) => {
                    let moved = rows_using(conn, kind, old_id)?;
                    if let Some(taken) = taken {
                        // A managed instance has settings of its own, which a rename never
                        // replaces.
                        let managed: bool = conn
                            .prepare_cached("SELECT plugin <> '' FROM instances WHERE id = ?1")?
                            .query_row([taken], |row| row.get(0))?;
                        if managed {
                            return Err(Error::InstanceExists);
                        }
                        // An instance with no data of its own, such as a configured one that never
                        // ran, gives up the name. What named it names the renamed instance.
                        conn.prepare_cached(
                            "UPDATE routes SET channel_instance_id = ?1
                             WHERE channel_instance_id = ?2",
                        )?
                        .execute(params![old_id, taken])?;
                        conn.prepare_cached("UPDATE instances SET deleted_at = ?2 WHERE id = ?1")?
                            .execute(params![taken, to_millis(now)])?;
                    }
                    // `updated_at` moves on, so a form of the instance opened before is stale.
                    conn.prepare_cached(
                        "UPDATE instances SET name = ?2, updated_at = max(?3, updated_at + 1)
                         WHERE id = ?1",
                    )?
                    .execute(params![old_id, new, to_millis(now)])?;
                    moved
                }
                None => RenamedRows::default(),
            };
            hook(&moved).map_err(Error::Hook)?;
            Ok(moved)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use doozers_types::{AgentId, ConversationId, EventId, NativeId, UserId};
    use serde_json::json;

    use super::*;
    use crate::sessions::tests::{at, store};
    use crate::{
        InboxState, NewInboxEvent, NewOutbox, OutboxTarget, SessionKey, SessionKind, UsageRecord,
    };

    async fn session(store: &Store, channel: &str, conversation: &str) -> crate::SessionId {
        let key = SessionKey {
            agent: AgentId::new("jeeves").unwrap(),
            channel: channel.into(),
            conversation: ConversationId::new(conversation).unwrap(),
        };
        let owner = UserId::new("owner").unwrap();
        store
            .open_session(key, SessionKind::Direct, Some(owner), at(0))
            .await
            .unwrap()
            .0
            .id
    }

    async fn inbox(store: &Store, instance: &str, event: &str) {
        store
            .inbox_insert(NewInboxEvent {
                instance: instance.into(),
                event_id: EventId::new(event).unwrap(),
                session: None,
                user: None,
                payload: json!({}),
                state: InboxState::Done,
                received_at: at(1),
            })
            .await
            .unwrap()
            .unwrap();
    }

    async fn outbox(store: &Store, instance: &str) {
        store
            .outbox_enqueue(NewOutbox {
                instance: instance.into(),
                target: OutboxTarget::Recipient(NativeId::new("irc:libera:account:me").unwrap()),
                kind: "notice".into(),
                user: None,
                payload: json!({"markdown": "hi"}),
                created_at: at(1),
                expires_at: at(100),
            })
            .await
            .unwrap();
    }

    async fn usage(store: &Store, provider: &str) {
        store
            .record_usage(UsageRecord {
                at: at(2),
                provider: provider.into(),
                provider_instance: None,
                model: "m".into(),
                agent: AgentId::new("jeeves").unwrap(),
                user: None,
                session: None,
                usage: Default::default(),
                fallback: false,
            })
            .await
            .unwrap();
    }

    /// An assistant message in `session` that names `provider` in its `meta`, and a user message
    /// that has no provider.
    async fn messages(store: &Store, session: crate::SessionId, provider: &str) {
        let provider = provider.to_owned();
        store
            .write(move |conn| {
                let provider = ensure_id(conn, Kind::Provider, &provider)?;
                for (seq, role, meta, provider) in [
                    (1, "user", json!({"at": "2026-01-01T00:00:00Z"}), None),
                    (
                        2,
                        "assistant",
                        json!({"at": "2026-01-01T00:00:01Z", "model": "m"}),
                        Some(provider),
                    ),
                ] {
                    conn.execute(
                        "INSERT INTO messages
                             (session_id, seq, role, content, meta, created_at,
                              provider_instance_id)
                         VALUES (?1, ?2, ?3, '[]', ?4, 0, ?5)",
                        params![session, seq, role, meta.to_string(), provider],
                    )?;
                }
                Ok(())
            })
            .await
            .unwrap();
    }

    /// A runtime job scheduled in a conversation on `channel`, or on the web jobs page (`None`).
    async fn job(store: &Store, channel: Option<&str>) -> crate::RuntimeJobId {
        let mut spec = json!({"cron": "0 9 * * *", "prompt": "p"});
        if let Some(channel) = channel {
            spec["conversation"] = json!({"channel": channel, "id": "#giles"});
        }
        store
            .job_create(
                AgentId::new("jeeves").unwrap(),
                doozers_types::UserId::new("owner").unwrap(),
                spec,
                at(1),
            )
            .await
            .unwrap()
            .id
    }

    async fn provider_of_messages(store: &Store) -> Vec<Option<String>> {
        store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT (SELECT name FROM instances WHERE id = provider_instance_id)
                     FROM messages ORDER BY id",
                )?;
                query_all(&mut stmt, [], |row| Ok(row.get(0)?))
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn instance_rows_counts_each_kinds_tables_by_name() {
        let (_dir, store) = store().await;
        for kind in Kind::ALL {
            assert!(store.instance_rows(kind).await.unwrap().is_empty());
        }
        session(&store, "libera", "c1").await;
        session(&store, "libera", "c2").await;
        inbox(&store, "libera", "e1").await;
        outbox(&store, "oftc").await;
        usage(&store, "anthropic").await;
        usage(&store, "anthropic").await;

        let channels = store.instance_rows(Kind::Channel).await.unwrap();
        let names: Vec<_> = channels.keys().map(String::as_str).collect();
        assert_eq!(names, ["libera", "oftc"]);
        assert_eq!(
            channels["libera"],
            InstanceRows {
                sessions: 2,
                inbox: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap(),
            BTreeMap::from([(
                "anthropic".to_owned(),
                InstanceRows {
                    usage: 2,
                    ..Default::default()
                }
            )])
        );
        // A toolset is named in no table.
        assert!(store.instance_rows(Kind::Toolset).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn instance_rows_of_one_kind_ignore_the_same_name_of_another() {
        let (_dir, store) = store().await;
        session(&store, "aperture", "c1").await;
        usage(&store, "aperture").await;
        assert_eq!(
            store.instance_rows(Kind::Channel).await.unwrap()["aperture"],
            InstanceRows {
                sessions: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["aperture"],
            InstanceRows {
                usage: 1,
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn rename_moves_every_channel_row_and_leaves_other_instances_alone() {
        let (_dir, store) = store().await;
        let libera = session(&store, "libera", "c1").await;
        session(&store, "oftc", "c1").await;
        inbox(&store, "libera", "e1").await;
        inbox(&store, "oftc", "e1").await;
        outbox(&store, "libera").await;
        usage(&store, "other").await;
        let libera_job = job(&store, Some("libera")).await;
        let other_job = job(&store, Some("oftc")).await;
        let web_job = job(&store, None).await;

        let moved = store
            .rename_instance(Kind::Channel, "libera", "libera-chat", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RenamedRows {
                sessions: 1,
                inbox: 1,
                outbox: 1,
                jobs: 1,
                ..Default::default()
            }
        );
        let spec = |id| {
            let store = store.clone();
            async move { store.job(id).await.unwrap().unwrap().spec }
        };
        assert_eq!(
            spec(libera_job).await,
            json!({"cron": "0 9 * * *", "prompt": "p",
                   "conversation": {"channel": "libera-chat", "id": "#giles"}})
        );
        assert_eq!(spec(other_job).await["conversation"]["channel"], "oftc");
        assert_eq!(
            spec(web_job).await,
            json!({"cron": "0 9 * * *", "prompt": "p"})
        );

        let rows = store.instance_rows(Kind::Channel).await.unwrap();
        assert!(!rows.contains_key("libera"));
        assert_eq!(rows["libera-chat"].sessions, 1);
        assert_eq!(rows["libera-chat"].inbox, 1);
        assert_eq!(rows["libera-chat"].outbox, 1);
        assert_eq!(rows["oftc"].sessions, 1);
        assert_eq!(rows["oftc"].inbox, 1);
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["other"].usage,
            1
        );
        // The renamed session is still the open session of its key, so a new message on the
        // renamed instance continues the old conversation.
        let key = SessionKey {
            agent: AgentId::new("jeeves").unwrap(),
            channel: "libera-chat".into(),
            conversation: ConversationId::new("c1").unwrap(),
        };
        let found = store.find_open_session(key).await.unwrap().unwrap();
        assert_eq!(found.id, libera);
    }

    #[tokio::test]
    async fn renaming_a_channel_keeps_its_archived_chats_archived_and_named() {
        let (_dir, store) = store().await;
        let owner = UserId::new("owner").unwrap();
        let (a, b, c) = (
            ConversationId::new("a").unwrap(),
            ConversationId::new("b").unwrap(),
            ConversationId::new("c").unwrap(),
        );
        for (channel, conversation) in [("libera", "a"), ("libera", "b"), ("oftc", "c")] {
            session(&store, channel, conversation).await;
        }
        for (channel, conversation) in [("libera", &a), ("oftc", &c)] {
            assert!(
                store
                    .archive_conversation(channel, conversation, &owner, at(3))
                    .await
                    .unwrap()
            );
        }

        for (channel, conversation, title) in [("libera", &a, "A"), ("oftc", &c, "C")] {
            assert!(
                store
                    .set_conversation_title(channel, conversation, &owner, Some(title))
                    .await
                    .unwrap()
            );
        }

        let moved = store
            .rename_instance(Kind::Channel, "libera", "libera-chat", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RenamedRows {
                sessions: 2,
                archived_conversations: 1,
                titles: 1,
                ..Default::default()
            }
        );
        let archived = |channel: &'static str, conversation: &ConversationId| {
            let (store, conversation) = (store.clone(), conversation.clone());
            async move {
                store
                    .conversation_archived_at(channel, &conversation)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(archived("libera-chat", &a).await, Some(at(3)));
        assert_eq!(archived("libera", &a).await, None);
        // Only the archived chat is archived, and the other instance's keeps its own.
        assert_eq!(archived("libera-chat", &b).await, None);
        assert_eq!(archived("oftc", &c).await, Some(at(3)));
        let listed = store
            .channel_conversations("libera-chat", &owner, true, 10)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].conversation, a);
        assert_eq!(listed[0].title.as_deref(), Some("A"));
        let oftc = store
            .conversation_activity("oftc", &owner, &c)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(oftc.title.as_deref(), Some("C"));
        assert_eq!(
            store
                .conversation_activity("libera", &owner, &a)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn rename_moves_every_provider_row_and_leaves_other_instances_alone() {
        let (_dir, store) = store().await;
        // The messages live in a session of a channel, which isn't renamed.
        let s = session(&store, "web", "c1").await;
        usage(&store, "ollama").await;
        usage(&store, "other").await;
        messages(&store, s, "ollama").await;

        let moved = store
            .rename_instance(Kind::Provider, "ollama", "local", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RenamedRows {
                usage: 1,
                messages: 1,
                ..Default::default()
            }
        );

        let rows = store.instance_rows(Kind::Provider).await.unwrap();
        let names: Vec<_> = rows.keys().map(String::as_str).collect();
        assert_eq!(names, ["local", "other"]);
        assert_eq!(
            provider_of_messages(&store).await,
            [None, Some("local".to_owned())]
        );
        assert_eq!(store.instance_rows(Kind::Channel).await.unwrap().len(), 1);
    }

    /// One row of every table that names an instance, all under `name`: a channel's session,
    /// inbox event, outbox row, and route, and a provider's usage row and assistant message.
    async fn seed_every_kind(store: &Store, name: &str) {
        let s = session(store, name, "c1").await;
        inbox(store, name, "e1").await;
        outbox(store, name).await;
        route(store, Some(name), "jeeves").await;
        usage(store, name).await;
        messages(store, s, name).await;
    }

    /// What the tables hold for `name`: the channel's rows and routes, the provider's rows, and
    /// the assistant messages naming it.
    async fn held_by(store: &Store, name: &str) -> (InstanceRows, u64, InstanceRows, u64) {
        let channels = store.instance_rows(Kind::Channel).await.unwrap();
        let providers = store.instance_rows(Kind::Provider).await.unwrap();
        let routes = route_channels(store)
            .await
            .into_iter()
            .flatten()
            .filter(|channel| channel == name)
            .count() as u64;
        let messages = provider_of_messages(store)
            .await
            .into_iter()
            .filter(|p| p.as_deref() == Some(name))
            .count() as u64;
        (
            channels.get(name).copied().unwrap_or_default(),
            routes,
            providers.get(name).copied().unwrap_or_default(),
            messages,
        )
    }

    #[tokio::test]
    async fn renaming_a_channel_leaves_a_provider_of_the_same_name_alone() {
        let (_dir, store) = store().await;
        seed_every_kind(&store, "aperture").await;

        let moved = store
            .rename_instance(Kind::Channel, "aperture", "lens", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RenamedRows {
                sessions: 1,
                inbox: 1,
                outbox: 1,
                ..Default::default()
            }
        );

        let (channel, routes, provider, messages) = held_by(&store, "aperture").await;
        assert_eq!(channel, InstanceRows::default());
        assert_eq!(routes, 0);
        // The provider keeps its usage and its messages.
        assert_eq!(provider.usage, 1);
        assert_eq!(messages, 1);
        let (channel, routes, provider, messages) = held_by(&store, "lens").await;
        assert_eq!(
            channel,
            InstanceRows {
                sessions: 1,
                inbox: 1,
                outbox: 1,
                ..Default::default()
            }
        );
        assert_eq!(routes, 1);
        assert_eq!(provider, InstanceRows::default());
        assert_eq!(messages, 0);
    }

    #[tokio::test]
    async fn renaming_a_provider_leaves_a_channel_of_the_same_name_alone() {
        let (_dir, store) = store().await;
        seed_every_kind(&store, "aperture").await;

        let moved = store
            .rename_instance(Kind::Provider, "aperture", "lens", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RenamedRows {
                usage: 1,
                messages: 1,
                ..Default::default()
            }
        );

        let (channel, routes, provider, messages) = held_by(&store, "aperture").await;
        // The channel keeps its sessions, inbox, outbox, and route.
        assert_eq!(
            channel,
            InstanceRows {
                sessions: 1,
                inbox: 1,
                outbox: 1,
                ..Default::default()
            }
        );
        assert_eq!(routes, 1);
        assert_eq!(provider, InstanceRows::default());
        assert_eq!(messages, 0);
        let (channel, routes, provider, messages) = held_by(&store, "lens").await;
        assert_eq!(channel, InstanceRows::default());
        assert_eq!(routes, 0);
        assert_eq!(provider.usage, 1);
        assert_eq!(messages, 1);
    }

    #[tokio::test]
    async fn renaming_a_toolset_changes_no_row_but_runs_the_hook() {
        let (_dir, store) = store().await;
        seed_every_kind(&store, "aperture").await;
        let before = held_by(&store, "aperture").await;

        let moved = store
            .rename_instance(Kind::Toolset, "aperture", "lens", at(0), |moved| {
                assert_eq!(moved.total(), 0);
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(moved, RenamedRows::default());
        assert_eq!(held_by(&store, "aperture").await, before);
        assert_eq!(
            held_by(&store, "lens").await,
            (InstanceRows::default(), 0, InstanceRows::default(), 0)
        );

        let err = store
            .rename_instance(Kind::Toolset, "aperture", "lens", at(0), |_| {
                Err("disk on fire".into())
            })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Hook(_)), "{err:?}");
    }

    #[tokio::test]
    async fn another_kinds_data_under_the_new_name_is_not_a_merge() {
        let (_dir, store) = store().await;
        session(&store, "libera", "c1").await;
        usage(&store, "oftc").await;
        let moved = store
            .rename_instance(Kind::Channel, "libera", "oftc", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(moved.sessions, 1);
        // The provider `oftc` is where it was.
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["oftc"].usage,
            1
        );

        // And the other way round: a channel's rows under the new name don't block a provider.
        usage(&store, "ollama").await;
        let moved = store
            .rename_instance(Kind::Provider, "ollama", "libera", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(moved.usage, 1);
        assert_eq!(
            store.instance_rows(Kind::Channel).await.unwrap()["oftc"].sessions,
            1
        );
    }

    #[tokio::test]
    async fn rename_refuses_to_merge_into_a_name_with_data_of_the_same_kind() {
        for (kind, existing) in [
            (Kind::Channel, "session"),
            (Kind::Channel, "inbox"),
            (Kind::Channel, "outbox"),
            (Kind::Channel, "job"),
            (Kind::Channel, "archived"),
            (Kind::Channel, "title"),
            (Kind::Provider, "usage"),
            (Kind::Provider, "messages"),
        ] {
            let (_dir, store) = store_with(kind, existing).await;
            let err = store
                .rename_instance(kind, "old", "oftc", at(0), |_| Ok(()))
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Conflict(_)), "{existing}: {err:?}");
            assert!(err.to_string().contains("doesn't merge"), "{err}");
            assert!(store.instance_rows(kind).await.unwrap().contains_key("old"));
        }
    }

    /// A workspace of `environment` owned by the conversation `conversation` on `channel` (or by
    /// job session 1 if `channel` is `None`), in any state.
    async fn workspace(store: &Store, id: &str, environment: &str, channel: Option<&str>) {
        let (id, environment, channel) = (
            id.to_owned(),
            environment.to_owned(),
            channel.map(str::to_owned),
        );
        store
            .write(move |conn| {
                let environment = ensure_id(conn, Kind::Environment, &environment)?;
                let channel = channel
                    .as_deref()
                    .map(|channel| ensure_id(conn, Kind::Channel, channel))
                    .transpose()?;
                conn.execute(
                    "INSERT INTO workspaces (id, environment_instance_id, agent,
                         channel_instance_id, conversation, job_session, options, state,
                         created_at, last_used_at, deleted_at, delete_reason)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', 'deleted', 0, 0, 0, 'inactive')",
                    params![
                        id,
                        environment,
                        channel.map(|_| "jeeves"),
                        channel,
                        channel.map(|_| "c1"),
                        channel.map_or(Some(1), |_| None::<i64>),
                    ],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn workspaces_are_named_by_their_environment_and_their_conversations_channel() {
        let (_dir, store) = store().await;
        workspace(&store, "w1", "box", Some("libera")).await;
        workspace(&store, "w2", "box", None).await;
        workspace(&store, "w3", "other", Some("libera")).await;

        let environments = store.instance_rows(Kind::Environment).await.unwrap();
        assert_eq!(environments["box"].workspaces, 2);
        assert_eq!(environments["other"].workspaces, 1);
        // Only a conversation's workspace names a channel; a job's has none.
        let channels = store.instance_rows(Kind::Channel).await.unwrap();
        assert_eq!(channels["libera"].workspaces, 2);
        assert_eq!(channels.len(), 1);
        assert!(
            store
                .instance_rows(Kind::Provider)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn renaming_an_environment_moves_its_workspaces_and_nothing_else() {
        let (_dir, store) = store().await;
        workspace(&store, "w1", "box", Some("box")).await;
        workspace(&store, "w2", "box", None).await;
        workspace(&store, "w3", "other", Some("libera")).await;
        usage(&store, "box").await;

        let moved = store
            .rename_instance(Kind::Environment, "box", "sandbox", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RenamedRows {
                workspaces: 2,
                ..Default::default()
            }
        );
        let ids = |name: &str| {
            let name = name.to_owned();
            let store = store.clone();
            async move {
                store
                    .workspaces_of(&name)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|w| w.id.to_string())
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(ids("sandbox").await, ["w1", "w2"]);
        assert!(ids("box").await.is_empty());
        assert_eq!(ids("other").await, ["w3"]);
        // The channel `box` keeps its name: only the environment was renamed.
        let channels = store.instance_rows(Kind::Channel).await.unwrap();
        assert_eq!(channels["box"].workspaces, 1);
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["box"].usage,
            1
        );
    }

    #[tokio::test]
    async fn renaming_a_channel_moves_the_workspaces_of_its_conversations() {
        let (_dir, store) = store().await;
        workspace(&store, "w1", "box", Some("libera")).await;
        workspace(&store, "w2", "box", None).await;
        workspace(&store, "w3", "box", Some("oftc")).await;

        let moved = store
            .rename_instance(Kind::Channel, "libera", "libera-chat", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            moved,
            RenamedRows {
                workspaces: 1,
                ..Default::default()
            }
        );
        let owners: Vec<_> = store
            .workspaces_of("box")
            .await
            .unwrap()
            .into_iter()
            .map(|w| match w.owner {
                crate::WorkspaceOwner::Conversation { channel, .. } => channel,
                crate::WorkspaceOwner::Job { .. } => "job".to_owned(),
            })
            .collect();
        assert_eq!(owners, ["libera-chat", "job", "oftc"]);
    }

    #[tokio::test]
    async fn rename_refuses_to_merge_into_an_environment_that_has_workspaces() {
        let (_dir, store) = store().await;
        workspace(&store, "w1", "old", None).await;
        workspace(&store, "w2", "taken", Some("web")).await;
        let err = store
            .rename_instance(Kind::Environment, "old", "taken", at(0), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
        assert!(err.to_string().contains("1 workspaces"), "{err}");
    }

    /// A database where the instance `old` of `kind` has data and `oftc` has data of the same
    /// kind in `table` only.
    async fn store_with(kind: Kind, table: &str) -> (tempfile::TempDir, Store) {
        let (dir, store) = store().await;
        let s = session(&store, "web", "c1").await;
        match kind {
            Kind::Channel => session(&store, "old", "c2").await,
            _ => {
                usage(&store, "old").await;
                s
            }
        };
        match table {
            "session" => {
                session(&store, "oftc", "c3").await;
            }
            "inbox" => inbox(&store, "oftc", "e1").await,
            "outbox" => outbox(&store, "oftc").await,
            "job" => {
                job(&store, Some("oftc")).await;
            }
            "title" => {
                store
                    .write(|conn| {
                        let oftc = ensure_id(conn, Kind::Channel, "oftc")?;
                        conn.execute(
                            "INSERT INTO conversation_titles
                                 (channel_instance_id, conversation, title)
                             VALUES (?1, 'c3', 'Named')",
                            [oftc],
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
            "archived" => {
                // The row of a chat whose sessions are gone, so only this table holds the name.
                store
                    .write(|conn| {
                        let oftc = ensure_id(conn, Kind::Channel, "oftc")?;
                        conn.execute(
                            "INSERT INTO archived_conversations
                                 (channel_instance_id, conversation, archived_at)
                             VALUES (?1, 'c3', 0)",
                            [oftc],
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
            "usage" => usage(&store, "oftc").await,
            _ => messages(&store, s, "oftc").await,
        }
        (dir, store)
    }

    #[tokio::test]
    async fn rename_rejects_degenerate_names() {
        let (_dir, store) = store().await;
        for kind in Kind::ALL {
            for (old, new) in [("a", "a"), ("", "b"), ("a", "")] {
                let err = store
                    .rename_instance(kind, old, new, at(0), |_| Ok(()))
                    .await
                    .unwrap_err();
                assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_failing_hook_rolls_every_row_back() {
        let (_dir, store) = store().await;
        let s = session(&store, "libera", "c1").await;
        inbox(&store, "libera", "e1").await;
        usage(&store, "ollama").await;
        messages(&store, s, "ollama").await;
        let channels = store.instance_rows(Kind::Channel).await.unwrap();
        let providers = store.instance_rows(Kind::Provider).await.unwrap();

        for (kind, old) in [(Kind::Channel, "libera"), (Kind::Provider, "ollama")] {
            let err = store
                .rename_instance(kind, old, "other", at(0), |moved| {
                    assert_eq!(moved.total(), 2, "the hook runs after the updates");
                    Err("disk on fire".into())
                })
                .await
                .unwrap_err();
            assert!(
                matches!(&err, Error::Hook(e) if e.to_string() == "disk on fire"),
                "{err:?}"
            );
        }

        assert_eq!(store.instance_rows(Kind::Channel).await.unwrap(), channels);
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap(),
            providers
        );
        assert_eq!(
            provider_of_messages(&store).await,
            [None, Some("ollama".to_owned())]
        );
    }

    async fn route(store: &Store, channel: Option<&str>, agent: &str) {
        store
            .route_insert(
                usize::MAX,
                crate::NewRoute {
                    channel: channel.map(str::to_owned),
                    kind: None,
                    conversation: None,
                    agent: AgentId::new(agent).unwrap(),
                },
            )
            .await
            .unwrap();
    }

    async fn route_channels(store: &Store) -> Vec<Option<String>> {
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.route.channel)
            .collect()
    }

    #[tokio::test]
    async fn rename_moves_the_routes_with_the_rows() {
        let (_dir, store) = store().await;
        session(&store, "libera", "c1").await;
        route(&store, Some("libera"), "a").await;
        route(&store, Some("oftc"), "b").await;
        route(&store, None, "c").await;
        route(&store, Some("libera"), "d").await;

        let moved = store
            .rename_instance(Kind::Channel, "libera", "libera-chat", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(moved.sessions, 1);
        // Order and the other routes are untouched.
        assert_eq!(
            route_channels(&store).await,
            [
                Some("libera-chat".to_owned()),
                Some("oftc".to_owned()),
                None,
                Some("libera-chat".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn a_route_to_a_name_that_only_has_routes_can_be_renamed() {
        let (_dir, store) = store().await;
        route(&store, Some("libera"), "a").await;
        store
            .rename_instance(Kind::Channel, "libera", "oftc", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(route_channels(&store).await, [Some("oftc".to_owned())]);
    }

    #[tokio::test]
    async fn routes_to_the_new_name_are_not_a_merge_conflict() {
        let (_dir, store) = store().await;
        session(&store, "libera", "c1").await;
        route(&store, Some("libera"), "a").await;
        route(&store, Some("oftc"), "b").await;
        store
            .rename_instance(Kind::Channel, "libera", "oftc", at(0), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            route_channels(&store).await,
            [Some("oftc".to_owned()), Some("oftc".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_failing_hook_leaves_the_routes_alone() {
        let (_dir, store) = store().await;
        session(&store, "libera", "c1").await;
        route(&store, Some("libera"), "a").await;
        let before = store.routes().await.unwrap();
        let err = store
            .rename_instance(Kind::Channel, "libera", "oftc", at(0), |_| {
                Err("disk on fire".into())
            })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Hook(_)), "{err:?}");
        assert_eq!(store.routes().await.unwrap(), before);
    }

    #[tokio::test]
    async fn ensuring_an_instance_returns_the_same_row_every_time() {
        let (_dir, store) = store().await;
        let first = store
            .ensure_instance(Kind::Channel, "libera")
            .await
            .unwrap();
        assert_eq!(first.name, "libera");
        assert_eq!(first.kind, Kind::Channel);
        assert_eq!(first.deleted_at, None);
        assert_eq!(
            store
                .ensure_instance(Kind::Channel, "libera")
                .await
                .unwrap(),
            first
        );
        // Another kind with the same name is another instance.
        let provider = store
            .ensure_instance(Kind::Provider, "libera")
            .await
            .unwrap();
        assert_ne!(provider.id, first.id);
        assert_eq!(store.instances().await.unwrap(), [first, provider]);
        let err = store.ensure_instance(Kind::Channel, "").await.unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
    }

    #[tokio::test]
    async fn instance_names_are_unique_per_kind_ignoring_case() {
        let (_dir, store) = store().await;
        let libera = store
            .ensure_instance(Kind::Channel, "Libera")
            .await
            .unwrap();
        // The same instance, whatever the case of the name asked for; the stored case stays.
        let again = store
            .ensure_instance(Kind::Channel, "LIBERA")
            .await
            .unwrap();
        assert_eq!(again, libera);
        assert_eq!(again.name, "Libera");
        assert_eq!(
            store.instance(Kind::Channel, "libera").await.unwrap(),
            Some(libera.clone())
        );
        assert_eq!(
            store.instance(Kind::Provider, "libera").await.unwrap(),
            None
        );

        // The table refuses a second live row, however it is written.
        let duplicate = store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO instances (kind, name) VALUES ('channel', 'lIbErA')",
                    [],
                )?;
                Ok(())
            })
            .await;
        assert!(
            matches!(duplicate, Err(Error::Database(_))),
            "{duplicate:?}"
        );
        assert_eq!(store.instances().await.unwrap(), [libera]);
    }

    #[tokio::test]
    async fn a_removed_instance_keeps_its_row_and_frees_its_name() {
        let (_dir, store) = store().await;
        let old = store
            .ensure_instance(Kind::Channel, "libera")
            .await
            .unwrap();
        assert!(
            store
                .remove_instance(Kind::Channel, "LIBERA", at(5))
                .await
                .unwrap()
        );
        // Nothing to remove twice, and the name now names nothing.
        assert!(
            !store
                .remove_instance(Kind::Channel, "libera", at(6))
                .await
                .unwrap()
        );
        assert_eq!(store.instance(Kind::Channel, "libera").await.unwrap(), None);

        // A new instance takes the name, with an id the old one never had.
        let new = store
            .ensure_instance(Kind::Channel, "libera")
            .await
            .unwrap();
        assert!(new.id > old.id);
        assert_eq!(new.deleted_at, None);
        assert_eq!(
            store.instances().await.unwrap(),
            [
                Instance {
                    deleted_at: Some(at(5)),
                    ..old.clone()
                },
                new.clone()
            ]
        );

        // Ids are never reused, even by the highest one's replacement.
        store
            .remove_instance(Kind::Channel, "libera", at(7))
            .await
            .unwrap();
        let newest = store
            .ensure_instance(Kind::Channel, "libera")
            .await
            .unwrap();
        assert!(newest.id > new.id);
    }

    #[tokio::test]
    async fn ensuring_a_batch_is_all_or_nothing() {
        let (_dir, store) = store().await;
        let err = store
            .ensure_instances(vec![
                (Kind::Channel, "libera".to_owned()),
                (Kind::Provider, String::new()),
            ])
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        assert!(store.instances().await.unwrap().is_empty());
        let made = store
            .ensure_instances(vec![
                (Kind::Provider, "anthropic".to_owned()),
                (Kind::Channel, "web".to_owned()),
            ])
            .await
            .unwrap();
        let names: Vec<_> = made.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["anthropic", "web"]);
    }

    /// Every column that refers to an instance, with the ids it holds, row by row.
    async fn references(store: &Store) -> Vec<(String, Vec<Option<i64>>)> {
        let columns: Vec<String> = [
            data_columns(Kind::Channel),
            data_columns(Kind::Provider),
            data_columns(Kind::Environment),
        ]
        .into_iter()
        .flatten()
        .map(|c| format!("{}.{}", c.table, c.column))
        .chain(
            [
                "routes.channel_instance_id",
                "jobs.channel_instance_id",
                "archived_conversations.channel_instance_id",
                "conversation_titles.channel_instance_id",
                "messages.provider_instance_id",
            ]
            .map(str::to_owned),
        )
        .collect();
        let mut found = Vec::new();
        for column in columns {
            let (table, name) = column.split_once('.').unwrap();
            let sql = format!("SELECT {name} FROM {table} ORDER BY 1");
            let ids = store
                .read(move |conn| {
                    let mut stmt = conn.prepare(&sql)?;
                    query_all(&mut stmt, [], |row| Ok(row.get(0)?))
                })
                .await
                .unwrap();
            found.push((column, ids));
        }
        found
    }

    #[tokio::test]
    async fn a_rename_changes_the_instances_name_and_no_row_that_refers_to_it() {
        let (_dir, store) = store().await;
        let owner = UserId::new("owner").unwrap();
        let conversation = ConversationId::new("c1").unwrap();
        let s = session(&store, "libera", "c1").await;
        inbox(&store, "libera", "e1").await;
        outbox(&store, "libera").await;
        route(&store, Some("libera"), "jeeves").await;
        job(&store, Some("libera")).await;
        workspace(&store, "w1", "box", Some("libera")).await;
        store
            .archive_conversation("libera", &conversation, &owner, at(3))
            .await
            .unwrap();
        store
            .set_conversation_title("libera", &conversation, &owner, Some("Chat"))
            .await
            .unwrap();
        usage(&store, "ollama").await;
        messages(&store, s, "ollama").await;
        store
            .known_host_pin(
                crate::NewKnownHost {
                    environment: "box".into(),
                    host: "example.com".into(),
                    port: 22,
                    key_type: "ssh-ed25519".into(),
                    public_key: "AAAA".into(),
                    fingerprint: "SHA256:x".into(),
                    first_workspace: None,
                    first_agent: None,
                    first_user: None,
                    added_by: None,
                },
                at(4),
            )
            .await
            .unwrap();

        let before = references(&store).await;
        // Every column holds an id, so the snapshot says something about each table.
        assert!(
            before
                .iter()
                .all(|(_, ids)| ids.iter().any(Option::is_some)),
            "{before:?}"
        );
        let instances = store.instances().await.unwrap();

        for (kind, old, new) in [
            (Kind::Channel, "libera", "libera-chat"),
            (Kind::Provider, "ollama", "local"),
            (Kind::Environment, "box", "sandbox"),
        ] {
            let id = store.instance(kind, old).await.unwrap().unwrap().id;
            store
                .rename_instance(kind, old, new, at(0), |_| Ok(()))
                .await
                .unwrap();
            assert_eq!(store.instance(kind, old).await.unwrap(), None);
            assert_eq!(store.instance(kind, new).await.unwrap().unwrap().id, id);
        }

        // One row of `instances` per instance changed its name; the rows that refer to them are
        // where they were.
        assert_eq!(references(&store).await, before);
        let renamed = store.instances().await.unwrap();
        assert_eq!(renamed.len(), instances.len());
        let names: Vec<_> = renamed.iter().map(|i| i.name.as_str()).collect();
        for gone in ["libera", "ollama", "box"] {
            assert!(!names.contains(&gone), "{gone}");
        }
        for new in ["libera-chat", "local", "sandbox"] {
            assert!(names.contains(&new), "{new}");
        }
        // And by name the data reads as it did.
        let found = store
            .find_open_session(SessionKey {
                agent: AgentId::new("jeeves").unwrap(),
                channel: "libera-chat".into(),
                conversation,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.id, s);
        assert_eq!(
            provider_of_messages(&store).await,
            [None, Some("local".to_owned())]
        );
        assert_eq!(store.workspaces_of("sandbox").await.unwrap().len(), 1);
        assert_eq!(
            store
                .known_hosts_for("sandbox", "example.com", 22)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn renaming_onto_an_instance_nothing_uses_replaces_it() {
        let (_dir, store) = store().await;
        // A configured instance that never ran has a row and no data.
        let idle = store
            .ensure_instance(Kind::Provider, "local")
            .await
            .unwrap();
        usage(&store, "ollama").await;
        let ollama = store
            .instance(Kind::Provider, "ollama")
            .await
            .unwrap()
            .unwrap();

        store
            .rename_instance(Kind::Provider, "ollama", "LOCAL", at(0), |_| Ok(()))
            .await
            .unwrap();

        let local = store
            .instance(Kind::Provider, "local")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(local.id, ollama.id);
        assert_eq!(local.name, "LOCAL");
        let rows = store.instances().await.unwrap();
        let replaced = rows.iter().find(|i| i.id == idle.id).unwrap();
        assert!(replaced.deleted_at.is_some(), "{replaced:?}");
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["LOCAL"].usage,
            1
        );
    }

    #[tokio::test]
    async fn the_history_of_a_removed_instance_stays_with_its_tombstone() {
        let (_dir, store) = store().await;
        let old = session(&store, "libera", "c1").await;
        let removed = store
            .instance(Kind::Channel, "libera")
            .await
            .unwrap()
            .unwrap();
        store
            .remove_instance(Kind::Channel, "libera", at(9))
            .await
            .unwrap();

        // The name is free: nothing is under it, and a rename can take it.
        assert!(store.instance_rows(Kind::Channel).await.unwrap().is_empty());
        let key = SessionKey {
            agent: AgentId::new("jeeves").unwrap(),
            channel: "libera".into(),
            conversation: ConversationId::new("c1").unwrap(),
        };
        assert_eq!(store.find_open_session(key.clone()).await.unwrap(), None);

        // A new instance of the name starts its own history.
        let (fresh, created) = store
            .open_session(key, crate::SessionKind::Direct, None, at(10))
            .await
            .unwrap();
        assert!(created);
        assert_ne!(fresh.id, old);
        let current = store
            .instance(Kind::Channel, "libera")
            .await
            .unwrap()
            .unwrap();
        assert!(current.id > removed.id);
        assert_eq!(
            store.instance_rows(Kind::Channel).await.unwrap()["libera"].sessions,
            1
        );

        // The old session still says where it was.
        let old = store.session(old).await.unwrap().unwrap();
        assert_eq!(old.channel.as_deref(), Some("libera"));
        assert_eq!(
            store
                .read(move |conn| Ok(conn.query_row(
                    "SELECT channel_instance_id FROM sessions WHERE id = ?1",
                    [old.id],
                    |row| row.get::<_, InstanceId>(0)
                )?))
                .await
                .unwrap(),
            removed.id
        );
    }

    #[tokio::test]
    async fn an_instance_keeps_its_key_for_life_and_no_two_share_one() {
        let (_dir, store) = store().await;
        let libera = store
            .ensure_instance(Kind::Channel, "libera")
            .await
            .unwrap();
        let oftc = store.ensure_instance(Kind::Channel, "oftc").await.unwrap();
        // The same name of another kind is another instance.
        let provider = store
            .ensure_instance(Kind::Provider, "libera")
            .await
            .unwrap();
        assert_ne!(libera.key, oftc.key);
        assert_ne!(libera.key, provider.key);
        assert_ne!(libera.key, [0; 16]);
        // Reading it again, and ensuring it again, change nothing.
        let again = store
            .ensure_instance(Kind::Channel, "libera")
            .await
            .unwrap();
        assert_eq!(again.key, libera.key);

        // A rename is the same instance. A removal leaves the key with the tombstone, and a new
        // instance of the name has a key of its own.
        store
            .rename_instance(Kind::Channel, "libera", "freenode", at(2), |_| Ok(()))
            .await
            .unwrap();
        let renamed = store
            .instance(Kind::Channel, "freenode")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((renamed.id, renamed.key), (libera.id, libera.key));
        store
            .remove_instance(Kind::Channel, "freenode", at(3))
            .await
            .unwrap();
        let successor = store
            .ensure_instance(Kind::Channel, "freenode")
            .await
            .unwrap();
        assert_ne!(successor.key, libera.key);
        let tombstone = store
            .instances()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == libera.id)
            .unwrap();
        assert_eq!(tombstone.key, libera.key);
    }
}
