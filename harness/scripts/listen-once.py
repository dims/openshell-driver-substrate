# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Listens on a free port of every IPv4 address and writes the port to the file
of the first argument. A GET whose path ends with the second argument gets 204
with that argument as the header X-Probe, and the program ends with status 0.
Each other request gets 404. A client has 10 seconds for its request and the
answer. After 5 minutes the program ends with status 1."""
import socket
import sys
import time

RUN = sys.argv[2].encode()
END = time.monotonic() + 300


def target(client, until):
    """The target of a GET of the client, which has the time to `until` and 8 KiB for its head."""
    head = b""
    while b"\r\n\r\n" not in head:
        left = until - time.monotonic()
        if left <= 0 or len(head) == 8192:
            return b""
        client.settimeout(left)
        part = client.recv(8192 - len(head))
        if not part:
            return b""
        head += part
    words = head.split(b"\r\n", 1)[0].split()
    return words[1] if len(words) == 3 and words[0] == b"GET" else b""


with socket.create_server(("", 0)) as server:
    with open(sys.argv[1], "w") as port:
        port.write(str(server.getsockname()[1]))
    while True:
        left = END - time.monotonic()
        if left <= 0:
            sys.exit(1)
        server.settimeout(left)
        try:
            client = server.accept()[0]
        except socket.timeout:
            sys.exit(1)
        with client:
            # For the head and the answer.
            until = min(END, time.monotonic() + 10)
            try:
                # A path, or the whole URL from a proxy.
                found = target(client, until)
                left = until - time.monotonic()
                if left <= 0:
                    continue
                client.settimeout(left)
                if found.rsplit(b"/", 1)[-1] == RUN:
                    client.sendall(b"HTTP/1.1 204 No Content\r\nX-Probe: " + RUN + b"\r\nConnection: close\r\n\r\n")
                    sys.exit(0)
                client.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            except OSError:
                pass  # this client; the probe can be the next one
