//! Storage for the Doozers core: the SQLite database and files under the data root.
//!
//! [`Store`] is the database (`data/doozers.db`, PLAN 11.4): open it once with [`Store::open`],
//! clone the handle freely, and call its typed methods; callers never write SQL. The schema,
//! concurrency model, and migrations are described in `Docs/technical/storage.md`.
//!
//! [`BlobStore`] is the content-addressed file store under `data/blobs/` (PLAN 11.5), with its
//! metadata in the database.
//!
//! [`MemoryStore`] is an agent's memory database (`agents/<agent>/memory.db`), a separate
//! SQLite file with its own migrations ([`MEMORY_SCHEMA_VERSION`]) and its own typed methods.
//!
//! Conventions shared by every method:
//!
//! - Times are [`Timestamp`]s, stored as Unix milliseconds, so they come back truncated to the
//!   millisecond. Methods that depend on the current time take it as a `now` argument.
//! - Row ids ([`SessionId`] and friends) are opaque newtypes over SQLite rowids.

mod blobs;
mod conversations;
mod db;
mod error;
mod inbox;
mod instance_access;
mod instance_admin;
mod instance_settings;
mod instances;
mod jobs;
mod journal_mode;
mod memory;
mod messages;
mod migrate;
mod oidc;
mod outbox;
mod plugins;
mod routes;
mod search;
mod secrets;
mod sessions;
mod ssh_keys;
mod ssh_known_hosts;
mod time;
mod toolsets;
mod usage;
mod user_channel_identities;
mod user_data;
mod user_invites;
mod user_link_codes;
mod user_passkeys;
mod user_passwords;
mod user_sign_in_methods;
mod users;
mod web_sessions;
mod workspaces;

pub use blobs::{
    Blob, BlobMeta, BlobReader, BlobStore, SWEEP_GRACE, SweepGuard, SweepHold, SweepReport,
};
pub use conversations::{
    ConversationAccess, ConversationActivity, ConversationDeletion, ConversationMessage,
    ConversationTranscript,
};
pub use db::{OpenOptions, Store};
pub use error::{BoxError, Error, Result};
pub use inbox::{InboxEntry, InboxId, InboxState, NewInboxEvent};
pub use instance_access::Access;
pub use instance_settings::NewInstance;
pub use instances::{Instance, InstanceId, InstanceKey, InstanceRows, RenamedRows};
pub use jobs::{JobKey, RuntimeJob, RuntimeJobId};
pub use journal_mode::{JournalMode, ParseJournalModeError};
pub use memory::{
    CoreMemories, CoreOverflow, CoreScope, MAX_MEMORY_CHARS, Memory, MemoryEdit, MemoryGroup,
    MemoryId, MemoryOwner, MemoryScope, MemoryStore, MemoryViewer, NewMemory,
};
pub use messages::{
    Appended, Entry, History, Slot, StoredMessage, StoredMessageId, Summary, SummaryId,
};
pub use migrate::{MEMORY_SCHEMA_VERSION, MigrationPlan, SCHEMA_VERSION};
pub use oidc::{
    MAX_PROVIDER_ID_LEN, MAX_SUBJECT_LEN, OidcConnection, OidcProvider, OidcProviderSettings,
    is_provider_id,
};
pub use outbox::{NewOutbox, OutboxEntry, OutboxId, OutboxTarget};
pub use plugins::{NewPlugin, StoredPlugin};
pub use routes::{NewRoute, RouteId, StoredRoute};
pub use search::{SNIPPET_ELLIPSIS, SNIPPET_END, SNIPPET_START, SearchHit, SearchScope};
pub use secrets::{SealedValue, SecretRecord, WrappedKey};
pub use sessions::{Session, SessionId, SessionKey, SessionKind, SessionSummary};
pub use ssh_keys::{NewSshKey, SshKeyId, SshKeyRecord};
pub use ssh_known_hosts::{KnownHostId, KnownHostRecord, NewKnownHost};
pub use toolsets::StoredToolset;
pub use usage::{AgentUsage, ModelUsage, UsageRecord};
pub use user_channel_identities::ChannelIdentity;
pub use user_data::{TOMBSTONE, UserData, UserDataDeletion};
pub use user_invites::{InviteKind, UserInvite};
pub use user_link_codes::{LINK_CODE_SALT_LEN, LinkCodeRow, LinkRedeemed};
pub use user_passkeys::{NewPasskey, PasskeyId, PasskeyKind, StoredPasskey};
pub use user_passwords::StoredPassword;
pub use user_sign_in_methods::SignInMethodRef;
pub use users::{
    ImportedUser, NewIdentity, NewUser, Role, StoredIdentity, StoredUser, UserPreferences,
    UserState, Verification, canonical_identity,
};
pub use web_sessions::{SignInMethod, WebSession};
pub use workspaces::{DeleteReason, NewWorkspace, WorkspaceOwner, WorkspaceRecord, WorkspaceState};

use doozers_types::Timestamp;
use rusqlite::{Params, Row, Statement};

/// Defines a rowid newtype.
macro_rules! row_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(i64);

        impl $name {
            /// Wraps a raw rowid, e.g. one an admin passed on the command line.
            pub const fn new(raw: i64) -> Self {
                Self(raw)
            }

            /// The raw rowid.
            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }

        impl rusqlite::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                self.0.to_sql()
            }
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                i64::column_result(value).map(Self)
            }
        }
    };
}
pub(crate) use row_id;

/// Runs a prepared query and converts every row with `f`.
pub(crate) fn query_all<T>(
    stmt: &mut Statement<'_>,
    params: impl Params,
    mut f: impl FnMut(&Row<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(f(row)?);
    }
    Ok(out)
}

/// Runs a prepared query and converts its first row, if any, with `f`.
pub(crate) fn query_opt<T>(
    stmt: &mut Statement<'_>,
    params: impl Params,
    f: impl FnOnce(&Row<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let mut rows = stmt.query(params)?;
    rows.next()?.map(f).transpose()
}

/// Parses a stored id column (`AgentId`, `UserId`, ...), mapping a bad value to
/// [`Error::Corrupt`].
pub(crate) fn parse_id<T, E: std::fmt::Display>(
    value: String,
    new: impl FnOnce(String) -> Result<T, E>,
) -> Result<T> {
    new(value).map_err(|e| Error::corrupt(e.to_string()))
}

/// Reads a millisecond timestamp column.
pub(crate) fn get_time(row: &Row<'_>, idx: usize) -> Result<Timestamp> {
    time::from_millis(row.get(idx)?)
}

/// Reads a nullable millisecond timestamp column.
pub(crate) fn get_opt_time(row: &Row<'_>, idx: usize) -> Result<Option<Timestamp>> {
    row.get::<_, Option<i64>>(idx)?
        .map(time::from_millis)
        .transpose()
}
