//! Channels (PLAN sections 4.2, 10): the built-in web channel, and the channel instances, which
//! live in the database and are run by the plugin host (`Docs/technical/instances.md`).
//!
//! [`ChannelHost`] is what the instance manager needs to keep channel instances: it asks each
//! plugin what its settings are, checks an instance against them and the limits of the plugin's
//! `doozers.toml` table, and starts, replaces, and stops the instance in the plugin host.
//! [`import_tables`] turns the `[channel.<name>]` tables into instances on the first start.

pub mod chat_ids;
mod host;
mod import;
#[cfg(feature = "channel-web")]
pub mod web;

pub use host::{CORE, ChannelHost, PluginRestarts, core_fields};
pub use import::{
    ChannelImport, IgnoredConfig, ImportError, ImportOptions, complete_import, import_tables,
};
