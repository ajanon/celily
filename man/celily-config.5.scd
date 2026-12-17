celily-config(5) "" "celily"

# NAME

celily-config - celily configuration file format

# DESCRIPTION

*celily*(1) is configured through TOML files.
All configuration files live under *$XDG_CONFIG_HOME/celily/*, which is always
blocked from bind-mounts (see *MOUNT SECURITY* in *celily*(1)).
There is no per-project configuration file. An unknown key, in any file
or table, is an error: a typo never silently falls back to a default.

# FILE LAYOUT

*$XDG_CONFIG_HOME/celily/profiles.toml*
	Required. Defines the profiles, and the directories they apply to
	(see *PROFILES* below).

*$XDG_CONFIG_HOME/celily/fragments/*_NAME_*.toml*
	Configuration fragments, with the schema described from *TOP-LEVEL
	KEYS* on. A fragment is never used on its own: profiles list the
	fragments they are made of.

# PROFILES

A profile is a named, ordered list of fragments. *celily* always runs
with exactly one profile; there is no implicit base configuration.
_profiles.toml_ holds two tables:

*[profiles]*
	Maps each profile name to the fragments it is made of, merged in
	list order. A profile lists at least one fragment, and each fragment
	at most once.

*[directories]*
	Maps directory paths to profile names. A path is absolute, or starts
	with *~/* (or is *~*), which expands to *$HOME*. *celily* matches the
	current working directory against these entries, and the longest
	matching path wins. The path _"/"_ matches every directory. Entries
	that cannot be resolved (e.g. a path on an unmounted drive) are skipped
	with a warning. Entries resolving to the same directory (_"~/work"_ and
	_"/home/me/work/"_, or through a symlink) must map to the same profile.
	When no entry matches, *celily* refuses to run: add an entry, or select
	a profile with *--profile*.

Example:
```
[directories]
"/" = "base"
"~/Projects" = "projects"
"~/Projects/work" = "work"

[profiles]
base = ["base"]
projects = ["base", "remote-docs", "pi-settings", "projects"]
work = ["base", "remote-docs", "pi-settings", "work"]
```

A command run in _~/Projects/work/celily_ uses the _work_ profile: it
merges _fragments/base.toml_, _fragments/remote-docs.toml_,
_fragments/pi-settings.toml_ and _fragments/work.toml_, in that order.
Profile names and fragment names do not collide: the _projects_ profile
lists a _projects_ fragment holding the settings only it uses.

Fragments do not include other fragments, and profiles do not include
other profiles: each profile spells out its whole list. Lists are only
ever extended (see *MERGING RULES*), so leaving a fragment out of a
profile is the way to keep its settings out.

*Errors*
	_profiles.toml_ is checked as a whole on every run, not only the
	selected profile. An empty fragment list, a fragment listed twice, an
	invalid fragment name (empty, containing / or \\, . or ..), a relative
	directory path (*~user/* included) and a directory mapped to an
	undefined profile are errors. Without
	*--profile*, so are two directories resolving to the same path with
	different profiles, whether they match the current directory or not.
	A fragment missing on disk is an error, whichever profile lists it.
	The merged profile must set _distro_.

# PRIORITY

Configuration is resolved in this order (lower overrides higher):

*1. Hardcoded defaults*

*2. Fragments of the profile*, in the order the profile lists them

*3. CLI arguments*

# SECURITY MODEL

All configuration lives in *$XDG_CONFIG_HOME/celily/*, a directory that is
never bind-mounted into containers or VMs. A compromised tool running
inside the container cannot read or modify configuration files. There
are no per-project config files, and there is no environment variable
that can redirect the configuration path.

Because the entire configuration tree is trusted, every field can be
set by any fragment without restriction. Lists are additive, maps are
merged (later keys take precedence), and scalars are overridden.

# MERGING RULES

The fragments of a profile are merged in list order, each over the
result of the previous ones, with the following rules:

*Scalars*
	The later fragment's value wins if present; otherwise the earlier
	value is kept.

*Lists*
	Lists are concatenated in fragment order. This applies to _mounts_,
	_volumes_, _proxy_, _network.allow_, _allowed_dirs_, _allowed_files_,
	_allowed_sockets_, _pass_env_, and _pre_run_ (a single script per
	fragment, collected into a list).

*Maps*
	Maps are merged; a later fragment's entries override earlier entries
	with the same key. This applies to _env_.

*Nested tables*
	Fields within _backend_, _limits_ and _worktree_ are merged
	field-by-field using the same scalar override rules.

# TOP-LEVEL KEYS

*distro* = _string_
	*Required*: one of the profile's fragments must set it. Distribution
	the image is based on. Supported distros:
	- *arch* (Arch Linux)

	Example: _distro = "arch"_

*image* = _string_
	LXD/Incus image alias or fingerprint to launch. Default: _celily_.

*vm* = _bool_
	Run as a VM instead of a container. Default: false.

*user* = _string_
	Non-root user created inside the container. Default: _dev_.

*container_uid* = _integer_
	UID assigned to the non-root user; used for idmaps. Default: 1000.

*container_gid* = _integer_
	GID assigned to the non-root user's primary group; used for idmaps.
	Default: 1000.

*security_nesting* = _bool_
	Enable LXD/Incus _security.nesting_ on the container. Required for
	snapd, Docker, and other tools that perform filesystem mounts inside
	the container. Ignored on VMs. Default: false.

*secure_boot* = _bool_
	Disable UEFI secure boot for VMs. Set to false when the image does not
	support secure boot (e.g. Arch Linux cloud images). Ignored on
	containers. Default: true. False sets _boot.mode_ (LXD) or
	_security.secureboot_ (Incus); true leaves them to the daemon.

# IMAGE REQUIREMENTS

*celily* does not build images. You are expected to provide your
own LXD/Incus image (built with *lxc publish*, a bash script, or any
automation tool) and point _image_ at its alias or
fingerprint.

The image must boot with systemd, and reach the _running_ state of
*systemctl is-system-running*: *celily* waits up to about 30 seconds
for it before running anything in the instance. A failed unit leaves
the system _degraded_, which is not ready either: *celily* then fails
with a timeout. *systemctl --failed* lists those units; mask them
(*systemctl mask*) when building the image, like _console-getty.service_
in the *images:archlinux* container image.

For network isolation to work, the image must include the
distribution's CA certificate trust infrastructure so that
*celily* can inject its per-instance MITM CA certificate once the
instance has booted.

*Arch Linux*

	Packages:
	- *ca-certificates*
	- *ca-certificates-utils*

*Debian / Ubuntu*

	Package:
	- *ca-certificates*

If the CA infrastructure is missing, *celily* fails at launch
when it cannot inject the MITM certificate into the image.
This is a hard requirement; there is no way to disable
network isolation.

Names do not resolve in the instance: *celily* runs no DNS there,
and leaves the image's resolver as it is. Clients using
the HTTP proxy send it the names they connect to: they do not need to
resolve them. A *systemd-resolved* in the image says the network is
down, and lookups fail at once.

# RUNTIME SETTINGS

Settings for *celily*(1). All fields are optional.

*pre_run* = _string_
	Inline script run as the container user before the command being run
	(or the shell, if no arguments are given). The script is written to a temp file
	and executed, so any shebang is honored -- *#!/usr/bin/env python3*
	works as well as plain shell. The same environment variables as the main
	command are set (including proxy vars, _[env]_,
	_[pass_env]_, and *HOME*).

	The script never touches the command's stdin and stdout, and never runs
	in a terminal: its stdin is empty (*/dev/null*) and its stdout goes to
	the stderr of *celily*, like its stderr. Input meant for the command,
	or its piped output, stays intact.

	Each fragment sets at most one script. Merging does not replace it:
	the scripts of all the profile's fragments run, in fragment order,
	each as its own executable. The first non-zero exit stops the
	remaining scripts and aborts the run.

	Use for per-run setup that needs to happen before the command executes:
	refreshing credentials from a host-mounted socket, running a health
	check, pre-warming a cache. An empty or whitespace-only value is
	treated as not set. The exit code of the script determines whether
	the run proceeds or aborts.

	Example:
