# Running a plugin on another machine

This page shows how to run a channel plugin that ships with Doozers (`doozers-channel-discord`,
`doozers-channel-email`, `doozers-channel-irc`, or `doozers-channel-whatsapp`) on a different
machine from Doozers, and how to point Doozers at it. By default Doozers launches its plugins itself
and doesn't need any of this.

The steps are the same for the [Docker environment plugin](docker-environment.md), except that its
settings go in the `[config]` table of the transport file instead of in `doozers.toml`.

A plugin you run yourself is a [remote plugin](configuration.md#remote-plugins). Doozers neither
starts nor sandboxes it, so it runs with your own privileges.

## Install the plugin

Install the plugin's binary on the machine where it will run. It doesn't need Doozers.

## Create a token

Doozers proves who it is to the plugin with a bearer token. Make one and keep it in a file only you
can read:

```sh
openssl rand -hex 32 > /etc/doozers/discord.token
chmod 600 /etc/doozers/discord.token
```

The plugin refuses a token file that group or others can read.

## Write the transport file

The transport file says where the plugin listens and where it keeps its state. It has the same keys
for every plugin:

```toml
listen = "0.0.0.0:7443"
data = "/var/lib/doozers-channel-discord"
tls_cert = "/etc/doozers/fullchain.pem"
tls_key = "/etc/doozers/key.pem"
token_file = "/etc/doozers/discord.token"
```

- `listen`: the address to listen on. Required.
- `data`: the directory where the plugin keeps the state of each channel it serves. Required. The
  plugin creates it if it's missing.
- `tls_cert` and `tls_key`: a PEM certificate chain and its private key. Set both or neither.
- `token_file`: the file with the token.

**Use TLS for any plugin that Doozers reaches over a network.** The plugin's own settings, including
secrets such as a Discord bot token, travel from Doozers to the plugin on every connection. Doozers
only connects without TLS to an address on its own machine.

Every key is also a flag: `--listen`, `--data`, `--tls-cert`, `--tls-key`, and `--token-file`. A
flag wins over the file. To pass the token in the environment instead of a file, set
`DOOZERS_CHANNEL_<NAME>_TOKEN`, such as `DOOZERS_CHANNEL_DISCORD_TOKEN`. The plugin has no flag for
the token, because a flag shows in the process list.

## Start the plugin

```sh
doozers-channel-discord serve --config /etc/doozers/discord-serve.toml
```

The plugin prints `listening on <address>` and runs until you stop it with `SIGINT` or `SIGTERM`. It
refuses to start without a token. To accept any caller, for a plugin on a private network that
something else protects, pass `--no-auth`.
**Anyone who can reach the port can then read and send the channel's messages.**

Run `doozers-channel-discord --help` for the full list of options.

## Point Doozers at it

Add `address` to the plugin's table in `doozers.toml`:

```toml
[channel.discord]
component = "discord"
address = "https://discord.example.com:7443"
```

Then add the channel on the [Channels page](web.md#adding-a-channel) with its settings, the same as
for a plugin Doozers launches.

The certificate must be valid for the host in `address` and issued by a public certificate
authority. See [Configuration](configuration.md#remote-plugins) for the keys of a remote instance.

Then give Doozers the token:

1. Open **Admin**, **Plugins** in the [web interface](web.md#connection-credentials) and choose
   **Edit** in the **Credentials** column for `discord`.
2. Choose **Bearer token** and paste the token you created.
3. Save.

Doozers connects at once. Until you do this, `discord` shows `needs connection credentials` and
Doozers doesn't connect. The page never shows the token again. To change it, type the new one.

## Check that it works

Run `doozers status`. The instance shows `running` with no process id:

```text
Plugins:
  discord (channel, discord)
    state:     running, since 2026-10-23 09:12:05 PDT
    location:  https://discord.example.com:7443/
    sandbox:   none (remote)
```

If it shows `down, retrying`, the last error says whether the plugin refused the token or the
certificate.

## Run several channels on one plugin

One plugin serves every channel of its plugin name. Add each channel on the
[Channels page](web.md#adding-a-channel) with its own settings. Doozers opens a connection to the
plugin for each channel and sends it that channel's settings, so one Discord plugin can serve two
bots.

**One plugin process holds the settings of every channel connected to it in its memory, including
secrets such as a Discord bot token.** Only the plugin's code and the person who runs it keep the
channels apart. If the people who use the channels don't trust each other, let Doozers launch the
plugin, which gives each channel a process of its own.

**Users can add channels of their own on any plugin you define, and Doozers offers every plugin to
every user.** A channel a user adds on a plugin you run on another machine is served by the same
process, so their token sits in its memory next to every other channel's, yours included. Define a
remote plugin only if you trust everyone with an account. Doozers launches a plugin that has no
`address` once for each channel, so no channel shares a process or sees another's secrets.

## Where the plugin keeps a channel's state

The plugin keeps what a channel needs between connections, such as the messages Doozers hasn't
acknowledged, an email channel's conversation threads, and a WhatsApp login, in a directory of its
own for that channel. Renaming a channel keeps its state.

Changing a channel's settings, restarting it, restarting Doozers, or losing the network closes the
connection and opens a new one. The channel keeps its state, and the plugin sends again the messages
Doozers hadn't acknowledged. Doozers drops the ones it already has.

Removing a channel deletes its state, if Doozers can reach the plugin. A channel that stays
disabled, or that Doozers doesn't connect for 30 days, loses its state the same way. Back up the
plugin's `data` directory if you need the state to survive losing the machine.

## Upgrade from an earlier version

Earlier versions kept a remote channel plugin's state at the top of its `data` directory. The plugin
doesn't read or delete that now, and warns at startup that it is there. Messages that were waiting
there when you upgraded aren't sent. Link a WhatsApp channel again. Replies to email conversations
from before the upgrade fail. Delete the old files when nothing needs them.

## Change the plugin's settings

Change a channel's settings on its page. Doozers closes the channel's connection and opens a new one
with the new settings. The plugin doesn't restart, and its other channels aren't affected. The
channel keeps its state, as described above.

## Run an environment plugin remotely

An `[environment.<name>]` with `address` connects to an environment plugin you run yourself, the
same way. Create a token and start the plugin as above, then set `address` in `doozers.toml`:

```toml
[environment.docker]
address = "https://builder.example.com:7443"
```

Set the token on the plugin's page, as above. To pass the token to the plugin in the environment
instead of a file, set `DOOZERS_ENVIRONMENT_DOCKER_TOKEN`.

A remote environment has no `config` in `doozers.toml`. Doozers refuses it, because the plugin reads
its settings from the `[config]` table of its own `--config` file, on the machine that runs it.
Restart the plugin after you change them.
