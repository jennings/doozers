//! SDK for Doozers plugins: serves a component trait implementation as an out-of-process gRPC
//! plugin.
//!
//! A Doozers channel plugin is a binary named `doozers-channel-<name>` whose `main` hands a
//! [`doozers_types::Channel`] implementation to [`ChannelPlugin::run`]. A provider plugin is
//! `doozers-provider-<name>` and hands a [`doozers_types::Provider`] to [`ProviderPlugin::run`]. An
//! environment plugin is `doozers-environment-<name>` and hands a [`doozers_types::Environment`] to
//! [`EnvironmentPlugin::run`]. The binary then has two subcommands: `socket`, which is how Doozers
//! launches it, and `serve`, which runs it as a remote plugin for an operator. The SDK does the
//! plugin side of the protocol (PLAN sections 7.4 and 8):
//!
//! - the launch handshake: the magic cookie, the protocol choice, gRPC on the socket inherited as
//!   fd 3, the per-launch token from stdin checked on every call, and the handshake line;
//! - `doozers.plugin.v1.PluginService` (`Describe`, `Configure`, `Shutdown`, blob transfer),
//!   `grpc.health.v1.Health`, and the kind's service (`doozers.channel.v1.ChannelService`,
//!   `doozers.provider.v1.ProviderService`, or `doozers.environment.v1.EnvironmentService`), all
//!   with 16 MiB message limits;
//! - at-least-once event delivery: every event from [`Channel::events`] is written to the data
//!   directory before it's sent, and sent again until the core acks it, across restarts (a remote
//!   plugin keeps this for each instance, and sends it again after a reconnect);
//! - blobs: attachments in both directions through [`Blobs`], and the media in a provider's
//!   requests;
//! - exiting when the core goes away (stdin closes) or asks it to (`Shutdown`).
//!
//! The same plugin can instead run as a remote plugin (PLAN section 7.6) that its operator starts
//! and the core connects to over TCP: the `serve` subcommand of [`ChannelPlugin::run`], or, for a
//! plugin with its own command line, [`ChannelPlugin::serve_remote`] with a [`RemoteServer`]
//! (optionally TLS, and a [`RemoteAuth`] check of the core's token). [`ChannelPlugin::serve`] is
//! the launched half alone. [`ProviderPlugin`] has the same three entry points, with one provider
//! per connection of a remote plugin as for channels. [`EnvironmentPlugin`] has them too; a remote
//! environment plugin takes its own settings from the `[config]` table of its `serve --config`
//! file.
//!
//! With the `tls` feature (on by default), the `tls` module gives the plugin's own connections
//! `rustls` with the bundled Mozilla roots, and a remote plugin its TLS server config. The
//! `config` module parses durations and sizes in a plugin's `config` table the way `doozers.toml`
//! writes them.
//!
//! An environment plugin that checks a workspace's first use of an SSH host from its own network
//! can fetch the host's key with [`ssh::scan_host_key`].
//!
//! See [`ChannelPlugin`], [`ProviderPlugin`], and [`EnvironmentPlugin`] for complete examples. The
//! user guide's "Writing a plugin" page and `Docs/technical/plugin-sdk.md` in the repository
//! describe the behavior in detail.
//!
//! [`Channel::events`]: doozers_types::Channel::events

mod auth;
mod base;
mod blobs;
mod channel;
mod cli;
pub mod config;
mod configure;
pub mod convert;
mod dirs;
mod environment;
mod provider;
mod remote;
pub mod render;
mod run;
mod server;
mod spool;
pub mod ssh;
mod startup;
#[cfg(test)]
mod test_support;
#[cfg(feature = "tls")]
pub mod tls;

pub use async_trait::async_trait;
pub use base::Grants;
pub use blobs::Blobs;
pub use channel::ChannelPlugin;
pub use configure::Configure;
pub use doozers_types;
pub use environment::EnvironmentPlugin;
pub use provider::ProviderPlugin;
pub use remote::{RemoteAuth, RemoteServer, instance_data_dir};
