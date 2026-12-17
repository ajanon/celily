"""Socket mounts: a host unix socket, forwarded into the instance, seen
from both ends: curl in the instance, and a server on the host."""

import pytest

from servers.http import BODY, serve_http_unix

# Outside the home, in directories the image may not have: celily creates
# them, and the instance's user must be able to go through them.
TARGET = "/run/user/1000/celily-it.sock"


def curl_unix(socket, path):
    """argv: GET `path` over the unix socket `socket`, not through the
    proxy. Prints the body."""
    return [
        "curl",
        "--noproxy",
        "*",
        "--silent",
        "--show-error",
        "--max-time",
        "30",
        "--unix-socket",
        socket,
        f"http://celily-it{path}",
    ]


@pytest.fixture
def host_socket(celily):
    """(path, server): an HTTP server on a unix socket in the home. Not in
    the runtime directory: it must be empty after the run."""
    path = celily.home / "celily-it.sock"
    with serve_http_unix(path) as server:
        yield path, server


def test_socket_is_forwarded(celily, host_socket):
    path, server = host_socket
    celily.fragment = {
        "allowed_sockets": [str(path)],
        "mounts": [{"source": str(path), "target": TARGET}],
    }

    # As the instance's user, not root: the parents celily made are 0755.
    result = celily.run("--", *curl_unix(TARGET, "/forwarded"))

    assert result.returncode == 0, "curl failed, or celily did"
    assert result.stdout == BODY
    assert [(r.method, r.path) for r in server.requests] == [("GET", "/forwarded")]


def test_existing_target_is_refused(celily, host_socket):
    path, server = host_socket
    celily.fragment = {
        "allowed_sockets": [str(path)],
        # In every image: the build's useradd writes it. Not /etc/hostname:
        # LXD's Arch image has none. A socket mount replaces nothing.
        "mounts": [{"source": str(path), "target": "/etc/passwd"}],
    }

    result = celily.run("--", "true")

    assert result.returncode != 0
    assert "failed to link a socket mount" in result.stderr
    assert server.requests == []
