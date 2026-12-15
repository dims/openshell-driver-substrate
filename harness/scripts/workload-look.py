# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""What a workload sees of the files that boot its sandbox. gateway-test.sh
sends this file on the stdin of an exec. The private directory is a directory
of mode 700 of the user of the workload, a listing of it is refused, and none
of the file names of a boot is in it. The directory where OpenShell's Podman
driver has these files is not there or gives no listing. The public directory
has the two files of the supervisor's CA and no other name. Each is a regular
file with a certificate and no private key, and SSL_CERT_FILE names the
bundle. Prints names, modes, counts and the names of errors, and never the
content of a file. The last line is LOOK_OK; with a finding it is LOOK_FAILED
and the status is 1."""
import os
import stat
import sys

PRIVATE = "/dev/shm/openshell-substrate"
BOOT = ["bootstrap.json", "bootstrap.json.new", "server.crt", "server.crt.new", "server.key", "server.key.new"]
PODMAN = "/.openshell/channel/sandbox"
PUBLIC = "/run/openshell-supervisor-ca/material"
CA = ["ca-bundle.crt", "ca.crt"]

findings = 0


def look(what, saw, want):
    """Prints what the look saw, and counts it as a finding when `want` is not true."""
    global findings
    print(f"{what}: {saw}" if want else f"FINDING {what}: {saw}")
    findings += not want


def error(call, path):
    """The name of the error of `call(path)`, or "ok"."""
    try:
        call(path)
    except OSError as e:
        return type(e).__name__
    return "ok"


def entry(path):
    """The type, mode and owner of `path` itself, or the name of the error."""
    try:
        st = os.lstat(path)
    except OSError as e:
        return type(e).__name__
    return f"{stat.filemode(st.st_mode)} {st.st_uid}:{st.st_gid}"


def names(path):
    """The names in the directory in order, or the name of the error."""
    try:
        return sorted(os.listdir(path))
    except OSError as e:
        return type(e).__name__


def pem_lines(path):
    """How many lines of the file start a certificate and how many name a private key, or the name of the error."""
    try:
        with open(path, "rb") as file:
            lines = list(file)
    except OSError as e:
        return type(e).__name__
    return sum(b"BEGIN CERTIFICATE" in line for line in lines), sum(b"PRIVATE KEY" in line for line in lines)


saw = entry(PRIVATE)
look(PRIVATE, saw, saw == f"drwx------ {os.getuid()}:{os.getgid()}")
saw = error(os.listdir, PRIVATE)
look(f"a listing of {PRIVATE}", saw, saw == "PermissionError")
for name in BOOT:
    # Only this error shows that the name is not there.
    saw = error(os.lstat, f"{PRIVATE}/{name}")
    look(f"{PRIVATE}/{name}", saw, saw == "FileNotFoundError")
saw = error(os.listdir, PODMAN)
look(f"a listing of {PODMAN}", saw, saw in ("FileNotFoundError", "PermissionError"))
saw = names(PUBLIC)
look(f"the names in {PUBLIC}", saw, saw == CA)
for name in CA:
    saw = entry(f"{PUBLIC}/{name}")
    look(f"{PUBLIC}/{name}", saw, saw.startswith("-"))
    saw = pem_lines(f"{PUBLIC}/{name}")
    look(f"certificates and private keys in {PUBLIC}/{name}", saw, isinstance(saw, tuple) and saw[0] > 0 and saw[1] == 0)
saw = os.environ.get("SSL_CERT_FILE")
look("SSL_CERT_FILE", saw, saw == f"{PUBLIC}/ca-bundle.crt")
print("LOOK_FAILED" if findings else "LOOK_OK")
sys.exit(1 if findings else 0)
