//! `usage`: one row per provider request (PLAN 11.7). Recorded only; v1 has no budgets.

use doozers_types::{AgentId, Timestamp, Usage, UserId};
use rusqlite::params;

use crate::instances::{InstanceId, provider_id};
use crate::sessions::SessionId;
use crate::time::to_millis;
use crate::{Error, Result, Store, parse_id, query_all};

/// One provider request, for [`Store::record_usage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    /// When the request finished.
    pub at: Timestamp,
    /// The provider instance's name.
    pub provider: String,
    /// The id of the provider instance, if the caller has it: the row is recorded against it
    /// though the instance was renamed or removed since the request began. A user's provider is
    /// found by its id only. `None` names a global instance by `provider`.
    pub provider_instance: Option<InstanceId>,
    /// The model id.
    pub model: String,
    /// The agent that made the request.
    pub agent: AgentId,
    /// The turn's requester, if any.
    pub user: Option<UserId>,
    /// The session, if any.
    pub session: Option<SessionId>,
    /// Token counts (`input_tokens` excludes cached tokens).
    pub usage: Usage,
    /// Whether the request went to a fallback model (PLAN 6.10).
    pub fallback: bool,
}

/// Totals for one agent, from [`Store::usage_by_agent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentUsage {
    /// The agent.
    pub agent: AgentId,
    /// Provider requests.
    pub requests: u64,
    /// Requests that went to a fallback model.
    pub fallbacks: u64,
    /// Summed token counts. `Usage::cache_hit_rate` gives the prompt cache hit rate.
    pub tokens: Usage,
}

/// Totals for one agent, provider instance, and model, from [`Store::usage_by_model`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsage {
    /// The agent.
    pub agent: AgentId,
    /// The provider instance.
    pub provider: String,
    /// The model id.
    pub model: String,
    /// Provider requests.
    pub requests: u64,
    /// Requests that went to a fallback model.
    pub fallbacks: u64,
    /// Summed token counts.
    pub tokens: Usage,
}

fn to_i64(value: u64, what: &str) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::invalid(format!("{what} {value} exceeds i64::MAX")))
}

fn to_u64(value: i64, what: &str) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::corrupt(format!("{what} {value} is negative")))
}

/// The four summed token columns starting at column `first`.
fn summed_tokens(row: &rusqlite::Row<'_>, first: usize) -> Result<Usage> {
    Ok(Usage {
        input_tokens: to_u64(row.get(first)?, "input_tokens")?,
        output_tokens: to_u64(row.get(first + 1)?, "output_tokens")?,
        cache_read_tokens: to_u64(row.get(first + 2)?, "cache_read_tokens")?,
        cache_write_tokens: to_u64(row.get(first + 3)?, "cache_write_tokens")?,
    })
}

