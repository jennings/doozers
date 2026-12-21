# Writing a plugin

This page shows how to write a channel or provider plugin in Rust with the `doozers-plugin-sdk`
crate.

Channels other than the built-in web chat are plugins. A channel plugin is a binary named
`doozers-channel-<name>`, found in `<DOOZERS_HOME>/plugins/` or on `PATH`. Doozers starts one
process for each configured instance. A model provider that Doozers doesn't have built in is a
plugin too, named `doozers-provider-<name>`. [Writing a provider](#writing-a-provider) shows how it
differs.

Toolsets are ordinary MCP servers and need no SDK.

## What Doozers does for you

Doozers starts the plugin in a sandbox. The only directory it can write to is the instance's data
directory, `<DOOZERS_HOME>/data/channel/<id>/`, named by the instance's id (shown as **Id** on the
channel's page in the web UI), so a rename moves nothing.

Doozers sends the plugin the instance's `config` table with secrets already filled in. A plugin
never reads `doozers.toml`, and never listens on a socket.

The SDK handles the connection to Doozers. You write a type that implements the `Channel` trait from
`doozers-types`. It says what the channel can do, produces inbound events, takes acks, and sends
messages.

## A minimal channel

`Cargo.toml`:

```toml
[package]
name = "doozers-channel-example"
version = "0.1.0"
edition = "2024"

[dependencies]
futures = "0.3"
doozers-plugin-sdk = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

`src/main.rs`:

```rust
use std::process::ExitCode;

use futures::stream::{self, BoxStream, StreamExt as _};
use doozers_plugin_sdk::doozers_types::{
    Channel, ChannelEvent, ChannelInfo, EventId, MessageId, OutboundMessage, OutputMode, Result,
};
use doozers_plugin_sdk::{ChannelPlugin, Configure, async_trait};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    server: String,
}

struct Example {
    info: ChannelInfo,
}

#[async_trait]
impl Channel for Example {
    fn info(&self) -> &ChannelInfo {
        &self.info
    }

    async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>> {
        Ok(stream::pending().boxed()) // connect and yield inbound messages here
    }

    async fn ack(&self, _event: &EventId) -> Result<()> {
        Ok(())
    }

