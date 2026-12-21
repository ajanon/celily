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
- **`celily-relay`** -- guest-side relay: passes each TCP connection in the
  instance on to celily, byte for byte, over a mounted unix socket. Std only, no
  unsafe code: keep it that way (a static build for any guest, nothing to
  audit). Tests may use dev-dependencies.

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
cargo +stable clippy --workspace --all-targets -- -D warnings  # as CI
```

## Exploring the codebase

The workspace layout changes frequently. Use `find`, `grep`, and `read` to
discover the current structure rather than relying on a static map. Key entry
points:

- `celily-lib/src/lib.rs` -- public API surface and re-exports
- `celily/src/main.rs` -- binary entry point, ties everything together
- `celily/src/config/mod.rs` -- Config struct, loading, merging, profiles
- `celily-lib/src/backend/mod.rs` -- InstanceBackend trait
- `celily-lib/src/instance/mod.rs` -- Instance type-state machine
- `man/celily.1.scd` and `man/celily-config.5.scd` -- user-facing documentation
  (scdoc sources)
- `build/man/` -- generated roff (run `make man` to regenerate)

## Key conventions

**Error handling**: the library returns `thiserror` enums: `InstanceError`
(generic over the backend's error type), `NetworkError`, `ProxelarError`,
`RelayError`, `SecretError`, `CommandError`. The binary uses `anyhow` (and
`ConfigError` for config files), converting library errors via `?`.

**Backend abstraction**: the `InstanceBackend` trait (in
`celily-lib/src/backend/mod.rs`) abstracts over LXD and Incus. `LxcBackend`
implements it -- construct it with `LxcBackend::lxd()` or `LxcBackend::incus()`,
then set `.project` and `.pool` from config before use. The backend is a generic
parameter on `Instance<IB, S>`, so changing backends is a compile-time switch.
When adding backend functionality, add it to the trait first, then implement it
for `LxcBackend`.

**Instance lifecycle**: `Instance::prepare().....build()` assembles
configuration (no LXD calls). Then `.init()?` creates the LXD instance
(`lxc init --no-profiles`: a profile could add a NIC, and the instance has none)
with the full `api.InstancePut` JSON document piped on stdin
(`backend/lxd/payload.rs`: description, config keys, and every device, root disk
included, in a single create RPC). No `--storage`: the CLI overwrites a stdin
root device when the flag is passed. Setup calls keep stdin `/dev/null`, except
the two that hand `lxc` data on stdin: this one and `write_file`
(`lxc file push -`, for the CA cert and the relay). Network isolation is set up
after the instance exists. Then `.start()?` boots, waits for systemd, pushes the
CA cert, rebuilds the trust store, mounts the sockets directory, starts the
relay, links the socket mount targets, and writes `/run/celily/info.json` if
`sandbox_info` asks for it. Do not use `lxc launch` directly.
`InstanceGuard::Drop` calls `lxc delete --force` (unless `--keep-instance`).
`.init()` refuses VMs (`InstanceError::VmUnsupported`): a mounted unix socket
does not reach into a VM. The VM code paths stay for a later vsock transport.
The builder warns on container-only limits applied to VMs. Drop order: the relay
(`Relay`), then `InstanceGuard`, then `NetworkIsolation` -- guaranteed by
`Instance<Running>`'s field declaration order.

**Network isolation**: network isolation is mandatory -- the instance has no
network interface, only its loopback. Its ways out are socket mounts (below) and
proxelar (`proxyapi`, see `celily-lib/src/network/proxelar.rs`) running
in-process on the celily runtime: an HTTP forward proxy, serving a unix socket
that a `celily-relay` process in the instance passes the guest's connections to.
HTTP rules (`type = "https"` or `"http"`, one scheme each) are enforced by
`CelilyHandler` (`network/handler.rs`), which serves unix socket clients only,
whatever their uid: a guest uid, mapped or not, says nothing. The socket's path
is the gate. The CA is generated per instance in a 0700 directory under
`$XDG_RUNTIME_DIR` (`context::runtime_dir`, once for the run: required and
absolute, since an empty one would match every path in the mount checks; the
library takes it as `prepare().runtime_dir`, and reads no env), removed when
`ProxelarGuard` drops. Its `sockets/` subdirectory (0755, `http.sock` 0666,
bound before the mount: see `ProxelarGuard::start`) is mounted read-only at
`/run/celily/sockets`, never the 0700 directory itself (the CA key is there).
celily only listens there: it never connects to or reads anything under it. The
CA cert is pushed into the instance once systemd is up (`lxc file push`, then a
trust store rebuild). `Instance::start` then pushes `celily-relay` (opened next
to `current_exe` by `celily/src/main.rs`, so a missing relay fails before
anything is created) to `/run/celily/`, and runs it as root through `exec_argv`
(`celily-relay 127.0.0.1:34975 unix:/run/celily/sockets/http.sock`) until its
`listening on` line. `Relay` (`network/relay.rs`) holds the relay's stdin open
(it exits at EOF, so it dies with `lxc exec`) and logs its stderr and its end. A
relay that ends mid-session is logged, never restarted, and never stops celily:
the instance loses the proxy. `HTTP_PROXY`/`HTTPS_PROXY`
(`http://127.0.0.1:34975`) and `NO_PROXY` (both cases) are injected into
`lxc exec` *after* user-specified env vars so config cannot override them by
mistake (the sandbox can always drop them: having no network interface is the
boundary). `Instance<Running>` holds the relay's `Relay`, `InstanceGuard` and
`NetworkIsolation` with field declaration order guaranteeing the relay is
stopped before the instance is deleted (its end would be logged as a failure
otherwise), and the instance deleted before proxelar stops and removes the
directory the instance mounts.

