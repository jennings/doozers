# Web chat

The built-in web channel lets you talk to your agents in a browser. It runs on
[the same web server](running.md#the-web-interface) as the rest of Doozers.

To turn it on, add a `[channel.web]` table to `doozers.toml`:

```toml
[channel.web]
```

You can give the instance another name, such as `[channel.chat]` with `component = "web"`, but you
can have only one web channel.

## Logging in

Every page needs a login. You log in with a passkey, a password, an identity provider, a one-time
link, or through a trusted reverse proxy. A page that needs a login points you to `/login`, which
lists the ways to log in.

### Invite and recovery links

An invite link sets up a new user. A recovery link signs in a user who has lost every other way to
sign in, and it keeps every way the user can already sign in. Both work once, within 72 hours.

Run this to make a link:

```sh
doozers admin login-link
```

On a fresh install, this creates the first admin and makes an invite link for them. Otherwise the
link is a recovery link. With one user, it is for that user. With several, name the user with
`--user <id>`, such as `--user owner` for the owner you imported from
[`[owner]`](configuration.md#owner). The command prints whether it made an invite or a recovery link
and whose it is. It works for any active user, including one who has never signed in.

An invite link looks like `https://doozers.example.com/invite/<token>` and its page welcomes the new
user. A recovery link looks like `https://doozers.example.com/recover/<token>` and its page is
titled **Recover your account**.

Open the link and press the button on the page to log that browser in for 30 days. A chat app or
mail client that fetches the link to show a preview doesn't use it up. The next page,
**Set up how you sign in**, lists the ways you can add, such as a [password](#passwords). Until you
add one, the link is the only way to sign in, so ask for a new one when this login ends. **Log out**
at the bottom of the sidebar ends the login. See [Command line](cli.md).

An admin makes an invite link when [inviting a user](#inviting-a-user), and a recovery link on the
user's page.

The link starts with the address Doozers listens on. If you reach Doozers at another address, such
as through a reverse proxy, set `public_url`:

```toml
[channel.web.config]
public_url = "https://doozers.example.com"
```

Give only the scheme, host, and optional port. Doozers is always served at the root of that address.

### Passwords

A password lets you log in at `/login` with your username and password, without a link.

To set a password, open an invite or recovery link, then choose **Password** on the page that
follows, or use **Set a password** on your [account](#signing-in). To set or change it later,
[sign in again](#signing-in-again) first. A login that came from a password can't change it without
that.

A password has 15 to 128 characters. Spaces and any other characters are fine, and nothing else is
required, so a few random words make a good password. It can't be one character repeated, or contain
your username or the word Doozers.

Nobody can read a password back, including an admin. If you forget it, set a new one with a recovery
link.

**A password sent over plain HTTP can be read by anyone on the network.** When the address starts
with `http://` and isn't `localhost` or another address on your own machine, the login page and the
page that sets a password say so. Reach Doozers over HTTPS, and set
[`public_url`](#invite-and-recovery-links) to the `https` address.

Doozers allows 10 wrong passwords for a username and 30 from one address in 15 minutes. After that
you wait for the rest of the 15 minutes. While a username is waiting, even its right password
doesn't log in, so use a recovery link instead.

Doozers forgets these counts when it restarts.

A disabled user can't log in with a password.

If a reverse proxy on the same machine reaches Doozers at `core.http_listen`, only the limit per
username applies, because every visitor looks like the proxy. Use the
[proxy listener](#a-trusted-reverse-proxy) to get the limit per address too, and have the proxy add
the visitor's address to the `X-Forwarded-For` header. Without that header, Doozers counts every
visitor through the proxy as one address.

### Signing in again

Adding, changing, or removing a way to sign in needs more than a login, so someone who got hold of
your browser's login can't take over your account. Doozers asks you to sign in again with a way you
already use: your password, a passkey, or the identity provider you connected. A login that came
from an invite or recovery link doesn't need to for its first 30 minutes, because that link is how
you proved who you are. So finish setting up soon after you open the link. After that, sign in again
like any other login, or ask for a new link if you have nothing to sign in with.

The [account](#signing-in) always shows every control. When you use one that needs it, such as
**Connect** or **Add a passkey**, Doozers shows a page titled by what you were doing, such as
**Sign in again to connect Google**. Choose a way, such as **Continue with your password**, and
Doozers goes straight on to what you chose. Signing in again lasts 10 minutes and applies only to
this login, not to your other browsers.

Signing in again with a password counts as a login attempt of yours: the limits on wrong
[passwords](#passwords) apply to it. If you have no password, passkey, or connected provider, the
page says to ask an admin for a recovery link, or to run `doozers admin login-link` if you run
Doozers. The same goes for a login through a [trusted proxy](#a-trusted-reverse-proxy), which can't
sign in again. After you sign in with the link, you can add a way to sign in for 30 minutes without
signing in again.

### Passkeys

A passkey lets you log in with your fingerprint, face, PIN, or screen lock, using your phone,
laptop, password manager, or a security key. Nobody can read it back, and it only works at your
Doozers' address.

Passkeys need an address that browsers trust, so set `public_url` to the `https` address you open
Doozers at, or to `localhost` when you run it on your own machine:

```toml
[channel.web.config]
public_url = "https://doozers.example.com"
```

Without a `public_url`, or with one that starts with `http://` and isn't `localhost`, or that is an
IP address, the page that adds a passkey says why you can't.
**Changing the host of `public_url` breaks every passkey**, because a passkey belongs to that host.
Users then log in with a [password](#passwords) or a recovery link and add their passkeys again.

To add a passkey, open an invite or recovery link and choose **Passkey** on the page that follows,
or use **Add a passkey** on your [account](#signing-in). Then use one of the two buttons:

- **Add a passkey** is for nearly everyone. Use it for the passkey on your phone, laptop, or
  password manager, or on a security key that has room for it.
- **Add a non-resident key** is only for a hardware security key with few slots for passkeys. It
  uses no slot, but you type your username before you use it. Older keys (CTAP 2.0) can't delete a
  single passkey without a factory reset that erases everything on the key.

Name each one, so you can tell them apart. You can add as many as you like, such as one per device.

A login that didn't come from a link [signs in again](#signing-in-again) first.

To log in with a passkey, open the login page at your `public_url`. Choose the username field, and
your browser offers your passkeys. You can also press **Sign in with a passkey**. If you added a
non-resident key, type your username and press **Continue with my username** first. Everything else
you can do on the login page, such as a password, is under **Use a password instead**.

Doozers asks for your fingerprint, face, PIN, or screen lock every time, because a passkey alone
isn't enough. A disabled user can't log in with a passkey.

When someone types a username that has no passkeys, Doozers answers with made-up credential ids, so
that a stranger can't tell a real username from the answer alone. That makes guessing usernames
harder, but it doesn't hide which usernames exist from someone who is determined: the made-up ids
don't fully match real ones. If a key's counter goes backwards, which can mean it was copied,
Doozers refuses it and records a warning in the log.

### Identity providers

An identity provider lets your users log in with an account they already have, such as Google,
Authentik, or Keycloak, using OpenID Connect. An admin adds each provider, and each user connects
one account at it. Doozers refuses an account nobody connected, because a provider never creates
users.

Doozers needs the provider's **issuer**, a **client id**, and usually a **client secret**. You get
the client id and secret by registering Doozers at the provider as an application, which the steps
below cover.

To add a provider:

1. Open **Identity providers** in the admin part of the sidebar, then **New identity provider**.
2. Choose an **Id**, such as `google`. It is part of the redirect URI and can't change.
3. Register Doozers at the provider as an application, with the **Redirect URI** the form shows. It
   fills in your id as you type it, such as `https://doozers.example.com/auth/oidc/google/callback`,
   and starts with your `public_url`. The provider gives you a client id and usually a client
   secret.
4. Fill in the name users see, the issuer URL, the client id, and the client secret. Leave the
   secret empty for a client that has none. The default scopes are all Doozers needs.
5. Press **Add**.

Doozers reads the provider's settings from `<issuer>/.well-known/openid-configuration` when you
save, and tells you what is wrong if it can't use the provider. The issuer must be an `https`
address. A provider on your own machine can use `http://localhost`. Doozers keeps the secret in its
secret store and never shows it again. To change it, type a new one when you edit the provider.
Leave the field empty to keep the one stored.

A provider works if it supports PKCE and signs its ID tokens with RSA, ECDSA (P-256 or P-384), or
EdDSA. Microsoft's `common` endpoint doesn't work, because its issuer differs for each tenant. Use
your tenant's issuer instead.

**Disable** hides a provider from the login page and stops sign-ins through it, and **Enable** turns
it back on. **Remove** deletes the provider, every account connected to it, and its secret. Changing
a provider's issuer disconnects its accounts, because an account belongs to an issuer.

Browsers that are already logged in through a provider stay logged in after you disable or remove
it, for up to 30 days. To end a user's logins, disable the user.

To connect an account, a user opens an invite or recovery link, then chooses the provider on the
page that follows, or uses **Connect** on their [account](#signing-in). The provider asks them to
log in, and Doozers connects that account to them. Choosing the provider again connects a different
account in place of the first. A login that came from a password, a passkey, or a provider
[signs in again](#signing-in-again) first.

To log in later, the user chooses **Sign in with** the provider's name on the login page. Doozers
matches the account the provider vouches for, never its email address or name. A user an admin
disabled can't log in, and the page says nothing about whether the account was connected.

### A trusted reverse proxy

If a reverse proxy already authenticates people, such as Tailscale Serve, oauth2-proxy, or Authelia,
Doozers can take your identity from a header the proxy sets:

```toml
[channel.web.config.proxy]
identity_header = "Tailscale-User-Login"
```

Doozers reads that header only on a separate listener for the proxy. It ignores the header on
`core.http_listen`, because any program on the machine can connect there, plugins included.

By default the proxy listener is the Unix socket `run/proxy.sock` in the data root. Only the user
Doozers runs as can connect to it, so run the proxy as that user and point it at the socket. If the
data root's path is too long for a socket, Doozers puts it under `$TMPDIR` instead and logs where,
in the line `trusted-proxy listener open`.

The header's value is your identity in the `web` namespace, such as `web:alice@example.com`. Doozers
logs you in as the user who has that identity. A header value that no user has, or one of a disabled
user, gets a "Not allowed" page, and the log shows the value. An admin sets a user's proxy identity
on the [user's page](#a-users-page). The [`[owner]` import](configuration.md#owner) can list one
too. A user can't add it on the **Identities** page, because the proxy is the admin's own.

If the proxy can't use a Unix socket, give the listener a TCP address. Every request from the proxy
must also carry a shared secret in a header:

```toml
[channel.web.config.proxy]
identity_header = "X-Forwarded-User"
listen = "127.0.0.1:8081"
secret_header = "X-Doozers-Proxy-Secret"  # the default
```

Set the shared secret on the **Trusted proxy** page, under **Admin** in the sidebar. The page also
shows the address and header names to configure in the proxy. Type at least 16 characters, and
configure the same value in the proxy. Doozers keeps the secret encrypted and never shows it again.
To change it, type a new one on the same page. The listener uses it from the next request, and
refuses every request until the proxy sends it. Until you set a secret, the listener refuses every
request, and `doozers admin login-link` still gets you in.

An install that had `secret` in this table keeps working: Doozers copies it to the secret store on
its first start, then ignores it and logs a warning until you remove it from `doozers.toml`.

There's no logout for a proxy login. The proxy decides who you are on every request.

## Using the keyboard

On any page, the first press of Tab shows a **Skip to content** link. Press Enter to jump past the
navigation to the page itself.

## Chats

The home page lists your chats. Each chat is a separate conversation with its own history. The chat
you open shows beside the list. On a narrow screen it replaces the list, and **All chats** goes
back.

The chat list and the messages scroll on their own, and the message box stays at the bottom of the
window. A chat opens at its newest message. New messages keep the view at the bottom while you're
there, and don't move it while you read older ones. Sending a message takes you back to the bottom.

A new chat is called **New chat** until you send its first message. Then its heading, the tab title,
and the chat list show the message's first line, and the chat moves to the top of the list. You can
[rename a chat](#rename-a-chat) to tell similar chats apart. Every message you send moves its chat
to the top. A tab that shows another chat updates when you open or reload it.

Messages in a chat you open with **New chat** go to the agent your [routes](#routes) pick. Every
chat names the agent that answers it, in the chat list and under the chat's title, as "Jeeves
(jeeves)".

Before you send the first message, an **Agent** menu under the heading shows the agent that will
answer. To talk to another agent, pick it from **Agent** and press **Switch agent**. That chat
always goes to the agent you picked, and needs no route. The menu goes away once the chat has a
message. The message box reads "Message Jeeves (jeeves)", and the pane invites you to send a first
message.

If no route matches, nothing answers the chat and a message you send is dropped. A warning above the
messages says so, and admins get a link to the [routes](#routes) to add one. Pick an agent from
**Agent** and press **Switch agent** to chat anyway.

Press Enter in the message box to send the message, or press Shift+Enter to add a new line. On a
phone or tablet, Enter always adds a new line and you press **Send**. After you send a message, the
cursor stays in the message box so you can write the next one.

Replies appear as the agent writes them. Image attachments show inline, and other attachments
download. Images from other sites aren't loaded. The model's reasoning isn't shown.

A screen reader announces each reply from the agent when it's complete. It doesn't announce your own
messages, tool calls, or approval prompts.

Each tool the agent runs shows in the chat as a box with its name and the first line of its input.
Click the box to see the whole input and output, and click its name to fold it again.

When a [scheduled job](#scheduled-jobs) runs in a chat, the chat shows "Scheduled job #1 ran" and
the job's prompt. The agent's reply follows as usual.

If something goes wrong:

- If sending fails with "too many messages are waiting", try again shortly.
- A message longer than 32 KiB is refused.
- If the page says "Some messages may be missing", reload it.

## Rename a chat

A chat is called by its first message until you rename it. Open the chat and press **Rename**, type
a name of up to 80 characters, and press **Rename** again. The name shows in the chat list, above
the chat, and in the tab title, and later messages don't change it. It stays when you archive and
unarchive the chat.

To go back to the first message as the name, rename the chat and leave the name empty. A chat you
haven't sent a message to has no **Rename** button. Deleting a chat deletes its name.

## Archive and delete chats

Archive a chat to take it off the list without losing it. Open the chat and press **Archive**.

- **Archived chats**, below the list, shows your archived chats. Open one to read it.
- Press **Unarchive** in an archived chat to move it back to your chats. Sending a message in it
  moves it back too.
- Replies from [jobs](#scheduled-jobs) scheduled in an archived chat still go to it, and it stays
  archived.

Delete a chat to remove it for good. Open the chat, press **Delete**, and confirm. The dialog opens
with **Cancel** focused, so pressing Enter right away keeps the chat.

- **Deleting can't be undone.** The chat's messages are removed, and so is the agent's
  [workspace](environments.md) for the chat, with its files.
- What the agent saved to [memory](#memory) from the chat stays.
- Jobs scheduled in the chat keep running, and their next reply starts the chat again.
- While the agent is working in the chat, Doozers refuses to delete it. Wait for the reply, or send
  `/stop` in the chat, then try again.

## Approvals

When an agent asks before running a tool, the chat shows the request with three buttons:

- **Allow**
- **Allow for this session**, so the same tool needs no more approval in this session
- **Deny**

The buttons send [the same replies](commands.md) you could type, and typing them works too.

## Scheduled jobs

**Scheduled jobs** in the sidebar shows your jobs with every agent in one table. It lists the jobs
you scheduled here and the ones an agent scheduled when you asked it. The user `owner` also sees the
[`[[jobs]]`](configuration.md#jobs) of every agent, marked `agent.toml`.

Each row shows the agent, the job, its schedule, and its next and last run, soonest next run first.
Times follow [your time zone and formats](#dates-and-times). The next run skips times outside the
job's `active_hours`.

### Scheduling a job

**New job** opens a form:

- **Agent**: the agent that runs the job.
- **Runs**: on a cron schedule, or once.
- **Cron schedule**: for a job that repeats, five fields, such as `0 9 * * 1-5` for 09:00 on
  weekdays. It shows when **Runs** is on a cron schedule.
- **Time**: for a job that runs once. It shows when **Runs** is once. The form says which time zone
  it's in.
- **Prompt**: what the agent does when the job runs. Its reply is sent to your default identity.
- **Runs in**: its own session, or your DM with the agent on your default identity.

You can have up to 20 jobs with each agent. Doozers refuses a job that would never run, such as one
at a time that has passed.

### Changing a job

Each of your jobs has **Edit**, **Disable**, and **Delete** buttons. A change applies at once,
without a restart.

- **Edit** opens the form, filled in. A job an agent scheduled keeps replying in the conversation
  where you asked for it. To move a job to another agent, delete it and schedule a new one.
- **Disable** keeps the job from running until you press **Enable**. The runs it missed while
  disabled aren't made up.
- **Delete** deletes the job, without asking first.

A job that runs once can't be enabled after its time passed. Edit it to pick a new time, or delete
it.

The `[[jobs]]` from `agent.toml` can't be changed here. Edit `agent.toml` to change them.

## Your agents

**Agents** in the **You** group of the sidebar lists the agents you made. Only you can chat with
them. The agents an admin made, which every user can chat with, aren't listed here. You pick those
when you start a chat.

**New agent** opens the form that admins use to [create an agent](#agents), without the **Id**
field. Doozers makes the id from the name, and adds a number, such as `helper-2`, if another agent
has it. The agent is yours. An agent can use the model providers, MCP servers, and environments that
admins set up, and your own [model providers](#your-model-providers) and
[MCP servers](#your-mcp-servers).

An agent of yours has no `[[jobs]]` in its `agent.toml`. Schedule its jobs on the
[scheduled jobs](#scheduled-jobs) page.

**Edit** and **Remove** work as they do for an admin, in [Editing an agent](#editing-an-agent) and
[Removing an agent](#removing-an-agent). Removing an agent moves its files to a trash directory that
only an admin can reach, so an admin can bring it back.

An agent page, its edit form, and its removal page open only for the agent's owner. For anyone else,
the agent isn't there.

## Your model providers

**Model providers** in the **You** group of the sidebar lists the providers you added. Only your own
agents can use them. The providers an admin added, which every agent can use, are under
**Model providers** in the admin group.

You add, edit, rename, restart, and remove a provider the way an admin does in
[Model providers](#model-providers). Three things differ:

- Your agents name its models `my:<provider>/<model id>`, such as `my:ollama/qwen3:8b`. The
  provider's page has a box with `my:<name>/` and a button that copies it. Put the model id after it
  in your agent's **Models**.
- Its **Base URL** can reach only public addresses, over `https`. Doozers refuses any other address
  when you save the provider, or shows the provider as disabled with the reason.
  [`[core] user_networks`](configuration.md#user_networks) allows more networks.
- Your name for a provider only has to be free among your own providers. You can have an `ollama`
  when an admin has one too. Your agents write yours as `my:ollama/…`, and an admin's as `ollama/…`.

Renaming a provider rewrites the `my:<old name>/` in your agents' models. A conversation that is
already going keeps the old name, and its next turn fails until you start a new conversation. The
page that removes a provider lists your agents that use it. Their turns fail until you change their
models or add a provider with the same name.

A provider's API key and headers are secrets. Doozers keeps them in your own space of the secret
store, and no page shows them again. An admin can see that your provider exists and whether it runs,
but not its settings. An admin can also disable it, and then its page says "An admin disabled it",
your `my:` models fail with that reason, and you can't start it again. An admin can delete it too.

## Your MCP servers

**MCP servers** in the **You** group of the sidebar lists the MCP servers you added. Only your
agents can use them. The servers an admin set up, which every agent can use, are on the
[admin MCP servers page](#mcp-servers).

A server's page shows its settings, its state, and the name and description of each tool. **Edit**,
**Rename**, **Restart**, and **Remove** work as they do for an admin, in
[Editing and removing an MCP server](#editing-and-removing-an-mcp-server) and
[Renaming an MCP server](#renaming-an-mcp-server). A change applies at once. An admin can see that
your server exists and whether it runs, but not its settings. An admin can also disable it, and then
its page says "An admin disabled it", its `my_` tools aren't offered, and you can't start it again.
An admin can delete it too.

### Adding a server

1. Select **New MCP server**.
2. Choose the plugin. `mcp` reaches a server on the network by its URL. Another plugin is one your
   admin set up in `doozers.toml` to run a program on the machine Doozers runs on. Select
   **Continue**.
3. Enter a **Name**, such as `notes`. Your agents use its tools as `my_notes__<tool>`.
4. For `mcp`, enter the **URL** and choose the **Authentication** the server needs: none, a bearer
   token, a user name and password, or OAuth. For another plugin, fill in the settings the form
   lists. Doozers keeps a token, a password, and every other secret encrypted and never shows it
   again.
5. Select **Add**.

The server's page opens and shows its state. If Doozers can't connect, the page says why. The name
only has to be different from your own other MCP servers. An admin's server or another user's can
have the same name.

Your server's URL must start with `https://` and reach a public address. Doozers refuses `http://`,
`localhost`, and addresses on a private network, and the form shows the reason next to the URL. Ask
an admin to allow a network with [`[core] user_networks`](configuration.md#user_networks) if your
server is on one.

### Connecting an OAuth account

Some servers act as you, such as one that reads your GitHub repositories. Choose
**OAuth: each user signs in** under **Authentication** for those. Only you can sign in to your
server.

1. Add the server. If the server's provider needs a registered OAuth app, register one first and
   enter its **OAuth client ID** and **OAuth client secret**. Leave both blank if the server
   registers clients itself.
2. Open the server's page. Its **Sign-in callback** is the redirect URI to register with the
   provider, such as `https://doozers.example.com/connections/my_notes/callback`. Select the copy
   button next to it. If you register the app after adding the server, select **Edit** and enter the
   client ID and secret.
3. Open [Connections](#connections). Your server is listed as `my_notes`. Select **Sign in**, and
   approve the access on the server's page.

The server shows as failed until you sign in. Select **Sign out** on Connections to delete your
sign-in from Doozers.

### Using a server in an agent

A tool of your server is named `my_<name>__<tool>`, such as `my_notes__search`. On the form of one
of your agents, the **Your MCP servers** box allows all of a server's tools. To allow only some, or
to ask first, write the names or globs, such as `my_notes__search*`, under **Other tools** or
**Ask first**.

An agent an admin made can't use your servers, and Doozers refuses to save one that names a `my_`
tool. Renaming a server rewrites your agents' entries and no one else's.

## Your channels

**Channels** in the **You** group of the sidebar lists the channels you added, such as a Discord bot
you created. **Only you can use them.** A channel of yours answers your [identities](#identities)
through your agents. It drops a message from anyone else, whether they are another user or nobody
Doozers knows, and Doozers logs the message and sends no reply. The channels an admin added, which
every user can chat on, are under **Channels** in the admin group.

You add, edit, rename, restart, and remove a channel the way an admin does in [Channels](#channels).
Three things differ:

- You can add a channel of any plugin an admin defined in
  [`doozers.toml`](configuration.md#channels), except the web chat. If the choice is empty, ask an
  admin to add a plugin.
- The form has no **Unknown senders** setting, because the channel never accepts anyone but you.
- Your name for a channel only has to be free among your own channels. You can have a `libera` when
  an admin has one too.

A token or a password is a secret. No page shows it again. An admin can see that your channel
exists, whether it is running, and why not, but not its settings, its pair code, or its QR code. An
admin can also disable it, and then its page says "An admin disabled it" and you can't start it
again. An admin can delete it too.

A plugin that an admin runs on another machine serves the channels of everyone who uses it, so their
tokens meet in one process.
[Running a plugin on another machine](remote-plugins.md#run-several-channels-on-one-plugin) says
what that means for you. Doozers starts a plugin it runs itself once for each channel, so channels
don't share one.

### Using a channel

A new channel answers nobody. To chat on it:

1. Link your account on the chat service, unless it is on your [Identities](#identities) page
   already. Make a code there for the channel's plugin, such as `discord`, and send it to your bot
   in a direct message from your account. Only your own code works through your channel.
2. Open the channel and choose **Routes**. Add a route that names the agent that answers you.

An account you link through your channel works on that channel only. It isn't one of your
identities, so the Identities page doesn't list it, and its messages on a channel an admin added
aren't yours. Link the account on an admin's channel too if you want to chat from it there. Linking
through your channel suits an account only that channel sees, such as a nick on an IRC network of
your own. A scheduled job's reply goes to the conversation you scheduled it in, otherwise to your
default identity, and Doozers never sends anything you didn't start to an account you linked this
way.

The channel's page lists the accounts linked through it under
**Accounts linked through this channel**. **Remove** revokes one, so its messages stop reaching your
agents through this channel. You can link it again with a new code. The links also go when you
remove the channel.

A channel that needs a login or a link, such as WhatsApp before you've linked it, shows what it
needs on its page. It reloads itself until the channel connects:

- A QR code: scan it with the app (WhatsApp: **Linked devices**, **Link a device**).
- A pair code: enter it in the app. The page has a button that copies the code.
- An address to open, with a button that copies it.

### Routes of a channel

**Routes** on a channel's page lists its routes, which pick the agent for each conversation on that
channel. They work like the admin's [Routes](#routes): a route can set the conversation kind and the
conversation id, the first one that matches wins, and a message in a conversation no route matches
is dropped. You add a route with **New route**, and each route has **Edit**, **Up**, **Down**, and
**Remove** buttons.

The differences:

- A route is for the channel it is on. It has no **Channel** setting, and an admin's routes never
  apply to your channel.
- A route can name an agent an admin made, or one of [your own agents](#your-agents). It can't name
  another user's agent.
- A route whose agent is gone, because you or an admin removed it, stays in the list with a note
  that there is no such agent. Point it at another agent or remove it.

Removing a channel deletes its routes.

## Admin pages

The **Admin** group in the sidebar opens the admin pages. Only admins see it and can open them. A
user is an admin or a member. All admins are equal. The user imported from
[`[owner]`](configuration.md#owner) and the first user `doozers admin login-link` creates are
admins.

`/admin` shows what [`doozers status`](cli.md) shows, including each channel's last status.

`/admin/plugins` is the [Plugins page](#plugins).

### Instances that users own

Members can add their own model providers, MCP servers, and channels. The admin page of each kind
has a section at the bottom that lists every user's, such as **Users' providers**. Each row shows
the owner, the instance's name and plugin, its state, and why it isn't running if Doozers knows.

- **Disable** stops the instance and keeps its settings. Its owner sees it as **disabled** on their
  own page, with the reason "An admin disabled it", and their agents' `my:` models and `my_` tools
  say so. The owner can't start it again, whether they restart it or edit it. Disabling lasts until
  you select **Enable**, including across a restart of Doozers. The owner can still remove a
  disabled instance and add another with the same name, which runs. To stop that, disable the
  [user](#disabling-a-user).
- **Enable** starts it again with the settings its owner last saved.
- **Delete** opens a page that says what it does. Nothing happens until you select the red button.
  Doozers removes the instance as its owner's **Remove** would, which includes deleting its secrets
  and, for a channel, its routes. You can't undo it.

You never see a user's settings or secrets, and no page shows you a channel's QR code, pair code, or
address. A row shows only a short state for an instance that failed, not what it reported. You can't
chat with a user's agents or edit their instances. A member's pages never show these controls.

### Plugins

The Plugins page lists every plugin: the built-in ones and those you define in
[`doozers.toml`](configuration.md#plugins). For each plugin it shows the kind, where it's defined,
the component or address it runs, and its state.

Below the plugins, it lists each instance in detail, including its state, restarts, and last error.
It lists MCP toolsets too, with the number of tools each offers. **Restart** restarts an instance
now, even one that failed for good or is waiting to retry.

### Connection credentials

A plugin that you run yourself, a channel or environment with an `address`, needs credentials for
Doozers to connect with. Until you set them, its state is `needs connection credentials` and Doozers
doesn't connect to it.

1. Choose **Edit** in the plugin's **Credentials** column.
2. Choose how the plugin checks Doozers' calls:
   - **Bearer token**: paste the token you gave the plugin.
   - **OAuth client credentials**: enter the token URL, the client ID, the client secret, and
     optionally the scopes.
   - **No authentication**: only for a plugin on a network that something else protects.
3. Choose **Save and reconnect**.

Doozers stores the token and the client secret encrypted and never shows them again. To change one,
type the new value. Leave the field blank to keep the stored one. Saving reconnects the plugin at
once, so you can use it to try a new token. [Running a plugin on another machine](remote-plugins.md)
shows how to make the token.

### Linking a channel

A channel that needs linking or a login, such as WhatsApp before you've linked it, shows what it
needs on the status page:

- A QR code: scan it with the app (WhatsApp: **Linked devices**, **Link a device**).
- A pair code: enter it in the app.
- An address to open. [Discord](discord.md#status) shows the Developer Portal's address this way
  when it rejects the bot token.

The page reloads itself until the channel connects, so it always shows the newest code.

## Users

**Users** under **Admin** lists everyone who uses Doozers with their username, display name, role
(admin or member), state (active or disabled), and when they last signed in. A user who hasn't
signed in shows **Never**, and so does one who only logs in through a
[trusted proxy](#a-trusted-reverse-proxy). **Manage** opens a user's page, **Remove** opens the page
that removes them, and **Invite a user** adds a new one. Your own row has no **Remove**. Only an
admin can open the pages.

### Inviting a user

**Invite a user** opens a form with the new user's username, display name, and role. A username has
1 to 64 letters, digits, `.`, `_`, or `-`, and no other user may have it, whatever the case.
Pressing **Create user** creates the user and shows their invite link once. Copy it and send it over
a channel only they read. Make a recovery link from the user's page if you lose it.

The link works once, within 72 hours. The user opens it and chooses how to sign in, as
[Invite and recovery links](#invite-and-recovery-links) describes.

### A user's page

**Manage** opens a page with the user's username, id, role, state, and last sign-in, and a form for
each thing you can change:

- **Details**: the username, display name, time zone, date and time formats, language, and locale. A
  new username applies at once, to the user's next password sign-in. Their chats and other data
  stay, because Doozers keeps them under the user's id and not under the username. Choose the time
  zone from the list, or leave it empty to use the server's default. The formats, language, and
  locale are the same choices a user has on their Account page: see
  [dates and times](#dates-and-times) and [language and locale](#language-and-locale).
- **Role**: **Member** or **Admin**. Doozers always keeps one active admin, so it refuses to demote
  the last one. You can demote yourself while another active admin remains, and you lose the admin
  pages at once.
- **Proxy identity**: the identity a [trusted proxy](#a-trusted-reverse-proxy) sends for the user,
  such as `alice@example.com` for `web:alice@example.com`. The page shows the one they have. Save an
  empty field to remove it. Enter what the proxy sends, without `web:`. A user has at most one, and
  no two users can have the same one.
- **Access**: **Disable** or **Enable**, as [Disabling a user](#disabling-a-user) describes.
- **Recovery link**: **Make a recovery link** shows a link like the one `doozers admin login-link`
  makes. It signs in whoever opens it first, once, within 72 hours, and keeps every way the user can
  already sign in. A disabled user can't have one.
- **Remove**: opens the [page that removes the user](#removing-a-user). Your own page doesn't have
  it.

A form that Doozers refuses, such as a username another user has, shows the page again with the
reason and what you typed.

### Disabling a user

**Disable** keeps a user out until you press **Enable**. It does this:

- Ends every login they have, so their open chats stop updating, and cancels the invite and recovery
  links they haven't used.
- Blocks sign-in with every method, and a login through a trusted proxy.
- Drops the messages that arrive from their channel identities, and the ones of theirs that were
  waiting for a turn. Only a turn that is already running finishes.
- Pauses their scheduled jobs. A job that repeats skips the times that pass while they are disabled,
  and runs at its next time after you enable them. A job that runs once waits, and runs as soon as
  you enable them.
- Stops the channels they own, which connect again when you enable them.

Everything they own stays. **Enable** lets them sign in again with a password, a passkey, an
identity provider, or a new link that you make on their page, and starts their jobs again. Their
ended logins and cancelled links don't come back. Jobs that repeat skip the times that passed, and
reminders that run once, which waited, run as soon as you enable them.

Doozers refuses to disable the last active admin. It also refuses to disable your own account. Ask
another admin to do it.

### Removing a user

**Remove** opens a page that lists what removing the user deletes, with a count for each kind.
Nothing happens until you press **Remove user**. Removing a user deletes everything Doozers keeps
about them, at once, and **can't be undone**:

- Their chats and scheduled job runs, with every message and summary in them.
- Their agents, with everything in them: settings, `SOUL.md`, skills, and every memory, shared ones
  included. The page lists them. They aren't moved to `trash/agents/`.
- Their private memories in every other agent, and their profile, `USER.md`, with the rest of
  `users/<id>/` in the data root.
- Their channel identities and pending link codes, their password, passkeys, and identity provider
  connections, their logins, and invite or recovery links.
- The jobs they scheduled, which stop, and the messages Doozers received from them or waits to send
  them.
- Their SSH keys, and every secret in their space of the secret store.
- Their own MCP servers, which Doozers disconnects from. The page lists them. Their settings, and
  the sign-ins and secrets they kept for them, are deleted. The servers themselves aren't touched.
- Their own [model providers](#your-model-providers), with their settings and API keys. The page
  lists them, and the usage records of their providers stay without the user. Doozers also takes
  them off the list of who may use any global provider, and the page lists those providers.
- Their own [channels](#your-channels), with their settings, tokens, and routes. The page lists
  them.
- Their workspaces, with everything in them. The page lists each one and the environment that holds
  it.
- Approvals waiting for their answer, which are denied.

In a group chat, the messages they sent are replaced with a note that the message was removed, and
the summaries that covered them are written again.

These stay:

- The usage records, with their token counts and without the user.
- The invite and recovery links they made for other people, without a creator.
- A shared memory they wrote in an agent they don't own, which belongs to everyone, without an
  author.

Pictures and files that only their messages used are deleted by Doozers' regular clean-up of unused
files. Doozers doesn't touch `trash/agents/`, where the files of agents you removed earlier are, so
delete a removed agent's `memory.db` yourself if it has memories of the user.

Doozers refuses to remove a user in two cases. The page says which one.

- **It's you.** Neither the list nor your page offers **Remove**, and Doozers refuses a request for
  it. Ask another admin to remove your account.
- **They are working right now.** A chat turn or one of their jobs is running, or messages of theirs
  are waiting. Have them stop the chat with `/stop`, or wait, then try again. Doozers doesn't stop
  it for you.

If something fails in the middle, such as an environment or the secret store that can't be reached,
the page says so and the user stays disabled. Open their **Remove** page and press the button again
to finish.

## Agents

**Agents** in the sidebar lists every agent with its owner, and has buttons to chat with it, edit
it, or remove it. An agent's page shows its models and tools, and the files in `agents/<agent>/` as
plain text. You can chat only with agents that are global or yours, so an agent of another user has
no **Chat** button.

**New agent** opens a form that creates one:

- **Name**: the display name. Optional if you give an id.
- **Id**: the agent's directory name, made of letters, digits, and `-`. It fills in from the name as
  you type, and you can edit it. You can't change it once the agent exists.
- **Owner**: who uses the agent. **Global** is the default: every user can chat with the agent, and
  only admins change it. Pick a user to make an agent that only that user chats with. That user can
  edit and remove it, and you can too.
- **Models**: `<provider>/<model>`, several separated by commas.
- **Environments**: tick the [environments](environments.md) the agent may use for a workspace. The
  form lists the environments in `doozers.toml` with their descriptions, and hides this field when
  there are none. The agent has the environment tools only if you tick an environment and also tick
  the tools below. If you tick one without the other, the form says so under the field. It still
  saves.
- **Tools**: tick the tools the agent may use. An agent can't use a tool you leave unticked, so a
  new agent has none until you tick some. Each [MCP server](#mcp-servers) is one box that allows all
  of its tools. An agent of a user also has a box for each of its owner's own
  [MCP servers](#your-mcp-servers). The environment tools (`bash`, `read`, and the rest that say
  they need an environment) work only for an agent with an environment.
- **Other tools**: optional names or globs the boxes can't show, such as `github__create_*`,
  separated by commas or spaces. A box that one of these already allows is ticked and greyed out.
- **Ask first**: optional tool names or globs that need your approval before each call, separated by
  commas or spaces.
- **Advanced**: a collapsed section of settings most agents leave alone. Leave a field empty for its
  default. The section opens by itself when one of them is set.
  - **Compaction model**: the model that summarizes older messages when a chat gets long.
  - **Max iterations** and **Max iterations for jobs**: how many model requests with tools a chat
    turn or a job turn may make.
  - **Messages during a reply**: **Steer** shows the messages you send while the agent works to it
    at its next tool step. **Queue** keeps them for the next turn.
  - **Memory cap**: the most characters of core memories in each scope.
  - **Approval timeout**: how long a tool call in **Ask first** waits for your approval, such as
    `10m`.
  - **Idle reset**: start a new session when a chat has been quiet this long, such as `12h`.
- **SOUL.md**: who the agent is.

The [`agent.toml` reference](configuration.md#agentsagentagenttoml) lists each setting's default.

Doozers checks the agent as it checks a hand-written `agent.toml`. If something is wrong, such as a
model naming a provider you haven't configured, the form shows the problem and nothing is written.

Otherwise Doozers writes `agents/<id>/agent.toml` and `SOUL.md`. You can chat with the agent at
once, without a restart.

The form has every agent setting except [`[[jobs]]`](configuration.md#jobs). To change those, edit
`agent.toml` by hand. Like any other configuration change, that takes effect at the next restart.

### Editing an agent

**Edit** opens the same form, filled in from the agent's files. The **Id** can't be changed. To use
another id, create a new agent and remove the old one.

Pick another **Owner** to give the agent to a user, or to make it global again.
**Changing the owner shows the agent's shared memories to the new users**, who may be more people
than the old owner wrote them for. Review the agent's [memories](#memory) first. Doozers checks the
agent again and refuses the change, with the reason, if:

- A [route](#routes) sends conversations to the agent. A route can name only a global agent, so
  change the route first.
- Another user scheduled a job with the agent. A user agent runs only its owner's jobs, so that user
  has to delete the job first.
- The agent has [`[[jobs]]`](configuration.md#jobs) in `agent.toml`. A user agent can't have them.
- The agent is global and names a user's tool. A global agent can use only global tools.

Tick **Disabled** to take an agent out of use without removing it. Nobody can start a chat with a
disabled agent, messages sent to it from other channels are dropped, and it runs no jobs. A chat
that already exists still opens, so you can read it. Its page says an admin disabled the agent, and
a message posted there is refused and not sent. Its files and memories stay. Reminders that run once
wait until you untick **Disabled**. Only admins see this box. The agent's owner sees the notice on
its page and can't turn the agent back on.

Saving takes effect without a restart:

- New chats and the next run of the agent's [jobs](configuration.md#jobs) use the new settings. A
  chat already going keeps the settings it started with. Use `/new` to start a fresh one.
- Doozers changes only what the form has. A field you empty removes its setting from `agent.toml`,
  so the default applies. The rest of the file, comments and `[[jobs]]` included, stays as you wrote
  it.
- If you edit `agent.toml` or `SOUL.md` by hand while the form is open, saving is refused with
  "changed on disk". Use the form's link to reload the current values.

An environment that `agent.toml` names but `doozers.toml` doesn't configure stays ticked on the
form, marked as not configured. Saving is refused until you untick it.

Changes you make to `agent.toml` by hand, such as to `[[jobs]]`, take effect at the next restart, or
when you next save this form.

### Removing an agent

**Remove** opens a page that says what removing the agent does. Nothing happens until you press
**Remove agent**.

Removing an agent:

- Moves `agents/<id>/`, memories included, to `trash/agents/<id>-<time>/` in the data root, such as
  `trash/agents/jeeves-20261024T120000Z/`.
- Takes the agent out of use at once. You can't start a chat with it, and its existing chats can't
  be opened.
- Stops its `[[jobs]]`, and deletes the jobs it scheduled itself with the `schedule` tool.
- Keeps its chats, messages, and usage in the database, out of sight.
- Leaves the routes of [channels users added](#your-channels) that name the agent. Each shows as
  broken on its owner's routes page until the owner points it at another agent or removes it. When
  you remove your own agent, the page lists the routes on your channels, with a link to each
  channel, and only counts the routes on other users' channels. An admin sees the owner of each
  channel and has no page for these routes.

To bring the agent back, move its directory back to `agents/<id>/` and restart Doozers. Doozers
never empties or backs up `trash/`, so delete what you don't want yourself.

You can reuse the id at once. A new agent with the same id takes over the old agent's chats and
answers them with its own settings. To start clean, pick another id.

Doozers refuses to remove an agent in two cases:

- **Routes still name it.** The page lists the routes on the [routes page](#routes) that name it.
  Point each at another agent or remove it, then try again. Only the routes of the channels an admin
  added count.
- **It is working right now.** A chat turn or one of its jobs is running, or messages are waiting.
  Stop the chat with `/stop` or wait, then try again.

### Memory

**Memory** on an agent's page lets you search, add, edit, and forget the agent's memories.
[How memory works](skills-and-memory.md#memory) is explained on its own page.

You see your own private memories and the shared ones, newest change first. Other users' private
memories are never shown, not even to an admin. The page lists the newest 200, and search finds the
rest. Search works like the agent's `memory_recall` tool.

- **Add** a memory with its text. Tick **Core** to load it into every prompt that can see it. Other
  memories are only found by search.
- **Shared** makes a memory visible to every user and group of the agent. Only an admin sees this
  box, and only an admin can change or forget a shared memory. On an agent you own, you can too.
- **Edit** changes a memory's text and flags.
- **Forget** deletes a memory, without asking first.

A memory is at most 1,000 characters. Your private core memories together, and the shared core
memories together, must fit in the agent's `memory_cap`. If a change would go over, nothing is
saved. The page says by how much, so you can shorten or forget some, or untick **Core**.

If a memory changed after the page loaded, for example because the agent edited it, your edit is
refused. The page shows what you typed and what the memory says now, so you can redo it.

A change to a core memory reaches a running chat after it compacts, or in a new chat or job run.
`memory_recall` finds the change at once.

Below your own memories, an admin sees a section for each group conversation that has private
memories. Nobody else can see or change a group's memories.

## Routes

**Routes** in the sidebar decides which agent answers each conversation, on every channel of the
[Channels](#channels) page. A message in a conversation that no route matches is dropped. A fresh
Doozers has no routes, and answers nobody until you add one. A channel a user added has routes of
its own, which only its owner makes: see [Your channels](#your-channels).

Routes are tried from the top, and the first match wins. Put a route for one conversation before a
broader one for a whole channel or everything.

**New route** opens a form:

- **Channel**: one of your channel instances, or any.
- **Kind**: direct, group, or any. Doozers ignores group conversations for now.
- **Conversation**: the conversation id as the channel reports it, such as `#giles` on IRC, or empty
  for any. It must match exactly, capitals included.
- **Agent**: required.
- **Position**: at the end, or before a route you pick.

A route that sets nothing but the agent matches every conversation, so keep it last.

Each route in the list has **Edit**, **Up**, **Down**, and **Remove** buttons. A change applies to
the next message, without a restart.

Doozers refuses a change that would leave a route unreachable, such as a duplicate, or a broad route
moved above a specific one. The form says what is wrong. To move a broad route up, move the specific
routes it would hide above it instead.

A route that stopped working, for example because its agent was removed by hand, stays in the list
with a warning under it.

Doozers imports `[[routes]]` from an older `doozers.toml` once. After that you can delete them from
the file. See [Configuration](configuration.md#routes).

## Channels

**Channels** in the sidebar lists the channels that connect Doozers to chat services, such as
Discord or IRC. Each row shows the channel's plugin, its state, and why it isn't running.

Here you add, edit, rename, restart, and remove channels, and the change applies at once, without a
restart. The **web** channel is the chat you're using. It's part of Doozers, so you can restart it,
but you can't edit, rename, or remove it, and you can't add another. Its settings are in
[`doozers.toml`](configuration.md#channels).

The channels here are the ones everyone chats on. The channels that users add for themselves are in
the **Users' channels** section below them, where you can
[disable, enable, and delete them](#instances-that-users-own). The [Plugins](#plugins) page lists
them too, with their state, and no page shows an admin their settings or secrets.

### Adding a channel

1. Open **New channel** and choose the plugin, such as `discord` or `irc`. A plugin is offered once
   you define it in [`doozers.toml`](configuration.md#channels).
2. Enter a **Name**, such as `libera`. Routes, the Plugins page, and the log call the channel by it.
   It uses letters, digits, and `-`, and it can't be `new`. Names are unique, ignoring case.
3. Fill in the settings. The form has a box for each setting of the plugin, then the settings
   Doozers adds to every channel. Leave a box empty to use the default.
4. Select **Add**.

A token or a password is a secret. Its box is write-only: Doozers keeps the value encrypted, never
shows it again, and the page only says that one is stored.

These settings are the same for every channel:

- **Unknown senders** says what happens to a message from someone who isn't a user's identity. Only
  `disabled` exists: Doozers drops the message and logs it.
- **Largest attachment**, **Send deadline**, and **Concurrent sends** limit how Doozers uses the
  plugin. The plugin's [table](configuration.md#channels) sets the most you can ask for.

A plugin that you run on another machine serves every channel you add for it, with a connection
each. [Running a plugin on another machine](remote-plugins.md#run-several-channels-on-one-plugin)
says who can see what before you share one between people who don't trust each other.

If something is wrong, the form shows the setting and the reason, keeps what you typed, and stores
nothing.

### The state of a channel

A channel's page and the list show what Doozers sees when the page loads:

- **running**: the plugin is connected.
- **starting**: Doozers launched the plugin, and it isn't connected yet.
- **retrying**: the plugin stopped or couldn't connect. The page shows the error and when Doozers
  tries again.
- **failed**: the plugin refused its settings or can't run, and trying again won't help. Change the
  settings, or select **Restart** once you fixed the cause.
- **disabled**: Doozers didn't start the channel, for example because its plugin isn't in
  `doozers.toml` or its settings no longer work. The page says why.

Reload the page to see a change. Doozers keeps the settings and secrets of a channel that isn't
running.

### Editing, restarting, and removing a channel

**Edit** opens the form filled in. A box for a stored secret is empty and says that a value is
stored. Leave it empty to keep the value, or type a new one to replace it. Tick
**Remove the stored value** to delete the value of a secret that isn't required. The name can't
change there. Use **Rename** for that.

Saving restarts the channel with the new settings: Doozers closes the connection and opens a new
one. Messages that arrived but weren't handled yet are delivered again, and Doozers drops any it
handled already. If someone changed the channel after you opened the form, saving is refused. Use
the form's link to reload the current values.

**Restart** starts the channel again now, even one that failed or is waiting to retry. Under the
list, **Restart** `<n>` **channels of** `<plugin>` restarts every channel of that plugin, one after
the other.

**Remove** opens a page that says what removing does. Nothing happens until you select
**Remove channel**. Doozers stops the channel and deletes its settings, its secrets, and the files
its plugin kept for it. It keeps the history of the channel's chats and the routes that name it. The
[Routes](#routes) page flags a route to a channel that no longer exists. The account on the chat
service isn't touched.

### Renaming a channel

To rename a channel:

1. Open the channel's page and select **Rename**.
2. Enter the **New name** and select **Rename**.

Doozers restarts the channel under the new name, so it disconnects and connects again. Routes,
chats, and users' identities keep working, and no agent changes. If a step fails, Doozers undoes the
steps before it, and the page says which step failed and why.

## Model providers

**Model providers** in the sidebar lists the providers that connect Doozers to model APIs. Each row
shows the provider's plugin, whether it's running, and why it isn't. An agent uses a provider's
models by naming them `<provider>/<model id>`, as [Providers](providers.md) describes.

Here you add, edit, rename, restart, and remove providers, and the change applies at once, without a
restart. A conversation that is already going keeps the provider it started with until its next
turn. The providers that members added for themselves are in the **Users' providers** section below,
where you can [disable, enable, and delete them](#instances-that-users-own).

### Adding a provider

1. Open **New provider** and choose the plugin: `anthropic` for the Anthropic API, `openai` for any
   OpenAI-compatible server, or a plugin that you defined in `doozers.toml`.
2. Enter a **Name**, such as `ollama`. Agents use it in their models (`ollama/qwen3:8b`). It uses
   letters, digits, and `-`, and it can't be `new`. Names are unique, ignoring case.
3. Fill in the settings. The form has a box for each setting of the plugin, with its default shown
   in the empty box. Leave a box empty to use the default.
4. Select **Add**.

An API key and the values of extra headers are secrets. Their boxes are write-only: Doozers keeps
the value encrypted, never shows it again, and the page only says that one is stored.

If something is wrong, the form shows the setting and the reason, keeps what you typed, and stores
nothing.

### Models of an OpenAI-compatible provider

The form of an `openai` provider has a **Models** section for settings of single models, such as the
context window of an Ollama model. Each row is one model:

- **Model id** is the id the server uses, such as `qwen3:8b`.
- **Context window** and **Output limit** are in tokens.
- **Media types** are the attachment types the model accepts, separated by spaces.
- **Reasons** says whether the model reasons.

Use the last row to add a model. Empty a row's **Model id** to remove the model. See
[Describing your models](providers.md#describing-your-models) for what to set.

### Editing, restarting, and removing a provider

**Edit** opens the form filled in. A box for a stored secret is empty and says that a value is
stored. Leave it empty to keep the value, or type a new one to replace it. Tick
**Remove the stored value** to delete the value of a secret that isn't required. The name can't
change there. Use **Rename** for that. Saving restarts the provider with the new settings. If
someone changed the provider after you opened the form, saving is refused. Use the form's link to
reload the current values.

A provider that isn't running is shown **disabled**, with the reason:

- Its plugin isn't in `doozers.toml` and isn't built in. Doozers keeps the provider's settings and
  secrets. Restore the plugin, then select **Restart**.
- Its settings no longer work. Fix them in the form and save.

An agent whose model names a disabled or missing provider still loads. Its page shows a warning, and
its turns fail with the reason.

**Remove** opens a page that says what removing does. Nothing happens until you select
**Remove provider**. Doozers stops the provider and deletes its settings and secrets. It keeps the
provider's usage history. The page lists the agents whose models name the provider. Doozers leaves
those agents as they are.

### Choosing who may use a provider

Every agent an admin made uses the providers on this page, whoever is talking to it. The agents that
users make for themselves use a provider only if their owner may. The provider's form has a
**Who may use it** section for that:

- **Every user** is the default.
- **Only the users ticked below** limits the provider to the users you tick. A box ticked while
  **Every user** is chosen has no effect.

The form that adds a provider has the same section. A change applies at once, without restarting the
provider. The provider's page lists who may use it, and marks the agents whose owner may not. Those
agents show a warning, and their turns fail with the reason, until the owner changes the model or
you add them. [Who may use a global provider](providers.md#who-may-use-a-global-provider) has the
details.

### Renaming a provider

Agents name a provider in their models, so a rename changes more than the name. To rename a
provider:

1. Open the provider's page and select **Rename**.
2. Enter the **New name** and select **Show the changes**.
3. Check the list of agents. Doozers rewrites the `<old name>/` in each agent's `models`,
   `compaction_model`, and jobs' `model` to `<new name>/`.
4. Select **Rename to** `<new name>`.

If a step fails, Doozers undoes the steps before it, and the page says which step failed and why.
The provider keeps its usage history. Only a turn that starts while the rename runs fails. Every
later turn, in a conversation that is already going too, uses the new name.

## MCP servers

**MCP servers** in the **Admin** group of the sidebar lists the MCP servers that give every agent
more tools. Members add their own on [Your MCP servers](#your-mcp-servers). Each row shows the
plugin the server is an instance of, its state, how many tools it offers, and its last error. A
server's page shows its settings and the name and description of each tool, and has a **Restart**
button.

Here you add, edit, rename, and remove servers, and the change applies at once, without a restart. A
conversation that is already going keeps the tools it started with. New conversations get the new
list. The servers that members added for themselves are in the **Users' MCP servers** section below,
where you can [disable, enable, and delete them](#instances-that-users-own).

A server is an instance of a plugin. A remote server is an instance of the built-in `mcp` plugin. A
server that Doozers runs on this machine, a stdio server, is an instance of a plugin that you define
as a `[toolset.<name>]` table in `doozers.toml`, which [Configuration](configuration.md#toolsets)
describes. Choose that plugin under **New MCP server**, and fill in the settings the table declares.
You can add several instances of one plugin, such as one per account, and each runs with its own
values. Doozers ignores a `[toolset.<name>]` table with `url` and logs a warning at every start. Add
that server here as an `mcp` instance instead.

If an earlier version stored a remote server that Doozers couldn't turn into an instance at startup,
the list shows it under **Not imported**, with the reason. This happens when an instance already has
the server's name. Rename or remove that instance here, and restart Doozers to import the server.

The remote servers you add here can be at any address, including `localhost` and your LAN. A server
that a user creates can reach only public addresses, over `https`.
[`[core] user_networks`](configuration.md#user_networks) allows more networks.

### Adding a remote server

A remote server is one you reach over the network. Doozers doesn't run or sandbox it.

1. Open **New MCP server** and enter a **Name**, such as `github`. Its tools are named
   `github__<tool>`.
2. Enter the **URL**, such as `https://api.githubcopilot.com/mcp/`.
3. For **Authentication**, choose **Bearer token**, then paste the token. The form shows only the
   fields of the method you choose. If the server uses HTTP basic authentication instead, choose
   **Basic: user name and password**, then enter the **User name** and the **Password**. The user
   name can't contain `:`.
4. Select **Add**.

The server's page opens and shows its state and its tools. If Doozers can't connect, the page shows
why.

Doozers keeps the token or password encrypted and never shows it again. When you edit the server,
leave the token or password field blank to keep the stored one, or type a new one to replace it. If
you change the URL to another server, type the token or password again. Doozers never sends a stored
credential to a server it wasn't given for. Choosing another authentication method deletes the
credentials of the old one.

### Adding a server that each user signs in to

Some servers act as the person using them, such as one that reads your GitHub repositories. For
those, choose **OAuth: each user signs in** under **Authentication**. Each user then signs in with
their own account on the [Connections](#connections) page, and an agent's calls to the server use
the sign-in of the person who asked.

1. If the server needs a registered OAuth app, register one with the server's provider. Use the
   **Sign-in callback** URL from the server's page in Doozers as the redirect URI. It's
   `<your Doozers address>/connections/<name>/callback`, such as
   `http://127.0.0.1:8080/connections/github/callback`. Renaming the server changes it.
2. Open **New MCP server**, and enter the **Name** and **URL**.
3. For **Authentication**, choose **OAuth: each user signs in**.
4. Enter the app's **OAuth client ID** and **OAuth client secret**, which show once you choose
   OAuth. Leave both blank if the server registers clients itself.
5. Optionally, enter **OAuth scopes**, one per line.
6. Select **Add**, then sign in on **Connections**.

The server shows as failed until someone signs in. Once you sign in, your conversations get the
tools your own account offers. If you reach Doozers through a domain name or a reverse proxy, set
[`public_url`](#invite-and-recovery-links) so the callback URL is the one your browser can open.

The form has more settings, all optional:

- **Allow insecure connections** lets Doozers reach another machine over plain `http://`. Leave it
  at the default, which is no, unless the URL starts with `http:`. Doozers accepts plain `http://`
  to this machine without it. Choose **Yes** only on a network you trust.
- **Tool call deadline** limits how long one tool call may run. It defaults to `5m`.
- **Parallel tools** lets an agent's calls to the server run at the same time.
- **Skill directories** lists directories of skills the server offers, one per line.

If something is wrong, the form shows the setting and the reason, keeps what you typed, and stores
nothing.

### Editing and removing an MCP server

**Edit** opens the form filled in. The name can't change there. Use **Rename** for that. Saving
restarts the server's connection with the new settings. If someone changed the server after you
opened the form, saving is refused. Use the form's link to reload the current values.

A server that failed to start, for example because its secret was missing, stays in the list with
the reason. Fix the cause and select **Restart**, or change its settings and save.

**Remove** opens a page that says what removing does. Nothing happens until you select
**Remove MCP server**. Doozers disconnects from the server and deletes its settings. The page lists
the agents whose tools or ask-first list name the server's tools. Doozers leaves those agents as
they are.

### Connections

**Connections** lists the MCP servers that ask you to sign in with your own account. A server an
admin set up is listed by its name, and one of your own as `my_<name>`. Select **Sign in** to go to
the server's sign-in page. Once you approve, the server sends you back to Doozers, and the page
shows you as signed in.

- Doozers keeps your sign-in encrypted and refreshes it as needed. You don't have to sign in again
  unless the server revokes it.
- An agent's call to the server on your behalf uses your sign-in. Someone who hasn't signed in gets
  an error in the conversation telling them to sign in, and so does a job you didn't start.
- Select **Sign out** to delete your sign-in from Doozers. To revoke Doozers' access completely,
  also remove it in your account settings on the server's website.

### Renaming an MCP server

The name is the prefix of the server's tools, and agents name those tools in their tools and
ask-first lists, so a rename changes more than the name. To rename an MCP server:

1. Open the server's page and select **Rename**.
2. Enter the **New name** and select **Show the changes**.
3. Check the list of agents. Doozers rewrites the entries in each agent's tools and ask-first lists
   that start with `<old name>__` to start with `<new name>__`.
4. Select **Rename to** `<new name>`.

Doozers disconnects from the server, rewrites the agents, and connects again under the new name. If
a step fails, it undoes the steps before it, and the page says which step failed and why. A
conversation that is already going keeps the old tool names, and its calls to them fail. Start a new
conversation to use the new names.

Doozers refuses the rename, and changes nothing, if the new name is taken, or if an agent has a glob
that matches the server's tools without starting with `<old name>__`, such as `github*`. The page
lists those globs. Rewrite them, for example to `github__*`, and try again.

You can rename any server here, including an instance of a stdio plugin. Its data stays with it.

## SSH keys

**SSH keys** in the sidebar lists your own SSH keys, with the forms to generate or upload one, a
button to copy each public key, and **Rename** and **Delete**. An admin also has **SSH keys** under
**Admin**, which lists every user's keys. [SSH keys](ssh.md) covers the page and how to add a public
key to GitHub.

## Account

**Account** in the sidebar is where you manage yourself. It has your profile, the ways you sign in,
a summary of your channel identities, and your logins.

Your profile is your display name, time zone, date and time formats, language, and locale. Agents
see all of it. [What the agent knows about you](skills-and-memory.md#what-the-agent-knows-about-you)
lists everything they see.

The display name is what Doozers shows for you, such as at the bottom of the sidebar.

The time zone sets the times agents see in your messages and when your
[scheduled jobs](#scheduled-jobs) run. Choose a name from the list, such as `America/Los_Angeles`,
or select **Use this browser's time zone**. Leave it empty to use the server's default time zone.
Doozers refuses a name it doesn't know.

### Dates and times

Every time in the web interface appears in your time zone, written in your date format and time
format. The defaults are `24 Nov 26` and `9:05 pm`. Each option in the lists shows an example.

| Date format  | Example      |
| ------------ | ------------ |
| `yyyy-mm-dd` | `2026-11-24` |
| `d mmm yy`   | `24 Nov 26`  |
| `mm/dd/yyyy` | `11/24/2026` |
| `dd/mm/yyyy` | `24/11/2026` |

| Time format | Example   |
| ----------- | --------- |
| `HH:mm`     | `21:05`   |
| `h:mm aa`   | `9:05 pm` |

A time within 24 hours of now, past or future, reads relative to now, such as `just now`,
`5 minutes ago`, `1 hour ago`, or `in 2 hours`. Any other time reads as a date and a time, such as
`24 Nov 26 9:05 pm`. The text never shows seconds.

Hover over a time to see it exactly, with seconds and your time zone's offset, such as
`2026-11-24 21:05:09 -08:00`. If your time zone is UTC, the tooltip says `UTC` instead of an offset.
Relative times stay current while a page is open.

### Language and locale

The language is the language you want replies in. The locale is the set of conventions you want for
numbers, currency, and units, such as `en-GB` for pounds and a decimal point. Both are optional and
independent: you can ask for replies in `fr` with the conventions of `en-CA`. Leave a field empty to
not set it.

Type a tag such as `fr`, `pt-BR`, or `en-US`, or pick one from the list, which shows each tag with
its English name. **Use this browser's language** and **Use this browser's locale** fill the field
with your browser's language. Doozers writes the tag in its standard capitalization (`pt-br` becomes
`pt-BR`) and refuses a tag that isn't well formed, such as `en_US` or `english`. It doesn't check
that the language exists, so `xx-YY` is accepted.

### Signing in

**Signing in** lists your [password](#passwords), your [passkeys](#passkeys), and the
[identity providers](#identity-providers) you connected an account at.

- **Set a password** or **Change your password** opens the page that sets it.
- **Add a passkey** opens the page with the two buttons. Each passkey shows when you added it and
  last used it. **Rename** opens a page to change its name, without signing in again.
- **Connect** sends you to the provider to log in, and **Connect another account** replaces the
  account you connected.
- **Remove** and **Disconnect** ask first, then remove that way to sign in.

A connection says when an admin turned its provider off, or changed the provider so that the account
no longer signs you in. Connect it again after the change.

Doozers won't remove the last way you can sign in. Add another way first, then remove the one you
don't want. A passkey counts only where [passkeys work](#passkeys), and a connection counts only
while an admin has the provider turned on. A login through a
[trusted proxy](#a-trusted-reverse-proxy) doesn't count as a way to sign in, because an admin sets
it up.

You can add or remove a way to sign in, or change your password, only after you
[sign in again](#signing-in-again), which Doozers asks for when you choose one of these. A login
that came from an invite or recovery link doesn't need to for its first 30 minutes. Renaming a
passkey doesn't need it.

### Channel identities

**Channel identities** lists your accounts on channels. **Manage identities** opens the
**Identities** page.

### Login sessions

**Login sessions** lists the browsers you are logged in on. Each shows how you signed in (an invite
or recovery link, a password, a passkey, or an identity provider), when the login started, when it
was last used, and when it ends. **this login** marks the one you are using.

Choose **End** to log a browser out, such as one you don't recognize or on a device you no longer
use. The browser's open chat pages stop updating within a few seconds. **Log out** on your own row
ends this login. Ending a login needs no confirmation.

A login through a [trusted proxy](#a-trusted-reverse-proxy) isn't kept by Doozers, so it isn't
listed.

## Identities

The **Identities** page, from **Account** in the sidebar, lists your channel identities and adds new
ones. An identity is your account on a channel, such as `whatsapp:+15551234567` or
`irc:libera.chat:account:stephen`. Doozers answers messages from your identities as you, and drops
messages from every other account.

For each identity the page shows when you added it and how: **Linked by you** with a code,
**Set by an admin**, or **Imported from doozers.toml**. It marks your default identity, which is
where Doozers sends what you didn't start, such as a scheduled job's reply or an approval it needs.
**Make default** changes it. **Remove** asks first, and then Doozers drops messages from that
account. If you remove the default, your oldest identity becomes the default. You can't remove your
web sign-in here.

### Add an identity

1. Choose the channel the account is on under **Add an identity**, such as `whatsapp`, `discord`,
   `email`, or `irc:libera.chat`, and choose **Make a code**. The list has only the channels that
   are running.
2. The page shows a message such as `/link ABCD2345`. Send it to Doozers in a direct message, from
   the account you want to add, within 10 minutes. Each channel's guide says where to send it:
   [WhatsApp](whatsapp.md#identities), [Discord](discord.md#add-your-identity),
   [email](email.md#adding-an-instance), or [IRC](irc.md#identities).
3. Doozers replies on the channel, and the identity is on the page. Messages from it are yours from
   then on.

Doozers shows the code only once, and it works once. Making another code for the same channel
replaces the first. If you lose it or it runs out of time, make a new one.

Doozers takes the identity from the message you send, so you don't type it. A channel that is not in
the list isn't running. An admin can see why on the [status page](#admin-pages).

### When a code doesn't work

The **Codes** list shows each code you made that wasn't used, as **Pending** until a time,
**Expired**, or **Cancelled**. Make a new code for an expired or cancelled one.

Doozers answers a wrong code the same way whether or not you have a code, and counts it:

- After five wrong codes from one account, Doozers says it locked `/link` for that account and then
  ignores the account's `/link` for an hour.
- A code is cancelled after 20 wrong codes from anyone while it is pending.
- A code works only for the channel you chose, and only for 10 minutes.

An account that belongs to a user already can't be linked again, to the same user or another.
Doozers says so. To move an account to another user, remove it from the first user's **Identities**
page, then link it again with the other user's code. `/link` works only in direct conversations, not
in a group, and only from a sender the channel has verified.

## Known SSH hosts

**Known SSH hosts** under **Admin** lists the SSH servers whose host keys the workspaces trust, for
each environment, with each key's type and fingerprint, when and by whom it was first recorded, and
when it was last used. **Delete** forgets a key after a confirmation, and **Add** trusts a key you
paste before any workspace connects. [SSH keys](ssh.md#known-ssh-hosts) covers what a host's first
connection does and when to delete or add a key. Only an admin can open the page.

## Workspaces

**Workspaces** in the sidebar lists the [workspaces](environments.md) your agents have, so you can
see what they use and stop or delete one. Only an admin can open it.

Each workspace shows:

- **Environment** and **Owner**: the agent and the conversation, which links to the web chat when it
  is one, and the user whose conversation it is (two users who held one IRC nickname at different
  times have workspaces of their own), or the job run.
- **Created** and **Last used**.
- **In use**: whether a running turn is using it now.
- **SSH keys**: the user whose [SSH keys](ssh.md#use-ssh-in-a-workspace) the workspace gets, or
  `none`.
- The state (running or stopped), **Disk used**, and the environment's **Description**,
  **Working directory**, and **Details**. For the [Docker environment](docker-environment.md) the
  details are the image, its digest, the container, the volume, and the limits.

The environments at the top show the free space where their workspaces live. If an environment isn't
connected or fails when the page asks it, the page names it, and what comes from it shows as
unknown. Reload the page to ask again.

**Stop** stops the workspace and keeps its files. The agent's next command starts it again and tells
the agent that it was stopped. If a turn is using the workspace, Doozers asks first, because
stopping ends the command the turn is running and its background processes.

**Delete** opens a page that says what deleting does. Press **Delete workspace** to remove the
workspace and everything in it. If a turn is using the workspace, the page says so: deleting stops
the turn's command and then deletes the workspace. The agent's next workspace call says that an
operator deleted the workspace, and the agent can create another.