    async fn send(&self, msg: OutboundMessage) -> Result<MessageId> {
        // render msg.markdown for the service and deliver it
        Ok(MessageId::new("1")?)
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    ChannelPlugin::new("example", env!("CARGO_PKG_VERSION"))
        .output(OutputMode::Blocks)
        .run(|ctx: Configure| async move {
            let config: Config = ctx.parse_config()?;
            Ok(Example {
                info: ChannelInfo {
                    identity_namespace: format!("example:{}", config.server),
                    output: OutputMode::Blocks,
                    can_initiate: false,
                },
            })
        })
        .await
}
```

Install the binary where Doozers finds it and configure an instance:

```toml
[channel.home]
component = "example"
config = { server = "chat.example.com" }
```

`run` gives the binary two subcommands. Doozers launches it with `socket`; run by hand, that only
says that it's a Doozers plugin and exits. An operator can also run it as a
[remote plugin](remote-plugins.md) with `serve`.

## The pieces

`ChannelPlugin::new(name, version)` describes the plugin. `name` is the `<name>` in
`doozers-channel-<name>`. Its builder methods are:

- `output`: `Blocks` for chat services without message edits, `Deltas` for live streaming. For now,
  plugin channels get `blocks` output either way, and only the built-in web channel streams.
- `can_initiate`: whether the channel can message an identity that hasn't written first. Scheduled
  jobs and login codes need it.
- `requested_grants`: sandbox grants to suggest to the operator. They're shown in `doozers status`
  and never applied by themselves.
- `instance_fields`: the settings an instance has ([Declare your settings](#declare-your-settings)).

Call `run(configure)` first thing in `main` and return its exit code. `configure` runs when Doozers
sends the instance config.

For a bad config, return `Error::InvalidRequest`. Doozers shows the message and doesn't start the
instance. `ctx.parse_config()` does this for you, naming the offending key.

The identity namespace your channel reports must be the plugin's name, or the name, a colon, and
more. For example, `irc` or `irc:libera.chat`, but not `ircx`. Each `:`-separated part must be
non-empty, without spaces. Instances in the same namespace share identities.

Keep your state, such as session files and cursors, in `ctx.data_dir()`. It's the instance's own
directory, kept across restarts and upgrades. The `doozers-sdk/` subdirectory belongs to the SDK.

## Declare your settings

List the settings your channel accepts with `instance_fields`. Each `InstanceField` has a key, a
label and help text for a form, a type, whether it's required, a default, and whether it's a secret:

```rust
use doozers_plugin_sdk::doozers_types::InstanceField;

ChannelPlugin::new("example", env!("CARGO_PKG_VERSION"))
    .instance_fields([
        InstanceField::string("server")
            .label("Server")
            .help("The chat server's host name.")
            .required(),
        InstanceField::integer("port").label("Port").default_value(6697),
        InstanceField::choice("tls", ["implicit", "starttls"]).label("TLS"),
        InstanceField::string_list("rooms").label("Rooms to join"),
        InstanceField::string("password").label("Password").secret(),
    ])
```

The types are:

- `string`, `integer`, `boolean`, and `choice` (an enum, with its values, and optionally a label for
  each value that a form shows in place of it)
- `string_list`, a list of strings
- `byte_size`, a whole number of bytes or text such as `"50 MiB"`, the way `ByteSize` reads it
- `duration`, text such as `"30s"` or `"1h30m"`, the way `HumanDuration` reads it
- `string_map`, a table of strings to strings, such as HTTP headers

A key is a name in the instance's `config` table. Write `imap.host` for the `host` key of an `imap`
table. A secret is a `string` or a `string_map`. Mark a value that spans lines, such as a PEM
certificate, with `multiline`, so a form offers a text area.

Doozers checks an instance's `config` against the fields before it calls your `configure`. It
refuses a key that no field declares, a required field that isn't set, and a value of the wrong
type. List every key your `configure` accepts. Your own validation still runs afterwards, for what a
field can't say, such as a port range.

A setting left blank, an empty string or one of only spaces, counts as not set. Your `configure`
doesn't see it at all, so it applies the default as it does for a key that isn't there.

A plugin that declares no fields isn't checked, and declaring an empty list says it has no settings.

Check your list with `doozers_types::check_fields` in a test.

## Inbound events

Give each event an id that is unique within the instance. Where the service allows, make it the same
after a restart by using the service's message id instead of a counter. Doozers drops repeats by id,
so a message never reaches a conversation twice.

You don't need to store events yourself. The SDK writes each event to the data directory before
sending it to Doozers, and sends it again until Doozers acks it, even after your plugin crashed.

The SDK stores an event before it asks your stream for the next one. Once your stream is polled
again, you may forget the previous event. A source that can replay, such as an IMAP mailbox, can
instead keep a cursor and advance it in `ack`.

Report the connection's state with `ChannelEvent::Status`:

- `Connected`
- `Error`
- `NeedsAuth`, with a QR code, pair code, or URL that `doozers status` and the admin pages show to
  the operator

## Attachments

To receive an attachment, store its bytes with `ctx.blobs().put(bytes, media_type, name)` or
`put_reader` before emitting the event. Put the returned `MediaRef` in the message's `attachments`.

Only put blobs you emit. One that's never sent is deleted at the plugin's next start.

In `send`, read the outbound message's attachments with `blobs.read(&media)`, `open`, or `path`.
They're only valid until `send` returns.

## Sending

`send` gets the reply as CommonMark. The SDK's `render` module converts it for the service:

- `render::html`
- `render::plain_text`
- `render::irc`, split into lines that fit
- `render::whatsapp`
- `render::discord`, split into messages that fit

If a recipient can't be reached right now, such as an IRC account that isn't online, return
`Error::Unavailable`. Doozers retries later.

## Writing a provider

A provider plugin gives agents a model API that Doozers doesn't have built in. It's a binary named
`doozers-provider-<name>` that hands a `Provider` from `doozers-types` to `ProviderPlugin::run`. The
Cargo setup, the settings, the TLS, lifecycle, and logging advice, and
[running it remotely](#running-a-plugin-remotely) are as for a channel. The sandbox gives a provider
network access by default.

```rust
use std::process::ExitCode;

use futures::stream::{self, BoxStream, StreamExt as _};
use doozers_plugin_sdk::doozers_types::{
    Block, BlockKind, CompletionEvent, CompletionRequest, InstanceField, ModelInfo, Provider,
    Result, StopReason, Usage,
};
use doozers_plugin_sdk::{Configure, ProviderPlugin, async_trait};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    api_key: String,
}

