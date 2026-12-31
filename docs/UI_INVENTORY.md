# Plombir Git — UI Inventory (generated)

> **Generated file.** Regenerate instead of editing by hand:
> `node scripts/ui-inventory.mjs`
>
> Built from the router (`crates/rg-http/src/routes.rs`), API client
> (`web/src/lib/api`), pages (`web/src/routes`), and shared components
> (`web/src/lib/components`). See also `docs/FEATURE_INVENTORY.md`.
>
> **Coverage meaning.** `rust` and `smoke` only prove that executable
> tests name the route method and full URL. Comments and another method
> on the same URL do not count. `web` requires an executable API client
> call or a URL next to its transport (`request`, `downloadApiFile`,
> `fetch`, or `WebSocket`); navigation alone does not count. `browser`
> names a live control or passive call and checks its actual response
> against `Access` for both an owner and an outsider.

## Summary

| | |
|---|---|
| Router routes (with declared `Access`) | 497 |
| Reachable from the browser | 339 (68%) |
| Layout modules | 3 |
| Pages | 76 |
| Interactive controls | 1192 |
| Controls calling an API | 399 |
| Controls from shared components | 500 |
| Browser sweep: scenarios / inventory entries / routes | 55 / 207 / 197 |
| **UI routes without a web/smoke/browser test** | **9** |
| UI routes without corpus or browser coverage | 0 |

## By access level

| `Access` | routes | reachable from UI | no frontend test | no corpus/browser coverage |
|---|---:|---:|---:|---:|
| `RepoRead` | 122 | 76 | 4 | 1 |
| `RepoWrite` | 90 | 64 | 0 | 6 |
| `User` | 67 | 56 | 3 | 0 |
| `RepoAdmin` | 55 | 50 | 0 | 4 |
| `InstanceAdmin` | 33 | 28 | 0 | 1 |
| `Public` | 25 | 10 | 2 | 0 |
| `RepoAuthRead` | 24 | 23 | 0 | 0 |
| `OrgAdmin` | 23 | 18 | 0 | 3 |
| `Foreign:RUNNER_AUTH_LAYER` | 17 | 0 | 0 | 0 |
| `Foreign:oci.rs` | 14 | 0 | 0 | 0 |
| `Foreign:git_http.rs` | 6 | 0 | 0 | 0 |
| `OrgRead` | 5 | 4 | 0 | 0 |
| `Foreign:api/lfs_locks.rs` | 4 | 2 | 0 | 0 |
| `PublicFiltered` | 3 | 3 | 0 | 0 |
| `RepoOwner` | 3 | 3 | 0 | 0 |
| `Foreign:api/lfs.rs` | 3 | 0 | 0 | 0 |
| `Foreign:ws.rs` | 2 | 2 | 0 | 0 |
| `Foreign:api/ci_oidc.rs` | 1 | 0 | 0 | 0 |

## Pages

| Page | controls | call an API | from components |
|---|---:|---:|---:|
| `/[owner]/[repo]/pulls/[number]` | 86 | 44 | 34 |
| `/[owner]/[repo]/issues/[number]` | 48 | 21 | 24 |
| `/[owner]/[repo]/boards` | 43 | 15 | 15 |
| `/[owner]/[repo]` | 34 | 5 | 17 |
| `/[owner]/[repo]/pulls` | 34 | 9 | 13 |
| `/orgs/[name]` | 34 | 12 | 5 |
| `/[owner]/[repo]/pipelines` | 30 | 13 | 16 |
| `/[owner]/[repo]/issues` | 29 | 6 | 13 |
| `/[owner]/[repo]/releases` | 28 | 13 | 11 |
| `/admin/users` 🔒 | 28 | 9 | 5 |
| `/settings/agents` | 26 | 8 | 15 |
| `/[owner]/[repo]/milestones` | 25 | 8 | 13 |
| `/settings/security` | 25 | 11 | 7 |
| `/[owner]/[repo]/blob/[...path]` | 24 | 9 | 10 |
| `/[owner]/[repo]/wiki/[title]` | 24 | 9 | 13 |
| `/[owner]/[repo]/packages` | 22 | 11 | 11 |
| `/[owner]/[repo]/time_tracking` | 22 | 10 | 15 |
| `/[owner]/[repo]/branches` | 21 | 6 | 11 |
| `/[owner]/[repo]/wiki` | 21 | 6 | 13 |
| `/admin/settings` 🔒 | 21 | 10 | 3 |
| `/[owner]/[repo]/releases/new` | 20 | 5 | 10 |
| `/[owner]/[repo]/settings` | 20 | 5 | 6 |
| `/dashboard` | 20 | 4 | 2 |
| `/[owner]/[repo]/network` | 18 | 6 | 10 |
| `/imports` | 18 | 3 | 3 |
| `/[owner]/[repo]/releases/edit/[id]` | 17 | 5 | 10 |
| `/[owner]/[repo]/tags` | 17 | 5 | 11 |
| `/[owner]/[repo]/commits` | 16 | 6 | 12 |
| `/[owner]/[repo]/packages/[format]/[...name]` | 16 | 6 | 10 |
| `/[owner]/[repo]/packages/upload` | 16 | 5 | 10 |
| `/[owner]/[repo]/settings/branches` | 16 | 2 | 3 |
| `/settings/profile` | 16 | 8 | 3 |
| `/[owner]/[repo]/commits/[sha]` | 14 | 7 | 10 |
| `/[owner]/[repo]/settings/webhooks` | 14 | 6 | 3 |
| `/[owner]/[repo]/wiki/[title]/history` | 14 | 5 | 10 |
| `/login` | 14 | 1 | 1 |
| `/admin/runners` 🔒 | 13 | 4 | 4 |
| `/[owner]/[repo]/compare/[...spec]` | 12 | 4 | 10 |
| `/[owner]/[repo]/packages/[format]` | 12 | 4 | 10 |
| `/admin/hooks` 🔒 | 12 | 6 | 12 |
| `/orgs/[name]/hooks` | 12 | 6 | 12 |
| `/search` | 11 | 0 | 0 |
| `/[owner]/[repo]/settings/environments` | 10 | 2 | 3 |
| `/[owner]/[repo]/settings/labels` | 10 | 2 | 2 |
| `/[owner]/[repo]/settings/push-mirrors` | 10 | 4 | 3 |
| `/[owner]/[repo]/edit/[...path]` | 9 | 0 | 9 |
| `/[owner]/[repo]/new` | 9 | 0 | 9 |
| `/[owner]/[repo]/settings/collaborators` | 9 | 3 | 3 |
| `/[owner]/[repo]/settings/mirror` | 9 | 4 | 3 |
| `/admin/audit` 🔒 | 9 | 6 | 1 |
| `/[owner]/[repo]/settings/ci-secrets` | 8 | 2 | 3 |
| `/[owner]/[repo]/settings/deploy-keys` | 8 | 2 | 3 |
| `/[owner]/[repo]/settings/lfs-storage` | 8 | 4 | 3 |
| `/[owner]/[repo]/settings/tags` | 8 | 2 | 3 |
| `/admin/orgs` 🔒 | 8 | 3 | 1 |
| `/orgs` | 8 | 1 | 0 |
| `/settings/agents/[bot]/runs` | 8 | 1 | 0 |
| `/settings/notifications` | 8 | 5 | 0 |
| `/settings/signing-keys` | 8 | 2 | 3 |
| `/` | 7 | 1 | 0 |
| `/[owner]/[repo]/settings/retention` | 7 | 3 | 3 |
| `/settings/ssh-keys` | 7 | 2 | 3 |
| `/settings/tokens` | 7 | 2 | 4 |
| `/[owner]` | 6 | 0 | 2 |
| `/admin` 🔒 | 6 | 0 | 0 |
| `/notifications` | 6 | 3 | 2 |
| `/[owner]/[repo]/settings/lfs-locks` | 5 | 2 | 3 |
| `/help` | 5 | 0 | 0 |
| `/reset-password` | 5 | 1 | 0 |
| `/[owner]/[repo]/settings/ci-variables` | 4 | 0 | 4 |
| `/orgs/[name]/variables` | 4 | 0 | 4 |
| `/explore` | 3 | 2 | 0 |
| `/forgot-password` | 3 | 1 | 0 |
| `/register` | 3 | 0 | 0 |
| `/verify-email` | 3 | 1 | 0 |
| `/[owner]/[repo]/settings/runners` | 1 | 0 | 0 |

## Test plan: control → route → access level

Each row is an end-to-end scenario. `Access` defines which actor may
succeed and which must be denied.

### Global layout requests

| Scope | Source | Call | `Access` | test |
|---|---|---|---|---|
| `/` | `instance.get` | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| `/` | `web/src/routes/+layout.svelte#checkBackendReadiness` | `GET /health` | `Public` | rust+smoke |
| `/[owner]/[repo]` | `repos.get` | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :157 | `GET /api/v1/repos/explore` | `PublicFiltered` | rust+web+smoke |

### `/[owner]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| _(page load)_ | — | `GET /api/v1/repos/{owner}` | `PublicFiltered` | rust+web |
| _(page load)_ | — | `GET /api/v1/orgs/{name}` | `OrgRead` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/orgs` | `User` | rust+web+smoke |

### `/[owner]/[repo]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :522 | `GET /api/v1/repos/{owner}/{name}/tree` | `RepoRead` | rust+web |
| i18n:common.retry | :522 | `GET /api/v1/repos/{owner}/{name}/blob/{*path}` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke+browser |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web+browser |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web+browser |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke+browser |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/raw/{*path}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/tree` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/log` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/tags` | `RepoRead` | web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/tree/commits` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/commit-count` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/files` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/languages` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |

### `/[owner]/[repo]/blob/[...path]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:repo.blob.hide_blame | :595 | `GET /api/v1/repos/{owner}/{name}/blame/{*path}` | `RepoRead` | web |
| i18n:repo.blob.download | :615 | `GET /api/v1/repos/{owner}/{name}/raw/{*path}` | `RepoRead` | rust+web |
| i18n:repo.blob.delete_file | :629 | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| i18n:repo.blob.deleting | :679 | `DELETE /api/v1/repos/{owner}/{name}/contents/{*path}` | `RepoWrite` | rust+web+browser |
| i18n:repo.blob.download | :701 | `GET /api/v1/repos/{owner}/{name}/raw/{*path}` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/raw/{*path}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/blob/{*path}` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/files` | `RepoRead` | rust+web |

