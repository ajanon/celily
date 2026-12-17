# celily

Launch ephemeral, network-isolated LXD/Incus containers (or VMs) for running
untrusted code safely. Every invocation gets a clean ephemeral environment.

celily assumes what is running inside the environment is untrusted. It has not
been hardened against an actively adversarial workload yet. The goal is to
defend against data exfiltration, communication with arbitrary hosts on the
internet, or accessing sensitive data (including API keys).

## Features

Most features are built with the following principles:

- deny-by-default approach: everything is forbidden, unless explicitly allowed.
- explicit is better than implicit

### Network isolation

Each environment has no network interface, only its loopback: egress is denied
by default.

Only HTTP can currently be in the network allowlist. There is no DNS in the
container: clients behind the proxy send it the names they connect to.

Secrets are injected at runtime, and never shared in the environment.

### Filesystem isolation

Each environment gets its own filesystem, isolated from the host by default.
Directories/files can be added to an allowlist and automatically bind-mount as
required (for configuration, additional projects, etc).

Bind mounts are read-only: the sandbox writes nothing to the host filesystem.
State that must outlive the environment (e.g. a coding agent's sessions) lives
on an LXD/Incus storage volume: it has its own size and snapshots, and never
lands on the host filesystem.

#### Worktree mode

In a git repository, `celily -w <name>` clones the project inside the container,
on branch `celily/<name>`. The project, `.git` included, is mounted read-only:
the sandbox cannot write to the host repository. Review its commits from the
host with `git fetch celily/<name>`; this needs a one-time
`git config protocol.ext.allow user` in the repository (see `celily(1)`). celily
refuses to run if git allows `ext::` `always`: a submodule URL in a sandbox
commit could then run commands on the host.

### Backend selection

celily supports both LXD and Incus via the `[backend]` config section:

```toml
[backend]
kind = "lxd"        # or "incus"
project = "celily"  # optional LXD/Incus project
pool = "zfs"        # storage pool (default: "default")
```

## Getting started

Prerequisites:

- [LXD](https://github.com/canonical/lxd) or
  [Incus](https://github.com/lxc/incus)
- Rust (stable)

Optional:

- [rbw](https://github.com/doy/rbw) for secrets

1. Build

   ```bash
   cargo build --release
   ```

   celily runs `celily-relay`, its HTTP relay, in every instance: install both
   binaries in the same directory. The relay runs in the guest, so it has to
   work there: build it static if the guest's C library may be older than the
   host's (as `builder/` does):

   ```bash
   cargo rustc --release -p celily-relay -- -C target-feature=+crt-static
   ```

1. Build and publish a LXD/Incus image with the required packages (see
   `celily-config(5)` IMAGE REQUIREMENTS).

1. Create a configuration fragment at `~/.config/celily/fragments/base.toml`:

   ```toml
   distro = "arch"
   allowed_dirs = ["~/Projects"]
   allowed_files = []

   [network]

   # Allow GitHub Copilot API endpoints.
   [[network.allow]]
   type = "https"
   host = "api.business.githubcopilot.com"
   path_prefixes = [
       "/chat/completions",
       "/responses",
       "/v1/messages",
   ]
   auth = {
       secret = "github-copilot-token",
       header = "Authorization",
       prefix = "Bearer ",
   }
   headers = {
       "openai-intent" = "conversation-agent",
       "copilot-integration-id" = "copilot-developer-cli",
       "editor-version" = "copilot/1.0.56",
       "x-github-api-version" = "2026-06-01",
   }
   methods = ["POST"]
   ```

1. Define a profile made of that fragment, and use it in every directory, in
   `~/.config/celily/profiles.toml`:

   ```toml
   [directories]
   "/" = "base"

   [profiles]
   base = ["base"]
   ```

   A profile is an ordered list of fragments: `rust = ["base", "rust"]` adds
   `fragments/rust.toml` on top of the base for the `rust` profile.

1. Run it:

   ```bash
   celily                                  # open a shell
   celily -- cargo build                   # run a command
   celily --profile rust -- cargo test     # use a profile
   celily -w feature-x                     # worktree mode
   celily --keep-instance                  # keep instance for debugging
   ```

## Security model

The host is assumed to be safe and not compromised. The only untrusted code and
input comes from software running inside the isolated environment.

### Config isolation

All configuration lives in `~/.config/celily/`. This directory is permanently
forbidden from bind-mounts. There is no per-project config file, and no
environment variable that can redirect the config path.

Note: this assumes XDG_CONFIG_DIR or HOME are not compromised.

### Mount security

Every directory or file mount is read-only; a unix socket is forwarded, bytes
only. A source is validated before the container starts, and:

- Must be under the current user's `$HOME` (a socket: or `$XDG_RUNTIME_DIR`).
- Must be listed exactly in the allowlist of its type: `allowed_dirs`,
  `allowed_files` or `allowed_sockets`, and in one only. Subtrees are not
  implicitly allowed.
- Several paths are permanently forbidden, to avoid mistakes:
  - `$HOME`, `~/.config`, `~/.local`, `~/.local/share` (subdirs or individual
    files are allowed mounted)
  - `~/.config/celily`
  - `~/.ssh`, `~/.gnupg`, `~/.local/share/keyrings`
  - any directory containing one of the three above (e.g. through a symlinked
    dotfiles layout)
  - secret, session and container control sockets under `$XDG_RUNTIME_DIR` (gpg,
    ssh and keyring agents, the session bus, systemd, podman, docker)
- Sources and allowlist entries going through a symlink under `$HOME` are
  rejected, as are special files other than sockets.

### Network isolation

Every invocation gets a per-instance MITM proxy, and nothing else.

- The container has no network interface, only its loopback: nothing leaves it
  but through celily.
- A per-instance proxy, running inside the celily process
  ([proxelar](https://github.com/emanuele-em/proxelar)), enforces an HTTP
  host/path allowlist and injects authentication headers where configured. HTTPS
  and plain HTTP are allowed by separate rule types: a secret only crosses the
  network in cleartext if a plain HTTP rule says so. The container reaches it
  through `celily-relay` on its own loopback (HTTP_PROXY and HTTPS_PROXY), which
  passes each connection on through a mounted unix socket.
- No DNS in the container: names do not resolve there. Clients behind the proxy
  send it the names they connect to.
- Socket mounts, if any, are the other way out: to the one host service behind
  each, through celily, bytes only.

### Secrets

Authentication secrets (API keys, tokens) are resolved from Bitwarden via `rbw`
and injected as HTTP headers by the MITM proxy.

## Documentation

Full documentation lives in the man pages:

- `man/celily.1` -- CLI flags, mount security, environment handling, worktree
  mode
- `man/celily-config.5` -- config file schema, sections, profiles and fragments,
  merging rules, image requirements
