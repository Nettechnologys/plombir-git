# CI runner

[← README](../README.md)

## CI runner (`plombir-git-runner`)

Out of the box the server executes CI jobs itself: in Docker when `[ci].docker`
is on, or as a shell on the host only when `[ci].allow_host_runner` explicitly
allows it. `plombir-git-runner` moves that work to a build machine. It is a
separate binary: it registers once, then polls the server for jobs whose `tags:`
its own labels satisfy and executes them — natively, or in a container when the
job names an image (see [docs/ci.md](ci.md)).

Either way, a job's image is pulled by the operator's own `docker` client —
your registry logins and credential helpers, never the job's variables — and the
container then starts from the image's ID with `--pull never` (Docker 20.10 or
newer). An image already present is reused as `docker run` would; with
`DOCKER_CONTENT_TRUST=1` in the runner's environment it is pulled again for
every job, so its signature is checked each time. Rootful and rootless Docker
both work; on a rootless daemon the runner must run as the daemon's user (see
[`image`](ci.md#image)). There a job of steps is root in its container without the
right to change owners, so it starts with `TAR_OPTIONS=--no-same-owner`: GNU tar
then unpacks an archive with the files of another owner, as `setup-node` does. A
value the image, the job or the step sets counts instead. Other commands that
change owners still fail there: `chown`, or `apt`, which switches to its `_apt`
user.

The server hands jobs to registered runners only with `external_runners = true`
under `[ci]`. With the default `false` it keeps running every job in-process, and
a registered runner polls without ever being given one.

Whether a job runs at all, and the jobs of a matrix that depends on earlier
outputs, the server decides itself. It does so when a runner finishes a job or
asks for one, and once a minute without them, so a pipeline ends though no runner
is left to ask. A job the server could not decide for 15 minutes fails, with the
last error in its log.

### Register

Registration mints the runner's identity, and it needs an **admin user's JWT** —
not a runner token, which is what registration produces. Pass it as
`--auth-token`, or as `PLOMBIR_GIT_AUTH_TOKEN` to keep the secret out of the
process list. A runner token outlives the session that registered it, so the
JWT must be in sudo mode: a login from the last ten minutes, or the token
`POST /api/v1/users/me/sudo` answers after confirming the password:

```bash
PLOMBIR_GIT_AUTH_TOKEN="$ADMIN_JWT" plombir-git-runner register \
  --server https://forge.example.com \
  --repository owner/project \
  --name builder-1 \
  --label docker --label linux --label amd64 \
  --save --config ~/.plombir-git/runner.toml
```

`--repository owner/project` is the runner token's hard capability boundary:
the runner can claim only that repository's jobs, even when another repository
uses the same labels. `--save` writes the scope together with the issued
`runner_id` and `token` into `--config`. Without it they are only printed, and
the next start registers a second runner.

Runners issued before repository scoping was introduced are intentionally
rejected after upgrade: the server has no trustworthy owner to infer for an old
instance-wide token. Re-register each one with `--repository` and replace its
saved id/token pair.

### Run

```bash
plombir-git-runner run --config ~/.plombir-git/runner.toml
```

`run` registers on its own when the config file carries no identity yet — which
needs `--auth-token` / `PLOMBIR_GIT_AUTH_TOKEN` for the same reason. Ordinary
settings resolve as **CLI arg > config file > built-in default**. The id and the
token may also come from the [environment](#environment), which goes between the
first two; `--token` on the command line can be read by every account of the
machine. The
`allow_insecure_http` safety exception is additive: explicit `true` in the file
or `--allow-insecure-http` enables it. `plombir-git runner` is a deprecated alias
for `plombir-git-runner run`; it delegates to the same implementation, flag for
flag.

Runner credentials require HTTPS for a remote server. Plaintext HTTP remains
available without an exception only for `localhost`, `127.0.0.0/8`, and `::1`,
which preserves the built-in local-development workflow. A deliberately
plaintext remote deployment must opt in with `--allow-insecure-http` or
`allow_insecure_http = true`; redirects are still restricted to the configured
scheme, host, and effective port.

Both compose files in `deploy/` have such a runner beside the server, commented
out. A job without an `image:` runs in the runner's own container or on its
machine, as the runner's user, and can read all that this user can, the runner's
token included. So never give a runner the server's `.env` or data directory:
they hold the keys to the whole instance.

#### Jobs only in containers

By default a runner takes a job without an `image:` and runs it as a shell on its
own machine. Whoever may push a workflow, or open a pull request whose workflow
runs, decides what that shell does: it can read the files of the runner's user,
use the network the machine is in, and leave processes and files behind for the
next job.

`containers_only = true` in `runner.toml`, or `--containers-only`, refuses such
jobs. **Turn it on** wherever not everyone who may push a workflow may use the
machine; that is nearly every runner with Docker. Leave it off for a runner that
is itself the sandbox, such as the one in the compose files, or that has no Docker.

- The server hands such a runner only jobs that name an image. One without an
  image waits for a runner that takes it, and its log names the runner that did not
  and what to change: give the job an `image:` (`container:` in an Actions
  workflow), give its label an [image](#an-image-for-a-label), or start a runner that
  runs jobs on its own machine.
- A server of v0.4.6 or older does not know the setting and hands the job out. The
  runner fails it with the same advice in the log and runs nothing of it: not its
  script or steps, no JavaScript action, no service.
- A job with an image runs as before. Its cache, its artifact and its sources are
  still packed by the runner itself, outside the container.

A container started by the runner is confined ([`docs/ci.md`](ci.md#image)), but it
shares the kernel of the machine, so keep nothing there that must not be lost with
it.

#### An image for a label

`label_images` in `runner.toml` gives a job that names no image the one of a label it
asks for, so that a workflow with `runs-on: ubuntu-latest` runs unchanged:

```toml
labels = ["ubuntu-latest"]
label_images = { "ubuntu-latest" = "node:22-bookworm" }
```

Such a job is one in a container, with `containers_only` or without it. The rules, and
images that fit, are in [`docs/ci.md`](ci.md#an-image-for-a-label). The runner must
also carry the label, and the table is this runner's own: the server's
`[ci].label_images` is not for it.

- With `containers_only` the runner tells the server the labels of the table, and is
  handed their jobs.
- A server older than the setting does not say what labels a job asks for. A runner
  with the table then fails every job without an image, for it cannot tell, and says
  so in the log. With `containers_only` such a server hands it none. Upgrade the
  server first.

Stopping the runner is a first-class operation, not a kill: on `SIGTERM` (what
`docker stop`, `docker compose down` and systemd send) or Ctrl-C it stops the job
it is holding, removes that job's container, tells the server what became of the
job and goes offline. Give the container at least a few seconds of stop grace so
this can finish.

What becomes of the job depends on how far it got:

- its script or its first step has begun: it ends as `failed`, its log says that
  the runner was stopped, and it is not run again by itself, as on GitHub. Nobody
  knows how far a deploy got, so retry it by hand once you do;
- the runner was still fetching the sources, the cache or the services: it goes
  straight back to the queue for the next runner;
- its container could not be removed: the runner says nothing of the job, and it
  ends as lost, as below. The next runner on this machine removes the container
  before it asks for work.

To update a runner without losing a job, stop it while it has none.

A stop keeps the registration, as GitHub's self-hosted runner and `act_runner`
do: after a restart or a reboot the runner starts again with the same
`runner.toml` and the same token. Only an administrator removing the runner
(`DELETE /api/v1/admin/runners/{id}`, or the admin page) revokes its token. A job
the removed runner had started ends as `failed`, its log says so, and it is not
run again by itself; one it had not started goes back to the queue. The runner
learns of its removal within fifteen seconds and stops the job then, but it cannot
report that any more, so the next pipeline of the same `concurrency.group` waits
five minutes.

A job that has ended is not handed back, even when the server has not taken its
result yet: the runner reports it once more and stops. If that report does not
arrive either, the job ends as lost, as below. A job has ended when its script or
its last step has. A stop while the runner is still storing the job's cache or
publishing its artifact therefore leaves the job with the result of its script
and without that cache or artifact.

### When a runner loses a job

From runner protocol 9 a runner names the job it holds whenever it asks for work,
says it is alive or stops, and names the attempt in every report about a job. So
a job is never run a second time on a guess:

| What happened | What becomes of the job |
| --- | --- |
| The runner was killed (`kill -9`, out of memory, a power cut) and came back | It ends as `failed` about two minutes after the last word about it, and its log says that the runner no longer has it |
| The runner stopped answering and did not come back | It ends as `failed` within three minutes of the last word from the runner, and its log says that the runner stopped answering |
| The runner never read the answer that gave it the job | Nothing had run, so the job goes back to the queue |
| The server was down when the job ended | The runner repeats the result for up to an hour, and takes no other job meanwhile |
| The server did not confirm the start | The runner asks again for up to five minutes and runs nothing until it is confirmed |

Time in which the server could not write to its database does not count, nor does
the time before it was started: a runner is not taken for silent, nor its job for
lost, over what the server could not hear. A job that was lost meanwhile ends that
much later, and none does while every other write fails. Of several servers on one
database each goes by its own time: a runner that only reaches a server cut off
from the database is silent to the others.

Once the server has ended a job as lost, a result that arrives after all is
refused, and it does not change what the server knows about the runner.

A job that ended this way is not started again by itself, because nobody knows
how far it got. Retry it by hand once you do. What its processes or its container
did on the runner's machine is not undone.

Killed with `kill -9`, a runner stops nothing of its job. The next runner that
starts on the machine does, before it asks for work: it kills the processes of
the job, removes its container and services, and deletes its workspace. It finds
them by the files in `plombir-git-runner/jobs` under `TMPDIR`, so both runners
need the same `TMPDIR` and the same user. A job of a runner that is alive is
never touched, even in the same directory. Until the next runner starts, the job
goes on.

A runner reports the end of a job that it stopped, because the job was canceled or
ran out of time, once the job's container is gone. While Docker does not remove
the container, the runner keeps trying for five minutes and takes no other job.
Then it reports the end all the same. A runner that is told to stop meanwhile
reports nothing: a job out of time then ends as lost.

When something cannot be stopped, for example because Docker does not answer, the
runner says so in its log, takes work all the same and tries again before each
question for a job. If the container is gone for good, delete the job's
`.job.lock` file. Three things are not found:

- a process that dropped both the files and the `HOME` it was given by its job;
- processes of a job on a system other than Linux: the runner only sees that
  some are left (on Windows none are, they end with the runner);
- anything on a file system without file locks. The runner warns about it when
  the job starts.

Runners of several accounts on one machine need a `TMPDIR` of their own each. A
runner starts only where `plombir-git-runner` in it, and `jobs` and `tool-caches`
in that, belong to its own account and not everybody may write to them: whoever
writes there decides what its jobs run. Otherwise it names the directory and ends.
It looks again before each job, because something may clear `/tmp` meanwhile: a job
for which they are not its own fails, and its log says which one is not.
Where the group may write, as an account with the umask `002` leaves it, the group
loses that right and the runner starts, unless
[`state_permissions`](#runnertoml) is `"group-writable"`: then it keeps it. A runner in a container
works in a directory from outside only as the account that directory belongs to.

Files of a job that were left behind and are two days old are deleted when a runner starts and every six hours while it runs. What
it cannot delete, such as files a container wrote as root, it says once in its log.

A runner also removes, when it starts and before each job in Docker, the
containers of jobs that a reboot of its machine ended. It knows its machine by the
host name and `/etc/machine-id`, because several machines may share one Docker
daemon. Without that file it leaves such containers to you:

- a runner that itself runs in a container with a fixed `hostname:` needs the file
  of its host, `-v /etc/machine-id:/etc/machine-id:ro`;
- a machine cloned from another needs an id of its own, or the two are one here
  if they also have one host name.

An older runner works with a newer server as before, with these exceptions, so
upgrade it together with the server:

- A job it had started ends as `failed` when it stops answering or is stopped,
  where it used to go back to the queue. It counts a job as started before it
  fetches the sources and does not say how far it got, so a job it was only
  preparing ends too.
- Below protocol 9, which v0.4.6 is, it reports the end of a job three times
  within two seconds and then gives up. When the server is down longer than that,
  for example while it is upgraded, the result and the log of the job are lost,
  and the job ends as `failed` about ten minutes after the last word about it. So
  let the jobs of such runners finish before you stop the server.
- Below protocol 9 give every process a registration of its own. Two processes
  with one `runner.toml` are one runner here, and such a runner does not say which
  job a heartbeat is for. A job whose process spends more than ten minutes on
  fetching the sources or a cache would end as `failed` while it runs.
- One of v0.4.6 or older unpacks a cache right into the workspace. Where the checkout
  has a file already that the cache has as a hard link, it stops there: the runner's
  own log says so, and the job goes on with what is unpacked by then.
- Below protocol 8, which v0.4.6 is, it is not handed a job that puts
  `steps.*.outputs.*` or `needs.*.outputs.*` into `env:` or `working-directory`.
  The job's log names the runner to upgrade.
- One of v0.4.6 or older may leave a part of a secret beside the place where it cut
  a long log ([The job log](ci.md#the-job-log)). The server cannot put that right.
  Upgrade the runners right after the server, and not before it: a server of v0.4.6
  may show a part of a secret where a newer runner ends a live log early.
- Below protocol 10 it runs the jobs it ran before as it did. The job's log says
  what differs from a current runner.
- One of v0.5.1 or older looks for a [pattern](ci.md#paths-and-patterns) or a `~/`
  among the paths of a cache or an artifact as a file of that very name. It keeps
  nothing for such a line, and a `!` line leaves nothing out. The server does not
  store a cache with nothing in it, so the next job is not told that there is one.

A runner on Windows, of any version, takes no pattern and no `!` line. It keeps
nothing of a cache or an artifact that has one, and the job's log says so.

A newer runner works with an older server, which ignores the names and the
attempts. Such a server (v0.4.6 and older) does run a job again by itself: a stop
of the runner would put every job it still has there back in the queue at once. So
a runner that could not remove a container, or whose result was not taken, leaves
such a server without a word. The server still puts the job back in the queue
about two minutes later, when it misses the runner. Upgrade the server before its
runners.

### Tool caches

What `RUNNER_TOOL_CACHE` keeps for each branch
([what a job sees](gitea-actions.md#javascript-actions)) is in
`plombir-git-runner/tool-caches` under `TMPDIR`, for all repositories and servers
the runners there work for. One that no job used for 14 days is deleted. All of
them together may take 20 GiB on the disk, or what `tool_cache_max_mb` says. When
they take more, the runner deletes those no job used for longest, when the next
job begins and every six hours. The job does not wait for that, and what a stopped
runner did not get to is deleted when the next job begins. The one of a default branch goes only when no
other is left, because new branches begin with a copy of it. One that a job works
with is never deleted, so for as long as jobs run it may be more.

The size of a cache is counted when a tool came to it or went, and otherwise once
an hour at most: a job does not wait until every tree is looked through. A cache
that cannot be counted, because a job closed a directory in it, is deleted. Several
runners that share a `TMPDIR` share the caches, so give them the same limit: the
smallest is the one that holds.

### Agent runs

An agent run's job (see [`docs/agents.md`](agents.md)) runs only in Docker,
alone on an internal network, and its one way out is an egress proxy the runner
starts beside it from the instance's image, `ghcr.io/nettechnologys/plombir-git`
at the server's version (the server names the image with the job). The proxy is
this binary:

```bash
plombir-git-runner egress-proxy --listen 0.0.0.0:3128 --allow api.anthropic.com --allow registry.npmjs.org
```

It connects only to the hosts it is given — the server sends the run's list —
and nobody needs to run it by hand. The runner must reach `ghcr.io` (or the
mirror `[agents] egress_proxy_image` names) to pull the image once. A runner
older than this version is not handed agent runs; it keeps taking other jobs.

### `runner.toml`

`register --save` writes this file and `run` reads it. It is also what to edit by
hand when a runner moves to another server:

```toml
server = "https://forge.example.com"
state_permissions = "owner-only"
allow_insecure_http = false
runner_id = 7
token = "9f1c…"
repository = "owner/project"
name = "builder-1"
labels = ["docker", "linux", "amd64"]
job_memory = "2g"
job_cpus = "2"
job_pids = 512
tool_cache_max_mb = 20480
containers_only = false
label_images = { "ubuntu-latest" = "node:22-bookworm" }
```

| Key | Flag | Meaning |
|-----|------|---------|
| `server` | `--server` | Plombir Git base URL (default `http://127.0.0.1:8080`) |
| `state_permissions` | config only | Creation policy inherited by workspaces, caches, artifacts and job processes (default `owner-only`; shared-group alternatives: `group-readable`, `group-writable`) |
| `allow_insecure_http` | `--allow-insecure-http` | Permit credentials on the configured non-loopback `http://` server (default `false`) |
| `runner_id` | `--runner-id` (`run`) | Identity issued by `register` |
| `token` | `--token` (`run`) | Runner token issued by `register`. Prefer this file or the [environment](#environment) to the flag |
| `repository` | `--repository` | Repository the token may serve, in `owner/name` form; required for registration |
| `name` | `--name` | Display name (default: system hostname) |
| `labels` | repeatable `--label` | What a job's `tags:` is matched against — one exact value per flag, a list in the file |
| `job_memory` | `--job-memory` (`run`) | Memory ceiling of every job container, as `docker run --memory` takes it (default `2g`) |
| `job_cpus` | `--job-cpus` (`run`) | CPU quota of every job container, as `docker run --cpus` takes it (default `2`) |
| `job_pids` | `--job-pids` (`run`) | Process limit of every job container — the fork-bomb guard, never unlimited (default `512`) |
| `tool_cache_max_mb` | `--tool-cache-max-mb` (`run`) | What the [tool caches](#tool-caches) of all branches may take on this machine together, in MiB; `0` is no limit (default `20480`) |
| `containers_only` | `--containers-only` (`run`) | Refuse a job without an image instead of running it on this machine; `true` from either turns it on (default `false`, `true` recommended with Docker, see [above](#jobs-only-in-containers)) |
| `label_images` | config only | The image of a job that names none, by a label it asks for (default none, see [above](#an-image-for-a-label)) |

Use `--label 'gpu,a100'` when a label contains a comma; repeated `--label`
occurrences remain separate list elements. The old comma-separated `--labels`
form remains accepted for compatibility, but cannot express a comma inside one
label and cannot be combined with `--label`.

`runner_id` and `token` are one credential — a token only authenticates the id it
was issued for, so pass both or neither. Unknown keys are rejected outright: a
typo fails the start naming the key rather than being silently ignored.

The three `job_*` limits are the operator's ceiling for every job this runner
executes in a container, checked when the runner starts. A workflow cannot raise
them — nothing in a job reaches `docker run`'s options, and `container.options`
is refused. To give heavy builds more room, run a second runner with bigger
limits and its own label (`--label big --job-memory 16g --job-cpus 8`), and let
the jobs that need it ask for that label in `runs-on:` / `tags:`. Without these
keys every job runs under the same `2g` / `2` CPUs / `512` processes it always
has.

`state_permissions = "owner-only"` makes ordinary files start as `0600` and
directories as `0700`, even when the service manager launched the runner with a
wide umask. Use `"group-readable"` for `0640`/`0750`, or
`"group-writable"` for `0660`/`0770`, when a second operator-owned account must
reach the runner's state through a shared group. No supported mode grants
access to every local account. Explicit credential writers remain stricter:
`runner.toml` is always `0600`, regardless of this baseline.

The file holds a live credential, so `register --save` writes it `0600` and
`run` refuses one that carries any group or world permission bit — a runner
token claims jobs and receives their secrets, so a readable `runner.toml` hands
the runner's place to every other account on the host. A file edited by hand
into `0644` is fixed with `chmod 600 ~/.plombir-git/runner.toml`, which is what
the refusal says.

Keep it owned by the user running the
runner. Inside a container that uid is unrelated to the host user of the same
name: create the file on the host, `chown` it to the container uid, and
bind-mount **the file**, not its directory — a bind-mount whose source is missing
gets a directory created in its place, and the runner then fails with that path.

### Environment

| Variable | Purpose |
|----------|---------|
| `PLOMBIR_GIT_AUTH_TOKEN` | Admin JWT for `register`, and for the auto-registration `run` may do — the environment spelling of `--auth-token` |
| `PLOMBIR_GIT_RUNNER_ID` | Which runner `run` starts as; needs `PLOMBIR_GIT_RUNNER_TOKEN` as well. Read when neither `--runner-id` nor `--token` is given, and used instead of the pair in the config file |
| `PLOMBIR_GIT_RUNNER_TOKEN` | The token of that runner, which the compose examples pass this way |

A job does not get any of them in its environment. One that runs without a
container can still read them, and the config file, as the runner's own user.