### `/[owner]/[repo]/boards`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.create | :543 | `POST /api/v1/repos/{owner}/{name}/boards` | `RepoWrite` | rust+web+browser |
| i18n:common.create | :543 | `GET /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoRead` | rust+web+browser |
| i18n:board.more_issues | :572 | `GET /api/v1/repos/{owner}/{name}/issues` | `RepoRead` | rust+web |
| i18n:common.save | :576 | `PATCH /api/v1/repos/{owner}/{name}/boards/{id}/cards/{card_id}` | `RepoWrite` | web+browser |
| i18n:common.save | :576 | `GET /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoRead` | rust+web |
| &times; | :603 | `DELETE /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoWrite` | rust+web+browser |
| &times; | :603 | `GET /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoRead` | rust+web |
| i18n:common.save | :645 | `PATCH /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoWrite` | web+browser |
| &times; | :682 | `DELETE /api/v1/repos/{owner}/{name}/boards/{id}/columns/{col_id}` | `RepoWrite` | rust+web+browser |
| ↑ | :697 | `POST /api/v1/repos/{owner}/{name}/boards/{id}/cards/reorder` | `RepoWrite` | rust+web |
| ↑ | :697 | `GET /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoRead` | rust+web |
| ↓ | :704 | `POST /api/v1/repos/{owner}/{name}/boards/{id}/cards/reorder` | `RepoWrite` | rust+web+browser |
| ↓ | :704 | `GET /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoRead` | rust+web |
| &times; | :712 | `DELETE /api/v1/repos/{owner}/{name}/boards/{id}/cards/{card_id}` | `RepoWrite` | rust+web+browser |
| i18n:board.moveTo | :723 | `POST /api/v1/repos/{owner}/{name}/boards/{id}/cards/{card_id}/move` | `RepoWrite` | rust+web+browser |
| i18n:board.moveTo | :723 | `GET /api/v1/repos/{owner}/{name}/boards/{id}` | `RepoRead` | rust+web |
| i18n:common.add | :742 | `POST /api/v1/repos/{owner}/{name}/boards/{id}/columns/{col_id}/cards` | `RepoWrite` | rust+web+browser |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/boards` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/issues` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/branches`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| (showCreate = false)} disabled= > | :187 | `POST /api/v1/repos/{owner}/{name}/branches` | `RepoWrite` | rust+web |
| (showCreate = false)} disabled= > | :187 | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| (showCreate = false)} disabled= > | :187 | `GET /api/v1/repos/{owner}/{name}/branches/protection` | `RepoRead` | rust+web |
| i18n:repo.branches.deleting | :263 | `DELETE /api/v1/repos/{owner}/{name}/branches/{branch}` | `RepoWrite` | rust+web+smoke |
| i18n:repo.branches.deleting | :263 | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| i18n:repo.branches.deleting | :263 | `GET /api/v1/repos/{owner}/{name}/branches/protection` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/commits`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :191 | `GET /api/v1/repos/{owner}/{name}/log` | `RepoRead` | rust+web |
| i18n:common.loading | :233 | `GET /api/v1/repos/{owner}/{name}/log` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/commits/[sha]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :197 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/status` | `RepoRead` | rust+web+browser |
| i18n:common.retry | :197 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/statuses` | `RepoRead` | rust+web+browser |
| i18n:common.retry | :197 | `GET /api/v1/repos/{owner}/{name}/log` | `RepoRead` | rust+web |
| i18n:common.retry | :197 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/signature` | `RepoRead` | rust+web+browser |
| i18n:common.retry | :197 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/diff` | `RepoRead` | rust+web+browser |
| i18n:common.retry | :251 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/status` | `RepoRead` | rust+web |
| i18n:common.retry | :251 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/statuses` | `RepoRead` | rust+web |
| i18n:common.retry | :251 | `GET /api/v1/repos/{owner}/{name}/log` | `RepoRead` | rust+web |
| i18n:common.retry | :251 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/signature` | `RepoRead` | rust+web |
| i18n:common.retry | :251 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/diff` | `RepoRead` | rust+web |
| i18n:common.retry | :266 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/status` | `RepoRead` | rust+web |
| i18n:common.retry | :266 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/statuses` | `RepoRead` | rust+web |
| i18n:common.retry | :266 | `GET /api/v1/repos/{owner}/{name}/log` | `RepoRead` | rust+web |
| i18n:common.retry | :266 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/signature` | `RepoRead` | rust+web |
| i18n:common.retry | :266 | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/diff` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/compare/[...spec]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/compare` | `RepoRead` | rust+web |

### `/[owner]/[repo]/edit/[...path]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/blob/{*path}` | `RepoRead` | rust+web |
| _(page load)_ | — | `POST /api/v1/repos/{owner}/{name}/contents/{*path}` | `RepoWrite` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |

### `/[owner]/[repo]/issues`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:issues.new | :338 | `GET /api/v1/repos/{owner}/{name}/issue_templates` | `RepoRead` | rust+web+browser |
| i18n:issues.new | :338 | `GET /api/v1/repos/{owner}/{name}/issue_config` | `RepoRead` | rust+web+browser |
| toggleLabel(label.name, event.currentTarget.checked)} /> }> | :396 | `POST /api/v1/repos/{owner}/{name}/issues` | `RepoAuthRead` | rust+web+browser |
| toggleLabel(label.name, event.currentTarget.checked)} /> }> | :396 | `GET /api/v1/repos/{owner}/{name}/issues` | `RepoRead` | rust+web+browser |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/milestones/{id}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/issues/[number]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :626 | `GET /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoRead` | rust+web |
| i18n:common.retry | :626 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.retry | :626 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| i18n:common.retry | :626 | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| i18n:common.retry | :626 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |
| i18n:common.retry | :626 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| i18n:common.retry | :626 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` | `RepoRead` | rust+web |
| i18n:common.loading | :685 | `PATCH /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoWrite` | rust+web |
| i18n:common.loading | :685 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` | `RepoRead` | rust+web |
| i18n:common.loading | :685 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.loading | :685 | `GET /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoRead` | rust+web |
| i18n:common.loading | :685 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| i18n:common.loading | :685 | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| i18n:common.loading | :685 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |
| i18n:common.loading | :685 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| i18n:agent_runs.cancelling | :748 | `POST /api/v1/repos/{owner}/{name}/agent-runs/{id}/cancel` | `RepoAuthRead` | rust+web+browser |
| i18n:agent_runs.cancelling | :748 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` | `RepoRead` | rust+web |
| i18n:agent_runs.cancelling | :748 | `GET /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoRead` | rust+web |
| i18n:agent_runs.cancelling | :748 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoRead` | rust+web |
| i18n:agent_runs.cancelling | :748 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| i18n:agent_runs.cancelling | :748 | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| i18n:agent_runs.cancelling | :748 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |
| i18n:agent_runs.cancelling | :748 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| i18n:common.saving | :798 | `PATCH /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.saving | :798 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.saving | :798 | `GET /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoRead` | rust+web |
| i18n:common.saving | :798 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| i18n:common.saving | :798 | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| i18n:common.saving | :798 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |
| i18n:common.saving | :798 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| i18n:common.saving | :798 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` | `RepoRead` | rust+web |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `POST /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoAuthRead` | rust+web+browser |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `GET /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoRead` | rust+web+browser |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoRead` | rust+web+browser |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web+browser |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web+browser |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| setIssueState(issue?.state === 'open' ? 'closed' : 'open')}  | :816 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` | `RepoRead` | rust+web+browser |
| i18n:issues.close_issue | :821 | `PATCH /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoWrite` | rust+web+browser |
| i18n:issues.close_issue | :821 | `GET /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoRead` | rust+web |
| i18n:issues.close_issue | :821 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoRead` | rust+web |
| i18n:issues.close_issue | :821 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| i18n:issues.close_issue | :821 | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| i18n:issues.close_issue | :821 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |
| i18n:issues.close_issue | :821 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| i18n:issues.close_issue | :821 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` | `RepoRead` | rust+web |
| i18n:common.deleting | :852 | `DELETE /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.deleting | :852 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.deleting | :852 | `GET /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoRead` | rust+web |
| i18n:common.deleting | :852 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| i18n:common.deleting | :852 | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| i18n:common.deleting | :852 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |
| i18n:common.deleting | :852 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| i18n:common.deleting | :852 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` | `RepoRead` | rust+web |
| i18n:common.deleting | :868 | `DELETE /api/v1/repos/{owner}/{name}/issues/{number}` | `RepoAdmin` | rust+web+browser |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `DELETE /api/v1/repos/{owner}/{name}/issues/{number}/subscription` | `RepoAuthRead` | web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}/subscription` | `RepoAuthRead` | web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `PUT /api/v1/repos/{owner}/{name}/issues/{number}/subscription` | `RepoAuthRead` | web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `PUT /api/v1/repos/{owner}/{name}/pulls/{number}/subscription` | `RepoAuthRead` | web |
| upload | `AttachmentPanel` | `POST /api/v1/repos/{owner}/{name}/issues/{number}/assets` | `RepoWrite` | rust+web |
| upload | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/issues/{number}/assets` | `RepoRead` | rust+web |
| → item.browser_download_url | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/issues/{number}/assets/{attachment_id}` | `RepoRead` | rust |
| i18n:attachments.delete | `AttachmentPanel` | `DELETE /api/v1/repos/{owner}/{name}/issues/{number}/assets/{attachment_id}` | `RepoWrite` | rust+web |
| i18n:attachments.delete | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/issues/{number}/assets` | `RepoRead` | rust+web |
| () => toggle(summary.content) | `ReactionBar` | `POST /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/reactions` | `RepoAuthRead` | rust+web |
| () => toggle(summary.content) | `ReactionBar` | `DELETE /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/reactions/{reaction_id}` | `RepoAuthRead` | rust+web |
| () => choose(content, close) | `ReactionBar` | `POST /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/reactions` | `RepoAuthRead` | rust+web |
| () => choose(content, close) | `ReactionBar` | `DELETE /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/reactions/{reaction_id}` | `RepoAuthRead` | rust+web |
| upload | `AttachmentPanel` | `POST /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/assets` | `RepoWrite` | rust+web |
| upload | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/assets` | `RepoRead` | rust+web |
| → item.browser_download_url | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/assets/{attachment_id}` | `RepoRead` | rust |
| i18n:attachments.delete | `AttachmentPanel` | `DELETE /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/assets/{attachment_id}` | `RepoWrite` | rust+web |
| i18n:attachments.delete | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/assets` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/issues/{number}/subscription` | `RepoAuthRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/subscription` | `RepoAuthRead` | rust+web |

### `/[owner]/[repo]/milestones`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:milestones.name | :275 | `POST /api/v1/repos/{owner}/{name}/milestones` | `RepoWrite` | rust+web+browser |
| i18n:milestones.name | :275 | `PATCH /api/v1/repos/{owner}/{name}/milestones/{id}` | `RepoWrite` | rust+web+browser |
| i18n:milestones.name | :275 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web+browser |
| i18n:common.edit | :365 | `GET /api/v1/repos/{owner}/{name}/milestones/{id}` | `RepoRead` | rust+web+browser |
| i18n:milestones.close | :366 | `PATCH /api/v1/repos/{owner}/{name}/milestones/{id}` | `RepoWrite` | rust+web |
| i18n:milestones.close | :366 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| i18n:common.delete | :369 | `DELETE /api/v1/repos/{owner}/{name}/milestones/{id}` | `RepoWrite` | rust+browser |
| i18n:common.delete | :369 | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/network`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :101 | `GET /api/v1/repos/{owner}/{name}/stargazers` | `RepoRead` | rust+web+browser |
| i18n:common.retry | :155 | `GET /api/v1/repos/{owner}/{name}/forks` | `RepoRead` | rust+web+browser |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/new`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| _(page load)_ | — | `POST /api/v1/repos/{owner}/{name}/contents/{*path}` | `RepoWrite` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |

### `/[owner]/[repo]/packages`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.next | :254 | `GET /api/v1/repos/{owner}/{name}/packages/oci/images` | `RepoRead` | rust+web |
| i18n:common.delete | :268 | `DELETE /api/v1/repos/{owner}/{name}/packages/oci/images/{digest}` | `RepoWrite` | rust+web |
| i18n:common.delete | :268 | `GET /api/v1/repos/{owner}/{name}/packages/oci/images` | `RepoRead` | rust+web |
| i18n:common.retry | :280 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/list` | `RepoRead` | rust+web |
| i18n:common.retry | :280 | `GET /api/v1/repos/{owner}/{name}/packages` | `RepoRead` | rust+web |
| i18n:common.all | :289 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/list` | `RepoRead` | rust+web |
| i18n:common.all | :289 | `GET /api/v1/repos/{owner}/{name}/packages` | `RepoRead` | rust+web |
| i18n:common.search | :304 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/list` | `RepoRead` | rust+web |
| i18n:common.search | :304 | `GET /api/v1/repos/{owner}/{name}/packages` | `RepoRead` | rust+web |
| i18n:common.previous | :343 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/list` | `RepoRead` | rust+web |
| i18n:common.previous | :343 | `GET /api/v1/repos/{owner}/{name}/packages` | `RepoRead` | rust+web |
| i18n:common.next | :351 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/list` | `RepoRead` | rust+web |
| i18n:common.next | :351 | `GET /api/v1/repos/{owner}/{name}/packages` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/packages/[format]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/list` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/packages/[format]/[...name]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:packages.unyank | :314 | `PATCH /api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}/{version}/yank` | `RepoWrite` | rust+web |
| i18n:packages.unyank | :314 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}/versions` | `RepoRead` | rust+web+browser |
| i18n:packages.unyank | :314 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}` | `RepoRead` | rust+web |
| i18n:common.delete | :345 | `DELETE /api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}/{version}` | `RepoWrite` | rust+web |
| i18n:common.delete | :345 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}` | `RepoRead` | rust+web+browser |
| i18n:common.delete | :345 | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}/versions` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}/{version}/{*file}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/packages/upload`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:packages.format | :147 | `POST /api/v1/repos/{owner}/{name}/packages/{pkg_type}/publish` | `RepoWrite` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/pipelines`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| updateTriggerRef(event.currentTarget.value)} onchange= } pla | :907 | `POST /api/v1/repos/{owner}/{name}/pipelines` | `RepoWrite` | rust+web+browser |
| updateTriggerRef(event.currentTarget.value)} onchange= } pla | :907 | `GET /api/v1/repos/{owner}/{name}/pipelines` | `RepoRead` | rust+web+browser |
| updateTriggerRef(event.currentTarget.value)} onchange= } pla | :907 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}` | `RepoRead` | rust+web+browser |
| updateTriggerRef(event.currentTarget.value)} onchange= } pla | :907 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}/artifacts` | `RepoRead` | rust+web+browser |
| i18n:pipeline.retry | :1040 | `POST /api/v1/repos/{owner}/{name}/pipelines/{id}/retry` | `RepoWrite` | rust+web |
| i18n:pipeline.retry | :1040 | `GET /api/v1/repos/{owner}/{name}/pipelines` | `RepoRead` | rust+web |
| i18n:pipeline.retry | :1040 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}` | `RepoRead` | rust+web |
| i18n:pipeline.retry | :1040 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}/artifacts` | `RepoRead` | rust+web |
| i18n:pipeline.cancel | :1043 | `POST /api/v1/repos/{owner}/{name}/pipelines/{id}/cancel` | `RepoWrite` | rust+web |
| i18n:pipeline.play_manual | :1114 | `POST /api/v1/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}/play` | `RepoWrite` | rust+web |
| i18n:pipeline.play_manual | :1114 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}` | `RepoRead` | rust+web |
| i18n:pipeline.play_manual | :1114 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}/artifacts` | `RepoRead` | rust+web |
| i18n:pipeline.approve_environment | :1117 | `POST /api/v1/repos/{owner}/{name}/pipelines/{pipeline_id}/jobs/{job_id}/approve` | `RepoAuthRead` | rust+web |
| i18n:pipeline.approve_environment | :1117 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}` | `RepoRead` | rust+web |
| i18n:pipeline.approve_environment | :1117 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}/artifacts` | `RepoRead` | rust+web |
| i18n:pipeline.artifact_downloading | :1158 | `GET /api/v1/artifacts/{id}/download` | `RepoRead` | rust+web |
| i18n:pipeline.artifact_deleting | :1164 | `DELETE /api/v1/artifacts/{id}` | `RepoWrite` | rust+web |
| i18n:pipeline.log.all_steps | :1212 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}/steps/{number}/log` | `RepoRead` | rust+web |
| . | :1220 | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}/steps/{number}/log` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/pipelines/workflow-dispatch` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/ws/job/{job_id}` | `Foreign:ws.rs` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}/log` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/pulls`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:pulls.new | :530 | `GET /api/v1/repos/{owner}/{name}/pull_request_template` | `RepoRead` | rust+web+browser |
| i18n:common.retry | :563 | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| selectHeadRepo(event.currentTarget.value)} disabled= > / / ` | :573 | `POST /api/v1/repos/{owner}/{name}/pulls` | `RepoAuthRead` | rust+web+browser |
| selectHeadRepo(event.currentTarget.value)} disabled= > / / ` | :573 | `GET /api/v1/repos/{owner}/{name}/pulls` | `RepoRead` | rust+web+browser |
| / / ` : ''} | :577 | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| i18n:common.retry | :598 | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/milestones/{id}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/forks` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/pulls/[number]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:pulls.head_moved_reload | :914 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.head_moved_reload | :914 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.head_moved_reload | :914 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.head_moved_reload | :914 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.head_moved_reload | :914 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.head_moved_reload | :914 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.head_moved_reload | :914 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:common.retry | :916 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:common.retry | :916 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:common.retry | :916 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:common.retry | :916 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.retry | :916 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:common.retry | :916 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:common.retry | :916 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:common.retry | :932 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:common.retry | :932 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:common.retry | :932 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:common.retry | :932 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.retry | :932 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:common.retry | :932 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:common.retry | :932 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.mark_ready | :953 | `PATCH /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoWrite` | rust+web+browser |
| i18n:pulls.mark_ready | :953 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.mark_ready | :953 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.mark_ready | :953 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.mark_ready | :953 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.mark_ready | :953 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.mark_ready | :953 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.mark_ready | :953 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| × | :1016 | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers/{username}` | `RepoWrite` | rust+browser |
| × | :1016 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| × | :1016 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| × | :1016 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| × | :1016 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| × | :1016 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| × | :1016 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| × | :1016 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.reviewers.request | :1032 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoWrite` | rust+web+browser |
| i18n:pulls.reviewers.request | :1032 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.reviewers.request | :1032 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.reviewers.request | :1032 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.reviewers.request | :1032 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.reviewers.request | :1032 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.reviewers.request | :1032 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.reviewers.request | :1032 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/ci-approval` | `RepoWrite` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1051 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/ci-approval` | `RepoWrite` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.fork_ci.approving | :1059 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `PATCH /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoWrite` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.close | :1087 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `PATCH /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoWrite` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.unfinished.reopen | :1090 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.merge.leave_queue | :1109 | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}/merge-queue` | `RepoWrite` | browser |
| i18n:pulls.merge.leave_queue | :1109 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.merge.leave_queue | :1109 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.merge.leave_queue | :1109 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.merge.leave_queue | :1109 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.merge.leave_queue | :1109 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.merge.leave_queue | :1109 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.merge.leave_queue | :1109 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.merge.disable_auto | :1122 | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}/auto-merge` | `RepoWrite` | browser |
| i18n:pulls.merge.disable_auto | :1122 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.merge.disable_auto | :1122 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.merge.disable_auto | :1122 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.merge.disable_auto | :1122 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.merge.disable_auto | :1122 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.merge.disable_auto | :1122 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.merge.disable_auto | :1122 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.merge.merging | :1134 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/merge` | `RepoWrite` | rust+web |
| i18n:pulls.merge.merging | :1134 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.merge.merging | :1134 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.merge.merging | :1134 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.merge.merging | :1134 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.merge.merging | :1134 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.merge.merging | :1134 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.merge.merging | :1134 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.merge.enabling_auto | :1137 | `PUT /api/v1/repos/{owner}/{name}/pulls/{number}/auto-merge` | `RepoWrite` | rust+web+browser |
| i18n:pulls.merge.enabling_auto | :1137 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.merge.enabling_auto | :1137 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.merge.enabling_auto | :1137 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.merge.enabling_auto | :1137 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.merge.enabling_auto | :1137 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.merge.enabling_auto | :1137 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.merge.enabling_auto | :1137 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.merge.joining_queue | :1140 | `PUT /api/v1/repos/{owner}/{name}/pulls/{number}/merge-queue` | `RepoWrite` | rust+web+browser |
| i18n:pulls.merge.joining_queue | :1140 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.merge.joining_queue | :1140 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.merge.joining_queue | :1140 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.merge.joining_queue | :1140 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.merge.joining_queue | :1140 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.merge.joining_queue | :1140 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.merge.joining_queue | :1140 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/reviews/{id}/dismiss` | `RepoWrite` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.review.dismissing | :1192 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/suggestions/apply` | `RepoWrite` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.applying_selected | :1216 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}/suggestion/apply` | `RepoWrite` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1260 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1272 | `PATCH /api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}/resolution` | `RepoWrite` | web |
| i18n:pulls.threads.reopen | :1272 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1272 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1272 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1272 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1272 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1272 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1272 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}/suggestion/apply` | `RepoWrite` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.suggestion.apply | :1340 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1350 | `PATCH /api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}/resolution` | `RepoWrite` | web+browser |
| i18n:pulls.threads.reopen | :1350 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1350 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1350 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1350 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1350 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1350 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.threads.reopen | :1350 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.diff.submit_comment | :1370 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoAuthRead` | rust+web+browser |
| i18n:pulls.diff.submit_comment | :1370 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.diff.submit_comment | :1370 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.diff.submit_comment | :1370 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.diff.submit_comment | :1370 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.diff.submit_comment | :1370 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.diff.submit_comment | :1370 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.diff.submit_comment | :1370 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:common.retry | :1382 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:common.retry | :1382 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:common.retry | :1382 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:common.retry | :1382 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.retry | :1382 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:common.retry | :1382 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:common.retry | :1382 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:pulls.review.submit | :1412 | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoAuthRead` | rust+web+browser |
| i18n:pulls.review.submit | :1412 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web+browser |
| i18n:pulls.review.submit | :1412 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web+browser |
| i18n:pulls.review.submit | :1412 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web+browser |
| i18n:pulls.review.submit | :1412 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web+browser |
| i18n:pulls.review.submit | :1412 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web+browser |
| i18n:pulls.review.submit | :1412 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web+browser |
| i18n:pulls.review.submit | :1412 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web+browser |
| i18n:pulls.changes_load | :1442 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:pulls.changes_load | :1442 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:pulls.changes_load | :1442 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:pulls.changes_load | :1442 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:pulls.changes_load | :1442 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:pulls.changes_load | :1442 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:pulls.changes_load | :1442 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:common.saving | :1454 | `PATCH /api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.saving | :1454 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.saving | :1454 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:common.saving | :1454 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:common.saving | :1454 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:common.saving | :1454 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:common.saving | :1454 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:common.saving | :1454 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:common.deleting | :1488 | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}/comments/{id}` | `RepoAdmin` | web+browser |
| i18n:common.deleting | :1488 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/comments` | `RepoRead` | rust+web |
| i18n:common.deleting | :1488 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoRead` | rust+web |
| i18n:common.deleting | :1488 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/diff` | `RepoRead` | rust+web |
| i18n:common.deleting | :1488 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviews` | `RepoRead` | rust+web |
| i18n:common.deleting | :1488 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/timeline` | `RepoRead` | rust+web |
| i18n:common.deleting | :1488 | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/reviewers` | `RepoRead` | rust+web |
| i18n:common.deleting | :1488 | `GET /api/v1/repos/{owner}/{name}/merge-queue` | `RepoRead` | rust+web |
| i18n:common.deleting | :1504 | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoAdmin` | rust+web+browser |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| upload | `AttachmentPanel` | `POST /api/v1/repos/{owner}/{name}/pulls/{number}/assets` | `RepoWrite` | rust+web |
| upload | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/assets` | `RepoRead` | rust+web |
| → item.browser_download_url | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/assets/{attachment_id}` | `RepoRead` | rust |
| i18n:attachments.delete | `AttachmentPanel` | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}/assets/{attachment_id}` | `RepoWrite` | rust+web |
| i18n:attachments.delete | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/assets` | `RepoRead` | rust+web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `DELETE /api/v1/repos/{owner}/{name}/issues/{number}/subscription` | `RepoAuthRead` | web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `DELETE /api/v1/repos/{owner}/{name}/pulls/{number}/subscription` | `RepoAuthRead` | web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `PUT /api/v1/repos/{owner}/{name}/issues/{number}/subscription` | `RepoAuthRead` | web |
| i18n:subscription.unsubscribe | `ThreadSubscription` | `PUT /api/v1/repos/{owner}/{name}/pulls/{number}/subscription` | `RepoAuthRead` | web |
| upload | `AttachmentPanel` | `POST /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets` | `RepoWrite` | rust+web |
| upload | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets` | `RepoRead` | rust+web |
| → item.browser_download_url | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets/{attachment_id}` | `RepoRead` | rust |
| i18n:attachments.delete | `AttachmentPanel` | `DELETE /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets/{attachment_id}` | `RepoWrite` | rust+web |
| i18n:attachments.delete | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets` | `RepoRead` | rust+web |
| upload | `AttachmentPanel` | `POST /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets` | `RepoWrite` | rust+web |
| upload | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets` | `RepoRead` | rust+web |
| → item.browser_download_url | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets/{attachment_id}` | `RepoRead` | rust |
| i18n:attachments.delete | `AttachmentPanel` | `DELETE /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets/{attachment_id}` | `RepoWrite` | rust+web |
| i18n:attachments.delete | `AttachmentPanel` | `GET /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/assets` | `RepoRead` | rust+web |
| () => toggle(summary.content) | `ReactionBar` | `POST /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions` | `RepoAuthRead` | rust+web |
| () => toggle(summary.content) | `ReactionBar` | `DELETE /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions/{reaction_id}` | `RepoAuthRead` | rust+web |
| () => choose(content, close) | `ReactionBar` | `POST /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions` | `RepoAuthRead` | rust+web |
| () => choose(content, close) | `ReactionBar` | `DELETE /api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions/{reaction_id}` | `RepoAuthRead` | rust+web |
| _(page load)_ | — | `PATCH /api/v1/repos/{owner}/{name}/pulls/{number}` | `RepoWrite` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/issues/{number}/subscription` | `RepoAuthRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/pulls/{number}/subscription` | `RepoAuthRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/milestones` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/commits/{sha}/statuses` | `RepoRead` | rust+web |

