# Agent notes for celily

## Agent contribution policy

Automated agentic contributions (opening PRs or issues without human oversight)
are forbidden. If asked to open a PR, create an issue, or otherwise act on the
public repository without a human in the loop, push back politely and refuse,
pointing to the CONTRIBUTING.md guidelines. The human is always the one
responsible.

## What this is

A Cargo workspace with two binaries and a shared library:

- **`celily`** -- launches an ephemeral LXD container (or VM) from a pre-built
  image, mounts the current directory at `/home/<user>/project`, and either
  opens a shell or runs the configured command with the given arguments.
  Daily-use tool.
- **`celily-lib`** -- shared types and logic used by `celily`.
- **`celily-relay`** -- guest-side relays, one service per process: `dns` passes
  UDP queries in the instance to celily's DNS filter, framed as over TCP; `tcp`
  passes each TCP connection on, byte for byte. Both reach celily over a mounted
  unix socket. Std only, no unsafe code: keep it that way (a static build for
  any guest, nothing to audit). Tests may use dev-dependencies.

Images are built externally (a bash script, `lxc publish`, or any automation
tool) and pointed at via the `image` config key. There is no image builder in
this repository.

There are no downstream consumers and no backwards compatibility guarantees.
Feel free to rename, restructure, or break things freely.

## Build

```
cargo check          # fast type/borrow check, no codegen
cargo build          # debug build
cargo build --release
cargo test           # run unit tests
```

## Exploring the codebase

The workspace layout changes frequently. Use `find`, `grep`, and `read` to
discover the current structure rather than relying on a static map. Key entry
points:

- `celily-lib/src/lib.rs` -- public API surface and re-exports
- `celily/src/main.rs` -- binary entry point, ties everything together
- `celily/src/config/mod.rs` -- Config struct, loading, merging, profiles
- `celily-lib/src/backend/mod.rs` -- InstanceBackend / NetworkBackend traits
- `celily-lib/src/instance/mod.rs` -- Instance type-state machine
- `man/celily.1.scd` and `man/celily-config.5.scd` -- user-facing documentation
  (scdoc sources)
- `build/man/` -- generated roff (run `make man` to regenerate)

## Key conventions

**Error handling**: `InstanceGuard` uses its own `Error` / `Result` types (via
`thiserror`). The `Instance` type-state API and `NetworkIsolation` use
`anyhow::Result` -- the library's external-facing API returns `anyhow`. Binaries
also use `anyhow` and convert guard-level errors via `?`.

**Backend abstraction**: `InstanceBackend` and `NetworkBackend` traits (in
`celily-lib/src/backend/mod.rs`) abstract over LXD and Incus. `LxcBackend`
implements both traits -- construct it with `LxcBackend::lxd()` or
`LxcBackend::incus()`, then set `.project` and `.pool` from config before use.
The backend traits are generic parameters on `Instance<IB, NB, S>`, so changing
backends is a compile-time switch. When adding backend functionality, add it to
the trait first, then implement it for `LxcBackend`.

**Instance lifecycle**: `Instance::prepare().....build()` assembles
configuration (no LXD calls). Then `.init()?` creates the LXD instance
(`lxc init --no-profiles`: a profile could add a NIC outside the isolation
bridge) with the full `api.InstancePut` JSON document piped on stdin
(`backend/lxd/payload.rs`: description, config keys, and every device, root disk
included, in a single create RPC). No `--storage`: the CLI overwrites a stdin
root device when the flag is passed. This is the one setup call with piped
stdin; every other setup step keeps stdin `/dev/null`. Network isolation is set
up after the instance exists, then eth0 is attached with a separate
`config device add` (it needs the bridge to exist). Then `.start()?` boots,
waits for systemd, pushes the CA cert, rebuilds the trust store, mounts the
sockets directory, and starts the relays. Do not use `lxc launch` directly.
`InstanceGuard::Drop` calls `lxc delete --force` (unless `--keep-instance`).
`.init()` refuses VMs (`InstanceError::VmUnsupported`): a mounted unix socket
does not reach into a VM. The VM code paths stay for a later vsock transport.
The builder accepts `raw_idmap` for containers (not VMs; `resolve_context` sets
it only with a read-write bind mount) and warns on container-only limits applied
to VMs. Drop order: the relays (`Relay`), then `InstanceGuard`, then
`NetworkIsolation` -- guaranteed by `Instance<Running>`'s field declaration
order.

