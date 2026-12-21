# Security policy

TalonSearch indexes and searches documents you explicitly feed to it and stores segments on local disk under the data directory you configure.

- `talonsearchd` binds to `127.0.0.1` or a Unix domain socket by default; do not expose it directly to untrusted networks without authentication or a reverse proxy (or `talonsearch/handler`'s `authorize` hook).
- `talonsearch-pg-cdc` and `talonsearch-mysql-cdc` read database credentials from standard environment variables (`PG*`/`DATABASE_URL` and `MYSQL_*`/`MYSQL_URL`) and never log passwords or row payloads.
- `state.shm`, `l0.wal`, and the `talonsearch-sqlite` loadable extension assume trusted local processes sharing the data directory (one writer process + zero or more read-only reader processes).

## Reporting a vulnerability

Use GitHub's private vulnerability reporting: open the repository's **Security** tab and choose **Report a vulnerability**. Please do not open a public issue for a security problem.

Include the version, platform, minimal reproduction input (query, WAL frame, or `pgoutput` message), and impact. Report privately anything that can trigger memory corruption, out-of-bounds reads on malformed segment/WAL/wire inputs, unintended cross-tenant ACL filter bypass, or credential exposure.

## Supported versions

Only the latest release gets fixes.