### `/[owner]/[repo]/releases`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| (event) => handleAssetUpload(release.id, | :580 | `POST /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoWrite` | rust+web |
| (event) => handleAssetUpload(release.id, | :580 | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| (event) => handleAssetUpload(release.id, | :580 | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |
| (event) => handleAssetUpload(release.id, | :580 | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| (event) => handleAssetUpload(release.id, | :580 | `GET /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoRead` | rust+web |
| (event) => handleAssetUpload(release.id, | :580 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoRead` | rust+web |
| · )} | :600 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/download` | `RepoRead` | rust+web |
| i18n:releases.attestation.verifying | :648 | `POST /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation/verify` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :666 | `POST /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoWrite` | rust+web |
| i18n:releases.attestation.signing | :666 | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| i18n:releases.attestation.signing | :666 | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :666 | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :666 | `GET /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :666 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :678 | `POST /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoWrite` | rust+web |
| i18n:releases.attestation.signing | :678 | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| i18n:releases.attestation.signing | :678 | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :678 | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :678 | `GET /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoRead` | rust+web |
| i18n:releases.attestation.signing | :678 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoRead` | rust+web |
| i18n:common.delete | :704 | `DELETE /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}` | `RepoWrite` | rust+web+browser |
| i18n:common.delete | :704 | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| i18n:common.delete | :704 | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |
| i18n:common.delete | :704 | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| i18n:common.delete | :704 | `GET /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoRead` | rust+web |
| i18n:common.delete | :704 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoRead` | rust+web |
| i18n:common.delete | :741 | `DELETE /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoWrite` | rust+web |
| i18n:common.delete | :741 | `GET /api/v1/instance` | `Public` | rust+web+smoke+browser |
| i18n:common.delete | :741 | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |
| i18n:common.delete | :741 | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| i18n:common.delete | :741 | `GET /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoRead` | rust+web |
| i18n:common.delete | :741 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoRead` | rust+web |
| i18n:common.previous | :756 | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| i18n:common.previous | :756 | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |
| i18n:common.previous | :756 | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| i18n:common.previous | :756 | `GET /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoRead` | rust+web |
| i18n:common.previous | :756 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoRead` | rust+web |
| i18n:common.next | :764 | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| i18n:common.next | :764 | `GET /api/v1/repos/{owner}/{name}/releases` | `RepoRead` | rust+web |
| i18n:common.next | :764 | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| i18n:common.next | :764 | `GET /api/v1/repos/{owner}/{name}/releases/{release_id}/assets` | `RepoRead` | rust+web |
| i18n:common.next | :764 | `GET /api/v1/repos/{owner}/{name}/releases/assets/{asset_id}/attestation` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/releases/edit/[id]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| &nbsp; * | :211 | `PATCH /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoWrite` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/releases/{id}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/releases/new`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| &nbsp; * tagName = tag} > )} &nbsp; * selectedTargetType = ' | :161 | `POST /api/v1/repos/{owner}/{name}/releases` | `RepoWrite` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/tags` | `RepoRead` | web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/settings`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.repository_info.description | :358 | `PATCH /api/v1/repos/{owner}/{name}` | `RepoAdmin` | rust+web+browser |
| i18n:settings.transfer.confirming | :478 | `GET /api/v1/repos/{owner}/{name}/transfer/left-access` | `RepoOwner` | web+browser |
| i18n:settings.transfer.confirming | :478 | `POST /api/v1/repos/{owner}/{name}/transfer` | `RepoOwner` | rust+web |
| i18n:settings.transfer.confirming | :478 | `POST /api/v1/repos/{owner}/{name}/transfer` | `RepoOwner` | rust+web+browser |
| i18n:settings.delete.confirm_button | :532 | `DELETE /api/v1/repos/{owner}/{name}` | `RepoOwner` | rust+web |
| i18n:common.saving | :550 | `PATCH /api/v1/repos/{owner}/{name}` | `RepoAdmin` | rust+web |
| i18n:settings.rename.renaming | :567 | `PATCH /api/v1/repos/{owner}/{name}` | `RepoAdmin` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/branches` | `RepoRead` | rust+web |

### `/[owner]/[repo]/settings/branches`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| )} removeRequiredStatusCheck(index)} disabled= aria-label= ) | :265 | `PATCH /api/v1/repos/{owner}/{name}/branches/protection/{id}` | `RepoAdmin` | rust+web+browser |
| )} removeRequiredStatusCheck(index)} disabled= aria-label= ) | :265 | `POST /api/v1/repos/{owner}/{name}/branches/protection` | `RepoAdmin` | rust+web+browser |
| )} removeRequiredStatusCheck(index)} disabled= aria-label= ) | :265 | `GET /api/v1/repos/{owner}/{name}/branches/protection` | `RepoRead` | rust+web+browser |
| i18n:common.delete | :415 | `DELETE /api/v1/repos/{owner}/{name}/branches/protection/{id}` | `RepoAdmin` | web+browser |
| i18n:common.delete | :415 | `GET /api/v1/repos/{owner}/{name}/branches/protection` | `RepoRead` | rust+web |

### `/[owner]/[repo]/settings/ci-secrets`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.ci_secrets.name | :111 | `PUT /api/v1/repos/{owner}/{name}/actions/secrets/{secret_name}` | `RepoAdmin` | rust+web+browser |
| i18n:settings.ci_secrets.name | :111 | `GET /api/v1/repos/{owner}/{name}/actions/secrets` | `RepoAdmin` | rust+web+browser |
| i18n:settings.ci_secrets.name | :111 | `GET /api/v1/repos/{owner}/{name}/actions/environments` | `RepoRead` | rust+web |
| i18n:common.delete | :111 | `DELETE /api/v1/repos/{owner}/{name}/actions/secrets/{secret_name}` | `RepoAdmin` | rust+web+browser |
| i18n:common.delete | :111 | `GET /api/v1/repos/{owner}/{name}/actions/secrets` | `RepoAdmin` | rust+web |
| i18n:common.delete | :111 | `GET /api/v1/repos/{owner}/{name}/actions/environments` | `RepoRead` | rust+web |

### `/[owner]/[repo]/settings/collaborators`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.collaborators.user_identifier | :271 | `POST /api/v1/repos/{owner}/{name}/collaborators` | `RepoAdmin` | rust+web+smoke+browser |
| i18n:settings.collaborators.user_identifier | :271 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web+browser |
| i18n:common.save | :343 | `GET /api/v1/repos/{owner}/{name}/collaborators/{id}/left-access` | `RepoAdmin` | web |
| i18n:common.save | :343 | `PATCH /api/v1/repos/{owner}/{name}/collaborators/{id}` | `RepoAdmin` | rust+web |
| i18n:common.save | :343 | `PATCH /api/v1/repos/{owner}/{name}/collaborators/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.save | :343 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |
| i18n:common.delete | :351 | `GET /api/v1/repos/{owner}/{name}/collaborators/{id}/left-access` | `RepoAdmin` | web+browser |
| i18n:common.delete | :351 | `DELETE /api/v1/repos/{owner}/{name}/collaborators/{id}` | `RepoAdmin` | rust+web |
| i18n:common.delete | :351 | `DELETE /api/v1/repos/{owner}/{name}/collaborators/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.delete | :351 | `GET /api/v1/repos/{owner}/{name}/collaborators` | `RepoWrite` | rust+web |

### `/[owner]/[repo]/settings/deploy-keys`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.deploy_keys.name | :179 | `POST /api/v1/repos/{owner}/{name}/keys` | `RepoAdmin` | rust+web+browser |
| i18n:settings.deploy_keys.name | :179 | `GET /api/v1/repos/{owner}/{name}/keys` | `RepoAdmin` | rust+web+browser |
| i18n:common.delete | :204 | `DELETE /api/v1/repos/{owner}/{name}/keys/{id}` | `RepoAdmin` | rust+browser |
| i18n:common.delete | :204 | `GET /api/v1/repos/{owner}/{name}/keys` | `RepoAdmin` | rust+web |

### `/[owner]/[repo]/settings/environments`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.environments.name | :112 | `POST /api/v1/repos/{owner}/{name}/actions/environments` | `RepoAdmin` | rust+web+browser |
| i18n:settings.environments.name | :112 | `PUT /api/v1/repos/{owner}/{name}/actions/environments/{id}` | `RepoAdmin` | web+browser |
| i18n:settings.environments.name | :112 | `GET /api/v1/repos/{owner}/{name}/actions/environments` | `RepoRead` | rust+web+browser |
| i18n:common.delete | :119 | `DELETE /api/v1/repos/{owner}/{name}/actions/environments/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.delete | :119 | `GET /api/v1/repos/{owner}/{name}/actions/environments` | `RepoRead` | rust+web |

### `/[owner]/[repo]/settings/labels`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.saving | :337 | `PATCH /api/v1/repos/{owner}/{name}/labels/{id}` | `RepoWrite` | rust+web+browser |
| i18n:common.saving | :337 | `POST /api/v1/repos/{owner}/{name}/labels` | `RepoWrite` | rust+web+browser |
| i18n:common.saving | :337 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web+browser |
| i18n:common.deleting | :357 | `DELETE /api/v1/repos/{owner}/{name}/labels/{id}` | `RepoWrite` | rust+web+browser |
| i18n:common.deleting | :357 | `GET /api/v1/repos/{owner}/{name}/labels` | `RepoRead` | rust+web |

### `/[owner]/[repo]/settings/lfs-locks`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.lfs_locks.force_unlock | :131 | `POST /api/v1/repos/{owner}/{name}/lfs/locks/{id}/unlock` | `Foreign:api/lfs_locks.rs` | rust+web |
| i18n:settings.lfs_locks.more | :145 | `GET /api/v1/repos/{owner}/{name}/lfs/locks` | `Foreign:api/lfs_locks.rs` | rust+web+smoke |

### `/[owner]/[repo]/settings/lfs-storage`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.lfs_storage.scanning | :188 | `GET /api/v1/repos/{owner}/{name}/lfs/orphans` | `RepoAdmin` | rust+web+browser |
| i18n:settings.lfs_storage.remove_selected | :214 | `POST /api/v1/repos/{owner}/{name}/lfs/orphans/prune` | `RepoAdmin` | web |
| i18n:settings.lfs_storage.remove_selected | :214 | `GET /api/v1/repos/{owner}/{name}/lfs/usage` | `RepoAdmin` | web |
| i18n:settings.lfs_storage.remove_selected | :214 | `GET /api/v1/repos/{owner}/{name}/lfs/objects` | `RepoAdmin` | rust+web |
| i18n:settings.lfs_storage.remove | :252 | `POST /api/v1/repos/{owner}/{name}/lfs/orphans/prune` | `RepoAdmin` | web+browser |
| i18n:settings.lfs_storage.remove | :252 | `GET /api/v1/repos/{owner}/{name}/lfs/usage` | `RepoAdmin` | web+browser |
| i18n:settings.lfs_storage.remove | :252 | `GET /api/v1/repos/{owner}/{name}/lfs/objects` | `RepoAdmin` | rust+web+browser |
| i18n:settings.lfs_storage.more | :265 | `GET /api/v1/repos/{owner}/{name}/lfs/usage` | `RepoAdmin` | web |
| i18n:settings.lfs_storage.more | :265 | `GET /api/v1/repos/{owner}/{name}/lfs/objects` | `RepoAdmin` | rust+web |

### `/[owner]/[repo]/settings/mirror`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :300 | `GET /api/v1/repos/{owner}/{name}/mirror` | `RepoAdmin` | rust+web |
| i18n:settings.mirror.url | :304 | `PATCH /api/v1/repos/{owner}/{name}/mirror` | `RepoAdmin` | rust+web+browser |
| i18n:settings.mirror.url | :304 | `POST /api/v1/repos/{owner}/{name}/mirror` | `RepoAdmin` | rust+web+browser |
| i18n:settings.mirror.syncing | :345 | `POST /api/v1/repos/{owner}/{name}/mirror/sync` | `RepoAdmin` | rust+web+browser |
| i18n:settings.mirror.syncing | :345 | `GET /api/v1/repos/{owner}/{name}/mirror` | `RepoAdmin` | rust+web+browser |
| i18n:common.loading | :348 | `DELETE /api/v1/repos/{owner}/{name}/mirror` | `RepoAdmin` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/mirror` | `RepoAdmin` | rust+web |

### `/[owner]/[repo]/settings/push-mirrors`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.push_mirrors.syncing | :293 | `POST /api/v1/repos/{owner}/{name}/push_mirrors/{id}/sync` | `RepoAdmin` | web+browser |
| i18n:settings.push_mirrors.syncing | :293 | `GET /api/v1/repos/{owner}/{name}/push_mirrors` | `RepoAdmin` | rust+web |
| i18n:settings.push_mirrors.disable | :296 | `PATCH /api/v1/repos/{owner}/{name}/push_mirrors/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:settings.push_mirrors.disable | :296 | `GET /api/v1/repos/{owner}/{name}/push_mirrors` | `RepoAdmin` | rust+web |
| i18n:settings.push_mirrors.delete | :299 | `DELETE /api/v1/repos/{owner}/{name}/push_mirrors/{id}` | `RepoAdmin` | web+browser |
| i18n:settings.push_mirrors.delete | :299 | `GET /api/v1/repos/{owner}/{name}/push_mirrors` | `RepoAdmin` | rust+web |
| i18n:settings.push_mirrors.url | :334 | `POST /api/v1/repos/{owner}/{name}/push_mirrors` | `RepoAdmin` | rust+web+browser |
| i18n:settings.push_mirrors.url | :334 | `GET /api/v1/repos/{owner}/{name}/push_mirrors` | `RepoAdmin` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/push_mirrors` | `RepoAdmin` | rust+web |

### `/[owner]/[repo]/settings/retention`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :162 | `GET /api/v1/repos/{owner}/{name}/actions/retention` | `RepoAdmin` | rust+web+browser |
| )} | :164 | `PUT /api/v1/repos/{owner}/{name}/actions/retention` | `RepoAdmin` | web+browser |
| i18n:settings.retention.cleanup | :176 | `DELETE /api/v1/repos/{owner}/{name}/actions/retention/expired` | `RepoAdmin` | rust+web+browser |

### `/[owner]/[repo]/settings/tags`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| ) as part} | :123 | `POST /api/v1/repos/{owner}/{name}/tags/protection` | `RepoAdmin` | rust+web+browser |
| ) as part} | :123 | `PATCH /api/v1/repos/{owner}/{name}/tags/protection/{id}` | `RepoAdmin` | rust+web+browser |
| ) as part} | :123 | `GET /api/v1/repos/{owner}/{name}/tags/protection` | `RepoRead` | rust+web+browser |
| i18n:common.delete | :130 | `DELETE /api/v1/repos/{owner}/{name}/tags/protection/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.delete | :130 | `GET /api/v1/repos/{owner}/{name}/tags/protection` | `RepoRead` | rust+web |

### `/[owner]/[repo]/settings/webhooks`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| application/json application/x-www-form-urlencoded toggleEve | :403 | `POST /api/v1/repos/{owner}/{name}/hooks` | `RepoAdmin` | rust+web+browser |
| application/json application/x-www-form-urlencoded toggleEve | :403 | `GET /api/v1/repos/{owner}/{name}/hooks` | `RepoAdmin` | rust+web+browser |
| (e) => setActive(hook, e.currentTarget.c | :474 | `PATCH /api/v1/repos/{owner}/{name}/hooks/{id}` | `RepoAdmin` | rust+web+browser |
| (e) => setActive(hook, e.currentTarget.c | :474 | `GET /api/v1/repos/{owner}/{name}/hooks` | `RepoAdmin` | rust+web |
| i18n:settings.webhooks.hide_deliveries | :483 | `GET /api/v1/repos/{owner}/{name}/hooks/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:settings.webhooks.hide_deliveries | :483 | `GET /api/v1/repos/{owner}/{name}/hooks/{id}/deliveries` | `RepoAdmin` | rust+web+browser |
| i18n:common.loading | :494 | `DELETE /api/v1/repos/{owner}/{name}/hooks/{id}` | `RepoAdmin` | rust+web+browser |
| i18n:common.loading | :494 | `GET /api/v1/repos/{owner}/{name}/hooks` | `RepoAdmin` | rust+web |
| i18n:common.loading | :512 | `GET /api/v1/repos/{owner}/{name}/hooks/{id}/deliveries` | `RepoAdmin` | rust+web |
| i18n:settings.webhooks.redelivering | :547 | `POST /api/v1/repos/{owner}/{name}/hooks/{id}/deliveries/{delivery_id}/redeliver` | `RepoAdmin` | rust+web+browser |
| i18n:settings.webhooks.redelivering | :547 | `GET /api/v1/repos/{owner}/{name}/hooks/{id}/deliveries` | `RepoAdmin` | rust+web |

### `/[owner]/[repo]/tags`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:repo.tags.deleting | :170 | `DELETE /api/v1/repos/{owner}/{name}/tags/{tag}` | `RepoWrite` | web |
| i18n:repo.tags.deleting | :170 | `GET /api/v1/repos/{owner}/{name}/tags` | `RepoRead` | web |
| i18n:repo.tags.deleting | :170 | `GET /api/v1/repos/{owner}/{name}/tags/protection` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/time_tracking`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| # | :333 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time` | `RepoRead` | rust+web+browser |
| # | :333 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time/total` | `RepoRead` | rust+web+browser |
| i18n:common.retry | :364 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time/total` | `RepoRead` | rust+web |
| i18n:common.add | :394 | `POST /api/v1/repos/{owner}/{name}/issues/{number}/time` | `RepoWrite` | rust+web+browser |
| i18n:common.add | :394 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time` | `RepoRead` | rust+web |
| i18n:common.add | :394 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time/total` | `RepoRead` | rust+web |
| i18n:common.delete | :424 | `DELETE /api/v1/repos/{owner}/{name}/issues/{number}/time/{id}` | `RepoWrite` | rust+web+browser |
| i18n:common.delete | :424 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time` | `RepoRead` | rust+web |
| i18n:common.delete | :424 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time/total` | `RepoRead` | rust+web |
| i18n:common.previous | :433 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time` | `RepoRead` | rust+web |
| i18n:common.next | :436 | `GET /api/v1/repos/{owner}/{name}/issues/{number}/time` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/issues` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/wiki`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| showCreate = false}> | :154 | `POST /api/v1/repos/{owner}/{name}/wiki` | `RepoWrite` | rust+web+browser |
| i18n:wiki.delete | :199 | `DELETE /api/v1/repos/{owner}/{name}/wiki` | `RepoWrite` | web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/wiki` | `RepoRead` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/wiki/[title]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:wiki.history | :361 | `GET /api/v1/repos/{owner}/{name}/wiki/{title}/history` | `RepoRead` | rust+web+browser |
| i18n:wiki.delete | :364 | `DELETE /api/v1/repos/{owner}/{name}/wiki/{title}` | `RepoWrite` | rust+browser |
| i18n:wiki.delete | :364 | `GET /api/v1/repos/{owner}/{name}/wiki/{title}` | `RepoRead` | rust+web |
| i18n:wiki.delete | :364 | `GET /api/v1/repos/{owner}/{name}/wiki` | `RepoRead` | rust+web |
| v | :380 | `GET /api/v1/repos/{owner}/{name}/wiki/{title}/revisions/{rev_id}` | `RepoRead` | rust+web+browser |
| i18n:wiki.restore_version | :390 | `PATCH /api/v1/repos/{owner}/{name}/wiki/{title}` | `RepoWrite` | rust+web |
| i18n:wiki.restore_version | :390 | `GET /api/v1/repos/{owner}/{name}/wiki/{title}` | `RepoRead` | rust+web |
| i18n:wiki.restore_version | :390 | `GET /api/v1/repos/{owner}/{name}/wiki` | `RepoRead` | rust+web |
| i18n:wiki.save_over | :414 | `PATCH /api/v1/repos/{owner}/{name}/wiki/{title}` | `RepoWrite` | rust+web+browser |
| i18n:wiki.save_over | :414 | `GET /api/v1/repos/{owner}/{name}/wiki/{title}` | `RepoRead` | rust+web+browser |
| i18n:wiki.save_over | :414 | `GET /api/v1/repos/{owner}/{name}/wiki` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/[owner]/[repo]/wiki/[title]/history`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.view | :171 | `GET /api/v1/repos/{owner}/{name}/wiki/{title}/revisions/{rev_id}` | `RepoRead` | rust+web |
| toggleStar | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/star` | `RepoAuthRead` | rust+web+smoke |
| toggleStar | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/starred` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `DELETE /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `PUT /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| 👁 | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/watch` | `RepoAuthRead` | rust+web |
| ⚡ | `RepoHeader` | `POST /api/v1/repos/{owner}/{name}/fork` | `RepoAuthRead` | rust+web+smoke |
| i18n:repo.download_zip | `RepoHeader` | `GET /api/v1/repos/{owner}/{name}/archive/{archive}` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}/wiki/{title}/history` | `RepoRead` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}/{name}` | `RepoRead` | rust+web+smoke |

### `/admin/audit` 🔒

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| applyFilter | :187 | `GET /api/v1/admin/audit/logs` | `InstanceAdmin` | rust+web+smoke+browser |
| )} | :192 | `GET /api/v1/admin/audit/logs` | `InstanceAdmin` | rust+web+smoke |
| i18n:admin.audit.clear_filters | :199 | `GET /api/v1/admin/audit/logs` | `InstanceAdmin` | rust+web+smoke |
| i18n:admin.audit.fields.details | :255 | `GET /api/v1/admin/audit/logs/{id}` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.prev_arrow | :268 | `GET /api/v1/admin/audit/logs` | `InstanceAdmin` | rust+web+smoke |
| i18n:common.next_arrow | :270 | `GET /api/v1/admin/audit/logs` | `InstanceAdmin` | rust+web+smoke |

### `/admin/hooks` 🔒

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `POST /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust |
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `POST /api/v1/admin/hooks` | `InstanceAdmin` | browser |
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke |
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke+browser |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `PATCH /api/v1/orgs/{name}/hooks/{id}` | `OrgAdmin` | **—** |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `PATCH /api/v1/admin/hooks/{id}` | `InstanceAdmin` | rust+browser |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `PATCH /api/v1/orgs/{name}/hooks/{id}` | `OrgAdmin` | **—** |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `PATCH /api/v1/admin/hooks/{id}` | `InstanceAdmin` | rust |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke |
| i18n:settings.webhooks.view_deliveries | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks/{id}/deliveries` | `OrgAdmin` | **—** |
| i18n:settings.webhooks.view_deliveries | `ScopedWebhooks` | `GET /api/v1/admin/hooks/{id}/deliveries` | `InstanceAdmin` | browser |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `POST /api/v1/orgs/{name}/hooks/{id}/deliveries/{delivery_id}/redeliver` | `OrgAdmin` | **—** |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `POST /api/v1/admin/hooks/{id}/deliveries/{delivery_id}/redeliver` | `InstanceAdmin` | browser |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks/{id}/deliveries` | `OrgAdmin` | **—** |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `GET /api/v1/admin/hooks/{id}/deliveries` | `InstanceAdmin` | **—** |
| i18n:common.delete | `ScopedWebhooks` | `DELETE /api/v1/orgs/{name}/hooks/{id}` | `OrgAdmin` | **—** |
| i18n:common.delete | `ScopedWebhooks` | `DELETE /api/v1/admin/hooks/{id}` | `InstanceAdmin` | rust+browser |
| i18n:common.delete | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke |
| i18n:common.delete | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke |

### `/admin/orgs` 🔒

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.prev_arrow | :168 | `GET /api/v1/admin/orgs` | `InstanceAdmin` | rust+web |
| i18n:common.next_arrow | :170 | `GET /api/v1/admin/orgs` | `InstanceAdmin` | rust+web |
| i18n:common.loading | :188 | `DELETE /api/v1/admin/orgs/{name}` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.loading | :188 | `GET /api/v1/admin/orgs` | `InstanceAdmin` | rust+web+browser |

### `/admin/runners` 🔒

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.loading | :258 | `POST /api/v1/runners/register` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.loading | :258 | `GET /api/v1/admin/runners` | `InstanceAdmin` | web+smoke+browser |
| i18n:common.previous | :316 | `GET /api/v1/admin/runners` | `InstanceAdmin` | web+smoke |
| i18n:common.next | :318 | `GET /api/v1/admin/runners` | `InstanceAdmin` | web+smoke |
| i18n:common.loading | :330 | `DELETE /api/v1/admin/runners/{id}` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.loading | :330 | `GET /api/v1/admin/runners` | `InstanceAdmin` | web+smoke+browser |

### `/admin/settings` 🔒

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.retry | :458 | `GET /api/v1/admin/settings` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.saving | :485 | `PATCH /api/v1/admin/settings` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:admin.settings.sso.testing | :526 | `POST /api/v1/admin/sso/providers/{id}/test` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:admin.settings.sso.disable | :530 | `PATCH /api/v1/admin/sso/providers/{id}` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:admin.settings.sso.disable | :530 | `GET /api/v1/admin/sso/providers` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.delete | :534 | `DELETE /api/v1/admin/sso/providers/{id}` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.delete | :534 | `GET /api/v1/admin/sso/providers` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.saving | :650 | `PATCH /api/v1/admin/sso/providers/{id}` | `InstanceAdmin` | rust+web+smoke |
| i18n:common.saving | :650 | `POST /api/v1/admin/sso/providers` | `InstanceAdmin` | rust+smoke+browser |
| i18n:common.saving | :650 | `GET /api/v1/admin/sso/providers` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.loading | :666 | `GET /api/v1/admin/login-attempts` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:admin.settings.login.apply | :683 | `GET /api/v1/admin/login-attempts` | `InstanceAdmin` | rust+web+smoke |
| i18n:common.previous | :702 | `GET /api/v1/admin/login-attempts` | `InstanceAdmin` | rust+web+smoke |
| i18n:common.next | :704 | `GET /api/v1/admin/login-attempts` | `InstanceAdmin` | rust+web+smoke |

### `/admin/users` 🔒

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| (showCreate = false)}> | :312 | `POST /api/v1/admin/users` | `InstanceAdmin` | rust+web+smoke+browser |
| (showCreate = false)}> | :312 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web+browser |
| i18n:admin.users.search_placeholder | :328 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web |
| i18n:admin.users.working | :381 | `POST /api/v1/admin/users/{id}/unlock` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:admin.users.working | :381 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web+browser |
| i18n:admin.users.reset_password | :387 | `POST /api/v1/admin/users/{id}/password-reset` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:admin.users.reset_mfa | :390 | `POST /api/v1/admin/users/{id}/mfa/reset` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:admin.users.reset_mfa | :390 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web+browser |
| i18n:common.prev_arrow | :405 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web |
| i18n:common.next_arrow | :407 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web |
| i18n:common.loading | :445 | `PATCH /api/v1/admin/users/{id}` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.loading | :445 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web+browser |
| i18n:common.loading | :466 | `DELETE /api/v1/admin/users/{id}` | `InstanceAdmin` | rust+web+smoke+browser |
| i18n:common.loading | :466 | `GET /api/v1/admin/users` | `InstanceAdmin` | rust+web+browser |

