//! The `fields` of a stdio toolset: the environment variables each instance fills in (PLAN
//! section 8.2).
//!
//! A stdio MCP server has no `Describe`, so its table declares the settings an instance has, as
//! `fields = { GITHUB_TOKEN = { label = "GitHub token", secret = true } }`. Each field is an
//! environment variable. The instance sets its value in `env`, the core checks that against the
//! fields ([`doozers_types::validate_settings`]), and the server gets it in its environment.

use serde::{Deserialize, Serialize};

/// One field of a stdio toolset's `fields` table, keyed by the environment variable's name. Every
/// value is a string, as an environment variable's is.
///
/// A field with a `default` is optional and the server gets the default when `env` doesn't set it.
/// Otherwise a field is required unless `required = false` says it isn't. A secret has no default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsetField {
    /// A short name for a form, e.g. `GitHub token`. Default: the variable's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// One or two sentences saying what the variable does and what to enter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Whether the instance must set it. Default: `true`, or `false` with a `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// The value the server gets when the instance sets none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Whether the value is a credential. Default: `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<bool>,
}