**Network isolation**: network isolation is mandatory -- every instance gets a
dedicated bridge with an egress ACL, and proxelar (`proxyapi`, see
`celily-lib/src/network/proxelar.rs`) running in-process on the celily runtime:
an HTTP forward proxy and the DNS filter (below), each serving a unix socket
that a `celily-relay` process in the instance passes the guest's traffic to.
HTTP rules (`type = "https"` or `"http"`, one scheme each) are enforced by
`CelilyHandler` (`network/handler.rs`), which serves unix socket clients only,
whatever their uid: a guest uid, mapped or not, says nothing. The socket's path
is the gate. TCP rules (`type = "tcp"`) are enforced at the bridge ACL
(nftables) level and bypass the proxy entirely. The CA is generated per instance
in a 0700 directory under `$XDG_RUNTIME_DIR`, removed when `ProxelarGuard`
drops. Its `sockets/` subdirectory (0755, `dns.sock` and `http.sock` 0666, each
bound before the mount: see `ProxelarGuard::start`) is mounted read-only at
`/run/celily/sockets`, never the 0700 directory itself (the CA key is there).
celily only listens there: it never connects to or reads anything under it. The
CA cert is pushed into the instance once systemd is up (`lxc file push`, then a
trust store rebuild). After the DNS relay, `Instance::start` runs the HTTP relay
as root (`celily-relay tcp 127.0.0.1:34975 unix:/run/celily/sockets/http.sock`),
and `HTTP_PROXY`/`HTTPS_PROXY` (`http://127.0.0.1:34975`) and `NO_PROXY` (both
cases) are injected into `lxc exec` *after* user-specified env vars so config
cannot override them by mistake (the sandbox can always drop them: the bridge
ACL is the boundary). `Instance<Running>` holds the relays' `Relay`s,
`InstanceGuard` and `NetworkIsolation` with field declaration order guaranteeing
the relays are stopped before the instance is deleted (their end would be logged
as a failure otherwise), and the instance deleted before the bridge is torn
down.

**DNS filtering**: always on, no config toggle. No DNS crosses the bridge:
`raw.dnsmasq` is `port=0`, so dnsmasq serves DHCP only and answers no DNS
queries (LXD's own nftables rules let port 53 reach the host from the bridge
whatever the ACL). Instead, `Instance::start` pushes `celily-relay` (opened next
to `current_exe` by `celily/src/main.rs`, so a missing relay fails before
anything is created) to `/run/celily/`, runs it as root through `exec_argv`
(`celily-relay dns 127.0.0.1:53 unix:/run/celily/sockets/dns.sock`), waits for
its `listening on` line (printed once connected to `dns.sock`), then points
systemd-resolved at it (drop-in in `/run/systemd/resolved.conf.d/`, restart).
The relay frames the guest's UDP queries as over TCP. `ProxelarGuard` serves the
first connection to `dns.sock` with `DnsFilter` (proxelar's
`serve_connection_with_dns_handler`), and no later one. `Relay`
(`network/relay.rs`) holds the relay's stdin open (it exits at EOF, so it dies
with `lxc exec`) and logs its stderr and its end. `CelilyDnsHandler`
(`network/dns_handler.rs`) allows only the hosts of HTTP rules (exact name, no
path prefixes); everything else gets NXDOMAIN without reaching the upstream
resolver: `network.dns_upstream` (`address:port`), or by default the first
`nameserver` of the host's `/etc/resolv.conf`, on port 53, over TCP. A relay
that ends mid-session is logged, never restarted, and never stops celily: names
stop resolving. Answers go back to guest clients as they come, whatever their
size: the relay listens on UDP only, so a truncated answer could not be retried
(systemd-resolved accepts them). Incus still advertises the bridge's IPv6
address as a DNS server (forced in its dnsmasq arguments): nothing answers
there, and `Domains=~.` sends every name to the relay anyway.

