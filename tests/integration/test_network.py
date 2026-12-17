"""Network isolation, seen from both ends: curl in the instance, and a
server on the host recording what the proxy let through.

Plain HTTP only for now: the proxy trusts the web PKI only upstream, so
an HTTPS server of our own would need a certificate it does not accept.
"""

import shutil
from pathlib import Path

import pytest

from servers.http import BODY

STUBS = Path(__file__).parent / "stubs"

# The proxy's answer to a request no rule allows.
BLOCKED = "Blocked by network policy\n"

# The item stubs/rbw.sh knows, and its made-up secret: keep them in sync.
SECRET_NAME = "foo"
SECRET = "celily-it-secret-5c2e9a"

# CONNECT through the proxy, then send what is neither TLS nor HTTP (an
# SSH banner). Prints the proxy's answer, then whatever comes back until
# the tunnel closes.
RAW_TUNNEL = r"""
proxy=${HTTPS_PROXY#http://}
exec 3<>"/dev/tcp/${proxy%:*}/${proxy##*:}"
printf 'CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n' "$1" "$1" >&3
IFS= read -r -t 10 line <&3
printf '%s\n' "${line%$'\r'}"
printf 'SSH-2.0-celily-it\r\n' >&3
timeout 10 cat <&3
"""


def http_rule(server, **keys):
    return {
        "type": "http",
        "host": server.host,
        "ports": [server.port],
        "path_prefixes": ["/"],
        **keys,
    }


def curl(url):
    """argv: GET `url` with curl, through the proxy celily set in the
    environment. Prints the body, then the status on a line of its own."""
    return [
        "curl",
        # The servers are on the host's loopback, which celily's no_proxy
        # sends to the instance's own.
        "--noproxy",
        "",
        "--silent",
        "--show-error",
        "--max-time",
        "30",
        "--write-out",
        "\n%{http_code}",
        url,
    ]


def response(result):
    """(status, body) from the output of curl()."""
    assert result.returncode == 0, "curl failed, or celily did"
    body, _, status = result.stdout.rpartition("\n")
    return int(status), body


@pytest.mark.parametrize(
    "rule_host", [None, "127.0.0.2"], ids=["no-rule", "other-host"]
)
def test_unlisted_host_is_blocked(celily, http_server, rule_host):
    if rule_host:
        # Everything but the host matches the request.
        rule = http_rule(http_server) | {"host": rule_host}
        celily.fragment = {"network": {"allow": [rule]}}

    result = celily.run("--", *curl(http_server.url("/blocked")))

    # The proxy's own answer: a client going around it would leave the
    # server untouched too.
    assert response(result) == (403, BLOCKED)
    assert http_server.connections == []


def test_listed_host_is_reached(celily, http_server):
    celily.fragment = {"network": {"allow": [http_rule(http_server)]}}

    result = celily.run("--", *curl(http_server.url("/allowed")))

    assert response(result) == (200, BODY)
    assert [(r.method, r.path) for r in http_server.requests] == [("GET", "/allowed")]


@pytest.fixture
def rbw_stub(celily):
    shutil.copy(STUBS / "rbw.sh", celily.bin / "rbw")


def test_auth_secret_is_injected(celily, http_server, rbw_stub):
    auth = {"secret": SECRET_NAME, "header": "Authorization", "prefix": "Bearer "}
    celily.fragment = {
        "secret_provider": "rbw",
        "network": {"allow": [http_rule(http_server, auth=auth)]},
    }

    # The instance's environment goes to stderr, with celily's log.
    result = celily.run(
        "--", "sh", "-c", 'env >&2 && exec "$@"', "sh", *curl(http_server.url("/"))
    )

    assert response(result) == (200, BODY)
    [request] = http_server.requests
    assert request.headers.get_all("Authorization") == [f"Bearer {SECRET}"]
    # Only the proxy has it: not the instance, not celily's log.
    assert "http_proxy=" in result.stderr, "the environment was not printed"
    assert SECRET not in result.stderr


def test_raw_tunnel_is_closed(celily, http_server):
    """Regression: the proxy used to forward a CONNECT tunnel carrying
    neither TLS nor HTTP to its target, any host and port (SSH out)."""
    # The target is allowed (an https rule: HTTPS is what CONNECT carries),
    # and the tunnel is closed anyway. With the target in no rule, a fix
    # that only checked the rules would pass too.
    rule = http_rule(http_server) | {"type": "https"}
    celily.fragment = {"network": {"allow": [rule]}}
    target = f"{http_server.host}:{http_server.port}"

    result = celily.run("--", "bash", "-c", RAW_TUNNEL, "bash", target)

    # It reached the proxy, which answered the CONNECT.
    assert result.stdout.startswith("HTTP/1."), "no answer to the CONNECT"
    assert http_server.connections == []


# The instance's own loopback, by every name celily's no_proxy lists.
LOOPBACK = ["localhost", "127.0.0.1", "[::1]"]

# curl's exit code when nothing listens: what a client going direct to
# the instance's own loopback gets, where the proxy would answer 403.
CURL_COULDNT_CONNECT = 7


def test_loopback_skips_the_proxy(celily):
    """The proxy is on the host: loopback through it would be the host's,
    never the instance's."""
    script = r"""
for host in "$@"; do
    curl --silent --max-time 10 --output /dev/null "http://${host}:1/"
    printf '%s %s\n' "${host}" "$?"
done
"""

    result = celily.run("--", "bash", "-c", script, "bash", *LOOPBACK)

    assert result.returncode == 0
    assert result.stdout.splitlines() == [
        f"{host} {CURL_COULDNT_CONNECT}" for host in LOOPBACK
    ]


def test_loopback_is_the_only_interface(celily):
    """Nothing leaves the instance but through celily's sockets: there is
    no network interface to send through."""
    # The interfaces of the network namespace sysfs was mounted in: the
    # instance's.
    result = celily.run("--", "ls", "/sys/class/net")

    assert result.returncode == 0
    assert result.stdout.split() == ["lo"]


# What the instance sees of celily's sockets: lists them, and writes next to
# them. One line each.
SOCKETS = r"""
echo $(ls -A /run/celily/sockets)
echo $(touch /run/celily/sockets/x 2>&1)
"""


def test_the_sockets_mount_is_read_only(celily):
    result = celily.run("--", "bash", "-c", SOCKETS)

    assert result.returncode == 0, "celily failed"
    listing, touch = result.stdout.splitlines()
    # The socket only: on the host, the CA key is one directory up.
    assert listing == "http.sock"
    assert touch.endswith("Read-only file system"), touch
