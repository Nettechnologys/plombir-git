# Changelog

This project records user-facing changes here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and releases use
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.4] - 2027-01-01

Pull requests have labels, an agent can create issues, and CI, branch rules, the merge
queue and the renaming of repositories are corrected. A rollback is a restore from backup;
see the [v0.5.4 notes](docs/releases/v0.5.4.md).

Three migrations run on the first start: one for the labels of pull requests, one for
the issues an agent creates, and one (`m20261229_000001_retired_notification_warnings`)
that creates a table with two indexes for pending previous-destination warnings that
outlive account deletion.

### Added

- Pull requests have labels: on their page, in the list and its filter, and as
  `labels` in the API.
- An agent can create issues in its own repository, with the MCP tool `create_issue`.
  The profile's `can_create_issues` allows it and is off by default;
  `max_issues_per_run` limits it to 10 a run, and to 50 at most. The agent uses
  existing labels and an existing milestone and cannot assign anybody, and creating
  an issue starts no agent. The *Agent runs* panels link the issues. A run that
  created one and ends without an error has succeeded, even without a pull request.
  See [Letting an agent create issues](docs/agents.md#letting-an-agent-create-issues).
- Accounts can receive email and Telegram alerts when a lockout starts and
  when a recovery code is spent, including the remaining code count. Lockout
  alerts are limited to one per account every 24 hours across all channels.
  A queue error is logged and the lock or code spend still takes effect.

### Changed

- The model key of an agent's profile is masked in every text its run publishes, over
  MCP and REST alike, and a file path or branch name that holds it is refused.
- The right to write is checked again in the transaction that sets labels, a milestone
  or assignees of an issue. An assignee somebody else changed at the same time is a
  `409`.
- In a job with an `image:`, a step gets a secret only when the workflow names it for
  that step, as in a job on the host. A script that reads one the step does not name
  finds it empty: name it in the step's `env:`, or in the job's `env:` for every step.

### Fixed

- Editing an issue or a pull request, and reopening a pull request whose branch moved,
  answers and sends webhooks with what was stored, not with what was read before.
- Deleting an active account keeps pending mandatory warnings to previously
  confirmed destinations until delivery, terminal failure or their original
  expiry. Deleting a deactivated account discards its pending warnings.
- When someone with repository administration access adds or removes a deploy
  key, the repository or organization owners receive its title, fingerprint,
  repository name and whether it allows push.
- A worker that cannot decrypt a previous destination or its saved token
  logs `encryption_unavailable` and keeps the warning for retry with the
  correct key until its original expiry.
- `restore-db` on SQLite refuses to overwrite the database when another process
  holds a POSIX lock on an existing `-wal` or `-shm` sidecar, even without a
  `.plombir-git.lock` lease.
- A MySQL URL with a `charset` other than `utf8mb4` and no `collation` no longer has
  `utf8mb4_unicode_ci` sent with it: `utf8` gets `utf8_unicode_ci`, and any other
  character set is left to the default of the server.
- A comparison with a fork, the diff of a pull request from one and the opening of
  such a pull request may answer `503` with `Retry-After` when the fork is renamed,
  transferred or deleted meanwhile. Repeat the request.
- A clone, a fetch or a listing of refs whose repository is renamed, transferred or
  deleted meanwhile may be asked to try again: `503` with `Retry-After` for the refs over
  HTTP, and an error of the remote that says so for the rest and over SSH. Repeat the
  command.
- The approval of whoever added a deploy key does not count for a pull request with
  commits that were pushed with the key, as that of a bot's owner does not. It takes
  effect for pushes from now on. See [branch protection](docs/branch-protection.md).
- A login to an account that has been locked or disabled by the time it ends is refused.
- A branch that becomes the default branch while a push or a merge is deleting it is kept,
  and the deletion is refused as that of any default branch.
- A change of a file, a branch or a tag through the website or the API waits up to ten
  seconds for a rename or a transfer of the repository under way, and can be repeated if
  it is refused then. At an address the repository no longer has, the answer is `404`.
- Deleting a column or a card of a board, or an attachment, and cleaning expired CI
  storage ask first.
- A refusal that comes from a proxy and not from Plombir Git no longer empties the page of
  an issue, a pull request or a package.
- The attachments and the agent runs of a page are those of the last answer that was asked
  for, and the runs stay on the screen when they cannot be read again.
- An agent's round of review opens no second pull request: it is not offered the tool
  `create_pr`, and a call of it is refused.
- `label:` in the search finds pull requests as well. It found none.
- A zip of a commit with a path of more than 65,535 bytes is refused with `413` and a
  reason. The file that was sent could not be read.
- A part of a stored file is sent once the whole file was checked. The server checks four
  files at a time for that; a request that waits longer than 30 seconds gets `503` with
  `Retry-After`. A file that was checked, and a whole one, are sent as before.
- An index for code search that is made while the repository is renamed, transferred or
  deleted may be refused: `503` with `Retry-After` for the endpoint. Search answers from
  the index there was.
- The merge queue merges onto the commit of the base branch that the merge group was
  checked on. When the branch has moved since, the group is built and checked again on
  the new tip, by whichever strategy the pull request is merged.
- When Docker refuses to remove the container of a job of steps, the runner tries again
  for up to five minutes before it reports the end of the job. It does not delete the
  workspace beside a container that may still be at work, and the server's own runner
  starts no other job of the pipeline there.
- Opening a pull request, a push or a fetch no longer fails now and then because a CI job
  of the same repository starts at that moment.
- Turning on auto-merge for a pull request in the merge queue cancels the pipeline of
  its merge group and deletes the ref of the group, as taking it out of the queue does,
  and the timeline says so.
- A chain of merges that make each other possible gets the pipeline and the webhooks of
  every branch it moves. The ninth automatic merge in a row got none; it now waits for
  the next regular pass of the server.
- A merge into a branch whose rule requires approvals is refused with a reason when the
  pull request brings more than 80,000 commits. A large one ended in a server error.
- Artifacts that a job uploads at the same time cannot take it past its limit of 128.
- A transfer or a rename to an address where a repository is being created or forked at
  that moment is refused with `409`, and both repositories stay as they are.
- `github.event.pull_request.draft`, `github.event.release.draft` and
  `github.event.release.prerelease` are booleans, and `github.event.pull_request.number`
  is a number, in `concurrency:`, in the `with:` of a call and in a matrix, as in an
  `if:`: `draft && 'a' || 'b'` gives `b` for a pull request that is no draft. A comparison
  with the text `'true'` no longer holds there; write the name without the comparison.
- The last owner of an organization who can sign in cannot leave it, give the role up or
  delete the account while the other owners are blocked. Give the role to another member
  first.
- `scripts/docker-pull.sh`, which the checks that start a container use, works on a
  machine without `timeout`, as macOS, and ends a pull that hangs there too.

### Security

- A password change or reset — the holder's own, through a reset link or by
  an administrator — forgets the browsers the account has logged in from, so
  the next completed login from each sends a new-device alert again. Whoever
  had logged in before the change no longer comes back unannounced with the
  new password. Logout and signing out everywhere keep the list.
- Security notices drop invisible format characters, line separators and
  characters that change the direction of text from the names they quote, such
  as the title of a key.
- Credentials written into `[ci] actions_upstream_url` are no longer shown in job logs,
  in the stored scripts of jobs, in refusals of workflows or in the name of a directory
  of the action cache (GHSA-vqvv-vfj7-gjrr). One rare error of git can still show a
  password that has `"` or `\` in it. What earlier releases wrote is not cleaned: replace
  the credentials if the setting has or had any, and choose new ones without these two
  characters.

## [0.5.3] - 2026-12-29

The code of v0.5.2 with a build that fits its machine. Coming from v0.5.1, twelve
migrations run on the first start; see the [v0.5.3 notes](docs/releases/v0.5.3.md).

### Fixed

- The release builds for arm64 again. The files of v0.5.2 were never published,
  because linking the server needed more memory than the build machine has. The
  programs are now linked with thin LTO, and every change is built for arm64 before
  it is merged.

## [0.5.2] - 2026-12-29

CI follows GitHub Actions much more closely in artifacts, caches, events and filters,
an agent can ask a question on its issue, and a pipeline in which nothing ran is no
longer green. Twelve migrations run on the first start, so a rollback is a restore from
backup; see the [v0.5.3 notes](docs/releases/v0.5.3.md). The files of this version were
never published; install v0.5.3.

### Added

- Every webhook body names who did what it tells of, in `sender`:
  `{"id": 7, "login": "alice"}`, or `null` when nobody did, as with a deploy key or
  a schedule. For auto-merge and the merge queue that is whoever asked for the merge.
- Removing somebody from a team, deleting a team, lowering a role and leaving an
  organization show the keys, webhooks, mirrors and bots that would go on working,
  and offer to revoke them. Removing a member did so already.
- The tool caches of all branches together have one limit of disk space:
  `[ci].tool_cache_max_mb` for the server's own runner, and `tool_cache_max_mb` or
  `--tool-cache-max-mb` for `plombir-git-runner`. It is 20 GiB by default, and `0` is
  no limit. The cache unused for longest goes first, that of a default branch last,
  and one that a job works with never.
- `[timeouts].remote_transfer_secs` (18000) and
  `[timeouts].remote_transfer_idle_secs` (300) limit how long a fetch from another
  server or a push to one may take.
- `[ci].archive_max_mb` limits the archive of one artifact or cache that a job
  leaves, on the server's own runner and on external ones. It is 1024 by default, and
  `0` is no limit.
- A transfer shows which deploy keys, webhooks, mirrors and bots go on working for
  people who lose their access by it, and revokes them when asked:
  `GET /repos/{owner}/{name}/transfer/left-access` and `?revoke_left_access=true`.
- `concurrency` of a workflow may be the name of the group alone, a filter of an
  event a single pattern (`branches: main`), and `runs-on` a block with `labels`.
  `permissions` knows the scopes GitHub has added since.
- Merging a pull request into the default branch closes the issues its description
  names after a closing word, as in `Closes #12, fixes #15`: by hand, by auto-merge
  and by the merge queue. The issue says "Closed by pull request #45", and the API
  answers `closed_by_pull_number`. An issue that somebody opens again while the merge
  is under way stays open.
- A job of an Actions workflow can have its own `concurrency` group, and
  `cancel-in-progress` may be an expression. A job of an older commit does not take
  the place of one of a newer commit. `waits_for` of a job in the API names the pipeline
  whose turn it is.
- The logs of finished CI jobs can be deleted after a number of days: "Settings → CI
  retention" of a repository, or `[ci].log_retention_days` for every repository that
  has not chosen for itself. Without either they are kept for good, as before. The job
  stays, and its page and the API (`log_removed_at`) say when its log was deleted.
- `environment` of a workflow's job takes `url`: where the job deployed to, read after
  its last step. The job and the list of environments link to it. Only an `http` or
  `https` address of at most 2048 bytes is kept, and none with a control character in
  it. With `deployment: false` the job uses the environment and leaves no address.
- An entry of `on: schedule` takes `timezone`, a name of the IANA database in upper or
  lower case. A time the clock skips fires when it is put forward. An hour that comes
  twice fires the first time only, unless the entry's hour begins with `*`.
- `path` of a cache and of an artifact takes patterns (`*`, `?`, `[…]`, `**`, `!`) and
  `~/`, as on GitHub, on both runners. Patterns need a runner on Unix.
- `.plombir-git-ci.yml` chooses with `on` which events start it: `push`,
  `pull_request`, `workflow_dispatch` and `merge_group`, one name or a list. Without
  the key nothing changes: a pull request does not start the file. The form of a manual
  run and a pull request in the merge queue say which event is missing.
- `label_images` of `[ci]`, and of `runner.toml` for an external runner, gives a label
  of `runs-on:` or `tags:` an image: an Actions workflow with `runs-on: ubuntu-latest`
  and no `container:` runs in a container of it, without a change to the file.
- `POST` and `PATCH` of a pull request take `milestone_id`, as those of an issue do, and
  so does the `create_pr` tool of the MCP server. The page of a pull request shows its
  milestone, and whoever may write to the repository chooses it there.
- The API answers `head_repository` of a pull request to those who may read the fork,
  and the pages name such a head as `owner:branch`.
- An agent at work on an issue can ask a question instead of guessing. The bot posts it
  on the issue, and the run ends as `asked`. A comment that mentions the bot answers it
  and starts the next run, which gets the issue, the question and the answer. The checks
  and the limits of an assignment hold for it. See "When the agent has a question" in
  `docs/agents.md`.
- `actions/download-artifact`, and any number of `actions/upload-artifact` in a job, also
  between its steps and with `if: always()`. An upload takes `if-no-files-found`,
  `retention-days`, `overwrite` and `include-hidden-files`. A job downloads what jobs of
  the same pipeline uploaded.
- `actions/cache` works as on GitHub: `restore-keys`, `hashFiles()`, `runner.os`,
  `lookup-only`, `fail-on-cache-miss`, up to 16 caches in a job, and
  `actions/cache/restore` and `actions/cache/save` on their own.
- `on: release` starts a workflow when a release is published, with `types` choosing
  between `published`, `created`, `released` and `prereleased`. `types` of
  `pull_request` chooses between `opened`, `synchronize`, `reopened` and
  `ready_for_review` (`ready_for_review` only runs workflows that ask for it, and not
  `.plombir-git-ci.yml`). An input of `workflow_dispatch` without a `type` is a string.
- Filters of branches, tags and paths take `?`, `+` and `[…]` as on GitHub, such as
  `v[0-9]+.[0-9]+`.
- `github.event.*` for the fields that `docs/gitea-actions.md` lists, and the same data in
  the file that `$GITHUB_EVENT_PATH` names.
- Issues and pull requests can be listed by milestone, on the pages, with `?milestone_id=`
  in the API and by the MCP server. A milestone shows how many of its issues and pull
  requests are open and closed.
- `continue-on-error` on a step that uses an action, also a composite one or one within
  another. The `action.yml` of more published actions is read: what GitHub ignores in it
  is ignored here too.

### Changed

- Twelve migrations run on the first start. `m20261228_000001_repository_purges`
  creates a table. `m20261228_000010_mirror_timed_out_passes` adds a column to
  `mirrors` and `push_mirrors`, and `m20261228_000020_pipelines_name_their_sender`
  one to `pipelines`. `m20261228_000030_later_dates_mysql` changes three date columns
  on MySQL and MariaDB, and nothing elsewhere. `m20261228_000040_merges_close_issues`
  adds a column to `pull_requests` and one to `issues`, and
  `m20261228_000050_ci_log_retention` one to `ci_retention_policies` and one to
  `pipeline_jobs`, with an index. `m20261228_000060_pipeline_job_turns` creates a
  table. `m20261228_000070_job_environment_url` and
  `m20261228_000071_job_in_place_of` add a column each to `pipeline_jobs`, the first
  one with an index. `m20261228_000072_oci_upload_account` adds a column with an index to
  `oci_upload`. `m20261228_000073_agent_run_questions` creates a table and adds two
  columns to `agent_runs`, and `m20261229_000074_ci_cache_scope_and_key` adds columns
  with an index to `ci_cache_entries`.
- **Upgrade the runners right after the server.** A `plombir-git-runner` of an earlier
  release goes on with the jobs it knows. A job that uses something new waits for a newer
  runner, and its log says so. A new runner with an older server is not supported.
- `actions/upload-artifact` leaves out files and directories whose names begin with a dot,
  as on GitHub. If you upload any, such as `.next` or `.vitepress/dist`, set
  `include-hidden-files: true`. `artifacts` of `.plombir-git-ci.yml` holds them as before.
- An Actions cache belongs to the branch, tag or pull request whose job saved it. A job
  reads those of its own and of the default branch. The first cache saved under a key
  stays until it expires; a later one is not saved, and the log says so. After the upgrade
  the first lookup of an older cache can miss.
- In filters of a workflow `?` means that the character before it may be missing, and `+`
  that it may repeat. Write `\?` and `\+` for the characters themselves. `**/` matches
  zero or more complete path segments (so `**/README.md` finds `README.md` and
  `docs/README.md`, and no longer matches inside a filename such as `myREADME.md`).
- Publishing a release (directly or from a draft) checks tag protection rules even when
  the tag already exists in Git; editing an already-published release does not require
  tag permission.
- A symlink in an artifact that leads out of the directory it is unpacked to fails the
  step, which names it.
- Jobs of a workflow are started and shown in the order of its file, and the variants
  of a matrix in the order GitHub gives them.
- The server gives memory it no longer needs back to the system when it has little to
  do. After a burst of large job logs it settles at about half of what it kept before.
- The list of people a branch rule, a tag rule or a CI environment names has at most 200
  entries. A longer list saved earlier stays in force and can only get shorter.
- A job that waits for an approval can be approved as soon as its stage is reached,
  and runs then, without waiting for the other jobs of the stage.
- Large requests take a bounded amount of memory together: file edits, image manifests
  and messages to `/mcp` have 128 MiB, 32 MiB of it for one account, and what runners
  report has 32 MiB of its own. A request beyond that is answered `503` with
  `Retry-After`, and one that arrives too slowly `408`.
- Forms of signing in and up are limited to 64 KiB, and messages of Git LFS to 256 KiB.
- Closing an issue that is closed already keeps the time it was closed at.
- An artifact larger than `[ci].archive_max_mb`, or one that the server refuses
  because of a limit or a quota, fails its job. A cache past the limit is not saved,
  and the log of the job says so.
- The server refuses to start with a retention window of more than 18,250 days and
  names the setting. Such a window deleted nothing on MariaDB.
- A transfer ends the agent runs of everybody who loses access with it at once.
- `plombir-git-runner` starts, and runs a job, only where its directories under
  `TMPDIR` belong to its own account and not everybody may write to them. It takes
  the right to write from the group unless `state_permissions` is
  `"group-writable"`. If it does not start, give it a `TMPDIR` of its own.
- A mirror whose remote ran out of time is left alone for longer each time, up to
  24 hours. "Sync now" still starts a pass at once.
- Deleting an account deletes everything its repositories had: issues, pull requests,
  comments, attachments, wikis, milestones, package records, and pipelines with their
  logs. They used to stay in the database, where nobody could reach them. This goes on
  in the background after the answer. Those of accounts deleted earlier are left as
  they are.
- A workflow file that cannot be run no longer stops the other files of the event. It
  is a failed job named `CI configuration: <file>`, with the reason in its log, and the
  pipeline fails. A file only for events that GitHub has and this server does not, such
  as `on: issues`, is a skipped job instead, and the pipeline does not fail for it.
- Git requests that are still arriving no longer fill the disk without a limit. Past
  64 KiB each needs one of a bounded number of places, and has to keep arriving at 16
  KiB a second or so. For a push that counts from when it has its place, and one pause
  as long as `[timeouts].git_idle_secs` does not count against it. Slow pushes no longer
  take the places of clones and fetches.
- The server and its proxy send small answers at once (`TCP_NODELAY`), which saves some
  40 ms for a file read over a connection that is open already.
- The server no longer reads the whole log of a CI job when a runner reports on it, a
  job token is checked, an artifact is opened or a pipeline moves on.
- A pipeline whose every job was skipped is `skipped` instead of `success`. A branch
  rule that asks for a green pipeline and names no checks no longer lets a merge through
  on it, auto-merge does not start, and the merge queue takes the pull request out with
  the reason. If the jobs of your workflows are conditional, let at least one run for
  `pull_request`, and for `merge_group` if you use the queue, or name the checks in the
  rule. Clients of the API and of the `ci.status` webhook meet `skipped` as the status
  of a pipeline, also in the answer to starting or retrying one.
- Uploads of LFS objects, packages, release files and attachments are limited in number,
  for the server and for each account. One beyond the limit waits up to 20 seconds and
  is then refused with `Retry-After`; one that arrives too slowly is ended with `408`.
- Unfinished container image uploads are limited to 256 for each account and a quarter
  of the disk (at least 20 GiB). None are received when less than 5 % of the disk or
  1 GiB would stay free. They are removed with their account.
- `sslmode=verify-ca` for PostgreSQL and `ssl-mode=VERIFY_CA` for MySQL and MariaDB no
  longer check the name of the host, as these modes say: any certificate of the
  authority is accepted. If your database URL has one of them and you want the name
  checked, change it to `verify-full` or `VERIFY_IDENTITY` before you upgrade. See "TLS
  to the database" in `docs/install.md`.
- The certificate files that a database URL names are read once. Restart the server
  after you replace one.
- Building from source needs Rust 1.94 or newer. It was 1.89.
- The server uses SQLite 3.54.1, which fixes RUSTSEC-2026-0459.

### Fixed

- The merge queue moves on at once also when a newer pipeline of the same
  `concurrency` group cancels the one of a merge group.
- A pipeline of an older commit that starts late no longer cancels the pipeline of a
  newer one in its `concurrency` group, nor takes its place in the queue. It is
  listed as canceled, with the reason in the log of its jobs.
- A pipeline that failed before its first job is written again after a deadlock of
  the database.
- The default branch that a clone gets and the one the pages show are the same again
  also when the server was killed in the middle of a change. It looks at every
  repository when it starts, and once a day.
- `plombir-git-runner` compiles for Windows again.
- Refs are changed under git's own lock: a branch can no longer disappear when its
  repository is collected while another ref is being deleted, and of two pushes to one
  branch at that moment the second is refused instead of replacing the first.
- A push that names one ref twice is refused for that ref, as in git. It may still be
  deleted and created anew.
- A pull request whose merge lost a race against another one is open again and can be
  merged, instead of staying in the state `merging`.
- A pull request that is opened again goes to the tip its branch has by then, also from
  a fork. Approvals given for the old head do not count for the new one, and auto-merge
  stays off.
- A repository whose first push was cut short by a crash gets its default branch when
  the server starts, instead of looking empty until the next push.
- Uploads of container images, packages and LFS objects go on when the repository is
  renamed meanwhile.
- An image can be pushed while the registry is being cleaned up, and a layer that
  `docker push` found in the registry stays until its image arrives. An upload that
  another request has finished answers `404 BLOB_UPLOAD_UNKNOWN`.
- A new repository is no longer refused because the purge of a deleted one ended at the
  same moment.
- A push gets its pipeline although the database refuses the first try to write it
  down, as it does when two writers wait for each other.
- Protecting a branch or tag, changing an environment, and adding a collaborator or a
  deploy key no longer run into a deadlock with a change of the accounts they name.
- A mirror whose LFS server runs out of time is left alone for longer each time too. Its
  LFS objects get as long as `[timeouts].remote_transfer_secs`, and one may take longer
  than a minute to reach a push mirror as long as it keeps moving.
- MySQL and MariaDB keep the next turn of a mirror and the expiry of a known browser
  past January 2038.
- A git process that the system stops during a download is named in the server log with
  its signal.
- A branch that is deleted and created anew in one push keeps its pipeline, and its
  `branch.deleted` webhook no longer comes last.
- On MySQL and MariaDB, a pull request or an issue can be deleted while somebody
  reviews it, comments on it or puts it in the merge queue, without a deadlock.
- On MySQL and MariaDB, changing or deleting an administrator no longer locks every
  account, nor does deleting an issue or a pull request lock every notification.
- A client that is refused while it is still sending gets the answer, instead of a
  connection that broke.
- On MySQL and MariaDB, deleting an issue or a pull request no longer waits for the
  attachments of others, nor holds them up.
- A runner is told of every job it was given, also of one claimed at the very end of its
  poll. A job claimed for a runner that has left goes back to the queue at once.
- A runner is told the attempt of the job it was given, also when the job was handed out
  and came back while the answer was prepared.
- An artifact is not published if its job was canceled or handed out again while the
  server read the archive.
- A pipeline that ends while a runner asks for work, or because the runner of an agent
  run is gone, sends its webhook and notifications, once.
- The image registry, package downloads, Git over HTTP and SSH, and LFS downloads stay
  with the repository a request was let in to when that repository is renamed meanwhile.
- A layer is mounted from another repository only if that repository has it on record;
  otherwise the client is asked to upload it. An LFS object is sent only by a repository
  that has it on record, as the batch API answers already.
- A cache that names both a directory and a path through a symlink in it is restored
  again.
- What a killed `git repack` left in a repository is removed after a day, where git does
  not read it or has the same pack under its last name.
- A cache with nothing in it is no longer saved, and one saved earlier counts as a miss.
- An uploaded artifact is kept when its job could not be looked up because of a passing
  database error. Archives that were never published are deleted while the server runs,
  not only when it starts.
- The end of an agent run that stopped with the server is announced once, and counted in
  the metric of finished CI jobs.
- A push that finds the disk full is told so, over HTTP and SSH, and none of its refs
  move.
- The merge queue waits for a repository that is being renamed or moved instead of
  giving the entry up, goes on with the other entries when a fork is busy, and moves on
  as soon as the repository is there again.
- A push whose repository is renamed right after it keeps its pipeline.
- A pull request from a fork's branch of the same name as the base, such as `main` into
  `main`, can be opened.
- A required check that the pipeline of a pull request skipped, because its `if:` asks
  for a push, counts when it passed in the pipeline of the branch at the same commit.
- Auto-merge starts as soon as the last pipeline ends, however it ends, when the checks
  its rule names have passed. It could take ten minutes.
- The notice that CI has started is not sent for a pipeline that was canceled meanwhile
  or skipped.
- The page of a pull request keeps the name of the author after a change of the draft
  status and after auto-merge is switched off.
- Taking migrations back on PostgreSQL is one transaction: if one of them fails, none is
  taken back.
- A job in a container of an image with an `ENTRYPOINT` runs: its script takes the place
  of the entrypoint, as on GitHub. An image without `sh` is named in the log of the job.
- A push, an import or a pipeline that meets the renaming of its repository goes on where
  it is by then. A pipeline waits up to ten minutes for that.
- Deleting a milestone while an issue or a pull request is given to it no longer leaves
  one that names a milestone that is gone.

### Security

- A key, webhook, mirror, collaborator, member or team that is added, and a role that
  is changed, while the right to do so is being taken away is refused.
- Every change of a repository's settings, its renaming, transfer and deletion
  included, and what an administrator of the instance changes, checks the right to it
  again in the transaction that writes.
- Deprecating, unpublishing or yanking a package version and moving an npm dist-tag
  change the repository the request was let in to, even if it is renamed meanwhile.
- The bots of a private organization are named in the list of what somebody leaves
  behind in a repository only to those who may see its members.
- The right to create, fork, transfer or import a repository into an organization, and
  to delete an issue or a pull request, is checked again in the transaction that makes
  the change. A pull request leaves the merge queue, and its CI is canceled, only once
  it is deleted.
- Image manifests, batches and locks of Git LFS, and what a runner sends about a job are
  read only once the sender is known to be allowed.
- The audit log says who changed how long CI logs, artifacts and caches are kept, and
  who had expired ones deleted.
- A hard link in a cache or an artifact is unpacked only as a link to a file that the same
  archive has unpacked, and a file that a symlink leads to is left in place.
- A push, over HTTP and SSH, and requests for issues, labels, reviews, pull requests,
  collaborators and branch rules work with the repository whose access was checked, also
  while repositories are being renamed. A push to a repository that is renamed, moved or
  deleted meanwhile waits for up to 10 seconds and is then refused with the reason.
- A personal access token confined to repositories is checked against the same
  repository as the access of its owner.
- The container registry records a repository while it stays in place, and finds a layer
  that is stored under another spelling of its repository.
- What the API reads from the files and commits of a repository comes from the one the
  request was let in to. If it is renamed or transferred meanwhile, the answer is `308`
  to its new address, or `404` to whoever may not read it there. A fork is read where it
  is by then.
- A clone, a fetch, an archive or the download of a large file goes on from the
  repository it began with when that is renamed meanwhile, on a server that runs on
  Linux.

## [0.5.1] - 2026-12-28

Comments can be reacted to, a runner can be told to take jobs in containers only,
and importing issues from GitHub works again. CI follows GitHub Actions more
closely in how it reads inputs, secrets and names, which changes some results. Two
migrations run on the first start, so a rollback is a restore from backup; see the
[v0.5.1 notes](docs/releases/v0.5.1.md).

### Added

- Reactions to the comments of issues and pull requests, line comments included:
  the eight GitHub has, for whoever may comment. In the API they are under
  `…/issues/comments/{comment_id}/reactions` and
  `…/pulls/comments/{comment_id}/reactions`, see `docs/api.md` (#118).
- The timeline of a pull request and the notification of its merge say who merged
  it. For auto-merge that is whoever turned it on, and for the merge queue
  whoever put the pull request there. Merges made before the upgrade stay without
  a name in the timeline.
- "Sync now" and "Push now" show on the settings page when the pass is over and
  how it went, without a reload. The page says so when it can no longer ask.
- Links to headings work in a README and in Markdown files, also under the names
  GitHub gives them and in any case. So do links to `<a name="…">` and `id="…"`
  in a README, a Markdown file and a wiki page.
- A long description of a release is folded in the list of releases, with a button
  that shows all of it.
- `with:` of a job that calls a workflow reads `inputs.*`, `vars.*`, `github.*`
  and expressions over them, and a matrix may be made from an input or a variable:
  `${{ fromJSON(inputs.targets) }}`, `${{ fromJSON(vars.VERSIONS) }}`.
- The names of contexts in a workflow are read in any case (`Matrix.os`), and
  `github['ref_name']` is read in every field, no longer in `if:` alone.
- An external runner can be told to run jobs in containers only: `containers_only`
  in its configuration, or `--containers-only`. A job without an `image:` then waits
  for another runner, and its log says why. See `docs/runner.md`.
- An external runner takes its id and its token from `PLOMBIR_GIT_RUNNER_ID` and
  `PLOMBIR_GIT_RUNNER_TOKEN`, too. The compose examples pass them this way, so the
  token is no longer on a command line. The flags work as before.
- The tool cache of a new branch begins with a copy of the tools that the
  `setup-*` actions installed for the default branch, 2 GiB of them at most.
- A JavaScript action may name its inputs and what it saves as on GitHub, `foo.bar`
  for one. When a step does not start because a variable is too long, the log names
  the variable.

### Changed

- Two migrations run on the first start: `m20261227_000001_comment_reactions`
  creates the table `comment_reactions`, and
  `m20261227_000010_runner_job_stops_heard_at` adds a column to `runner_job_stops`,
  which is small.
- Update `plombir-git-runner` with the server. The runner protocol is still 10, so
  a runner of 0.5.0 goes on taking jobs, but what a runner decides stays as it was
  until it is updated: an unusable cache or artifact in the middle of a job, an
  unset secret in a service, a variable a step wrote over an input, the live log
  after an outage, the tools a new branch begins with, and the names of the inputs
  of a JavaScript action.
- Tool caches follow the number of a repository and no longer its name. Each is
  filled anew once after the update.
- **Behaviour change (CI):** a job fails when `actions/upload-artifact` or
  `actions/cache` comes out without a usable name, key or path after an earlier
  step, or when its `if:` cannot be read there. It used to stay green with nothing
  published or cached.
- **Behaviour change (CI):** a `concurrency` group that comes out empty refuses the
  workflow and names the expression. Unrelated runs used to share that one group.
  Give it another value, as in `${{ inputs.target || 'none' }}`.
- **Behaviour change (CI):** a `number` left blank in the form of a manual run has
  the `default` of its input, and is empty without one. It used to be `0`. An empty
  one passed on to a `number` of a called workflow fails that call.
- **Behaviour change (CI):** a `number` or a `boolean` of `workflow_call` keeps its
  type in a matrix. `matrix.debug == 'true'` is false for a `boolean`, so write
  `matrix.debug`, and `exclude` has to name `true` or `3`, not `'true'` or `'3'`.
- **Behaviour change (CI):** `${{ inputs.* }}`, `${{ matrix.* }}` and
  `${{ secrets.* }}` keep their values after a step writes a variable such as
  `INPUT_NAME` to `$GITHUB_ENV`. `$INPUT_NAME` in a script and `${{ env.* }}` read
  what was written, as before.
- **Behaviour change (CI):** a secret nobody set is empty in the fields of
  `services:`, no longer the text `${NAME}`. A service whose `image` comes out empty
  because of it is not started, and an image without a user or a password is pulled
  without a login.
- **Behaviour change (CI):** `fromJSON()` reads at most 4 MiB of JSON in one
  expression. Past that the job or the step fails and says why.
- **Behaviour change (API):** a package file that the server cannot read from its
  own storage is answered with `500`, no longer with `400` as a broken package.
  Deleting an OCI image that is being pushed is answered with `503`, the code
  `TRY_AGAIN` and `Retry-After`, no longer with `500`.
- **Behaviour change (notifications):** whoever merges a pull request with the
  button is not notified of that merge.
- New fields in the API; the ones there were stay as they are:
  - comments of issues and pull requests carry `attachments` and `reactions`, so
    their files need no request of their own;
  - a mirror has `syncing`, and a push mirror `syncing` and `queued`;
  - `pull_request` in the `pull_request.merged` webhook has `merged_by`, as on
    GitHub: `{"id": 7, "login": "alice"}`, or `null`.
- Lists and settings pages keep their rows, what is typed, the focus and the place
  on the page while they read their data again.
- Pages print dark on white from the dark theme too, without the navigation, the
  forms and the buttons, and long lines of code are broken instead of cut.

### Fixed

- Importing issues from GitHub works again. GitHub refused the list of issues
  with a `422`, and the import failed (#113).
- `deploy/docker-compose.release.yml` on `main` names the image of v0.5.0. It
  still named v0.4.4.
- An artifact `path` that lacks a value of the run, as `${{ inputs.dir }}/out` does
  on a push, fails its own job and no longer refuses the whole run.
- `}}` inside a quoted text no longer ends an expression in a workflow.
- The live log of a job on an external runner goes on after the server was out of
  reach, and says why it stopped after a restart of the server. The runner has to
  be updated for this.
- A job that has finished on an external runner is no longer failed by its timeout
  while the end of its live log waits for the server. The runner has to be updated
  for this.
- A runner that is heard of again just before it is given up keeps its status and
  its jobs.
- An auto-merge stays on when the server stops in the middle of it, and is tried
  again. One that is called off before its merge has begun does not take place.
- Canceling the pipeline of a merge group moves the merge queue on at once. It
  waited for up to ten minutes.
- The default branch that a clone gets and the one the pages show are the same
  again after a rename, a change of the default branch or a first push was
  interrupted.
- A file that is uploaded to a release while the release is deleted no longer stays
  on disk.
- Time in which the server was stopped, or could not reach its database, no longer
  counts towards the five minutes that a `concurrency` group waits for a canceled
  job to stop.
- A pull request that is opened after a push left its branch without a pipeline,
  because of the limit of one push, gets a failed pipeline that can be retried.
- Containers that the embedded runner left are stopped also after a move to external
  runners.
- What a job had printed before the update from 0.4.6 interrupted it is kept.
- The end of a long log that says a secret in nearly every line is no longer left
  out in one job of twenty.
- The directory of a job that could not be deleted is tried again every six hours,
  and not only at the next start.
- A cache or an artifact stores a file that has several names once, and many deep
  trees at a time no longer use up the open files of a runner.
- A runner that cannot work in its directory for jobs, because another account made
  it, does not start and says what to do. It used to fail every job.
- The notifications page sends a reader who is not signed in to the login page.
- The message that something could not be read goes away once it has been read, on
  the pages of pipelines, logged time and agent tokens.

### Security

- The log of an external runner is not cut inside a value that was given to the job,
  and of a `docker` command that prints too much only the length is shown.
- An open page is built anew when its account signs out or another tab signs in to
  a different one, so nothing it had read for the previous account stays on it.
- A sign-in with a second factor is recorded only for the account as it was when the
  code was checked. When the account is locked or changed meanwhile, the sign-in is
  refused and leaves its failure counter and the time of its last sign-in alone.

## [0.5.0] - 2026-12-27

The findings of a full audit are closed: who may approve, merge and deploy is
checked more strictly, secrets stay out of job logs, and what a crash cuts short
is finished or undone. CI behaves more like GitHub Actions, and shows the output
of a step while it runs. Some behaviour changes, in CI and in the API. 21
migrations run on the first start, so a rollback is a restore from backup; see
the [v0.5.0 notes](docs/releases/v0.5.0.md).

### Security

- Values that a workflow puts into a step are taken as they are written.
  `PLOMBIR_GIT_DOLLAR` is now a reserved name in workflows, secrets and
  repository variables. A cache key that a text with a `$` or `%` goes into
  changes, so its first run starts without a cache.
- `if:` of a job without `needs`, and of a job that calls a reusable workflow,
  is now always evaluated; a false one skips the job, or every job of the call.
  The `if:` of a called workflow's root job is read in its own file, so `needs.*`
  is refused there. A key on a calling job that cannot be carried over is refused
  by name; a matrix of calls is not supported.
- An expression that cannot be put safely into the script of a step fails the
  job before it starts, and the message names the expression to pass through
  `env:`.
- An approval counts only from somebody who did not make the change: not from
  whoever pushed, authored or committed it, or started the agent run behind it.
  Work brought in by a merge commit that somebody else approved or merged is
  accepted; squashed and rebased work keeps its authors. When the server cannot
  tell who made a release (more than 200 merged pull requests, 20,000 commits,
  or commits that are gone) no approval counts, and the refused merge says why.
  A push is refused when the server cannot record who made it.
- A push between opening a pull request and pressing Approve or Merge no longer
  gets the approval or the merge; the page says so and offers the new changes.
- CI of a pull request imported from a fork, and of an agent's branch, waits for
  a maintainer to approve the exact commit. A retry, a manual job, a manual run,
  an environment approval and a schedule wait for it as the first run does.
- A manual run and its form take a branch or a tag only; the server's own refs
  are answered like refs that do not exist.
- An agent run is not a status check of a commit, and its credentials are kept
  out of the job log. A credential that a Git remote
  repeats in its error is masked.
- An agent run ends when the person who started it, or its bot, loses write
  access; only those who may cancel a run can unassign its bot.
- Removing a collaborator or an organization member can also take back what they
  leave behind: deploy keys, webhooks, mirrors and bots. The dialog lists it
  first. Sessions that were already open lose access too.
- An account without a password can no longer be locked by password attempts,
  and a registry login to one is refused with `401` instead of `500`.
- A username made of digits names the account of that name.
- The commented CI runner in `deploy/docker-compose.yml` and
  `deploy/docker-compose.hostdir.yml` gave its jobs the server's data volume,
  and the second one also the server's `.env`. As shipped, its command refused
  to start over plain HTTP. If you changed it so that it did start, take
  `env_file`, the data volume and the Docker socket out of your copy, and treat
  everything in them as known to whoever could push a job to that runner:
  - Replace `PLOMBIR_GIT_JWT_SECRET`; this ends every session.
  - Move the database to a new key with `rotate-encryption-key` (see "Secrets
    and rotation" in `deploy/README.md`), then replace at its source what the
    old key protected: CI secrets, mirror, LDAP and SMTP passwords, SSO client
    secrets, OAuth tokens and two-factor secrets.
  - Run `rotate-instance-key --reason compromised`, replace the SSH host key
    (`/data/ssh_host_key`) and tell your users the new fingerprint.
  - Register the runner again and remove the old one. Replace every other value
    in `.env`, such as the Grafana password.
  - The jobs could read and change all repositories, the database with its
    password hashes, and the backups: have users change their passwords, revoke
    access tokens and check the repositories.
  - If the runner could use the Docker socket, treat the host as compromised.
- A private repository or organization answers like one that does not exist in
  comparisons, pull requests, imports, owner listings, token lists and
  redirects. A branch or a release can no longer be created at a commit that no
  branch or tag of the repository reaches.
- The deployment environments of a public repository no longer tell readers who
  approves deployments.
- A push over SSH meets the access, the branch protection and the maintenance
  mode that stand when its refs move.
- An SSH connection on which no command has run for 10 minutes is closed. One
  account may hold 128 `git-lfs-transfer` sessions at once, the server 512.
  Every connection that tried to log in and did not leaves one warning with its
  address.
- An external CI webhook requires `sha`, and a check reported under a name that
  only looks like a required one is refused.
- The commands on the package pages install a gem from this registry only. Take
  them anew if you copied them earlier.
- A mailbox kept under an older spelling can no longer be registered by, or
  moved to, another account.
- After a lockout expires, failed sign-ins are counted from zero, and a wrong
  password during a lock no longer extends it. In maintenance mode a refused
  sign-in no longer tells a right password from a wrong one.
- A `request_id` or username sent by a client can no longer forge log lines, and
  a refused setting or an unreadable config file no longer prints a password.
- Disabling a person stops their bots, agent runs and signed addresses at once,
  and what the account had set going: imports, auto-merge, queued merges and new
  CI identities. The schedules, mirrors and deploy keys of its personal
  repositories rest until it is enabled again.
- Agents switched off on the server start nothing and are handed nothing.
- A sign-in that waits for its second factor starts again from the first step
  when the password was replaced or the sessions were ended meanwhile.
- `git fetch` serves what the branches and tags shown to the client lead to. A
  partial clone takes the filters `blob:none`, `blob:limit` and `tree`; other
  filters, and commands the server does not advertise, are refused.
- A runner that was removed or stopped is given no more jobs.
- A container registry token ends with the access token, password or sign-in it
  was issued for, and answers `401` from then on, to a public repository as
  well.
- Open pages stop receiving notifications and job logs as soon as the session
  ends, and a job log also when its reader loses the repository.
- Unlinking a sign-in provider asks for a recent confirmation, as linking one
  does.
- A CI step whose `$GITHUB_OUTPUT`, or another file it was given to write to,
  cannot be read back fails with the reason. `$RUNNER_TEMP` is empty when a job
  starts.
- `RUNNER_TOOL_CACHE` belongs to a branch, or to a pull request from a branch of
  the repository: its jobs share one, and no other job reads it. A job for a
  pull request from a fork, a tag or a merge group gets an empty one that goes
  with the job.
- GitHub, Google and GitLab sign-in creates no accounts here until an
  administrator allows it. A provider that was already set up keeps its setting,
  which may be on without anybody having chosen it: check *Create accounts on
  first login* under the sign-in providers after the upgrade.
- A request a token is not allowed to make is in the audit log even when the
  client has closed the connection, and a registration or a confirmed e-mail
  address is there even when the first sign-in fails.
- A NuGet, Composer or Python wheel package is refused with `400` when its ZIP
  list of files is longer than 32 MiB, or when the end of the archive
  contradicts itself: claims more or fewer files than the list has, claims more
  than the file holds, names two lists, or points somewhere else.
- Unpacking a CI workspace, a cache or the files of an action takes a limited
  amount of memory: an archive that says more than 8 MiB about one file before
  its content is refused, and the log says why.
- Downloading an archive of a repository with LFS files no longer reads a
  symbolic link of any length into memory: the download breaks off at a link
  longer than 1 MiB.
- A token given where a user name belongs no longer reaches the server log or
  the login history: sign-in errors name the account by its id, and the request
  log replaces a token in the path or the query with `[redacted]`. Logs and
  login history written before the upgrade are not changed: look for `ifp_` in
  them, and revoke a token you find there.
- The headings of a wiki page get ids of their own (`user-content-…`), so a
  heading can no longer stand for a dialog title or a field of the page.
- `continue-on-error` no longer turns a pipeline green for a job that could not
  be started: one whose `if:` has no answer, whose matrix cannot be made, or
  that is refused a value it needs. A branch that requires a green pipeline
  takes no merge then, and under `fail-fast` such a matrix variant cancels the
  others. A job whose `container.image` comes out empty fails instead of running
  on the runner's host.
- What a CI step asks to be masked with `::add-mask::` is hidden in every log of
  the job, wherever in a long output it asked, and so is each line of a value of
  several lines (`%0A`, `%0D` and `%25` are read as on GitHub). A job may ask
  for up to 1000 values of 32 KiB together.
- A long job log is cut where no secret of the job is. Upgrade the external
  runners right after the server: v0.4.6 cuts wherever the limit falls.

### Added

- Packages, release assets, OCI layers, LFS objects, CI artifacts, caches and
  attachments can be downloaded in parts (`Range`, `If-Range`), so an
  interrupted download goes on where it stopped.
- `npm deprecate` and `npm unpublish` work; an unpublished version is withdrawn,
  not deleted. `plombir-git package check` lists npm and Composer versions whose
  recorded metadata is not what their archive says.
- `plombir-git set-org-owner` gives an organization an owner; the admin list
  marks organizations nobody can manage.
- `/health` reports the SSH server as `checks.ssh`, and `plombir_git_ssh_up`
  with the `SshServerDown` alert tells when Git over SSH is not served.
- `plombir-git disable-maintenance` ends maintenance mode from the host, and an
  administrator can sign in while it is on.
- Administrators can search users by name or e-mail.
- A job that needs a call of a reusable workflow reads `needs.<call>.result` and
  the outputs the called file declares under `on.workflow_call.outputs`. Their
  `value` may read `jobs.*` only. In `needs.*` a call is one job.
- `[ci].workspace_max_files` (2,000,000) and `[ci].workspace_max_mb` (20,480)
  limit the commit a CI job works on. A larger one fails the job with the reason
  before anything is written; `0` removes a limit.
- A job that waits for a person says in `gate` whether the caller may let it go
  on, and why not.
- A CI secret of several lines, such as a private key, can be typed or pasted
  into the form as it is.
- The output of a step is shown while the step runs, in the log of its job, on
  the embedded runner and on external ones. It shows at most 8 MiB per attempt,
  and ends early when the server did not take the piece before, for example
  after a restart. The whole log is there when the job ends.

### Changed

- **Read "Upgrading from v0.4.6" in `deploy/README.md` before you upgrade.** It
  has the steps in their order.
- Upgrade the server first and its runners right after it, once their jobs have
  ended: a runner of v0.4.6 gives up on reporting a result when the server is
  away for more than two seconds. A server of v0.4.6 or older hands the job of a
  runner it no longer hears of to another one, so do not leave new runners on
  it. The runner protocol is now 10, v0.4.6 spoke 7. Until a runner is upgraded,
  it
  - is not handed a job that puts outputs into `env:` or `working-directory`
    (protocol 8); the job's log names the runner to upgrade;
  - runs the other jobs as before: it leaves out an `actions/cache` or
    `actions/upload-artifact` whose `if:` waits for `steps.*` or `needs.*`, takes
    the workflow's own `env:` whatever a step wrote, and leaves `cache-hit` and
    the outputs of a failed job empty. In a step's `if:` it takes `true` and
    `'true'` for equal, tells `É` from `é`, and tells case apart in
    `contains()`, `startsWith()` and `endsWith()`. The job's log names each step
    this may touch.
- A runner too old for one job takes the next job it can run instead of stopping
  at the first.
- A job that a stop of its runner interrupts (`docker stop`, a restart of the
  service) ends as `failed` and is not run again by itself, as on GitHub; retry
  it by hand. So does a job whose runner an administrator removes. Only a job
  whose first command had not begun goes back to the queue; a runner older than
  protocol 9 cannot tell the two apart, so there both end. Update a runner while
  it has no job.
- A runner in a container with a fixed `hostname:` needs the `/etc/machine-id` of
  its host (`-v /etc/machine-id:/etc/machine-id:ro`) to remove the containers of
  jobs that a reboot ended. Without it they are left to you, see
  `docs/runner.md`.
- **Behaviour change (CI):** a run has limits, and one past them is refused with
  the place, the number and the limit: 1024 jobs in a pipeline, with the jobs of
  called workflows and every variant of a matrix; 32 MiB of text added while the
  workflow is read; 32 MiB in the rows of its jobs; 4 MiB in one script. A
  matrix that reads outputs is counted when its job is ready, and fails alone.
- **Behaviour change (CI):** the expressions of a step read at most 16 MiB of
  outputs and variables into its script and fields, and 16 MiB into its
  environment; the jobs of a run leave at most 50 MiB of outputs together. Past
  that the step or the job fails and says why. A runner older than protocol 10
  is not handed a job that would read more than that from the jobs it needs: the
  job fails.
- `if:` in a workflow reads numbers, `null`, `<` `<=` `>` `>=`, indexes, the `*`
  filter, `format`, `join` and `fromJSON`; the values of a matrix keep their
  type, and names of outputs, steps and jobs are compared without regard to case.
  `toJSON` and `hashFiles` are refused by name. Names that begin with
  `PLOMBIR_GIT_WRITTEN_` are reserved.
- Pipelines created before the upgrade keep the old reading of `if:` and
  inputs. Finish or cancel them before upgrading, and retry them afterwards.
- `contains`, `startsWith` and `endsWith` in a workflow ignore case, as on
  GitHub. An older runner still compares case in the `if:` of a step.
- `if:` of `actions/cache` and `actions/upload-artifact` may read `matrix.*`,
  directly or through `env:`, and each variant decides for itself. A condition
  that cannot be read is an error, no longer a missing cache.
- The `path` of a cache or an artifact has to stay inside the workspace, links
  included; one that does not fails the save or the upload.
- The `HEALTHCHECK` of a job's image is not run in the container of its steps.
- A directory in `RUNNER_TOOL_CACHE` that no job used for 14 days is deleted.
  The one earlier versions shared goes too once it was unused for as long; on a
  disk mounted with `noatime` it stays, and you delete it yourself, see
  `deploy/README.md`.
- Stop every server of the previous version, and let its commands that change
  data finish, before the new version starts: versions up to v0.4.6 do not take
  the locks in `<repo_root>/.locks`, so the two must not run side by side. On
  PostgreSQL and MySQL a move or a deletion that v0.4.6 left half done less than
  an hour before is finished by the first start that comes an hour after it; see
  `deploy/README.md`.
- **MySQL 8.0 or MariaDB 10.10.1 is now the oldest that works**; the migrations
  refuse an older one. They copy some thirty tables, `pipelines`,
  `pipeline_jobs`, `pull_requests` and `packages` among them: plan time and disk
  space for it. Going back to v0.4.6 means restoring a backup.
- Repositories cannot be moved or deleted while another such operation is at
  work on them, in any process that shares the storage. On a file system
  without file locks run a single server; see `deploy/README.md`.
- **Breaking (API):** approving a pull request's CI (`POST …/ci-approval`)
  requires `head_sha`, the full id of the commit that was reviewed.
- Merging, auto-merge and the merge queue accept `head_sha`, and an approving
  review checks `commit_id`: `409` with `error.reason` `head_moved` if the head
  has moved. Without the field the current head is taken, as before. The MCP
  tools `merge_pr`, `create_review` (to approve) and `create_review_comment`
  (with a suggestion) require the commit.
- Suggestions written before this version can be read but not applied (`409`):
  earlier servers may have recorded the wrong commit for them. A suggestion sent
  without `commit_id` is kept as an ordinary comment.
- A protection rule takes 1 to 100 approvals, and approvals or status checks
  only together with "require pull request". While approvals are required, a
  writer's request for changes holds the merge until they approve or it is
  dismissed.
- Protection rules of an earlier version that ask for approvals or status checks
  without "require pull request" are named in a warning at every start and
  marked `direct_push_bypasses` in the API: a direct push goes around them.
  **A later release will turn `require_pr` on in these rules.** Do it yourself
  before that, and add whoever should go on pushing directly to
  `allowed_push_users`.
- In an organization its owners and admins create repositories; an owner can
  allow members to do so in the organization's settings. Roles can be changed.
- E-mail addresses are kept in one spelling, so one mailbox cannot hold two
  accounts. Accounts that already share an address are left as they are and
  recorded in the audit log as `user.email_shared`.
- A NuGet id, a crate or a PyPI project published under another spelling of its
  name is the same package; spellings that already exist side by side are kept.
- A pull request into a branch that does not exist is refused with `400`.
- An import tells what it brought before by a record of the source server. A
  repository imported by an earlier version has no such record, so importing it
  again reports conflicts instead of updating it.
- **Behaviour change (CI):** a failed or skipped workflow job skips only the
  jobs that depend on it through `needs`, at any depth, as on GitHub. Jobs that
  do not depend on it now run, deployments included, where a failure used to
  skip every later stage of the file. A job behind a skipped one needs an `if:`
  of its own even when a job in between ran. Stages of the native format are
  unchanged.
- **Behaviour change (CI):** in a workflow `if:`, values of different types are
  compared as numbers, as on GitHub. `inputs.deploy == 'true'` for a `boolean`
  input and `steps.a.outputs.b == true` are now false: write `inputs.deploy` and
  `== 'true'`. `if: matrix.flag` is false for `false`.
- A job whose external runner was killed or stopped answering ends as `failed`
  with the reason in its log and is not run a second time by itself.
  `ci_jobs_total` counts a failed job of an external runner as
  `status="failed"`, no longer `failure`.
- A setting the server cannot read now stops the start, and the message names it
  and says what to fix. Three that used to pass: an `external_url` without
  `http://` or `https://`, or with a query, a fragment or credentials; a
  `PLOMBIR_GIT_ATTESTATION_ENABLED` that is no boolean; and an
  `[audit].batch_size` outside 1 to 10000.
- The server closes HTTP connections nobody uses and keeps at most
  `[server].max_http_connections` (4096) open; see `[timeouts].http_header_secs`
  and `http_idle_secs`. `git_idle_secs` alone bounds clone, fetch and push over
  HTTP; a push that goes quiet is answered `504`.
- Cleartext HTTP/2 (h2c) is no longer accepted; proxies must use HTTP/1.1
  upstream.
- A stopping server is gone within `shutdown_grace_secs` plus 5 seconds. The
  shipped compose files set `stop_grace_period: 45s`; add it to a copy of your
  own: without it Docker kills the server after 10.
- `rotate-encryption-key` refuses to run while a server uses the database on
  PostgreSQL and MySQL too, `--dry-run` included, and a server does not start
  during a rotation. Each server holds one more database connection. Servers of
  older versions are not noticed: stop them yourself.
- On MySQL and MariaDB, if `database_url` sets a `timezone` other than `+00:00`,
  remove it with the upgrade. Every date written with it moves by that much, the
  expiry of tokens as well: check them afterwards, see `deploy/README.md`.
- On MariaDB a token that was given an expiry after 19 January 2038 (before
  MariaDB 11.5) or after 7 February 2106 may have none. Nothing is revoked by
  itself: list the tokens without an expiry with the query in `docs/cli.md`,
  "Limits MariaDB lost", and replace those that were meant to have one.
- On MySQL names that only look the same, such as two spellings of `é`, exist
  side by side, as on the other databases. This includes sign-in providers such
  as `Corp` and `corp`.
- **Breaking (API):** `POST …/contents/{path}` and the MCP `write_file` tool
  create a branch only when `from` says what it starts from; a `branch` that
  does not exist is otherwise a `409`.
- **Breaking (API):** creating a branch, tag or release takes a branch, a tag or
  a commit id, no longer a git expression (`main~1`, `v1^{}`) or a spelling such
  as `heads/main`. If a branch and a tag share a name, the branch is meant.
- **Breaking (API):** `GET …/collaborators` needs write access, `allowed_*` of
  protection rules and environments are shown to writers only, and artifact
  responses no longer carry `file_path`.
- **Breaking (API):** the package addresses of a private repository answer `401`
  with a challenge to a request without a credential, no longer `404`. An error
  on npm's addresses is a text in `error`, as npm reads it, and the PyPI index
  lists a project under its normalized name (`live-pkg` for `Live.Pkg`).
- Git over HTTP answers `403` with the reason to a personal access token without
  the `repo` scope, on public repositories too.
- A request that takes access away, or deletes an account or a bot, answers
  `202` with `agent_runs_stopping: true` when an agent run that rested on it
  could not be ended at once.
- A deletion, transfer or rename of a repository, a change of its visibility,
  and the deletion of an account, an organization, a release, a release file, a
  package version or a container image always reach the audit log with who asked
  for it. If the entry cannot be written, the answer is `500` and nothing is
  changed. Each repository that goes with its account or organization has an
  entry of its own.
- A branch that open pull requests go into cannot be deleted (`409`).
- The `release.created` webhook is sent when a release becomes public, once for
  each time a draft is published. It used to be sent when a draft was saved and
  not when the draft was published. Webhooks hear nothing of drafts.
- A change of the default branch takes its turn with a rename, transfer,
  deletion and import of the repository: whichever comes second is answered
  `409`.
- A request that would write to a repository while the server cleans up its
  objects, and one that waited too long for a lock of the database, answers
  `503` with the code `TRY_AGAIN` and `Retry-After`. The latter was a `500`.
- The request budget of a bot also counts git over HTTP and logins to the
  container registry.
- Large diffs open: at most 1000 files are listed, and what is past the limits
  is left out and marked with `truncated` and `patch_omitted`. The server
  compares up to 200,000 changed entries. Past that a diff has no patches and
  says `stats.at_least`, a workflow with a `paths` filter runs, and `CODEOWNERS`
  asks every owner it names. The list of files says `complete: false` when it
  ends early.
- A merge, squash or rebase that changes more than 500,000 files and
  directories, or more than 100,000 on both sides, is refused with `409`, and so
  is one with more than 4 MiB of `.gitattributes` beside the changed files. A
  rebase is held to this for each of its commits and has two minutes. An entry
  of the merge queue fails with the same reason.
- Every way to merge goes by the `.gitattributes` of the branch it merges into,
  no longer of the default branch. The merge queue does so with git 2.41 or
  newer on the server; the Docker image has 2.39.
- The signatures of a push under a required-signature rule are checked for two
  minutes at most. A branch with commits that were not reached is refused and
  says so: push fewer commits at once.
- An archive takes one of the places for clones and fetches, and answers `503`
  (`SERVER_BUSY`) with `Retry-After` when none is free. One of more than 1,000,000
  files and directories, 128 MiB of paths, or 64 MiB of text put in for
  `export-subst` answers `413`. An external runner and a packed action get the
  files as a checkout has them: those marked `export-ignore` too, and without
  `export-subst`.
- A repository has at most 20,000 LFS locks, and one person 10,000 of them. A
  push whose lock check takes over two minutes is refused with the reason.
- One HTTP request of `git fetch` carries one command, as git sends it, and what
  it asks for is checked within a minute, however much it names.
- Saving or deleting a file in the browser or over the API, and applying a
  suggestion, no longer clone the repository. A push, a listing of refs and the
  issue templates no longer start a git process per ref or per file.
- Repository overview, file history and commit counts are remembered per commit
  and stopped when the client disconnects. `GET …/log` returns `complete`; with
  `path` it searches the newest 100,000 commits.
- The web app is sent compressed, its versioned files are cached for a year, and
  only the chosen language is downloaded.
- Stored files are checked against their digest while they are sent, so the
  first byte no longer waits for the whole file; a damaged one breaks the
  transfer before its end.
- A pushed pack may unpack to 16 GiB and one object may take 1 GiB of indexer
  memory; past that the push is refused with the reason.
- An import saves issues and pull requests page by page, and refuses an answer
  over 64 MiB, a list over 10,000 pages, or more records than
  `[imports].max_clone_size_mb` allows. Mirror intervals are at most a year.
- Search requires every word on all three databases and ignores the case of
  Cyrillic letters. Dates outside the years 1000–9999 are a `400`.
- Lists of issues, pull requests, pipelines, repositories and notifications
  have pages, and so do the issues to log time on. The page and the filter are
  in the address. A card of a board can be linked to any issue, not only to one
  of the first hundred.
- `POST /api/v1/repos/{owner}/{name}/mirror/sync`, and "Sync now" of a pull
  mirror, answer as soon as the sync has begun. `last_sync_at` and
  `last_sync_error` say how it went.
- A step that fails or runs out of time keeps what it wrote to
  `$GITHUB_OUTPUT`, `$GITHUB_ENV`, `$GITHUB_PATH` and `$GITHUB_STEP_SUMMARY`,
  as on GitHub: later steps with `always()` or `failure()` see it. A file that
  cannot be read fails the step and does not discard the others. An external
  runner has to be updated for this.
- `${{ inputs.x }}`, `${{ matrix.x }}`, `${{ secrets.X }}` and
  `${{ github.* }}` in `run:` are no longer replaced by a variable of the same
  name in the step's `env:`. Names that start with `PLOMBIR_GIT_GIVEN_` are
  reserved.
- `if:` of any step may read `matrix.*`, except on `actions/checkout`.
- A step is refused, naming the expression, when a value would end the
  here-document it is written into. A script that holds a NUL is not run.
- A new branch is checked for signatures by the commits it brings. Those
  already on a branch under a signature rule are not checked again.
- `$Format:%D$` and `$Format:%d$` in an archive name branches and tags only.
- `paths` and `paths-ignore` compare a new branch with where it left the
  default branch. A filter of a workflow takes at most 200 patterns; a longer
  one is refused by name.
- One push starts at most 100 pipelines, those of its pull requests included.
  The default branch comes first, then branches that require status checks and
  pull requests into them, then other protected branches. An open pull request
  left without one gets a failed pipeline that can be retried, and an entry on
  the pipelines page names the others.
- Status checks of a pull request go by the pipeline of its own branch before
  those of other refs at the same commit.
- An import waits for a source that refuses requests for a while, LFS objects
  included: up to about an hour at a time and twelve hours altogether. Its stage
  says until when. Importing again into the same repository also brings the LFS
  objects that are still missing.
- Saving or deleting a file and applying a suggestion in the web interface start
  two git processes fewer, and no longer get slower as the server uses more
  memory, except for the push that publishes the change.
- **Behaviour change (CI):** a `number` input of a called workflow is a number
  in `if:`, so `if: inputs.count` is false for `0`. A `number` typed into the
  *Run workflow* form is a text, as on GitHub: write `inputs.count > 0`. It is
  passed on as it was typed, to a `string` input too. A step of a called
  workflow whose `if:` reads a `number` input needs a runner of protocol 10.
- A reusable workflow's `number` input takes a dispatch input only if that is
  declared a `number` too; a `string` input is refused, whatever it spells.
- An older `plombir-git-runner` that cannot run an agent's job is handed the
  next job it can run, instead of `426`.
- What an issue or a pull request offers to decide waits while the page reads
  its data again, and one the reader may no longer see leaves the screen.

### Fixed

- A repository transfer, rename or deletion, and the deletion of an account or
  organization, that is cut short by a crash, a lost client or a lost database
  is finished or undone by the next start, and never moves files on a guess.
- A migration that was interrupted, on any database, runs again to its end, and
  refuses a table, column or index of the same name that is something else.
- A NUL character, or a name longer than its column, answers `400` instead of
  `500` on PostgreSQL and MySQL.
- LFS pointers are read as git-lfs reads them. A fork copies only the objects
  its history names, is held to the storage budget by them, and is refused with
  `409` when the source has lost one.
- Removing unused LFS objects no longer races with a commit or a fork that
  needs them: an edit that points at an object being removed answers `409`, and
  a fork appears only once it has all of its objects.
- A job with `always()` or `failure()` may take its matrix from the output of a
  job it needs.
- `always()`, `!cancelled()`, `failure()` and `cancelled()` are accepted in the
  `if:` of a workflow job without `needs`, and answered as on GitHub.
- The startup recovery pass no longer deletes a live repository whose path is
  named by an old, unfinished creation entry.
- A fork refused because its path is occupied no longer removes the directory
  already there; it answers `409`.
- A merge, auto-merge, merge-queue request or HTTP push now runs to completion
  when the client disconnects, so CI, webhooks and notifications are no longer
  lost.
- On SQLite, a webhook that was sent while something else wrote to the database
  no longer goes missing from the list of deliveries.
- `restore-db` checks the backup before it touches the database: a file that is
  damaged, belongs to another program or was written by a newer version is
  refused and nothing changes. The replaced database is kept beside the new one
  as `<database>.before-restore-<time>`, and the restored file is `0600`. A
  restore that was killed halfway is recorded in
  `<database>.restore-in-progress`: no command opens the database until
  `restore-db` is run again and undoes or finishes it, which needs no backup.
  `restore-db` and every command that opens the SQLite database exclude each
  other.
- `backup-db --force` replaces the previous backup only once the new one is
  complete. `backup-db` and `restore-db` exit non-zero when the result could
  not be synced to disk.
- A file that is not UTF-8 (CP1251, KOI8-R) can no longer be destroyed by an
  edit in the browser, through the contents API or MCP `write_file`: the editor
  is off for it and says why, and the server answers `400` to content with
  U+FFFD replacement characters over such a file. The blob API marks these
  files with `lossy: true`.
- On PostgreSQL a CI job's log opens again; every request for it answered 500,
  and an agent run whose job had failed could not finish. An offset past 2^31
  no longer returns the start of the log on SQLite.
- On MySQL mentions, assignments and comments on issues and pull requests
  notify people again, and taking part in a thread subscribes to it.
- A pull request keeps its commits when its branch or fork is deleted,
  force-pushed or merged.
- An interrupted merge is finished or left alone, never made a second time, even
  if the base branch was rewritten meanwhile. If the server cannot learn how it
  ended, the pull request stays `merging` until a person decides.
- A suggestion written on an older diff is refused instead of replacing whatever
  line has that number now.
- A merge-queue pass no longer runs forever when a finished merge cannot be
  recorded in the database.
- Every build of a gem has an address of its own, so deleting or downloading one
  platform's build no longer touches the others.
- A crate with dependencies from crates.io or another registry can be used from
  this registry.
- An import from GitHub brings milestones and keeps merged pull requests merged;
  one from Gitea and Forgejo brings issues, pull requests and labels. An issue or
  pull request is written with everything on it or not at all, an interrupted
  import goes on where it stopped, and imports into one repository take turns.
- A run whose concurrency group is busy waits for its turn instead of being
  dropped; a newer run replaces the one waiting. Groups that differ only in case
  are one group.
- Approving an agent's head also runs the branch's `on: push` workflows, once.
  An agent works from the issue text as saved, and a run cancelled before it was
  queued starts nothing.
- On MySQL branch and package names that differ only in case are different names:
  a push to `Feature` no longer changes the pull request of `feature`.
- A lost answer to a database commit no longer deletes published bytes or puts
  deleted ones back; recovery asks the database first.
- Deleting an attachment can no longer lose its file when the database refuses
  the deletion. Copies left by an interrupted deletion in v0.4.6 are put back or
  removed at start.
- Deleting an account no longer takes repositories of an organization with it.
- An owner leaving an organization, a repository transfer and a change of
  settings no longer deadlock on PostgreSQL and MySQL.
- `list-tombstones` no longer reports empty directories of finished repository
  deletions.
- A pipeline goes on after the server was killed. The log of an interrupted
  attempt is kept, up to 8 MiB in all, and the next attempt does not start while
  containers or processes of the earlier one are still there.
- An external runner reports the end of a job until the server takes it, for up
  to an hour. One that is stopped while it stores the cache or publishes the
  artifact reports the job's result instead of handing the job back, and a late
  upload or result no longer lands in the next attempt.
- A runner that starts after another one was killed stops the processes and the
  containers of its job and deletes its files before it asks for work. A server
  that starts deletes the workspaces a killed server left of finished pipelines.
- A pipeline that waits for its concurrency group is not run again by a second
  server, and a canceled one holds its group until its containers have stopped,
  for five minutes at most on an external runner.
- When a job is canceled or its runner is lost, the step it was stopped in is
  recorded as cancelled with an end time, and the steps after it as skipped.
- A cache key with `$NAME` takes the whole variable name, so `$CI_COMMIT_SHA`
  gives each commit its own cache. Caches saved under such keys miss once.
- `if:`, `key`, `name` and `path` of `actions/cache` and
  `actions/upload-artifact` read `steps.*`, `needs.*` and variables written to
  `$GITHUB_ENV` by the steps before them, and `cache-hit`, `outcome` and
  `conclusion` are set for the built-in actions.
- The outputs of a failed job reach the jobs that need it, and `env.*` in
  `outputs:` sees `$GITHUB_ENV`. A job after a matrix that was skipped because
  of a failure sees that failure.
- An expression in single quotes keeps its value after `<<` in shell arithmetic
  and after the word `case` in a command's arguments.
- A deployment to a protected environment that is the last job of its stage can
  be approved when an external runner runs the pipeline.
- A repository with a very long queue no longer answers its runners with a `500`
  on PostgreSQL. Handing out an agent run's job while the run ends no longer
  deadlocks on PostgreSQL and MySQL.
- The commented CI runner in the compose files starts as written once its id and
  token are set. It runs jobs without an `image:`.
- A merge that loses a race answers `409` instead of `500`, a rebase waits for
  the lock of the base branch like every other merge, and auto-merge tries again
  by itself. A merge whose request was cancelled keeps the pull request locked
  until its last ref is written.
- A merged pull request can no longer be reopened, closed or deleted, and names
  the head that was merged. Its head branch stays while another open pull request
  goes into it.
- One failing merge-queue entry no longer holds up the others; the queue also
  wakes when an entry is cancelled or its pull request is closed.
- A push to a fork's branch sends `pull_request.synchronize` to the webhooks of
  the repository the pull request is in, and auto-merge continues when CI turns
  green on a fork's pull request.
- Editing a file while viewing a tag or a commit no longer creates a branch that
  hides it. An edit git cannot commit is refused with the reason, and deleting a
  file deletes that one only, whatever its name. The commit log follows the order
  of `git log`.
- A request that changes something is carried out to its end when the client
  disconnects: mentions, notifications, webhooks and audit records are no longer
  lost. A push that times out while its refs are written still runs the hooks of
  the branches that moved.
- Publishing the same release twice at once no longer removes the tag of the one
  that won. A release file is listed only once it can be downloaded.
- Files of a release, artifact, cache or package version come back when their
  deletion did not succeed; until it is settled a second one answers `409`. A
  long upload is no longer deleted when a second server starts, and storage that
  is being cleaned up no longer races with a rename or transfer.
- An interrupted LFS upload, registry push or mirror sync no longer blocks the
  next one for minutes or hours. "Sync now" finishes even if the client hangs up.
- A shallow clone goes on pulling after the server repacks, `clone --depth` works
  on very long histories, and `fetch --depth` sends only what is new.
- A push over SSH is answered as soon as its pack has arrived, also when the
  client keeps the channel open (JGit), and one behind a long LFS upload is no
  longer cut off.
- SSH keeps running after a failed `accept()`, such as running out of file
  descriptors. Port scanners no longer fill its log with errors.
- Package registries ask `mvn`, `dotnet`, `cargo` and other clients to sign in,
  so packages of a private repository can be installed. cargo also needs
  `global-credential-providers`; see `docs/api.md`.
- `mvn deploy` and `gradle publish` store module metadata, signatures and SBOMs,
  and a deployed snapshot resolves. `dotnet nuget push` accepts an API key, and
  `dotnet nuget delete` unlists. `gem install`, `gem search` and `gem yank` work.
  `twine upload` accepts a project with an underscore in its name.
- npm packages, crates, charts and Python archives take their metadata from their
  own manifest, and publishing refuses an archive with more than one of its
  own. A Composer package without `version` keeps `require` and `autoload`.
- A Helm or Composer registry with nothing published answers with an empty index
  instead of `404`.
- Container registry tokens have a rate limit of their own
  (`[rate_limit].registry_token_max`), so frequent pulls no longer lock an
  address out of the web login. A token request with several scopes is granted
  all of them the caller may have, and a mount that cannot be made begins an
  ordinary upload.
- One version of a package can no longer be published twice under two old
  spellings of its name, and a new gem under a taken file name is refused.
- An import started again brings the commits of pull requests opened or pushed to
  since the clone. One with a title, label or milestone longer than 255
  characters no longer stops on MySQL, and says what it shortened.
- On MySQL a push to a branch whose name only looks like another's no longer
  moves that branch's pull requests or stops its pipelines; the same goes for
  tags, files, packages, wiki pages and protected branches.
- The consent to merge a pull request, by auto-merge or by the queue, is taken
  back in the same step as its head moves when somebody the consent does not
  extend to pushed the change, a merge under way included. A pull request the
  server caught up with after the push gets its webhook and its CI once.
- A merge queue entry whose base branch is gone fails at once, and the temporary
  `refs/forks` of an operation go away with it.
- A pipeline whose later stage holds only a manual job, or one that waits for an
  approval, runs the stages before it first. It used to wait for that person from
  the start, and its first stage did not run. Such a job can be started or
  approved once the stages before it have finished. A pipeline that is stuck this
  way already moves on when the job is started or approved.
- An upload of an LFS object, a package or an image layer that arrives while its
  repository is renamed is stored where the repository is now. One that arrives
  during a transfer, a deletion or an import waits up to ten seconds and is then
  answered `503`; it was lost or left behind before.
- On MySQL e-mail addresses are compared exactly, as on SQLite and PostgreSQL.
  A sign-in provider
  can be renamed from `Corp` to `corp`, its links moving along; the slug in
  `/auth/sso/<slug>` now has to be written as it is stored, as on SQLite and
  PostgreSQL.
- On MySQL a CI environment, a matrix job, a team in `CODEOWNERS` and the branch
  a push was recorded for are found only under their exact name, as on SQLite and
  PostgreSQL. Before, a job that named `Production` got the secrets of
  `production`, and `@org/Security` meant the team `security`. **Check your
  `CODEOWNERS` and workflows on MySQL:** a team or environment written with other
  capitals than its name is no longer found, and the pipeline is refused.
- A token expiry or milestone due date past January 2038 no longer fails on
  MySQL.
- Every MCP tool call that is carried out leaves an audit row, and the reading
  tools work during maintenance mode. A CI job taken before maintenance mode
  reports its log and result during it.
- If the connection breaks while a key rotation is being committed, the command
  says whether the new key applies. `instance-key-status`, `rotate-instance-key`,
  `revoke-instance-key` and `rotate-encryption-key` take `--host-key`.
- A stopped server leaves its whole SQLite database in the `.db` file, and the
  first write of a new connection waits for another writer. A SQLite address with
  `%20` names one file for the server, backup and restore.
- `BackupTooOld` no longer fires after every restart, and a scheduled backup and
  an audit archive reach the disk before what they replace is deleted.
- Settings pages that fail to load show the error and a retry instead of a form
  with defaults. Rate-limited requests carry `Retry-After` and the JSON error
  envelope.
- `/index.html` no longer opens an empty page, and a WebSocket whose client is
  gone is closed.
- A repository created in an organization during an ownership handover belongs to
  its current owner.
- `${{ env.NAME }}` in a step sees what earlier steps wrote to `$GITHUB_ENV`. A
  whole command written that way is not run by `run: ${{ env.CMD }}`, unlike on
  GitHub; use `eval "$CMD"`.
- An SSH push that waits for its `pre-push` hook, such as a long LFS upload, no
  longer takes a place among the running git operations. One account may have 64
  pushes open at once, the server 256.
- A runner no longer removes the containers of a runner on another machine that
  has the same host name and uses the same Docker daemon.
- A runner reports the end of a canceled or timed-out job in Docker once the
  job's container is gone, so the next pipeline of its concurrency group does not
  start beside it. It tries for up to five minutes.
- A directory (LDAP) account is found by its username in any case on every
  database, also after the directory changed the case of the name. Two accounts
  that already differ only in case stay separate, each reachable by its exact
  username.
- A password chosen through a mailed link is no longer asked to be changed.
- A long import is no longer declared abandoned while it runs.
- An import or a mirror that needs more than two minutes to clone, fetch or push
  goes on for as long as it moves, up to five hours; it is stopped after five
  minutes without progress. `[timeouts].git_cmd_secs` no longer applies to it. A
  mirror under way does not hold up the others, nor a long import another one of
  the same owner. Canceling an import, or stopping the server, ends its git at
  once: a mirror goes on after the next start, an import is shown as interrupted.
- A download that is cut short on the server (a clone, an archive, a file or the
  files of a job) now always breaks the connection, however slowly the client
  reads. It no longer ends like a whole one.
- The archive of a repository with LFS files no longer breaks off at its very end
  when git is still writing the padding of its last block.
- A mirror whose fetch breaks off no longer keeps the unfinished pack on disk;
  what a killed server left goes before the next fetch.
- A mirror, and with it its repository, account or organization, is not deleted
  (`409`) while the git of an earlier sync is still at its clone, also after a
  server that was killed.
- An imported milestone whose due date lies outside the years 1000 to 9999 comes
  without the date, and the import says so.
- Deleting a milestone clears it from its issues and pull requests.
- A wiki page name that no address can open is a `400`, and an import leaves
  such a page out; one that exists can be deleted with `DELETE …/wiki?title=`. A
  page has a `version`: saving over a newer one is a `409`, and the form keeps
  the typed text.
- `git-lfs-authenticate` follows a renamed repository. A wrong size in the first
  batch no longer keeps an object from being uploaded. A batch takes at most
  1000 objects (`413`).
- Changing several settings of a repository in one request changes all of them
  or none. A refused rename used to leave the new description, visibility and
  default branch in place.
- The audit log names every file a deleted release had, and the id of a deleted
  package version.
- A MySQL or MariaDB server that does not let the database user create triggers,
  as MySQL 8 comes, is refused before the first migration with the command to
  run. A new installation used to stop halfway. See "MySQL and MariaDB" in
  `docs/install.md`.
- On MySQL a push finds the open pull requests of its branch by an index; it
  read the whole table of pull requests.
- On MySQL whoever comes second to create an account, organization, team, key,
  release or sign-in provider is told that it is taken, instead of getting a
  server error. Adding members, linking a sign-in and pushing images are begun
  again the same way.
- On MariaDB a change to a row that another request had just changed no longer
  fails with "Record has changed since last read".
- On MariaDB a far expiry of an access token and a far due date of a milestone
  are stored whole, and the audit log and the sign-in log can be filtered by a
  far date.
- A job of an older runner that ended while the server was down no longer stays
  `running` for as long as the runner lives: it ends as `failed` after about ten
  minutes.
- A runner that is removed or stopped while it starts a job is told not to run
  it, and a stopped one no longer comes back as busy. Deleting a repository
  leaves no job with a runner that was deleted with it.
- A Podman daemon that reports no ID is known by `/etc/machine-id`, not by the
  host name alone.
- Playing a manual job, or approving a deployment, whose stage the pipeline has
  not reached is answered `409` instead of starting it ahead of the stages
  before it. The page offers Run and Approve once the pipeline has stopped at
  the job, and says until then what the job waits for.
- The pipeline of a merge made by the built-in runner follows `[ci].actions_*`
  and `[agents].enabled`.
- Packing a CI action stops at `[ci].actions_cache_max_mb` instead of writing it
  all to disk first, and what a killed server left of one is removed at start.
  Two jobs that save one cache key at the same time no longer leave an archive
  that nothing removes.
- Diffs, merges, archives, code search, LFS lock checks, mirrors and repeated
  imports take little memory in a repository with a very large number of files.
  Checking `CODEOWNERS` takes at most ten seconds.
- A server that is killed while git works on a repository keeps others off that
  repository until its git is done.
- A sign-in is recognized when a proxy sends the cookies in several `Cookie`
  headers.
- Buttons, muted text, field borders and keyboard focus meet WCAG AA contrast in
  both themes. Errors are announced to screen readers, and a failed "mark as
  read", star or watch says why.
- Building the image from source no longer downloads a second Rust compiler.
- A JavaScript action in a job container gets the inputs and the state with a
  `-` in their names, such as `node-version` and `go-version`. One that is
  stopped takes with it what it started.
- What an action wrote to `$GITHUB_STATE` reaches its `post` step also when the
  action failed.
- On a rootless Docker daemon a job of steps can unpack an archive with the
  files of another owner, where `actions/setup-node` failed: its container
  starts with `TAR_OPTIONS=--no-same-owner`, unless the image, the job or the
  step sets one.
- A socket in a cached or uploaded directory is left out of the archive. It used
  to fail the save.
- A workspace with directories of any depth, or with some that nobody may write
  to, is deleted after the job.
- A fetch over HTTP or SSH ends with its client: git is stopped at once and its
  place among the git operations is free again.
- An agent run whose job is over ends within fifteen minutes even when the
  server cannot read what the job did, and its token stops working at once. The
  bot used to stay busy.
- A long description no longer changes the name, version, license or
  `Requires-Python` of a PyPI package.
- An account without a password confirms an action through any provider it is
  linked to that is switched on, not only the one it was created through.
- An image push that meets another push of the same content, or a repository in
  use, is told with `Retry-After` when to come back.
- Git's own housekeeping no longer runs on behind a fetch, a merge or a commit.
  A repository stays where it is until the clone of an import into it is over.
- The page waits for a fork, a merge, an applied suggestion and an upload of a
  package as long as they take. It gave up after 30 seconds and reported a
  failure.
- A search for `amp`, `lt`, `gt` or `quot` no longer breaks the characters `&`,
  `<`, `>` and `"` in its results.
- The page of pipelines says when its list could not be loaded.
- A mirror pass that takes longer than six hours is no longer taken over by
  another server. A push mirror pass that has lost its lease ends without
  pushing.
- Files that a killed git left unfinished in a repository are removed after a
  day. Unreachable objects are still kept.
- Archives of CI artifacts that a killed job never published are removed at the
  next start once they are 12 hours old. `package check` no longer copies
  stored packages to `/tmp`.
- The unnamed volumes of a job's service and step containers are removed with
  them. Those left by earlier versions stay until `docker volume prune`.
- A git address with a line break, a tab or another control character in it is
  refused.
- A pipeline on external runners ends though no runner asks for work again: the
  server settles held jobs and waiting matrices once a minute, and a job it
  cannot settle for 15 minutes fails with the reason in its log.
- An auto-merge whose attempt ended in an error of the server is tried again
  about every ten minutes; a refused one is tried again when the pull request
  changes, and once a day.
- PostgreSQL: a file with more different words than a `tsvector` holds is left
  out of the code index alone; the rest of the repository is indexed.
- A login with a password is refused if the password or the sessions of the
  account changed after the password was checked, in the browser, over SSH and
  at the registries.
- A damaged signing key is left out with a warning, and the other registered
  keys count. All GPG keys are imported in one run of gpg.
- The merge queue no longer waits for an approval in a merge group that has
  already failed: the entry fails and the next pull request is taken. A waiting
  job of such a group can no longer be approved or started and answers `409`.
- When the server stops in the middle of a queued merge, the next pass of the
  merge queue finishes or repeats the merge instead of failing the entry after
  half an hour. A merge that another server is making is left alone. A merge that
  lost its base branch is repeated at most five times in one pass.
- Time in which the server could not reach its database no longer counts as the
  silence of a runner, so running jobs outlive the outage.
- An LFS object or an image layer that takes longer than fifteen minutes to store
  keeps its lease, and an upload that failed after losing it no longer deletes
  bytes that another upload relies on.
- Cleaning up unused LFS objects, and collecting the unused layers of a
  container registry, no longer deletes what another server is storing or
  pointing a branch at in that moment. Both now remove files only while nobody
  else is at work in the repository, and leave the rest for later. An upload or
  a push that meets a clean-up waits for it, and is told to try again if that
  takes longer than 30 seconds.
- A push, an edit or a merge is refused with "try again" when the server could
  not lock the repository's objects, instead of going on without the lock. A new
  branch, tag or release no longer starts from a commit whose branch was deleted
  while the request waited. A mirror whose refs could not be published asks for
  their LFS objects again.
- A container image layer that was just recorded or pushed again is no longer
  collected as unused, also when the clocks of two servers differ.
- A push no longer refuses a workflow that hands a `workflow_dispatch` input on
  to a reusable workflow: a `string` gets an empty text, and for a `number` or a
  `boolean` only that call fails, with the reason in its log.
- Two pushes to a pull request in quick succession can no longer leave its
  newest commit without the ref that protects it from git's garbage collection,
  and a late update no longer moves the pull request back to an older commit.
- Canceling a job with `services:` no longer writes a warning about containers
  that are already being removed, and the job's network no longer stays behind.
- The sign-in, registration and password reset cards stand in the middle of the
  page.
- "Join merge queue", "Request review", "Run pipeline", "Delete pull request"
  and other buttons that showed as plain gray boxes look like the rest.
- The "+" that starts a remark on a line of a diff shows on a touch screen and
  when the keyboard brings focus to it.
- The branches of a new pull request stay inside its form on a narrow screen.
- A pull request with one changed file says "Files changed: 1", not "1 files".
- The container registry says what failed on the server (storage, database, a
  lock) without showing paths or database messages, and an upload or a merge
  whose lock cannot be taken is asked to try again (`503`) instead of being told
  the server is broken.
- The container registry answers `400 DIGEST_INVALID` to a manifest that names a
  blob by a malformed digest, and every `503` it sends says when to come back.
- Actions: an input a run was not given, a variable nobody set or a matrix key a
  variant does not have no longer refuses the whole workflow. A job with an
  empty `name` or `environment` does without it; one with an empty `runs-on`,
  `container.image`, `continue-on-error` or artifact name fails alone, with the
  reason in its log, and no longer waits for a runner.
- Actions: `container: node:20` and a service written as its image alone,
  `cache: redis:7`, are read as the mapping with that `image`. A service whose
  image comes out empty is not started, and the job runs without it.
- Actions: `with:` of a reusable workflow accepts `${{ github.event.inputs.NAME
  }}`.
- Actions: a job whose matrix waits for another job of a refused call fails with
  the reason of the call instead of being skipped.
- A comment, README or release note can no longer freeze or break the page it is
  shown on: text that cannot be rendered is shown as typed. The boxes of a task
  list have names for screen readers, tables, quotes and code are styled
  wherever Markdown is shown, and wiki heading anchors no longer touch the rest
  of the text.
- A link to a heading of a wiki page works when the page opens, headings that
  read the same and headings in Russian can be linked to, and the table of
  contents no longer lists comments from code blocks.
- Release notes, milestone descriptions and board card notes are shown as
  Markdown, release notes are no longer cut after 200 characters, and task lists
  show their checkboxes. A single line break in them is now a space, as in a
  pull request.
- A job or a step that runs out of time keeps what it had printed, with the
  reason at the end of the log. A canceled job of steps keeps its log as well,
  and so does a matrix variant canceled by `fail-fast`.
- A job that prints many short lines at once no longer loses its live log.
- Choosing a step that is running, or was canceled, shows what it has printed so
  far, without the output of later steps, and the log stays where it is read.
- A stopping server removes the services of a job that runs on the host, and
  waits for a Docker that does not answer once, for three seconds at most.
- An interrupted job goes back to the queue only once its containers are gone;
  its log says what it waits for.
- Deleting a job's directory no longer gives up when names in it keep being
  exchanged, and no longer deletes what is mounted in it. Everything around the
  mount point goes, and the log names the place.
- Actions: `matrix.db` and `secrets.MATRIX_DB` are two values in a job that
  names both, and so are an input and a secret called `INPUT_…`: steps,
  services, caches and called workflows read each where the workflow names it. A
  service credential written empty in the file is refused even if the other one
  is a variable nobody set.
- Actions: a runner before protocol 10 gets the job's `outputs:` that read
  `env.*` with the values of the matrix, the inputs and the run in them, not
  `${NAME}`. A new CI secret cannot have a name that starts with
  `PLOMBIR_GIT_GIVEN_` or `PLOMBIR_GIT_WRITTEN_`.
- Git is stopped as soon as the client of an archive or a workspace download is
  gone.
- When a cache or an artifact names a directory twice, the later permissions
  hold.
- The page of an issue or a pull request stays in place while it reads its data
  again after an action: the focus, the scroll position and what is being typed
  are kept.
- A link to a heading of a wiki page, and the table of contents beside it, move
  the keyboard focus there too, as does a link to a comment. Headings that mix
  scripts keep all their letters in the link; links made before still work. The
  navigation no longer covers the target, nor the sidebar the wiki text on a
  narrow screen.
- The timeline of a pull request names every event in the reader's language.
- The cards of signing in, registering and resetting a password fit a narrow
  screen, and so do the branch lists of a new pull request. Disabled buttons
  look disabled everywhere.
- The button that comments on a line of a diff names the line and the file to a
  screen reader, and is larger on a touch screen.
- A file that ends with a line break is no longer counted one line too long, and
  code is shown in the same fonts on every page.

## [0.4.6] - 2026-12-25

Security updates of dependencies, imports that are private by default, and
commits that a closed pull request no longer loses. An issue can be assigned to
a coding agent that runs on the instance's own runner; this is off by default.
Seven migrations run on the first start, so a rollback is a restore from
backup; see the [v0.4.6 notes](docs/releases/v0.4.6.md).

### Added

- An agent run's container reaches only an allowlist: it runs alone on an
  internal Docker network without IPv6, outside DNS or an address of the host
  (the bridge has none, `com.docker.network.bridge.inhibit_ipv4`), and its one
  way out is an egress proxy beside it that connects to the instance, the
  model API of the preset, the package registries (npm, PyPI, crates.io, the
  Go proxy) and the hosts the profile adds (`egress_allow`, *Network* on the
  profile). The proxy resolves names itself, refuses unlisted addresses and
  holds a request to the name it was admitted for (the `Host` it forwards, the
  SNI of a tunnel's TLS handshake, which may not be encrypted); a proxy that
  does not start fails the run before the agent starts, one that stops fails
  it with the reason. Both runners do this; the proxy runs from the instance's
  own image at the server's version (`[agents] egress_proxy_image` names a
  mirror, `plombir-git-runner egress-proxy` is the program). Runner protocol
  7: an older external runner is not handed agent runs.
- MCP tool `list_issue_comments` pages an issue's comments, oldest first;
  `GET …/issues/{number}/comments` takes an optional `page` / `per_page`. An
  agent run's token sees only the comments of people with write access, and a
  short page is the last one.

- Mentioning the bot in a review or a line comment on its own open pull
  request starts its next round on that branch: the run's token writes that
  one branch, its task holds the review comments the bot has not worked on yet
  (with file, line and comment id, by people with write access), and it opens
  no new pull request. A mention by someone without write access, by a bot, in
  a closed pull request or in one the bot did not open starts nothing; a
  mention while the bot already works on the pull request is read in its next
  round, and the bot says so. Only a round that succeeded moves the cursor of
  what it has read (`agent_runs.review_cursor`), and the profile's limit of
  rounds per pull request is said on the pull request when it is reached.
- The bot says on the issue when it starts, with a link to its live log; the
  issue page lists the issue's agent runs — status, log, the pull request it
  opened or why it failed — with *Cancel run* for the person who asked for it,
  the bot's owner and repository admins (`GET …/issues/{number}/agent-runs`,
  `POST …/agent-runs/{id}/cancel`). **Settings → Agents → Runs** lists every
  run of a bot to its owner, with its duration (`GET
  /users/bots/{bot}/agent-runs`). A round on a pull request answers on the
  pull request.
- `docs/agents.md` has *Assign an issue to your agent*: what the instance
  needs, the presets and the CLI versions their flags were checked against,
  the limits, and what the agent can and cannot do.

- With `[agents] enabled = true`, assigning an issue to a bot whose agent
  profile lists the repository queues an `agent_run` pipeline built from the
  profile. Only a person with write access starts one, the bot must be a
  writer and the instance must run CI in Docker or on external runners; any
  refusal is a comment from the bot and an `agent.run_refused` audit row. The
  run's job is handed none of the repository's CI secrets, and its pipeline
  cannot be retried.
- An agent run is written in the same transaction as the assignment that
  starts it, together with the bot's run for the day: two assignments at once
  start one run, the day's last run is taken once, and a server that stops
  between the assignment and the queue queues the run when it comes back.
  Unassigning the issue, switching the bot's profile off or taking the
  repository off the profile cancels a live run and deletes its token.
  `[agents] max_runs_per_day` and `max_timeout_secs` cap every profile.
- The server writes an agent run's task when the issue is assigned and keeps
  it on the run: a fixed instruction, the issue's title and body, and only
  the comments of people with write access — none by bots, none imported.
  Invisible and bidirectional-control characters and HTML comments are taken
  out, and a task past 32 768 characters is cut with a note. A run's token
  reading `list_reviews` or `list_review_comments` over MCP sees only the
  reviews of people with write access; every other reader sees all of them.
  The issue page warns before an issue whose author cannot write is assigned
  to a bot.
- An agent run's job is handed, in its environment only and masked in its
  log, the bot's model key (as `PLOMBIR_MODEL_KEY`, and `ANTHROPIC_API_KEY`
  or `CODEX_API_KEY` / `OPENAI_API_KEY` for a preset) and `PLOMBIR_AGENT_TOKEN`,
  a token minted for its attempt when the job is handed out, together with
  `PLOMBIR_SERVER_URL`, `PLOMBIR_MCP_URL`, `PLOMBIR_REPO_URL`,
  `PLOMBIR_COMMIT_SHA` and `PLOMBIR_TASK`. An external runner's token is
  written in the transaction of the claim that wins. A job of an ended or
  replaced attempt is settled failed instead of handed out, the embedded
  runner never runs one without Docker, and an instance without
  `[server] external_url` refuses the assignment.
- An agent run's job starts with a prologue the server writes: it clones the
  repository with the run's token in an `http.extraHeader` (never in the URL
  or a file), checks out the commit the run recorded, and writes the task and
  an MCP configuration outside the runner's workspace. The `claude_code`
  preset runs `claude -p --bare --dangerously-skip-permissions --mcp-config
  … --strict-mcp-config` (checked on Claude Code 2.1.332), the `codex` preset
  `codex exec --dangerously-bypass-approvals-and-sandbox` with the server's
  MCP endpoint (codex-cli 0.172.0), both in `node:22-bookworm` unless the
  profile names an image. When the pipeline settles the run ends once: a
  first run succeeds only with the pull request it opened, an iteration with
  a commit on its branch; anything else fails with the end of the log in the
  bot's comment. Recovery ends a run whose pipeline was cancelled elsewhere.

### Changed

- An import creates a private repository unless told otherwise. It used to
  create a public one, whatever the source was, and said so nowhere. The form
  has a *Private repository* box, ticked by default; `POST /api/v1/imports`
  takes `is_private` (`true` when left out) and `plombir-git import` takes
  `--public`. A script that relied on a public target has to ask for it. An
  import into an existing repository leaves its visibility alone.
  **Repositories imported earlier stay public: check theirs under
  *Settings*.**

### Fixed

- Commits that no branch or tag holds are kept. The daily `git gc` deleted
  them after two weeks, and the head of a pull request that was closed,
  squash-merged, rebase-merged or force-pushed is one of them: *Files changed*
  then answered `409`, and the work of a pull request closed without merging
  was gone. The same expiry applied to the collection `git fetch` and
  `git commit` start on their own. What was already deleted does not come
  back. A repository's directory now grows with what is force-pushed to it.
- A job's live log showed nothing until its output outgrew the longest masked
  form of its secrets — about a kilobyte with a CI job token among them — so
  an agent run that printed little showed an empty log until it ended. The
  stream now holds back only a tail that could still become a secret, and
  sends everything before it within a second.
- A pull request whose head an agent run wrote waited for a person to approve
  CI on its head, but the page offered *Approve CI for this commit* only on a
  fork's pull request. `GET …/pulls/{number}` now says `agent_written`, and the
  page offers the approval for it.

- Saving a bot's agent profile no longer fails with a server error when
  another write lands at the same moment on SQLite.

- Stop showing merge requests imported from GitLab before 0.4.4 as fork pull
  requests from an unrelated or missing repository: a migration clears the
  GitLab project id the importer stored as their head repository. A fork pull
  request whose fork was deleted keeps its head; rows the migration cannot
  attribute are counted in the server log and left alone.
- Make the database refuse a review or a review comment on a pull request
  that does not exist, and delete them with their pull request. The migration
  removes the ones already pointing at nothing, says how many in the server
  log, and detaches attachments uploaded into them instead of deleting them.

### Security

- `POST /api/v1/repos` and `PATCH /api/v1/repos/{owner}/{name}` accept
  `private`, the name GitHub and Gitea give the field, as `is_private`. It was
  dropped as unknown, so a client written for those APIs got a public
  repository and a `201`. A body with both names is a `400`.
- The `method` label of `http_requests_total` is one of the methods the server
  answers or `other`; it used to be whatever the client sent.
- Update `serde_json` to 1.0.157 (RUSTSEC-2026-0649, -0650, -0659), `lettre`
  to 0.11.26 (RUSTSEC-2026-0665 to -0669) and `p521` to 0.14.1
  (RUSTSEC-2026-0662). Upgrading is recommended for every instance with
  accounts you do not control.
- Update `gix` to 0.90 (GHSA-q54r-jf2p-rfr2). The server was not exposed: it
  opens only repositories whose configuration it writes itself.
- An agent run's job is handed no `CI_JOB_TOKEN` and no `CI_OIDC_TOKEN_URL`,
  and a job token that names such a job is refused: it would speak for the
  pipeline's ref, a workload identity for `main` among it. The run's own
  token is its only credential.
- An agent run's token cannot move or delete the branch of an open pull
  request that is not its run's own, by `git push` or through the API: every
  first run of a bot writes under the same `agent/<bot>/` prefix, and a later
  run could rewrite or delete the branch of a pull request an earlier one
  opened. The refusal is journalled as `agent.scope_denied` with the reason
  `pull_request_head`.
- `POST …/pulls/{number}/ci-approval` takes an optional body
  `{"head_sha": "<sha>"}`, the head the approver reviewed: when the pull
  request's head is no longer that commit the answer is `409` and nothing is
  approved. The web page sends the head it showed, so a push that lands while
  a person reads the diff is not approved in its place. A request without a
  body approves the current head as before.
- An agent run reads issue, pull request, comment and review text without the
  Markdown the page does not show: a link definition (a link that uses one is
  written inline), a `<template>` with its content, an HTML processing
  instruction, declaration or CDATA section, and the attributes of raw HTML
  other than `href`, `src`, `title` and `alt`. Code spans and code blocks are
  kept as written. The text is parsed with `pulldown-cmark` (new dependency,
  parser only).
- A person's push onto a branch under an agent run's write prefix starts no
  `push` pipeline: the branch carries the agent's workflow files, and its CI
  runs through the pull request and a person's approval of the head.
- An agent run's token reads the title and body of an issue or pull request
  only when it is the run's own or a person with write access wrote it
  (`get_issue`, `get_pr`, `ai_list_issues`, `ai_list_prs`); anybody else's
  comes back as a marker, and every comment, review and line comment it reads
  is sanitised like its task. Global `search` is no longer among a run's tools.

## [0.4.5] - 2026-11-28

Security notices from one source can no longer crowd out another's, the web
app moves to SvelteKit 3, and runners are easier to connect. One migration runs
on the first start, so a rollback is a restore from backup; see the
[v0.4.5 notes](docs/releases/v0.4.5.md).

### Added

- Add a copy button beside the repository name and beside each commit hash in
  the commit list. It confirms the copy in place with a tick and a short
  "Copied" bubble.
- Show a new runner's numeric id beside its token on `/admin/runners`, with
  the two `runner.toml` lines (`runner_id`, `token`) ready to copy, and add an
  ID column to the runner table. The id was only visible through
  `GET /api/v1/admin/runners`.

### Changed

- Move the web app to SvelteKit 3 (`@sveltejs/kit` 3.4, adapter-static 4,
  Svelte 5.59, Vite 8).
- Give the Code button of the repository header the size of Star, Watch and
  Fork beside it.

### Security

- Keep the enqueue bounds of security notices per source, the signed-in
  account whose action caused the notice. An owner of any organization could
  add and remove an account in a loop, fill that account's budget of
  organization access notices and make a genuine notice from another
  organization be dropped (S10 residual of 0.4.3). Each source now has its own
  budgets of 5 rows per kind and 50 per event; all sources together meet a
  ceiling of 200 rows of one event per recipient. A row dropped at a bound is
  reported: the next security notice to the account says how many notices
  were not sent. Migration `m20261126_000001_notification_delivery_source`
  adds the column `notification_deliveries.source_actor_id`.
- RUSTSEC-2026-0459 (bundled SQLite) and RUSTSEC-2026-0543 (chrono
  unmaintained) stay accepted: the fixed SQLite needs SQLx 0.9 and SeaORM 2,
  planned for 0.4.6.
- Update curve25519-dalek 5 to 5.1.0 for RUSTSEC-2026-0620 (AVX-512 backend)
  on the SSH side, and accept the advisory for the 4.1.3 that jsonwebtoken
  still uses: version 4 selects that backend only on a nightly compiler, and
  releases build on stable.

## [0.4.4] - 2026-11-24

The repository home page now works the way GitHub's does. See the
[v0.4.4 notes](docs/releases/v0.4.4.md); nothing changes on upgrade.

### Added

- Show the last commit of every file and directory in the listing, with its
  message and age, and the newest commit with the commit count above the list.
  Inside a directory the history link opens the history of that directory:
  the commits page takes `?path=`.
- Add an About column at the repository root: the description, stars, forks,
  the latest release and a language bar.
- Add "Go to file" on the repository and file pages: it finds a file by any
  part of its path, `t` focuses it, and its last choice searches the code. It
  replaces the separate code search box.
- Let the branch picker filter by name and list tags as well as branches; the
  toolbar counts both.
- Add an outline of the README headings.
- Add `GET /repos/{owner}/{name}/tree/commits`, `.../commit-count`,
  `.../languages` and `.../files` for the above; see
  [the API notes](docs/api.md#repository-overview-044).

### Changed

- List directories and submodules before files, each alphabetically without
  regard to case, instead of in Git's byte order.
- Draw the Code button with GitHub's `<>` icon and a single caret, and New file
  as an ordinary button whose plus is visible in the light theme; drop the
  repository name link at the right of the toolbar. Inside a directory every
  step of the path is a link, also on the file page.
- Draw folder, file and submodule icons in the theme colours.

### Fixed

- Keep rendered Markdown within its column: a wide image or table gave the
  README a horizontal scrollbar, and the README was a scroll box of its own.

### Security

- Update lettre to 0.11.24 for RUSTSEC-2026-0560 to RUSTSEC-2026-0565 (SMTP
  command and STARTTLS reply injection, mail for a quoted local part sent to a
  different address, unbounded reply buffering, two panics) and url to 2.5.9
  for RUSTSEC-2026-0592 (stack overflow on nested `blob:` URLs).

## [0.4.3] - 2026-11-15

Read the [v0.4.3 upgrade notes](docs/releases/v0.4.3.md) before deploying: the
instance signing key changes on the first start when it was derived from
`jwt_secret`, and the two new migrations make a rollback a restore from backup.

### Security

- Record only the origin (`scheme://host[:port]`, without userinfo) and the
  id of a webhook in the audit log, plus `url_changed` and the previous origin
  when an update moves it. The full URL was recorded, and its path or query can
  be the receiver's bearer secret; administrators could read it in the audit
  log without sudo, and it outlived the hook. Rows written before this release
  still contain full URLs and are not rewritten; find them with
  `SELECT id, action, created_at FROM audit_log WHERE details LIKE '%"webhook_url"%'`
  and decide whether to redact them or rotate the receivers' secrets.

- Tell every administrator when an administrator account is created through
  `POST /admin/users` or `plombir-git create-admin`, or when `create-admin`
  promotes an existing account. Only changes of an existing account's flag
  were announced; the CLI promotion now commits together with its notice.

- Generate the instance signing key (release attestations, CI OIDC tokens and
  the JWKS) at random instead of adopting a key derived from `jwt_secret`.
  An instance upgraded with a derived key retires it on its first start: its
  attestations keep verifying on the server, it leaves the JWKS after 10
  minutes, and a random key signs from then on. Relying parties that pinned the
  old public key instead of reading the JWKS URL must update it.
- Keep every instance signing key as a public half. `rotate-instance-key` now
  takes `--reason routine` (old key retired, still verifying) or
  `--reason compromised` (old key revoked: removed from the JWKS at once and
  its attestations reported as `revoked`); `revoke-instance-key` and
  `instance-key-status` are new. A running server switches keys within 30
  seconds instead of signing with the old key until restart. Retired and
  revoked keys no longer keep their private seed in the database. The JWKS is
  served with `Cache-Control: public, max-age=300`.
- Keep pending notifications, including the warning to a previous
  destination, while an account deletion is in progress, and deliver them if
  the deletion fails and is rolled back. They were cancelled when the deletion
  began, so a deletion made to fail erased them while the account lived on.
- Deliver security notifications ahead of activity. Queued notifications have
  a class: the account's own credentials and factors first, then security of
  shared resources, then activity. One recipient takes at most five rows of a
  delivery page in the security classes, the other classes keep a share of
  every page, the dispatcher no longer pauses five seconds after each page,
  and folding a thread cancels the queued rows of its earlier versions.
  Security notifications are also bounded per recipient when queued — five of
  one kind, fifty of one event — keeping the oldest, so a flood can neither
  grow the queue without limit nor push out a warning already waiting.
  Previously one account producing activity faster than about ten rows a
  second delayed every user's security notifications and could make them
  expire. See docs/notifications.md for the order and the remaining limits.
- `POST …/attestation/verify` reports the new status `revoked` for a signature
  under a revoked key, and the fields `key_status` and `key_origin` for the key
  that signed. A retired key verifies on the server only; re-sign an asset that
  needs external verification.
- Stop counting an approval of a protected environment once its approver can
  no longer read the repository: removed as a collaborator of a private
  repository, or outside a repository that became private. Such a vote still
  counted while the approver stayed on the allow-list, and could complete the
  threshold that releases the deployment.
- Record `PATCH /admin/settings` in the audit log (`admin.update_settings`,
  with the values before and after) and notify every administrator when
  maintenance mode or the banner changes; the notice does not include the
  banner text. An administrator, or anyone holding an administrator's token,
  could switch maintenance mode or show a banner to every user without a trace.
- Let credentials be revoked while maintenance mode is on: personal and bot
  tokens, SSH and deploy keys, and signing out everywhere. Maintenance mode
  refused these requests, so a leaked token kept working until it ended.
- Refuse with `409` a change that would leave the instance without an active
  administrator: demoting or deactivating the last one through
  `PATCH /admin/users/{id}`, or deleting their account — also when two such
  changes race. The way back from no usable administrator remains
  `plombir-git create-admin` on the host.

### Fixed

- SSH pushes carrying Git LFS objects no longer fail when the upload outlasts
  `[timeouts].git_idle_secs` (30 s by default). The client runs its `pre-push`
  hook — where Git LFS uploads — with the push channel open and silent, and
  the idle watchdog killed the push after its objects had already landed. That
  wait now has its own `git_stream_secs` budget, and the transfer after it
  gets a fresh one. With `git_stream_secs = 0` the wait is still bounded, at
  300 s; only the transfer is unbounded.

## [0.4.2] - 2026-11-11

Read the [v0.4.2 upgrade notes](docs/releases/v0.4.2.md) before deploying,
especially if an earlier encryption-key rotation skipped push-mirror credentials.

### Security

- Revoke existing sessions and pending account-email changes when deactivating
  an account, so reactivation cannot revive them. Permanent credentials remain
  suspended during deactivation and can be used again after reactivation.
- Validate organization visibility before applying any PATCH fields. Historical
  invalid values are member-only and reported in startup warnings for correction.
- Hide draft releases, notes, assets and attestations from readers without
  repository write access. Filter drafts before counting or paginating releases,
  and send `private, no-store` on all release reads, including published public
  downloads; proxies no longer cache those responses heuristically. A CI job token alone does
  not grant draft access; workflows need an authorized writer credential.
- Reserve LDAP usernames when creating organizations and bots, including
  directory members who have not signed in yet. These operations now fail
  closed with `502` when a configured directory cannot answer the reservation check.
- Git HTTP fetch and push revalidate credentials, account standing, repository identity and access after request-body staging. Push reloads branch/tag, mirror and token policy before Git starts; a slow upload cannot preserve authority revoked during its reception. In-flight Git work after this second check may still finish.

- Repository permission checks no longer cache positive decisions: collaborator, organization and team revocation is observed by subsequent checks across database pools and server processes. Repeated refusals are cached for at most five seconds; newly granted access may wait that long when granted through another pool. Authorized requests perform fresh grant queries.

- Require PR authors to retain write access to private fork sources. Revocation,
  a downgrade to reader, or deactivation freezes updates and blocks CI and
  merging. Previously fetched diffs remain readable while their objects are
  retained; unavailable snapshots return `409 head_source_unavailable`.
- Apply session revocation, account standing and identity-conflict checks to
  every supported Authorization credential format, including Cargo's raw form.
- Preserve second-factor failure counters when only a password is verified;
  successful reauthentication clears them only while the account, credentials
  and lockout state still match the completed proof.
- Cancel pending account-email changes atomically on password changes,
  password resets and operator factor resets. Redeem an address-change link in
  the same transaction as the address write, and reject stale issuance proof.
- Revoke password-reset links on address changes, including requests already
  in flight for the previous address. Keep the uniform forgot-password response.
- Reset sessions, MFA material, passkeys and pending address changes atomically;
  an in-flight passkey login or step-up cannot survive the reset by finishing
  against the account's new session generation.
- Require explicit approval of the current fork head before merge-group CI or
  a queued merge. Recheck the approver's active human account and write access
  on every queue pass, including reuse of an already successful pipeline.
- Apply the same current-head approval check to automatic fork merges. Failed
  enable requests clear matching authority; background recovery respects
  cancellation instead of restoring auto-merge without an authorizing actor.
- Include push-mirror credentials in encryption-key verification and rotation.
  Check ciphertext fields independently of sealing helpers so a reused helper
  cannot silently leave a column outside the rotation registry.
  If you ran `rotate-encryption-key` on 0.4.1 or earlier and use push mirrors,
  follow the [recovery procedure](docs/install.md#secrets-and-rotation) with the
  original and current keys before discarding the original key.

## [0.4.1] - 2026-11-08

Read the [v0.4.1 upgrade notes](docs/releases/v0.4.1.md) for the changed
authentication requirements and manual verification checklist.

### Security

- Require current-factor fresh proof for repository/org access and security administration; PATs can no longer bypass those interactive gates. The ten-minute proof window remains in force.
- Deliver access/configuration security notices durably to owners and affected accounts through their selected email/Telegram channels, without exposing another actor's device or network address.
- Remove organization team grants atomically on departure; re-invitation cannot silently restore old administrator privileges, and non-members cannot receive dormant team grants.

- Hidden and missing repositories now return the same REST/API 404. Repository
  pages show a full-page 404 without repository controls or clone links, and
  their HTML responses are private and not cached. Token confinement and SSH
  key refusals also conceal repository existence. Git/LFS retain the same
  credential challenge for both hidden and missing names before authentication.

### Fixed

- First sign-in with an administrator-set password shows the required password
  change step without a misleading "Login failed" banner.

## [0.4.0] - 2026-11-07

Read the [v0.4.0 upgrade notes](docs/releases/v0.4.0.md) before deploying.

### Added

- Russian interface localization, remembered browser sessions with bounded
  activity renewal, and optional bot agent profiles with encrypted model keys.
- Configurable advertised SSH clone port for instances behind a port-mapping proxy.

- Personal Telegram and email channels for 36 activity/security events, saved
  English/Russian/Simplified Chinese delivery language and per-event test sends.
  Telegram credentials are encrypted and included in normal key-check/rekey.
- New-device alerts after completed authentication, and alerts for credential,
  MFA and account security changes. The first login of every browser/account
  after upgrade alerts; existing sessions are not used to seed trusted browsers.

### Changed

- Connecting Telegram starts with the saved email event selection; replacing
  an existing token preserves custom choices. Activity and security blocks
  offer Select all / Deselect all for each channel, with fresh authentication
  required for disabling delivery.
- Telegram changes and every reduction of notification delivery require fresh
  current-factor authentication. Confirmed previous destinations receive a
  minimal warning after a successful protected change.
- Notification delivery uses a durable queue with bounded retries. Old pending
  email rows without a captured destination remain in-app but are not mailed
  after upgrade. Personal notification settings now require a login session,
  including the legacy email-only API. See [notification rollout and operator
  requirements](docs/notifications.md).

### Fixed

- MFA changes and sensitive account actions require fresh proof of the current
  factor; password-only sudo issued before enrolment cannot mint credentials.
  Enrolment atomically promotes the exact verified pending secret.
- Mixed-account cookie/session credentials are refused before mutations;
  browser recovery does not replay the action. Logout no longer treats an
  intermediary's HTML 401 as confirmation that the session ended.
- MFA status is independent of backup-code history. Security setup uses dialogs,
  and token forms have compact copy controls with clear success/error feedback.
- Repository tabs overflow into an accessible menu; search and branch controls,
  translated labels, warning colors and mobile settings layouts are consistent.
- SQLite restore tolerates an already removed sidecar. CI and release images,
  workflows and dependencies include the updates merged since v0.3.0.

## [0.3.0] - 2026-10-23

This release changes how Actions workflows run, and a v0.2.0
`plombir-git-runner` no longer takes Actions jobs. Read the
[v0.3.0 release notes](docs/releases/v0.3.0.md) before upgrading: they list
what to check first, the database migrations, and which workflows start
running.

### Added

- `GET /repos/{owner}/{name}/actions/runners` lists a repository's runners to
  its administrators, GitHub's shape: `status` (`online` / `offline`), `busy`,
  `labels` and `last_seen_at`. A monitor can now tell a runner that is up but
  no longer polling from one that works, without the instance
  administrator's keys that `/admin/runners` needs.

- The commit that applies review suggestions ends with a `Co-authored-by:`
  trailer for every other person whose suggestion it carries, as GitHub
  writes it. It used to name only whoever pressed Apply, so the reviewer's
  lines landed — and later squashed into the base branch — under someone
  else's name.

- A squash merge credits everyone else who wrote one of the commits it
  replaces: its message ends with one `Co-authored-by:` trailer per person,
  told apart by email, as GitHub and GitLab write them. The squash names the
  pull request's author; before, the other authors' work landed in the base
  branch under that one name. A co-author a squashed commit already credited
  is carried over, and one the description already names is not repeated.

- An import names, in its receipt, each template of a menu it cannot offer:
  GitHub's `PULL_REQUEST_TEMPLATE/` directories and the files of GitLab's
  `.gitlab/merge_request_templates/` other than `Default.md`. A repository
  whose only pull-request templates were a menu used to start every pull
  request empty, and neither the receipt nor the Imports page said why.

- CI of a repository brought over from Forgejo runs as it is: workflows in
  `.forgejo/workflows` are read, first of the three directories in Forgejo's
  order (`.forgejo/workflows`, `.gitea/workflows`, `.github/workflows`), never
  merged with the others.

- `.gitea/CODEOWNERS` and `.forgejo/CODEOWNERS` are read in Gitea's dialect:
  regular expressions anchored at both ends, every matching rule adding its
  owners, `!` as negation. A pattern that does not compile here — Gitea's
  lookaround, or a glob such as `*.rs` — is logged by its line instead of
  silently requesting nobody.

- The **Imports** page shows each finished import's receipt: what the source
  had beside what came over, by name where something is missing, the CI that
  will not run here (`.gitlab-ci.yml`), and the checklist of what no import
  brings. `GET /api/v1/imports` carries the `receipt` block too.

- Importing from Gitea or Forgejo brings what importing from GitHub does —
  labels, milestones, issues with their comments, pull requests with their
  reviews and head commits, releases and the wiki — instead of the repository
  alone. Their `/api/v1` answers GitHub's calls, read with Gitea's spelling
  (`limit`, `Authorization: token`, its review states, the `null` it sends for
  an empty list) and from a server installed under a path prefix. Bylines name
  the server (`gitea:<host>`), so no sign-in re-attributes them. Proven on
  every Regression run against a live Gitea 1.27.3 and Forgejo 15.0.10 (and
  once by hand against Gitea 1.22.6) by `import_gitea_live_tests`, which `scripts/gitea-import-live.sh up` starts
  and fills.

- A person who signs in with GitHub or GitLab can take back what that account
  wrote before an import brought it here: **Settings → Security → Imported
  history** lists, per repository they can read, the issues, comments, pull
  requests, reviews and releases written by the github.com / gitlab.com account
  their sign-in vouches for, and moves a repository's worth to their account
  only after they confirm it (`GET /users/me/imported-authorship`,
  `POST /users/me/imported-authorship/claim`, audit action
  `import.authorship_claimed`). Accounts are matched by the source's numeric
  id, never by login, and only for imports from github.com and gitlab.com; the
  byline stays, and an imported review still authorizes nothing.

- What an import from GitHub or GitLab brings — issues, their comments, pull
  and merge requests, their reviews and conversation, releases — names who
  wrote it on the source: `original_author` (the login), `original_author_id`
  (the source's account id) and `original_service` (`github` / `gitlab`) on
  each row, `original_author` on pull request timeline events, and an
  "originally by @alice" badge in the issue and pull request views. The rows
  still belong to the account that ran the import; a login is never matched to
  a local account.

- A repository brought over from GitHub runs its `.github/workflows/*.yml` as
  it is: the workflows are read from there when the commit has no
  `.gitea/workflows`, the order Gitea uses. The two directories are never
  merged, and `uses: ./.github/workflows/<file>` resolves in a repository read
  from `.github/workflows`. Before, such a repository got no pipeline and no
  message saying why.
- `GET /repos/{owner}/{name}/compare` takes a tag or a commit id (full or
  abbreviated) on either side, besides a branch. A branch of the same name
  still wins; a fork head is still a branch.
- Review comment responses (list, create, edit, resolve, apply suggestion)
  carry `author` and, for a bot, `author_bot_owner`; review timeline actors
  carry `bot_owner`. Inline threads name each author and mark an agent's reply
  as a bot acting for its owner.
- Adding someone to an organization or team, removing them, or deleting a team
  they are in leaves them an `access` notification.
- The navigation bar shows the unread notification count.
- Issue labels are drawn in their own colour in the issue list and on the
  issue page.
- The audit log names who changed what a download resolves to without a new
  version: `package.dist_tag.set` / `package.dist_tag.remove` for npm
  dist-tags, `package.file.add` for a file added to an already-published
  package version (through any protocol), and for releases
  `release.publish` / `release.unpublish`, `release.prerelease.set`,
  `release.delete`, `release.asset.delete` and `release.asset.attest`, each
  with the file name and SHA-256 where there is a file.

- `plombir-git trial` starts a throwaway instance with nothing prepared: it
  writes an owner-only `plombir-git.toml` with a generated JWT secret into its
  data directory and runs the ordinary `serve` on it. Registration stays
  closed; the log prints a setup link that opens the register page with the
  token filled in. `GET /api/v1/instance` reports `trial_mode`, and every page
  then carries a trial banner. Nothing else turns trial mode on. It is the
  README's first command, and `scripts/trial-smoke.sh` runs it against the
  image every Regression run builds and every release publishes.

- An Actions job runs its steps one by one, each in its own process — on the
  host, or `docker exec`ed into the one container the job runs in — with
  GitHub's command line for `bash`, `sh`, `python`, `pwsh` or a `{0}`
  template; a step without `shell:` runs under `bash -e`, or `sh -e` where
  there is no bash. `$GITHUB_ENV`, `$GITHUB_PATH`, `$GITHUB_STEP_SUMMARY` and
  `$GITHUB_OUTPUT` carry what one step leaves for the next. A step's `if:` is
  read between steps with `success()`, `failure()`, `always()` and
  `cancelled()`, and `id`, `continue-on-error` and `timeout-minutes` work. The
  job page lists the steps, each with its own log at
  `…/jobs/{job_id}/steps/{number}/log`. Native `.plombir-git-ci.yml` jobs run
  their script unchanged.

- Steps and jobs have outputs: `steps.<id>.outputs.*`, `.outcome` and
  `.conclusion` in the steps after it, and a job's `outputs:` as
  `needs.<id>.outputs.*` and `needs.<id>.result` in the jobs that need it. A
  job's outputs are capped at 1 MiB, as on GitHub. A step id or a needed job
  that does not exist where it is read is refused by name when the workflow
  is read, never read as the empty string.

- `strategy.matrix` takes `include` and `exclude` with GitHub's rules, and the
  whole matrix, a dimension, `include` or `exclude` may be
  `${{ fromJSON(needs.<job>.outputs.<name>) }}`, expanded when its stage is
  reached (at most 256 variants). `fail-fast` and `max-parallel` are honoured,
  and `jobs.<id>.continue-on-error` may be an expression per variant: an
  experimental leg that fails no longer fails the pipeline.

- `services:` start before a job's first step, each on a Docker network of
  the job's own, in both runners. A job in `container:` reaches
  `postgres:5432`, a job on the host reaches a service through `ports:`
  published on loopback. The runner waits up to five minutes for health
  checks and fails the job before any step when a service is not healthy.
  `credentials:` pull a private image. Services and their network go with the
  job, and those a dead runner left are swept before the next job on that
  machine.

- `uses:` runs composite actions (`owner/repo[/path]@ref` or `./path`) and
  JavaScript actions (`runs.using: node12` to `node24`, such as
  `actions/setup-node` and `actions/setup-go`), with `pre` / `post`,
  `INPUT_*`, `GITHUB_STATE`, `GITHUB_ACTION_PATH` and a tool cache that
  outlives the job. Where an action may come from is the operator's decision,
  in `[ci]`: `actions_sources` (`["instance"]` by default — this instance's
  public repositories and the workflow's own; add `"upstream"` for
  `actions_upstream_url`, `https://github.com` by default),
  `actions_require_full_sha` and `actions_cache_max_mb` (1024). A source the
  policy does not allow is refused by name; Docker actions are refused.

- `on: schedule` workflows run. Once a minute the server reads every live
  repository's default branch and runs each `- cron:` entry whose latest tick
  nobody has claimed, once, even across restarts and replicas. GitHub's cron
  dialect, in UTC; missed ticks are not caught up, and
  `[ci] schedule_min_interval_minutes` (5) is the floor. Pull mirrors are not
  scheduled.

- `${{ vars.NAME }}` reads a configuration variable of the repository or of
  the organization that owns it, the repository's winning, as on GitHub.
  Administrators set them under the repository's and the organization's
  settings or through `/actions/variables`.

- More of a workflow is read instead of refused: `run-name:` (shown in the
  pipeline list), `jobs.<id>.name` (rendered per matrix variant and shown
  beside the job's id), `github.head_ref` and `github.base_ref`
  (`CI_HEAD_REF` / `CI_BASE_REF`), `github.ref_name` in `run:`, `env:` and
  `with:` (`CI_REF_NAME`), `inputs.*` and `github.event.inputs.*` in `if:`,
  `concurrency.group`, `run:`, `env:` and `with:`, and `always()`,
  `failure()` and `!cancelled()` in the `if:` of a job with `needs:`, so a
  `notify` job runs after a failed build. `::add-mask::<value>` masks the
  value in the step's log from that line on.

- `GET /repos/{owner}/{name}/commits/{sha}/diff` and the commit page show
  which files a commit changed, against its first parent.

- The person given access to a repository finds it under **Shared with you**
  on the dashboard (`GET /users/me/collaborations`), sees their access level
  in the repository header, and is notified when access is granted, changed
  or removed.

- Notifications arrive live: a requested review, a mention, an assignment, a
  failed pipeline, and a watched repository's new issues, pull requests and
  pushes reach an open tab over the WebSocket instead of on the next periodic
  re-read.

- An import from GitHub, Gitea or Forgejo brings each release's files, held
  to the repository's `[limits]` and to the import's budget, and checked
  against the SHA-256 GitHub lists. A GitLab release's links into the
  source's own file stores are fetched too; other links stay in the release
  notes. Imported releases keep the dates and the order their source gave
  them.

- An import keeps comments on lines of a pull request's diff on their line,
  side and commit, replies in their thread — from GitHub, Gitea (one thread
  per line, as Gitea shows them) and GitLab's diff notes. GitLab approvals
  come over as approvals that authorize nothing. Who an issue or pull request
  was assigned to on the source, and whose review it asked for, is kept as
  the source's logins and shown on the issue and pull request.

- GitLab `CODEOWNERS` sections are read as sections, and `.gitlab/CODEOWNERS`
  as GitLab's third path. The pull-request template is found in any case and
  as `.txt`, as GitHub finds it; issue and pull-request templates are also
  read from `.forgejo/` and Forgejo's `docs/ISSUE_TEMPLATE`. The repository
  page finds the README in `.gitea/`, `.github/`, the root and `docs/`, and
  its relative links and images lead from the file's own directory.

- An `agent.mcp_tool_call` audit entry names the repository the tool touched
  and the issue or pull request number and path, never the content it wrote.
- An empty dashboard offers importing from GitHub, GitLab, Gitea or Forgejo
  first and creating a repository second.

### Changed

- Webhook payloads that name no repository now carry
  `repository: "<owner>/<name>"`, so chat formats say which repository an
  event is about. `ci.status` used to send `repository: "repo#<id>"`; JSON
  subscribers reading that field get the address instead (`repository_id` is
  unchanged). Push payloads add `repository.full_name`.

- Merges name people instead of `Plombir Git <noreply@plombir-git.local>`.
  The committer is the account that merged — the one pressing the button, or
  the one that asked for auto-merge or queued it. A squash is authored by the
  pull request's author and its message is `<title> (#N)` followed by the
  description, or by the subjects of the commits it replaces when there is
  none; a merge commit names the merger twice and carries the title under its
  generated subject; a rebase keeps each commit's author and takes only the
  committer. The server identity stays on the merge queue's rehearsal
  commits, which never reach a branch.

- An Actions job is given only the secrets its workflow names, and each
  step's process only those the step names, plus those the workflow's and the
  job's `env:` name. A composite action's steps get what the workflow hands
  the action in `with:` / `env:`. A script that read a secret from the
  environment without the workflow naming it gets nothing. Native
  `.plombir-git-ci.yml` jobs keep every secret.

- `permissions:` is what an Actions job's `CI_JOB_TOKEN` is minted with:
  `contents` and `packages` `read` or `none`, and `id-token: write` for a
  workload identity. A workflow that declares nothing gets GitHub's
  restricted default, `contents: read` and `packages: read` without
  `id-token`, and any `write` but `id-token`'s is refused when the workflow is
  read. `/api/v1/ci/oidc/token` answers only a token that carries
  `id-token: write`; native jobs keep their workload identity.

- The runner protocol is at 6. A runner that sends less is never handed an
  Actions job (`426`, naming the job) and keeps taking native jobs; a
  `plombir-git-runner` from v0.2.0 sends none.

- A runner that stops (`POST /runners/{id}/deregister`, which every runner
  calls on `SIGTERM`) hands its jobs back and is marked offline instead of
  deleted, so a unit restart or a reboot no longer leaves it answering `401`
  until someone registers it again. `DELETE /admin/runners/{id}` revokes a
  runner. A poll marks an offline runner online.

- Actions semantics that now match GitHub: a job whose needed job was skipped
  is skipped too, and a job with `needs:` is held until its stage is reached,
  so its environment asks for an approval only when it is going to run; a job
  that failed under `continue-on-error` reads as `success` to the jobs after
  it; `&&` and `||` give back an operand instead of `false`; a quote inside a
  condition literal is doubled (`'it''s'`); `::set-output` is refused, and a
  variable a step `export`s ends with the step — use `$GITHUB_ENV`.

- On a rootless Docker daemon a job container runs as the container's root,
  which is the daemon's user on the host and owns the workspace. It used to
  run as the runner's uid, which the daemon maps to a subordinate id that
  could not write to `/workspace`.

- The README is a front page; its reference sections moved whole to `docs/`
  (install, using Git, API, CLI, runner, MCP, features, development).
  `docs/agents.md` connects Claude Code, Codex or Cursor over MCP, and
  `scripts/agents-guide-check.sh` runs it step by step against the trial.
- Grafana in the observability stack is 13.2.4.

### Fixed

- An approval or a change request an import brought no longer counts toward
  branch protection. It was given on another platform, on a commit nobody
  verified here; on a pull request with no recorded head — every GitLab merge
  request imported before its head was kept — it counted as the importer's own
  approval.

- "Files changed" of a merged or closed pull request shows what it changed.
  It was measured from the base branch's tip *now*, which after a merge
  already holds the head, so a merged pull request showed no changes at all;
  and once its branch was deleted the diff answered `409` even though the
  commit was still in the repository. A pull request that is no longer open is
  now diffed between the commits it recorded: its head, and the base tip the
  merge moved (the new `pull_requests.base_sha`), or the base the import's
  source named. Rows merged before this release fall back to the merge
  commit's first parent, which covers every strategy except a rebase that
  rewrote nothing.

- An import from GitHub or GitLab keeps the head commit of every pull request
  the source has, under the server-private `refs/imported-pulls/<n>/head`.
  `git clone --bare` brings branches and tags only, so a merged pull request
  whose branch had been deleted named a head commit the imported repository
  did not hold. A refused fetch of the heads keeps the clone and is named in
  the task's stats (`pull_request_heads_failed`); the number kept is
  `pull_request_heads_imported`. The namespace is not advertised, cannot be
  pushed to, and is not copied to push mirrors or forks.

- An issue or pull request imported from GitHub or GitLab keeps the number it
  had there. The import used to take the next free number in the order the
  source listed them — newest first on GitHub — so the newest issue became
  `#1` and every `Fixes #N` in the imported history pointed at another issue.
  One whose number the target repository already holds is now named in the
  task's stats (`issues_failed`, `prs_failed`) instead of being written under
  another number, so importing the same source twice no longer duplicates it.

- Deleting an OCI image from the web UI leaves an `oci.manifest.delete` audit
  entry, as deleting it through the registry API already did.
- The hourly storage cleanup logs passes that only collected OCI blobs or
  orphaned objects, with both counters.
- Applying a suggestion or resolving a thread no longer marks the review
  comment as edited, and a new comment is never marked edited.

- A push with nothing to run no longer fails an open pull request's merge.
  A repository whose only workflow is `on: pull_request` published a red
  "no workflow is triggered by push" pipeline on every push to a pull
  request's branch, and the merge gate judged that one. Workflows that sit
  the event out are now no work, the gate judges a pull request by its own
  latest run, and retrying a pull request's pipeline no longer answers `409`.
- A job the embedded runner finished records when it finished; the pipeline
  page measured it from its start to the viewer's clock.
- Pipeline, stage and job times are read as UTC. Away from UTC every one was
  off by the viewer's offset: in UTC+2 a one-second job lasted two hours.
- Pull request descriptions, reviews and comments, and the repository README,
  render as Markdown through the same sanitizer issues use. Pull requests
  printed theirs raw, and the README came out with fenced code drawn as
  rules.
- The pipeline list names a run by its commit's subject (`commit_message` in
  `GET /pipelines`); every run without a `run-name:` read `#<id>`.
- `working-directory: ${{ matrix.dir }}` (or `inputs.*`, `github.ref_name`,
  `defaults.run.working-directory`) is resolved instead of failing the step
  with "No such file or directory", and may not leave the workspace.
- `actions/upload-artifact` and `actions/cache` render `name:` and `path:`
  per matrix variant (`dist-linux`, `out-mac`), where they were copied as
  `${MATRIX_OS}`. An upload without `name:` is GitHub's `artifact`; every
  unnamed upload used to be refused.
- A GitLab `CODEOWNERS` file split into sections ran by half: a heading
  became a rule for a file of that name, and lines without owners of their
  own were dropped.
- The sweep of a dead runner's containers listed no Docker network at all
  (`docker network ls` has no `.Names`), and a steps container a killed
  runner left kept its memory and workspace mount forever. Both are removed
  before every Docker job and when the external runner starts.

### Security

- A `workflow_dispatch` value holding `${{` is refused. Typed into the form
  of a workflow that echoes `${{ inputs.target }}`, `${{ secrets.DEPLOY_KEY }}`
  handed the step a secret the workflow never named.
- Every step of every Actions job could mint a workload identity for any
  audience, a downloaded action's included. Only a job whose `permissions:`
  carry `id-token: write` can now.
- An imported byline's account id is recorded with the server that issued it
  (`github:<host>` / `gitlab:<host>` for anything but github.com and
  gitlab.com), so a sign-in can never claim a namesake's history from another
  server.
- Dependencies: `tokio` 1.54.1 (RUSTSEC-2026-0386), `ctutils` 0.4.4
  (RUSTSEC-2026-0385), `rustls-webpki` 0.103.16, `webpki-roots` and
  `webpki-root-certs` 1.0.10 (RUSTSEC-2026-0381, 0382 and 0383).

## [0.2.0] - 2026-10-17

This release has breaking changes. Read the
[v0.2.0 release notes](docs/releases/v0.2.0.md) before upgrading: they list
what to check first, the database migrations, and the runtime changes.

### Added

- Public security reporting and contributor guidance.
- With `[server].external_url` set, API responses for repositories, pull
  requests, issues, issue comments, review comments, pipelines and releases
  carry `html_url`, the page a person opens to see them. Without it the field
  is absent.
- MCP `tools/list` annotates every tool with `readOnlyHint`,
  `destructiveHint`, `idempotentHint` and `openWorldHint`, and arguments that
  take one of a few words list them in an `enum`.
- `POST /admin/users/{id}/mfa/reset` and `plombir-git reset-mfa <username>`
  take every second factor (authenticator, backup codes, passkeys) off an
  account whose owner is locked out and sign its sessions out.
- CI secrets can be scoped to an environment. Only jobs that declare the
  environment read them, after its approval when it is protected, and an
  environment's value overrides a repository-wide secret of the same name.
  `PUT /repos/{owner}/{name}/actions/secrets/{secret_name}` takes an optional
  `environment` (absent, `null` or empty keeps the secret repository-wide),
  `DELETE` on the same path takes it as `?environment=`, and both answer `404`
  for an environment the repository does not have.
  `GET /repos/{owner}/{name}/actions/secrets` lists each secret's
  `environment` (`null` when repository-wide). Deleting an environment
  deletes its secrets and names them in the audit entry.
- A fresh instance writes a one-time setup token (`setup_token`, `0600`,
  beside the encryption key; also printed in the startup log). The first
  account, which becomes the administrator, has to present it as
  `setup_token` in `POST /api/v1/users/register` or as an `X-Setup-Token`
  header; the register page asks for it while the instance is empty.
  `GET /api/v1/instance` reports `setup_required`.
- `plombir-git create-admin --username <name> [--email <address>]` creates
  an instance administrator from the shell, or promotes an existing account.
- `[limits]`: opt-in storage ceilings. `repo_quota_mb` caps one
  repository's total across LFS objects, release assets, attachments, CI
  caches and artifacts, packages, and OCI blobs, manifests and the staging of
  open upload sessions (which therefore share one budget), whichever way the
  bytes arrive — an OCI cross-repository mount included: the embedded CI
  runner, a pull mirror or an import fetching LFS objects (an object past the
  budget is reported as missing, by oid), a fork copying them and a fork pull
  request merge adopting them (both refused with `413` before anything
  moves); `oci_blob_max_mb` caps one OCI upload session;
  `ci_cache_max_entries_per_repo` and `release_assets_max_per_release` cap
  entry counts. Every one is `0`, no ceiling, by default, so upgrading changes
  nothing until a value is set. A write that would pass a ceiling answers
  `413` (an LFS batch object `507`) with the used, incoming and limit numbers.
- `[mirror].max_clone_size_mb` and `[imports].max_clone_size_mb` cap what one
  mirror clone, one sync's growth of an existing mirror, or one import's
  repository or wiki clone may write to disk, LFS objects fetched by the same
  pass included. Both default to `10240`; `0` removes the ceiling. Past it the
  transfer is stopped, the partial clone removed, and the mirror or import
  fails naming the key; an LFS object that no longer fits is reported as
  missing while those already fetched stay.
- Push mirrors: a repository administrator adds them under Settings → Push
  mirrors or `POST /api/v1/repos/{owner}/{name}/push_mirrors` (`url`,
  `username`, `password`, `sync_on_commit`, `sync_interval_seconds`, `force`),
  and lists, changes and removes them with `GET`, `PATCH` and `DELETE`
  `/push_mirrors[/{id}]`. After every ref move here — a push over HTTP or
  SSH, a web edit, a merge — `refs/heads/*` and `refs/tags/*` are pushed on in
  the background, after the LFS objects the pushed history points at (sent
  through the remote's LFS batch API with the mirror's credential). Mirrors
  without `sync_on_commit` go out on their interval (at least 600 seconds,
  `0` for none), and `POST /push_mirrors/{id}/sync` queues one at once
  (`202`, `409` while the mirror is switched off). By default the remote only
  moves forward and a diverged ref is reported and left alone; `force` makes
  it an exact copy (`--prune`). A failing remote never fails the push here:
  the error is recorded and retried after ten minutes, and an LFS object this
  server lacks or the remote refuses does not hold the refs back but is named
  in the mirror's last error until a later pass delivers it. The remote is
  held to the pull mirror's rules (HTTPS unless
  `[mirror].allow_insecure_http`, the private-address guard, the credential
  encrypted at rest and never returned or logged). At most ten per
  repository (`409`); SSH remotes are not supported yet.
  `plombir_git_push_mirror_max_lag_seconds` and
  `plombir_git_push_mirrors_failing` feed the new `PushMirrorBehind` alert in
  `deploy/prometheus/alerts.yml`.
- The SSH port serves `git-lfs-transfer`, so git-lfs 3.0 and later with an
  SSH remote moves objects and locks (`git lfs lock`, `locks`, `unlock`) over
  SSH, with no HTTPS round trip and no need for `[server].external_url`. A
  session is admitted as `git-upload-pack` (download) or `git-receive-pack`
  (upload) would be, maintenance mode closes uploads, and every uploaded
  object gets the checks it gets over HTTPS: digest against oid, declared
  size, the storage budget. Deploy keys work, read-only ones for downloads
  only, and hold no locks; a forced unlock needs an administrator. An upload
  batch that holds a refused object fails as a whole. Older clients still get
  `git-lfs-authenticate`.
- Shallow clones and fetches (`--depth`, `--shallow-since`,
  `--shallow-exclude`, fetching into or unshallowing a shallow clone) work for
  clients on protocol v0/v1 — git before 2.26, libgit2, JGit, go-git — over
  HTTP and SSH. They used to fail with
  `Server does not support shallow clients`.
- `GET /api/v1/search` also searches pull requests (`type=pulls`, or `pull`,
  `pr`, `prs`), users (`type=users` or `user`) and indexed code
  (`type=code`), and `type=all` now includes all three. Pull requests match on
  title and body, users on username and display name (active accounts only),
  code on the repository's published code index; a code result carries
  `file_path` and, when the query text occurs in the file, `line`. Code search
  finds nothing in a repository until its index has been built with
  `POST /api/v1/ai/repos/{owner}/{name}/index` or
  `plombir-git index-repo <owner/name>`. The search page offers the new kinds.
  The route stays open to anonymous callers, who can now list active accounts
  by name.
- `GET /api/v1/repos/{owner}/{name}/blame/{*path}` (optional `ref`, default
  `HEAD`) attributes each line of a committed text file: `line`, `commit`,
  `author`, `author_time`, `summary`. A binary file answers `400`, a file over
  256 KiB `413`. The file view in the web UI has a blame toggle.
- Organization and instance webhooks: `/api/v1/orgs/{name}/hooks` for an
  organization `admin` or `owner`, `/api/v1/admin/hooks` for instance
  administrators, each with `GET` and `POST`, `GET`, `PATCH` and `DELETE` on
  `/{id}`, `GET /{id}/deliveries` and
  `POST /{id}/deliveries/{delivery_id}/redeliver`. A repository's events go to
  its own hooks, its organization's hooks and every instance hook. The web UI
  manages them in the organization and admin settings.
- Webhook events `issue.edited`, `issue.labeled`, `issue.assigned`,
  `ci.status`, `pull_request.synchronize`, `pull_request.review_submitted`,
  `pull_request.review_requested`, `wiki.created`, `wiki.updated` and
  `wiki.deleted`.
- Webhook `content_type` `slack`, `discord` and `matrix` post a one-line chat
  message (`text`, `content`, or an `m.text` `body`) that names the event,
  plus the repository and status when the payload has them, in place of the
  event JSON.
- `GET /api/v1/repos/{owner}/{name}/packages/oci/images` lists a repository's
  tagged container images (tag, digest, total size, push time; paged with
  `last`), and `DELETE /api/v1/repos/{owner}/{name}/packages/oci/images/{digest}`
  (write access) removes an image and its tags. The registry answers
  `DELETE /v2/{owner}/{repo}/manifests/{reference}` by tag or digest. Both
  answer `202`, and `409` for a manifest an image index still references. The
  repository's packages page lists and deletes images.
- The hourly storage cleanup also collects OCI garbage: blobs that no manifest
  references and stored objects with no database row, once they are 24 hours
  old. `DELETE /repos/{owner}/{name}/actions/retention/expired` runs it for one
  repository and reports `oci_blobs_deleted` and `oci_orphan_objects_deleted`.
- `[ci]` `job_memory`, `job_cpus` and `job_pids` set the `docker run`
  `--memory`, `--cpus` and `--pids-limit` of every job container the built-in
  runner starts; `plombir-git-runner run` takes `--job-memory`, `--job-cpus`
  and `--job-pids` over `runner.toml`'s `job_*` keys. The defaults are the
  previous fixed `2g`, `2` and `512`. A value Docker would refuse stops the
  start naming the key; nothing a workflow writes can raise them.
- `[rate_limit].search_max` / `search_window_secs` (`60` per `60` seconds by
  default) limit `GET /api/v1/search` per client for requests without a
  session or token, even while the global limiter is off; past it the route
  answers `429`. `0` disables it. Behind a reverse proxy it needs
  `[rate_limit].trusted_proxies`, or every anonymous visitor shares one
  budget.
- Every release carries `plombir-git-deploy-<tag>.tar.gz`:
  `deploy/docker-compose.release.yml` with the image pinned to the digest that
  release published, plus the config template, `.env.example`, reverse-proxy
  examples and deployment guide of the same commit. The compose file runs the
  published image as the uid/gid set in `.env` (`user:`), so the data
  directory no longer has to belong to uid 1000.
- The release workflow refuses a tag whose image lacks a subcommand that the
  tag's `README.md` or `deploy/README.md` tells an operator to run.

### Changed

- **Breaking:** self-service registration is closed by default. An instance
  that sets neither `[auth].registration` nor `PLOMBIR_GIT_REGISTRATION`
  answers `POST /api/v1/users/register` with `403` once its first account
  exists, and warns about it at every start. Set `registration = "open"` (or
  `PLOMBIR_GIT_REGISTRATION=open`) to let strangers sign up as before; set
  `"closed"` to keep the new behaviour without the warning.
- **Breaking:** creating an SSH, deploy or signing key, a personal or bot
  token, a passkey, an SSO link or a runner token needs a session in sudo
  mode: one that signed in within the last ten minutes or confirmed itself
  through `POST /api/v1/users/me/sudo` (password, the directory password for
  LDAP, plus the second factor when enrolled). An account without a password
  here confirms by signing in again through its SSO provider
  (`POST /api/v1/auth/sso/{slug}/reauthenticate`, which asks an OIDC provider
  for `max_age=600`) or with a passkey. Otherwise these routes answer `403`
  with `reason: "sudo_required"`; the web UI asks and retries on its own.
- **Breaking:** `POST /admin/users`, `POST /admin/users/{id}/password-reset`,
  `PATCH /admin/users/{id}` (which also sets `is_admin` and `is_active`),
  `POST /admin/sso/providers` and `PATCH /admin/sso/providers/{id}` need a
  login session in sudo mode as well, and refuse a personal access token with
  `403`. Scripts that drive these routes with a token have to use a session
  instead.
- **Breaking:** `POST /users/mfa/enable` needs the account `password` on
  every enrolment, the first one included, and `setup`, `enable`, `disable`
  and `backup/regenerate` refuse personal access tokens. An account without a
  password here (SSO, LDAP) sends none and needs sudo mode instead.
- `DELETE /users/passkeys/{id}` refuses personal access tokens.
- **Breaking:** the `sub` claim of CI OIDC tokens is now
  `repo:<owner>/<name>:ref:<ref>`, or `repo:<owner>/<name>:environment:<env>`
  for a job with an environment. Trust policies that match the old
  `repo:<repository id>:pipeline:<id>:job:<id>` (usually as `repo:<id>:*`) stop
  matching, and the token exchange with the cloud provider fails until they are
  rewritten. Match the whole new subject and also require the
  `repository_id` claim; see [CI: OIDC tokens](docs/ci.md#oidc-tokens). Tokens
  also carry `repository`, `repository_owner`, `ref_type`, `environment` and
  `actor`.
- Rolling back the CI secret migration refuses while environment-scoped
  secrets exist, rather than widening them to every job.
- **Breaking:** owner names are unique regardless of case on every backend.
  On SQLite and PostgreSQL `zubrenok` could be registered beside `Zubrenok`;
  registration, organization creation, bots and SSO/LDAP provisioning now
  answer `409` for a name another account or organization holds in any case,
  and the database refuses it too. Pairs that already exist are kept: the
  upgrade gives the name to one holder (an account before an organization,
  then the older row), and startup logs a warning naming the others. Rename
  one of each pair; until it is renamed, the other holder's name stays as it
  is.
- Repository names are unique per owner in any case on every backend:
  creating, forking, renaming or transferring into a name that another
  repository of the namespace holds in another case answers `409`. Pairs that
  already exist are kept and named in a warning at every start; renaming or
  moving one of them is the owner's decision.
- **Breaking:** on MySQL a repository address resolves only as its rows spell
  the owner and the repository. `alice/myrepo` used to reach `Alice/MyRepo`
  through the default collation; git, LFS, release and the other repository
  routes now answer `404` for another spelling, as on SQLite and PostgreSQL.
  The container registry is the one exception (see Fixed).
- **Breaking:** a webhook `content_type` must be `json`, `form`, `slack`,
  `discord` or `matrix`; anything else answers `400` on create and update. A
  `form` hook now posts `payload=<url-encoded JSON>`, where it used to post
  the raw JSON under an `application/x-www-form-urlencoded` header. An
  existing hook whose stored `content_type` is outside the list fails every
  delivery until it is edited.
- A webhook URL may be up to 8 KiB, and longer answers `400`; a signing
  secret may be up to 64 KiB. An event named twice in a hook's list is stored
  once.
- An SSO provider's client secret and LDAP bind password may be up to 4 KiB,
  and every other text field is checked against its column width; a longer
  value answers `400` instead of failing in the database.
- A pull-mirror or import URL and a mirror username may be up to 8 KiB and a
  mirror password up to 4 KiB; longer values answer `400` before anything is
  stored.
- Titles and one-line fields are refused past 255 characters, bodies past
  65 536 characters and a review comment's `path` past 4 096, with a `400`
  naming the field, on every backend. This covers issues, pull requests,
  comments, reviews and review suggestions, releases (`tag_name`, `title`,
  `target_commitish`, `body`), wiki pages, labels and organizations.
  PostgreSQL and SQLite used to store any length.
- **Breaking:** `POST /api/v1/repos/{owner}/{name}/statuses/{sha}` refuses a
  `sha` that is not a full 40-character hexadecimal commit id with `400`; an
  abbreviated id used to be stored. `context` is refused past 255 characters,
  `description` and `target_url` past 500, there and in the external CI
  webhook, where a long value used to be a `500` on PostgreSQL and MySQL
  alike. An LFS lock's `ref.name` is refused past 1 024 characters.
- A workflow whose job name, stage name, rendered matrix job name or rendered
  `concurrency.group` is longer than 255 characters is refused with a request
  error naming the key, on every backend. On MySQL it used to fail the
  trigger as a server error.
- **Breaking:** a CI job variable whose name is not a valid environment
  variable name (letters, digits and `_`, not starting with a digit) refuses
  the pipeline when it is created, naming the job and the variable. It used to
  be ignored at run time. A hyphenated `matrix` key such as `node-version`
  still works and is exported only as `MATRIX_NODE_VERSION`; the raw key is no
  longer set as a variable.
- **Breaking:** a CI job's image is found or pulled by a `docker` client that
  carries the runner operator's environment only, and the container then
  starts from the image's ID with `docker run --pull never`, which needs
  Docker 20.10 or newer, on both the built-in and the external runner. A
  missing image is always pulled with the operator's registry logins and
  credential helpers, never with credentials the job sets. In return every
  `AWS_*` variable (`AWS_PROFILE` included), `CLOUDSDK_*` and
  `GOOGLE_APPLICATION_CREDENTIALS` are ordinary job variables and reach the
  container. With `DOCKER_CONTENT_TRUST=1` in the runner's environment the
  image is pulled again for every job.
- CI job containers, in the embedded runner and in `plombir-git-runner`,
  start with `docker run --init`: Docker's init is PID 1 and reaps the
  processes a job leaves behind, which used to stay zombies until the
  container exited. Their names are `plombir-git-job-<job>-<random>`
  (embedded) and `plombir-git-runner-job-<job>-<random>` (external): two
  runners on one Docker daemon that ran jobs with the same id shared a
  container name, and stopping one removed the other's container.
- `?state=all` on `GET /api/v1/repos/{owner}/{name}/issues`, `.../pulls`,
  `.../milestones`, `/api/v1/ai/repos/{owner}/{name}/issues` and `.../prs`
  lists every row. It, a typo, or a state the listing does not have (`merged`
  on issues) used to answer `200 []`; an unknown value is now `400` naming the
  accepted ones, which the OpenAPI document lists as an `enum`. The MCP
  `ai_list_issues` and `ai_list_prs` tools offer `all`.
- Repository archives (`GET /api/v1/repos/{owner}/{name}/archive/{ref}.zip`
  and `.tar.gz`) of a repository that stores LFS objects carry the files'
  content, streamed from the LFS store, instead of their pointers. A pointer
  whose object is not on the server stays a pointer, and the archive then ends
  with `LFS-OBJECTS-MISSING.txt` naming it. A repository without LFS objects
  gets git's own archive as before.
- A request that carries the session cookie and changes state, or opens the
  notifications WebSocket, is refused with `403` unless its `Origin` is
  `[server].external_url` (without it, the host and port the request arrived
  at) or an exact `PLOMBIR_GIT_CORS_ORIGINS` entry, or the browser sends
  `Sec-Fetch-Site: same-origin` or `none`. Requests without the cookie, safe
  methods, and requests with neither header (git, docker, curl, the CLI) are
  not affected.
- With `[server].external_url` set, its scheme decides whether the session
  cookie is `Secure` and whether HSTS is sent, instead of the listener or
  `X-Forwarded-Proto`. HSTS no longer carries `preload` unless
  `[server].hsts_preload = true`.
- **Breaking:** a `jwt_secret` shorter than 16 characters refuses to start,
  and so does a shorter `--new` key for `rotate-encryption-key`. An at-rest
  key already in use is still only warned about, so it can be rotated away.
  `--jwt-secret` and `--encryption-key` warn that argv is readable by every
  local account.
- Outbound requests to user-supplied addresses (webhooks, mirrors, imports)
  also refuse `192.0.0.0/24`, `198.18.0.0/15`, `240.0.0.0/4`; IPv6 addresses
  that carry an IPv4 one (IPv4-mapped, NAT64 `64:ff9b::/96`, 6to4
  `2002::/16`) are judged by that address; and local-use NAT64
  `64:ff9b:1::/48`, Teredo, IPv4-compatible and -translated, discard-only,
  benchmarking, both documentation ranges (`2001:db8::/32`, `3fff::/20`),
  SRv6 `5f00::/16` and site-local `fec0::/10` are refused whole.
- An OIDC provider's authorization endpoint is held to the same transport
  rule as its token and userinfo endpoints: plain HTTP to a remote host is
  refused unless its origin is listed in `[auth].allow_insecure_oidc_origins`.
- Outbound TLS (webhooks, mirrors, imports, SSO, LDAP) uses rustls only, which
  speaks TLS 1.2 and 1.3: a server that offers nothing newer than TLS 1.1 can
  no longer be reached. reqwest still trusts the system certificate store;
  LDAP moves to `ldap3` 0.12 with rustls and the system roots instead of
  native-tls. curl and native-tls are no longer linked; OpenSSL still is,
  through `webauthn-rs`.
- YAML from pushed repositories and uploaded packages (Gitea Actions
  workflows, `.plombir-git-ci.yml`, gemspec metadata, `Chart.yaml`) is read by
  a pure-Rust parser that caps alias expansion. `serde_yaml` and
  `unsafe-libyaml` are no longer dependencies. A numeric `strategy.matrix`
  dimension in a workflow is accepted under its spelling, as GitHub reads it,
  instead of being refused.
- Package archives (NuGet, PyPI wheels, Composer) are read with zip 9, which
  is built without bzip2: an entry compressed with bzip2 is no longer read.
- `[logging].max_size_mb` (`--log-max-size-mb`) is enforced. Setting it
  switches the log file from daily rotation to size rotation: the file at
  `[logging].file` moves to `<file>.1` (then `.2`, up to `max_files`) once it
  reaches the cap. Left unset, files still rotate daily. `0` refuses to start
  when a log file is configured. It used to be accepted and only warned about.
- Every smart-HTTP and Git LFS request writes one log line — `info` when it
  succeeded, `warn` when it was refused or failed, `429` and `503` included —
  with method, path, the redacted query, status, time to the response head,
  client address and request id. No header is logged.
- A push over HTTP that a token's narrowing kept off a protected branch writes
  one `agent.scope_denied` audit row per refused ref (reason
  `protected_branch`, the branch, the rule and the token), as the REST and MCP
  doors already did.
- `plombir-git-mcp` logs at `info` when `RUST_LOG` is unset, so its warnings
  about a missing token or a token crossing plaintext HTTP reach stderr.
- Pull request diffs and branch comparisons are cached in memory by the
  current branch tips (each cache up to 128 entries and 64 MiB), so a repeated
  view of a fork pull request skips the fetch and patch work.
- The server image's entrypoint is `tini --`, so orphaned git processes (a
  `pack-objects` left by a timed-out `upload-pack`, a `git-remote-https` left
  by a mirror fetch) are reaped instead of piling up as zombies under the
  server. Whatever `CMD` or `docker run <image> …` supplies is still the
  program.
- `deploy/docker-compose.yml` and `deploy/docker-compose.hostdir.yml` run the
  server with `cap_drop: [ALL]` and `no-new-privileges`;
  `docker-compose.hostdir.yml` also mounts the root filesystem read-only with
  a tmpfs at `/tmp`, so everything the server writes has to be under `/data`.
  The observability stack's services get the same settings, and Alertmanager
  keeps its state in a new `alertmanager-data` volume.
- The observability compose file (`deploy/docker-compose.observability.yml`)
  runs Prometheus 3.15.0, Alertmanager 0.34.1, Grafana 13.2.3 and
  node-exporter 1.12.1, pinned by digest. The bundled dashboard's panels are
  Grafana `timeseries` panels (Grafana 12 removed the Angular `graph` panel),
  Grafana starts with `GF_PLUGINS_PREINSTALL_DISABLED=true` so it does not
  download newer bundled plugins on every start, and node-exporter reads udev
  data from the host's `/rootfs/run/udev/data`.
- Building: `rust-version` is 1.89 (it was declared 1.85, which the lockfile
  no longer built with), and CI checks the workspace with exactly that
  toolchain. The pinned toolchain and the builder image are Rust 1.99.0, and
  the image builds the web UI on Node 26.

### Removed

- **Breaking:** the instance no longer serves Swagger UI at `/api-docs`,
  `/api-docs/` and `/api-docs/{path}`. The OpenAPI document stays at
  `/api-docs/openapi.json` under the same sign-in; open it in Swagger UI,
  Redoc or a client generator. The page came from `utoipa-swagger-ui`, whose
  build script downloaded the UI from GitHub at compile time and unpacked it
  with `zip` 2.4.2 (RUSTSEC-2026-0367, -0368, -0369). No release of it
  depends on a fixed `zip`. Building the server no longer needs network
  access for it.

### Fixed

- `deploy/README.md`'s restore, migrate and encryption-key rotation recipes
  ran `docker compose run --rm plombir-git <subcommand>`, which the image
  answers with `executable file not found`: the command has to start with the
  program. They now name the program after the service.
- A job assigned to an external runner keeps the secret values it was issued,
  encrypted with the job, and its log uploads are masked with them as well as
  with the current values. A secret rotated or deleted while the job ran used
  to appear unmasked in that job's log.
- A CI job's log keeps the first 256 KiB and the last 768 KiB of each output
  stream, within the same 1 MiB per-stream budget, with a line counting the
  bytes omitted in between. It used to keep only the end.
- A push from a shallow clone (what CI systems and agents make by default)
  moved the ref and then ended with `unexpected disconnect while reading
  sideband packet`, exit 128, and a branch deletion pushed from one over SSH
  hung until the idle timeout. A shallow history whose boundary parents the
  server lacks is refused as `shallow update not allowed`, with the way out.
- An SSH client paid a one-second delay for every key it offered that the
  server does not know, so a client whose registered key came sixth waited
  five seconds per connection. Only a rejected password now pays a one-second
  floor, from the connection's second authentication request on, and an
  unregistered key is refused before the client is asked to sign with it, so
  a confirming agent or a FIDO key is not prompted for it.
- The built-in HTTPS listener (`[tls]`) panicked at startup with `Could not
  automatically determine the process-level CryptoProvider`, and so did the
  first `ldaps://` login. The server now selects rustls' aws-lc-rs provider at
  startup.
- Git work on slow storage (ref reads, ref advertisement, Protocol V2
  negotiation and object-info, CI configuration reads, default-branch and
  post-push work, imports) runs on the blocking pool and no longer stalls
  unrelated requests.
- Changing a repository's default branch, a mirror sync, a first push and an
  import adopting `HEAD` are serialized across processes, so concurrent
  changes no longer leave Git's `HEAD` and the recorded default branch
  disagreeing. Two imports into the same target are serialized as well.
- A branch or tag created or deleted through the API, and a merged pull
  request's head branch deleted on merge, still fire their webhooks and CI
  work when the client disconnects mid-request.
- The pipeline of a merge commit that the built-in runner unblocks
  (auto-merge, the merge queue) ignored `[ci].runner_labels` and the shutdown
  signal, so on `SIGTERM` its job stayed `running` until the stuck-job sweep.
- The built-in runner wrote workspaces, caches and artifacts under the
  directory two levels above the repository instead of the configured storage
  root the HTTP side reads them from.
- CI cache retention, after the data directory had moved, deleted the cache
  entries and left their archives on disk with nothing pointing at them; it
  now finds archives the way the runner and the download route do.
- A push during a repository's first code index build no longer takes over
  that build before it publishes. `POST /api/v1/ai/repos/{owner}/{name}/index`
  answers `409` (retry) when a newer build superseded it before publication,
  instead of reporting a file count for an index that was never published.
- Search results and the `repo:owner/name` qualifier use an organization
  repository's organization name, where they used the creating account's
  username. `GET /api/v1/search` with a huge `page` answered a database error
  instead of an empty page, and with `per_page` above 100 skipped the rows
  between pages.
- The container registry resolves `owner/repo` by its exact spelling first and
  then case-insensitively, so `docker pull host/zubrenok/myapp` (Docker
  refuses capitals) reaches `Zubrenok/MyApp`. On MySQL, layers and manifests
  pushed under another spelling were stored under a second prefix: a pull by
  the row's spelling answered `404` for layers that were present, and
  deletion and transfer left the copies behind. Storage is now keyed by the
  rows' spelling, and at startup objects under another spelling move to it.
- On MySQL, renaming or transferring a repository addressed in another case
  looked for storage that did not exist, and a transfer addressed in lowercase
  also renamed the repository.
- A refused OCI chunk (a range that did not land as declared, progress that
  could not be recorded, or a final chunk under a digest its bytes do not
  match) stayed in staging, and every later `PATCH` of that upload session
  answered `500`. Staging is now cut back to the acknowledged offset, so a
  corrected retry goes through.
- Two attachments uploaded at the same moment could together pass the
  repository's attachment quota; the later one is now refused after the fact
  and the earlier one kept.
- A pull mirror whose sync failed with a long git error on MySQL (over
  64 KiB) failed to record the failure and was retried on every tick;
  `last_sync_error` is now cut to 16 KiB. A failed first mirror clone no
  longer leaves a directory the next pass took for an existing mirror.
- A finished import whose failure lists were long (a few hundred withheld LFS
  objects) stayed `running` on MySQL until the stale sweep marked it failed.
  The stored stats keep under 48 KiB, dropping entries past that and recording
  a `<list>_omitted` count beside each shortened list.
- On MySQL, the webhook delivery journal kept request and response bodies in
  `VARCHAR(255)` columns, so a delivery with a longer payload was not recorded
  and could not be redelivered. Issue, pull request, comment, review and wiki
  bodies longer than 255 characters, release bodies near 64 KiB, long job
  scripts and runner logs, long notification titles, package metadata from
  client manifests, long branch-protection and runner-label lists, and job
  images pinned by tag and digest failed with `1406 Data too long` and a
  `500`. CI secret values near the 64 KiB limit, webhook signing secrets,
  webhook URLs and event lists, mirror and import URLs, and SSO secrets on
  MySQL and PostgreSQL also get columns that hold every value the API accepts.
- `workflow_dispatch` inputs whose stored JSON exceeds 65 535 bytes are
  refused by `POST /api/v1/repos/{owner}/{name}/pipelines` with a `400` naming
  the largest input; on MySQL they used to be a `500`.
- A repository archive whose git process timed out or failed to read ended
  its body cleanly, so a truncated download could look complete; the body now
  breaks.
- Helm `index.yaml` quotes strings that a YAML 1.1 reader takes for another
  type, so an `appVersion: yes` or a keyword `on` reaches `helm repo update`
  as a string rather than a boolean. Key order and content are unchanged.
- Startup warnings written while the configuration was resolved — plaintext
  credential transports allowed by `[imports]`, `[auth]`, `[mirror]` and
  `[webhooks]`, an open `/metrics` — were emitted before logging existed and
  never reached the log.
- An OIDC authorization endpoint that carries its own query (Azure AD B2C,
  `…/authorize?p=b2c_1_susi`) received the login parameters folded into the
  value of its last parameter.

### Security

- `POST /api/v1/users/login` and `POST /api/v1/users/password/initial`
  answer an account inside its brute-force lock with the same
  `invalid credentials` as a wrong password, and the login checks the
  password before the lock. The lock told anyone who asked five times that
  the name was a real account. An LDAP account that is deactivated is named
  so only after the directory accepted the password.
- `POST /api/v1/users/passkeys/login/finish` answered `account is
  temporarily locked` before verifying the assertion, and `login/start` needs
  only a username, so anyone could read whether an account with a passkey was
  locked. The lock is now checked after the assertion verifies, and a locked
  account gets the same `401 passkey authentication failed` as a bad
  signature.
- `GET /v2/auth/token`, where `docker login` presents a password, carries the
  same credential rate limiter as the web login.
- Organization rights come from membership roles only. The account an
  organization or its repositories name as `owner_id` (the creator) kept
  reading, writing, deleting and transferring the organization's private
  repositories, seeing them in listings and search, and deleting the
  organization after it was removed from it; an `owner`-role member could
  not delete or transfer a repository the row did not name. Deleting or
  transferring an organization repository, and deleting the organization,
  now take the `owner` role (`admin` administers without disposing), and
  push and CI notifications go to a repository's owner only for a personal
  repository. On upgrade, every organization without an `owner`-role member
  gives that role to the account in its `owner_id` — the right that column
  carried until now — and records it in the audit log
  (`org.owner_role_backfill`).
- An organization keeps at least one `owner`. Removing the last one answers
  `409`, and deleting the account of an organization's last owner is refused,
  where membership used to cascade away with it. Only an owner may give the
  `owner` role or remove a member who holds it; an admin gets `403`. When the
  member `owner_id` names leaves, that column and the organization's
  repository rows that named them move to a remaining owner, so a later
  deletion of the departed account cannot cascade into them. An organization
  is created together with its creator's `owner` membership, or not at all.
- **Breaking:** the pull-mirror routes — `GET`, `POST`, `PATCH` and `DELETE
  /api/v1/repos/{owner}/{name}/mirror` and `POST .../mirror/sync` — need
  repository administration instead of write access. A mirror pass
  force-moves and prunes every branch past branch protection, so a
  collaborator with write access could point it at their own upstream and
  rewrite a protected `main`. Writers now get `403`, and the settings section
  is shown to administrators only.
- Changing a pull mirror's `url` to another scheme, host or port through
  `PATCH /repos/{owner}/{name}/mirror` kept the stored credential, so the next
  sync sent it to the new host. Such a change now needs its own `password`
  (or an empty one to sync without credentials) and is otherwise answered
  `400`; a new path on the same server keeps the credential.
- A Protocol V2 fetch passed `shallow` and `deepen-not` values unchecked to
  `git rev-list`. `shallow` must now be a full object id and `deepen-not` a
  full object id or plain ref name; anything else is a client error, and the
  command line ends option parsing before the revisions.
- `POST` and `DELETE /api/v1/repos/{owner}/{name}/contents/{*path}` and the
  MCP tools built on them accepted a `.git` path component, which wrote into
  the temporary clone's own repository directory before its `git add` and
  `git commit`. A `.git` component at any depth, in any case, is now refused
  as a client error; `.gitignore`, `.github/` and the like stay editable.
- A CI job's `image:` must be an image reference
  (`[registry[:port]/]path[:tag][@digest]`). A value such as `--privileged`
  or `-v/:/host` was read by `docker run` as a flag; it is now refused when
  the pipeline is created, refused again by both runners, and the image is
  passed after `--`.
- CI job variables no longer reach the host `docker` client's environment.
  The client starts from an allow-listed copy of the runner's environment, and
  a job variable that would reconfigure that client (`PATH`, `HOME`,
  `TMPDIR`, `LANG`, `LC_*`, `LD_*`, `DOCKER_*`, `*_PROXY`, `SSL_CERT_*`, Go
  runtime variables) is not passed to the container; the job log names each
  one dropped. The pipeline still runs.
- Label and board-column colours must be `#rrggbb` and are stored in lower
  case; anything else answers `400`. The old label check accepted any seven
  characters starting with `#` (such as `#0;x:1;`), board columns had no
  check, and the web UI wrote the value into a `style` attribute. GitHub and
  GitLab label imports apply the same rule (GitLab's `#rgb` is expanded); a
  refused colour is listed in `labels_failed` and the other labels still
  import. The web UI also falls back to a neutral colour for rows stored
  before the rule.
- The commit page links a status `target_url` only when it is an absolute
  `http(s)` URL and shows anything else as text; the import history links
  `source_url` the same way. `plombir-git import` (and any caller of the
  import service) refuses a non-git source scheme before the import task is
  recorded, as the HTTP route already did.
- `GET /repos/{owner}/{name}/raw/{*path}` on an LFS pointer takes the
  `Content-Length` of a compressed object from the size verified at upload,
  not from the `size` written in the committed pointer.
- An OCI manifest push is refused with `400` (`MANIFEST_INVALID`) when its
  `Content-Type` differs from the body's `mediaType`, when a body without one
  does not have the shape of the type the header names, or when a config,
  layer or child-manifest descriptor declares a size other than the stored
  one; an image index naming a child manifest the repository does not hold is
  refused with `MANIFEST_BLOB_UNKNOWN`. Nothing is written.
- Deleting a repository removes, in the same transaction, its webhooks and
  their delivery history, CI secrets, deploy keys, pull-mirror settings with
  their stored credentials, and repository runners (their jobs go back to the
  queue). A runner token of a repository deleted earlier answers `401`.
  Deleting an organization removes its webhooks and their delivery history.
- Issue template front matter and `config.yml` are read with a bounded YAML
  parser: an alias bomb becomes one listed template error, and the other
  templates are still served.
- `deploy/Caddyfile.example` and `deploy/nginx.conf.example` answer `404` for
  `/metrics`. Both forwarded it, so a proxy copied from them published
  per-route traffic and the failed-login rate to anyone unless
  `[observability].metrics_token` was set.
- The Docker build context excludes `.env*`, `plombir-git*.toml`, `*.pem`,
  `ssh_host_key*` and `encryption_key` at any depth, so a secret left in the
  checkout cannot reach an image layer.
- `web/package-lock.json` resolved 88 of its 151 packages from
  registry.npmmirror.com, a third-party mirror. All now resolve from
  registry.npmjs.org with unchanged `integrity` values.
- The SSH server takes russh 0.64.1, which fixes a pre-authentication panic
  on a zero Curve25519 share (GHSA-5xvq-cp9x-6p6r), unbounded decompressed
  packets and pre-banner input, an ignored authentication-attempt limit, a
  channel-open flood during rekey and a post-authentication `pty-req` panic.
  gix-packetline 0.21.5 fixes a pre-authentication panic on an empty
  side-band packet (GHSA-2vh6-hw4j-32ww).
- rustls 0.23.46 (RUSTSEC-2026-0346 to 0349). `serde_yaml` and
  `unsafe-libyaml` (RUSTSEC-2024-0449) are gone with the YAML parser change.

## [0.1.1] - 2026-10-11

### Added

- First published release of the server, runner, and MCP binary, with Linux
  x86_64 and aarch64 archives and build attestations.
- Release image and source dependency SBOMs.

### Fixed

- Release workflow publication after the v0.1.0 tag failed to produce a
  GitHub release.

See the [v0.1.1 release notes](docs/releases/v0.1.1.md) for upgrade and
rollback guidance. Publication of a release does not establish that a registry
package is publicly accessible.

[Unreleased]: https://github.com/Nettechnologys/plombir-git/compare/v0.5.4...HEAD
[0.5.4]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.5.4
[0.5.3]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.5.3
[0.5.2]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.5.2
[0.5.1]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.5.1
[0.5.0]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.5.0
[0.4.6]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.4.6
[0.4.5]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.4.5
[0.4.4]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.4.4
[0.4.3]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.4.3
[0.4.2]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.4.2
[0.4.1]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.4.1
[0.4.0]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.4.0
[0.3.0]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.3.0
[0.2.0]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.2.0
[0.1.1]: https://github.com/Nettechnologys/plombir-git/releases/tag/v0.1.1
