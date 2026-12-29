# Plombir Git Deployment Guide

> **This page describes `main`.** Installing a published release? Read the
> guide of that release instead —
> `https://github.com/Nettechnologys/plombir-git/blob/<tag>/deploy/README.md`,
> or the copy inside its `plombir-git-deploy-<tag>.tar.gz` asset. Whatever
> [CHANGELOG.md](../CHANGELOG.md) lists under *Unreleased* is in no release yet.
> The one-time setup token and the `create-admin` subcommand described below
> arrived in v0.2.0. A v0.1.1 instance has neither — the first account
> registered on an empty instance becomes its administrator, whoever registers
> it, and the config template it ships sets `registration = "open"` (its
> `.env.example` sets `PLOMBIR_GIT_REGISTRATION=closed`, which wins, but closed
> still admits that first account). Keep its HTTP port where only you can reach
> it until you have registered.

Three compose files, pick one:

| File | Data lives in | Settings come from | Use it when |
|------|---------------|--------------------|-------------|
| `docker-compose.yml` | Docker named volume `plombir-git-data` | env vars + the image's default flags | trying Plombir Git out |
| `docker-compose.hostdir.yml` | host directory `deploy/data/` | `deploy/plombir-git.toml` | running it for real from a checkout: you build the image and want to see, back up and restore the data yourself |
| `docker-compose.release.yml` | host directory `./data` | `./plombir-git.toml` | running a published release without the source: the image from GHCR by digest, as your own uid ([below](#-published-release--no-source-tree)) |

## 🚀 Quick Start — Plombir Git Application

```bash
cd deploy

# 1. Create runtime environment file and give it the token-signing secret.
#    The at-rest encryption key stays empty on purpose: the server creates its
#    own `/data/encryption_key` on first start — see "Secrets and rotation"
#    below for why it must never be the same value as the JWT secret.
#    `install -m 600` rather than `cp`: the file is about to hold a secret in
#    plain text, and a stock umask would leave it readable by every other
#    account on the host.
install -m 600 .env.example .env
jwt_secret="$(openssl rand -hex 32)"
sed -i.bak "s/^PLOMBIR_GIT_JWT_SECRET=.*/PLOMBIR_GIT_JWT_SECRET=${jwt_secret}/" .env
rm -f .env.bak

# 2. Start Plombir Git
docker compose up -d

# 3. Check status
docker compose ps
docker compose logs -f
```

Access: **http://localhost:8080**

This compose file publishes both ports on `127.0.0.1` only, and `.env.example`
sets `PLOMBIR_GIT_REGISTRATION=closed` (also the built-in default). The first
account on an empty instance becomes its administrator — closed registration
still admits exactly that one — but not to whoever gets there first: the
container prints a **one-time setup token** at its first start, and the
register form (which shows a *Setup token* field while the instance is empty)
or `POST /api/v1/users/register` has to present it. Read it with
`docker compose logs plombir-git | grep setup_token` (it is also kept `0600` at
`/data/setup_token` and deleted once the first account exists). Or skip the
form altogether and create the administrator from the host:

```bash
docker compose exec plombir-git plombir-git create-admin \
  --db-url 'sqlite:///data/plombir-git.db?mode=rwc' \
  --username yourname --email you@example.com
```

This stack has no config file inside the container, so `create-admin` is
pointed at the database the default command uses; without `--db-url` it would
open an empty `./plombir-git.db` in `/app` and create the account there. With
`docker-compose.hostdir.yml`, pass `--config /app/plombir-git.toml` instead.
Several replicas sharing one PostgreSQL each write their own token, and a
token only opens the replica that wrote it: create the first administrator
with `create-admin` there.

To open the instance up, put a TLS reverse proxy in front of `127.0.0.1:8080`
(or drop the `127.0.0.1:` prefixes once you are the admin), and set
`PLOMBIR_GIT_REGISTRATION=open` only if strangers should be able to sign up.

> **Upgrade note.** `[auth].registration` used to default to `open`. Since
> security audit finding #13 the built-in default is `closed`: an install that
> never set the key (and does not set `PLOMBIR_GIT_REGISTRATION`) refuses
> self-registration after upgrading. Add `registration = "open"` to the config
> file, or `PLOMBIR_GIT_REGISTRATION=open`, to keep the sign-up page. Existing
> accounts, LDAP/SSO provisioning and admin-created accounts are unaffected.

---

## 🏠 Production Setup — config file + host directory

`docker-compose.hostdir.yml` bind-mounts `deploy/data/` onto `/data` and runs
`plombir-git serve --config /app/plombir-git.toml`. Everything the server persists —
repos, the SQLite DB, the audit archive and the generated SSH host key — lands
in that one host directory. Logs go to stdout, so `docker compose logs` and
your log driver work as usual; set `[logging].file` if you want them in
`data/logs/` instead.

On `docker compose stop` the server lets the requests under way finish for
`[server].shutdown_grace_secs` (30) and is gone within 5 seconds after that, or
within 10 if a statement still runs in the database.
The compose files set `stop_grace_period: 45s` for it; without the line, and
under plain `docker stop`, Docker kills the server after 10 seconds. Raise the
two together.

```bash
cd deploy

# 1. Environment: the signing secret + the uid the container should run as.
#    The at-rest key is generated by the server into `data/encryption_key` on
#    first start — never paste the JWT secret into it. `install -m 600` for the
#    same reason as above — this file holds a secret in plain text.
#    `sed -i.bak` preserves the mode it finds.
install -m 600 .env.example .env
jwt_secret="$(openssl rand -hex 32)"
sed -i.bak "s/^PLOMBIR_GIT_JWT_SECRET=.*/PLOMBIR_GIT_JWT_SECRET=${jwt_secret}/" .env
rm -f .env.bak
printf 'PLOMBIR_GIT_UID=%s\nPLOMBIR_GIT_GID=%s\n' "$(id -u)" "$(id -g)" >> .env

# 2. Config file. It MUST exist before `up` — see the bind-mount trap below.
install -m 600 plombir-git.docker.toml plombir-git.toml

# 3. Data directory, owned by the uid from step 1. `install -d -m 700` and not
#    `mkdir`: under a stock umask this directory would be 0755, and everything
#    the server keeps below it — the private repositories, the SQLite database,
#    its backups and the audit archive — would be readable by every other local
#    account on the host. The mode is set here because it can only be settled
#    once, on the directory; the server never narrows it for you.
install -d -m 700 data

# 4. Build + start. The build bakes PLOMBIR_GIT_UID into the image, and the
#    commit being built into the binary: every page links that commit's source.
PLOMBIR_GIT_SOURCE_COMMIT=$(git rev-parse HEAD) \
  docker compose -f docker-compose.hostdir.yml up -d --build

# 5. Verify both listeners are up.
docker compose -f docker-compose.hostdir.yml logs -f
curl -sf http://127.0.0.1:8080/health && echo OK
ssh -p 2222 -o StrictHostKeyChecking=no git@localhost 2>&1 | head -1
```

HTTP is published on `127.0.0.1:8080` only — put a TLS-terminating reverse
proxy in front of it ([Reverse proxy](#reverse-proxy) below has working nginx
and Caddy configurations). Git-over-SSH listens on `0.0.0.0:2222`.

If a host port or TCP proxy exposes SSH on a different port, set
`[server].ssh_clone_port` in `plombir-git.toml` to that external port. The
instance endpoint passes it to the web UI, so copied SSH clone URLs match the
address clients can reach. This does not change `[server].ssh_addr`, which is
the listener inside the container. For example, a proxy forwarding public
port 2233 to container port 2222 needs `ssh_clone_port = 2233`. Leaving the
key unset preserves the existing UI fallback to port 2222.

`plombir-git.toml` and `data/` are git-ignored, so a rebuilt container keeps
reading the settings and data you edited on the host.

### The two traps this layout avoids

**1. Bind-mounting a file that does not exist yet.** Docker silently creates a
*directory* at the mount point. Mounting a missing `plombir-git.toml` therefore
gives the server a directory to parse — which is why step 2 above copies the
file into place *before* `up`. For the same reason the SSH host key is **not**
mounted from the host here: `[server].host_key = "/data/ssh_host_key"` puts it
inside the data directory, where the server generates it on first start and it
persists across rebuilds.

**2. uid mismatch on the bind-mount.** The container's `plombir-git` user is not
the host user of the same name — only the numeric uid matters. Three ways out,
in order of preference:

```bash
# a. Build the image as your host user (what step 1 does).
printf 'PLOMBIR_GIT_UID=%s\nPLOMBIR_GIT_GID=%s\n' "$(id -u)" "$(id -g)" >> .env
docker compose -f docker-compose.hostdir.yml up -d --build

# b. Keep the image default (uid 1000) and chown the host directory.
sudo chown -R 1000:1000 ./data

# c. Check what the image actually runs as, if you inherited it from someone.
docker compose -f docker-compose.hostdir.yml run --rm --entrypoint id plombir-git
```

Note that `PLOMBIR_GIT_UID` is a **build** argument: after changing it you must
`up --build`, not just `restart`. Without a build at all, `docker-compose.release.yml`
below sets the uid at `up` time instead.

### 📦 Published release — no source tree

`docker-compose.release.yml` is the layout above with two differences: the
image is the one a release published to GHCR, pinned by digest, and the server
runs as the uid/gid you give it in `.env` (compose `user:`) rather than the uid
1000 the published image was built with. On a host where uid 1000 belongs to
some other service, `chown 1000 ./data` would hand it the forge's data; here
the data stays with whichever account runs `up`. The image needs no
`/etc/passwd` entry for that uid: the server writes only below `/data` and
`/tmp`, its git subprocesses read no global configuration, and `HOME` is set
to `/data`.

Take the files from the release you install, not from this branch. Every
release carries `plombir-git-deploy-<tag>.tar.gz`: this compose file with the
image set to that release's digest, plus the `plombir-git.docker.toml`,
`.env.example`, reverse-proxy examples and guide of the same commit. A config
template from `main` can carry keys an older binary refuses at startup
(`unknown field …`), and the copy of the compose file on `main` names the newest
published release — whichever Dependabot last proposed — not necessarily the
one you meant.

```bash
# As the system account that should own the data, e.g. a dedicated `forge` user.
tag=vX.Y.Z   # the release you install, from the Releases page
curl -fLO "https://github.com/Nettechnologys/plombir-git/releases/download/${tag}/plombir-git-deploy-${tag}.tar.gz"
curl -fLO "https://github.com/Nettechnologys/plombir-git/releases/download/${tag}/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf "plombir-git-deploy-${tag}.tar.gz" && cd "plombir-git-deploy-${tag}"

install -m 600 .env.example .env
jwt_secret="$(openssl rand -hex 32)"
sed -i.bak "s/^PLOMBIR_GIT_JWT_SECRET=.*/PLOMBIR_GIT_JWT_SECRET=${jwt_secret}/" .env
rm -f .env.bak
printf 'PLOMBIR_GIT_UID=%s\nPLOMBIR_GIT_GID=%s\n' "$(id -u)" "$(id -g)" >> .env
install -m 600 plombir-git.docker.toml plombir-git.toml
install -d -m 700 data
docker compose -f docker-compose.release.yml up -d
```

`PLOMBIR_GIT_UID` and `PLOMBIR_GIT_GID` have no default in this file: a
forgotten line fails `up` with `required variable PLOMBIR_GIT_UID is missing a
value` instead of quietly running as uid 1000. Releases up to and including
v0.1.1 predate the bundle; for those, take `docker-compose.release.yml` as the
`v0.2.0` tag's source tree has it — that copy still pins v0.1.1, while `main`
names the newest release —
`https://raw.githubusercontent.com/Nettechnologys/plombir-git/v0.2.0/deploy/docker-compose.release.yml`,
and `plombir-git.docker.toml` / `.env.example` from the v0.1.1 tag:
`https://raw.githubusercontent.com/Nettechnologys/plombir-git/v0.1.1/deploy/plombir-git.docker.toml`.
To upgrade, take `docker-compose.release.yml` from the next bundle into the
directory you have, and keep its `.env`, `plombir-git.toml` and `data`: a new
directory with a new `.env` is a new, empty installation. The backup and migration
steps under [SQLite Backup / Restore](#sqlite-backup--restore) come first;
[Upgrading from v0.4.6](#upgrading-from-v046) has what that upgrade needs. With
several servers on one PostgreSQL or MySQL, stop **all** of them before you
start the first one of the new version; see
[Several servers on one database](#several-servers-on-one-database).

### Reverse proxy

Two configurations that work as they are, apart from the domain name:

- [`nginx.conf.example`](nginx.conf.example) — drop into `/etc/nginx/conf.d/`;
- [`Caddyfile.example`](Caddyfile.example) — Caddy fetches the certificate itself.

Both are loaded by the proxies themselves on every push
(`scripts/check-reverse-proxy-examples.sh`: `nginx -t`, `caddy validate`), so
they do not rot. What they set beyond a stock proxy, and why, is commented in
each file: no request-body ceiling (pushes, LFS, packages and OCI layers carry
their own limits on the server), streaming instead of buffering in both
directions, timeouts longer than a large clone, the WebSocket upgrade for live
CI logs, `X-Forwarded-For` / `X-Forwarded-Proto`, and a `404` for `/metrics` so
the instance's traffic figures are not published with everything else
([why](#metrics-and-the-outside-world)).

The proxy has to speak HTTP/1.1 to the server, as both files do. The server does
not accept HTTP/2 without TLS: leave `proxy_http_version 1.1;` in nginx, and do
not use an `h2c://` address in Caddy.

Then tell the server two things in `plombir-git.toml`:

```toml
[server]
external_url = "https://git.example.com"

[rate_limit]
trusted_proxies = ["172.16.0.0/12"]
```

**`trusted_proxies` is not optional behind a proxy.** Without it every request
comes from the proxy as far as the server can tell: every limiter is keyed by
the proxy's address — ten logins a minute for the *whole instance*, which one
client can spend for everybody, and sixty anonymous searches a minute
(`[rate_limit].search_max`) that one scraper spends for every visitor — and
every audit and login entry names the proxy. The server says so once in its log when it sees forwarded requests from a
private address with the list empty.

Which address to list is where people go wrong. A proxy on the host that
connects to the published `127.0.0.1:8080` reaches the container from the
**gateway of the compose network** (`plombir-git-net`), not from `docker0`'s
`172.17.0.1`, and Docker picks that network's subnet when it creates it. Hence
the bridge range above. It is safe in this layout because the port is published
on loopback only — nothing but the host reaches it. To narrow it to the one
address:

```bash
docker network inspect plombir-git-net \
  --format '{{(index .IPAM.Config 0).Gateway}}'
```

Running the binary directly on the host instead of in Docker, the proxy is
`127.0.0.1` (and `::1`). Entries are addresses or CIDR networks; anything else
is refused at startup with the entry named.

### Troubleshooting a failed first start

Every one of these is a startup error that names the path and, for permission
failures, prints the uid to `chown` to.

| Log line | Cause | Fix |
|----------|-------|-----|
| `config file … is a directory, not a file` | mounted a `plombir-git.toml` that did not exist | `rm -rf plombir-git.toml && install -m 600 plombir-git.docker.toml plombir-git.toml` |
| `config file … has mode 0644` | config is readable by another local account | `chmod 600 plombir-git.toml` |
| `repo_root … Permission denied` + `this process runs as uid=…` | `data/` owned by a different uid | `chown` to the uid from the message, or rebuild with `PLOMBIR_GIT_UID` |
| `SQLite database … is not writable` | same, for the DB and its `-wal`/`-shm` sidecars | as above — the *directory* must be writable, not just the file |
| `SSH host key … Permission denied` | key file readable only by another uid | `chown <uid> data/ssh_host_key && chmod 600 data/ssh_host_key` |
| `SSH host key path … is a directory` | bind-mounted a host key file that did not exist | remove the directory and let the server generate the key |
| `audit archive_dir … is unusable` | `[audit].archive_dir` not writable by the container uid | `chown` it as above, point the key elsewhere, or set `[audit].enabled = false` |
| `backup dir … is unusable` | `[backup].dir` not writable by the container uid | as above, or set `[backup].enabled = false` |
| `git 2.34.1 is too old: Plombir Git needs git 2.38.0 or newer` | binary run outside the image on a host whose git predates `http.curloptResolve` | install git ≥ 2.38 (Debian 12+, Ubuntu 24.04+, the `git-core` PPA) or use the image |
| `scheduled database backups … cannot run on the Postgres backend` | `[backup].enabled = true` on a non-SQLite database | set `[backup].enabled = false` and schedule `pg_dump` / `mysqldump` instead |
| HTTP works, SSH silent | SSH failed on its own; HTTP is unaffected by design | `docker compose logs \| grep 'SSH server error'` |

### Backup / restore

The whole instance is `deploy/data/`. Stop the container and copy the
directory, or take a hot SQLite backup with the commands in the
[SQLite Backup / Restore](#sqlite-backup--restore) section below (add
`-f docker-compose.hostdir.yml` to each `docker compose` invocation).

### Environment variables (used with default CMD):
| Variable | Required | Default |
|----------|----------|---------|
| `PLOMBIR_GIT_JWT_SECRET` | **Yes** | set in `deploy/.env` |
| `PLOMBIR_GIT_ENCRYPTION_KEY` | Strongly recommended | `[auth].key_file` — a durable key file the server creates on first start |
| `PLOMBIR_GIT_CORS_ORIGINS` | No | unset — CORS disabled |
| `PLOMBIR_GIT_CSP_CONNECT_SRC` | No | unset |
| `PLOMBIR_GIT_REGISTRATION` | No | `closed` — `[auth].registration` |

On Linux with glibc, the server limits malloc to two arenas before starting
worker threads. To override this for a measured high-concurrency deployment,
set `MALLOC_ARENA_MAX` in the **server process** environment. For Docker, pass
it through the service's `environment:` block; placing it only in the Compose
`.env` file does not pass it into the container. The server
gives memory it is done with back to the system when it has little to do and
there is much of it, as a rule within half a minute; there is nothing to
set. This needs glibc 2.33 or newer, to build the server and to run it.

### Password checks under load

Every password hash and check (web login, registration, password reset, MFA
re-confirmation, SSH password auth, `docker login` against `/v2/auth/token`)
runs off the async workers, on a fixed number of threads: half the CPUs the
process may use, at least one. A bounded queue sits in front of them, and a
queued check waits at most 5 seconds. An SSH peer address may have at most 4
checks in flight at once. There is nothing to configure.

A flood of password guesses therefore cannot stall HTTP, git or SSH. Once the
queue is full, the doors shed instead of queueing: HTTP answers `503` (the
registry login too), and SSH rejects the attempt. A shed attempt checked
nothing, so it is not counted towards the account lockout. Sustained `503`s on
`/api/v1/users/login` or `/v2/auth/token` alongside `password verification is
at capacity` in the log mean someone is guessing passwords faster than the
host can hash them.

### Who may create an account

`PLOMBIR_GIT_REGISTRATION=closed` (or `[auth].registration = "closed"`, the env
var wins) makes `POST /api/v1/users/register` answer `403` before it hashes a
password or writes anything. It is also what an instance that sets neither
gets, and such an instance says so with a warning at every start. Set it to
`open` and the endpoint accepts anyone
who can reach it — `[rate_limit].auth_max` throttles that to 10 accounts per
60 seconds but never refuses, so it is not a substitute on an instance meant
for a handful of people.

Two things `closed` still admits, on purpose:

* **The first account.** An instance that has never had a user accepts exactly
  one registration and creates that account as the instance administrator;
  every later self-registration creates an ordinary non-admin account. That
  one registration must carry the one-time setup token the server generated
  at its first start (`setup_token` in the request body or an `X-Setup-Token`
  header; the web form asks for it) — printed once in the startup log and kept
  `0600` as `setup_token` beside `[auth].key_file`, deleted once the first
  account exists, however it was created. Without it the request is refused with `403`, so the bootstrap
  window is no longer a race against the first visitor. `plombir-git
  create-admin --config … --username … --email …` creates the same account from
  the host without the token (and promotes an existing account to
  administrator on an instance that already has users).
* **LDAP / SSO first-login provisioning.** It is a separate channel
  (`plombir_git_auth_events_total{event="provision"}`) with its own switch, per
  provider — see below. `PLOMBIR_GIT_REGISTRATION` does not reach it in either
  direction.

A third value, `verify-email`, keeps sign-up open and creates the account only
once the link mailed to its address is followed. A taken address gets the same
answer as a free one (its owner is mailed a note instead), so the sign-up form
stops telling strangers which addresses have accounts here. It needs `[smtp]`
and `[server].external_url`; without them the server refuses to start. The
bootstrap account above is still created at once.

Any other value fails the start with the accepted spellings named, rather than
booting an instance you believe is closed.

**Adding people to a closed instance.** An administrator creates the account
under *Admin → Users → New user*; the response shows a generated password
once. Hand it over: it opens nothing — not the web login, not `git` over
HTTPS or SSH, not `docker login` — until its holder has signed in through the
web and chosen their own. *Reset password* on the same page does the same for
an existing local account and signs it out everywhere. Accounts change their own
password, profile, picture and address, and can delete themselves, under
*Profile* in the user menu.

### Who may get an account through an identity provider

Each row in **Admin → Settings → SSO Providers** carries its own provisioning
policy, because "who may sign in" and "who may be *created*" are different
questions on a public IdP, where everyone already holds a valid identity:

* **Create accounts on first login** (`auto_provision`). Off means only people
  who have linked this provider to their account can use it; a stranger with a
  perfectly valid identity at it gets a `403` naming the reason, and no row in
  `users`. A provider you create today starts **off** — handing out accounts is
  something you turn on deliberately.
* **Allowed email domains** (`allowed_email_domains`). Comma-separated, empty
  for no restriction. The match is on the exact domain of the address the
  provider asserts: `example.com` admits `alice@example.com` and admits neither
  `mail.example.com` nor `evil-example.com`.

Both only govern account *creation*. Turning provisioning off never locks out an
account already linked to the provider — so the switch is safe to flip on a live
instance.

### A provider joins an existing account only from inside it

A first sign-in through a provider **never** attaches to an existing account,
even one holding exactly the email address the provider asserts. Local
registration does not verify addresses, so "the account with this email" can
be an account somebody else registered first, with a password of their own;
attaching the provider identity to it would hand them the real owner's
sign-ins. Instead:

* A first sign-in whose address an existing account already holds is refused
  with `409` and the hint to sign in to that account and link the provider
  under **Settings → Security**. Nothing is linked and no session is issued.
  A provider that does not vouch for the address (no `email_verified: true`)
  and may not create accounts gets the ordinary provisioning `403` instead, so
  a closed provider cannot be used to ask which addresses have accounts here.
* **Settings → Security → Link *provider*** starts the provider round trip from
  a signed-in session (a personal access token cannot start it) and attaches
  the identity to that session's account. The identity's address does not have
  to match the account's. An identity already linked to another account stays
  where it is (`409`).
* An account created by a first SSO sign-in has no password. Its last provider
  link and its last passkey cannot be removed (`409`), because nothing would
  let its owner back in.

**Upgrading:** people who used to rely on the automatic match — a local account
whose address equals their SSO address, or one provider account reached through
a second provider — now get the `409` on their next first sign-in through a
provider they never linked. They sign in the way they did before (password, or
the provider already linked) and link the new one from **Settings → Security**.
Identities that are already linked keep signing in unchanged.

> **Upgrading.** The switch is turned off for GitHub, Google and GitLab where
> nobody has set them up: switched off, and without a client id and secret. Any
> other provider keeps the answer it has, which for one from an early version is
> **on** without anybody having chosen it. If it is a public IdP (`github.com`,
> `google.com`), look at that first: with it on, anyone with an account *there*
> can have one *here*, and `PLOMBIR_GIT_REGISTRATION=closed` does not change that.

### Secrets and rotation

`PLOMBIR_GIT_JWT_SECRET` signs tokens. The at-rest key encrypts TOTP secrets, CI
secrets, mirror and LDAP passwords, SSO client secrets, and OAuth tokens. On a
normal first start the server generates `/data/encryption_key`, mode `0600`, and
keeps reusing it from the bind-mounted data directory. It is deliberately not
derived from the JWT secret, so rotating `PLOMBIR_GIT_JWT_SECRET` only invalidates
sessions and never needs a second manual `.env` step.

`PLOMBIR_GIT_ENCRYPTION_KEY` still wins over the file for an external KMS or
vault. It must be a value of its own: a server whose at-rest key equals
`PLOMBIR_GIT_JWT_SECRET` refuses to start on a database that holds nothing
encrypted yet, and on one that does it starts with a warning until you move the
data to a key of its own with `rotate-encryption-key` below. One value in both
means a leaked signing secret is a leaked encryption key. `[auth].key_file` changes its location; by default it is beside
`[server].host_key`. The startup marker in the database makes a substituted or
deleted key file fail immediately with the recovery source named, rather than
letting MFA, CI and mirror operations fail later. A blank
`PLOMBIR_GIT_JWT_SECRET=` in `.env` counts as unset, not as "the empty secret".

**Upgrading a quick-start stack (`docker-compose.yml`) started from an older
image.** Older images ran without `--host-key`, so the server kept the at-rest
key and the SSH host key in `/home/plombir-git/.ssh/` inside the container, not
on the volume. Recreating the container (`docker compose up -d` after a `pull`
or `build`) drops both, and the next start refuses the database because its key
check no longer matches. Copy them onto the volume **before** you upgrade, while
the old container is still running:

```bash
docker compose exec plombir-git sh -c '
  cp -p /home/plombir-git/.ssh/encryption_key /data/encryption_key &&
  cp -p /home/plombir-git/.ssh/id_ed25519 /data/ssh_host_key'
```

The current image passes `--host-key /data/ssh_host_key`, so the server finds
both there from then on. If the old container is already gone, the key went
with it, and the start refuses with a message naming the columns it can no
longer open: those values (TOTP seeds, CI secrets, mirror, LDAP and SSO
passwords) cannot be recovered by anyone and have to be cleared and re-entered. The `docker-compose.hostdir.yml` layout was
never affected; its config pins `[server].host_key` under `/data`.

If the encryption key itself leaks, move the database onto a new one with the
server stopped. The `docker compose stop` below is not advisory: the command
refuses to start while a Plombir Git server runs on the database, on SQLite,
PostgreSQL and MySQL alike, and `--dry-run` too. With several servers on one
database, stop all of them.

```bash
docker compose stop plombir-git
docker compose run --rm plombir-git plombir-git rotate-encryption-key \
    --db-url "sqlite:///data/plombir-git.db?mode=rwc" \
    --host-key /data/ssh_host_key \
    --new "$NEW_KEY" --dry-run   # reports, changes nothing
docker compose run --rm plombir-git plombir-git rotate-encryption-key \
    --db-url "sqlite:///data/plombir-git.db?mode=rwc" \
    --host-key /data/ssh_host_key \
    --new "$NEW_KEY" --yes
# then replace /data/encryption_key with the new value (mode 0600),
# or update PLOMBIR_GIT_ENCRYPTION_KEY in .env for an external key source
docker compose up -d plombir-git
```

`plombir-git` appears twice on purpose: the first names the compose service,
the second the program. The image's entrypoint is only `tini --`, an init that
runs whatever it is given, so whatever follows the service *is* the command: a
subcommand written straight after the service name
asks Docker to execute a program of that name, and it fails with `executable
file not found in $PATH`.

`docker compose run` replaces the image's own command, so the database has to be
named here: without `--db-url` (or `--config /app/plombir-git.toml`, if you deploy
with a config file) the command falls back to `sqlite://./plombir-git.db?mode=rwc`
under `WORKDIR /app` and re-encrypts an empty file it just created. The same
applies to every admin subcommand below.

Keep the old key until the server has come up under the new one — it is what
opens anything the pass reported as unreadable.

For a separately hosted frontend, set `PLOMBIR_GIT_CORS_ORIGINS` to the browser
origin. Plombir Git also adds those origins, plus matching `ws://` or `wss://`
origins, to CSP `connect-src`. Use `PLOMBIR_GIT_CSP_CONNECT_SRC` only for extra
API/WebSocket origins not covered by CORS. With `PLOMBIR_GIT_CORS_ORIGINS` unset
or blank, Plombir Git emits no CORS permission headers.

Outbound webhooks require `https://` by default. For a deliberately plaintext
receiver on an operator-controlled development network, set
`[webhooks].allow_insecure_http = true` in `plombir-git.toml`; the private,
loopback, and link-local SSRF checks remain active.

### Volumes
| Path | Purpose |
|------|---------|
| `/data` | Repos, SQLite DB, logs, the SSH host key (`ssh_host_key`) and the at-rest key (`encryption_key`) — all persistent |

### Several servers on one database

Several servers can share one PostgreSQL or MySQL database under two conditions:

- They share **one repository root** (`/data/repos`). The database says where a
  repository is, and its bytes have to be there for every server.
- **File locks on that directory work between their hosts.** A server that moves
  or deletes a repository, deletes an account or an organization, or merges a pull
  request holds a lock file in `<repo root>/.locks` meanwhile. The others leave whatever is locked
  alone, and finish an operation once its lock is free, which is when the server
  that ran it has died. Each server also holds a file of its own there while it
  runs. Once that lock is free, the mirrors, LFS uploads and registry pushes it
  was working on are free within a minute as well, and what its unfinished
  uploads left on the disk is removed. An import and a pipeline of the embedded
  runner have such a file too: a server that starts, or finds one silent for
  long, leaves it alone while its server is alive. Otherwise the import is
  marked failed within two minutes, to be started again, and the pipeline goes
  on.

Servers on one host with a local disk meet both. On NFS or SMB, check the second
one: a lock that was granted does not prove it. NFS mounted with `nolock` or
`local_lock=flock` (or `all`) grants the same lock to every host, and so two
servers can work on one repository at once. To check, run on one host

```bash
flock /path/to/repos/.lock-check sleep 60
```

and meanwhile on the other

```bash
flock --nonblock /path/to/repos/.lock-check true && echo "NOT SAFE" || echo "locked, as it should be"
```

Run a single server where that prints `NOT SAFE`, or where file locks are not
supported at all (the server says so in its log when it deletes or moves
something).

**On a file system without file locks** moves and deletions still work, and one
server keeps its own requests apart. Nothing keeps a second process out, so run
exactly one server there, and no `plombir-git` command that moves or deletes
repositories, accounts or organizations while it runs. Recovery changes nothing
there, on SQLite either:

- A repository whose move or deletion was interrupted stays as it is until the
  next rename, transfer or deletion of it. That request first puts the storage
  where the database says it belongs.
- An account or organization whose deletion was interrupted stays closed. Open it
  again by hand, as described under **Upgrading** below, and delete it once more.
- A pull request whose merge was interrupted stays `merging` until somebody
  merges, closes or opens it.
- What an interrupted upload, repository creation or fork left on the disk is
  removed at the next start, and so is an interrupted deletion of a release, an
  artifact, a cache or a package version undone or finished. On PostgreSQL and
  MySQL this waits for a start at least an hour later. Elsewhere it takes a
  running server a minute.
- On PostgreSQL and MySQL, what a server was working on when it was killed stays
  locked for a while: a mirror or a push mirror for six hours, an LFS object or a
  registry blob for 15 minutes.

If a lock fails for any other reason, such as an NFS server whose lock manager
does not answer, the request is refused before it changes anything, and the
error is in the server log. Recovery tries again within the hour.

Do not delete `.locks` or anything in it while a server is running. The files are
empty: one for each repository, account or organization that was ever moved or
deleted, one for each pull request that was ever merged, closed or reopened, and
one for each import and each pipeline of the embedded runner.
The file of a server is deleted by the others, or at the next start.

A server that hangs in the middle of such an operation keeps its lock, and
requests for that repository are answered `409` until you stop that server.
Another one then finishes the operation within a minute or two.

If a server loses the database in the middle of such an operation, it cannot
know whether its last change was saved. It then answers with an error, leaves the
storage as it is, and refuses further moves and deletions of that repository with
`409` until the database has answered. That takes no action of yours: the next
pass, or the next such request, finds out and finishes the operation either way.

**Upgrading:** versions up to v0.4.6 take no such locks, so a newer server cannot
tell whether an older one is still at work. Before you start the first new server,
stop every old one, and let every `plombir-git` command of the old version that
changes data finish. Do not run old and new versions side by side.

What an old version left unfinished is settled when a new server starts, once it
is an hour old (at once on SQLite, which has a single server). On PostgreSQL and
MySQL anything younger than that waits for the **next start**: a running server
does not come back to it, and until then it refuses to move or delete that
repository. The refusal says so: restart the server an hour after the old one
stopped.

On PostgreSQL and MySQL a deletion of an account or organization that an old
server did not finish is only reported in the log. To finish it, open the row
again (`UPDATE users SET deleted_at = NULL WHERE id = …`, or `organizations`)
with the id from the log, and delete the account or organization once more.

### Upgrading from v0.4.6

**Before the day**

- **Database server.** MySQL has to be 8.0 or newer and MariaDB 10.10.1 or newer;
  the migrations refuse an older one before they change anything. A *new*
  installation on MySQL, or on MariaDB with its binary log on, also needs
  `log_bin_trust_function_creators`, see
  [MySQL and MariaDB](../docs/install.md#mysql-and-mariadb). A database that
  v0.4.6 has run on does not.
- **Time zone.** On MySQL and MariaDB, remove a `timezone` other than `+00:00`
  from `database_url` when you upgrade. v0.4.6 stored its times shifted by it, so
  every date it wrote moves by that much: with `+03:00` a token expires three
  hours earlier than it was set to, with `-05:00` five hours **later**. After the
  upgrade look through the expiry dates of tokens and the due dates of
  milestones, and replace a token that must not live longer. Without the setting
  nothing moves.
- **Time and disk space.** On MySQL and MariaDB the migrations copy some thirty
  tables, `pipelines`, `pipeline_jobs`, `pull_requests` and `packages` among
  them, some more than once. The database needs free space for the largest of
  them, and the server answers nothing until they are done. On PostgreSQL and
  SQLite they add columns and indexes and update rows.
- **Configuration.** A setting the server cannot read now stops the start, and the
  message names it. Look at `external_url`: it has to begin with `http://` or
  `https://` and have no query, fragment or credentials. `[audit].batch_size` is
  a number from 1 to 10000, and `PLOMBIR_GIT_ATTESTATION_ENABLED` is `true` or
  `false`.
- **Compose file.** The files here have `stop_grace_period: 45s`. Add the line to
  a copy of your own, or Docker kills the server after 10 seconds, in the middle
  of what it is finishing. The line holds for containers made after it was added:
  stop the one that runs now with `docker compose stop -t 45`. With plain Docker
  it is `docker stop -t 45`.
- **Reverse proxy.** It has to speak HTTP/1.1 to the server, see
  [Reverse proxy](#reverse-proxy).
- **Runners in a container** with a fixed `hostname:` need the machine id of their
  host, `-v /etc/machine-id:/etc/machine-id:ro`, to clean up after a reboot.

**The upgrade**

1. Let the running CI jobs finish, or cancel their pipelines. A runner of v0.4.6
   gives up on reporting a result when the server is away for more than two
   seconds; the job then ends as `failed` about ten minutes later, and its log is
   lost. Finish pipelines that wait for somebody too: they keep the old reading of
   `if:` until they are retried.
2. Stop every server of the old version, and let every `plombir-git` command that
   changes data finish. Old and new versions must not run side by side, not on
   two hosts either: v0.4.6 does not take the
   [locks](#several-servers-on-one-database) the new one relies on, and the new
   one does not see it.
3. Back up the database, the repository storage, the configuration and the keys.
   v0.4.6 does not start on a database the new version has migrated, so this
   backup is the [way back](#rolling-back-across-a-migration). The server is
   stopped by now: on SQLite put `docker compose run --rm` in place of
   `docker compose exec` in the command under
   [Taking one by hand](#taking-one-by-hand), and run it before you change the
   image.
4. Start one server of the new version, or run
   `plombir-git migrate --config /app/plombir-git.toml`, and wait for it. A
   migration that is interrupted goes on at the next start.
5. Upgrade the external runners right after the server, never before: a server of
   v0.4.6 hands the job of a runner it no longer hears of to another one, and a
   deploy may run twice. An older runner beside the new server
   [goes on with most jobs](../docs/runner.md#when-a-runner-loses-a-job).

**Afterwards**

- On PostgreSQL and MySQL, a move or a deletion that v0.4.6 left half done less
  than an hour before is finished by the first start that comes an hour after it.
  Restart the server then if something was cut short; until then it refuses to
  move or delete that repository.
- Look at the sign-in providers, as said
  [above](#who-may-get-an-account-through-an-identity-provider).
- On MariaDB, list the tokens and milestones without an end: a far date may have
  been lost ([how](../docs/cli.md#limits-mariadb-lost)).
- On MySQL and MariaDB, a team in `CODEOWNERS` and an environment in a workflow
  are found only when written with the capitals of their name. So is a sign-in
  provider: the callback address registered with it has to have the slug in
  `/auth/sso/<slug>` as it is stored here.
- The server names, at every start, the protection rules a direct push goes
  around. A later release turns "require pull request" on in them, see
  [branch protection](../docs/branch-protection.md).
- The tool cache of CI jobs has moved, and the old directory is not used any
  more. It is deleted after 14 days in which nothing in it was
  read or changed. On a disk mounted with `noatime` that cannot be told, and it
  stays: delete `_ci_tool_cache` in the server's `repo_root` yourself, and
  `plombir-git-runner/tool-cache` in the temporary directory of each external
  runner, once no v0.4.6 runner is left on the machine. `_ci_tool_caches` and
  `tool-caches`, with an `s`, are the ones in use.
- If you uncommented the `runner` service of a compose file, take `--runner-id` and
  `--token` out of its `command:` and pass `PLOMBIR_GIT_RUNNER_ID` and
  `PLOMBIR_GIT_RUNNER_TOKEN` under `environment:`, as the file has it now. The old
  form still works, but every account of the machine can read the token there.
- A deletion whose audit entry cannot be written is refused with `500`. If
  deletions fail, look for the cause in the server log first.

### Runtime Binaries

The Docker image includes all runtime binaries:

| Binary | Purpose |
|--------|---------|
| `plombir-git` | Main server and admin CLI |
| `plombir-git-runner` | Standalone CI runner agent |
| `plombir-git-mcp` | MCP stdio server |

The server needs **git 2.38 or newer** on its `PATH` and refuses to start on
anything older: import and mirror clones pin the remote's checked address
through `http.curloptResolve`, a key git before 2.38 silently ignores, which
would let the clone resolve the host itself and bypass the SSRF guard. The
image's runtime stage is Debian bookworm, whose git (2.39) satisfies this. The
merge queue goes by the `.gitattributes` of the target branch only with git 2.41
or newer, so not in the image; the other ways to merge always do. When
running the binary outside the image, check `git --version` — Debian 12 and
Ubuntu 24.04 are fine, Ubuntu 22.04 (2.34) is not without the `git-core` PPA.
The runner does not need git at all: it receives workspaces from the server as
archives. It runs a job without a container image as a shell on its own host, as
the user it runs as, unless `containers_only = true` in its `runner.toml` (or
`--containers-only`) refuses such a job; `ci.allow_host_runner` is about the
server's own runner. Turn it on for every runner with Docker
([docs/runner.md](../docs/runner.md#jobs-only-in-containers)). Give a runner
without it a user and a machine that hold nothing the authors of its jobs may not
read.

### SQLite Backup / Restore

**The server backs itself up.** `deploy/plombir-git.docker.toml` ships with:

```toml
[backup]
enabled = true
dir = "/data/backups"
interval_hours = 24
keep_last = 7
```

A background task inside the server takes a `VACUUM INTO` snapshot every
`interval_hours` and deletes everything but the newest `keep_last`, so there is
no cron entry to forget on one particular host — and the snapshot is taken from
the pool the server is already using, which is the one thing a manual
`backup-db` cannot guarantee. Snapshots are named
`plombir-git-<UTC timestamp>-<uuid>.db`; rotation only ever deletes files matching
that exact shape, so a hand-made backup left in the same directory is safe.

Things worth knowing before you rely on it:

| | |
|-|-|
| **Disk** | Budget `keep_last` × the size of `/data/plombir-git.db`. |
| **Startup check** | An unwritable `dir` fails the start with the path and the uid, rather than surfacing a day later as a warning. Set `enabled = false` if you do not want scheduled backups. |
| **Non-SQLite** | `enabled = true` on PostgreSQL/MySQL fails the start by design — `VACUUM INTO` cannot snapshot them. Schedule `pg_dump` / `mysqldump` and leave this off. |
| **Not covered** | `/data/repos`. A database backup restores users, issues, PRs and settings; the git data is a separate artifact. Snapshot the whole `/data` volume, or decide explicitly that bare repos are recoverable from developer clones. |
| **Monitoring** | `plombir_git_db_backup_last_success_timestamp_seconds` and `plombir_git_db_backups_total{status}`. The `BackupTooOld` / `BackupRunsFailing` rules in `deploy/prometheus/alerts.yml` read them. |
| **Verify it** | Restore one. A backup that has never been restored is a file, not a backup — use the `restore-db` recipe below against a throwaway `--db-url`. |

The first snapshot of a process is due from the newest file already in `dir`,
not from the boot, and never sooner than a minute after start: a server
restarted more often than `interval_hours` still gets backed up, and one stuck
in a crash loop does not snapshot on every boot and rotate the good copies out.

#### Taking one by hand

Backups use SQLite `VACUUM INTO`, so they can be taken while Plombir Git is
running:

```bash
docker compose exec plombir-git sh -lc \
  'mkdir -p /data/backups && plombir-git backup-db \
    --db-url "sqlite:///data/plombir-git.db?mode=rw" \
    "/data/backups/plombir-git-$(date +%Y%m%d-%H%M%S).db"'
```

Restore requires the main service to be stopped so the database file is not in
use:

```bash
docker compose stop plombir-git
docker compose run --rm plombir-git plombir-git restore-db \
  --db-url "sqlite:///data/plombir-git.db?mode=rwc" \
  --force \
  /data/backups/plombir-git-YYYYMMDD-HHMMSS.db
docker compose up -d plombir-git
```

The backup is copied beside the database and checked there before anything else
is touched: a file that is not SQLite, is damaged, belongs to another program
or was written by a newer version of Plombir Git is refused, and the current
database stays as it was. A backup of an older version is taken; the next start
migrates it. A server that was stopped with `docker compose stop` or `SIGTERM`
has moved everything into the `.db` file, so a copy of that one file is
complete. After `SIGKILL` or a crash it is not: a `-wal` file is left beside it
then, and belongs to it. A database copied by hand together with a non-empty
`-wal` is refused too, because the file alone is missing what is still in the
log; make the backup with `backup-db`.

The replaced database is not deleted. It stays beside the restored one as
`plombir-git.db.before-restore-<UTC time>`, with its `-wal` under the same name,
and opens as a database again. So a restore needs free space for a second copy;
delete the old one once the instance has proved itself. The restored file is
always `0600`, whatever mode the backup had.

If the restore is killed halfway, `plombir-git.db.restore-in-progress` stays
beside the database. It records which file was renamed to what, and until it is
resolved neither the server nor any other command opens the database. Run the
`restore-db` command again, with or without the backup file still there: it
undoes or finishes the interrupted restore, says which, and does nothing else.
Its exit status is 0 only if the backup you named is now in place; otherwise run
it once more to restore. It also asks for another run, with a non-zero status,
when a file is in place but its directory could not be synced to the disk.
Do not delete the record by hand: without it a server starts on whatever files
happen to be there. If the command says the record cannot be used, follow
[the steps in the CLI guide](../docs/cli.md#when-the-restore-record-cannot-be-used).

If you deploy with a config file, pass `--config /app/plombir-git.toml` instead of
`--db-url`: every DB-touching subcommand (`migrate`, `rebuild-fts`, `backup-db`,
`restore-db`, `rotate-instance-key`, `revoke-instance-key`, `instance-key-status`,
`rotate-encryption-key`, `create-admin`, `set-org-owner`,
`import`, `index-repo`, `reset-mfa`, `disable-maintenance`, `package list`,
`package check`) reads `[database].url` from it, so the admin
command and the server cannot end up pointed at two different databases.
Passing **neither** falls back to `sqlite://./plombir-git.db?mode=rwc` relative to
the current directory — the container's `WORKDIR /app` unless `docker exec -w`
says otherwise — where no database lives. `backup-db` refuses that address and
creates nothing, but `migrate` is allowed to create a database, so there it
would build and migrate a new empty one that the server never opens. Pass the
flag.

CLI commands that can apply pending migrations against file-backed SQLite use
the same offline contract as restore. `migrate`, `import`, and `package list`
enforce it through a process lease, so stop the service before running any of
them. For example:

```bash
docker compose stop plombir-git
docker compose run --rm plombir-git plombir-git migrate --config /app/plombir-git.toml
docker compose up -d plombir-git
```

The `.plombir-git.lock` and `.open.plombir-git.lock` sidecars next to the
database are persistent by design; do not delete them as stale PID files. The
locks themselves are owned by the OS and are released automatically when the
process exits. The first keeps a second server, a migration and other offline
commands apart; the second is held by every process that has the database open,
and keeps `restore-db` away from it.

On PostgreSQL and MySQL there is no sidecar, so nothing refuses to migrate
beside a running server. Stop every server of the previous version yourself
before the upgrade: a migration may rewrite or drop what an old server is still
writing to, and the migration lock does not hold application writers back.
Migration processes are serialised, in the database rather than the
filesystem — `pg_advisory_lock` / `GET_LOCK` — because applying two migration
runs at once makes them collide inside `CREATE TABLE`. Whoever arrives second waits for the
first (up to five minutes) and then applies whatever is left, which is usually
nothing. The lock is held by a database session, so a killed migrator releases
it immediately and the next boot is not blocked by a leftover.

#### PostgreSQL/MySQL CI schema widening (`m20260830_000001`)

This migration widens the historical pipeline ids to `BIGINT`, converts
`pipeline_jobs.updated_at` to the entity's timestamp type, and rebuilds the
`ci_environment_approvals.job_id` foreign key. PostgreSQL takes table locks for
the type changes; MySQL may rebuild the tables and its DDL is not transactional.
Migrate it in an offline window:

1. Stop Plombir Git servers and runners that write pipelines. Confirm there are
   no remaining application sessions or long transactions holding the five CI
   tables.
2. Record row counts for `pipelines`, `pipeline_stages`, `pipeline_jobs`,
   `ci_environments`, and `ci_environment_approvals`. Take a native physical or
   logical backup (`pg_dump --format=custom` or `mysqldump
   --single-transaction`) and restore it into a throwaway database before
   proceeding. A successful dump command alone is not verification.
3. Run the new binary's `plombir-git migrate --config /app/plombir-git.toml`. Do not
   start the new server until it exits successfully.
4. Verify that every CI id/FK is `BIGINT`; `pipeline_jobs.updated_at` is
   `timestamp without time zone` on PostgreSQL or `datetime` on MySQL; and the
   approval → job foreign key still has `ON DELETE CASCADE`. Compare all five
   row counts with the preflight snapshot, then create and complete one ordinary
   CI job before reopening traffic.

The migration is deliberately forward-only: narrowing a newly accepted id
above `i32::MAX` is not a safe rollback. If the database migration itself is
only partly applied on MySQL or post-migration verification fails, keep
Plombir Git stopped and restore the verified backup; do not hand-edit columns back
to `INT`.

#### Rolling back across a migration

A binary refuses to start on a database that has a migration it does not know:

```text
Error: migration failed
    Custom Error: Migration file of version 'm20260830_000001_align_ci_schema_types' is missing, this migration has been applied but its file is missing
```

That holds on every backend and for every release that adds a migration, so
starting the previous image is never a rollback on its own. Rolling back means
the previous image **plus** the database backup taken before the upgrade
(`restore-db` on SQLite, the native restore on PostgreSQL/MySQL). Whatever was
written after the upgrade is lost with it, so take that backup immediately
before the switch and keep the previous image tagged until the new one has
proved itself.

Jobs that were running when the backup was taken are shown as running again,
also those the new version has finished since. Cancel their pipelines after the
previous version has started and before you restart the external runners: a
runner that starts again hands such a job back, and it runs a second time. Until
its runner is restarted, the job stays shown as running.

### Ports
| Port | Protocol |
|------|----------|
| 8080 | HTTP |
| 2222 | SSH Git |

---

## 📊 Observability Stack

## Overview

This is a production-grade observability stack for Plombir Git, providing:

- **Metrics**: Prometheus scrapes `/metrics` every 15s
- **Alerting**: Alertmanager routes alerts by severity (critical/warning/info)
- **Visualization**: Grafana dashboards (auto-provisioned)
- **Host metrics**: Node Exporter for CPU/memory/disk

## 🚀 Quick Start

```bash
# 1. A Grafana admin password in deploy/.env — the stack refuses to start
#    without one, rather than coming up as admin/admin.
cd deploy
sed -i.bak "s/^GRAFANA_ADMIN_PASSWORD=.*/GRAFANA_ADMIN_PASSWORD=$(openssl rand -hex 16)/" .env
rm -f .env.bak

# 2. Replace the placeholder receivers in alertmanager/alertmanager.yml with
#    your Slack webhook / PagerDuty key / webhook URL. As shipped, every alert
#    is dropped; ./start-observability.sh refuses to start until they are
#    replaced (PLOMBIR_GIT_ALERTS_UNROUTED=1 starts it anyway, knowingly).

# 3. Start the stack
./start-observability.sh

# Access points — every port is published on 127.0.0.1 only: Prometheus and
# Alertmanager have no authentication of their own, and node-exporter
# describes the host. Use an SSH tunnel or an authenticating proxy.
# - Prometheus:  http://localhost:9090
# - Grafana:     http://localhost:3000 (GRAFANA_ADMIN_USER / GRAFANA_ADMIN_PASSWORD)
# - Alertmanager: http://localhost:9093

# View logs
docker compose -f docker-compose.observability.yml logs -f

# Apply an edited prometheus.yml / alerts.yml. Prometheus runs without
# --web.enable-lifecycle (its reload/quit endpoints have no authentication),
# so reload by restarting the container:
docker compose -f docker-compose.observability.yml restart prometheus
```

Prometheus scrapes the app at `plombir-git:8080` through the shared Docker
network `plombir-git-net`; start the main Plombir Git compose service first.

### `/metrics` and the outside world

`GET /metrics` is served on the main HTTP port, so a reverse proxy that forwards
everything publishes it: business counters, the rate of failed logins, traffic
per route. Do one of:

* refuse `/metrics` at the proxy (Caddy: `respond /metrics 404`; nginx:
  `location = /metrics { return 404; }`) — Prometheus scrapes the app over the
  internal Docker network, not through the proxy;
* set `[observability].metrics_token` (or `PLOMBIR_GIT_METRICS_TOKEN`): a scrape
  without `Authorization: Bearer <token>` is then answered `401`. Give the same
  token to Prometheus with `authorization: { credentials: <token> }` on the
  `plombir-git` job;
* set `[observability].metrics_enabled = false` if nothing scrapes the instance
  — the route then answers `404`.

The server logs a warning at startup while `/metrics` is open to anyone.

## 📈 Available Metrics

### HTTP Metrics
| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `http_requests_total` | Counter | method, route, status | Total HTTP requests |
| `http_request_duration_seconds` | Histogram | route | Request duration |
| `http_requests_in_flight` | Gauge | - | Current in-flight requests |

### Database Metrics
| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `db_queries_total` | Counter | operation | Total DB queries |
| `db_query_duration_seconds` | Histogram | operation | Query duration |

### Git Metrics
| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `git_operations_total` | Counter | operation (`fetch`\|`push`) | Authorized upload-pack/receive-pack count |
| `git_operation_duration_seconds` | Histogram | - | Git op duration (fetch + push) |

### CI/CD Metrics
| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `ci_pipelines_total` | Counter | status | Pipeline count by terminal status |
| `ci_jobs_total` | Counter | status | Job count by outcome (success/failed/error) |
| `ci_jobs_running` | Gauge | - | Currently running jobs — **sampled** from the `running` rows every 60s by the gauge sink, so a job shorter than one sampling interval may never appear in it (`ci_jobs_total` is the throughput series) |
| `ci_job_duration_seconds` | Histogram | - | Job execution duration (runner start→finish) |

> **Note.** All metric families — HTTP, rate-limit, Git, CI/CD, Database,
> Business, and Security — are registered *and* emitted; their panels/alerts are
> live. The CI/CD family is emitted by **both** executors: the external runner
> through its `finish` handler, and the embedded in-process runner
> (`ci.external_runners = false`, the default) through the
> `rg_core::metrics_hook` observers. Both execution modes must report CI
> metrics; check them when changing either runner.

### Business Metrics
| Metric | Type | Description |
|--------|------|-------------|
| `plombir_git_users_registered_total` | Counter | User accounts created — self-service registration **and** LDAP/SSO first-login auto-provision (provenance split via `plombir_git_auth_events_total{event="provision",outcome="ldap"\|"sso"}`; refusals are a separate series, `event="provision_refused",outcome=<rule>`, and never count as an account) |
| `plombir_git_repos_created_total` | Counter | Repos created |
| `plombir_git_repos_deleted_total` | Counter | Repos deleted — the REST endpoint **and** the cascades that retire repositories without one of their own (deleting an organization or an account), so this counter and the `plombir_git_repositories` gauge describe the same event |
| `plombir_git_repos_forked_total` | Counter | Repos forked |
| `plombir_git_issues_opened_total` | Counter | Issues opened — filed over the REST API **and** replayed by a repository import, which files through the same repository-local number allocator and owns no handler of its own |
| `plombir_git_issues_closed_total` | Counter | Issues closed — the transition the REST endpoint performs **and** an imported issue that arrives already closed, so `opened - closed` is not permanently wrong by the imported history |
| `plombir_git_prs_opened_total` | Counter | PRs opened — the REST endpoint **and** a repository import, for the same reason as issues |
| `plombir_git_prs_merged_total` | Counter | PRs merged — the REST endpoint, auto-merge and the merge queue (all through `merge_pr`) **and** an imported pull request that arrives already merged, which is written in one insert and never reaches `merge_pr` |
| `plombir_git_stars_total` | Counter | Stars given |
| `plombir_git_webhook_deliveries_total` | Counter (labels: status) | Webhook deliveries |
| `plombir_git_ws_connections` | Gauge | Active WS connections |
| `plombir_git_users` | Gauge | Total registered users |
| `plombir_git_repositories` | Gauge | Total non-deleted repos |
| `plombir_git_db_backups_total` | Counter (labels: status) | Scheduled database backup runs |
| `plombir_git_db_backup_last_success_timestamp_seconds` | Gauge | When the last scheduled backup was written; read from `[backup].dir` at start, 0 while there is none, absent without `[backup].enabled` |
| `plombir_git_ssh_up` | Gauge | 1 while the SSH server accepts connections, 0 when it failed to start, stopped, or cannot take one now (out of file descriptors); the last passes by itself |

### Health Endpoints

All three are public and name what failed, never why; the reason is in the
server log.

| Endpoint | Answers `503` when |
|----------|--------------------|
| `/livez` | never, while the process answers |
| `/readyz` | the database or the repository storage cannot be used |
| `/health` | as `/readyz`, or git cannot be run. Its `checks` also report `smtp` and `ssh` (`ok`, `starting` or `down`), which do not change the status |

A busy SSH port therefore leaves the instance in the load balancer: HTTP works
without SSH. Watch `checks.ssh` or `plombir_git_ssh_up`.

## 🔔 Alert Rules

### HTTP Alerts
- **HighErrorRate**: 5xx rate > 5% for 5+ minutes (critical)
- **SlowRequestDuration**: P95 > 1s for 10+ minutes (warning)
- **HighInFlightRequests**: > 100 in-flight for 5+ minutes (warning)

### Database Alerts
- **SlowDatabaseQueries**: P95 query > 500ms for 10+ minutes (warning)
- **HighDatabaseQPS**: > 1000 QPS for 5+ minutes (info)

### Git Alerts
- **SlowGitFetch**: P95 git op > 30s for 15+ minutes (warning)
- **HighGitOperationFailure**: Git 5xx > 0.1 req/s (critical)

### CI/CD Alerts
- **HighPipelineFailureRate**: > 30% failure for 30+ minutes (warning)
- **CIJobQueueBuildup**: > 50 jobs running for 15+ minutes (warning)

### Health Alerts
- **PlombirGitDown**: Target down for 2+ minutes (critical, pages on-call)
- **SshServerDown**: Git over SSH is not served for 5+ minutes while HTTP is (critical)
- **HighMemoryUsage**: Memory > 90% for 10+ minutes (warning)
- **LowDiskSpace**: Disk > 85% for 10+ minutes (warning)

### Backup Alerts
- **BackupTooOld**: No successful backup for 36+ hours (critical)
- **BackupRunsFailing**: One or more scheduled backup failures in the last hour (warning)

### Push Mirror Alerts
- **PushMirrorBehind**: An enabled push mirror has not received a change for over an hour (warning). `plombir_git_push_mirror_max_lag_seconds` is the age of the oldest change still waiting; `plombir_git_push_mirrors_failing` counts the mirrors whose last push failed, and each one shows its error under the repository's **Settings → Push mirrors**.

## 🔭 Distributed Tracing (OpenTelemetry)

Beyond Prometheus metrics, Plombir Git can export **distributed traces** over
OTLP/HTTP (protobuf) to any OpenTelemetry collector (Tempo, Jaeger, the OTel
Collector, Honeycomb, …). Tracing is **opt-in** and independent of `/metrics`.

Enable it via `[observability]` in `plombir-git.toml` or the standard env vars:

```toml
[observability]
otlp_endpoint = "http://localhost:4318"   # /v1/traces is appended automatically
# service_name = "plombir-git"
# sample_ratio = 1.0                       # 0.0..=1.0 head sampling
```

```bash
# Equivalent via the standard OpenTelemetry environment variables:
export OTEL_EXPORTER_OTLP_ENDPOINT="http://localhost:4318"
export OTEL_SERVICE_NAME="plombir-git"
```

With no endpoint configured, none of the tracing machinery runs. When enabled,
each HTTP request produces an `http_request` span (method, path, query, status,
request_id — the query string with credential-bearing parameters such as
`token`, `code`, `state` or `signature` replaced by `[redacted]`) plus any
nested `tracing` spans, and the W3C `traceparent` header is
honoured so traces stitch across services. Spans are batched on a background
thread and flushed on graceful shutdown.

## 📋 Dashboard Panels

The main dashboard (`plombir-git-main`) includes:

- Grafana panel `1`: **📊 Request Rate (QPS)** — per-route traffic
- Grafana panel `2`: **⏱️ P95 Request Latency** — p95/p99 latency distribution per route
- Grafana panel `3`: **❌ Error Rate (5xx)** — 4xx/5xx per route
- Grafana panel `4`: **🚀 In-Flight Requests** — current load
- Grafana panel `5`: **💾 DB Query Rate** — database load by operation
- Grafana panel `6`: **🐢 P95 DB Latency** — slow query detection
- Grafana panel `7`: **📦 Git Operations** — clone/push/pull rate
- Grafana panel `8`: **🔄 CI Pipeline Status** — pie chart of pipeline outcomes
- Grafana panel `9`: **⚙️ Running CI Jobs** — active CI load
- Grafana panel `10`: **💚 Health Status** — up/down indicator
- Grafana panel `11`: **🧠 Memory Usage** — gauge
- Grafana panel `12`: **💽 Disk Usage** — gauge
- Grafana panel `13`: **🖥️ CPU Usage** — gauge

## 🔧 Configuration

### Environment Variables
```bash
# Grafana admin, read from deploy/.env. The password has no default — the
# stack refuses to start without one. Generate it, do not invent it:
#   sed -i.bak "s/^GRAFANA_ADMIN_PASSWORD=.*/GRAFANA_ADMIN_PASSWORD=$(openssl rand -hex 16)/" .env
GRAFANA_ADMIN_USER=admin
GRAFANA_ADMIN_PASSWORD=<output of: openssl rand -hex 16>

# Alertmanager (set in alertmanager.yml)
SLACK_WEBHOOK_URL=https://hooks.slack.com/services/...
PAGERDUTY_SERVICE_KEY=your-pagerduty-key
```

### Adding New Metrics

In `crates/rg-http/src/metrics.rs`:

```rust
// 1. Add metric in the appropriate module
pub static MY_METRIC: OnceLock<IntCounter> = OnceLock::new();

// 2. Register in register() function
let m = IntCounter::with_opts(Opts::new("my_metric", "Help text"))?;
MY_METRIC.set(m.clone()).map_err(...)?;
registry.register(Box::new(m))?;
```

In `crates/rg-http/src/metrics.rs` (recorder module):

```rust
pub fn my_event() {
    if let Some(c) = business::MY_METRIC.get() {
        c.inc();
    }
}
```

In API handler:
```rust
metrics::recorder::my_event();
```

## 🔗 Architecture

```
┌──────────────────┐  scrape   ┌─────────────────┐
│  Plombir Git       │ ────────▶ │  Prometheus     │
│  :8080/metrics   │  15s      │  :9090          │
└──────────────────┘           └────────┬────────┘
                                        │
                                        ▼
┌──────────────────┐           ┌─────────────────┐
│  Node Exporter   │ ────────▶ │  Alertmanager   │
│  :9100           │           │  :9093          │
└──────────────────┘           └────────┬────────┘
                                        │
                ┌───────────────────────┼───────────────────────┐
                ▼                       ▼                       ▼
        PagerDuty                 Slack                  Email
```

## 📚 References

- [Prometheus docs](https://prometheus.io/docs/)
- [Grafana provisioning](https://grafana.com/docs/grafana/latest/administration/provisioning/)
- [Alertmanager](https://prometheus.io/docs/alerting/latest/alertmanager/)