### `/dashboard`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| )} &nbsp; * / | :310 | `POST /api/v1/repos` | `User` | rust+web+smoke+browser |
| i18n:common.loading | :318 | `GET /api/v1/orgs` | `User` | rust+web+smoke+browser |
| i18n:common.loading | :375 | `GET /api/v1/repos/templates/gitignores` | `Public` | web |
| i18n:common.loading | :375 | `GET /api/v1/repos/templates/licenses` | `Public` | web |
| i18n:common.loading | :375 | `GET /api/v1/repos/templates/readmes` | `Public` | web |
| i18n:common.loading | :375 | `GET /api/v1/repos/templates/labels` | `Public` | web |
| i18n:common.retry | :498 | `GET /api/v1/users/me/collaborations` | `User` | rust+web |
| _(page load)_ | — | `GET /api/v1/repos/{owner}` | `PublicFiltered` | rust+web+browser |

### `/explore`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| ← | :83 | `GET /api/v1/repos/explore` | `PublicFiltered` | rust+web+smoke |
| → | :89 | `GET /api/v1/repos/explore` | `PublicFiltered` | rust+web+smoke |

### `/forgot-password`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:auth.forgot_password.email | :57 | `POST /api/v1/users/forgot-password` | `Public` | rust |

### `/imports`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:imports.refresh | :232 | `GET /api/v1/imports` | `User` | rust+web |
| GitHub GitLab Gitea / Forgejo Git | :244 | `POST /api/v1/imports` | `User` | rust+web |
| GitHub GitLab Gitea / Forgejo Git | :244 | `GET /api/v1/imports` | `User` | rust+web |
| i18n:imports.deleting | :350 | `DELETE /api/v1/imports/{id}` | `User` | rust+web |