impl Store {
    /// Records one provider request.
    pub async fn record_usage(&self, record: UsageRecord) -> Result<()> {
        let u = record.usage;
        let tokens = [
            to_i64(u.input_tokens, "input_tokens")?,
            to_i64(u.output_tokens, "output_tokens")?,
            to_i64(u.cache_read_tokens, "cache_read_tokens")?,
            to_i64(u.cache_write_tokens, "cache_write_tokens")?,
        ];
        self.write(move |conn| {
            let provider = provider_id(conn, record.provider_instance, &record.provider)?;
            conn.prepare_cached(
                "INSERT INTO usage (at, provider_instance_id, model, agent, user_id, session_id,
                    input_tokens,
                    output_tokens, cache_read_tokens, cache_write_tokens, fallback)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                to_millis(record.at),
                provider,
                record.model,
                record.agent.as_str(),
                record.user.as_ref().map(UserId::as_str),
                record.session,
                tokens[0],
                tokens[1],
                tokens[2],
                tokens[3],
                record.fallback,
            ])?;
            Ok(())
        })
        .await
    }

    /// Totals per agent for requests at or after `since` (all time if `None`), sorted by agent.
    pub async fn usage_by_agent(&self, since: Option<Timestamp>) -> Result<Vec<AgentUsage>> {
        let since = since.map(to_millis);
        self.read(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT agent, count(*), sum(fallback), sum(input_tokens), sum(output_tokens),
                        sum(cache_read_tokens), sum(cache_write_tokens)
                 FROM usage WHERE ?1 IS NULL OR at >= ?1
                 GROUP BY agent ORDER BY agent",
            )?;
            query_all(&mut stmt, [since], |row| {
                Ok(AgentUsage {
                    agent: parse_id(row.get(0)?, AgentId::new)?,
                    requests: to_u64(row.get(1)?, "count")?,
                    fallbacks: to_u64(row.get(2)?, "fallbacks")?,
                    tokens: summed_tokens(row, 3)?,
                })
            })
        })
        .await
    }

    /// Totals per agent, provider instance, and model for requests at or after `since` and
    /// before `until` (unbounded where `None`), sorted by agent, provider, and model. A provider
    /// instance a user owns is `my:<name>`.
    pub async fn usage_by_model(
        &self,
        since: Option<Timestamp>,
        until: Option<Timestamp>,
    ) -> Result<Vec<ModelUsage>> {
        let (since, until) = (since.map(to_millis), until.map(to_millis));
        self.read(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT u.agent,
                        CASE WHEN i.owner IS NULL THEN i.name ELSE 'my:' || i.name END,
                        u.model, count(*), sum(u.fallback), sum(u.input_tokens),
                        sum(u.output_tokens), sum(u.cache_read_tokens), sum(u.cache_write_tokens)
                 FROM usage u JOIN instances i ON i.id = u.provider_instance_id
                 WHERE (?1 IS NULL OR u.at >= ?1) AND (?2 IS NULL OR u.at < ?2)
                 GROUP BY u.agent, u.provider_instance_id, u.model
                 ORDER BY u.agent, 2, u.model",
            )?;
            query_all(&mut stmt, [since, until], |row| {
                Ok(ModelUsage {
                    agent: parse_id(row.get(0)?, AgentId::new)?,
                    provider: row.get(1)?,
                    model: row.get(2)?,
                    requests: to_u64(row.get(3)?, "count")?,
                    fallbacks: to_u64(row.get(4)?, "fallbacks")?,
                    tokens: summed_tokens(row, 5)?,
                })
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::tests::session;
    use crate::sessions::tests::{at, store};

    fn record(agent: &str, secs: i64, usage: Usage, fallback: bool) -> UsageRecord {
        UsageRecord {
            at: at(secs),
            provider: "anthropic".into(),
            provider_instance: None,
            model: "claude".into(),
            agent: AgentId::new(agent).unwrap(),
            user: Some(UserId::new("owner").unwrap()),
            session: None,
            usage,
            fallback,
        }
    }

    fn tokens(input: u64, output: u64, read: u64, write: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: read,
            cache_write_tokens: write,
        }
    }

    #[tokio::test]
    async fn aggregates_per_agent_since_a_time() {
        let (_dir, store) = store().await;
        let s = session(&store, "c1").await;
        let mut first = record("jeeves", 10, tokens(100, 50, 0, 900), false);
        first.session = Some(s);
        store.record_usage(first).await.unwrap();
        store
            .record_usage(record("jeeves", 20, tokens(10, 40, 900, 0), true))
            .await
            .unwrap();
        store
            .record_usage(record("bunter", 5, tokens(1, 2, 3, 4), false))
            .await
            .unwrap();

        let all = store.usage_by_agent(None).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].agent.as_str(), "bunter");
        let jeeves = &all[1];
        assert_eq!((jeeves.requests, jeeves.fallbacks), (2, 1));
        assert_eq!(jeeves.tokens, tokens(110, 90, 900, 900));

        // `since` is inclusive.
        let recent = store.usage_by_agent(Some(at(10))).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].requests, 2);
        assert!(store.usage_by_agent(Some(at(21))).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn aggregates_per_agent_provider_and_model_in_a_period() {
        let (_dir, store) = store().await;
        let mut other_model = record("jeeves", 10, tokens(1, 1, 1, 1), true);
        other_model.model = "haiku".into();
        let mut other_provider = record("jeeves", 11, tokens(2, 2, 2, 2), false);
        other_provider.provider = "openai".into();
        for r in [
            record("jeeves", 0, tokens(100, 50, 0, 900), false),
            record("jeeves", 20, tokens(10, 40, 900, 0), false),
            other_model,
            other_provider,
            record("bunter", 5, tokens(1, 2, 3, 4), false),
        ] {
            store.record_usage(r).await.unwrap();
        }

        let all = store.usage_by_model(None, None).await.unwrap();
        let keys: Vec<_> = all
            .iter()
            .map(|u| (u.agent.as_str(), u.provider.as_str(), u.model.as_str()))
            .collect();
        assert_eq!(
            keys,
            [
                ("bunter", "anthropic", "claude"),
                ("jeeves", "anthropic", "claude"),
                ("jeeves", "anthropic", "haiku"),
                ("jeeves", "openai", "claude"),
            ]
        );
        assert_eq!((all[1].requests, all[1].fallbacks), (2, 0));
        assert_eq!(all[1].tokens, tokens(110, 90, 900, 900));
        assert_eq!((all[2].requests, all[2].fallbacks), (1, 1));

        // `since` is inclusive, `until` exclusive.
        let period = store
            .usage_by_model(Some(at(5)), Some(at(20)))
            .await
            .unwrap();
        let requests: Vec<_> = period.iter().map(|u| u.requests).collect();
        assert_eq!(requests, [1, 1, 1]);
        assert_eq!(period[0].agent.as_str(), "bunter");
        assert!(
            store
                .usage_by_model(Some(at(21)), None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn counts_beyond_sqlite_integers_are_rejected() {
        let (_dir, store) = store().await;
        let err = store
            .record_usage(record("jeeves", 1, tokens(u64::MAX, 0, 0, 0), false))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err}");
    }
}
