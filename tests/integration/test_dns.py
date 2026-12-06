"""DNS filtering, seen from both ends: getent in the instance, and a
resolver on the host (celily's `dns_upstream`) recording what reached it.

The instance resolves the way a program does: glibc, then the guest's
resolver, then the bridge's dnsmasq, then celily's DNS proxy.
"""

from servers.dns import ADDRESS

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


def test_truncated_answer_is_retried_over_tcp(celily, dns_server):
    """A UDP answer too big for its datagram comes back truncated: the
    client asks again over TCP, and that query has to make it through."""
    rule = {"type": "https", "host": ALLOWED}
    celily.fragment = {"network": {"dns_upstream": dns_server.address, "allow": [rule]}}
    dns_server.truncated.add(ALLOWED)

    resolved = resolve(celily, ALLOWED)

    assert resolved[ALLOWED] == (0, ADDRESS)
    assert (ALLOWED, "tcp") in dns_server.queries
