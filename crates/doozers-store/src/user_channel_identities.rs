//! `user_channel_identities`: the identities a user linked through one of their own channel
//! instances (PLAN 3.2).
//!
//! A user's channel is theirs alone, and its owner chooses how it decides who a sender is: an IRC
//! server of their own, a mailbox they can plant mail in. So an identity linked through it acts
//! as the user on that channel and nowhere else. It is never in `user_identities`, which every
//! other channel reads, and nothing but [`Store::user_channel_identities`] reads this table.
//!
//! A row is made by [`Store::user_link_code_redeem`] when the message came through a user's
//! channel. It is deleted with the channel instance (the instance row stays as a tombstone, so
//! the removal does it, not the foreign key) and with the user.

use doozers_types::{Kind, Timestamp, UserId};
use rusqlite::{Connection, params};

use crate::instances::{InstanceId, qualified_name_sql};
use crate::time::to_millis;
use crate::users::canonical_identity;
use crate::{Error, Result, Store, get_time, parse_id, query_all};

/// An identity that acts as a user on one channel instance only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelIdentity {
    /// The channel instance, `<owner>:<name>`: how the rows of a user's instance name it.
    pub channel: String,
    /// The identity, `<namespace>:<native id>`, in [canonical form](canonical_identity).
    pub identity: String,
    /// Whose it is: the owner of the channel.
    pub user: UserId,
    /// When it was linked.
    pub verified_at: Timestamp,
}

/// Links `native_id` in `namespace` to `user` on the channel instance `channel` (inside a write
/// transaction).
///
/// # Errors
///
/// [`Error::IdentityTaken`] if the identity is linked on this channel already.
pub(crate) fn link(
    conn: &Connection,
    channel: InstanceId,
    user: &UserId,
    namespace: &str,
    native_id: &str,
    now: Timestamp,
) -> Result<()> {
    let joined = canonical_identity(&format!("{namespace}:{native_id}"));
    let native_id = joined
        .strip_prefix(namespace)
        .and_then(|rest| rest.strip_prefix(':'))
        .ok_or_else(|| Error::invalid(format!("the identity {joined} changed its namespace")))?;
    let taken: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM user_channel_identities
             WHERE channel_instance_id = ?1 AND namespace = ?2 AND native_id = ?3)",
        )?
        .query_row(params![channel, namespace, native_id], |row| row.get(0))?;
    if taken {
        return Err(Error::IdentityTaken { identity: joined });
    }
    conn.prepare_cached(
        "INSERT INTO user_channel_identities
            (channel_instance_id, namespace, native_id, user_id, verified_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        channel,
        namespace,
        native_id,
        user.as_str(),
        to_millis(now)
    ])?;
    Ok(())
}

/// Deletes the identities linked through the channel instance `channel` (inside a write
/// transaction).
pub(crate) fn clear_channel(conn: &Connection, channel: InstanceId) -> Result<()> {
    conn.prepare_cached("DELETE FROM user_channel_identities WHERE channel_instance_id = ?1")?
        .execute([channel])?;
    Ok(())
}

impl Store {
    /// Every identity linked through a live channel instance, by channel, then identity.
    pub async fn user_channel_identities(&self) -> Result<Vec<ChannelIdentity>> {
        self.read(|conn| listed(conn, None)).await
    }

    /// The identities linked through the live channel instance `channel`, by identity.
    pub async fn user_channel_identities_of(
        &self,
        channel: InstanceId,
    ) -> Result<Vec<ChannelIdentity>> {
        self.read(move |conn| listed(conn, Some(channel))).await
    }

    /// Revokes one identity linked through the channel instance `channel`: `identity` is the
    /// joined `<namespace>:<native id>`, as [`ChannelIdentity::identity`] has it. Returns whether
    /// there was such a link.
    pub async fn user_channel_identity_remove(
        &self,
        channel: InstanceId,
        identity: &str,
    ) -> Result<bool> {
        let identity = identity.to_owned();
        self.write(move |conn| {
            let removed = conn
                .prepare_cached(
                    "DELETE FROM user_channel_identities
                     WHERE channel_instance_id = ?1 AND namespace || ':' || native_id = ?2",
                )?
                .execute(params![channel, identity])?;
            Ok(removed > 0)
        })
        .await
    }
}

/// The links through live channel instances, or through `channel` alone.
fn listed(conn: &Connection, channel: Option<InstanceId>) -> Result<Vec<ChannelIdentity>> {
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT ",
        qualified_name_sql!("i"),
        ", c.namespace || ':' || c.native_id, c.user_id, c.verified_at
         FROM user_channel_identities c
         JOIN instances i ON i.id = c.channel_instance_id
         WHERE i.kind = ?1 AND i.deleted_at IS NULL AND (?2 IS NULL OR i.id = ?2)
         ORDER BY 1, 2"
    ))?;
    query_all(&mut stmt, params![Kind::Channel.as_str(), channel], |row| {
        Ok(ChannelIdentity {
            channel: row.get(0)?,
            identity: row.get(1)?,
            user: parse_id(row.get(2)?, UserId::new)?,
            verified_at: get_time(row, 3)?,
        })
    })
}
