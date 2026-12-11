# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Listens on a free port of every IPv4 address, writes the port to the file of
the first argument, takes one connection or waits 30 seconds, and ends."""
import socket
import sys

with socket.create_server(("", 0)) as server:
    server.settimeout(30)
    with open(sys.argv[1], "w") as port:
        port.write(str(server.getsockname()[1]))
    try:
        server.accept()[0].close()
    except TimeoutError:
        pass
