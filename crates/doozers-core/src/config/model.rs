//! Model references: `<provider instance>/<model id>` (PLAN section 6.10), and
//! `my:<provider instance>/<model id>` for a provider instance the agent's owner made.

use std::fmt;
use std::str::FromStr;

use serde::Deserialize;

use super::names::InstanceName;

/// What marks a model on a user's own provider instance: `my:ollama/qwen3:8b`. An instance name
/// never contains `:`, so no global provider is called this.
pub const USER_PREFIX: &str = "my:";

/// A model on a provider instance, written `<provider instance>/<model id>`, or
/// `my:<provider instance>/<model id>` for an instance the agent's owner owns. The text after
/// `my:` is split at the first `/`, so the model id may itself contain `/`
/// (`openrouter/anthropic/claude-sonnet-4.5`) or `:` (`my:ollama/qwen3:8b`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct ModelRef {
    /// The provider instance: a global one (an admin's), or, with [`user`](Self::user), one of
    /// the owner's own.
    pub provider: InstanceName,
    /// Whether the provider instance is the agent owner's own (`my:` before it).
    pub user: bool,
    /// The model id, passed to the provider unchanged.
    pub model: String,
}

impl FromStr for ModelRef {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = |why: &str| {
            format!(
                "invalid model {text:?}: {why}; write <provider instance>/<model id>, or \
                 my:<provider instance>/<model id> for your own provider"
            )
        };
        let (user, rest) = match text.strip_prefix(USER_PREFIX) {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (provider, model) = rest.split_once('/').ok_or_else(|| invalid("no `/`"))?;
        let provider = InstanceName::new(provider)
            .map_err(|_| invalid("the provider instance name is not valid"))?;
        if model.is_empty() {
            return Err(invalid("the model id is empty"));
        }
        Ok(Self {
            provider,
            user,
            model: model.to_owned(),
        })
    }
}

impl TryFrom<String> for ModelRef {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = if self.user { USER_PREFIX } else { "" };
        write!(f, "{prefix}{}/{}", self.provider, self.model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_model_refs_split_at_the_first_slash() {
        let cases = [
            (
                "anthropic/claude-sonnet-4-5",
                "anthropic",
                "claude-sonnet-4-5",
            ),
            (
                "openrouter/anthropic/claude-sonnet-4.5",
                "openrouter",
                "anthropic/claude-sonnet-4.5",
            ),
            ("ollama/qwen3:8b", "ollama", "qwen3:8b"),
            ("a/ ", "a", " "),
        ];
        for (text, provider, model) in cases {
            let parsed: ModelRef = text.parse().unwrap();
            assert_eq!(parsed.provider.as_str(), provider, "{text}");
            assert_eq!(parsed.model, model, "{text}");
            assert_eq!(parsed.to_string(), text);
        }
    }

    #[test]
    fn invalid_model_refs() {
        let cases = [
            ("claude", "no `/`"),
            ("", "no `/`"),
            ("/claude", "provider instance name"),
            ("open_router/x", "provider instance name"),
            ("anthropic/", "model id is empty"),
            ("my:ollama", "no `/`"),
            ("my:/kimi", "provider instance name"),
            ("my:ollama/", "model id is empty"),
            ("my:my:ollama/x", "provider instance name"),
            ("My:ollama/x", "provider instance name"),
        ];
        for (text, reason) in cases {
            let err = text.parse::<ModelRef>().unwrap_err();
            assert!(err.contains(reason), "{text:?}: {err}");
            assert!(err.contains("<provider instance>/<model id>"), "{err}");
        }
    }

    #[test]
    fn a_leading_my_marks_the_agent_owners_own_provider() {
        let cases = [
            ("my:ollama/kimi-k2", "ollama", "kimi-k2"),
            ("my:ollama/qwen3:8b", "ollama", "qwen3:8b"),
            (
                "my:openrouter/anthropic/claude",
                "openrouter",
                "anthropic/claude",
            ),
        ];
        for (text, provider, model) in cases {
            let parsed: ModelRef = text.parse().unwrap();
            assert!(parsed.user, "{text}");
            assert_eq!(parsed.provider.as_str(), provider, "{text}");
            assert_eq!(parsed.model, model, "{text}");
            assert_eq!(parsed.to_string(), text);
        }
        let global: ModelRef = "ollama/kimi-k2".parse().unwrap();
        assert!(!global.user);
        assert_ne!(global, "my:ollama/kimi-k2".parse().unwrap());
    }
}
