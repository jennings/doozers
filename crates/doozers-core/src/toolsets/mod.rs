//! Toolsets: MCP servers the core launches in their sandbox or reaches over HTTP (PLAN sections
//! 7.5, 7.6, 7.9, 7.10). See `Docs/technical/toolsets.md`.
//!
//! [`ToolsetLauncher`] makes one connection to one toolset instance. A stdio server's `command` is
//! resolved with the operator's `PATH`, its install prefix (and its script interpreter's) is
//! granted read and execute ([`grants`]), and it runs through the sandbox trampoline with a
//! per-instance spec in `run/sandbox/toolset/<id>.json`, its data directory `data/toolset/<id>/`,
//! network off unless granted, and only the environment its instance's settings make beyond the
//! sandbox's scrubbed environment.
//!
//! [`ToolsetHost`] supervises every running instance ([`lifecycle`]): starts, restarts with
//! backoff, `idle_stop`, and the tool-list cache ([`cache`]). It adds, replaces, and removes one
//! instance while Doozers runs.
//!
//! The instances themselves are rows of the database, kept by the generic
//! [instance manager](crate::instances) over a [`ToolsetInstanceHost`] ([`instances`]): the
//! plugins are the built-in `mcp` (a remote MCP server) and the stdio `[toolset.<name>]` tables of
//! `doozers.toml`. [`import`] turns the tables and the stored MCP servers of earlier versions into
//! instances on the first start, and [`SignIns`] ([`sign_in`]) holds each user's OAuth sign-in to
//! the instances that need one.

mod cache;
pub(crate) mod credentials;
mod grants;
mod host;
mod import;
pub mod instances;
mod launch;
mod lifecycle;
pub(crate) mod oauth;
mod sign_in;
mod spec;

#[cfg(test)]
mod tests;

pub use self::host::ToolsetHost;
pub use self::import::{ImportError, NotImported, ToolsetImport, import};
pub use self::instances::{ToolsetInstanceHost, mcp_fields};
pub use self::launch::{ResolvedProgram, ToolsetLauncher};
pub use self::lifecycle::{HEALTHY_RESET, RESTART_BACKOFF_MAX, RESTART_BACKOFF_MIN};
pub use self::sign_in::{SIGN_IN_TTL, SignInError, SignInView, SignIns};
pub(crate) use self::spec::{settings_of_spec, spec_of_view};