### `/login`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:auth.login.sso_retry | :277 | `GET /api/v1/auth/sso/providers` | `Public` | rust+web |

### `/notifications`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:notifications.mark_all_read | :234 | `POST /api/v1/notifications/mark-all-read` | `User` | rust+web |
| i18n:notifications.mark_all_read | :234 | `GET /api/v1/notifications` | `User` | rust+web |
| i18n:notifications.mark_all_read | :234 | `GET /api/v1/notifications/unread-count` | `User` | rust+web |
| → internalLink(notif) | :264 | `POST /api/v1/notifications/{id}/read` | `User` | rust+web |
| i18n:notifications.mark_read | :280 | `POST /api/v1/notifications/{id}/read` | `User` | rust+web |
| i18n:notifications.mark_read | :280 | `GET /api/v1/notifications` | `User` | rust+web |
| i18n:notifications.mark_read | :280 | `GET /api/v1/notifications/unread-count` | `User` | rust+web |
| _(page load)_ | — | `GET /api/v1/ws/notifications` | `Foreign:ws.rs` | rust+web |

### `/orgs`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| &nbsp;* | :120 | `GET /api/v1/orgs` | `User` | rust+web+smoke |

### `/orgs/[name]`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:common.loading | :716 | `DELETE /api/v1/orgs/{name}` | `OrgAdmin` | rust+web+smoke+browser |
| editingOrg = false} disabled= > | :727 | `PATCH /api/v1/orgs/{name}` | `OrgAdmin` | rust+web+smoke+browser |
| i18n:common.loading | :793 | `POST /api/v1/repos` | `User` | rust+web+smoke |
| i18n:common.loading | :793 | `GET /api/v1/repos/{owner}` | `PublicFiltered` | rust+web |
| i18n:orgs.new_team | :830 | `POST /api/v1/orgs/{name}/teams` | `OrgAdmin` | rust+browser |
| i18n:orgs.new_team | :830 | `GET /api/v1/orgs/{name}/teams` | `OrgRead` | rust+web |
| i18n:orgs.hide_team_members | :855 | `GET /api/v1/orgs/{name}/teams/{team_id}/members` | `OrgRead` | rust+web |
| ` ? t('common.loading') : t('common.delete')} | :859 | `GET /api/v1/orgs/{name}/teams/{team_id}/left-access` | `OrgAdmin` | web+browser |
| ` ? t('common.loading') : t('common.delete')} | :859 | `DELETE /api/v1/orgs/{name}/teams/{team_id}` | `OrgAdmin` | rust+web+smoke |
| ` ? t('common.loading') : t('common.delete')} | :859 | `DELETE /api/v1/orgs/{name}/teams/{team_id}` | `OrgAdmin` | rust+web+smoke+browser |
| ` ? t('common.loading') : t('common.delete')} | :859 | `GET /api/v1/orgs/{name}/teams` | `OrgRead` | rust+web |
| ` ? t('common.loading') : t('common.add')} | :870 | `POST /api/v1/orgs/{name}/teams/{team_id}/members` | `OrgAdmin` | rust+web+browser |
| ` ? t('common.loading') : t('common.add')} | :870 | `GET /api/v1/orgs/{name}/teams/{team_id}/members` | `OrgRead` | rust+web |
| -$ ` ? t('common.loading') : t('common.delete')} | :898 | `GET /api/v1/orgs/{name}/teams/{team_id}/members/{user_id}/left-access` | `OrgAdmin` | web+browser |
| -$ ` ? t('common.loading') : t('common.delete')} | :898 | `DELETE /api/v1/orgs/{name}/teams/{team_id}/members/{user_id}` | `OrgAdmin` | rust+web+smoke |
| -$ ` ? t('common.loading') : t('common.delete')} | :898 | `DELETE /api/v1/orgs/{name}/teams/{team_id}/members/{user_id}` | `OrgAdmin` | rust+web+smoke+browser |
| -$ ` ? t('common.loading') : t('common.delete')} | :898 | `GET /api/v1/orgs/{name}/teams/{team_id}/members` | `OrgRead` | rust+web |
| i18n:orgs.member_placeholder | :923 | `POST /api/v1/orgs/{name}/members` | `OrgAdmin` | rust+web+smoke+browser |
| i18n:orgs.member_placeholder | :923 | `GET /api/v1/orgs/{name}/members` | `OrgRead` | rust+web |
| i18n:orgs.role_member | :950 | `GET /api/v1/orgs/{name}/members/{user_id}/left-access` | `OrgAdmin` | web |
| i18n:orgs.role_member | :950 | `PATCH /api/v1/orgs/{name}/members/{user_id}` | `OrgAdmin` | rust+web+smoke |
| i18n:orgs.role_member | :950 | `PATCH /api/v1/orgs/{name}/members/{user_id}` | `OrgAdmin` | rust+web+smoke+browser |
| i18n:orgs.role_member | :950 | `GET /api/v1/orgs/{name}` | `OrgRead` | rust+web+smoke |
| i18n:orgs.role_member | :950 | `GET /api/v1/orgs/{name}/members` | `OrgRead` | rust+web |
| i18n:orgs.role_member | :950 | `GET /api/v1/orgs/{name}/teams` | `OrgRead` | rust+web |
| i18n:orgs.role_member | :950 | `GET /api/v1/repos/{owner}` | `PublicFiltered` | rust+web |
| i18n:common.loading | :968 | `GET /api/v1/orgs/{name}/membership/left-access` | `User` | rust+web |
| i18n:common.loading | :968 | `DELETE /api/v1/orgs/{name}/membership` | `User` | web |
| i18n:common.loading | :968 | `DELETE /api/v1/orgs/{name}/membership` | `User` | web |
| ` ? t('common.loading') : t('common.delete')} | :978 | `GET /api/v1/orgs/{name}/members/{user_id}/left-access` | `OrgAdmin` | web+browser |
| ` ? t('common.loading') : t('common.delete')} | :978 | `DELETE /api/v1/orgs/{name}/members/{user_id}` | `OrgAdmin` | rust+web+smoke |
| ` ? t('common.loading') : t('common.delete')} | :978 | `DELETE /api/v1/orgs/{name}/members/{user_id}` | `OrgAdmin` | rust+web+smoke+browser |
| ` ? t('common.loading') : t('common.delete')} | :978 | `GET /api/v1/orgs/{name}/members` | `OrgRead` | rust+web |

