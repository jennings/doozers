# Discord

Doozers can talk to you in direct messages through a Discord bot that you create. The channel is the
plugin `doozers-channel-discord`.

**Doozers logs in as a bot, never as your own account.** Automating a normal user account (a
"self-bot") is against Discord's terms. Your bot is bound by Discord's
[Developer Terms of Service](https://support-dev.discord.com/hc/articles/8562894815383-Discord-Developer-Terms-of-Service).

## Create the bot

1. Open the [Discord Developer Portal](https://discord.com/developers/applications), log in, and
   choose **New Application**. The application's name is only a label. You can change the bot's
   name, which is what you see in Discord, on the **Bot** page.
2. Open the application's **Bot** page. If it offers a **Public Bot** switch, turn it off, so nobody
   else can add your bot to their servers.
3. On the **Bot** page, choose **Reset Token** and copy the token. Discord shows it only once. If
   you lose it, reset it again.

You don't need to turn on any **Privileged Gateway Intents**.

The Developer Portal's labels change from time to time, so they may differ a little from what you
see.

## Invite the bot to a server

You and the bot can only message each other if you share a Discord server. Create a small private
server, or use one you own, and invite the bot:

1. In the Developer Portal, open the application's **OAuth2** page and its **URL Generator**. Older
   layouts of the portal name these differently. You need an invite link with the `bot` scope.
2. Tick the `bot` scope. Leave every permission unticked.
3. Open the generated link, pick the server, and choose **Authorize**.

Your privacy settings for that server must allow direct messages from server members. Otherwise
Discord refuses the bot's messages to you.

## Keep the token safe

Anyone who has the bot token can act as your bot. You paste it into the channel's form in the web
UI, and Doozers keeps it encrypted and never shows it again.

If the token leaks, reset it at once with **Reset Token** on the application's **Bot** page. Then
edit the channel on the [Channels page](web.md#channels), paste the new token, and save. Doozers
reconnects with it.

## Configure Doozers

The plugin is defined by its table in `doozers.toml`, which needs only the component:

```text
[channel.discord]
component = "discord"
```

Then add the channel on the [Channels page](web.md#adding-a-channel) of the web UI: choose the
plugin `discord`, name it, and fill in the form. The name (`discord` here) is up to you. It's how
you refer to this channel in routes and commands, and you can change it later on the
[Channels page](web.md#renaming-a-channel). The settings are the form's fields:

- **Bot token** (`token`): the token you copied from the **Bot** page. Doozers keeps it as a secret.

The channel starts when you save it. `doozers status` should show it as `connected`, and the bot
shows as online in Discord.

An install upgraded from a version that kept the token in `secrets.toml` keeps working: the first
time Doozers starts, it creates a channel from each table that has a `config`, copies the token that
the table's `{ secret }` or `{ env }` reference names into the secret store, and then ignores
`config`. [Secrets](configuration.md#secrets) has the details.

## Add your identity

Your Discord identity is `discord:` followed by your user ID, a number, such as
`discord:82198898841029460`. You don't need to look it up: Doozers takes it from the message you
send.

Add it on the [**Identities** page](web.md#identities) of the web chat, once Doozers is running and
the channel is `connected`. Choose `discord`, make a code, and send `/link` and the code to the bot
in a direct message. Doozers replies when it has added the identity. An install upgraded from a
version without users keeps the identities of [`[owner]`](configuration.md#owner), which Doozers
imported once.

Messages from an ID that no user has are dropped, except `/link` and a code. The log line
`dropped inbound message` shows the sender in exactly the form to use.

## Add the bot as a member

You don't need an admin to use your own bot. Once an admin has defined the `discord` plugin, add the
channel on **Channels** in the **You** group of the sidebar, as
[Your channels](web.md#your-channels) describes, and paste the bot token there. Only you can chat on
this channel. It drops a direct message from any other Discord account, and no page shows the token
again.

Then link your identity, and choose who answers:

1. Make a code on the **Identities** page and send `/link` and the code to your bot in a direct
   message. Only your own code works through your bot, and the account you link counts on this bot
   only.
2. Open the channel, choose **Routes**, and add a route that names your agent.

## Settings

These are the channel's settings, the fields of its form. Only the bot token is required.

| Key                | Default    | Meaning                                                                |
| ------------------ | ---------- | ---------------------------------------------------------------------- |
| `token`            | required   | The bot token ([Keep the token safe](#keep-the-token-safe)), a secret  |
| `max_blob`         | `"50 MiB"` | The largest attachment Doozers downloads or sends ([Attachments](#attachments)) |
| `catch_up_max_age` | `"24h"`    | How far back Doozers looks for messages it missed ([After downtime](#after-downtime)) |

- `token` must be the token alone, without the `Bot` prefix from Discord's examples.
- `max_blob` should be no higher than the instance's own [`max_blob`](configuration.md#channels),
  which is also 50 MiB by default.
- `catch_up_max_age` is a [duration](configuration.md#value-formats) of at most `"30d"`. `"0s"`
  turns catch-up off.

## Conversations

Pick the agent for your direct messages on the [Routes page](web.md#routes), at `/admin/routes`:

- Channel: `discord` (the instance's name).
- Kind: `direct`.
- Conversation ID: leave it empty to answer every direct message to the bot. The ID of one DM is its
  channel ID, which isn't your user ID.

Then send the bot a direct message.

Only direct messages to the bot reach Doozers. Messages in servers never do, even if they mention
the bot.

Polls and forwarded messages are dropped. Editing or deleting a message after it was delivered
changes nothing.

## Replies

Replies use Discord's Markdown. Discord has no tables, so a table becomes a code block with aligned
columns. [Rendering model output](../technical/rendering.md#discord) has the details.

**Mentions in a reply never ping anybody**, including `@everyone`, `@here`, and user or role
mentions.

A reply longer than 2,000 characters is sent as several messages. Doozers doesn't show "typing". It
sends each part of an answer once the agent has finished it.

## Attachments

Files you send reach the agent with your message. Each file can be up to `max_blob` (50 MiB by
default), and a message can carry up to 10 files.

If Doozers can't take a file, the message still arrives, with a line saying why:

```text
[attachment not received: photo.png is over the limit of 50 MiB]
```

Replies can carry files up to 20 MiB, or up to `max_blob` if that's smaller. A larger file stops the
whole reply with an error that names the file, and nothing is sent.

[Attachments](../technical/discord.md#attachments) in the technical guide has the details.

## After downtime

Discord keeps your direct messages while Doozers is stopped. When the plugin connects again, it
delivers the ones it missed, in order, as far back as `catch_up_max_age` (24 hours by default).
Older messages are skipped.

Doozers learns about a conversation when you first message the bot while it's running. If your very
first message to the bot is sent while Doozers is stopped, it's delivered only when you write again.

## Status

`doozers status` and the [admin page](web.md#admin-pages) show the channel's last status. The page
of a bot you added yourself, under **Channels** in the **You** group, shows it instead:

| Status | What it means | What to do |
| ------ | ------------- | ---------- |
| `connected` | The bot is logged in to Discord | Nothing |
| `needs login`, with the Developer Portal's address | Discord rejected the bot token: it's wrong, was reset, or was revoked | Choose **Reset Token** on the application's **Bot** page, then edit the channel on the [Channels page](web.md#channels) and paste the new token. Until then, no reply goes out |
| `error: disconnected from Discord, reconnecting` | Discord or the network has been unreachable for more than 10 seconds | Check the network. The plugin keeps trying and turns `connected` again by itself |
| `error: the connection to Discord ended and won't be retried; restart this plugin to connect again` | The plugin can't recover the connection | **Restart** the plugin on the [admin page](web.md#admin-pages), or restart Doozers |
| `error: Discord requires sharding ...` | The bot is in too many servers | Remove the bot from servers. It needs only one |
| `error: Discord refused the intents ...`, or `error: ... (close 4010)` or `(close 4012)` | A bug, or a change at Discord. Nothing in your setup causes it | Report it |
| `error: Discord is sending direct messages with no text, files, or stickers ...` | Three direct messages in a row arrived empty. Polls and forwards look the same | Send a plain text message. If it arrives empty too, report it. Turning on the Message Content switch in the portal doesn't help |
| The instance doesn't start: `invalid config: token: ...` | The token is missing or malformed | Fix the `config` table ([Settings](#settings)) |

A reply can also fail without changing the status. The log and the failed reply say why:

- The bot can't message you (error 50007). You've blocked it, or your **Privacy Settings** for the
  shared server don't allow direct messages from server members.
- You share no server with the bot (error 50278). [Invite the bot](#invite-the-bot-to-a-server) to a
  server you're in.
- Discord doesn't know the user (error 10013). The ID in your Discord identity, or in your default
  identity, is wrong.
- The bot is opening DMs too fast (error 40003). Wait.

Messages Doozers sends on its own, such as job results, are retried until they expire.

## Network access

The plugin needs only outbound HTTPS (`tcp:443`). [The sandbox](configuration.md#sandbox) lets
channel plugins use the network by default. To allow only HTTPS, set
`channel.discord.sandbox = { network = ["tcp:443"] }`.