```
pre_run = '''
curl -s --unix-socket /tmp/agent.sock http://localhost/refresh
'''
```

*project_target* = _string_
	Target path inside the container for the project bind-mount. A leading
	*~* expands to the container home directory. Absolute paths and paths
	outside the container home are allowed -- the container is ephemeral --
	under the rules of a *[[mounts]]* _target_. This
	also sets the working directory for the command run inside the container.
	Default: *~/project*.

	Example: _project_target = "~/src"_ mounts the host CWD at
	*/home/dev/src* and sets the working directory to the same path.

*mount_project* = _bool_
	When *true*, the current working directory (project directory)
	is bind-mounted into the container. When *None* (not set),
	the project directory is not mounted unless worktree mode is active.
	Defaults to not mounted. Worktree mode (*--worktree*) always
	mounts the project directory regardless of this setting.
	Set to *false* to explicitly disable (though worktree mode still
	overrides).

*allowed_dirs* = _[paths]_
	Directory paths that may be bind-mounted. A leading *~* expands to
	the host home directory. Every mount source (including the current working
	directory) must be under the current user's *$HOME*, and must be an
	exact match for an entry in this list. Subtree matching is intentionally
	rejected -- only explicitly listed directories can be mounted. An entry
	that goes through a symlink under *$HOME* is an error: sandbox output (a
	worktree commit, checked out on the host) can carry symlinks, and the
	next run would follow one. Missing entries are skipped with a warning.

