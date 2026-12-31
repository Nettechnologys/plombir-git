# Branch protection — what a rule holds back

A rule names a branch, or a pattern such as `release/*`, under *Settings →
Branches* or `POST /api/v1/repos/{owner}/{name}/branches/protection`. Every
rule whose pattern matches applies; the strictest answer wins.

| Setting | What it does |
|---|---|
| *any rule at all* | The branch cannot be deleted, nor force-pushed unless the rule allows it |
| `require_pr` | Changes arrive through a pull request. Users in `allowed_push_users` may still push |
| `require_approval`, `required_approvals` | A merge needs that many approvals that [count](#whose-approval-counts), 1 to 100, and no [standing request for changes](#requested-changes) |
| `require_status_check`, `required_status_checks` | A merge needs a green pipeline on the head commit, [one that ran something](#a-pipeline-that-ran-nothing), and every check named here [passed](#which-status-checks-count). An agent run is never one of them |
| `require_signed_commits` | Pushed commits carry a trusted signature. The server cannot sign, so its *Merge* button is refused too |

Approvals and status checks belong to a pull request, so a rule that asks for
them without `require_pr` is refused with `400`: anyone who can push would
change the branch directly and never be asked. So is a count of zero or less.
A rule like that saved by an earlier version keeps working as it did, except
that a stored count below 1 is read as 1. Its next edit has to mend it.

Direct pushes go around such a rule. The settings page marks it, the API answers
`"direct_push_bypasses": true` for it, and the server names its repository in a
warning at every start. A later release will turn `require_pr` on in these
rules. Do it yourself before that, and add the people who should go on pushing
directly to `allowed_push_users`: the upgrade adds nobody.

A new branch under `require_signed_commits` is checked only for commits that no
other branch under such a rule had before the push. Branches of the same push do not
count for each other. Commits that are only on other branches or on tags are checked,
and a branch that already exists is checked for every commit it did not have.

A rule is not applied to the past: commits a branch had when it came under the rule
stay there, signed or not, and a new branch that begins at them is let through. It
adds no commit that a protected branch does not have already. So a release branch can
begin at a `main` that is older than its rule. This goes for all branches under such
rules together: when `legacy/*` comes under one with an unsigned history, a new
`release/x` can begin there too.

A pull request is opened only into a branch that exists.

## Which status checks count

A name in `required_status_checks` is compared to the letter, case included; only
invisible characters, spaces at either end and the way an accent is composed make
no difference. It is the name of

- a **job** of the pull request's pipeline, or of the branch's own at the same commit
  when the pull request's has no such job or skipped it. A job that the pull request's
  pipeline ran and that did not pass is not made good by the branch's; or
- a **commit status** reported on the head commit by somebody with write access
  to the repository the pull request is in, through
  `POST /api/v1/repos/{owner}/{name}/statuses/{sha}` or the
  [external CI webhook](api.md#reports-from-an-external-ci). What is reported to
  a fork stays in the fork.

When there is both a job and a status of one name, both must have passed. A
pipeline that ran on the commit must be green whatever the names say, unless it
[ran nothing](#a-pipeline-that-ran-nothing). A commit that has no pipeline is judged
by the statuses alone, if the rule names checks and at least one of them was
reported; a rule that names none always needs a pipeline of this server.

A token created with `deny_protected_merge` cannot report a check that a rule
of the repository names: the answer is `403`, and the audit log records it.

A reported name and a new name in a rule may not hold an invisible character,
begin or end with a space, or be in another form than Unicode's NFC: the answer is
`400`. An emoji keeps what it is written with. A rule saved earlier with such a
name keeps working: it waits for the check that reads the same, and only a name
added to it is checked.

### A pipeline that ran nothing

A pipeline every job of which was skipped is `skipped`, not `success`: it has
checked nothing. The usual cause is an `if:` that is false for the event, such as
`github.event_name == 'push'` in a pipeline of a pull request.

- A rule that names no checks refuses the merge with `403`, and auto-merge stays
  pending. The message says that every job was skipped. Let at least one job run for
  the pull request, or name the checks the rule requires.
- A rule that names its checks is judged by them alone. A job that was skipped has
  not passed, whatever the rest of the pipeline did. One that the pull request's
  pipeline skipped may still pass in the branch's own pipeline at the same commit. The
  head of a fork has no pipeline of a branch here.

One job that ran is enough for a pipeline to be `success`, also one that failed and
[was allowed to](ci.md#jobs). A pipeline that an earlier version stored as a `success`
is judged by its jobs in the same way.

## Whose approval counts

"Requires N approvals" means that N people who did **not** make the change, and
who could have pushed it, looked at its current head commit. The change is what
the pull request brings, less what [was accepted before](#what-was-accepted-before). An approval by a
bot or by somebody without write access is shown and does not count. Neither
does one by anybody whose change it is:

| Who | Counts as an author | Known from |
|---|---|---|
| Whoever opened the pull request | yes | the pull request |
| **Everybody who pushed** a branch to a commit that is in the pull request now | yes — not only the last to push; on any branch of the repository the head is in, or of the base; by `git push`, forced or not, the branches API, the web editor or an applied suggestion | the server's own record of the push |
| The **author** and the **committer** named in such a commit | yes, by the e-mail of their account, in any case of letters | the commit |
| The owner of a **bot** that did any of the above | yes, also after the bot is deleted | the bot's account when it pushed |
| Whoever **added the deploy key** a branch was pushed with | yes, while the account exists when the key pushes | the key when it pushed |
| Whoever **started the agent run** that opened the pull request, worked on it or pushed to it | yes — by assigning the issue or by a mention | the run |
| Somebody in a **`Co-authored-by:`** line | **no** | — |

The refused merge names each approval that did not count and says why.

Some of these deserve a reason:

- **The push decides, not the e-mail.** The names in a commit are whatever the
  committer's configuration says, so they prove nothing. They only ever take an
  approval away. For a push made before the server kept a record they are all
  there is: such a push is judged by the e-mails in its commits, so whoever
  pushed somebody else's commits back then is not known.
- **The record comes first.** The server writes down who pushes before it moves
  the branch, and refuses a push it cannot write down. A push that fails after
  that leaves a note of the attempt, which holds nobody to anything they did not
  bring.
- **A co-author stays a reviewer.** Anyone writes that line about anyone, and
  this server writes the reviewer's name there when their suggestion is applied.
  Counting it would take away the approval of whoever reviews with suggestions.
- **A deploy key that can write is a shared secret.** The server knows who added it, not
  who has it, so the approval of somebody else who pushed with it counts. Where approvals
  are required, give a robot an account of its own rather than a key: a bot has an owner,
  who is held to what it pushes. Do not keep such a key where people who may approve can
  read it, as in the secrets of a repository they can write workflows for.
- **A deleted account still pushed.** It cannot approve any more, and nobody
  else's approval is mistaken for its own.

### What was accepted before

**What clears its authors:** when `develop` goes into `main`, whoever wrote or
pushed work that this server merged into `develop` by a **merge commit** is not
an author of the release on that account, if somebody whose approval would count
by the table above approved the very commit that was merged, or merged it.

**What does not:** a squash or a rebase, whoever approved it; a pull request only
its authors approved or merged; a push past any pull request; a merge that came
with an import. Everybody who took part in such work is an author of the release
too.

**Where it cannot be told:** when the release brings more than 80,000 commits, more
than 200 merged pull requests or 20,000 commits in those, or the commits of one can no
longer be read, nobody can be told from its authors and no approval counts. The
refused merge says which it is. Release in smaller parts, or have an administrator of the repository
turn `require_approval` off in the rule for that merge, which needs no approval
and is written to the audit log.

**What a small team does:** merge into `develop` by merge commits, each approved
or merged by somebody who did not work on it, and release before it gets that
large; otherwise the release needs an approval by somebody who took no part.

> **Protect the branch the work goes into as well.** This only settles who may
> approve the release. A rule with `require_approval` on `develop` has the work
> looked at when it is merged, while it is small.

### Beside GitHub

GitHub refuses the approval of whoever opened the pull request. Everybody else
who pushed is covered by an option: "the most recent reviewable push must be
approved by someone other than the person who pushed it" ([about protected
branches][gh-protected], [rules for rulesets][gh-rulesets]). For a pull request
its agent opened, the approval of the person who asked for it does not count
([reviewing Copilot's output][gh-copilot]).

Plombir Git has no such option: it is always on, and it looks at every push
that brought a commit still in the pull request, not only the last. With the
last push alone, two people who each wrote half of a change could not approve
it only depending on who pushed second.

### What follows from it

- In a small team a pull request may have nobody left to approve it: everybody
  pushed to it, or `develop` is merged into `main` after everybody pushed to it
  directly. Work that goes into `develop` by merge commits somebody else looked
  at does not have this problem; working alone with a bot, see [one person and their
  agent](mcp.md#one-person-and-their-agent).
- A reviewer who pushes a fix to the pull request becomes one of its authors.
  A suggestion somebody else applies does not do that to them.
- Whoever writes a commit can put somebody's e-mail into it and so take that
  person's approval away. That can hold a merge up; it can never open one.

## Requested changes

While a rule requires approvals, a request for changes by a person with write
access holds the merge, however many others approved. It stands until that
person approves the pull request, at whatever commit, or somebody with write
access dismisses the review; a new push does not lift it. The refusal names who it waits for. GitHub does [the
same][gh-protected].

[gh-protected]: https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches
[gh-rulesets]: https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets
[gh-copilot]: https://docs.github.com/en/copilot/how-tos/copilot-on-github/use-copilot-agents/review-copilot-output
