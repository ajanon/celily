"""A DNS server on the host, recording what reaches it."""

import contextlib
import socketserver
import threading

import dns.message
import dns.rdatatype
import dns.rrset

# What the DNS server answers to every A query. TEST-NET-1 (RFC 5737): no
# other resolver answers it for a name of ours.
ADDRESS = "192.0.2.1"


class _UdpHandler(socketserver.BaseRequestHandler):
    def handle(self):
        wire, sock = self.request
        response = self.server.dns.answer(dns.message.from_wire(wire))
        sock.sendto(response.to_wire(), self.client_address)


class _UdpServer(socketserver.ThreadingUDPServer):
    daemon_threads = True


class DnsServer:
    """Answers every A query with ADDRESS, any other type with no record,
    and records the name of every query."""

    def __init__(self):
        self.names = set()
        self._server = _UdpServer(("127.0.0.1", 0), _UdpHandler)
        self._server.dns = self

    @property
    def address(self):
        """As celily's `dns_upstream` takes it."""
        host, port = self._server.server_address
        return f"{host}:{port}"

    def answer(self, query):
        question = query.question[0]
        self.names.add(question.name.to_text(omit_final_dot=True))
        # Echoes EDNS as a real server does: a client that sees it dropped
        # retries without it.
        response = dns.message.make_response(query)
        if question.rdtype == dns.rdatatype.A:
            response.answer.append(
                dns.rrset.from_text(question.name, 0, "IN", "A", ADDRESS)
            )
        return response


@contextlib.contextmanager
def serve_dns():
    server = DnsServer()
    thread = threading.Thread(target=server._server.serve_forever)
    thread.start()
    try:
        yield server
    finally:
        server._server.shutdown()
        thread.join()
        server._server.server_close()
