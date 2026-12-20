# Identity and routing

Every message a channel receives passes one pure decision before anything is stored: drop it, handle
it as a core command, or hand it to an agent's session ([Plan](../PLAN.md) §1.1, §3.2, §3.3,
§6.1–§6.4). Five modules of `doozers-core` implement it; the inbox and sessions code calls
`Router::classify` for every `ChannelEvent::Message`. The user-facing side is in
[Configuration](../user/configuration.md) and [Chat commands](../user/commands.md).

| Module     | Contents                                                                    |
| ---------- | --------------------------------------------------------------------------- |
| `identity` | `OWNER`, `owner()`, `validate_namespace`, `NamespaceError`                  |
| `users`    | `User`, `UserIdentity`, `UserList`, `UserDirectory`, `Users`, `UsersError`, `UserError`, `LoginUserError` |
| `commands` | `CoreCommand`, `ApprovalReply`, `Answer`, `parse`, `parse_link`, `PendingApprovals`, `NoPendingApprovals` |
| `router`   | `Router`, `ChannelSource`, `Routed`, `LinkRequest`, `Inbound`, `DropReason` |
| `links`    | `Links`, `NewLinkCode`, `LinkCodeInfo`, `CodeState`, `LinkError`, `ChannelNamespaces`, and the limits |
| `routes`   | `Route`, `RouteList`                                                        |

## The decision

```rust
let router = Router::new(registry.users(), RouteList::new(routes), agents);
let source = ChannelSource { instance, component, identity_namespace };
match router.classify(&source, &event_id, &message, &pending_approvals) {
    Inbound::Drop(reason) => { /* already logged; ack the event and forget it */ }
    Inbound::Command { to, command } => { /* /new, /stop, /env reset, or an approval reply */ }
    Inbound::Link(request) => { /* /link: answer on the channel; no session, no inbox row */ }
    Inbound::Message(to) => { /* store in the inbox for the session to.session */ }
}
```

`classify` runs these checks in order; the first failure is the `DropReason`:

1. `InvalidNamespace`: the channel's reported identity namespace fails `validate_namespace`.
2. `GroupConversation`: the conversation kind isn't `Direct`. v1 ignores groups entirely (§1.1); any
   future kind is dropped too until it's supported. This runs before the authentication check so
   unverified chatter in a group (an IRC channel line from a user without a services account) logs
   at `debug`, not `warn`.
3. `Unauthenticated`: `sender_authenticated` is false. This runs before any identity lookup, so a
   forged sender learns nothing (§3.3).
