# Address policy

Instances that users create make the core open connections: to a remote MCP server, to an
OpenAI-compatible provider's `base_url`, and to the OAuth endpoints an MCP server publishes. Without
a limit, a user could aim those at loopback services, the LAN, or a cloud metadata endpoint, and
read the answers or the errors. That is server-side request forgery from the core. `net::address`
and `net::policy` hold the limit, and each kind of instance calls into it. The user documentation
for the setting is [Configuration](../user/configuration.md#user_networks).

## Who is limited

- **Global instances**, which admins create, are unrestricted: `AddressPolicy::unrestricted()`.
  Admins often run Ollama or an MCP server on the same host or LAN. Launched plugins have their
  sandbox grants, and remote plugins connect from their own host, so neither goes through the
  policy.
- **User instances** get `AddressPolicy::user(networks)`, from
  `CoreConfig::addresses_for(Some(owner))`. It allows public addresses and the addresses in
  `networks` (`[core] user_networks`, a list of `net::Cidr`), over HTTPS.
- **Plugin instances**, of a channel, an environment, or a provider, are outside the policy whoever
  owns them. A plugin makes its own connections from its own process, and the core can't see or
  restrict them. A launched plugin is limited by its sandbox grants, and a remote plugin by its
  host. A user who owns an instance of a provider or channel plugin that an admin defined can aim it
  at internal addresses, within what the plugin allows. Users' plugin instances stay open to that
  until
  [#243 Users' channel plugins can reach internal addresses](https://github.com/jennings/doozers/issues/243)
  is fixed.

The policy is a value that the code creating a client holds, and it has no default: every
constructor that makes a connection takes it, so a caller that passes the wrong one does so in plain
sight. An instance's owner decides which policy its connections get.

## Which addresses are public

`AddressKind::of(addr)` classes an address. Only `Public` is allowed by the user policy.

| Kind          | IPv4                                                                    | IPv6                                |
| ------------- | ----------------------------------------------------------------------- | ----------------------------------- |
| `Loopback`    | `127.0.0.0/8`                                                           | `::1`                               |
| `Private`     | `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10` (CGNAT) | `fc00::/7`, `fec0::/10`             |
| `LinkLocal`   | `169.254.0.0/16`, which holds the cloud metadata address                | `fe80::/10`                         |
| `Unspecified` | `0.0.0.0`                                                               | `::`                                |
| `Broadcast`   | `255.255.255.255`                                                       |                                     |
| `Multicast`   | `224.0.0.0/4`                                                           | `ff00::/8`                          |
| `Reserved`    | `0.0.0.0/8`, `240.0.0.0/4`, `192.0.0.0/24`, `192.88.99.0/24`, documentation and benchmarking ranges | everything outside `2000::/3`, `2001::/32` (Teredo), `2001:db8::/32`, `3fff::/20` |

An IPv6 address that carries an IPv4 address is classed by the IPv4 address: IPv4-mapped
(`::ffff:a.b.c.d`), NAT64 (`64:ff9b::/96`), IPv4-compatible (`::a.b.c.d`), and 6to4 (`2002::/16`).
Otherwise `::ffff:169.254.169.254` would reach the metadata endpoint.

`AddressPolicy::allows(addr)` is true for a public address, and for any other address that is in
`user_networks`, or carries an IPv4 address that is. The admin's list wins over the kinds: listing
`169.254.0.0/16` allows the metadata address. `[core] user_networks` is parsed into
`CoreConfig::user_networks`, and each entry that isn't a CIDR range (or an address, which is a range
of one) is a `ConfigError` at `core.user_networks[<index>]`. Host bits are cleared, so `10.1.2.3/8`
is `10.0.0.0/8`.

## Where it's enforced

No single check carries the rule, because each one misses a way in:

- **`check_url(&Url)`** is synchronous. A user instance must use `https`, which `insecure` on a user
  instance can't change. A host that is an IP address (the `url` crate has already turned
  `http://2130706433/` and `http://0x7f.1/` into `127.0.0.1`) or `localhost` or a name under it must
  be allowed. Other names pass, to be checked when they resolve.
- **`check_saved(&Url)`** is `check_url` and then a lookup of the host name, for the save-time
  check. It refuses a name only when it resolves, and every address it resolves to is refused. A
  name that doesn't resolve is saved, and the connection reports that. A lookup that takes more than
  10 seconds is skipped. Resolution at save time is advice for the user; it can't be the check,
  since a name's addresses can change afterwards.
