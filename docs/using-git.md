# Using Git

[← README](../README.md)

## Using Git

### SSH

```bash
GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null" \
  git clone ssh://git@localhost:2222/testuser/testrepo /tmp/myrepo
cd /tmp/myrepo
echo hello > test.txt && git add -A && git commit -m "test"
GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null" \
  git push origin main
```

### HTTP

```bash
git clone http://localhost:8080/git/testuser/testrepo /tmp/myrepo-http
cd /tmp/myrepo-http
# ... edit files ...
git push origin main
```

### A secret that was pushed

Revoke it where it was issued, and do that first. A force-push or the deletion of a
branch takes the commit off the branch and not off the server: the server deletes no
commits, and pull requests keep [the ones they need](features.md#commits-a-pull-request-keeps).
Whoever fetched the branch before has it too, and so have forks, mirrors, the logs of CI
jobs and backups. Rewriting the branch afterwards only spares the next reader.

### Pull mirrors

A repository with a pull mirror (**Settings → Mirror**, or
`POST /api/v1/repos/<owner>/<repo>/mirror`) fetches its upstream on the
interval it is given, or on **Sync now** (which begins a pass and does not wait
for it: the settings page shows when it is over and how it went, and until then
the mirror cannot be deleted), and every pass that succeeds
publishes the upstream's branches and tags to the repository clients clone.
The first pass also points the repository's default branch at the upstream's
when the repository has no branch of that name yet.

The upstream owns `refs/heads/*` and `refs/tags/*`: each pass force-updates
every branch and tag to the upstream's and removes the ones the upstream does
not have. So while the mirror is enabled the repository is read-only: a push
over HTTPS or SSH is refused, and so are web edits, applied suggestions and
pull request merges (`409`). Switching the mirror off (`status: inactive`)
makes it an ordinary repository again. The server's own refs are left alone.

A pass that moves a branch updates the open pull requests on it — their head
commit, auto-merge and the merge queue — but runs no CI pipeline and sends no
`push` webhook: nobody pushed, and an upstream's workflows do not run on this
instance's runners unasked.

A mirror of either direction whose remote ran into one of the time limits of a
transfer (`[timeouts].remote_transfer_secs`, `remote_transfer_idle_secs`) is left
alone for as long as that limit was, 10 minutes at least, before it is tried
again, and twice as long after every further time in a row, up to a day: a few
remotes that send a drop at a time would otherwise keep the other mirrors
waiting. `next_sync_at` says until when. A change to the repository does not end
the wait; **Sync now** and **Push now** do, and so does another URL or credential.

The LFS objects of a pass get as long again as `remote_transfer_secs`, and an LFS
server that has moved nothing for a minute (or for `remote_transfer_idle_secs`, if
that is less) counts as a remote that ran out of time. What is through by then
stays, the next pass goes on with the rest, and the wait does not grow as long as
every pass gets some of the objects through.

### Push mirrors

The other direction: work here and keep a copy on another forge. A
repository administrator adds one or more push mirrors under **Settings → Push
mirrors** (or `POST /api/v1/repos/<owner>/<repo>/push_mirrors` with `url`,
`username`, `password`), and after every change to the repository — a push over
HTTPS or SSH, a web edit, a merge — its branches and tags are pushed to them.
Mirrors that do not push on every change go out on their interval
(`sync_interval_seconds`, up to a year, `0` for none), and **Push now** sends one at once.
Over the API a mirror is `syncing` while a pass is under way, and a push mirror is
`queued` when one is about to begin; `last_sync_at` and `last_sync_error` then say
how the pass went.

The push runs in the background, never on the push that triggered it: a remote
that is down or refuses the credential does not slow down or fail anything
here. The settings page shows, per mirror, since when it is behind and why its
last push failed; `plombir_git_push_mirror_max_lag_seconds` and the
`PushMirrorBehind` alert say the same to an operator.

By default the remote only moves forward. A branch rewritten here, or moved on
the remote, is reported as refused and left as it is, and a branch deleted
here stays there. **Overwrite the remote** (`force`) makes the mirror an exact
copy — rewritten branches are force-pushed, deleted ones removed — and with it
anything only the remote had is lost, which is why it is never the default.
Only `refs/heads/*` and `refs/tags/*` are pushed, never the server's own refs.

LFS objects go along, before the refs: the remote's LFS batch API is asked
which objects of the pushed history it lacks, and those are uploaded with the
mirror's credential, so `git lfs pull` from the mirror gets files rather than
pointers. An object this server does not have, or one the remote refuses,
does not hold the branches back — they are pushed, and the mirror's last error
names the object by oid and path until a later push gets it there.

The remote is held to the pull mirror's rules: HTTPS (plain HTTP only with
`[mirror].allow_insecure_http`), the private-address guard before every push,
the credential encrypted at rest and handed to `git` through the environment
only. A credential typed into the URL is moved out of it. Neither the API, the
audit log nor a recorded error ever shows it. SSH remotes are not supported:
they need an identity of their own that this server does not manage yet.

