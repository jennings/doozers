# Configuration

This page lists every setting in Doozers' configuration files. Both kinds live in the
[data root](running.md#the-data-root):

- `doozers.toml`: the core and component instances, and the owner on the first start.
- `agents/<agent>/agent.toml`: one per agent.

Doozers reads them when `doozers serve` starts, so restart it after you edit them. Doozers never
changes `doozers.toml`.

Agents you create or edit in [the web UI](web.md#agents) are saved to `agent.toml` and take effect
at once. The web UI keeps the rest of the file as you wrote it, comments included.

If a file has an error, `doozers serve` refuses to start. It prints one error naming the file, the
line and column when known, the key, and what is wrong:

```text
Error: /home/me/.doozers/doozers.toml:12:12: channel.libera.max_blob: invalid size "50MB": expected a
number of bytes or an integer and a unit (B, KiB, MiB, GiB), e.g. "50 MiB"
```

A key Doozers doesn't recognize, in `doozers.toml` or an `agent.toml`, doesn't stop it. Doozers
ignores the key and logs a warning, so check the log after an edit. A misspelled key leaves its
setting at the default.

```text
WARN /home/me/.doozers/doozers.toml:7:1: unknown key `core.http_listn` (ignored)
WARN /home/me/.doozers/doozers.toml:12:30: unknown key `provider.anthropic.config.modle` (ignored)
WARN /home/me/.doozers/agents/jeeves/agent.toml:3:1: unknown key `aks` (ignored)
```

**Check the log for misspelled `sandbox` and `ask` keys.** A misspelled `sandbox.network = false`
leaves the plugin's network open, and a misspelled `ask` lets those tools run without asking you.

## Value formats

- **Names** of instances, components, agents, and jobs use only letters, digits, and `-`:
  `irc-libera`, `jeeves`, `check-in`.
- **Durations** are strings of one or more `<integer><unit>` parts, with units `ms`, `s`, `m`, `h`,
  and `d`: `"30s"`, `"10m"`, `"1h30m"`.
- **Sizes** are a number of bytes, or a string with a unit `B`, `KiB`, `MiB`, or `GiB`: `52428800`,
  `"50 MiB"`, `"512KiB"`.
- **Models** are `<provider instance>/<model id>`, split at the first `/`. In
  `"openrouter/anthropic/claude-sonnet-4.5"` the instance is `openrouter` and the model id is
  `anthropic/claude-sonnet-4.5`.
- **Time zones** are IANA names, such as `"America/Los_Angeles"`.
- **Identities** are `<namespace>:<native id>`, such as `"whatsapp:+15551234567"`,
  `"email:me@example.com"`, or `"irc:libera.chat:account:stephen"`. Each channel's page gives its
  namespace and id format.

## `doozers.toml`

### `[core]`

Settings of the core itself. Optional.

| Key               | Default            | Meaning                                                                        |
| ----------------- | ------------------ | ------------------------------------------------------------------------------ |
| `http_listen`     | `"127.0.0.1:8080"` | Address of the HTTP server (web chat, admin pages, invite and recovery links)                |
| `journal_mode`    | `"wal"`            | SQLite journal mode of `data/doozers.db`: `wal`, `delete`, `truncate`, `persist` |
| `secret_key_file` | `"secret.key"`     | The key that unlocks the secrets Doozers stores, relative to the data root     |
| `timezone`        | system             | Time zone of users who haven't set their own, for message times and job schedules |
| `user_networks`   | `[]`               | Networks beyond public addresses that instances users create may reach |

To reach Doozers from other machines, or from outside a container, set `http_listen` to
`"0.0.0.0:8080"`. The web interface does not handle TLS, so read
[The web interface](running.md#the-web-interface) before you do.

Containers often run in UTC. Set `timezone` to where your users are, such as
`"America/Los_Angeles"`. Each user can choose their own time zone on their
[**Account** page](web.md#account).

#### `journal_mode`

Leave this at `"wal"` unless Doozers can't start with it. WAL needs shared memory, which network
file systems don't provide. These include NFS, SMB, and some container and FUSE mounts.

On such a file system, Doozers stops at startup with an error that names this option. Set
`journal_mode = "delete"`, or better, move `~/.doozers` to a local disk.

| Value        | Journal                                                                         |
| ------------ | ------------------------------------------------------------------------------- |
| `"wal"`      | Write-ahead log: reads don't wait for writes. Needs shared-memory support       |
| `"delete"`   | Rollback journal file, deleted after each write. Works everywhere               |
| `"truncate"` | Like `delete`, but empties the journal file instead of deleting it              |
| `"persist"`  | Like `delete`, but keeps the journal file and marks it unused                   |

Values are case-insensitive. Doozers refuses SQLite's `memory` and `off` modes, because a crash or
power loss during a write could then corrupt the database or lose data.

To switch modes, change the value and restart Doozers. It converts the existing database in place.
First stop any other program that has `doozers.db` open, such as the `sqlite3` shell.

#### `secret_key_file`

Doozers encrypts the secrets it stores in `data/doozers.db` with the key in `secret.key`, which it
creates on first start. Keep a copy of `secret.key`. Without it, the stored secrets can't be read,
and [backups](backups.md) leave it out.

With the key and the database on one disk, anyone who takes the whole disk can read the secrets. On
a host with systemd, keep the key in an encrypted systemd credential instead. It's bound to the
host's TPM2 chip when there is one.

1. Encrypt the key Doozers made, then delete the plain copy:

   ```sh
   sudo mkdir -p /etc/credstore.encrypted
   sudo systemd-creds encrypt --name=secret-key ~/.doozers/secret.key \
     /etc/credstore.encrypted/secret-key
   rm ~/.doozers/secret.key
   ```

2. Give it to Doozers in its unit file, here `doozers.service`:

   ```ini
   [Service]
   LoadCredentialEncrypted=secret-key:/etc/credstore.encrypted/secret-key
   ```

3. Point Doozers at the decrypted copy systemd provides:

   ```toml
   [core]
   secret_key_file = "/run/credentials/doozers.service/secret-key"
   ```

Doozers creates a key file only at the default location. If the file `secret_key_file` names is
missing, or holds a different key than the stored secrets need, Doozers refuses to start and names
the file. To go back, copy the key back to `~/.doozers/secret.key` (mode 0600) and remove the
setting.

In a container, use the platform's secret files instead
([Running in a container](container.md#secrets)). No plugin may be granted the key file or a
directory holding it in its [sandbox](#sandbox).

#### `user_networks`

Instances that users create can reach only public addresses, over HTTPS. Instances that admins
create can reach any address, so an Ollama server or an MCP server on the same host or LAN works for
them. The limit stops a user from making Doozers send requests to services on the Doozers host, on
your LAN, or at your cloud provider's metadata address, and from reading the answers.

Doozers refuses these addresses, for IPv4 and IPv6, including IPv6 forms that carry an IPv4 address:

- loopback, such as `127.0.0.1` and `::1`
- private, such as `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, and `fc00::/7`
- link-local, such as `169.254.169.254`, which cloud providers use for instance metadata
- unspecified, broadcast, multicast, and reserved

To let user instances reach a network that is not public, list its range. This allows a toolset that
runs in a sibling container:

```toml
[core]
user_networks = ["10.20.0.0/16", "fd00:20::/32"]
```

**Every user can then reach every address in these ranges.** List the narrowest range that works. A
range such as `169.254.0.0/16` would allow the metadata address.

An instance that isn't allowed is refused when it's saved and fails to connect, with an error that
names the address and `[core] user_networks`. Plain `http://` is refused whatever you list. User
instances connect directly and ignore `HTTPS_PROXY` and the other proxy settings.

### `[owner]`

The first time Doozers starts, it imports `[owner]` as the first user, an admin whose id is `owner`.
Chats, jobs, memories, and SSH keys you already have stay with that user.

After that, Doozers ignores `[owner]` and logs a warning at every start while the file still has it.
Remove it once Doozers has started. An `[owner]` added after the first start is ignored too. If
`[owner]` is invalid, the first start fails and nothing is imported.

On a fresh install, you can leave `[owner]` out. Run `doozers admin login-link` to create the first
admin and log in to the [web chat](web.md#invite-and-recovery-links). Then add your identities on
other channels on the [**Identities** page](web.md#identities): choose a channel, make a code, and
send `/link` and the code from your account. Use `[owner]` only to carry the identities of an
install that had them before it had users, so they are in place at its first start.

| Key          | Default                  | Meaning                                                     |
| ------------ | ------------------------ | ----------------------------------------------------------- |
| `identities` | required                 | Your identities, at least one, no duplicates                |
| `default`    | the only identity        | Where jobs and other proactive messages go; required when there are several identities |
| `timezone`   | `core.timezone`, else system | Your time zone, for message times and job schedules |

Doozers drops and logs these messages:

- messages from an identity that no user has, except `/link` and a code
- messages from a disabled user
- messages whose sender the channel couldn't verify
- messages in group conversations, which v1 doesn't support

An identity is `<namespace>:<id>`. Each channel decides its namespace and the form of its ids, for
example:

| Channel  | Example identity                  |
| -------- | --------------------------------- |
| Web      | `web:owner`                       |
| IRC      | `irc:libera.chat:account:stephen` |
| Email    | `email:me@example.com`            |
| WhatsApp | `whatsapp:+15551234567`           |
| Discord  | `discord:82198898841029460`       |

Doozers logs a message from an unknown identity with the identity as the channel reported it, so you
can see the form to use.

Identities match exactly, capitalization included. Email domains are the exception:
`email:me@Example.com` matches `me@example.com`, but not `Me@example.com`.

```toml
[owner]
identities = ["whatsapp:+15551234567", "email:me@example.com"]
default = "whatsapp:+15551234567"
timezone = "America/Los_Angeles"
```

Doozers sends a proactive message through a channel that owns the identity's namespace, such as
`discord:` for a Discord identity. If several channels do, it prefers one that can start
conversations, then one you set up over one a user added, and then the first by name. A channel
counts under whatever name it has: a Discord channel named `alerts` can send to `discord:`
identities, and is chosen before one named `discord`.

### Plugins

A plugin provides one kind of component: a provider, a channel, an environment, or a toolset. A
`[<kind>.<name>]` table defines the plugin `<name>`:

- `[provider.<name>]`
- `[channel.<name>]`
- `[environment.<name>]`
- `[toolset.<name>]`

The table's `component` says what the plugin runs and defaults to the table name. It is a built-in
component, or the binary `doozers-<kind>-<component>`. A table can reuse a built-in under another
name, such as `[provider.ollama]` with `component = "openai"`.

These built-in plugins are always available under their own names, with no table:

- Provider `anthropic`.
- Provider `openai`, for any OpenAI-compatible API.
- Channel `web`.
- Toolset `mcp`, a remote MCP server.

The [Plugins page](web.md#plugins) of the web UI lists every plugin with the component or address it
runs and whether it's connected. You create provider and toolset instances in the web UI, and
channel instances on the [Channels page](web.md#adding-a-channel). An environment's table still
holds the settings of its one instance, as described below.

### Instances

Providers, channels, environments, and toolsets are configured as instances, one table each:

- `[provider.<name>]`
- `[channel.<name>]`
- `[environment.<name>]`
- `[toolset.<name>]`

An instance name is how you refer to the instance in routes, agent settings, commands, and tool
names (`<instance>__<tool>`). To change the name of a provider, a channel, or a toolset, use its
page in the web UI: [Model providers](web.md#renaming-a-provider),
[Channels](web.md#renaming-a-channel), or [MCP servers](web.md#renaming-an-mcp-server). To change
the name of an environment, use its rename command:

- [`doozers environment rename`](cli.md#doozers-environment-rename-old-new)

Renaming the table in `doozers.toml` alone starts a new instance with none of the old one's history
or data.

A provider, a channel, an environment, and a toolset can share a name. They are separate instances
with their own data. Names are unique within a kind, ignoring case. `Libera` and `libera` clash.

A provider, channel, or environment's `component` says what runs the instance, and defaults to the
instance name. Doozers uses its built-in component of that kind and name, if it has one. Otherwise
the instance runs the plugin `doozers-<kind>-<component>`, found in `<data root>/plugins/` or on
`$PATH`. A toolset has no component. It runs its `command`.

Two IRC networks are two instances of one component:

```toml
[channel.irc-libera]
component = "irc"          # runs doozers-channel-irc
config = { server = "irc.libera.chat", nick = "jeeves", network = "libera.chat" }

[channel.irc-oftc]
component = "irc"
config = { server = "irc.oftc.net", nick = "jeeves", network = "oftc.net" }
```

Doozers passes the `config` table to the component without checking it. The component checks it when
it starts, and each component's page documents its keys. Every other key of an instance table
belongs to Doozers.

#### Providers

The built-in providers are:

- `anthropic`: the Anthropic Messages API.
- `openai`: any OpenAI-compatible Chat Completions API, such as OpenAI, OpenRouter, or Ollama.

Any other `component` is a provider plugin, the binary `doozers-provider-<component>`. Doozers
launches it, or with `address`, connects to it where someone else runs it. You
[write one](writing-a-plugin.md#writing-a-provider) for a model API Doozers doesn't have built in.

The table defines the plugin. The providers themselves are kept in the database and changed on the
[Model providers](web.md#model-providers) page of the web UI. On the first start, Doozers imports
the `config` of each table as a provider with the table's name, and keeps its secrets in the secret
store. Agents' models keep working, because the names stay the same.

After the import, Doozers ignores `config` and logs a warning at every start.
**Remove `config` from the table once the provider is imported.** A provider that can't start, for
example because its settings are invalid, is disabled with the reason on its page, and Doozers
starts without it.

A provider plugin's table has no `config`, because the plugin says what the settings of a provider
are. You add its providers, one process or connection each, on the Model providers page. A remote
plugin serves every provider of its plugin, [one connection each](remote-plugins.md).

| Key           | Applies to        | Default                | Meaning                                  |
| ------------- | ----------------- | ---------------------- | ---------------------------------------- |
| `component`   | all               | name                   | The component                            |
| `config`      | built-ins         | `{}`                   | Settings of the provider to import on the first start, ignored afterwards |
| `deadline`    | plugins           | `"10m"`                | The longest one completion may take      |
| `concurrency` | plugins           | `16`                   | How many completions run at once on a provider |
| `sandbox`     | launched plugins  |                        | Extra sandbox grants ([Sandbox](#sandbox)) |
| `unsandboxed` | launched plugins  | `false`                | Run without a sandbox (logged as a warning at every launch) |
| `address`     | remote plugins    |                        | `https://host:port` (or `http://`) of a running plugin |
| `insecure`    | remote plugins    | `false`                | Allow plain `http://` to a host other than this machine |

A completion that takes longer than `deadline` fails as unavailable, and the agent tries its next
model. A request beyond `concurrency` waits for one to end. Both apply to each provider of the
plugin separately.

```toml
[provider.anthropic]

[provider.ollama]
component = "openai"
config = { base_url = "http://127.0.0.1:11434/v1" }

[provider.gateway]               # runs doozers-provider-gateway
deadline = "20m"

[provider.bedrock]
address = "https://models.example.com:7443"   # a plugin someone else runs
```

A remote provider plugin's table has the address and nothing about credentials, which you set on the
plugin's page in the [web UI](web.md#plugins), as for a [remote channel](#remote-plugins). A
provider's settings go to the plugin, secrets included, so
**a remote plugin sees every API key of its providers**. Run only plugins you trust.

#### Channels

The built-in channel is `web`. Its `config` keys, `public_url` and `proxy`, are in
[Web Chat](web.md#logging-in). The web channel is the one instance of `web`: Doozers creates it from
the `[channel.web]` table on the first start, and you can't add another, remove it, or rename it.

Any other component is a plugin. Doozers launches it, or with `address`, connects to it where
someone else runs it.

The table defines the plugin. The channels themselves are kept in the database and run and stopped
while Doozers runs. On the first start, Doozers creates a channel with the table's name from each
table, so routes and identities keep working. The channel runs on the table's `config` until its
plugin has answered Doozers, which is how Doozers learns which settings are secrets. Then Doozers
keeps the settings in the database and the secrets in the secret store.

A plugin that isn't installed, or that Doozers can't reach, doesn't stop the import. Its channel
shows on the [Channels page](web.md#channels) as retrying, with the error, and `doozers status`
reports the same. Doozers keeps retrying, and imports the settings as soon as the plugin answers.
Install or fix the plugin and press Restart to retry at once.

After the import, Doozers ignores `config` and logs a warning at every start.
**Remove `config` from the table once the channel is imported.** A channel that can't start is
disabled with the reason, and Doozers starts without it. A remote plugin serves every channel of its
plugin, [one connection each](remote-plugins.md#run-several-channels-on-one-plugin).

Every member can add channels of their own with a plugin you define here, as
[Your channels](web.md#your-channels) describes. **A member's channel can connect to any address
this machine can reach, including loopback, LAN, and cloud-metadata addresses, and can read what it
finds there in the channel's status.** Doozers doesn't restrict this yet
([#243](https://github.com/jennings/doozers/issues/243)). Define a channel plugin only if you trust
every member with that.

| Key           | Applies to        | Default    | Meaning                                                  |
| ------------- | ----------------- | ---------- | -------------------------------------------------------- |
| `component`   | all               | name       | The component                                            |
| `config`      | all               | `{}`       | Settings of the channel to import on the first start, ignored afterwards |
| `max_blob`    | plugins           | `"50 MiB"` | The largest attachment Doozers accepts from the plugin   |
| `deadline`    | plugins           | `"5m"`     | The longest one call to send a message may take          |
| `concurrency` | plugins           | `16`       | How many calls to send a message run at once             |
| `sandbox`     | launched plugins  |            | Extra sandbox grants ([Sandbox](#sandbox))               |
| `unsandboxed` | launched plugins  | `false`    | Run without a sandbox (logged as a warning at every launch) |
| `address`     | remote plugins    |            | `https://host:port` (or `http://`) of a running plugin   |
| `auth`        | remote plugins    |            | Imported on the first start only; see [Remote plugins](#remote-plugins) |
| `insecure`    | remote plugins    | `false`    | Allow plain `http://` to a host other than this machine  |

An attachment larger than `max_blob`, or one the plugin fails to hand over, doesn't stop the
message. The agent gets the message without it, plus a line saying why, so it can tell the sender.

A send that takes longer than `deadline` fails, and Doozers sends it again. `max_blob`, `deadline`,
and `concurrency` are the most any instance of the plugin can ask for.

Without `insecure`, plain `http://` is accepted only for `localhost`, `127.0.0.0/8`, and `::1`.
Without TLS, anyone on the network path could inject messages.

An address can't contain a user name or password. A remote channel's table has the address and
nothing about credentials, which you set on the plugin's page in the [web UI](web.md#plugins):

```toml
[channel.mail]
component = "email"
address = "https://mail-bridge.example.com:7443"
```

##### Remote plugins

A channel with `address` is a plugin you run yourself, on this machine or another one. The plugins
that ship with Doozers [run this way](remote-plugins.md), and
[you can write your own](writing-a-plugin.md#running-a-plugin-remotely). Doozers never starts,
stops, or sandboxes it, and the plugin keeps its own state.

- While Doozers can't connect, it runs without that channel and keeps retrying. That includes when
  the plugin refuses Doozers' token or its certificate doesn't check out. `doozers status` shows the
  instance as `down, retrying at ...` with the last error, or once connected, as `running` with no
  pid.
- With `https://`, the plugin's certificate must be valid for the host in `address`. It must be
  issued by a public certificate authority in Doozers' built-in copy of the Mozilla list. Doozers
  doesn't use the system's trust store.
- `insecure = true` only allows plain `http://`. It never turns certificate checks off.
- Doozers connects with the credentials you set on the plugin's page. Until you set them, it doesn't
  connect, and `doozers status` shows `waiting for connection credentials`. The page offers no
  authentication, a bearer token, or OAuth client credentials. A bearer token is sent as
  `Authorization: Bearer <token>` on every call. With OAuth, Doozers gets an access token from the
  token URL before connecting, using HTTP Basic auth with the client id and secret. It sends that
  token, and gets a new one before it expires.
- Changing the credentials reconnects the plugin at once.
- On the first start, Doozers imports the `auth` of each remote plugin's table: `{ bearer = ... }`,
  or `{ oauth = { token_url, client_id, client_secret, scopes } }`, with credentials as plain
  strings or [references](#secrets) that resolve once. When you upgrade an install that ran before,
  a table with no `auth` imports as no authentication, as it connected before. On a new install it
  has no credentials until you set them. After the import Doozers ignores `auth` and logs a warning
  for each one at every start. Remove it from `doozers.toml`.
- When Doozers stops, the plugin keeps running. Messages that arrive meanwhile wait in it until
  Doozers connects again.

#### Environments

An environment gives agents isolated workspaces to run commands and edit files in. An
`[environment.<name>]` table configures a plugin `doozers-environment-<component>`. Its keys are:

| Key            | Default        | Meaning                                                          |
| -------------- | -------------- | ---------------------------------------------------------------- |
| `component`    | the name       | The plugin to run                                                |
| `config`       | `{}`           | Settings for the plugin. A password is a [reference](#secrets-in-environments) |
| `description`  | empty          | What the model is told about the environment                     |
| `stop_after`   | `"30m"`        | Stop a workspace after this long without use                     |
| `delete_after` | `"30d"`        | Delete a workspace after its conversation and the workspace have been unused this long |
| `sandbox`, `unsandboxed` |      | As for channels, except the network is off by default            |
| `address`, `insecure` |         | Run the plugin yourself, as for [remote channels](#remote-plugins) |

The [Docker environment](docker-environment.md) shows the sandbox grants its plugin needs.

`config` is an error together with `address`. A remote environment's settings are in the
configuration file of the plugin, on the host that runs it.

An agent uses an environment when `environments = ["<name>"]` in its `agent.toml` lists it.
[Environments](environments.md) describes the tools it then has.

#### Toolsets

A toolset is an MCP server. A `[toolset.<name>]` table configures a stdio server, which Doozers
launches and talks to over its standard input and output. Set `toolset.<name>.command` to the
server's program, as an absolute path or a program name Doozers looks up on `$PATH`.

A remote server, one Doozers reaches over the network, is added in the [web UI](web.md#mcp-servers)
or with [`doozers toolset set`](cli.md#doozers-toolset). Doozers ignores a `[toolset.<name>]` table
that has `url`, and logs a warning naming it at every start.

| Key           | Default   | Meaning                                                       |
| ------------- | --------- | ------------------------------------------------------------- |
| `command`     | required  | The program to run                                            |
| `args`        | `[]`      | Arguments                                                     |
| `env`         | `{}`      | Environment variables to set, name to credential              |
| `fields`      | `{}`      | The environment variables an instance fills in ([Fields](#toolset-fields)) |
| `idle_stop`   | off       | Stop the server after this long without calls (a duration); its tools stay offered and it restarts on the next call |
| `sandbox`     |           | Extra sandbox grants ([Sandbox](#sandbox))                    |
| `unsandboxed` | `false`   | Run without a sandbox (logged as a warning at every launch)   |
| `deadline`    | `"5m"`    | How long one tool call may run; then it's cancelled and the model told it timed out |
| `parallel`    | `false`   | The toolset's tools may run in parallel with each other and with read-only core tools, up to 8 at once |
| `skills`      | `[]`      | Absolute paths of skill directories the toolset offers        |

Toolsets have no `config` table. Configure a server through its `args`.

##### Toolset fields

A `[toolset.<name>]` table defines a plugin, and each instance of it is created on the
[MCP servers page](web.md#mcp-servers). A server that needs settings, such as an access token,
declares them in `fields`. Each field is an environment variable, and each instance fills in its own
value on the page, so two instances of one plugin can use two accounts. A field has these keys, all
optional:

| Key        | Default                         | Meaning                                              |
| ---------- | ------------------------------- | ---------------------------------------------------- |
| `label`    | the variable's name             | A short name                                         |
| `help`     |                                 | What the variable does and what to enter             |
| `secret`   | `false`                         | The value is a credential                            |
| `default`  |                                 | The value the server gets when the instance sets none |
| `required` | `true`, or `false` with a `default` | The instance must set it                         |

An instance with no value for a required field doesn't run, and the page names the variable. A value
of only spaces counts as not set, and the server doesn't get the variable. A secret has no
`default`. A field can't use a name Doozers sets for the server, such as `HOME`.

Members can create instances of these plugins too, on their own
[MCP servers page](web.md#your-mcp-servers). Each instance launches the program as a process of its
own, with the member's values for the fields, and the member can't change the `command`, the `args`,
the `env`, or the sandbox. But every member's instance gets each plain-text `env` value of the
table, so a credential written there reaches every member's process. A `{ secret }` or `{ env }`
reference in `env` is never passed on. With `unsandboxed = true`, each member's instance runs with
no sandbox, and with values the member chose. **Define a `[toolset.<name>]` table only for a program
you're willing to let every member run, with no secret in its `env` text and, with
`unsandboxed = true`, no sandbox.**

On the first start after upgrading, Doozers creates the instance `<name>` from each table, so the
tool names agents use don't change. An `env` entry that a field declares becomes that instance's
value, and Doozers then ignores that entry and logs a warning at every start. An `env` entry that no
field declares and that refers to a secret is [ignored](#secrets), so declare a field for it. For a
table you add later, make its instances under **New MCP server** on the
[MCP servers](web.md#mcp-servers) page, where you enter each field's value.

```toml
[toolset.github]
command = "/opt/homebrew/bin/github-mcp-server"
fields = { GITHUB_TOKEN = { label = "GitHub token", secret = true } }
sandbox = { network = ["tcp:443"] }
```

No plugin may write to a `skills` directory. Doozers refuses a `skills` path inside the plugins'
data directories, and any `write` or `unix` sandbox grant that overlaps one.

Doozers looks up a stdio server's `command` on its own `$PATH`, and runs it in the
[sandbox](#sandbox). The server may read and run everything in the command's install prefix. That's
the directory above `bin/`, such as `/opt/homebrew` or a Python virtual environment, else the
command's own directory.

If the command is a script, its interpreter gets the same, including one found through
`#!/usr/bin/env node`. A prefix that is or contains your home directory, or would contain the data
root, narrows to the command's directory. `~/bin/server` gets `~/bin`, never `~`.

**A prefix grants everything under it.** A Homebrew command gets all of `/opt/homebrew`, including
its `etc` and `var`. `~/.cargo/bin/server` gets all of `~/.cargo`, including `credentials.toml`.

To keep a server away from those, install it in a prefix of its own, such as a Python virtual
environment or one made with `npm install --prefix`. Don't give any toolset a `write` grant on an
interpreter's installation, such as a Node or Python directory, because other toolsets run that
interpreter.

- Install servers ahead of time. `npx -y` or `uvx` at run time need the network and writable package
  caches, which the sandbox doesn't grant.
- A server that needs the network needs a grant, such as `sandbox = { network = ["tcp:443"] }`.
- The server gets only its `env`, plus `LANG`, `HOME` and `TMPDIR` inside its data directory,
  `DOOZERS_PLUGIN_DATA` (its data directory), and a `PATH` of the directories above followed by
  `/usr/bin:/bin`. `env` can't set `HOME`, `TMPDIR`, `PATH`, or `DOOZERS_PLUGIN_DATA`.

Doozers starts every toolset instance when it starts, and
[keeps it running](running.md#running-the-daemon). A server's tools stay offered while the server is
stopped. If a server changes its list of tools while it runs, conversations that start afterwards
get the new list.

Images, audio, and files a tool returns are kept like attachments, up to 50 MiB each. The model sees
them if its provider takes that type, and can send them on with `send_attachment`.

The model can also give an attachment to a toolset's tool. Doozers copies it into the server's
`TMPDIR` for the length of the call and passes the file's path.

```toml
[toolset.files]
command = "/opt/homebrew/bin/mcp-server-filesystem"
args = ["/Users/me/Documents"]
sandbox = { read = ["/Users/me/Documents"] }
idle_stop = "30m"
```

### Sandbox

Every plugin Doozers launches, channel and environment plugins and stdio toolsets, runs in a
sandbox. By default it can:

- read its own binary, system libraries, TLS certificates, and DNS configuration
- read and write its own data directory

Channel plugins may use the network. Environment plugins and stdio toolsets may not. `sandbox`
grants more:

```toml
sandbox = { network = ["tcp:443"], read = ["/opt/homebrew"], write = ["/Users/me/Notes"] }
```

| Key       | Meaning                                                                          |
| --------- | -------------------------------------------------------------------------------- |
| `network` | `true` for all IP traffic, `false` for none, or TCP ports as `["tcp:443"]` (enforced on macOS, and on Linux with Landlock ABI 4, kernel 6.7 or later; on older Linux kernels all ports are open, and on Linux UDP is always open with any network grant). Name lookups work with any network grant |
| `read`    | Absolute paths the plugin may read                                               |
| `write`   | Absolute paths the plugin may read and write                                     |
| `unix`    | Absolute paths of Unix sockets the plugin may connect to (on Linux before Landlock ABI 9, kernel 7.1, any entry allows connecting to every socket) |
| `min_abi` | Linux only: refuse to start the plugin unless the kernel's Landlock ABI is at least this (table below) |

On Linux, what the sandbox can enforce depends on the kernel's Landlock ABI. Doozers logs the ABI at
every launch, and warns when the kernel lacks something the plugin's grants rely on.

To refuse older kernels, set `min_abi`. A plugin whose kernel is below it doesn't start, and the log
says why.

| `min_abi` | Kernel | Guarantees                                                                       |
| --------- | ------ | -------------------------------------------------------------------------------- |
| 1         | 5.13   | Files: read, write, and execute grants (the minimum; Doozers needs Landlock)     |
| 3         | 6.2    | Files can't be truncated outside write grants by Landlock itself                 |
| 4         | 6.7    | `network` port lists are enforced, and plugins can't listen on TCP ports         |
| 6         | 6.12   | The plugin can't signal processes outside its sandbox, Doozers included          |
| 9         | 7.1    | `unix` grants allow exactly the listed sockets (they must exist when the plugin starts) |

On Linux, grants must exist when the plugin starts. A path created later isn't covered.

No grant may touch the data root, except the instance's own data directory. A path inside the data
root, or one containing it, is an error. That includes your home directory when the data root is
`~/.doozers`.

For a path that goes through a symbolic link, Doozers checks where the link leads when Doozers
starts. A link created or changed later isn't checked, so don't grant directories that other
programs can rewire.

`write` and `unix` grants may not touch a directory holding a program Doozers runs. That's the
`doozers` binary itself, and each plugin or toolset command. Granting `write = ["/opt/homebrew"]`
would let a plugin replace `doozers` or another plugin. Reading those directories is fine.

A plugin can create symbolic links wherever it may write, so Doozers never follows links there.
Write `write` grants, and grants inside the plugin's data directory, with the real path, in the same
upper and lower case as on disk. A plugin won't start if its data directory is a symbolic link.

`unsandboxed = true` turns the sandbox off for one instance, and can't be combined with `sandbox`.
Built-in components and remote plugins don't take these keys.

### Secrets

Doozers keeps every credential in its secret store, encrypted in the database, and you set them in
the web UI. A form's box for a secret is write-only. Doozers never shows the value again, and a
blank box keeps it. A backup includes `doozers.toml` and leaves out `secrets.toml`, so don't write a
credential as text in `doozers.toml`.

Earlier versions read credentials from `secrets.toml` in the data root and from Doozers'
environment, and `doozers.toml` named them with `{ secret = "<name>" }` and
`{ env = "<VARIABLE>" }`. Doozers reads these references in two places only.

#### Imports on the first start

The first time Doozers starts, it copies each value that these tables refer to into the secret
store:

- the `config` of a `[provider.<name>]` table, which becomes the provider's settings and secrets
- the `config` of a `[channel.<name>]` table, which becomes the channel's settings and secrets
- the `env` of a `[toolset.<name>]` table for a variable that one of its `fields` declares
- the `auth` of a remote plugin's table
- the `proxy.secret` of the web channel's `config`

If a reference can't be resolved, because `secrets.toml` lacks the secret or the variable isn't set,
Doozers imports nothing from that table. The first start fails and the message names the key. Fix
the reference and start again, and nothing is lost.

A channel's settings are imported once its plugin has started. Until then the channel runs on its
table, and Doozers still reads the table's references. If one can't be resolved by then, the channel
keeps running on its table, and the log names the key.

After the import, Doozers ignores the references. It logs a warning at every start for each one,
naming its key and saying whether you can remove it. A reference in the table of a channel that
still waits for its import is still in use. Keep it until a later start says it can go.

Doozers never deletes `secrets.toml`. Its warning advises deleting the file only when nothing reads
it any more, which is after every channel is imported and no environment refers to it. Check that
everything works before you delete it.

A reference in any other place is ignored, and the setting it sets is left out. That includes an
`env` entry of a `[toolset.<name>]` table that no field declares. Declare a field with
`secret = true` and enter the value on the [MCP servers](web.md#mcp-servers) page.

#### Secrets in environments

The `config` of an `[environment.<name>]` table has no place in the secret store yet, so it still
takes references, and Doozers reads them at every start. Use a reference for each password, such as
a registry login, so that `doozers.toml` doesn't hold it as text. `{ secret = "<name>" }` names a
value in `secrets.toml`, a flat table of names to strings, and `{ env = "<VARIABLE>" }` names a
variable of Doozers' environment.

```toml
[environment.docker.config.registries."docker.io"]
username = "stephen"
password = { secret = "dockerhub" }
```

Doozers doesn't start if one of these can't be resolved. It logs a warning at every start for each
reference, because the setting will move to the secret store
([issue #238](https://github.com/jennings/doozers/issues/238) tracks it). Keep `secrets.toml` until
then.

Logs and error messages name the secret or variable, never the value.

### Routes

Routes pick the agent for each conversation. You manage them in [the web UI](web.md#routes), not in
`doozers.toml`, and a change applies to the next message without a restart.

Doozers tries routes in order, and the first match wins. A route matches when every key it sets
matches. Conversation ids match exactly, capitalization included.

Doozers drops and logs messages in a conversation no route matches, including
[chat commands](commands.md).

| Key            | Meaning                                                            |
| -------------- | ------------------------------------------------------------------ |
| channel        | Match this channel instance                                        |
| kind           | Match `direct` or `group` conversations (v1 ignores groups)        |
| conversation   | Match this conversation id, as the channel reports it, e.g. `#giles` |
| agent          | Required: the agent, a directory under `agents/`                   |

A route that sets only `agent` matches everything, so put it last. The web UI refuses a route whose
channel instance or agent doesn't exist. It also refuses a route that could never be used, such as a
duplicate, or a move that would put a route before one it hides.

A fresh install has no routes, so add them in the web UI. Earlier versions kept routes in
`doozers.toml`:

```toml
[[routes]]
channel = "irc-libera"
conversation = "#giles"
agent = "jeeves"

[[routes]]                 # everything else
agent = "jeeves"
```

Doozers imports `[[routes]]` like these, in order, the first time it starts after the upgrade. A
route to a channel instance or agent that doesn't exist, or with a key a route doesn't have, stops
startup and names the route.

After the import, Doozers never reads `[[routes]]` again, even if you delete every route in the web
UI. It warns at every start while `doozers.toml` still has them, so remove them from the file.

## `agents/<agent>/agent.toml`

Each directory under `agents/` is an agent, named by the directory, and must contain `agent.toml`.
Doozers ignores files in `agents/` and directories whose names start with `.`.

Change these settings on the agent's form in [the web UI](web.md#agents). The table below is for
editing `agent.toml` by hand instead. The form has every key except `[[jobs]]`.

| Key                   | Default         | Meaning                                                           |
| --------------------- | --------------- | ----------------------------------------------------------------- |
| `name`                |                 | Display name                                                      |
| `owner`               | none: a global agent | The id of the user whose agent this is. Only that user uses it. Without `owner`, every user uses the agent |
| `disabled`            | `false`         | An admin's switch, set with the **Disabled** box on the agent's [edit form](web.md#editing-an-agent): `true` keeps everyone from chatting with the agent and runs no jobs |
| `models`              | required        | Models in order; v1 uses the first                                |
| `compaction_model`    | `models`        | The model that summarizes old history when a session gets long    |
| `tools`               | `[]`            | Tools the agent may use: globs over tool names, e.g. `"github__*"`, `"memory_*"` |
| `ask`                 | `[]`            | Globs of tools that need your approval before each call           |
| `environments`        | `[]`            | Environment instances the agent may use, by name                  |
| `max_iterations`      | no limit        | Model requests with tools per interactive turn: tools run after at most N−1 of them, then one final request without tools |
| `max_iterations_jobs` | `25`            | The same for job turns                                            |
| `busy_mode`           | `"steer"`       | New messages during a turn: `"steer"` shows them to the model at the next tool step; `"queue"` keeps them for the next turn |
| `memory_cap`          | `2200`          | Most characters of core memories in each scope (shared, each user, each group) |
| `approval_timeout`    | `"10m"`         | How long an approval request waits before it is denied            |
| `idle_reset`          | off             | Start a new session after this long without messages              |

An agent with an `owner` is a user agent. Only its owner can chat with it, and a route can't send
conversations to it. A user agent can't have `[[jobs]]`: its owner schedules its jobs in
[the web UI](web.md#scheduled-jobs). Users make and change their agents in
[the web UI](web.md#your-agents), where Doozers writes `owner` for them. An agent's owner can't be a
user that doesn't exist.

A toolset's tools are named `<instance>__<tool>`. The core tools have bare names:

- `memory_add`, `memory_edit`, `memory_forget`, `memory_recall`, and `memory_search`. `"memory_*"`
  allows all five.
- `load_skill`
- `schedule`
- `send_attachment`
- `environment_plugins`, `environment_create`, `environment_status`, `environment_reset`,
  `environment_delete`, `bash`, `read`, `write`, `edit`, `find`, and `grep`, the
  [environment tools](environments.md#what-the-agent-can-do). An agent without `environments` is
  never offered them.

`memory_cap` limits the core memories, the ones in the agent's prompt. See
[Skills and Memory](skills-and-memory.md#memory).

When a conversation would fill about 80% of the model's context window, `compaction_model`
summarizes the older messages. The model then sees the summary plus the most recent messages. The
full transcript stays in the database.

A cheaper model works well for compaction, if its own context window can hold a good part of the
conversation. Doozers takes a model's context window from the provider. For OpenAI-compatible
servers, the `context_window` in [the provider's config](providers.md) applies too, also when the
server doesn't list the model under that exact id. Without either, Doozers assumes 128,000 tokens.

A call to a tool matching `ask` waits until you answer with one of the
[approval commands](commands.md). The call is denied if nobody answers within `approval_timeout`, or
if you send any other message. The wait doesn't count against the toolset's `deadline`.

### `[[jobs]]`

Scheduled prompts. Each job's reply is sent to your default identity, unless the reply is exactly
`NO_REPLY`.

| Key            | Default      | Meaning                                                             |
| -------------- | ------------ | ------------------------------------------------------------------- |
| `id`           | required     | A name, unique within the agent. Keep it stable: run history is keyed by it |
| `cron`         | required     | Five-field cron schedule: minute, hour, day of month, month, day of week |
| `prompt`       |              | The prompt text                                                     |
| `prompt_file`  |              | A file in the agent's directory holding the prompt, read at each run |
| `session`      | `"isolated"` | `"isolated"`: a fresh context each run; `"dm"`: a turn in your DM   |
| `dm_excerpt`   |              | For `isolated` jobs: include this many recent messages of your DM   |
| `idle_only`    | `false`      | Wait while a turn runs in your DM                                   |
| `active_hours` |              | Run only between these times, `"HH:MM-HH:MM"`; `"22:00-06:00"` spans midnight |
| `model`        | `models`     | A model for this job                                                |
| `ask_to`       |              | `"deliver_to"`: ask you to approve `ask` tools; otherwise they are denied |

Exactly one of `prompt` and `prompt_file` is required. A `prompt_file` is a relative path inside the
agent's directory, and must exist when Doozers starts.

Schedules and `active_hours` use your time zone, else `core.timezone`, else the system's.

- A reply of exactly `NO_REPLY` sends nothing and leaves nothing behind. Any other reply goes to
  your default identity, and is added to your DM with the agent there, so you can answer it.
- A `"dm"` job runs as its own turn in that DM, after any turn already running there. Until you've
  messaged the agent on that identity, it runs like an `isolated` job.
- Times missed while Doozers was stopped are made up by one run when it starts. A time outside
  `active_hours` is skipped.
- With `ask_to`, approval prompts go to your default identity, and you answer them in your DM there.
  Before you have a DM with the agent, `ask` tools are denied.

The agent can also schedule jobs with the `schedule` tool when you ask, such as "remind me at 5" or
"every weekday at 9, ask me for my stand-up notes". Allow it with `schedule` in `tools`. Its jobs
run once or on a cron schedule, in your time zone.

A job the agent schedules belongs to the conversation where you asked for it. Its reply comes there,
and a job that runs in your DM runs in that conversation, with its history.

The agent can list your jobs, including the ones in `agent.toml`, which it can't change. It can
cancel the jobs it scheduled. You can have up to 20 such jobs with each agent, and a scheduled job
can't schedule more jobs.

[Scheduled jobs](web.md#scheduled-jobs) in the web chat lists your jobs with every agent. You can
also schedule, edit, disable, and delete jobs there, except the ones in `agent.toml`.

## Full example

The providers and the IRC channel are added in the [web UI](web.md#model-providers) with their
settings and secrets, and the agent also uses `github`, a remote toolset added in the
[web UI](web.md#adding-a-remote-server).

```toml
# ~/.doozers/doozers.toml
[core]
http_listen = "127.0.0.1:8080"
timezone = "America/Los_Angeles"

# Doozers reads [owner] on the first start only.
[owner]
identities = ["web:owner", "irc:libera.chat:account:stephen"]
default = "irc:libera.chat:account:stephen"
timezone = "America/Los_Angeles"

[provider.anthropic]

[provider.ollama]
component = "openai"
config = { base_url = "http://127.0.0.1:11434/v1" }

[channel.web]

[channel.libera]
component = "irc"
sandbox = { network = ["tcp:6697"] }

[toolset.files]
command = "/opt/homebrew/bin/mcp-server-filesystem"
args = ["/Users/stephen/Documents"]
sandbox = { read = ["/Users/stephen/Documents"], write = ["/Users/stephen/Documents/Inbox"] }
idle_stop = "30m"
parallel = true
```

```toml
# ~/.doozers/agents/jeeves/agent.toml
name = "Jeeves"
models = ["anthropic/claude-sonnet-4-5"]
compaction_model = "ollama/qwen3:8b"
tools = ["memory_*", "load_skill", "schedule", "github__*", "files__*"]
ask = ["github__create_*"]
max_iterations_jobs = 25
memory_cap = 2200
approval_timeout = "10m"
idle_reset = "12h"

[[jobs]]
id = "morning"
cron = "0 8 * * 1-5"
prompt_file = "morning.md"

[[jobs]]
id = "check-in"
cron = "*/30 * * * *"
session = "dm"
idle_only = true
active_hours = "08:00-22:00"
model = "ollama/qwen3:8b"
prompt = "Is there anything I should know about? Reply NO_REPLY if not."
```
