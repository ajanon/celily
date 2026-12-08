"""A DNS server on the host, recording what reaches it."""

import contextlib
import errno
import socketserver
import threading

import dns.message
import dns.query
import dns.rdatatype
import dns.rrset

# What the DNS server answers to every A query. TEST-NET-1 (RFC 5737): no
# other resolver answers it for a name of ours.
ADDRESS = "192.0.2.1"

# What it answers instead for the names in `large`: about 2 KB, past what
# UDP carries without EDNS (512 B), and past the usual EDNS size (1232 B).
MANY_ADDRESSES = [f"192.0.2.{i}" for i in range(1, 121)]


class _UdpHandler(socketserver.BaseRequestHandler):
    def handle(self):
        wire, sock = self.request
        response = self.server.dns.answer(dns.message.from_wire(wire), "udp")
        sock.sendto(response.to_wire(), self.client_address)


class _TcpHandler(socketserver.BaseRequestHandler):
    def handle(self):
        # Until the client closes: celily keeps its connections open.
        while True:
            try:
                query, _ = dns.query.receive_tcp(self.request)
            except (EOFError, ConnectionError):
                return
            dns.query.send_tcp(self.request, self.server.dns.answer(query, "tcp"))


class _UdpServer(socketserver.ThreadingUDPServer):
    daemon_threads = True


class _TcpServer(socketserver.ThreadingTCPServer):
    daemon_threads = True


class DnsServer:
    """Answers every A query with ADDRESS, any other type with no record,
    and records every query as (name, "udp" or "tcp"). UDP and TCP on the
    same port: the transport tells which way a query came.

    The names in `large` get MANY_ADDRESSES instead of ADDRESS."""

    def __init__(self):
        self.queries = []
        self.large = set()
        # UDP on any free port, then TCP on the same one.
        while True:
            udp = _UdpServer(("127.0.0.1", 0), _UdpHandler)
            try:
                tcp = _TcpServer(udp.server_address, _TcpHandler)
            except OSError as e:
                udp.server_close()
                if e.errno != errno.EADDRINUSE:
                    raise
                continue
            break
        self._servers = [udp, tcp]
        for server in self._servers:
            server.dns = self

    @property
    def address(self):
        """As celily's `dns_upstream` takes it."""
        host, port = self._servers[0].server_address
        return f"{host}:{port}"

    @property
    def names(self):
        """Every name queried, whatever the type and transport."""
        return {name for name, _ in self.queries}

    def answer(self, query, transport):
        question = query.question[0]
        name = question.name.to_text(omit_final_dot=True)
        self.queries.append((name, transport))
        # Echoes EDNS as a real server does: a client that sees it dropped
        # retries without it.
        response = dns.message.make_response(query)
        if question.rdtype == dns.rdatatype.A:
            addresses = MANY_ADDRESSES if name in self.large else [ADDRESS]
            response.answer.append(
                dns.rrset.from_text_list(question.name, 0, "IN", "A", addresses)
            )
        return response


@contextlib.contextmanager
def serve_dns():
    server = DnsServer()
    threads = [threading.Thread(target=s.serve_forever) for s in server._servers]
    for thread in threads:
        thread.start()
    try:
        yield server
    finally:
        for s, thread in zip(server._servers, threads, strict=True):
            s.shutdown()
            thread.join()
            s.server_close()
