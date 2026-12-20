//! What an agent may refer to (PLAN section 6.1): the references in its `agent.toml`, checked
//! against who the agent belongs to and what exists now.
//!
//! | | Global agent | User agent |
//! |---|---|---|
//! | Providers | Global only | Global ones its owner may use, plus the owner's own `my:<name>/<model>` |
//! | Toolsets | Global only | Global, plus `my_<name>__<tool>` once users have toolsets |
//! | Environments | All | All |
//!
//! A reference that fails is *flagged*: the agent's page lists it ([`problems`]), and a turn that
//! meets it fails with the reason. Nothing refuses to load an agent for it, because what exists
//! changes while Doozers runs, and an owner change can leave an agent with a reference it may no
//! longer have. The two kinds of problem are checked apart:
//!
//! - [`scope_problems`] are the references the agent's owner doesn't allow. They depend on the
//!   agent's file alone, so creating and editing refuse them, and every turn checks them first.
//! - [`model_problems`] are models whose provider doesn't run now: missing or disabled.
//!
//! Each kind of user-owned instance adds its cases here: a `my:` model is a
//! [`scope_problems`] case for a global agent, and a missing or disabled one a [`model_problems`]
//! case for the user agent. `[[jobs]]` are a case of the file, not of a reference: a user agent
//! with them doesn't load ([`AgentConfig::owner`]).

use crate::config::{AgentConfig, ConfigError, KeyPath, ModelRef};
use crate::registry::{PREFIX_SEPARATOR, Registry};

/// Something an agent refers to that it can't use, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceProblem {
    /// Where the agent's file names it, such as `tools[2]` or `compaction_model`.
    pub key: KeyPath,
    /// The reference as the agent writes it: a model, or a tool glob.
    pub reference: String,
    /// Why the agent can't use it.
    pub reason: String,
}

impl std::fmt::Display for ReferenceProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}`: {}", self.reference, self.reason)
    }
}

/// Whether the tool glob `glob` names a user's toolset: a `_` in the part before the first `__`
/// (`my_gmail__search_mail`). A global toolset's name never has one.
fn names_user_toolset(glob: &str) -> bool {
    glob.split_once(PREFIX_SEPARATOR)
        .is_some_and(|(toolset, _)| toolset.contains('_'))
}

/// The models `agent` names (`models`, `compaction_model`, and each job's `model`) with the key
/// that names each, in the order the agent names them, each reference once.
fn named_models(agent: &AgentConfig) -> Vec<(KeyPath, &ModelRef)> {
    let root = KeyPath::root();
    let models = agent
        .models
        .iter()
        .enumerate()
        .map(|(i, model)| (root.key("models").index(i), model));
    let compaction = agent
        .compaction_model
        .iter()
        .map(|model| (root.key("compaction_model"), model));
    let jobs = agent.jobs.iter().enumerate().filter_map(|(i, job)| {
        let key = root.key("jobs").index(i).key("model");
        job.model.as_ref().map(|model| (key, model))
    });
    let mut seen = std::collections::BTreeSet::new();
    models
        .chain(compaction)
        .chain(jobs)
        .filter(|(_, model)| seen.insert(model.to_string()))
        .collect()
}

/// The references of `agent` that its owner doesn't allow it, in file order.
pub fn scope_problems(agent: &AgentConfig) -> Vec<ReferenceProblem> {
    if !agent.is_global() {
        return Vec::new();
    }
    let root = KeyPath::root();
    let toolsets = [("tools", &agent.tools), ("ask", &agent.ask)]
        .into_iter()
        .flat_map(|(key, globs)| {
            let root = &root;
            globs
                .iter()
                .enumerate()
                .filter(|(_, glob)| names_user_toolset(glob))
                .map(move |(i, glob)| ReferenceProblem {
                    key: root.key(key).index(i),
                    reference: glob.clone(),
                    reason: "a global agent may use only global toolsets, and this names a \
                             user's toolset"
                        .to_owned(),
                })
        });
    let providers = named_models(agent)
        .into_iter()
        .filter(|(_, model)| model.user)
        .map(|(key, model)| ReferenceProblem {
            key,
            reference: model.to_string(),
            reason: "a global agent may use only global providers, and this names a user's own \
                     provider"
                .to_owned(),
        });
    toolsets.chain(providers).collect()
}

/// The first reference `agent`'s owner doesn't allow it, as a configuration error at its key in
/// `agent.toml`: what creating and editing refuse.
pub(super) fn allowed(agent: &AgentConfig) -> Result<(), ConfigError> {
    match scope_problems(agent).into_iter().next() {
        None => Ok(()),
        Some(problem) => Err(ConfigError::at(
            &agent.dir.join("agent.toml"),
            problem.key,
            problem.reason,
        )),
    }
}

/// `agent`'s owner as a configuration error at `owner` in `agent.toml` unless the user exists.
pub(super) fn owner_exists(registry: &Registry, agent: &AgentConfig) -> Result<(), ConfigError> {
    match &agent.owner {
        Some(owner) if registry.users().get().user(owner).is_none() => Err(ConfigError::at(
            &agent.dir.join("agent.toml"),
            KeyPath::root().key("owner"),
            format!("there is no user `{owner}`"),
        )),
        _ => Ok(()),
    }
}

/// The models `agent` names (`models`, `compaction_model`, and each job's `model`) whose provider
/// can't serve them now, in the order the agent names them, each once: the provider is missing or
/// disabled, or, for a user's `my:` model, its owner is disabled. A global agent's `my:` model is
/// a [`scope_problems`] case and isn't repeated here. An agent loads whatever its models say,
/// because providers change while Doozers runs.
pub fn model_problems(registry: &Registry, agent: &AgentConfig) -> Vec<ReferenceProblem> {
    named_models(agent)
        .into_iter()
        .filter(|(_, model)| !(model.user && agent.is_global()))
        .filter_map(|(key, model)| {
            registry
                .model_problem(agent.owner.as_ref(), model)
                .map(|reason| ReferenceProblem {
                    key,
                    reference: model.to_string(),
                    reason,
                })
        })
        .collect()
}

/// Every problem with what `agent` refers to: [`scope_problems`], then [`model_problems`].
pub fn problems(registry: &Registry, agent: &AgentConfig) -> Vec<ReferenceProblem> {
    let mut all = scope_problems(agent);
    all.extend(model_problems(registry, agent));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_prefix_with_an_underscore_names_a_user_toolset() {
        for user in [
            "my_gmail__search_mail",
            "my_gmail__*",
            "my_*__search",
            "a_b__c__d",
        ] {
            assert!(names_user_toolset(user), "{user}");
        }
        for global in [
            "gmail__search_mail",
            "gmail__my_tool",
            "github__*",
            "*__search",
            "memory_*",
            "memory_add",
            "my_*",
            "load_skill",
            "*",
        ] {
            assert!(!names_user_toolset(global), "{global}");
        }
    }
}
