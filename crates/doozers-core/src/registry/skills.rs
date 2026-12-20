//! The per-agent skill index (PLAN section 6.6): which skill directories an agent sees.

use doozers_types::AgentId;
use tracing::warn;

use super::{Registry, RegistryError};
use crate::paths::PathsError;
use crate::skills::{self, SkillSet, SkillSource};

impl Registry {
    /// The skill sources for `agent`, lowest precedence first: every global toolset's `skills`
    /// directories (by instance name, then in listed order; their skills are named
    /// `<instance>__<skill>`), those of the toolsets the agent's owner owns (`my_<instance>__`,
    /// for a user's agent only), then `<root>/skills/`, then `agents/<agent>/skills/`. Local
    /// skills are bare, so only an agent skill can override a global one.
    ///
    /// # Errors
    ///
    /// [`PathsError::InvalidName`] if `agent` isn't a valid directory name.
    pub fn skill_sources(&self, agent: &AgentId) -> Result<Vec<SkillSource>, PathsError> {
        let config = self.config();
        let owner = config
            .agents
            .get(agent)
            .and_then(|agent| agent.owner.as_ref());
        let owned = config
            .user_toolsets
            .iter()
            .filter(|((user, _), _)| Some(user) == owner)
            .map(|(_, toolset)| toolset);
        let toolsets = config.toolsets.values().chain(owned).flat_map(|toolset| {
            toolset.skills.iter().map(|dir| SkillSource {
                dir: dir.clone(),
                prefix: Some(toolset.prefix()),
            })
        });
        let local = skills::agent_sources(&self.root, agent.as_str())?;
        Ok(toolsets.chain(local).collect())
    }

    /// Discovers `agent`'s skills from [`skill_sources`](Self::skill_sources) on a blocking
    /// thread. Skills that fail to load are logged and skipped.
    ///
    /// # Errors
    ///
    /// [`RegistryError::Paths`] for an invalid agent name, [`RegistryError::Task`] if the
    /// blocking task fails.
    pub async fn agent_skills(&self, agent: &AgentId) -> Result<SkillSet, RegistryError> {
        let sources = self.skill_sources(agent)?;
        let discovery = tokio::task::spawn_blocking(move || skills::discover(&sources)).await?;
        for warning in &discovery.warnings {
            warn!(%agent, %warning, "skill skipped");
        }
        Ok(discovery.skills)
    }
}