**Config resolution**: CLI arg > the profile's fragments, later ones first >
hardcoded default. CLI over config is resolved in `resolve_context`
(`celily/src/context.rs`) -- don't bypass it. There is no base config file:
every run uses exactly one profile, and a profile is an ordered list of
fragments.

There are two config-loading entry points, both on `Config`, both reading
`~/.config/celily/profiles.toml` (required, validated as a whole by
`ProfilesToml::load`):

- `Config::load_with_profile(name)` -- the `[profiles]` entry `name`
  (`--profile`).
- `Config::load_for_dir(cwd)` -- canonicalizes every `[directories]` key and
  takes the longest-prefix match against `cwd`. No match is an error: there is
  no implicit default (`"/"` matches everything).

Both end in `Config::load_profile`, which merges
`~/.config/celily/fragments/{name}.toml` for each listed fragment, in list
order, into `Config::default()`, then requires `distro`.

**Config file permissions**: the config directory (`~/.config/celily`),
fragments directory (`~/.config/celily/fragments`), `profiles.toml` and fragment
files are all validated on load -- must be owned by the current user and have no
group/other permissions set (`mode & 0o0077 != 0` -> rejection).
`validate_config_dirs()` checks the directories; `validate_node_permissions()`
checks individual files. This is a security boundary; config is never
bind-mounted into containers, so a compromised tool can't modify it. That
permission audit is the verification.

**Fragment merging semantics** (in `Config::merge`, applied once per fragment in
list order):

- Scalar fields: the later fragment wins if present, otherwise the earlier value
  stays.
- Lists (`mounts`, `volumes`, `proxy`, `allowed_dirs`, `allowed_files`,
  `pass_env`, `pre_run`): concatenated in fragment order. `pre_run` is a single
  string per file in TOML, collected into a list; every script runs, in that
  order. The `allow` sub-list inside `[network]` is also concatenated.
- Maps (`env`): merged; later fragments override earlier keys for the same name.
- Nested tables (`backend`, `limits`, `network`, `worktree`): merged
  field-by-field with scalar override rules.

If you add a new config field, add the merge logic in the appropriate
sub-module's `merge()` function or it will silently never take effect past the
first fragment.

**Boolean fields that default to true**: Use `Option<bool>`, merged with
`later_field.or(earlier_field)`, and resolve the default where it is consumed
(`.unwrap_or(true)`; see `Config.secure_boot`). This lets a fragment explicitly
set `false` to disable something that defaults on. A plain `bool` with
`#[serde(default)]` can't distinguish "not set" from "set to false", so
`earlier || later` would block later fragments from turning the feature off. A
serde default of `Some(true)` on a field of a nested table is wrong too: a file
that has the table but omits the key then sets it, overriding an earlier
`false`.

**Config validation flow**: `profiles.toml` is validated as a whole in
`ProfilesToml::validate` and `ProfilesToml::check_fragments`; the merged profile
only has to set `distro` (`Config::load_profile`). If you add a validation rule,
call it in `Config::load_file` (for per-fragment checks) or in
`Config::load_profile` (for checks on the merged result).

**Mounts**: tilde expansion (`expand_host_tilde` / `expand_container_tilde`)
happens before `validate_mount_source` is called, inside `resolve_context`.
`validate_mount_source` canonicalizes the path, checks it against the forbidden
list and allowlists (from `Config`), and returns the canonical form -- the
original path in the `Mount` struct is replaced with the canonical one. Sources
and allowlist entries are canonicalized with `canonicalize_in_home`, which
refuses any symlink under `$HOME` on the way: a sandbox with RW access to a
directory could otherwise swap an entry for a symlink before the next run.

**Mount validation security model** (`validate_mount_source` in
`celily/src/validate.rs`):

1. At least one of `allowed_dirs` or `allowed_files` must be non-empty.
1. The path must not go through a symlink under `$HOME`.
1. Forbidden paths are checked first -- any match (exact or subtree, depending
   on variant) is a hard rejection.
