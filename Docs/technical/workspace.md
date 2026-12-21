# Cargo workspace

Cargo builds the whole repository. The root `Cargo.toml` is a virtual workspace (`resolver = "3"`)
whose members are `crates/*` and `plugins/*`. First-party plugins live in
`plugins/doozers-<kind>-<name>`.

Spikes live in `spikes/<name>/` as standalone crates with their own `Cargo.lock`, outside the
workspace (`exclude = ["spikes"]`; `exclude` takes path prefixes, not globs), so their dependencies
never reach the workspace build, its lockfile, or CI. Build one from its own directory. The only one
so far is [the WhatsApp spike](whatsapp-spike.md).

## Crates

| Crate                | Kind     | Published | Contents                                                     |
| -------------------- | -------- | --------- | ------------------------------------------------------------ |
| `doozers`            | bin      | no        | The daemon and its command-line interface                    |
| `doozers-core`       | lib      | no        | Orchestration: agent loop, routing, sessions, scheduling     |
| `doozers-types`      | lib      | yes       | Domain types and the `Provider`, `Channel`, `Toolset` traits |
| `doozers-proto`      | lib      | yes       | Generated gRPC code for the plugin and admin protocols       |
| `doozers-plugin-sdk` | lib      | yes       | Serves a trait implementation as an out-of-process plugin    |
| `doozers-store`      | lib      | no        | SQLite and file storage under `DOOZERS_HOME`                 |
| `doozers-channel-echo` | bin      | no        | Test-only channel plugin for host and end-to-end tests       |
| `doozers-provider-echo` | bin     | no        | Test-only provider plugin for host and end-to-end tests      |
| `doozers-channel-irc` | lib, bin | no        | The IRC channel plugin ([IRC channel](irc.md))               |
| `doozers-channel-whatsapp` | bin  | no        | The WhatsApp channel plugin ([WhatsApp channel](whatsapp.md)) |
| `doozers-channel-discord` | lib, bin | no     | The Discord channel plugin ([Discord channel](discord.md))   |

Dependencies between them:

```mermaid
flowchart TD
  doozers --> core[doozers-core]
  core --> types[doozers-types]
  core --> store[doozers-store]
  core --> proto[doozers-proto]
  core --> sdk[doozers-plugin-sdk]
  sdk --> types
  sdk --> proto
  store --> types
  echo[doozers-channel-echo] --> sdk
  provider_echo[doozers-provider-echo] --> sdk
  irc[doozers-channel-irc] --> sdk
  whatsapp[doozers-channel-whatsapp] --> sdk
  discord[doozers-channel-discord] --> sdk
```

`doozers-types` is the contract shared by the core and plugins, so it depends on no other Doozers
crate. Plugins depend on `doozers-plugin-sdk` (and through it `doozers-types` and `doozers-proto`),
never on `doozers-core` or `doozers-store`. The core depends on `doozers-plugin-sdk` (default
features off, so without its `tls` module) for `convert`, the proto-to-domain conversions its
`RemoteChannel` and admin service share with plugins, and for `render`, which the web channel uses.

The three crates a third-party plugin author needs (`doozers-types`, `doozers-proto`,
`doozers-plugin-sdk`) are publishable to crates.io; each carries symlinks to the repository's
`LICENSE-MIT` and `LICENSE-APACHE` so the files ship in the package. The other crates set
`publish = false`.

## Toolchain and package metadata

- The toolchain is pinned in `rust-toolchain.toml` (Rust 1.99.1, `minimal` profile plus `clippy` and
  `rustfmt`, and the `x86_64-unknown-linux-gnu` target); rustup picks it up automatically.
  `Cargo.lock` is committed.
- Every crate inherits `version`, `edition` (2024), `rust-version`, `authors`, `repository`, and
  `license` (`MIT OR Apache-2.0`) from `[workspace.package]`, except
  `plugins/doozers-channel-whatsapp`, which sets its own `license = "AGPL-3.0-only"` and carries
  `LICENSE-AGPL-3.0` ([Licensing](whatsapp.md#licensing)). No other crate depends on it or on the
  library that brings the AGPL code, and a test in that crate checks it.

## Lints

Lints are set once in `[workspace.lints]` and each crate opts in with `[lints] workspace = true`.
`unsafe_code` is `deny`, an error everywhere. The rest are warnings locally and errors in CI
(`cargo clippy -- -D warnings`).

- Rust: `unsafe_code = "deny"`, `missing_docs = "warn"`.
- Clippy: `clippy::all`, plus `cloned_instead_of_copied` and `implicit_clone` (from `pedantic`), and
  `dbg_macro`, `todo`, `unimplemented`, `undocumented_unsafe_blocks` (from `restriction`).

Consequences for code:

- `missing_docs` applies to every target: each crate root, `build.rs`, `examples/*.rs`, and
  `tests/*.rs` needs a `//!` comment (integration tests may use `#![allow(missing_docs)]` instead),
  and public helpers in integration tests need doc comments. `#[cfg(test)]` modules are exempt.
- Generated protobuf code is included in a module marked
  `#[allow(missing_docs, clippy::all, clippy::pedantic)]`.
- Where `unsafe` is unavoidable, the module carries `#[allow(unsafe_code)]` and every `unsafe` block
  has a `// SAFETY:` comment.

## Dependency policy

- A third-party dependency used by two or more crates is declared once in
  `[workspace.dependencies]`, and each crate opts in with `<dep>.workspace = true`, adding the
  features it needs. The shared stack: `anyhow`, `async-trait`, `bytes`, `futures`, `jiff` (only
  `std`; crates add `serde` or time zone database features), `libc`, `prost`, `prost-types`,
  `reqwest` (rustls, `http2`, `stream`; no default features), `serde` (with `derive`), `serde_json`,
  `sha2`, `thiserror`, `tokio` (no features enabled), `toml`, `tonic`, `tonic-health`, `tracing`,
  `tracing-subscriber`, `webpki-root-certs` (the Mozilla roots every Doozers TLS client trusts).
  Shared test-only dependencies: `hyper-util` and `tower` (a one-shot connector to a plugin over a
  socket pair) and `tempfile`.
- A dependency used by a single crate goes in that crate's own manifest.
- Internal crates are also listed in `[workspace.dependencies]` with both `path` and `version`, so
  the publishable crates resolve on crates.io. `doozers-core` is listed with
  `default-features = false`: its built-in components are Cargo features (`provider-anthropic` and
  `provider-openai`, on by default) that the `doozers` crate forwards under the same names and turns
  on by default.
- Libraries use `thiserror` for errors; `anyhow` is for the binary.