*allowed_files* = _[paths]_
	File paths that may be bind-mounted. A leading *~* expands to the
	host home directory. Same security model as _allowed_dirs_: exact
	match only, must be under *$HOME*. A path is listed in one allowlist
	only, the one of its type: in two, it is an error.

*allowed_sockets* = _[paths]_
	Unix socket paths that may be mounted, that is forwarded (see
	*[[mounts]] SECTION*). A leading *~* expands to the host home directory.
	Exact match only, under *$HOME* or *$XDG_RUNTIME_DIR* (falling back to
	*/run/user/<uid>*). A socket is more than a file: it lets the sandbox
	talk to a host service as you.

All three default to empty: nothing can be mounted, the project included,
and an instance that mounts nothing needs none.

*pass_env* = _[strings]_
	Names of host environment variables to forward into the container.
	Overrides static _env_ entries for the same key.

*env* = _{ key = "value" }_
	Static environment variables set for every command run inside the container.
	See *[env] SECTION* below.

*secret_provider* = _string_
	Name of the active secret provider. Available providers:
	- *rbw* -- Bitwarden CLI (requires *rbw*(1) installed and vault unlocked).

	If absent, secrets are not resolved. When a network allow rule references
	an _auth.secret_ without a configured provider, *celily* exits
	with an error.

# [[proxy]] SECTION

Array of proxy devices that expose host Unix sockets inside the
instance. Each entry maps to an LXD/Incus *proxy* device (see
*lxc*(1) *device add proxy*).

*Forbidden paths:* Certain paths are permanently blocked regardless
of ownership: the paths forbidden to mounts (see *[[mounts]] SECTION*),
*~/.ssh/* and *~/.gnupg/* among them (agent and ControlMaster sockets),
and under *$XDG_RUNTIME_DIR*:
*ssh-agent.socket*, *gnupg/*, *keyring/*, *rbw/*, *gcr/*, *p11-kit/*,
*systemd/*, *podman/*, *docker.sock*, and *bus*. These directories and
sockets grant access to secrets, session control, or container
management and cannot be proxied.

*Boundary:* The socket path must be under *$HOME* or
*$XDG_RUNTIME_DIR* (falling back to */run/user/<uid>*). It must not go
through a symlink under *$HOME*. The resolved path is the one handed to
LXD/Incus.

*connect* = _string_ (required)
	Host-side socket path in LXD/Incus proxy format. Only *unix:*
	sockets are supported (e.g. *unix:/run/user/1000/sock*, no
	abstract sockets).

*listen* = _string_ (required)
	Container-side listen path in LXD/Incus proxy format (e.g.
	*unix:/run/sock*).

*mode* = _string_ (optional)
	File mode for the socket inside the container (e.g. *"0644"*).
	Default: *"0600"*.