### Git LFS

`git lfs` needs no `lfs.url` with either clone URL. From the HTTPS URL the
client finds the endpoint itself. From the SSH URL it speaks Git LFS over the
SSH connection (`git-lfs-transfer`, git-lfs 3.0 and later): the same
repository permission as a clone (download) or a push (upload), the same
checks on every uploaded object as over HTTPS — its digest against its oid, its
size against the one the client declared, the repository's storage budget —
and the locking commands (`git lfs lock`, `locks`, `unlock`) on the same
channel. Deploy keys work too, read-only ones for downloads only, and hold no
locks.

One batch names at most 1000 objects, over SSH and over HTTPS (`413` for more;
git-lfs asks for 100 at a time).

Over HTTPS an account may upload 128 objects at a time, sixteen times what one
`git lfs push` sends at once. Those beyond it wait, and git-lfs comes back by itself for
what it was refused ([API](api.md)).

Older clients ask instead with `git-lfs-authenticate`, which sends them to the
instance's public URL with a short-lived credential for that one repository. A
clone that still has the address from before a rename is sent to the present one.
That answer can only name the public URL if the server knows it: set
`[server].external_url`. Without it, `git-lfs-authenticate` refuses with a
message saying so, and such a clone needs
`git config lfs.url <external URL>/api/v1/repos/<owner>/<repo>/lfs`.

#### LFS over SSH: how many connections

A stock `git lfs push` to an SSH remote opens four SSH connections, each
authenticated on its own: `git-receive-pack`, `git-upload-pack` (git-lfs
asking which commits the remote already has), and two `git-lfs-transfer` — one
for the lock check, one for the objects (measured with git-lfs 3.4.1, see
`crates/rg-ssh/tests/integration/ssh_lfs_transfer_stock_client_tests.rs`).
Nothing goes over HTTPS. Where `ssh` can multiplex, git-lfs runs its transfer
workers as extra channels on the second connection, without new
authentications. `git lfs pull` takes one connection.

While one worker carries a large object, the others wait for the next hundred
objects. The server keeps such a waiting session for up to 12 hours after it
last moved, checked or locked an object; `[timeouts].git_idle_secs` applies only
while a request or an object is on its way.

One account may hold 128 `git-lfs-transfer` sessions at once (deploy keys: one
address), and the server 512 in all. One more is refused with a message that
says so.

An SSH connection on which no command has run for 10 minutes is closed, also
when the client answers the server's questions or sends its own
(`ServerAliveInterval`). A `ControlMaster` opens a new one at the next command.

The `git-receive-pack` of the push is open and silent all that time. The server
waits for its first command for `[timeouts].git_stream_secs` (300 s by default)
counted from the last LFS byte that reached the repository, over SSH or HTTPS,
so an upload may take as long as it needs. An upload that goes to another LFS
server, or to another Plombir Git server on the same storage, is not seen: raise
`git_stream_secs` there.

A push over SSH is held to the rules that stand once all of it has arrived, not
to those of the moment it was opened: branch and tag protection, LFS locks,
maintenance mode, and whether the key and the account may still write.

The server keeps only so many pushes on its disk while they arrive, over SSH and
HTTPS together, and half of them for one account. One more is told to try again.
A push of more than 64 KiB has a minute to arrive, and a second more for each
16 KiB that did: on a line slower than some 130 kbit/s push in smaller parts.

Where every connection needs a person — a key with a passphrase and no agent,
an agent that asks for confirmation, a FIDO key that wants a touch — make it
one authentication for all of them, client side:

```bash
# In ~/.ssh/config:
#   Host git.example.com
#     ControlMaster auto
#     ControlPath ~/.ssh/cm-%C
#     ControlPersist 60
```

To see where a push stops, run it with
`GIT_TRACE=1 GIT_TRANSFER_TRACE=1 GIT_SSH_COMMAND="ssh -v" git push`: each
`exec git-lfs-…` and its authentication is in the output, with timings. The
server logs every SSH key it accepts with the number of unregistered keys the
client offered before it (`rejected_publickeys`), every connection that tried to
log in and ended without it — one warning with its address and how many
passwords, unregistered keys and registered keys without a signature it tried —
every `git-lfs-transfer` session it starts and ends,
and every LFS request over HTTPS, refusals included
(`lfs request refused … status=401`): a `401` on the batch means a password was
given where a personal access token is needed.