**Socket mounts** (`celily-lib/src/network/forward.rs`): a `SocketMount` (host
socket, guest target, `max_connections`) reaches the instance through the same
`sockets/` directory. `SocketForwards::start`, in `NetworkIsolation::setup`
right after proxelar's, binds `mount-<index>.sock` (0666) there, before the
mount. Per accepted connection: a permit of the mount's semaphore (none left:
closed at once), a connection to the host socket by path, each time (a restarted
service is found again; ceiling: resolved again after a single check), then
`copy_bidirectional`. Bytes only: nothing reads ancillary data, so the kernel
drops the fds a guest sends (`file_descriptors_are_not_forwarded`). Warnings
come once per streak (full, unreachable): the instance picks how many, and the
log is the user's terminal. `Instance::start` links each target to
`/run/celily/sockets/mount-<index>.sock` after the sockets mount: one `mkdir -p`
exec for the parents, then `InstanceBackend::create_symlink` per target
(`lxc file create --type=symlink`; anything at the target is an error), and
chowns the parents under the home like mount targets'. Not `--create-dirs`: LXD
makes missing directories 0750, root's, and the user could not go through them
outside its home. `NetworkIsolation` declares `sockets` before `proxy`: the
forwards stop before their directory goes. The library takes sources as given:
the caller validates them.

**DNS**: none. Names do not resolve in the instance, and the guest's resolver is
left as it is (a systemd-resolved says the network is down: lookups fail at
once). Clients behind the HTTP proxy send it the names they connect to. celily
used to run a DNS filter (proxelar's DNS mode, allowing the hosts of HTTP rules
only) and a DNS relay: `468ea37` is the last commit with them on, for reference
if something run in an instance turns out to need DNS.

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
- Lists (`mounts`, `volumes`, `allowed_dirs`, `allowed_files`,
  `allowed_sockets`, `pass_env`, `pre_run`): concatenated in fragment order.
  `pre_run` is a single string per file in TOML, collected into a list; every
  script runs, in that order. The `allow` sub-list inside `[network]` is also
  concatenated.
- Maps (`env`): merged; later fragments override earlier keys for the same name.
- Nested tables (`backend`, `limits`, `network`, `worktree`): merged
  field-by-field with scalar override rules.

`Config` and its nested tables derive `merge::Merge`. The struct-level strategy,
`overwrite_some`, is the scalar rule above and takes `Option` fields only. A new
list, map or nested table needs its own `#[merge(strategy = ...)]`
(`::merge::vec::append`, `::merge::hashmap::overwrite`, `Merge::merge`): without
one, it does not compile.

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