The proxy always runs as the current host user and owns the socket as the
container user.

Example (notifications via xdg-dbus-proxy):
```
[[proxy]]
connect = "unix:/run/user/1000/dbus-notifications.sock"
listen = "unix:/run/dbus-notifications.sock"
```

# [worktree] SECTION

Worktree mode configuration. Worktree mode is activated by passing
*--worktree* _NAME_ on the CLI (see *WORKTREE MODE*
in *celily*(1)). This section configures its behaviour.
All fields are optional.

*user_name* = _string_
	Git user.name for commits made in worktree mode. Falls back to the
	host project's git config when *None*.

*user_email* = _string_
	Git user.email for commits made in worktree mode. Falls back to the
	host project's git config when *None*.

# [backend] SECTION

Instance backend selection and LXD/Incus daemon configuration.

*kind* = _string_
	Which backend to use for managing instances and network isolation.
	Supported values:
	- *"lxd"* -- Use *lxc*(1) (LXD daemon). Default.
	- *"incus"* -- Use *incus*(1) (Incus daemon).

*project* = _string_
	LXD/Incus project name that all *lxc*(1) / *incus*(1) commands are
	scoped to (via *--project*). When absent, the daemon's current
	default project is used. An existing project is used as-is; a missing
	one is created on first use, with _features.images_ enabled. A
	restricted client certificate (*incus-user* provisions those)
	cannot create projects: pre-create the project and grant the
	certificate access to it. Optional.

	Example: _project = "celily"_.

*pool* = _string_
	Name of the storage pool used for the instance's root disk device,
	and where _[[volumes]]_ are looked up.
	Applies to both containers and VMs. Instances are created without any
	LXD/Incus profile (*--no-profiles*), so the pool is never taken from
	one: the root disk is created on this pool, with the size from
	_[limits]_. Default: *"default"*.

	Example: _pool = "zfs"_.

# [limits] SECTION

Resource limits for *celily*(1). All fields are optional.

*cpu* = _integer_
	Number of vCPUs. Default: 2.

*memory* = _string_
	Memory limit (e.g. *4GiB*). Default: *4GiB*.

*disk* = _string_
	Root disk size (e.g. *4GiB*). Default: *4GiB*.

*processes* = _integer_
	Maximum number of processes; *-1* for unlimited. Default: 1024.
	Containers only. Ignored with a warning on VMs.

	Setting *-1* removes fork-bomb protection. A malicious tool inside
	the container can launch a DoS attack against other hosts (see
	*NETWORK SECURITY* in *celily*(1)).

*disk_priority* = _integer_
	Disk I/O priority (0--10, 0 = lowest priority). Containers only. Ignored on VMs.

*memory_enforce* = _string_
	Memory enforcement (*soft* or *hard*). Containers only. Ignored on VMs.

# [[mounts]] SECTION

Array of mounts added to every container: host directories and files,
bind-mounted read-only (see *Read-only mounts* in *celily*(1)), and host
unix sockets, forwarded (see *Sockets* below). The type is the one on disk,
and picks the allowlist the source must be in.
*All mount sources must be under the current user's $HOME directory (or,
for a socket, under $XDG_RUNTIME_DIR) and must match an entry (exact
match) in the allowlist of their type:* _allowed_dirs_, _allowed_files_
or _allowed_sockets_. *$HOME*, *$XDG_CONFIG_HOME*, *~/.local*, and *~/.local/share* are
permanently forbidden (exact match only -- children can be mounted).
*$XDG_CONFIG_HOME/celily*, *~/.ssh*, *~/.gnupg*, and
*~/.local/share/keyrings* are permanently forbidden along with everything
underneath them and every directory containing them, regardless of the
allowlists. So are these, under *$XDG_RUNTIME_DIR*: *ssh-agent.socket*,
*gnupg/*, *keyring/*, *rbw/*, *gcr/*, *p11-kit/*, *systemd/*, *podman/*,
*docker.sock*, and *bus* (exact match): secrets, session control and
container management.

*source* = _path_ (required)
	Host directory, file or unix socket to mount. A leading *~* expands to
	the host home directory. The resolved path must be listed exactly in
	_allowed_dirs_ (for directories), _allowed_files_ (for files) or
	_allowed_sockets_ (for sockets).

*target* = _path_ (required)
	Mount point inside the container. A leading *~* expands to the container
	home directory (_/home/_*user* or _/root_ with *--root*). Once expanded,
	it must be absolute, without *..*, and clear of */run/celily*, celily's
	directory in the instance: neither in it nor above it.

