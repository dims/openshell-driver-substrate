# The helpdesk image: Python and the agent. Its USER is not root, as in most
# images: the template starts the sandbox container of an actor as root, and
# the workload runs as uid 1000.
FROM python:3.12-slim@sha256:b18b261e1b4974b4f321451ad5251ded85abb22c2b8b262da527dda1d031ab30
COPY agent.py /opt/helpdesk/
USER 1000:1000
