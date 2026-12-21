//! End to end tests of the whole daemon.
//!
//! Each test runs the real `doozers serve` binary on a temporary data root, with the test-only echo
//! channel plugin (`plugins/doozers-channel-echo`, launched through the plugin host and, where the
//! host has one, the sandbox) and a scripted fake provider: a loopback server that speaks the
//! OpenAI Chat Completions protocol, reached through the daemon's real `openai` provider. The
//! tests are the owner: they write messages into the echo plugin's `inject/` directory and read
//! what the daemon sends back from its `sent.jsonl`. No production code knows about the tests.
//!
//! - `chat`: a message to its reply, a tool call with approval, and `/stop`.
//! - `recovery`: killing the daemon mid-turn and starting it again.
//! - `jobs`: a configured job delivered through the outbox.
//! - `environments`: an agent working in a workspace of the echo environment plugin.
//! - `providers`: an agent whose model is an instance of the echo provider plugin.

#![cfg(feature = "provider-openai")]

mod chat;
mod environments;
mod harness;
mod jobs;
mod provider;
mod providers;
mod recovery;