*max_connections* = _integer_ (optional, sockets only)
	Connections forwarded at once, 1 to 64. Past it, the instance's new
	connections are closed as they come, until one ends. Each costs *celily*
	two file descriptors and the host service a client: lower it to keep a
	sandbox from tying up the service. Default: 64. An error on a
	directory or a file.

Example:
```
[[mounts]]
source = "~/.pi"
target = "~/.pi"

[[mounts]]
source = "~/Projects/client"
target = "/mnt/client"
```

*Sockets*

A host unix socket is not bind-mounted: *celily* listens on a socket of
its own, in the directory it mounts at */run/celily/sockets*, and makes
the target a symlink to it. For each connection the instance makes there,
*celily* connects to the source, by path, and passes bytes both ways. A
restarted service is found again; a service started by systemd socket
activation starts on the first connection. Any process of the instance
can connect, _max_connections_ at once at most. The target must not exist
in the instance.

The host service sees *celily*, that is you, as its client: a socket lets
the sandbox act as you towards that service, within what the service
allows. Prefer a socket that filters, such as *xdg-dbus-proxy*(1) in
front of the session bus, to the service's own.

Bytes only: file descriptors are never passed, either way. Protocols
that pass them (Wayland, PipeWire, D-Bus calls carrying fds) fail. D-Bus
clients authenticate with the uid they run as in the instance, which the
bus compares to its peer's, yours: run the client as a user whose uid,
_container_uid_, is yours on the host.

The socket is resolved again for each connection, after *celily* checked
it once at start: a host process replacing it in between is trusted.

Example, notifications through *xdg-dbus-proxy*(1) listening at
*$XDG_RUNTIME_DIR/dbus-notifications.sock* on the host:
```
allowed_sockets = ["/run/user/1000/dbus-notifications.sock"]

[[mounts]]
source = "/run/user/1000/dbus-notifications.sock"
target = "/run/dbus-notifications.sock"
max_connections = 4
```

# [[volumes]] SECTION

Array of custom storage volumes attached to every instance: storage that
outlives the instance without being on the host filesystem. A volume has
its own size and snapshots (see *lxc storage volume*), out of the
instance's reach. Bind mounts being read-only, volumes are the only
storage a sandbox writes that outlives it: what it writes there never
lands in *$HOME*, and the volume's size bounds it.

*celily* neither creates nor deletes volumes. Create them in _pool_, and
in _project_ if set (see *[backend] SECTION*), before the first run.
Deleting the instance leaves them untouched.

*name* = _string_ (required)
	Name of the volume in _pool_.

*target* = _path_ (required)
	Mount point inside the instance. A leading *~* expands to the container
	home directory (_/home/_*user* or _/root_ with *--root*). Same rules as
	a *[[mounts]]* _target_.

*access* = _string_ (optional)
	Set to *"readwrite"* for read-write access. Default: *"readonly"*.

A volume is shared by every instance it is attached to: what one sandbox
writes, the next one reads. Attach it in a fragment that only the
profiles sharing it list, not in one that every profile lists.

Example, a coding agent's session history with daily snapshots kept four
weeks. Create the volume:
```
lxc storage volume create --project celily default pi-sessions-work \\
    size=1GiB snapshots.schedule=@daily snapshots.expiry=4w
```

Attach it in a fragment:
```
[[volumes]]
name = "pi-sessions-work"
target = "~/.pi/agent/sessions"
access = "readwrite"
```

A new volume's root directory usually belongs to root. Make it writable
for the container user once, while an instance has it attached:
```
lxc exec --project celily INSTANCE -- \\
    chown 1000:1000 /home/dev/.pi/agent/sessions
```

# [network] SECTION

