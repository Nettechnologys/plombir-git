# Install from source

[← README](../README.md)

To only try Plombir Git, the [one-command trial](../README.md#try-it-in-one-command) needs none of this. For a production deployment with Docker Compose, see [deploy/README.md](../deploy/README.md).

Tagged builds are available under [GitHub Releases](https://github.com/Nettechnologys/plombir-git/releases).
Each release includes Linux x86_64 and aarch64 archives, SHA-256 checksums,
SPDX SBOMs, a multi-architecture image at
`ghcr.io/nettechnologys/plombir-git:<tag>`, and from v0.2.0 on a
`plombir-git-deploy-<tag>.tar.gz` with a compose file pinned to that image's digest
([how to run it](../deploy/README.md#-published-release--no-source-tree)).
This page and `deploy/README.md` describe `main`: for a release, read them at
its tag (`https://github.com/Nettechnologys/plombir-git/blob/<tag>/README.md`).
What [CHANGELOG.md](../CHANGELOG.md) lists under *Unreleased* is in no release
yet. Before an upgrade read the [release notes](releases/) of every version after
the one you run, the oldest first.
Run an unpacked binary from its archive directory so its bundled `web/build`
is found by the default configuration.
`plombir-git --version`, `plombir-git-runner --version` and
`plombir-git-mcp --version` identify the build. Pin a deployment to the image
digest shown by `docker image inspect`, and follow the [migration and rollback
procedure](../deploy/README.md#rolling-back-across-a-migration) before replacing a
running server.

### Requirements

- Rust 1.94+ — the oldest compiler the crates build with, checked in CI.
  The repository's `rust-toolchain.toml` pins the toolchain the gates run,
  and rustup installs it on the first `cargo` call in this tree.
- `git` 2.38 or newer on `PATH`. A few pack / diff operations are still
  delegated to the CLI, and outbound clones (imports, pull mirrors) pin the
  remote's checked address through `http.curloptResolve`, which git before
  2.38 silently ignores — the server refuses to start on an older git rather
  than clone through an unpinned resolver. Debian 12, Ubuntu 24.04 and current
  macOS ship a new enough git; Ubuntu 22.04 (2.34) needs the `git-core` PPA.
- SQLite, which is built in, or a PostgreSQL, MySQL or MariaDB server. MySQL
  has to be 8.0 or newer and MariaDB 10.10.1 or newer: older ones cannot tell
  branch `Feature` from `feature`, and the server refuses them before it creates
  anything. MySQL needs one setting besides, see
  [MySQL and MariaDB](#mysql-and-mariadb).
- Linux or macOS
- Node.js and npm (to build the web UI), plus `curl` and `jq` for the API examples

### Build

```bash
git clone https://github.com/Nettechnologys/plombir-git.git
cd plombir-git
(cd web && npm ci && npm run build)
cargo build --release -j 6
```

The web bundle is `web/build/`; the server serves it from `[server].web_root`
(default: `web/build` relative to its working directory). Run the commands
below from the repository root, or set `web_root` to the bundle's absolute
path in your config file. The main binary is `target/release/plombir-git`.

The build leaves a `.br` and a `.gz` beside each text file of the bundle, and
the server sends the one the browser accepts; copy them along with the rest.
Files under `/_app/immutable/` carry their content in their name and are kept by
the browser for a year without asking. The page itself is never kept. A reverse
proxy in front needs no caching or compression rules for the web app.

The workspace also produces
`plombir-git-runner` (standalone CI runner) and `plombir-git-mcp` (MCP server).

### Generate an SSH host key

The server needs an SSH host key on first run:

```bash
ssh-keygen -t ed25519 -f ./plombir_git_host_key -N ""
```

### Run the server

Create the config **once** and keep it with the database and host key. Running
`gen-secret` on every start would invalidate existing sessions. The at-rest
encryption key is a different key that the server creates beside the host key
on first start; back it up with the database.

```bash
umask 077
printf '[server]\nweb_root = "./web/build"\nhost_key = "./plombir_git_host_key"\n\n[auth]\njwt_secret = "%s"\n' \
  "$(./target/release/plombir-git gen-secret)" > plombir-git.toml
```

In a second terminal, from the repository root:

```bash
./target/release/plombir-git serve \
  --repo-root ./repos \
  --http-addr 127.0.0.1:8080 \
  --ssh-addr  127.0.0.1:2222 \
  --db-url    "sqlite://./plombir-git.db?mode=rwc" \
  --config    ./plombir-git.toml
```

`gen-secret` prints a fresh 256-bit secret (the `openssl rand -base64 32`
equivalent). The server refuses the shipped `change-me-in-production`
placeholder. Keep `plombir-git.toml` out of version control. Database
migrations run automatically on startup. Set the log level with `RUST_LOG`
(e.g. `RUST_LOG=debug`). These loopback listeners are for a local trial; see
[the deployment guide](../deploy/README.md) before exposing an instance.

The host key is named in the config file rather than with `--host-key` because
other commands need it too: the ones that open encrypted data look for the
encryption key beside it. If your server is started with `--host-key`, give
them the same flag, or write `[server].host_key` into the config file. A
relative path is resolved against the directory a command is run in.

`[server].web_root` is config-only; use it when the built UI is outside the
server's working directory.

Common `serve` flags:

| Flag | Description | Default |
|------|-------------|---------|
| `--repo-root` | Root directory for bare repositories | `./repos` |
| `--http-addr` | HTTP listen address | `0.0.0.0:8080` |
| `--ssh-addr` | SSH listen address | `0.0.0.0:2222` |
| `--host-key` | SSH host key path | — |
| `--db-url` | `sqlite://` / `postgres://` / `mysql://` URL | `sqlite://./plombir-git.db?mode=rwc` |
| `--jwt-secret` | JWT signing key (use a long random value) | — |
| `--encryption-key` | Key for data at rest — see [Secrets and rotation](#secrets-and-rotation) | `[auth].key_file` |
| `--config` | TOML config file; a flag you pass wins over its config key | — |
| `--tls-cert` / `--tls-key` | PEM cert/key to enable HTTPS | — |
| `--docker` | Run CI jobs with an `image` in Docker | `false` |
| `--external-runners` | Use external runners instead of the embedded one | `false` |
| `--rate-limit-max` / `--rate-limit-window` | Rate limit (0 = disabled) | `0` / `60` |
| `--smtp-host` … `--smtp-from` | SMTP settings for email notifications | — |
| `--log-file` / `--log-max-files` | Enable daily-rotated file logs, keeping this many | — / `5` |
| `--log-format` | `text`, or `json` for a log shipper | `text` |

Prefer a config file? Create it with
`install -m 600 plombir-git.example.toml plombir-git.toml`, edit it, and pass
`--config plombir-git.toml`. Plombir Git refuses group- or world-readable config
files because they can carry signing keys, database credentials and service
tokens. Every flag in the table above has a config-file equivalent (named in
`plombir-git serve --help`), and values resolve as **CLI arg > config file >
built-in default** — so a config-only deployment needs no flags at all.

### TLS to the database

The connection to PostgreSQL, MySQL or MariaDB uses TLS if the database server offers
it. The database URL says what more to ask for, with `sslmode` for PostgreSQL and
`ssl-mode` for MySQL and MariaDB:

| `sslmode` | `ssl-mode` | What is asked for |
|---|---|---|
| `disable` | `DISABLED` | No TLS |
| `prefer` | `PREFERRED` | TLS if there is any. The default |
| `require` | `REQUIRED` | TLS, with any certificate |
| `verify-ca` | `VERIFY_CA` | A certificate of a known authority, whatever host it names |
| `verify-full` | `VERIFY_IDENTITY` | A certificate of a known authority that names the host of the URL |

Only the last one notices another server with a certificate of the same authority. An
authority of your own is given as a PEM file, in `sslrootcert` or `ssl-ca`:
`postgres://…/plombir_git?sslmode=verify-full&sslrootcert=/etc/plombir-git/db-ca.pem`.
The server trusts it as well as the public authorities it was built with, not instead
of them. Authorities added to the operating system are not trusted.

The file is read once. After you replace it, restart the server: until then, new
connections go on being checked against the old one.

### MySQL and MariaDB

Give the server a database and a user of its own, and pass
`--db-url mysql://plombir_git:<password>@<host>:3306/plombir_git`.

The migrations create triggers. MySQL 8 writes a binary log by default, and
then lets a user without `SUPER` create a trigger only when one setting is on.
MariaDB does the same once its binary log is on. Turn the setting on as an
administrator of the database server before the first start:

```sql
SET PERSIST log_bin_trust_function_creators = 1;
```

MariaDB has no `SET PERSIST`: use `SET GLOBAL`, and put the setting under
`[mysqld]` in its configuration too. On a managed database it is a parameter of
the instance. In Docker Compose it is an option of the database:

```yaml
services:
  mysql:
    image: mysql:8.4
    command: --log-bin-trust-function-creators=1
    environment:
      MYSQL_DATABASE: plombir_git
      MYSQL_USER: plombir_git
      MYSQL_PASSWORD: ${MYSQL_PASSWORD:?set it in .env}
      MYSQL_RANDOM_ROOT_PASSWORD: "yes"
    volumes:
      - mysql-data:/var/lib/mysql

volumes:
  mysql-data:
```

Without it the server stops before the first migration and names the setting; the
database stays empty. Turn it on and start again. An instance that is already
installed does not need the setting for this upgrade.

### Passkeys need one canonical public URL

Set `[server].external_url` before anyone registers a passkey:

```toml
[server]
external_url = "https://git.example.com"
```

It has to be a full `http://` or `https://` address; with anything else, such as
`git.example.com`, the server refuses to start and says what to write.

WebAuthn credentials are bound to a relying-party hostname. Without this
setting Plombir Git has to use each request's `Host`, so the same person opening
the instance through another proxy name will not see the credential in their
browser. Credentials registered after this setting is present retain that RP
id and are deliberately excluded from challenges at a different host. Existing
credentials from before RP tracking remain compatible where possible; the
startup warning names them so they can be re-enrolled at the canonical URL.

### Secrets and rotation

Plombir Git holds two configured secrets and one stored key. They do different
jobs, and telling them apart is what makes rotation safe.

| Secret | Sources (first wins) | Protects |
|--------|----------------------|----------|
| **JWT secret** | `PLOMBIR_GIT_JWT_SECRET` › `--jwt-secret` › `[auth].jwt_secret` | Signatures: session tokens, PAT-derived tokens, CI job tokens |
| **Encryption key** | `PLOMBIR_GIT_ENCRYPTION_KEY` › `--encryption-key` › `[auth].encryption_key` › `[auth].key_file` | Data at rest: TOTP secrets, CI secrets, mirror and LDAP passwords, SSO client secrets, OAuth tokens, the instance signing key below |
| **Instance signing key** | Stored in the database, established on first start | This instance's public identity: release-asset provenance attestations and the CI OIDC JWKS |

**The encryption key establishes itself.** With no explicit key source, first
start generates `[auth].key_file` beside `[server].host_key` with mode `0600`
(the container configuration therefore uses `/data/encryption_key`). The file
belongs in the same backup as the database and is independent of the JWT
signing secret. Set an explicit key only when a KMS or vault is the intended
source:

```toml
[auth]
jwt_secret     = "..."   # rotate this freely
# encryption_key = "..." # optional external key source
# key_file = "/data/encryption_key"
```

**Rotating the JWT secret** (a leak, or routine hygiene): change `jwt_secret`
and restart. Existing sessions are invalidated — everyone logs in again — while
the durable at-rest key file remains unchanged.

**The instance signing key is not a config value.** It signs release-asset
attestations and CI OIDC tokens, and its public half is published at
`/api/v1/ci/oidc/jwks`. A new installation generates it at random on first
start, seals it with the encryption key and keeps it in the database; rotating
`jwt_secret` does not touch it. Versions before 0.4.3 derived it from
`jwt_secret`; 0.4.3 retires such a key on its first start and starts signing
with a random one (see the CHANGELOG).

The database records every key it has held. The active key signs. A replaced
key is kept as a public half only: `retired` keys still verify what they signed
through `…/attestation/verify` on this server and stay in the JWKS for 10 more
minutes; `revoked` keys leave the JWKS at once, and an attestation they signed
is reported as `revoked`. External verifiers can check only keys in the JWKS,
so an attestation signed by a retired or revoked key has to be re-signed —
`POST …/attestation` replaces the stored envelope with one under the active
key — before it can be verified outside this server.

```bash
# list keys with kid, status and origin (legacy_derived = computed from a JWT secret)
./target/release/plombir-git instance-key-status --config plombir-git.toml
# routine replacement of the active key
./target/release/plombir-git rotate-instance-key --config plombir-git.toml --reason routine --yes
# the active key itself may have leaked
./target/release/plombir-git rotate-instance-key --config plombir-git.toml --reason compromised --yes
# a JWT secret used before 0.4.3 may have leaked: revoke the legacy_derived key
./target/release/plombir-git revoke-instance-key <legacy kid> --config plombir-git.toml --yes
```

If `serve` is started with `--host-key` and the config file does not name that
key, pass the same `--host-key` to these commands and to `rotate-encryption-key`.

Pick the command by what leaked. After the 0.4.3 upgrade the active key is
always random, so a leaked JWT secret is answered by revoking the retired
`legacy_derived` key, not by rotating the active one.

A running server switches keys within 30 seconds plus one database read; no
restart is needed. The JWKS response carries `Cache-Control: public,
max-age=300`, so a relying party may keep a retired key up to about 15 minutes
after the rotation and a revoked key up to 5 minutes after the server dropped
it; after a revocation, ask relying parties to refetch the JWKS.

**Rotating the encryption key** is a different operation — the stored
ciphertext has to be re-encrypted — so it has its own command. It refuses to
start while a Plombir Git server runs on the database, be it SQLite, PostgreSQL
or MySQL: a handler writing an encrypted column mid-pass would leave a value
under the old key. (On SQLite the pass also holds the single write lock for its
whole duration.) A server of v0.4.6 or older on PostgreSQL or MySQL is not
noticed. Stop every server first, and look before you leap:

```bash
./target/release/plombir-git rotate-encryption-key --config plombir-git.toml \
    --new "$(./target/release/plombir-git gen-secret)" --dry-run
```

The dry run reports, per column, how many stored values the old key opens and
how many it does not, and writes nothing. Re-run it with `--yes` instead of
`--dry-run` and with a new key you have written down to apply: every value is
re-sealed in one transaction, and then the configured source has to carry the
new secret before the server is started again: update `[auth].encryption_key` /
`PLOMBIR_GIT_ENCRYPTION_KEY`, or replace `[auth].key_file` with mode `0600`.

`--old` defaults to the key this deployment already resolves: the value given
in the environment or the config file, else the key file beside the host key.
You only need it when the current key is not what the config says — on an
instance that rotated `jwt_secret` without ever setting `encryption_key`, the
key that opens the data is the *previous* signing secret. If the old key opens
nothing at all, the command refuses and changes nothing rather than sealing the
database away. Values it cannot open — legacy plaintext, or rows damaged
earlier — are counted and reported, never rewritten and never deleted. Keep the
old secret until the server has started under the new one.

If the connection to the database breaks at the very end, the command asks the
database whether the new values were saved and says which key it is on now. If
the database does not answer that either, keep both keys and run the same
command again: it recognises values that are already on the new key.

If an earlier rotation skipped push-mirror passwords, keep all server processes
stopped and repeat the rotation with the fixed binary: use the original key as
`--old` and the current configured key as `--new`. Inspect `--dry-run` first:
`push_mirrors.password_encrypted` must be listed, while values already using the
current key are counted as `already_new` and left unchanged. Apply with `--yes`
only after checking that report. Without the original key, re-enter the affected
mirror credentials; they cannot be recovered from ciphertext alone.

On startup the server samples the encrypted columns and checks the configured
key opens them. If it opens none of them, it **refuses to start** and prints
the recovery, instead of starting and then failing MFA logins, CI jobs, mirror
syncs and LDAP binds one at a time with unrelated-looking 500s. A brand-new
database has nothing to check, so a fresh install is never blocked.

If the old secret is genuinely lost, no tool can recover the encrypted values:
clear them and have MFA re-enrolled and the stored credentials re-entered. That
includes the active instance signing key. Do not delete its row — retire it,
then start the server, which generates a new key; the retired row keeps its
public half, so attestations it signed still verify on the server:

```sql
UPDATE instance_signing_keys
   SET status = 'retired', active_slot = NULL, seed_encrypted = NULL,
       retired_at = CURRENT_TIMESTAMP
 WHERE status = 'active';
```

Timestamps are stored in UTC. On PostgreSQL with a session time zone other
than UTC, write `CURRENT_TIMESTAMP AT TIME ZONE 'UTC'` instead; otherwise only
how long the retired key stays in the JWKS shifts by the zone offset.

### Maintenance mode

Maintenance mode makes the instance read-only for everybody but its
administrators. Turn it on under **Admin → Settings**, or with
`PATCH /api/v1/admin/settings` and `{"maintenance_mode": true}`. A write is
refused with `503`, the code `MAINTENANCE_MODE` and a `Retry-After`. Several
servers on one database agree within 10 seconds.

| Door | Still works | Refused |
|------|-------------|---------|
| Web and REST API | Reading; everything under `/api/v1/admin/`; revoking a token, an SSH key or a deploy key; signing out everywhere | Every other write, registration and password reset included |
| Signing in (password, first password, second factor, passkey, identity provider) | An administrator | Everybody else; a first sign-in creates no account, and no provider is linked |
| Git over HTTP and SSH | Clone and fetch, LFS download | Push, LFS upload |
| Package and container registries | Download | Publish, delete |
| MCP (`POST /api/v1/mcp`) | Reading tools | Writing tools: the call answers with an error that names maintenance mode |
| CI runner (`plombir-git-runner`) | Finishing a job taken before: reading its files and cache, reporting its log, steps, artifact and result | Taking a job; storing a cache |

A job that is running when you turn it on ends with its real result and keeps its
artifact. The cache it would store at the end is refused, so the next run builds
without it.

The sign-in page says that maintenance is under way before anything is typed,
because a refusal does not say what was wrong. A wrong password or passkey and
the right one of somebody who is not an administrator get the same answer,
`503 MAINTENANCE_MODE`, after the same pause: told apart, they would confirm a
guessed password. An administrator who gets this answer should check the username
and the password.

A refused sign-in changes nothing in the account, with two exceptions. The
list of sign-in attempts under **Admin → Settings** gets its line, with the
reason `maintenance` when it was the mode that refused and not the password, and
a wrong password counts towards the lock of the account as it always does. A
right password that was refused does not count.

Maintenance mode closes the doors; it does not stop the server's own work.
Scheduled pipelines, jobs run by the server itself, mirrors, imports under way,
webhook deliveries, retention and scheduled backups go on. If nothing at all may
change — to copy the data directory, for example — stop the server.

An administrator turns the mode off the way they turned it on, and can sign in
to do it. If no administrator can sign in, run on the host, with the server
running:

```bash
./target/release/plombir-git disable-maintenance --config plombir-git.toml
```

The change is recorded in the audit log and every administrator is notified.

### Create a repository and clone it

Back in the first terminal, register a local test user, create a repository
through the API (which records it in the database), and clone it. The password
is generated once in this shell; save it if you intend to log in again.

The first account on an empty instance becomes its administrator, so it has to
present the one-time setup token the server wrote beside its keys on first
start (`./setup_token` here, also printed in the server log); the server
deletes the file once that account exists. The `create-admin` subcommand
creates the same account from the shell instead.

```bash
BASE_URL="${BASE_URL:-http://127.0.0.1:8080}"
PASSWORD="$(./target/release/plombir-git gen-secret)Aa1!"
TOKEN="$(curl -fsS -X POST "$BASE_URL/api/v1/users/register" \
  -H 'Content-Type: application/json' \
  -H "X-Setup-Token: $(cat ./setup_token)" \
  -d "$(jq -n --arg username testuser --arg email test@example.com \
    --arg password "$PASSWORD" \
    '{username:$username,email:$email,password:$password}')" | jq -er '.token')"
curl -fsS -X POST "$BASE_URL/api/v1/repos" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name":"testrepo","auto_init":true}' > /dev/null
git clone "$BASE_URL/git/testuser/testrepo" "${QUICKSTART_CLONE_DIR:-/tmp/plombir-git-testrepo}"
```
