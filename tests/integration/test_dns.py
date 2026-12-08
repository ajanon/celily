"""DNS filtering, seen from both ends: getent in the instance, and a
resolver on the host (celily's `dns_upstream`) recording what reached it.

The instance resolves the way a program does: glibc, then the guest's
resolver, then celily-relay on the guest's loopback, then celily's DNS
filter, over `lxc exec`.
"""

from servers.dns import ADDRESS, MANY_ADDRESSES

# Under .test (RFC 2606): no real resolver knows these names.
ALLOWED = "allowed.celily-it.test"
BLOCKED = [
    "blocked.celily-it.test",
    # Names match exactly: a rule for a name allows none below it.
    f"sub.{ALLOWED}",
]

# getent's exit code for a name that did not resolve.
GETENT_NOT_FOUND = 2

# Prints each name, getent's exit code, and the first address it got.
RESOLVE = r"""
for name in "$@"; do
    address=$(getent ahostsv4 "${name}")
    printf '%s %s %s\n' "${name}" "$?" "${address%% *}"
done
"""


def resolve(celily, *names):
    """{name: (getent's exit code, first address)}, resolved in the
    instance."""
    result = celily.run("--", "bash", "-c", RESOLVE, "bash", *names)
    assert result.returncode == 0, "celily failed"
    lines = [line.split(" ") for line in result.stdout.splitlines()]
    return {name: (int(code), address) for name, code, address in lines}


def test_only_rule_hosts_resolve(celily, dns_server):
    # No request is made: the rule is there for its host.
    rule = {"type": "https", "host": ALLOWED}
    celily.fragment = {"network": {"dns_upstream": dns_server.address, "allow": [rule]}}

    resolved = resolve(celily, ALLOWED, *BLOCKED)

    # The positive control: names do reach the upstream through celily.
    assert resolved[ALLOWED] == (0, ADDRESS)
    for name in BLOCKED:
        assert resolved[name] == (GETENT_NOT_FOUND, ""), name
    # The property itself: getent cannot tell NXDOMAIN from a failure,
    # the upstream can tell what was sent to it.
    assert dns_server.names == {ALLOWED}
    # Through the relay: celily forwards its queries over TCP.
    assert {transport for _, transport in dns_server.queries} == {"tcp"}


def test_large_answers_arrive_whole(celily, dns_server):
    """The relay sends an answer on as it came, whatever its size: it
    listens on UDP only, a truncated answer could not be asked again over
    TCP."""
    rule = {"type": "https", "host": ALLOWED}
    celily.fragment = {"network": {"dns_upstream": dns_server.address, "allow": [rule]}}
    dns_server.large.add(ALLOWED)

    result = celily.run("--", "getent", "ahostsv4", ALLOWED)

    assert result.returncode == 0, "the name did not resolve"
    addresses = {line.split()[0] for line in result.stdout.splitlines()}
    assert addresses == set(MANY_ADDRESSES)


def test_the_relay_is_the_only_dns_server(celily):
    """No other way out for names: the bridge advertises no DNS server,
    over DHCP or router advertisements."""
    result = celily.run("--", "resolvectl", "dns")

    assert result.returncode == 0, "celily failed"
    # "Global: 127.0.0.1", then "Link 2 (eth0):" and nothing after.
    servers = {
        server
        for line in result.stdout.splitlines()
        for server in line.partition(":")[2].split()
    }
    assert servers == {"127.0.0.1"}