Network isolation is mandatory. Every *celily* instance is created
without any network interface, only its loopback. Its one way out is a
per-instance HTTP proxy, running inside the *celily* process, that
enforces the allowlist.

- An HTTP forward proxy runs inside the *celily* process on the host.
	It has no network address: *celily-relay*, run as root in the
	container, listens on its loopback and passes what it gets to
	*celily* through a unix socket, in a read-only mount at
	_/run/celily/sockets_. The container uses _127.0.0.1_ port 34975
	as an explicit HTTP forward proxy.
- *HTTP_PROXY*, *HTTPS_PROXY*, *NO_PROXY* (and their lowercase forms,
	which curl reads), *NODE_USE_ENV_PROXY* and *NODE_USE_SYSTEM_CA*
	environment variables are forcibly injected into the container at
	the highest priority -- they cannot be overridden by *--env* or
	config. They are a convenience, not the boundary: a process can drop
	them, and the instance still has no network interface. *NO_PROXY*
	lists the instance's loopback (_localhost,127.0.0.1,::1,[::1]_): the
	proxy runs on the host, where loopback is the host's.
- A per-instance CA certificate is pushed into the container so
	TLS-terminated connections through the proxy are trusted.

If the agent ignores the proxy environment variables and attempts
a direct connection, there is no interface to make it through. The
proxy is the only working path to HTTP/HTTPS.

A CONNECT tunnel through the proxy must carry TLS or HTTP: any other
tunnel (SSH, for example) is closed, whatever its target.

There is no DNS in the instance: no name resolves there,
whatever the rules. The proxy resolves the hosts of allowed requests
on the host.

*Note:* rules use exact hostname matching.
Subdomains do not inherit rules from their parent domain.
For example, allowing *example.com* does not match
*api.example.com* -- each subdomain must have its own
allow rule.

## [[network.allow]]

Array of allowed hosts and paths.
Any request not matching an allow rule is blocked with HTTP 403.
Rules are matched in config-file order; first match wins. For
overlapping _path_prefixes_ values on the same host, put
more-specific rules first.

*type* = _string_ (required)
	Rule type. Supported values:
	- *"https"* -- HTTPS host rules (see below). Enforced by the per-instance proxy.
	- *"http"* -- Plain HTTP host rules, same keys. Enforced by the per-instance proxy.

*HTTP rules* (type = "https" or "http")

An *https* rule matches only HTTPS requests: TLS from the container to
the proxy, then verified TLS from the proxy to the host. An *http* rule
matches only plain HTTP requests, which leave the host unencrypted --
including the header of _auth_, if set. Allowing both takes two rules.

*host* = _string_ (required)
	Hostname to allow (e.g. *api.example.com*). Matched,
	case-insensitively, against the host the request is sent to: the
	proxy connects to the host it checked. A port is an error here: list
	it in _ports_.

*ports* = _[integers]_ (optional)
	Ports the rule allows (e.g. _[443, 8443]_), matched against the port
	the request is sent to; a URL without a port goes to the default
	port of its scheme. When absent, only that default port is allowed:
	_[443]_ for *https*, _[80]_ for *http*. An empty list is an error.

*path_prefixes* = _[strings]_ (required)
	Path prefixes to restrict the rule to (e.g. _["/v2"]_). _["/"]_
	allows every path: allowing a whole host is a choice to write
	down, especially with _auth_, which then reaches every endpoint of
	the host, any that echoes request headers included. Every prefix
	starts with _/_. A missing key or an empty list is an error.
	A prefix matches whole path segments -- _/v2_ matches _/v2_ and
	_/v2/foo_ but not _/v20_, and _/v2/_ matches only below _/v2_. The
	rule matches if the request path starts with any of the listed
	prefixes. Unless the list holds _/_, a path with a segment that a
	server could read as _._ or _.._ never matches, since it could
	resolve outside the prefix: even percent-encoded (_%2e%2e_),
	delimited by _%2f_ or a backslash, or followed by _;parameters_.
	Neither does a path still holding a _%_ once decoded (_%252e_).