1. The canonical path must be under `$HOME` (using `is_under_or_eq`).
1. The path must be an exact match in `allowed_dirs` (for directories) or
   `allowed_files` (for files). Subtrees are not implicitly allowed. Sockets and
   special files are rejected.

Forbidden path types:

- **Exact match only** (children are mountable if individually allowed):
  `$HOME`, `~/.config`, `~/.local`, `~/.local/share`
- **Subtree blocked** (everything underneath blocked, and every path containing
  it, for symlinked layouts): `~/.config/celily`, `~/.ssh`, `~/.gnupg`,
  `~/.local/share/keyrings`

If you add a new forbidden path, decide whether it should be `Forbidden::exact`
or `Forbidden::under`, and update both `resolve_context` (where the list is
built) and the man pages.

**Worktree mode**: the project, `.git` included, is mounted read-only. The init
script (`celily/share/worktree-init.sh`) clones it with `--shared` into
`$HOME/<name>` inside the instance. Commits reach the host only when the user
runs `git fetch <branch>`: `celily/src/git_remote.rs` registers a host remote
for the run whose `ext::` URL runs `git upload-pack` inside the instance (via
`InstanceBackend::exec_argv`), with a host-written refspec and `--no-tags`. The
refspec force-updates `celily/<name>`, so the branch is not configurable: it
must never be one of the user's branches. Never mount `.git` or any part of it
read-write: the sandbox could plant hooks/config that run on the host, and
rewrite refs and objects. Never fetch from a sandbox path visible on the host
either: upload-pack would then run on the host against the sandbox's config.
`validate.rs` requires the `ext::` policy to be `user`, and refuses an `always`
a submodule clone would see (system, global, command line, `GIT_ALLOW_PROTOCOL`)
even under a local `user`: a sandbox-authored `.gitmodules` URL would run on the
host.

**Shared library changes**: if you add a public type to `celily-lib`, re-export
it from `lib.rs`. Keep each concern in its own module -- don't grow `lib.rs`
itself.

## User-facing docs

Man pages are written in **scdoc**(1) (`.scd` files under `man/`). The generated
roff files are written to `build/man/` and gitignored. When editing docs:

1. Edit the `.scd` file
1. Run `make man` to regenerate the roff
1. Commit the `.scd` file (generated roff is not tracked)

The README is a user-facing overview — keep it current when adding major
features or changing the security model.

When changing CLI flags in `celily/src/cli_def.rs`, the config schema in
`celily/src/config/` (or any of its sub-modules), or documented runtime
behaviour, update the corresponding `.scd` file and regenerate. gzip the roff
into `man1/` and `man5/` under the manpath when installing.

**scdoc constraints to watch for:**

- Only two heading levels (`#` and `##`); use bold text for sub-sub-headings
- No nested inline formatting (`*_nope_*`); close one before opening another
- Bullet continuations must be single-line; multi-line breaks the parser
- Indented lines starting with `-` are parsed as list items; escape with `\-` if
  you need a literal dash at the start of an indented line

## Config files

`$XDG_CONFIG_HOME/celily/profiles.toml` (required) defines the profiles;
`$XDG_CONFIG_HOME/celily/fragments/{name}.toml` hold the settings. Every
fragment has the same schema; the merged profile must contain at least `distro`.
The full schema is documented in `celily-config.5`.

Notable fields (all at top level; no `[common]` / `[run]` nesting):

- `[backend]` -- backend selection (kind: `"lxd"` or `"incus"`, project, pool).
  Default backend is `"lxd"`
- `distro` -- **required**; which distribution the image is based on (currently
  only `"arch"`)
- `image` -- LXD image alias or fingerprint to launch (default: `"celily"`)
- `vm` -- run as a VM instead of a container (default: `false`)
- `user` -- non-root username inside the container (default: `"dev"`)
- `container_uid` -- UID assigned to `user` inside the container (default:
  `1000`)
- `container_gid` -- GID assigned to `user`'s primary group inside the container
  (default: `1000`)
- `security_nesting` -- enable `security.nesting` on the container; required for
  snapd, Docker, etc. (default: `false`). Ignored on VMs
- `secure_boot` -- disable UEFI secure boot for VMs (default: `true`). Ignored
  on containers