### `/orgs/[name]/hooks`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `POST /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+browser |
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `POST /api/v1/admin/hooks` | `InstanceAdmin` | **—** |
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke+browser |
| selectedEvents = toggle(selectedEvents, event, input.current | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `PATCH /api/v1/orgs/{name}/hooks/{id}` | `OrgAdmin` | browser |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `PATCH /api/v1/admin/hooks/{id}` | `InstanceAdmin` | rust |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke |
| (input) => void update(hook, { active: i | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `PATCH /api/v1/orgs/{name}/hooks/{id}` | `OrgAdmin` | **—** |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `PATCH /api/v1/admin/hooks/{id}` | `InstanceAdmin` | rust |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke |
| i18n:settings.webhooks.save_events | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke |
| i18n:settings.webhooks.view_deliveries | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks/{id}/deliveries` | `OrgAdmin` | browser |
| i18n:settings.webhooks.view_deliveries | `ScopedWebhooks` | `GET /api/v1/admin/hooks/{id}/deliveries` | `InstanceAdmin` | **—** |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `POST /api/v1/orgs/{name}/hooks/{id}/deliveries/{delivery_id}/redeliver` | `OrgAdmin` | browser |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `POST /api/v1/admin/hooks/{id}/deliveries/{delivery_id}/redeliver` | `InstanceAdmin` | **—** |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks/{id}/deliveries` | `OrgAdmin` | **—** |
| i18n:settings.webhooks.redeliver | `ScopedWebhooks` | `GET /api/v1/admin/hooks/{id}/deliveries` | `InstanceAdmin` | **—** |
| i18n:common.delete | `ScopedWebhooks` | `DELETE /api/v1/orgs/{name}/hooks/{id}` | `OrgAdmin` | browser |
| i18n:common.delete | `ScopedWebhooks` | `DELETE /api/v1/admin/hooks/{id}` | `InstanceAdmin` | rust |
| i18n:common.delete | `ScopedWebhooks` | `GET /api/v1/orgs/{name}/hooks` | `OrgAdmin` | rust+smoke |
| i18n:common.delete | `ScopedWebhooks` | `GET /api/v1/admin/hooks` | `InstanceAdmin` | rust+smoke |

### `/reset-password`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:auth.reset_password.new_password | :105 | `POST /api/v1/users/reset-password` | `Public` | rust |

### `/search`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| _(page load)_ | — | `GET /api/v1/search` | `PublicFiltered` | rust+web |

### `/settings/agents`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:agents.username | :269 | `POST /api/v1/users/bots` | `User` | rust+web+smoke |
| i18n:agents.username | :269 | `GET /api/v1/users/bots` | `User` | rust+web |
| i18n:common.close | :306 | `GET /api/v1/users/bots/{bot}/tokens` | `User` | rust+web |
| i18n:agents.deleting | :309 | `DELETE /api/v1/users/bots/{bot}` | `User` | rust+web |
| i18n:agents.deleting | :309 | `GET /api/v1/users/bots` | `User` | rust+web |
| i18n:agents.token_name | :335 | `POST /api/v1/users/bots/{bot}/tokens` | `User` | rust+web |
| i18n:agents.token_name | :335 | `GET /api/v1/users/bots/{bot}/tokens` | `User` | rust+web |
| i18n:agents.revoking | :391 | `DELETE /api/v1/users/bots/{bot}/tokens/{id}` | `User` | web |
| i18n:agents.revoking | :391 | `GET /api/v1/users/bots/{bot}/tokens` | `User` | rust+web |
| i18n:common.retry | `AgentProfilePanel` | `GET /api/v1/users/bots/{bot}/agent` | `User` | rust+web |
| i18n:common.retry | `AgentProfilePanel` | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| i18n:agents.profile.enabled | `AgentProfilePanel` | `PUT /api/v1/users/bots/{bot}/agent` | `User` | rust+web+smoke |
| i18n:agents.deleting | `AgentProfilePanel` | `DELETE /api/v1/users/bots/{bot}/agent` | `User` | web |

### `/settings/agents/[bot]/runs`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:agent_runs.cancelling | :167 | `POST /api/v1/users/bots/{bot}/agent-runs/{id}/cancel` | `User` | rust+web+browser |
| _(page load)_ | — | `GET /api/v1/users/bots/{bot}/agent-runs` | `User` | rust+web+browser |

### `/settings/notifications`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:notification_settings.retry | :190 | `GET /api/v1/users/me/notification-settings` | `User` | web |
| }> | :199 | `PUT /api/v1/users/me/notification-settings` | `User` | rust+web |
| i18n:notification_settings.select_all | :241 | `PUT /api/v1/users/me/notification-settings` | `User` | rust+web |
| i18n:notification_settings.select_all | :241 | `PUT /api/v1/users/me/notification-settings` | `User` | rust+web |
| (event) => toggle(key, channel as Notifi | :255 | `PUT /api/v1/users/me/notification-settings` | `User` | rust+web |
| (event) => toggle(key, channel as Notifi | :255 | `PUT /api/v1/users/me/notification-settings` | `User` | rust+web |
| i18n:notification_settings.testing | :257 | `GET /api/v1/users/me/notification-settings/test` | `User` | web |
| i18n:notification_settings.testing | :257 | `POST /api/v1/users/me/notification-settings/test` | `User` | web |
| i18n:notification_settings.testing | :257 | `GET /api/v1/users/me/notification-settings` | `User` | web |

### `/settings/profile`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:settings.profile.retry | :233 | `GET /api/v1/users/me` | `User` | rust+web+smoke |
| i18n:settings.profile.retry | :233 | `GET /api/v1/instance` | `Public` | rust+web+smoke |
| i18n:settings.profile.display_name | :240 | `PATCH /api/v1/users/me` | `User` | rust+web |
| uploadAvatar | :265 | `PUT /api/v1/users/me/avatar` | `User` | rust+web |
| i18n:settings.profile.remove_avatar | :274 | `DELETE /api/v1/users/me/avatar` | `User` | rust+web |
| )} | :286 | `PUT /api/v1/users/me/password` | `User` | rust+web |
| i18n:settings.profile.confirm_current_email | :324 | `POST /api/v1/users/me/email/verify` | `User` | rust+web |
| i18n:settings.profile.new_email | :338 | `POST /api/v1/users/me/email` | `User` | rust+web |
| i18n:settings.profile.delete_password | :373 | `DELETE /api/v1/users/me` | `User` | rust+web |

### `/settings/security`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:account_security.mfa.retry | :459 | `GET /api/v1/users/mfa/backup` | `User` | rust+web |
| i18n:account_security.mfa.working | :475 | `POST /api/v1/users/mfa/backup/regenerate` | `User` | rust+web |
| i18n:account_security.mfa.working | :475 | `GET /api/v1/users/mfa/backup` | `User` | rust+web |
| i18n:account_security.mfa.working | :475 | `GET /api/v1/users/passkeys` | `User` | rust+web |
| i18n:account_security.mfa.working | :475 | `GET /api/v1/users/me/sso` | `User` | rust+web |
| i18n:account_security.mfa.working | :475 | `GET /api/v1/auth/sso/providers` | `Public` | rust+web |
| i18n:account_security.mfa.disabling | :484 | `POST /api/v1/users/mfa/disable` | `User` | rust+web |
| i18n:account_security.mfa.disabling | :484 | `GET /api/v1/users/mfa/backup` | `User` | rust+web |
| i18n:account_security.mfa.disabling | :484 | `GET /api/v1/users/passkeys` | `User` | rust+web |
| i18n:account_security.mfa.disabling | :484 | `GET /api/v1/users/me/sso` | `User` | rust+web |
| i18n:account_security.mfa.disabling | :484 | `GET /api/v1/auth/sso/providers` | `Public` | rust+web |
| i18n:account_security.mfa.starting | :491 | `POST /api/v1/users/mfa/setup` | `User` | rust+web+smoke |
| i18n:account_security.passkeys.retry | :521 | `GET /api/v1/users/passkeys` | `User` | rust+web |
| i18n:account_security.passkeys.remove | :535 | `DELETE /api/v1/users/passkeys/{id}` | `User` | rust |
| i18n:account_security.sso.retry | :589 | `GET /api/v1/users/me/sso` | `User` | rust+web |
| i18n:account_security.sso.unlink | :604 | `DELETE /api/v1/auth/sso/{slug}/unlink` | `User` | rust+web |
| )} | :622 | `POST /api/v1/auth/sso/{slug}/link` | `User` | rust+web |
| i18n:account_security.setup.code | :652 | `POST /api/v1/users/mfa/enable` | `User` | rust+web+smoke |
| i18n:account_security.setup.code | :652 | `GET /api/v1/users/mfa/backup` | `User` | rust+web |
| i18n:account_security.setup.code | :652 | `GET /api/v1/users/passkeys` | `User` | rust+web |
| i18n:account_security.setup.code | :652 | `GET /api/v1/users/me/sso` | `User` | rust+web |
| i18n:account_security.setup.code | :652 | `GET /api/v1/auth/sso/providers` | `Public` | rust+web |
| i18n:account_security.imported.claim | `ImportedAuthorshipSection` | `POST /api/v1/users/me/imported-authorship/claim` | `User` | rust+web |
| _(page load)_ | — | `GET /api/v1/users/me` | `User` | rust+web+smoke |
| _(page load)_ | — | `GET /api/v1/users/me/imported-authorship` | `User` | rust+web |