*methods* = _[strings]_ (optional)
	Allowed HTTP methods (e.g. _["GET", "HEAD"]_). When absent,
	defaults to _["GET", "HEAD"]_. When present, only requests whose method
	appears in the list match the rule -- other methods fall through
	to the next rule or the default deny. An empty list is an error.
	A request carrying *X-HTTP-Method-Override*, *X-HTTP-Method* or
	*X-Method-Override* is refused (403), whatever the rules: some servers
	would serve that method instead of the one checked. A _\_method_
	parameter in the query or a form body does the same on some
	frameworks, and is not checked: allow *POST* only where that is
	acceptable.

Example with non-default methods:
```
[[network.allow]]
type = "https"
host = "api.example.com"
path_prefixes = ["/"]
methods = ["GET", "HEAD", "POST", "PUT"]
```

*HTTP auth sub-table* (optional, on HTTP [[network.allow]])

When present, the specified HTTP header is injected by the proxy on
matching requests. The secret never appears in the container's
environment.

*secret* = _string_ (required)
	Name of an *rbw*(1) item to resolve.

*header* = _string_ (required)
	HTTP header name to inject (e.g. *Authorization*, *x-api-key*).

*prefix* = _string_ (optional)
	Prepended to the resolved secret value. For
	*Authorization: Bearer <key>*, set _prefix = "Bearer "_.
	Omit for headers expecting the bare key.

*HTTP headers table* (optional, on HTTP [[network.allow]])

When present, the specified static HTTP headers are injected by the proxy
on matching requests. Values are plain text (no secret resolution).

_key_ = _value_
	Each key is an HTTP header name (e.g. *X-Custom-ID*) and the value
	is its literal string. Use this for headers that do not need secret
	resolution. For secret-backed injection, use _auth_.

*HTTP quota sub-table* (optional, on HTTP [[network.allow]])

When present, requests matching this allow rule are counted against a
request quota with a fixed time window. Exceeded quotas return HTTP 429.
Quotas use fixed time buckets aligned to wall clock -- the counter
resets when the bucket rolls over.

*max_requests* = _integer_ (required)
	Maximum number of HTTP requests allowed in the time window. Must be > 0.

*window* = _string_ (required)
	Time window duration, a whole number of seconds, at least *1s*. Accepts
	compact forms like *1h*, *30m*, *86400s*, *7d* as well as long forms
	(*1hour 30min*), combined units (*2h 15m*), and fractional values (*1.5h*).
	Suffixes: *ns*, *us/µs*, *ms*, *s/sec*, *m/min*,
	*h/hr*, *d/day*, *w/week*, *M/month*, *y/year* (and their plural/long
	variants). See https://github.com/chronotope/humantime for the entire rules.

Example:
```
[[network.allow]]
type = "https"
host = "api.openai.com"
path_prefixes = ["/v1"]
quota = { max_requests = 1000, window = "1h" }
```

A whole section:
```
[network]

[[network.allow]]
type = "https"
host = "api.github.com"
path_prefixes = ["/repos/example"]
methods = ["GET", "HEAD"]

[[network.allow]]
type = "https"
host = "api.openai.com"
path_prefixes = ["/v1"]
headers = { "User-Agent" = "celily/1.0" }
auth = { secret = "openai-api-key", header = "Authorization", prefix = "Bearer " }
quota = { max_requests = 1000, window = "1h" }

[[network.allow]]
type = "https"
host = "docs.github.com"
path_prefixes = ["/"]

[[network.allow]]
type = "http"
host = "cache.example.internal"
path_prefixes = ["/"]
ports = [8080]
```

# [env] SECTION

Static environment variables set for every command run inside the container.
CLI *--env* overrides take precedence.

Example:
```
[env]
CARGO_TERM_COLOR = "always"
```

# ENVIRONMENT

*XDG_CONFIG_HOME*
	Configuration directory. Defaults to *$HOME/.config* if unset.
	celily reads all configuration from *$XDG_CONFIG_HOME/celily/*.

*XDG_RUNTIME_DIR*
	Required. Holds the per-instance proxy CA, in a private directory
	removed when *celily* exits.

*HOME*
	Home directory. Used as the base for forbidden path checks in
	mount validation and as the default for XDG directories above.

# SEE ALSO

*celily*(1)