struct Example {
    api_key: String,
}

#[async_trait]
impl Provider for Example {
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        // ask the service which models this API key can use
        Ok(vec![ModelInfo {
            id: "example-1".into(),
            display_name: Some("Example 1".into()),
            context_window: Some(32_000),
            max_output_tokens: None,
            media_types: vec!["image/png".into()],
            reasoning: false,
        }])
    }

    async fn complete(
        &self,
        req: CompletionRequest,
    ) -> Result<BoxStream<'static, Result<CompletionEvent>>> {
        // send req to the service and translate its streamed answer
        let text = "Hello!".to_owned();
        Ok(stream::iter([
            CompletionEvent::BlockStart { index: 0, kind: BlockKind::Text, tool: None },
            CompletionEvent::TextDelta { index: 0, text: text.clone() },
            CompletionEvent::BlockStop { index: 0, block: Block::text(text) },
            CompletionEvent::Usage(Usage::default()),
            CompletionEvent::Stop(StopReason::EndTurn),
        ])
        .map(Ok)
        .boxed())
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    ProviderPlugin::new("example", env!("CARGO_PKG_VERSION"))
        .media_types(["image/png"])
        .instance_fields([InstanceField::string("api_key").label("API key").required().secret()])
        .run(|ctx: Configure| async move {
            let config: Config = ctx.parse_config()?;
            Ok(Example { api_key: config.api_key })
        })
        .await
}
```

Install the binary where Doozers finds it and define the plugin in `doozers.toml`. A provider plugin
has no `config` table: you add its instances on the **Model providers** page of the web UI, where
the form is built from your `instance_fields`.

```toml
[provider.example]
```

What a provider does:

- `list_models` returns the models the instance serves. Say what each accepts in `media_types` and
  whether it can `reasoning`, and give a `context_window` if you know it. Doozers works against it
  when it compacts a long conversation.
- `complete` returns a stream of events in the order the `Provider` trait describes. Each block is a
  `BlockStart`, deltas for its index, and a `BlockStop` with the whole block. The whole block is
  what Doozers stores, so include any provider data that must go back unchanged in an `Opaque`
  block. A usage event carries running totals, and the last one wins. The stream ends with `Stop`.
- Return `Error::Unavailable` for a failure that may pass on its own, such as a rate limit,
  overload, a timeout, or a service that's down. Any other error is final. Either one ends the turn
  with its message, so don't put a secret in it.
- Dropping the stream cancels the completion. Stop the request to the service when yours is dropped,
  which usually happens by itself.
- Doozers uploads the media a request refers to before it calls `complete`. Read the bytes with
  `ctx.blobs().read(&media)`, which you keep a clone of in your provider, while you build your
  request or stream the answer. They're deleted when the response stream is dropped.

A provider gets the instance's settings in `Configure`. Mark the API key `secret`, so Doozers keeps
it out of logs and never shows it again. A remote provider plugin gets one connection for each
instance, so its operator should know that it holds every connected instance's keys in memory.

## TLS

For outgoing TLS connections, use the SDK's `tls` module, which is on by default. Its `rustls`
client settings trust the Mozilla root certificates built into the binary, so connections work the
same inside the sandbox on every host.

## Lifecycle

When Doozers stops the plugin, the SDK lets open calls finish for a few seconds and returns from
`run`. It also returns when Doozers itself goes away, so a plugin never outlives the daemon.

A plugin that is killed loses nothing. Events not yet acknowledged are already on disk.

## Logging

Log to stderr, for example with `tracing-subscriber`. Doozers logs each line under the instance's
name and discards anything written to stdout. A line that starts with a timestamp and a level, as
`tracing-subscriber` writes them, is logged at that level. Any other line is logged at `info`.

## Running a plugin remotely

The same channel can run on another machine. You start it yourself, and Doozers connects to it over
the network as a [remote plugin](configuration.md#remote-plugins).

A plugin built with `run` already does this: `doozers-channel-example serve` takes its listen
address, data directory, TLS files, and token from flags or a file, as
[Running a plugin on another machine](remote-plugins.md) describes. The plugin's own settings come
from each instance, in `Configure`.

For your own command line, call `serve_remote` instead of `run`. The rest of `src/main.rs` stays as
above, and `tokio` needs its `net` feature:

```rust
use doozers_plugin_sdk::{RemoteAuth, RemoteServer, tls};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let token = std::env::var("EXAMPLE_TOKEN").map_err(std::io::Error::other)?;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:7443").await?;
    let server = RemoteServer::new(listener, "/var/lib/doozers-example", RemoteAuth::Bearer(token))
        .tls(tls::server_config(
            &std::fs::read("/etc/doozers-example/fullchain.pem")?,
            &std::fs::read("/etc/doozers-example/key.pem")?,
        )?);
    ChannelPlugin::new("example", env!("CARGO_PKG_VERSION"))
        .output(OutputMode::Blocks)
        .serve_remote(server, |ctx: Configure| async move {
            let config: Config = ctx.parse_config()?;
            Ok(Example {
                info: ChannelInfo {
                    identity_namespace: format!("example:{}", config.server),
                    output: OutputMode::Blocks,
                    can_initiate: false,
                },
            })
        })
        .await
}
```

The directory you pass is where the plugin keeps its state. It's created if it doesn't exist. Each
instance gets a subdirectory of its own as `ctx.data_dir()`, which is kept across connections and
deleted when Doozers removes the instance.

Choose how the plugin checks Doozers' calls:

- `RemoteAuth::Bearer(token)` accepts only calls carrying the bearer token that an admin set on the
  plugin's page in the web UI.
- With OAuth client credentials set on that page, Doozers gets access tokens from your OAuth server.
  Check them with `RemoteAuth::verify(|token| ...)`, by signature or introspection. It runs on every
  call, so cache slow checks.
- `RemoteAuth::None` accepts anyone who can reach the port.

`.tls(...)` takes your certificate chain and key in PEM. Doozers checks the certificate against the
public Mozilla roots and the host name in `address`, so use a certificate from a public CA, such as
Let's Encrypt. Without TLS, Doozers only connects to an address on its own machine, unless the
instance sets `insecure = true`.

Doozers opens a connection for each instance of your plugin, at its startup and again after a lost
connection, and calls `configure` with that instance's settings on each. Each connection has its own
channel, so two instances with different settings run side by side in one process. Closing a
connection drops its channel, and the next connection of the instance builds a new one.

An instance's files and unacknowledged events outlive its connections. The SDK keeps `data_dir()`,
the blobs, and the events Doozers hasn't acknowledged in a directory of the instance's own, and a
new connection of the instance finds them there. Doozers drops an event it already stored, by event
id, so an event sent again does no harm. The SDK deletes the directory when Doozers removes the
instance, and when no connection has used it for 30 days.

Only one channel of an instance exists at a time. If a connection configures an instance that
another connection still holds, the SDK closes the old one and drops its channel before it calls
`configure`, so a plugin logs in to its network once. Doozers reconnects now and then, so stop a
channel's own tasks when the channel is dropped.

**The plugin holds the settings of every connected instance in its memory, secrets included.** Keep
one instance's settings and data away from another's, and don't share them in statics or between the
channels you build. Operators should launch plugins whose users don't trust each other.

The plugin runs until it gets `SIGINT` or `SIGTERM`, or the future given to `shutdown_on` completes.
Doozers never stops it.