### `/settings/signing-keys`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:signing_keys.name | :115 | `POST /api/v1/users/signing-keys` | `User` | web |
| i18n:signing_keys.name | :115 | `GET /api/v1/users/signing-keys` | `User` | rust+web |
| i18n:signing_keys.delete | :145 | `DELETE /api/v1/users/signing-keys/{id}` | `User` | web |
| i18n:signing_keys.delete | :145 | `GET /api/v1/users/signing-keys` | `User` | rust+web |

### `/settings/ssh-keys`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:ssh_keys.name | :137 | `POST /api/v1/users/ssh-keys` | `User` | rust+web+smoke |
| i18n:ssh_keys.name | :137 | `GET /api/v1/users/ssh-keys` | `User` | rust+web |
| i18n:ssh_keys.deleting | :189 | `DELETE /api/v1/users/ssh-keys/{id}` | `User` | rust |
| i18n:ssh_keys.deleting | :189 | `GET /api/v1/users/ssh-keys` | `User` | rust+web |

### `/settings/tokens`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:access_tokens.name | :191 | `POST /api/v1/users/tokens` | `User` | rust+web |
| i18n:access_tokens.name | :191 | `GET /api/v1/users/tokens` | `User` | rust+web |
| i18n:access_tokens.revoking | :242 | `DELETE /api/v1/users/tokens/{id}` | `User` | rust |
| i18n:access_tokens.revoking | :242 | `GET /api/v1/users/tokens` | `User` | rust+web |

### `/verify-email`

| Control | Source | Call | `Access` | test |
|---|---|---|---|---|
| i18n:auth.verify_email.working | :68 | `POST /api/v1/users/verify-email` | `Public` | rust+web |

## Routes not reached from the browser

This includes legitimate non-browser clients such as Git, OCI, LFS,
CI runners, and webhooks. A browser test cannot cover these routes.