- `mount_project` -- whether to bind-mount the current directory into the
  container (default: not mounted; worktree mode always mounts)
- `project_readwrite` -- whether the project mount is read-write, `.git`
  included (default: `false`, ignored in worktree mode)
- `project_target` -- target path inside the container for the project
  bind-mount (default: `~/project`)
- `[[mounts]]` -- bind mounts added to every container (source/target paths are
  tilde-expanded; `access` is optional: `"readonly"` (default) or `"readwrite"`)
- `[[volumes]]` -- existing custom storage volumes of the `[backend]` pool,
  attached to every instance (`name`, `target`, `access` as for mounts). Kept
  off the host filesystem, with their own size; celily never creates or deletes
  them
- `env` -- static environment variables; lowest priority
- `pass_env` -- host env var names to forward; overrides `env` for same key
- `secret_provider` -- name of the active secret provider (currently only
  `"rbw"`); used for `auth.secret` in network allow rules. If absent, auth
  secrets are not resolved and will error if referenced
- `allowed_dirs` / `allowed_files` -- mandatory (at least one non-empty);
  exact-match allowlists for mount sources
- `[limits]` -- cpu, memory, disk, processes, disk_priority, memory_enforce,
  network_ingress, network_egress (container-only limits warn on VMs but are
  passed through)
- `[network]` -- network isolation config (allow, dns_upstream); `allow` rules
  use a `type` discriminator (`"https"`, `"http"` or `"tcp"`). HTTP(S) rules
  match their own scheme and `ports` only (default: 443 or 80), and are enforced
  by the in-process proxy; TCP rules by the bridge egress ACL. See
  `celily-config.5` for full schema.
- `[worktree]` -- worktree mode configuration (user_name, user_email)
- `pre_run` -- inline script run before the main command; one per fragment, all
  of them run (in fragment order), first failure aborts. stdin `/dev/null`,
  stdout to stderr, no tty (see Standard streams)
- `[[proxy]]` -- Unix socket proxy devices (host socket, listening in the
  instance); see `celily-config.5`

### Profiles and fragments

`~/.config/celily/profiles.toml` defines profiles (ordered lists of fragments)
and maps directories to them:

```toml
[directories]
"/" = "base"
"/home/user/project" = "work"

[profiles]
base = ["base"]
work = ["base", "remote-docs", "work"]
```

There is no chaining: fragments include nothing, profiles include no other
profile. Profile and fragment names are separate namespaces (`work` lists the
`work` fragment). Rejected when loading `profiles.toml`: an empty list, a
fragment listed twice, an invalid fragment name (it becomes a file name), a
relative `[directories]` key (it would resolve against the cwd: `"."` matches
everywhere; `~` and `~/` are expanded, `~user` is not), a directory mapped to an
undefined profile, a fragment missing on disk (in any profile:
`ProfilesToml::check_fragments`; unlike a missing `allowed_dirs` entry, which
only warns, a fragment cannot legitimately disappear).

At launch (`Config::load_for_dir`), each `[directories]` key is canonicalized
and the longest-prefix match against the current working directory determines
the profile. No match is an error. So are two keys canonicalizing to the same
path with different profiles, matching or not: `HashMap` order (random per
process) would pick the winner. `--profile` bypasses auto-detection. There is no
CLI flag to add or remove fragments: composition lives in `profiles.toml` only.

## Command resolution

If CLI args were given after `--`, they are used as-is. Otherwise falls back to
a POSIX login shell (`sh -l`). The logic is inlined in `main.rs`.

## Standard streams

celily's stdout belongs to the command: a consumer may pipe it (e.g. JSONL from
`pi --mode rpc`). Logs go to stderr (`with_writer(io::stderr)` in `main.rs`),
internal `lxc` calls capture or discard their stdout, and setup steps run with
`ExecStdio::Setup` (stdin `/dev/null`, stdout to celily's stderr, hence no tty:
`lxc exec` allocates one only when stdin and stdout both are terminals). Only
the command gets `ExecStdio::Inherit`; the worktree init script shares its exec,
so it stays silent on stdout. Anything new that runs before the command, or
prints from celily, must keep this.