An import brings the LFS objects along with the history. After the
clone the server asks the source's own batch endpoint
(`<repo>.git/info/lfs/objects/batch`, with the import's token) for every
object the pointers name, checks each against its oid and stores it. An object
the source does not give does not fail the import: the finished task says how
many are missing, and its `stats` list each one by oid and path. A committed
`.lfsconfig` is not followed, and download addresses the source hands back go
through the same private-address guard as the import itself.

A pull mirror does the same after every sync that moves its refs, with the
mirror's own credential, reading only the commits since the last complete
pass. An object the upstream does not give leaves the mirror in `error`, with
the missing objects named by oid and path, and is asked for again on the next
sync.

After an update that makes the server recognise more files as LFS pointers, the
first sync of each mirror, in either direction, reads the whole history once and
brings the objects that were passed over before.

The file view shows an LFS file as the file: an image inline, other content
as a download, from `GET /api/v1/repos/<owner>/<repo>/raw/<path>`. The blob
API marks a pointer file with `lfs: {oid, size, available}`; a pointer whose
object was never uploaded is reported as such and the raw route answers `404`.
**Download ZIP** and **tar.gz** (`GET /api/v1/repos/<owner>/<repo>/archive/<ref>.zip`)
carry LFS files as their content too, streamed from the LFS store. A pointer
whose object the server does not have stays a pointer, and the archive then
ends with `LFS-OBJECTS-MISSING.txt` naming each such path and oid, 1 MiB of them
at most and then how many more there are. An archive takes one of the places for
clones and fetches until it is read; when none is free the answer is
`503 SERVER_BUSY` with `Retry-After`. A commit with more than 1,000,000 files and
directories, or with more than 128 MiB of their paths, answers `413`: clone it.

A file that `.gitattributes` marks `export-subst` has its `$Format:…$`
placeholders (`$Format:%H$`, `$Format:%(describe)$`) filled in, as by
`git archive`. `$Format:%D$` and `$Format:%d$` list the branches and tags at the
commit, as in a clone, and none of the refs the server keeps for itself. The server first estimates how much text that makes, and answers
`413` past 64 MiB in one archive: a message of a megabyte in place of each of a
hundred `$Format:%B$` is past it. So is an archive in which a marked file is
larger than 64 MiB, or also has a `working-tree-encoding`. The estimate is on
the high side, and each `%G?` counts as 1 MiB, because git runs a program for it.

File locking works with the stock client from either clone URL:
`git lfs lock <path>`, `git lfs locks`, `git lfs unlock <path>`. The server
enforces a lock itself: a push whose new commits change a path someone else
has locked is refused for that branch (`path '<path>' is locked by <owner>`),
over HTTPS and SSH alike, and so is an edit made inside a merge commit. New are
the commits that no branch or tag of the repository has yet. So merging `main`,
with the lock holder's work in it, into your own branch is not refused, and
neither is merging a change that somebody pushed to a branch before the file was
locked: a lock does not look back. Every new commit counts by itself, so an edit
that a later commit takes back is refused too, and so is renaming a directory
with the locked file in it. A lock names one file, never a pattern, and a lock
with the name of a directory holds nothing inside it. The check has two minutes;
a push it does not finish in that time is refused with the advice to bring fewer
commits at once. A repository has 20,000 locks at most, and one person 10,000 of them; a refused
lock says whose they are. The
same lock answers `409` to a web edit or applied suggestion that changes the
path, and to merging a fork's pull request whose commits change it, also when
the two minutes did not suffice to tell; the lock
holder does all of these as usual. Setting `git config lfs.locksverify true` (or
`--global`) still helps — git-lfs then stops the push before uploading
anything instead of the server refusing it afterwards. Unlocking someone
else's lock takes `--force` from a repository administrator. Repository
settings list the locks (**LFS locks**) and show what the LFS store holds
(**LFS storage**): its size, its objects, and the objects no branch, tag or
pull request points at any more, which an administrator can remove. Objects
uploaded in the last 24 hours are never offered, since a push uploads them
before it moves its ref. A file counts as pointing at an object whenever
git-lfs would read it so, blank lines included, and also when it only looks like
a pointer: one with its lines out of order, or one padded with spaces. The first
1024 bytes of a file decide, and files above 1 MiB are never taken for one. When
in doubt the object stays.

The server looks at the refs again right before it removes anything, and keeps
the objects if they changed. While the repository is being renamed, transferred,
deleted or imported into, the removal answers `409`. An edit made in the browser or through the API, and
an applied suggestion, answer `409` when the file would point at an object that
is being removed at that moment: upload the object again and retry.

A fork gets its own copy of the LFS objects its branches and tags point at,
tip or history. Objects only the source's store holds do not come along: what a
force-push took back, what only a pull request points at, what was uploaded and
never committed. The fork appears once it has all of them. If the source has
lost one that the fork's history points at, forking answers `409`: after a
clean-up that ran at the same time a second attempt succeeds or no longer needs
the object, while bytes missing from the source's storage have to be restored
there first.