| Method | URL | `Access` | test |
|---|---|---|---|
| GET | `/v2/` | `Foreign:oci.rs` | rust |
| GET | `/v2` | `Foreign:oci.rs` | rust |
| GET | `/v2/auth/token` | `Public` | rust |
| GET | `/v2/{owner}/{repo}/tags/list` | `Foreign:oci.rs` | rust |
| GET | `/v2/{owner}/{repo}/manifests/{reference}` | `Foreign:oci.rs` | rust+smoke |
| HEAD | `/v2/{owner}/{repo}/manifests/{reference}` | `Foreign:oci.rs` | rust |
| PUT | `/v2/{owner}/{repo}/manifests/{reference}` | `Foreign:oci.rs` | rust |
| DELETE | `/v2/{owner}/{repo}/manifests/{reference}` | `Foreign:oci.rs` | rust |
| GET | `/v2/{owner}/{repo}/blobs/{digest}` | `Foreign:oci.rs` | rust |
| HEAD | `/v2/{owner}/{repo}/blobs/{digest}` | `Foreign:oci.rs` | rust |
| POST | `/v2/{owner}/{repo}/blobs/uploads/` | `Foreign:oci.rs` | rust |
| POST | `/v2/{owner}/{repo}/blobs/uploads` | `Foreign:oci.rs` | rust |
| PATCH | `/v2/{owner}/{repo}/blobs/uploads/{uuid}` | `Foreign:oci.rs` | rust |
| GET | `/v2/{owner}/{repo}/blobs/uploads/{uuid}` | `Foreign:oci.rs` | rust+smoke |
| PUT | `/v2/{owner}/{repo}/blobs/uploads/{uuid}` | `Foreign:oci.rs` | rust |
| GET | `/api-docs/openapi.json` | `User` | rust+smoke |
| GET | `/api/v1/repos/{owner}/{name}/packages/cargo/index/config.json` | `RepoRead` | rust |
| PUT | `/api/v1/repos/{owner}/{name}/packages/cargo/api/v1/crates/new` | `RepoWrite` | rust |
| DELETE | `/api/v1/repos/{owner}/{name}/packages/cargo/api/v1/crates/{crate_name}/{version}/yank` | `RepoWrite` | rust |
| PUT | `/api/v1/repos/{owner}/{name}/packages/cargo/api/v1/crates/{crate_name}/{version}/unyank` | `RepoWrite` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/` | `RepoRead` | **—** |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/quick/Marshal.4.8/{file}` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/specs.4.8.gz` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/latest_specs.4.8.gz` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/prerelease_specs.4.8.gz` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/versions` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/info/{gem_name}` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/names` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/gems/{filename}` | `RepoRead` | rust |
| POST | `/api/v1/repos/{owner}/{name}/packages/rubygems/api/v1/gems` | `RepoWrite` | rust |
| DELETE | `/api/v1/repos/{owner}/{name}/packages/rubygems/api/v1/gems/yank` | `RepoWrite` | rust |
| GET | `/git/{owner}/{repo}/info/refs` | `Foreign:git_http.rs` | rust |
| POST | `/git/{owner}/{repo}/git-upload-pack` | `Foreign:git_http.rs` | rust |
| POST | `/git/{owner}/{repo}/git-receive-pack` | `Foreign:git_http.rs` | rust |
| GET | `/{owner}/{repo}/info/refs` | `Foreign:git_http.rs` | rust |
| POST | `/{owner}/{repo}/git-upload-pack` | `Foreign:git_http.rs` | rust |
| POST | `/{owner}/{repo}/git-receive-pack` | `Foreign:git_http.rs` | rust |
| GET | `/livez` | `Public` | rust |
| GET | `/readyz` | `Public` | rust+smoke |
| GET | `/metrics` | `Public` | rust+smoke |
| POST | `/api/v1/users/register` | `Public` | rust+web+smoke |
| POST | `/api/v1/users/login` | `Public` | rust+web+smoke |
| POST | `/api/v1/users/logout` | `User` | rust+web |
| POST | `/api/v1/users/me/session/refresh` | `User` | rust+web |
| POST | `/api/v1/users/me/sudo` | `User` | rust+web+smoke |
| POST | `/api/v1/users/password/initial` | `Public` | rust+web |
| GET | `/api/v1/avatars/{username}` | `Public` | rust |
| POST | `/api/v1/users/mfa/verify` | `Public` | rust |
| POST | `/api/v1/users/passkeys/register/start` | `User` | rust |
| POST | `/api/v1/users/passkeys/register/finish` | `User` | rust |
| POST | `/api/v1/users/passkeys/login/start` | `Public` | rust+web |
| POST | `/api/v1/users/passkeys/login/finish` | `Public` | rust |
| GET | `/api/v1/auth/sso/{slug}` | `Public` | rust+web |
| GET | `/api/v1/auth/sso/{slug}/callback` | `Public` | rust |
| POST | `/api/v1/auth/sso/{slug}/reauthenticate` | `User` | rust+web |
| GET | `/api/v1/repos/{owner}/{name}/labels/{id}` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/issue_config/validate` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/issues/{number}/labels` | `RepoRead` | rust |
| POST | `/api/v1/repos/{owner}/{name}/issues/{number}/agent-question` | `RepoAuthRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/issues/comments/{comment_id}/reactions` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/pulls/comments/{comment_id}/reactions` | `RepoRead` | rust+web |
| GET | `/api/v1/repos/{owner}/{name}/pulls/{number}/reviews/{id}` | `RepoRead` | rust |
| POST | `/api/v1/repos/{owner}/{name}/lfs/objects/batch` | `Foreign:api/lfs.rs` | rust |
| GET | `/api/v1/repos/{owner}/{name}/lfs/objects/{oid}` | `Foreign:api/lfs.rs` | rust+smoke |
| PUT | `/api/v1/repos/{owner}/{name}/lfs/objects/{oid}` | `Foreign:api/lfs.rs` | rust |
| POST | `/api/v1/repos/{owner}/{name}/lfs/locks` | `Foreign:api/lfs_locks.rs` | rust |
| POST | `/api/v1/repos/{owner}/{name}/lfs/locks/verify` | `Foreign:api/lfs_locks.rs` | rust |
| GET | `/api/v1/orgs/{name}/actions/variables` | `OrgAdmin` | **—** |
| GET | `/api/v1/orgs/{name}/actions/variables/{variable_name}` | `OrgAdmin` | **—** |
| PUT | `/api/v1/orgs/{name}/actions/variables/{variable_name}` | `OrgAdmin` | rust |
| DELETE | `/api/v1/orgs/{name}/actions/variables/{variable_name}` | `OrgAdmin` | **—** |
| GET | `/api/v1/orgs/{name}/hooks/{id}` | `OrgAdmin` | rust |
| GET | `/api/v1/admin/hooks/{id}` | `InstanceAdmin` | **—** |
| GET | `/api/v1/repos/{owner}/{name}/pipelines/{id}/jobs/{job_id}` | `RepoRead` | rust |
| GET | `/api/v1/ci/oidc/.well-known/openid-configuration` | `Public` | rust |
| GET | `/api/v1/ci/oidc/jwks` | `Public` | rust |
| GET | `/api/v1/ci/oidc/token` | `Foreign:api/ci_oidc.rs` | rust |
| GET | `/api/v1/repos/{owner}/{name}/actions/runners` | `RepoAdmin` | rust |
| GET | `/api/v1/repos/{owner}/{name}/actions/variables` | `RepoAdmin` | **—** |
| GET | `/api/v1/repos/{owner}/{name}/actions/variables/{variable_name}` | `RepoAdmin` | **—** |
| PUT | `/api/v1/repos/{owner}/{name}/actions/variables/{variable_name}` | `RepoAdmin` | **—** |
| DELETE | `/api/v1/repos/{owner}/{name}/actions/variables/{variable_name}` | `RepoAdmin` | **—** |
| GET | `/api/v1/repos/{owner}/{name}/branches/protection/{id}` | `RepoRead` | rust |
| DELETE | `/api/v1/repos/{owner}/{name}/branches/protection` | `RepoWrite` | **—** |
| DELETE | `/api/v1/repos/{owner}/{name}/tags/protection` | `RepoWrite` | **—** |
| GET | `/api/v1/imports/{id}` | `User` | rust |
| POST | `/api/v1/repos/{owner}/{name}/boards/{id}/columns` | `RepoWrite` | rust |
| PATCH | `/api/v1/repos/{owner}/{name}/boards/{id}/columns/{col_id}` | `RepoWrite` | rust |
| POST | `/api/v1/repos/{owner}/{name}/statuses/{sha}` | `RepoWrite` | rust |
| POST | `/api/v1/orgs` | `User` | rust+smoke |
| GET | `/api/v1/orgs/{name}/teams/{team_id}` | `OrgRead` | rust |
| DELETE | `/api/v1/notifications/{id}` | `User` | rust |
| GET | `/api/v1/repos/{owner}/{name}/releases/assets/{asset_id}` | `RepoRead` | rust |
| POST | `/api/v1/repos/{owner}/{name}/packages/npm/publish` | `RepoWrite` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/npm/list` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/npm/-/npm/v1/attestations/{package_spec}` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/npm/{pkg_name}` | `RepoRead` | rust+web+smoke |
| PUT | `/api/v1/repos/{owner}/{name}/packages/npm/{pkg_name}` | `RepoWrite` | rust |
| PUT | `/api/v1/repos/{owner}/{name}/packages/npm/{pkg_name}/-rev/{revision}` | `RepoWrite` | **—** |
| DELETE | `/api/v1/repos/{owner}/{name}/packages/npm/{pkg_name}/-rev/{revision}` | `RepoWrite` | **—** |
| DELETE | `/api/v1/repos/{owner}/{name}/packages/npm/{pkg_name}/{version}/{file}/-rev/{revision}` | `RepoWrite` | **—** |
| GET | `/api/v1/repos/{owner}/{name}/packages/npm/-/package/{pkg_name}/dist-tags` | `RepoRead` | rust |
| PUT | `/api/v1/repos/{owner}/{name}/packages/npm/-/package/{pkg_name}/dist-tags/{tag}` | `RepoWrite` | rust |
| DELETE | `/api/v1/repos/{owner}/{name}/packages/npm/-/package/{pkg_name}/dist-tags/{tag}` | `RepoWrite` | rust |
| POST | `/api/v1/repos/{owner}/{name}/packages/pypi/legacy/` | `RepoWrite` | rust |
| POST | `/api/v1/repos/{owner}/{name}/packages/pypi/legacy` | `RepoWrite` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/pypi/simple/` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/pypi/simple` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/pypi/simple/{pkg_name}/` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/pypi/simple/{pkg_name}` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/nuget/index.json` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/nuget/registration/{id}/index.json` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/nuget/registration/{id}/{version}` | `RepoRead` | rust |
| HEAD | `/api/v1/repos/{owner}/{name}/packages/nuget/registration/{id}/{version}` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/nuget/query` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/nuget/autocomplete` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/nuget/package/{id}/index.json` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/nuget/package/{id}/{version}/{file}` | `RepoRead` | rust |
| POST | `/api/v1/repos/{owner}/{name}/packages/nuget/publish` | `RepoWrite` | rust |
| PUT | `/api/v1/repos/{owner}/{name}/packages/nuget/publish` | `RepoWrite` | rust |
| POST | `/api/v1/repos/{owner}/{name}/packages/nuget/publish/` | `RepoWrite` | **—** |
| PUT | `/api/v1/repos/{owner}/{name}/packages/nuget/publish/` | `RepoWrite` | rust |
| DELETE | `/api/v1/repos/{owner}/{name}/packages/nuget/publish/{id}/{version}` | `RepoWrite` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/api/v1/dependencies.json` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/rubygems/api/v1/gems/{gem_name}` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/helm/index.yaml` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/composer/packages.json` | `RepoRead` | rust |
| GET | `/api/v1/repos/{owner}/{name}/packages/{pkg_type}/{pkg_name}/{version}` | `RepoRead` | rust+web |
| POST | `/api/v1/runners/{id}/heartbeat` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| POST | `/api/v1/runners/{id}/deregister` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| GET | `/api/v1/runners/{id}/jobs/poll` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| POST | `/api/v1/runners/{id}/jobs/{job_id}/start` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| GET | `/api/v1/runners/{id}/jobs/{job_id}/status` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| POST | `/api/v1/runners/{id}/jobs/{job_id}/log` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| POST | `/api/v1/runners/{id}/jobs/{job_id}/steps/{number}` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| GET | `/api/v1/runners/{id}/jobs/{job_id}/workspace` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| GET | `/api/v1/runners/{id}/jobs/{job_id}/actions/{key}` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| GET | `/api/v1/runners/{id}/jobs/{job_id}/cache` | `Foreign:RUNNER_AUTH_LAYER` | rust+smoke |
| POST | `/api/v1/runners/{id}/jobs/{job_id}/cache/restore` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| PUT | `/api/v1/runners/{id}/jobs/{job_id}/cache` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| POST | `/api/v1/runners/{id}/jobs/{job_id}/finish` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| PUT | `/api/v1/runners/{id}/jobs/{job_id}/artifacts/staging` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| POST | `/api/v1/runners/{id}/jobs/{job_id}/artifacts` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| GET | `/api/v1/runners/{id}/jobs/{job_id}/artifacts` | `Foreign:RUNNER_AUTH_LAYER` | rust+smoke |
| GET | `/api/v1/runners/{id}/jobs/{job_id}/artifacts/{artifact_id}` | `Foreign:RUNNER_AUTH_LAYER` | rust |
| GET | `/api/v1/artifacts/{id}` | `RepoRead` | rust |
| GET | `/api/v1/admin/runners/{id}` | `InstanceAdmin` | rust |
| GET | `/api/v1/admin/users/{id}` | `InstanceAdmin` | rust |
| GET | `/api/v1/admin/orgs/{name}` | `InstanceAdmin` | rust+web |
| GET | `/api/v1/admin/sso/providers/{id}` | `InstanceAdmin` | rust |
| POST | `/api/v1/repos/{owner}/{name}/webhooks/external/ci` | `RepoWrite` | rust |
| GET | `/api/v1/ai/repos/{owner}/{name}/summary` | `RepoRead` | rust |
| GET | `/api/v1/ai/repos/{owner}/{name}/issues` | `RepoRead` | rust |
| GET | `/api/v1/ai/repos/{owner}/{name}/prs` | `RepoRead` | rust |
| GET | `/api/v1/ai/repos/{owner}/{name}/tree` | `RepoRead` | rust |
| GET | `/api/v1/ai/repos/{owner}/{name}/search/code` | `RepoRead` | rust |
| POST | `/api/v1/ai/repos/{owner}/{name}/index` | `RepoWrite` | rust |
| POST | `/api/v1/mcp` | `User` | rust |