- **`resolver()`** is a `reqwest::dns::Resolve` that resolves with the system resolver and drops
  every address that isn't allowed. It runs on every connection, so a name that resolved to a public
  address when the instance was saved, and to a private one later (DNS rebinding), is refused when
  it connects. If some of the addresses are allowed, the connection uses only those. `reqwest`
  doesn't call the resolver for a URL whose host is an IP address, which is why `check_url` exists.
- **`redirect_policy(max)`** follows at most `max` redirects and applies `check_url` to each target,
  so a server can't redirect the core to a loopback address, or down to `http://`.
- **`apply(builder)`** sets the resolver, `https_only(true)`, and `no_proxy()` on a client builder.
  A proxy resolves names itself, where the core can't see the address, so user instances ignore the
  proxy variables. `net::tls_client_builder_for(&policy)` is the core's client builder with `apply`
  already done. The core's clients don't follow redirects at all (`tls_client_builder`), so a caller
  that sets `redirect_policy` chooses to.

## Where instances use it

There is no default policy. Code that builds a connection takes an `AddressPolicy`, and each caller
writes `AddressPolicy::unrestricted()` for an instance an admin created or gets the policy from the
instance's owner with `CoreConfig::addresses_for(owner)`: `None` is unrestricted, and an owner is
the user policy.

- **Remote MCP servers.** `mcp::HttpServer::new(url, addresses)`, and
  `ToolsetLauncher::connect(instance, addresses)` for the servers of toolset instances.
  `McpToolset::connect_http` and `connect_http_oauth` call `check_saved` first
  ([MCP client](mcp.md#streamable-http)).
- **OpenAI-compatible and Anthropic providers.** `AnthropicProvider::new` and `OpenAiProvider::new`
  take the policy, and `providers::http::client` refuses a `base_url` with `check_url`
  ([Providers](providers.md#http)).
- **Provider plugins.** None. `ProviderHost` doesn't apply the policy to an instance of a plugin,
  neither in `check_saved` nor when it starts it, because the plugin makes the connections
  ([Providers](providers.md#provider-plugins)).
- **OAuth for MCP servers.** `toolsets::oauth::OAuthHttp` takes the policy with
  `OAuthHttp::for_server`. A user server's discovery, registration, and token requests, and each
  redirect, get the user policy, and `check_saved` runs on the URL of each request
  ([Toolsets](toolsets.md#each-users-sign-in)). A global server keeps its own rule there: the
  addresses its URL names, which `rmcp`'s client applies too. The policy is therefore not applied to
  those requests, because an admin's MCP server on the LAN shouldn't be able to aim Doozers at other
  services on it.

A new kind of connection that a user's settings can aim, such as a user instance's own `base_url` or
`url`, builds its client with `net::tls_client_builder_for(&policy)`, checks its URL with
`check_url` before it connects, and calls `check_saved` when it saves the settings so the user hears
about it right away.

## Errors

A refusal is a `net::Refusal`. Its text names the address, says what kind of address it is, and
names `[core] user_networks` as the way to allow it:

> `10.0.0.5` is a private address. Instances that users create can reach only public addresses. An
> administrator can allow a network by adding it to `[core] user_networks` in doozers.toml

A host name says what it resolved to (`intranet.example.com is 10.0.0.5, a private address`). A
redirect begins "a redirect is refused". A plain `http://` URL is refused with "instances that users
create must use `https://`". `Refusal` converts to `Error::InvalidRequest`.

The resolver's and the redirect policy's refusals happen inside the HTTP client, so they reach the
caller as a source of its error. `Refusal::in_chain(error)` finds one. A provider's
`transport_error` and an MCP server's `init_error` use it to report `InvalidRequest` instead of
`Unavailable`, so a refused address isn't retried.

## Tests

The tests are in `net::address` (the kinds of address, including the IPv6 forms of IPv4 addresses),
and `net::policy`:

- loopback, private, link-local, unspecified, broadcast, multicast, and reserved addresses, in IPv4
  and IPv6, written as the URL parser would normalize them;
- an allowed network, and an allowed network for the IPv4 address in an IPv6 one;
- a name that resolves only to an address that isn't allowed, as a filtered list of addresses and as
  a request through a real client against a server on loopback;
- a redirect to a private address, to the metadata address, to `::1`, and to `http://`;
- a global instance's address policy allowing a private address and plain `http://`;
- a user MCP server and a user provider `base_url` refused for each of those addresses, for plain
  `http://`, and for `http://` on an allowed network, and a global one connecting to loopback;
- the OAuth requests of a user server refused for each of those addresses, and a sign-in to a user
  server at a private address failing with the address in the error, and a global server keeping the
  rule of its URL.