**Mounts**: tilde expansion (`expand_tilde`, against the host's home for
sources, the container's for targets) happens before `validate_mount_source` is
called, inside `resolve_context`. `validate_mount_source` canonicalizes the
path, checks it against the forbidden list and allowlists (from `Config`), and
returns the canonical form -- the original path in the `Mount` struct is
replaced with the canonical one. Sources and allowlist entries are canonicalized
with `canonicalize_in_home`, which refuses any symlink under `$HOME` on the way:
sandbox output can carry symlinks to the host (a worktree commit, checked out),
and the next run would follow one. Targets (mounts, sockets, the project,
volumes) are the library's to check, in `Instance::init` before anything is
created (`check_target`): absolute, no `..`, clear of `/run/celily`
(`CELILY_DIR`, where celily puts its sockets and the relay). Lexical: a mistake
guard, not a host boundary.

**Mount validation security model** (`validate_mount_source` in
`celily/src/validate/mount.rs`):

1. The path must not go through a symlink under `$HOME`.
1. Forbidden paths are checked first -- any match (exact or subtree, depending
   on variant) is a hard rejection.
1. The canonical path must be under `$HOME` (using `is_under_or_eq`), or for a
   socket, under `$HOME` or `$XDG_RUNTIME_DIR`.
1. The path must be an exact match in the allowlist of its type on disk:
   `allowed_dirs`, `allowed_files` or `allowed_sockets`. Subtrees are not
   implicitly allowed. Other special files are rejected. A path in two lists is
   refused before any mount is checked (`resolve_context`, canonical forms): the
   list a path is in is the type the user approved it as.

It returns a `ValidatedSource`, read from the type on disk once: `Bind` becomes
a `Mount` (bind mount), `Forward` a `SocketMount` (forwarded, see Socket mounts
above). `max_connections` (`config/mount.rs`) is checked there too: refused on a
`Bind`, at most `MAX_CONNECTIONS` (`context.rs`), the default.

Empty allowlists are fine: nothing can be mounted then, and an instance that
mounts nothing (no project, no `[[mounts]]`) never calls
`validate_mount_source`.

Forbidden path types:

- **Exact match only** (children are mountable if individually allowed):
  `$HOME`, `~/.config`, `~/.local`, `~/.local/share`
- **Subtree blocked** (everything underneath blocked, and every path containing
  it, for symlinked layouts): `~/.config/celily`, `~/.ssh`, `~/.gnupg`,
  `~/.local/share/keyrings`, and the secret, session and container control
  sockets under `$XDG_RUNTIME_DIR` (`$XDG_RUNTIME_DIR/bus`: exact)

One list for every mount type (`forbidden_paths`): a socket under `~/.gnupg` is
caught like a file there. If you add a new forbidden path, decide whether it
should be `Forbidden::exact` or `Forbidden::under`, and update `forbidden_paths`
(where the list is built), its tests, and the man pages.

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
`validate/worktree.rs` requires the `ext::` policy to be `user`, and refuses an
`always` a submodule clone would see (system, global, command line,
`GIT_ALLOW_PROTOCOL`) even under a local `user`: a sandbox-authored
`.gitmodules` URL would run on the host.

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
- `sandbox_info` -- write `/run/celily/info.json` in the instance (default:
  `false`): the proxy address and the allow rules, defaults spelled out, from
  `celily-lib/src/instance/info.rs`. Never secret names, header names or values,
  or host paths: anything added there is read by the sandbox
- `mount_project` -- whether to bind-mount the current directory into the
  container (default: not mounted; worktree mode always mounts)
- `project_target` -- target path inside the container for the project
  bind-mount (default: `~/project`)
- `[[mounts]]` -- added to every container (source/target paths are
  tilde-expanded): directories and files bind-mounted read-only like every bind
  mount, unix sockets forwarded (`max_connections`, sockets only)
- `[[volumes]]` -- existing custom storage volumes of the `[backend]` pool,
  attached to every instance (`name`, `target`, `access`: `"readonly"` (default)
  or `"readwrite"`). Kept off the host filesystem, with their own size; celily
  never creates or deletes them
- `env` -- static environment variables; lowest priority
- `pass_env` -- host env var names to forward; overrides `env` for same key
- `secret_provider` -- name of the active secret provider (currently only
  `"rbw"`); used for `auth.secret` in network allow rules. If absent, auth
  secrets are not resolved and will error if referenced
- `allowed_dirs` / `allowed_files` / `allowed_sockets` -- exact-match allowlists
  for mount sources, one per type (default: empty, nothing can be mounted)
- `[limits]` -- cpu, memory, disk, processes, disk_priority, memory_enforce
  (container-only limits warn on VMs but are passed through)
- `[network]` -- network isolation config: `allow` rules use a `type`
  discriminator (`"https"` or `"http"`). Rules match their own scheme and
  `ports` only (default: 443 or 80), and are enforced by the in-process proxy.
  See `celily-config.5` for full schema.
- `[worktree]` -- worktree mode configuration (user_name, user_email)
- `pre_run` -- inline script run before the main command; one per fragment, all
  of them run (in fragment order), first failure aborts. stdin `/dev/null`,
  stdout to stderr, no tty (see Standard streams)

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
The instance having no network interface is what keeps traffic on the proxy.
`NO_PROXY` is the instance's loopback, `localhost,127.0.0.1,::1,[::1]`: through
the proxy (on the host) loopback would be the host's. No CIDR: Node and Python's
urllib don't parse it, and `[::1]` is the form urllib matches.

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
- The host user is never mapped into a container (no `raw.idmap`): bind mounts,
  all read-only, show up as owned by nobody, and an escape lands on an unmapped
  uid. Volumes are shifted by LXD to the container's map. `worktree-init.sh`
  sets `safe.directory` for the project via `GIT_CONFIG_COUNT`.
- `Instance<Running>` field order: `http_relay` (Relay) is declared first, so
  the relay is stopped before the instance is deleted: its end would otherwise
  be logged as a failure. `guard` (InstanceGuard) is declared before `isolation`
  (NetworkIsolation) so Rust's drop order guarantees the instance is deleted
  before proxelar stops serving it and removes its sockets directory.
- `CelilyHandler::handle_tunnel` closes every raw tunnel (a CONNECT payload that
  is neither TLS nor HTTP), even to an allowed host: rules only allow HTTP
  requests.
- The sockets directory is added once systemd runs (`config device add`), not in
  the create payload: systemd's tmpfs on `/run` would hide it.

## Read-tool gotchas

Never edit the generated roff files under `build/man/` directly -- they are
regenerated from `.scd` sources by `make man`. Always edit the `.scd` file
instead.