4. `/link`: a message with no attachments whose text is `/link` or `/link <word>`
   (`commands::parse_link`), from a channel other than the web chat, is `Inbound::Link` whether or
   not the sender has a user, and the checks below don't apply to it, except that a disabled user's
   is dropped (`DisabledUser`). Steps 1 to 3 have already run, so it passes only in a direct
   conversation from a sender the channel verified. See [Linking an identity](#linking-an-identity).
5. `UnknownSender`: neither `sender` nor any `sender_aliases` entry is the identity of a user, or,
   on a user's channel, an identity linked through that channel.
6. `DisabledUser`: the user the sender resolves to is `disabled`. Their messages, commands included,
   are dropped until an admin enables them again.
7. `NotChannelOwner`: the channel instance is a user's ([A user's channel](#a-users-channel)) and
   the sender resolves to another user. This is the drop for a channel that serves one person, so
   the message gets no answer, and unlike `UnknownSender` it is logged with the owner.
8. `UnknownAgent`: a web chat started with a chosen agent names one that isn't configured (see
   [Routing](#routing)).
9. `NoRoute`: no route matches.
10. `NotYourAgent`: the agent, chosen or routed, is a user agent of another user
    ([User agents](#user-agents)).
11. `DisabledAgent`: the agent, chosen or routed, is `disabled`. The web chat refuses a post to it
    first, so this drop is for the other channels and for messages queued before an admin disabled
    the agent.

A message that passes is `Routed { session: SessionKey { agent, channel, conversation }, user }`,
where `user` is the id of the user the sender resolved to: the turn's requester. If it has no
attachments and `commands::parse` recognizes its text, it's `Inbound::Command`; otherwise
`Inbound::Message`.

The router reads no sessions, so one more check follows it: a conversation is held by one user at a
time. The [session pump](sessions.md#the-inbound-pipeline) drops a routed message or command when a
session of its channel instance and conversation belongs to another user: for good on the web, and
only while the session is open on a channel whose conversation ids can change hands, like an IRC
nickname. The session key has no user, and without that check a second user in the conversation
would run in the first one's session.

Core commands are recognized after routing, not before it: `/new`, `/stop`, `/env reset`, and
approvals all act on a session, and the session key includes the routed agent. They still never
reach the agent (§3.2). A command in a conversation no route matches is dropped like any other
message.

### Logging

`classify` logs every drop with the instance, the event id, and the reason, never the text. A
`LinkRequest` prints without its code. Levels: `warn` for an invalid namespace and for
unauthenticated senders (a misbehaving channel or a forgery attempt), `info` for unknown senders
(with `<namespace>:<sender>` and the alias count, so the operator can see the identity the channel
reported), for disabled users, and for unrouted conversations and chats with an unknown agent (with
the conversation id), and `debug` for group conversations, which an IRC channel can produce on every
line.

## Users

A user is a row of the `users` table with their identities in `user_identities`
(`Docs/technical/storage.md`): an opaque id, a username, a display name, a role (`admin` or
`member`), a state (`active` or `disabled`), a time zone, a default identity, and the identities
that act as the user, each with when and how it was verified. `users::User` is that row in memory.
Everything keyed by user uses the id: `Routed::user` (the turn's requester), session rows, inbox and
usage rows, per-user files (`users/<id>/USER.md`), and the owner of a user's memories (below).

The user v1 began with, the owner, has the id `identity::OWNER`, `"owner"`, and `identity::owner()`
returns it as a `UserId`. The import (below) gives that id to the user `[owner]` described, so
nothing keyed by it is rewritten. The id marks data, not privilege: no check compares a user to it
(config jobs, which run as the user `owner` until runtime jobs replace them, are the one place that
still keys on it). A second user can be created through `Users::create`, but nothing in the product
does yet. Routes have no `user` key.

### Roles

A user is an `admin` or a `member`. All admins are equal; members use every agent. One test decides
privilege, `User::is_admin`: the role is `admin` **and** the state is `active`. It is read from the
current snapshot (`UserDirectory::is_admin(id)`, `UserList::is_admin(id)`), never cached past a
request or a call, so a demotion or a disabling applies to the next one. A user the list doesn't
know is no admin. What it admits:

| Where                                                    | How it asks                                               |
| -------------------------------------------------------- | --------------------------------------------------------- |
| Web admin pages and their buttons (`may_administer`)     | `WebUser::role`, set when the request is authenticated    |
| Admin calls of `SshKeys` (`all_keys`, `any_key`, `delete_any`) | `SshKeys::may_administer`, over the shared `UserList` |
| Shared-memory writes in a tool call (`memory::viewer`)   | `UserDirectory::is_admin(requester)`, or the requester owns the user agent |
| Shared-memory writes shown in the prompt (`memory::prompt_viewer`) | the same, for the session's user                |
| Shared-memory writes, group memories, and the *shared* box on the memory page | `WebUser::role`; the shared writes also for the owner of a user agent |

What is not a role check: the web chat's agent picker lists the agents the user can use, the global
ones and their own, `GET /blobs/<sha256>` follows who owns a message that refers to the blob (an
admin has no wider access), and every other per-user page and operation belongs to the user who owns
the object, whatever their role ([Whose data is whose](web-channel.md#whose-data-is-whose)). A
config job runs as the user `owner` and, with no requester, writes shared memories; the web jobs
page shows config jobs to that user, since they are that user's data; approvals go to the turn's
requester (the delivery user for a job), and no role changes that.

The last active admin can't be removed, disabled, or demoted; see
[the last active admin](#stored-users).

### Stored users

`users::Users` (one per core, `Runtime::users`) owns the users and keeps the snapshot the router
reads:

- **Liveness.** `Registry::users()` is the `UserList` the router, the web login, and the lookups
  below share, in the `RouteList` pattern: a snapshot (`UserDirectory`) that every successful change
  replaces as a whole, so the next message is resolved against the new users and nothing restarts.
  `classify` stays synchronous and off the database, including for messages it drops. One async lock
  spans read, validate, write, and replace, so concurrent changes serialize and the snapshot always
  equals what is stored. Only this process changes the tables. `UserList::subscribe` wakes a
  receiver after a replacement (several close together may wake it once, so it reads the users
  again), which is how the scheduler learns that a user was enabled.
- **Operations.** `create(user, identities, now)`, `set_state(id, state, now)`,
  `set_role(id, role, now)`, `set_profile(id, display_name, timezone, now)`,
  `set_details(id, username, display_name, timezone, now)`, `remove(id)`,
  `add_identity(id, namespace, native_id, verification, now)`, `remove_identity(id, identity, now)`,
  `set_default_identity(id, identity, now)`, `set_proxy_identity(id, native_id, now)`,
  `redeem_link_code(namespace, native_id, code, now, max_attempts)`, and
  `login_user(requested, now)`. A username is 1 to 64 letters, digits, `.`, `_`, and `-`; the store
  compares it ignoring ASCII case. An identity belongs to one user (`IdentityTaken`). `set_profile`
  is how a user changes their own display name and time zone; it checks both as `create` does (a
  time zone as one in `doozers.toml`) before it writes. `set_details` is what an admin does on a
  user's page: it changes the username, display name, and time zone together, checking the username
  as `create` does. It refuses another user's username in any case and allows the user's own in
  another case. The id never changes, so nothing else follows a new username. `User::proxy_identity`
  reads the identity a trusted proxy logs the user in as from their identities.
- **The last active admin.** `set_state` to `disabled`, `set_role` to `member`, and `remove` refuse
  (`LastAdmin`) when the user is the only active admin; a disabled admin doesn't count as one to
  keep. The store makes the check inside the write transaction of the change (`user_set_state`,
  `user_set_role`, `user_delete`), so the check and the change can't be split by another one, and
  the users lock above serializes the callers besides. `remove` deletes the account and its
  identities and nothing else; [forgetting a user](storage.md#forgetting-a-user) deletes the rest of
  their data first and calls it last.
- **Import.** `doozers.toml`'s `[owner]` stays in `Config::legacy_owner`, as written. `Users::open`
  runs at `Runtime::start`: if the database hasn't recorded the import (`users_imported`), it
  validates `[owner]` as `doozers.toml` always did (at least one identity, no identity written
  twice, a `default` that is one of them and required when there are several, a known `timezone`),
  except that identities differing only in the case of an email domain, which the old exact
  comparison accepted as two, are one: the first is kept and a `warn` names the others. It creates
  the user `owner` (username `owner`, display name `Owner`, role `admin`) with its identities stored
  as `imported`, its default identity and its time zone, and records the import, all or nothing. An
  invalid `[owner]` fails startup with `<path to doozers.toml>: owner.<key>: <reason>`. A config
  with no `[owner]` still records the import, so a fresh install's first admin, made by
  `login_user`, is never followed by an import. So does an import that finds users stored already.
  After that `[owner]` is never read: not when it changes, not when it has become invalid, not when
  every user is gone. While the file still has `[owner]`, startup logs `info` on the importing start
  and `warn` on every later one, saying it is ignored and to remove it.
- **The first admin.** `login_user(None, now)` is `doozers admin login-link` with no `--user`. With
  no users it creates the first admin, with the id `owner` (the user config jobs run as, so a fresh
  install and an imported one agree until runtime jobs replace them), the username `admin`, and the
  identity `web:owner`, and returns it. With exactly one user it is that user, so an install that
  has only its owner keeps working with no arguments. With several it asks for one (`NeedUser`,
  whose message lists their ids and usernames). The admin service reports the user it chose, and the
  CLI prints the id and username with the link. `login_user(Some(id), now)` requires an active user.
  The admin service calls it, then `create_invite`, only if the web channel is running, so a daemon
  that can't make a link makes no user.
- **Invites and recovery links.** `create_invite(user, kind, created_by, now)` stores a one-time
  link for an active user (`InviteKind::Invite` or `Recovery`, valid `INVITE_TTL`, 72 hours) and
  returns its token and expiry ([web channel](web-channel.md#invite-and-recovery-links)). It gives
  the user the identity `web:<id>`, verified as `admin`, if they lack it: a web sign-in sends as
  `web:<id>`, so without it the router would drop their messages. If another user has `web:<id>` it
  refuses (`WebIdentityTaken`). It takes nothing away from the user.
- **Proxy identity.** `set_proxy_identity(id, Some(native_id), now)` is what an admin does on a
  user's page for a trusted proxy ([web channel](web-channel.md#the-trusted-proxy-listener)): the
  user's identity `web:<native_id>`, verified as `admin`, with no link code, because the proxy is
  the admin's own infrastructure. It replaces the user's other `web` identities except `web:<id>`,
  the one a link sign-in acts as, in one store transaction (`user_proxy_identity_set`), so a refused
  identity (another user's, or `web:<id>` itself) leaves the one the user had. `None` clears it.
- **Time zone and default identity.** `agent_loop::history::message_timezone(users, user, core)` is
  the user's time zone, else `core.timezone` of `doozers.toml`, else the system's; a config job has
  no user and runs as `owner`. Jobs and proactive messages go to the user's default identity
  (`OutboxItem::to_user`); a user without one gets none. The user's first identity is the default,
  and `set_default_identity` changes it to another of theirs.

### Identity in memory

Memory ([Skills and Memory](skills-and-memory.md#memory)) uses identity in three ways, all in
`doozers_core::memory`:

- **A user's memories belong to the internal user id**, not to a channel identity. They follow the
  user's direct and job sessions with the agent on every channel, as `memory_search`'s scope does.
- **Shared memories are written by admins, and by the owner of a user agent.** `memory::viewer`
  gives a tool call `can_write_shared` when the turn's requester is an active admin
  (`UserDirectory::is_admin`) or the owner of the agent (`AgentConfig::owner`), in any session type,
  and a config job (no requester) too; a runtime job runs as its creator and has that creator's
  right. Only the owner takes turns with a user agent, so nobody else's prompt can hold a shared
  memory the owner didn't write. Shared memories reach every prompt of a global agent, including the
  tool-enabled DMs of admins, so a member or a group must not be able to plant one there. The store
  checks the flag again in its write transaction, so a tool can't skip it; it trusts the flag,
  because the memory database knows no users, and the core decides it from the role and the agent's
  owner at the time of the call.
- **A group's private scope is keyed by channel instance and conversation**
  (`MemoryOwner::Group { instance, conversation }`), taken from the session, not from whoever
  speaks: every participant shares it, and none of their own memories is in it. The conversation id
  alone isn't enough, since the same id can exist on two instances. The instance part is the
  instance's id in the memory database, so renaming the instance in the web UI rewrites nothing
  ([Instance rename](instance-rename.md)). v1 drops group messages at `classify` (above), so no
  group session exists yet.

## Linking an identity

A user adds a channel identity to their own account by proving they control it: the web page makes a
code, and the user sends `/link <code>` from the identity (§3.2). `links::Links`, one per core
(`Runtime::links`), does it, over `Users` and the `user_link_codes` table
([storage](storage.md#user-link-codes)).

### The flow

1. `Links::start(user, namespace)` makes a code for a signed-in, active user and returns it, the one
   time it is known. The namespace must be one a running channel reports (below), and not the web
   chat's. The code replaces the user's earlier code for that namespace, and expired codes older
   than a day are pruned.
2. The user sends `/link <code>` from the account to add. [`classify`](#the-decision) returns
   `Inbound::Link(LinkRequest)`: the channel's namespace, the sender's native id, the conversation,
   the code as typed, whether the sender is a user's identity already (`linked`, on a user's channel
   meaning the owner's), and the channel if it is a user's own (`channel`). It is the only message
   that passes without a user, and only after the namespace, conversation, and authentication
   checks, so a group message, a sender the channel didn't verify, and an invalid namespace are
   dropped as they are for any message.
3. The [session pump](sessions.md#the-inbound-pipeline) calls `Linker::link` (implemented by
   `Links`), acks the event, and sends the answer in the conversation. The message is never stored:
   an inbox row would keep a code that works until it is used, and it would make a session for
   nobody. No session is made for the sender, and the message never reaches an agent. The event is
   acked after the call, so a database failure leaves it for the channel to resend; a redelivery
   after a link finds a sender that has a user and is answered as one.
4. `Links::link` calls `Users::redeem_link_code`, which takes the users lock, runs
   `user_link_code_redeem` (one store transaction that adds the identity, verified as `link`, and
   deletes the code), and replaces the router's snapshot, so the next message from the identity is
   the user's. The first identity of a user becomes their default identity. A request that carries a
   channel is scoped to it, as [below](#links-through-a-users-channel) says.

### Links through a user's channel

The owner of a user's channel decides who it says a sender is: they pick the IRC server and network,
or the mailbox and the `authserv_id`, so a message they plant can carry any sender. An identity
linked through such a channel therefore can't be one of the owner's identities, which every channel
trusts. It counts on that channel only.

- `LinkRequest::channel` is the channel, and `user_link_code_redeem` stores the identity in
  `user_channel_identities` ([Storage](storage.md#user-link-codes)) with the channel's instance id.
  Only the owner's code works there.
- `UserDirectory` holds them in a map by channel name. `resolve_on_channel` reads that map first,
  then the shared identities, so the owner can chat on a network only they use. `resolve`,
  `has_identity`, the web login, the outbox, and the identities page never see them.
- A message from someone else's identity on a global channel doesn't reach the owner's agents,
  whoever linked it where. The router only reads a channel's links for messages through that
  channel.
- `ChannelHost` reads the users again whenever a channel starts, since a rename changes the key.
  Removing a channel deletes its links in the same store transaction, and then the host reads the
  users again. Forgetting or removing a user deletes theirs.
- The owner sees the links of a channel on its page and revokes one there
  ([Web channel](web-channel.md#user-channel-pages)): `Users::remove_channel_link` deletes the row
  and replaces the snapshot. Nothing else lists them, and an admin has no page for a user's channel.
- Such a link adds no way to reach the user outside its channel. A job's reply goes to the
  conversation it was scheduled in, otherwise to the user's default identity, which is always a
  shared one. Proactive messages go to the default identity.

### The code and its limits

A code is 8 characters of the RFC 4648 base32 alphabet (40 bits) from the OS random number
generator, typed in either case. The numbers are constants of `links`:

| Constant            | Value      | What it limits                                                     |
| ------------------- | ---------- | ------------------------------------------------------------------ |
| `CODE_TTL`          | 10 minutes | How long a code works                                              |
| `SENDER_ATTEMPTS`   | 5          | Wrong codes one sender may send per window before it is locked out |
| `SENDER_WINDOW`     | 1 hour     | How long a sender's wrong codes are counted, from the first        |
| `LOCKOUT`           | 1 hour     | How long a sender that used up its tries is locked out             |
| `CODE_ATTEMPTS`     | 20         | Wrong codes, from anyone, a pending code survives                  |
| `EXPIRED_KEPT`      | 1 day      | How long an expired code stays listed on the page                  |

PLAN §3.2 says 5 wrong attempts "from a sender, or against a code" invalidate the code and lock the
sender out. The two limits differ here. A wrong code can't be attributed to a code (the store only
sees hashes, and a wrong code matches none), so each wrong code counts against every pending code of
the sender's namespace. With 5 for codes, any stranger could cancel everyone's pending codes with
five messages, so a code survives 20: guessing 40 bits is out of reach at 20 tries in the code's 10
minutes (about 2^-35), and cancelling the codes takes four identities. The sender's limit is the
plan's 5 and is kept in memory (`SenderLimits`, at most 10,000 senders, never evicting a lock, and
treating a sender it has no room for as locked while every entry is a lock, so a restart forgets
it). The code's count is in the table, so a restart doesn't.

A sender that wrote through a user's own channel is counted in a second table of the same kind,
keyed by the channel and the sender (`<owner>:<name>|<namespace>:<sender>`). The owner decides who
such a channel says the sender is, so five wrong codes sent through it could otherwise lock a real
account out of `/link` on every channel, fill the shared table, or clear a shared count when the
link through the channel succeeds. Filling the second table locks only senders on users' channels.

The answer to a wrong code is one text for every failure: no code pending, a wrong code, an expired
or cancelled one, one for another namespace, a malformed code, and a sender or code that was refused
for a reason the sender can't act on. It says how many tries the sender has left. The try that locks
the sender out says so. While the lock holds, `/link` from the sender is dropped with no answer
(logged at `info`), so a locked sender can't make Doozers send messages. A success clears the
sender's count.

### A sender who has a user already

`/link` from an identity that is a user's already, whoever's, is refused with an answer that says so
(`LinkRequest::linked`), counts nothing, and doesn't look at the code. This includes a sender whose
alias is a user's identity. So a code never moves an identity from one user to another. To link an
identity to another user, the first user removes it on the web page (`Links::remove_identity`), and
then it is unlinked. If the identity was taken between the router's look and the redeem, the answer
is the generic failure and the code stays.

The web chat is left out: its senders are logged in, and `web` identities aren't linked from a
channel. `/link` in a web chat is an ordinary message, and `Links::start` refuses the `web`
namespace. A user can't remove their `web` identities on the page either (`Links::remove_identity`):
`web:<id>` is how they sign in, and an admin sets the identity of a trusted proxy.

### Namespaces that exist

`Links::start` refuses a namespace that no registered channel reports
(`LinkError::UnknownNamespace`, which carries the namespaces that exist and renders them as a hint),
so a mistake like `discord:discord`, the instance name written twice, can't be made into an
identity. `ChannelNamespaces` says which exist; the registry's is every registered channel's
`identity_namespace`, so a plugin that isn't up has none, and the web page offers only these.

## Identity namespaces

A channel reports its namespace in `ChannelInfo::identity_namespace` (§3.2).
`validate_namespace(component, namespace)` accepts it only if it is the component name itself
(`web`, `whatsapp`) or starts with `<component>:` (`irc:libera.chat` from `doozers-channel-irc`).
The match is on whole segments, so component `irc` can't claim `ircx`, and case-sensitive, so it
can't claim `IRC` either. Every `:`-separated segment must be non-empty, without whitespace or
control characters.

Channel registration (plugin host and the built-in web channel) calls `validate_namespace` once and
refuses a channel that fails. `classify` repeats the check per event (a few byte comparisons) so the
decision is complete on its own.

## Matching identities

An identity is `<namespace>:<native id>` (§3.2). `UserDirectory::resolve(namespace, id)` joins the
two and looks the string up in an index of every user's identities, built when the directory is
made. Because a namespace may contain `:`, this is exactly a comparison of the joined strings; it
never splits an identity on its own. `resolve_sender` tries the message's `sender` and then each
alias in order, and the first that is anyone's identity names the user.

Comparison is exact and case-sensitive, with one exception: in the `email` namespace (first segment
`email`), the domain after the last `@` is compared ASCII case-insensitively, as DNS names are. The
local part stays case-sensitive: RFC 5321 lets a mail server treat it so, and folding it could match
a different mailbox. This fails closed: a user whose mail arrives as `Me@…` has that spelling. Other
namespaces rely on the channel to report a stable form (the IRC services account name, the WhatsApp
number in E.164); the identity is written the way the channel reports it, which the `info` log of an
unknown sender shows.

The store splits an imported identity at its first `:`, since `[owner]` can't say where a namespace
such as `irc:libera.chat` ends: lookups never depend on the split.

The index holds each identity in its canonical form, `doozers_store::canonical_identity`: the joined
identity with the domain of an `email` identity lowercased. The store keeps identities in that form
too, so one sender can't belong to two users by differing in the case of an email domain, and a
lookup builds the same key, so the comparison above is one hash lookup per sender or alias.

## Routing

`Router::route(instance, conversation)` returns the agent of the first route whose every set key
matches: `channel` (the instance name), `kind`, and `conversation` (the id exactly as the channel
reports it). A route with no keys besides `agent` matches everything. The router holds a `RouteList`
(`routes.rs`), a shared, atomically replaced snapshot of the ordered routes, and reads it once per
message, so a change applies to the next message and nothing restarts.

A stored route refers to its channel instance by id, so renaming a channel rewrites no route. The
snapshot names each route's channel by its current name, so `ChannelHost` calls `Routes::reload`
whenever an instance starts or is disabled, which includes every rename, and the router matches the
new name from the next message on.

### A user's channel

A channel instance that a user owns is called `<owner>:<name>` wherever the running core and the
rows that name an instance use a name: the session key, the inbox and outbox, the routes, the log,
and the plugin's `Configure` label (`InstanceName::owned`). A name never contains `:`, so no global
channel has that name, and a user's `libera` and the global `libera` have sessions and routes of
their own. `InstanceName::owner()` reads the owner back, which is how the router, the routes, and
the outbox tell a user's channel from a global one, and the store finds the instance's id from the
qualified name ([Storage](storage.md#instances)).

- **Identities.** The router resolves a sender on a user's channel through the identities linked
  through that channel first ([Links through a user's channel](#links-through-a-users-channel)), and
  then through everyone's, as on a global channel. It drops a message whose sender resolves to a
  user other than the owner (`NotChannelOwner`), and a sender with no user is `UnknownSender` as
  everywhere. A user's channel has no pairing and ignores the `unknown_senders` setting. `/link` is
  checked before the sender is resolved, so it works for a sender with no user, and the code decides
  whose identity is linked.
- **Routes.** `Route::matches` makes a route with no `channel` match global channels only, so a
  global route never serves a user's channel. A user's channel has the routes that name it, which
  its owner makes ([below](#stored-routes)). No route is shared: the owner's agents and global
  agents are all a user's channel can reach, because only the owner's messages get past the check
  above and a route may only name an agent the owner can use.
- **Outgoing.** The outbox sends to an identity through the global channels and the channels of the
  user the message is for, never through another user's. A reply into a conversation goes through
  the channel the conversation is on.
- **Disabled and removed users.** A disabled owner's channels don't connect
  ([Instances](instances.md#channel-instances)), and removing the user removes the channels with
  their routes ([Storage](storage.md#forgetting-a-user)).

### Stored routes

The routes are the `routes` table (`Docs/technical/storage.md`), not config. `routes::Routes` (one
per core, `Runtime::routes`) owns them:

- **Liveness.** `Routes::list()` is the `RouteList` the router holds. Every successful change
  reloads the stored list and replaces the snapshot. A snapshot, instead of a database read per
  message, keeps `classify` synchronous and off the database, including for messages it drops. One
  async lock spans read, validate (including that the agent exists, checked under the lock), write,
  and replace, so concurrent changes serialize and the snapshot always equals what is stored. Only
  this process writes the table. `hold_unrouted(agent)` takes the same lock for the caller if no
  route of the global channels names the agent, which is how removing an agent in the web UI keeps a
  route from being made for it in between ([Web Channel](web-channel.md#removing)). A route on a
  user's channel never holds an agent: it belongs to its owner, an admin has no page for it, and
  removing the agent leaves it flagged ("There is no agent ...") on the owner's routes page, as a
  stored route to an agent that is gone always is. `channel_routes_naming(agent)` lists them for the
  confirmation page.
- **Operations.** `add(spec, before)`, `update(id, spec)`, `remove(id)`, `move_route(id, up)`, and
  `view()` (every route of the global channels with what is wrong with it now). Routes have stable
  ids, so a stale page can't act on another route (`RouteError::NotFound`). `Routes::of(instance)`
  has the same operations over the routes of one user's channel: each works on the routes that name
  that channel and no others, so the admin's operations and a user's never see each other's routes,
  a route id of the other list is `NotFound`, and positions, reachability, and the order a move
  takes are among the routes of the list. In the whole stored list the two kinds are interleaved by
  when they were added.
- **Validation**, like config: `RouteSpec` is text (blank is any), checked against the running
  configuration (`LiveConfig`): the channel instance and the agent exist and the agent is global (a
  route is global, so it may name only a global agent), the kind is `direct` or `group`, the
  conversation has no control characters and is at most 512 bytes, the agent is required. A route
  that no earlier route hides is required too: `Unreachable` if earlier routes match everything it
  does (one route, or for a route with no kind, one covering direct and one covering group
  conversations), `Duplicate` if one matches exactly the same, `Hides` if the change would leave a
  later route unusable (naming the other earlier route when the changed one hides it together with
  another). Hiding is judged against the list before the change, so a route that was already
  unreachable (one imported from `doozers.toml`, which never checked this) doesn't block unrelated
  changes; `view()` flags it, as it flags a route whose channel instance or agent is no longer
  configured, and `Routes::open` logs both at startup. Refusing is a deliberate choice over a
  warning: a route that can't match is almost always a mistake, and reordering keeps every step
  valid.
- **Import.** `doozers.toml`'s `[[routes]]` stay in `Config::legacy_routes`, as written and
  unvalidated. `Routes::open` runs at `Runtime::start`: if the database hasn't recorded the import
  (`routes_imported`), it validates each rule like a route made in the web UI (shadowed routes are
  kept as written, but an empty or blank `channel`, `kind`, or `conversation` is an error, as it was
  in config), stores them in file order, and records the import, all or nothing; an invalid rule
  fails startup with `doozers.toml: routes[<i>].<key>: <reason>`. A config with no `[[routes]]`
  still records the import, and so does an import that finds routes stored already. After that the
  rules are never read: not when the file changes, not when the owner has deleted every route (the
  record, not an empty table, says it ran), not when they have become invalid. While the file still
  has `[[routes]]`, startup logs `info` on the importing start and `warn` on every later one, saying
  they're ignored and to remove them. `doozers status` doesn't report it: its response has no field
  for a warning (`config_error` is for reload errors), and a new proto field wasn't worth it for a
  line already in the log and on the routes page.

A web chat can be started with a chosen agent (an agent's Chat button, or the picker of a chat with
no message yet). Its chat id, which is the conversation id, is then `<agent>.<32 hex digits>`
instead of 32 hex digits (`channels::chat_ids`: `new_agent_chat_id`, `chat_agent`). For an event
from the `web` component with such an id, `classify` takes that agent ahead of every route, if
`agents` (an `AgentPolicies`, in the daemon the running `LiveConfig`) has it; otherwise the message
is dropped as `UnknownAgent`, never sent to a routed agent instead. The rule is only for the web
component: on any other channel such an id is an ordinary conversation id. Because `agents` is the
running configuration, an agent created in the web UI is reachable at once, with no route for it.
Only a user whose identity matches gets past the sender check, and the web pages offer only the
agents the user may use ([User agents](#user-agents)).

### User agents

An agent with an `owner` in `agent.toml` is a user agent (`AgentConfig::owner`); one without is
global. `AgentConfig::usable_by(user)` is the one rule for who may use it: a global agent, every
user, and a user agent only its owner. Nothing else grants it, and an admin is a user like any other
here, so an admin can't chat with another user's agent.

Three places apply the rule, each against the running configuration, so an owner change applies to
the next message, turn, or page:

- **The router** carries the owner in `AgentPolicy`, which `AgentPolicies` gives it for the agent a
  message is going to, and drops a message from any other user as `NotYourAgent`, with an `info`
  line. That covers a web chat started with someone else's agent, and a route that names a user
  agent, which validation refuses but a stored list may have after an owner change by hand.
- **The agent loop** fails a turn whose requester can't use the agent (`TurnError::NotYourAgent`).
  The router keeps this from happening; it is for a session that was open when the owner changed. A
  turn with no requester, a config job, isn't checked: a user agent has no config jobs (`[[jobs]]`
  fail to load).
- **The web pages** offer a user only the agents they can use (`agent_choices`): the chat picker,
  starting and opening a chat, and the scheduled-jobs form. The agent pages show an agent to its
  owner alone, plus every agent to admins as a list to manage
  ([Web channel](web-channel.md#agent-pages)). The scheduler skips a runtime job whose creator can't
  use its agent.

#### Disabled agents

`disabled = true` in `agent.toml` (`AgentConfig::disabled`) is an admin's switch, set with the
Disabled box of the admin edit form. It keeps the agent but takes it out of use, in the same places
as the owner rule:

- **The router** drops a message for it, from a web chat or a route, as `DisabledAgent`, with an
  `info` line saying so. The reason is logged, not sent to the user.
- **The agent loop** fails any turn for it, a job's included, with "agent `x` is disabled by an
  admin" (`TurnError::Disabled`), which the failure notice shows.
- **The scheduler** starts no config job for it and stops the ones running (`reconcile_config_jobs`
  follows `LiveConfig`), and skips the runtime jobs that come due. A reminder that runs once waits,
  as it does for a creator who isn't active ([Scheduler](scheduler.md)); the edit that enables the
  agent tells the scheduler (`JobChanges`), which starts the read of the runtime jobs.
- **The web pages** leave it out of the chat picker, the new-chat route, and the scheduled-jobs form
  (`agent_choices`), and hide the Chat buttons. A chat that exists still opens, so its history can
  be read. The agent's pages stay, with a notice.

A user's own edit of an agent carries the agent's `disabled` unchanged: the owner can't enable it.

## Core commands

`commands::parse(text, is_pending)` recognizes a command only when it is the whole message, after
trimming whitespace, with words compared ASCII case-insensitively (phones capitalize):

| Text                                       | Result                                         |
| ------------------------------------------ | ---------------------------------------------- |
| `/new`                                     | `CoreCommand::New`                             |
| `/stop`                                    | `CoreCommand::Stop`                            |
| `/env reset`                               | `CoreCommand::EnvReset`                        |
| `yes`, `yes!`, `no`                        | `Approval { answer: Yes/YesForSession/No, code: None }`, if any approval is pending |
| `yes 4821`, `yes! 4821`, `no 4821`         | `Approval { code: Some("4821") }`, if that code is pending |

Anything else is ordinary text, including `/new please`, `/new@doozers`, `/env`, `/env reset now`,
unknown `/words`, `yes please`, and a `yes`/`no` the lookup doesn't claim. Codes are a single token
of ASCII letters and digits, passed to the lookup as typed. A message with attachments is never a
command, so an attachment can't be silently lost.

Whether `yes` is an approval reply depends on state the approvals code owns, so it's an input: the
`PendingApprovals` trait, `is_pending(to: &Routed, code: Option<&str>) -> bool`. It's implemented
for closures of that shape, by `NoPendingApprovals`, and (through `sessions::Approvals`) by
`approvals::ApprovalBoard`, which claims every reply while an approval waits for `to.user` in
`to.session`, and a reply naming one of theirs that closed recently ([Approvals](approvals.md)).
With nothing pending, `yes` and `no` are ordinary messages, so they can answer the agent's own
questions.

`/link` is the exception to "after routing": `commands::parse_link(text)` takes `/link` and at most
one more word, the code, and the router asks it before it resolves the sender, because the sender
may have no user ([Linking an identity](#linking-an-identity)). It isn't a `CoreCommand`: it acts on
no session.

The commands' effects belong to the inbox and sessions code (`/new`, `/env reset`), turn control
(`/stop`), and approvals (replies); [Sessions and turns](sessions.md) records each command's event
id as a dedupe key before acting on it, so a redelivered command acts once.
