# The `plombir-git` command line

[← README](../README.md)

## CLI

Beyond `serve`, the `plombir-git` binary offers:

| Command | Purpose |
|---------|---------|
| `serve` | Start the server (HTTP + SSH) |
| `trial` | Start a throwaway instance with nothing to prepare: secrets, keys, a SQLite database and the config are created in `--data-dir`, the first account comes from the printed setup link, and every page says it is a trial. Not for production |
| `migrate` | Run database migrations and exit (file-backed SQLite requires the server to be stopped; this is enforced) |
| `rebuild-fts` | Rebuild full-text search indexes (file-backed SQLite requires the server to be stopped; this is enforced) |
| `gen-secret` | Print a fresh 256-bit secret for `[auth].jwt_secret` or an encryption key |
| `backup-db` / `restore-db` | Create / restore a consistent SQLite backup by hand (for a schedule, use `[backup]` — the server snapshots itself) |
| `rotate-encryption-key` | Re-encrypt every at-rest secret onto a new encryption key (file-backed SQLite requires the server to be stopped, `--dry-run` included; this is enforced) |
| `rotate-instance-key --reason routine\|compromised` | Replace the active instance signing key; `routine` retires the old key (it keeps verifying), `compromised` revokes it |
| `revoke-instance-key <kid> --yes` | Revoke a retired instance signing key (irreversible: its attestations report `revoked`) |
| `instance-key-status` | List instance signing keys with kid, status and origin |
| `create-admin --username <name> --email <address>` | Create the first instance administrator from the host (no setup token needed), or promote an existing account; the password is prompted for, or read with `--password-stdin` |
| `create-repo` | Create a bare repository (no DB record — quick testing) |
| `runner` | Run as a CI runner (polls and executes jobs) |
| `import github\|gitlab <url>` | Import a repository (and metadata) from GitHub/GitLab (file-backed SQLite requires the server to be stopped) |
| `index-repo <owner/name>` | Index a repository for code search |
| `package` | Manage the package registry (`package list` requires a stopped server on file-backed SQLite) |
| `list-tombstones` | Report the bytes interrupted deletions left in the storage root (reports only — moves, removes and creates nothing) |
| `reset-mfa <username>` | Take every second factor (authenticator, backup codes, passkeys) off an account whose owner is locked out, and sign its sessions out — for when no other administrator can use `POST /admin/users/{id}/mfa/reset` |

