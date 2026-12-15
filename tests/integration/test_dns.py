"""DNS filtering, seen from both ends: getent in the instance, and a
resolver on the host (celily's `dns_upstream`) recording what reached it.

The instance resolves the way a program does: glibc, then the guest's
resolver, then celily-relay on the guest's loopback, then celily's DNS
filter, over a mounted unix socket.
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

# curl's exit code when nothing listens. A connection the DNS filter served
# would time out instead: it reads the request as the start of a frame.
CURL_COULDNT_CONNECT = 7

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


# What the instance sees of celily's sockets: lists them, writes next to
# them, and connects to the DNS socket once more.
SOCKETS = r"""
echo $(ls -A /run/celily/sockets)
touch /run/celily/sockets/x 2>&1
curl --silent --max-time 10 --unix-socket /run/celily/sockets/dns.sock http://celily/
printf 'curl %s\n' "$?"
"""


def test_the_sockets_mount_is_read_only_and_served_once(celily):
    result = celily.run("--", "bash", "-c", SOCKETS)

    assert result.returncode == 0, "celily failed"
    listing, touch, connect = result.stdout.splitlines()
    # The sockets only: on the host, the CA key is one directory up.
    assert listing == "dns.sock http.sock"
    assert touch.endswith("Read-only file system"), touch
    # The relay's connection is the only one served.
    assert connect == f"curl {CURL_COULDNT_CONNECT}"