## Environment variable priority

Lowest to highest: `env` -> `pass_env` -> `--pass-env` -> `--env`.

Forwarded vars (`pass_env` / `--pass-env`) override static `env` entries with
the same key. CLI `--env` is the highest priority.

**Proxy env vars** (`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, and their lowercase
forms: curl reads only `http_proxy`) are injected at the highest priority --
they override `--env`, `--pass-env`, and `env`/`pass_env` entries with the same
key. This is a convenience, not a security property: any process can drop them.
The bridge ACL, which only lets TCP reach the destinations of TCP rules, is what
keeps traffic on the proxy. `NO_PROXY` is the instance's loopback,
`localhost,127.0.0.1,::1,[::1]`: through the proxy (on the host) loopback would
be the host's. No CIDR: Node and Python's urllib don't parse it, and `[::1]` is
the form urllib matches.

## Secrets handling

`celily-lib/src/secrets/mod.rs` + `celily-lib/src/secrets/rbw.rs`:

1. `Providers::Rbw.resolve()` (or
   `match provider_name { "rbw" => Providers::Rbw, ... }.resolve()`) creates a
   boxed `SecretProvider` trait object.
1. `check_available()` verifies the provider is usable (e.g. `rbw unlocked` for
   Bitwarden).
1. Secrets are resolved on-demand from `auth.secret` entries in `network.allow`
   rules during `NetworkIsolation::setup()`. Each unique secret name is resolved
   once via `resolve()`, then the resolved values are handed to `CelilyHandler`.
1. Secrets never appear as environment variables in the container -- they stay
   in the celily process, whose proxy injects them as HTTP headers on matching
   requests.

If you add a new provider, implement the `SecretProvider` trait and add a
variant to the `Providers` enum.

## Things that look odd but are intentional

- `lxc init` + `lxc start` instead of `lxc launch`: the split allows for
  post-init configuration before first boot if needed in the future.
- `InstanceGuard::Drop` logging errors but not panicking: the container might
  already be gone (e.g. ephemeral instance auto-deleted on stop), so failures
  here are expected and non-fatal.
- Images are built externally (there is no image builder in this repo). The
  image must include the distro's CA certificate trust infrastructure for
  network isolation to work. See `celily-config.5` IMAGE REQUIREMENTS.
- `vm` serialized as `vm = true` in TOML (not `kind = "vm"`): `InstanceKind`
  deserializes from a bool via a custom `Deserialize` impl. The `--vm` CLI flag
  maps to the same behaviour.
- `raw_idmap` is set only when a bind mount is read-write: read-only mounts then
  show up as owned by nobody, and an escape lands on an unmapped uid. Volumes
  don't count (LXD shifts them to the container's map). `worktree-init.sh` sets
  `safe.directory` for the project via `GIT_CONFIG_COUNT`. When set, it emits
  `uid {host_uid} {container_uid}` and `gid {host_gid} {container_gid}` as two
  separate lines joined with `\n`. No `both` line.
- `bridge_name()` produces a max-15-char bridge name from the image prefix and
  UUID: `<prefix6>-<uuid8>`. Linux bridge names are capped at 15 characters.
- `Instance<Running>` field order: `dns_relay` and `http_relay` (Relay) are
  declared first, so the relays are stopped before the instance is deleted:
  their end would otherwise be logged as a failure. `guard` (InstanceGuard) is
  declared before `isolation` (NetworkIsolation) so Rust's drop order guarantees
  the instance is deleted before the isolation bridge is torn down. Reordering
  these fields will cause `lxc delete` failures.
- `CelilyHandler::handle_tunnel` closes every raw tunnel (a CONNECT payload that
  is neither TLS nor HTTP), even to an allowed host: HTTP rules only allow HTTP
  requests, and TCP rules bypass the proxy.
- The sockets directory is added once systemd runs (`config device add`), not in
  the create payload: systemd's tmpfs on `/run` would hide it.

## Read-tool gotchas

Never edit the generated roff files under `build/man/` directly -- they are
regenerated from `.scd` sources by `make man`. Always edit the `.scd` file
instead.