`create-repo` creates only a bare Git directory, with **no database row**. Use
it for filesystem-level testing, not to create a repository users can clone
from a running instance. For the latter, use the API or web UI as in the
[quick start](install.md#create-a-repository-and-clone-it).

```bash
./target/release/plombir-git create-repo scratch fixture --repo-root ./repos
```

Every subcommand that touches the database or the repository directory
(`migrate`, `rebuild-fts`, `backup-db`, `restore-db`, `rotate-instance-key`,
`revoke-instance-key`, `instance-key-status`,
`rotate-encryption-key`, `create-admin`, `create-repo`, `import`, `index-repo`,
`list-tombstones`, `reset-mfa`, `package list`)
takes the same `--config` as `serve` and resolves `--db-url` / `--repo-root` as
**CLI arg > config file > built-in default**. On a config-file deployment, pass
`--config` rather than repeating the URL: with neither,
they fall back to `sqlite://./plombir-git.db?mode=rwc` in the working directory,
so `migrate` would migrate an empty database and `backup-db` would back it up.

For a file-backed SQLite deployment, two groups of commands are deliberately
offline-only, for two different reasons, and both are enforced rather than
documented and hoped for.

Every CLI path that can apply pending migrations (`migrate`, `import`, and
`package list`) is offline-only because another process caches the schema it is
about to change. Every whole-database maintenance pass (`rebuild-fts`,
`rotate-encryption-key`, `--dry-run` included) is offline-only because it holds
SQLite's single write lock from its first statement to its commit: a live
writer that meets a held write lock is refused with `database is locked` rather
than queued behind it, so running one of these against a live instance turns
ordinary user writes into errors for as long as the pass takes.

Either way: stop every Plombir Git server using the database, run the command,
then restart the server. The processes coordinate through a persistent sidecar
lease next to the database; a live server makes these commands fail before they
open a pool.

On PostgreSQL and MySQL nothing enforces that, and it is still required for an
upgrade: stop every server of the previous version that uses the database, then
run `migrate` or start the new version. An old server does not know the new
schema. What it writes while a migration moves data can fail or be missing
afterwards, and once the migration is done its queries fail.

Migrators, on the other hand, are safe beside each other. Each takes a lock
inside the database itself (`pg_advisory_lock` / `GET_LOCK`) first, so two new
replicas booting at once, or a `migrate` run alongside a new server that is
starting, queue up instead of racing inside `CREATE TABLE`. The lock keeps out
migrators only, not a running server. A migrator that waits
more than five minutes for the holder gives up with a message naming Plombir Git
and what to do, rather than a PostgreSQL system-index name. The lock belongs to
a database session, so a crashed migrator releases it without leaving anything
to clean up.

A migration run may be interrupted at any point — `kill -9`, a container stopped
during a long upgrade, a power cut. Start the server or `migrate` again and it
continues: on SQLite each migration commits together with the record that it was
applied, and on PostgreSQL the whole run is one transaction. MySQL commits every
schema change by itself, so there the interrupted migration runs again from its
first statement and skips what is already in place.

That trap is the reason backups are not left to a manual command: enable
`[backup]` in the config file and the server takes a `VACUUM INTO` snapshot
every `interval_hours` from the pool it is already using, keeping the newest
`keep_last`. An unwritable `[backup].dir` fails the start rather than surfacing a
day later, and `plombir_git_db_backup_last_success_timestamp_seconds` lets
monitoring alert on "the last backup is older than N hours". It covers the
database only — repositories under `repo_root` need a volume snapshot of their
own. See `deploy/README.md` for the details.

`restore-db` checks a backup before it changes anything and refuses a file that
is not an intact Plombir Git database of this or an older version. With `--force` the database it replaces is
renamed to `<database>.before-restore-<UTC time>`, never deleted, and the
restored one is readable by its owner only. `backup-db --force` replaces an
existing backup only once the new one is complete.

Neither the server nor any other command may have the database open while it is
replaced: `restore-db` refuses while one has, and they refuse while it runs.

A `restore-db` that was killed leaves `<database>.restore-in-progress`, and every
command that opens the database, `serve` included, refuses it until `restore-db`
is run again. That run only resolves the interrupted one: it puts the previous
database back, or confirms the backup that was already in place, says which of
the two it did, and starts no restore of its own. It does not need the backup
file for this. It exits with 0 only if the backup you named is the one now in
place; otherwise run the command once more to restore it.

`restore-db` and `backup-db` exit non-zero when the new file is in place but its
directory could not be synced, since it may then not survive a power loss.
`restore-db` also does when the database is confirmed and only the removal of
the record is not: the record may be back after a power loss, and another run
removes it.

#### When the restore record cannot be used

`restore-db` renames and deletes files by this record, so it does nothing when
the record does not match its own checksum or the files are not where it says.
It prints what it found, and the choice is yours:

1. Keep the server stopped, and copy `<database>` and every file whose name
   begins with `<database>.` or `<database>-` to another directory first.
2. Decide which database you want. The previous one is
   `<database>.before-restore-<UTC time>`, or still `<database>` itself if it had
   not been moved. The backup is `<database>.restoring-<16 characters>`, or
   `<database>` if it had already been installed. `plombir-git backup-db` with
   `--db-url` pointing at a file in the copied directory shows whether it opens.
3. Give that one the name `<database>`. Its `-wal`, `-shm` and `-journal` belong
   to it: rename those that begin with the same name along with it, and leave
   none of another database beside it. A log left with the wrong database
   damages it, and a database without its log is missing its last changes.
4. Remove `<database>.restore-in-progress` last, then start the server.

Three tables grow with every event — webhook deliveries (each with its full
payload and response), notifications, and login attempts (each with the
client's IP address). `[retention]` keeps each to a window: by default 30 days
of deliveries, 90 days of read and 365 of unread notifications, 180 days of
login attempts. A notification still owed an e-mail is never deleted. The sweep
deletes in bounded batches so it never holds the database's write lock for a
whole backlog; `[retention].enabled = false` keeps every row.

Run `plombir-git <command> --help` for the full flag list.

`plombir-git package publish --token ...` follows the same boundary as the
standalone clients: remote `--server-url http://...` is refused, while loopback
HTTP remains usable for local development. `--allow-insecure-http` is the
explicit exception for a deliberately plaintext remote package server; it does
not relax the exact-origin redirect policy.
