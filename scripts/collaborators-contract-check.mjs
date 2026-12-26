#!/usr/bin/env node

import { readFileSync } from 'node:fs';
import path from 'node:path';

import {
  loadRouteTable,
  parseUtoipaPaths,
  productionRustSource,
  routeFailures,
  rustFnBlock,
  utoipaRowFor,
} from './lib/rust-source.mjs';
import { productionTsSource } from './lib/ts-source.mjs';

const root = process.cwd();
const backendPath = path.join(root, 'crates/rg-http/src/api/collaborators.rs');
const routerPath = path.join(root, 'crates/rg-http/src/routes.rs');
const clientPaths = [
  path.join(root, 'web/src/lib/api/collaborators.ts'),
];
const settingsLayoutPath = path.join(root, 'web/src/routes/[owner]/[repo]/settings/+layout.svelte');
const settingsPagePath = path.join(root, 'web/src/routes/[owner]/[repo]/settings/collaborators/+page.svelte');

const backendSource = readFileSync(backendPath, 'utf8');
// The production view: comments and `#[cfg(test)]` items alike are blanked, so
// a commented-out handler reads as a deleted one and a test double cannot
// stand in for the handler the server ships.
const backend = productionRustSource(backendSource);
// The annotations come from the shared parser, which attributes each
// `#[utoipa::path(...)]` to the handler below it after blanking comments *and*
// string literals. It is handed the raw file: pre-stripping would hide the raw
// strings from its lexer.
const annotations = parseUtoipaPaths(backendSource, 'api::collaborators', path.relative(root, backendPath));
const routes = loadRouteTable(routerPath);
// Each client is put into its production view here, for the same reason the two
// pages below are: the six regexes this file runs over each client are
// satisfied by a commented-out `updatePermission` exactly as well as by a live
// one, so a raw read would let the client drop the call and keep the gate green.
const clients = clientPaths.map((file) => [file, productionTsSource(readFileSync(file, 'utf8'))]);
const settingsLayout = productionTsSource(readFileSync(settingsLayoutPath, 'utf8'));
const settingsPage = productionTsSource(readFileSync(settingsPagePath, 'utf8'));
const failures = [];

// The `#[utoipa::path]` URLs are deliberately NOT re-asserted here.
//
// They used to be, one hand-written regex per verb — and that is how the drift
// this file now avoids got in and stayed: the DELETE pin was copied from the
// annotation rather than from the router, so it pinned `{user_id}` while the
// route mounted `{id}`, and the check went green on a spec that documented a
// URL the server does not serve. A per-endpoint copy of a URL is one more
// declaration to keep in sync, not a check.
//
// `openapi-route-coverage-contract-check.mjs` now compares every annotation
// against its route table row mechanically, for all 286 documented handlers.
// Adding a copy back here would weaken that, not strengthen it.

// Changing or revoking someone's access is repo administration — both routes
// must say so, or the sweep would be checking a level the router never claims.
failures.push(
  ...routeFailures(routes, [
    {
      method: 'PATCH',
      path: '/repos/{owner}/{name}/collaborators/{id}',
      handler: 'api::collaborators::update_permission',
      access: 'RepoAdmin',
    },
    {
      method: 'DELETE',
      path: '/repos/{owner}/{name}/collaborators/{id}',
      handler: 'api::collaborators::remove_collaborator',
      access: 'RepoAdmin',
    },
  ]),
);

// One URL, two verbs, two different id spaces: PATCH addresses the
// `repo_collaborators` row, DELETE addresses the collaborator's `users.id`. The
// asymmetry is intentional, which is exactly why neither annotation may leave it
// unsaid — a client generated from the spec reads `description = "id"` as "the
// same id as the sibling operation" and gets a 404 on a live collaborator. The
// spec is the only place a consumer can learn this, so the gate is here.
//
// Which handler serves which verb is pinned once, by the route table above —
// so the annotation is looked up by handler, not by re-deciding the verb from a
// second copy of the method and the URL. That copy was also what made the check
// forgeable: it split the module on the literal `#[utoipa::path(` and took the
// first chunk that looked right, so a Rust string holding a well-formed
// annotation greened a damaged real one (card_4a7a66d05983).
const idParamDescription = (handler) => {
  const row = utoipaRowFor(annotations, `api::collaborators::${handler}`);
  if (!row || row.paramsBody === null) return null;
  const match = /\("id"\s*=\s*i64,\s*Path,\s*description\s*=\s*([\s\S]*?)\)\s*,/.exec(row.paramsBody);
  return match ? match[1] : null;
};

for (const [verb, handler, space, sibling] of [
  ['patch', 'update_permission', 'repo_collaborators.id', 'users.id'],
  ['delete', 'remove_collaborator', 'users.id', 'repo_collaborators row id'],
]) {
  const description = idParamDescription(handler);
  if (description === null) {
    failures.push(`${verb.toUpperCase()} /collaborators/{id} must document its {id} path parameter`);
    continue;
  }
  if (!description.includes(space)) {
    failures.push(
      `${verb.toUpperCase()} /collaborators/{id} must name the id space it takes (${space})`,
    );
  }
  if (!description.includes(sibling)) {
    failures.push(
      `${verb.toUpperCase()} /collaborators/{id} must say how its {id} differs from the sibling verb (${sibling})`,
    );
  }
}

// Any method on the legacy path, not just POST: the point is that the path is gone.
if (routes.some((route) => route.path === '/repos/{owner}/{name}/collaborators/{user_id}/remove')) {
  failures.push('Backend router must not expose legacy POST /collaborators/{user_id}/remove');
}

// Read inside `remove_collaborator`, not across the module. The claim is about
// one handler's success branch, and the file has other handlers that may grow a
// branch of the same shape — at which point `remove_collaborator` could move to
// `200 OK` and this check would go on passing, naming a contract nobody is
// keeping. Proven on 2026-08-06 (HEAD `c9e12cb`) by moving the removal to `200`
// and giving `list_collaborators` a stray `Ok(()) => 204`: the check stayed
// green. A handler this cannot read is a failure too — a gate that silently
// stops reading its subject is worse than one that goes red.
const removeCollaborator = rustFnBlock(backend, 'remove_collaborator');
// `rustFnBlock` reads async functions only, and this one is not.
const withdrawnAnswer = /^pub\(crate\) fn withdrawn_answer\([\s\S]*?\n\}/m.exec(
  productionRustSource(
    readFileSync(path.join(root, 'crates/rg-http/src/api/agent_runs.rs'), 'utf8'),
  ),
)?.[0];
if (removeCollaborator === null) {
  failures.push(
    'api/collaborators.rs no longer defines a `pub async fn remove_collaborator` this check can read',
  );
} else if (
  // The arm may do work before it answers — since card_06393f036456 it writes
  // the `repo.remove_collaborator` journal entry — so the block form is
  // accepted. What stays pinned is that `NO_CONTENT.into_response()` is the
  // arm's *value*: it has to sit immediately before the arm ends (`}` or `,`),
  // which a body that later answers `200` cannot satisfy.
  // Since card_1a06eda8bb7e a removal can also list what it took along; that one
  // answers 200. The plain one is the `None` of that list, and is pinned as such.
  // Since card_d00332c52b79 both go out through `withdrawn_answer`, which says
  // `202` while an agent run is still ending. So two things are pinned: the
  // plain removal is the arm's value and hands it no body, and it answers `204`
  // to that when nothing is still going.
  !/\bremove_collaborator\([^;]*\.map\(\|\(\)\|\s*None\)/.test(removeCollaborator.body) ||
  !/\bwithdrawn_answer\(\s*runs,\s*match revoked \{[^;]*\bNone\s*=>\s*serde_json::Value::Null,\s*\},?\s*\)\s*\}/.test(
    removeCollaborator.body,
  ) ||
  withdrawnAnswer === undefined ||
  !/\(\s*RunsEnded::Now,\s*Value::Null\s*\)\s*=>\s*StatusCode::NO_CONTENT\.into_response\(\)\s*(?:\}|,)/.test(
    withdrawnAnswer,
  )
) {
  failures.push('Backend remove_collaborator must return an empty 204 response');
}

for (const [file, source] of clients) {
  if (!/updatePermission\s*:\s*\([^)]*\bid\b[^)]*permission[^)]*\)\s*=>/.test(source)) {
    failures.push(`${path.relative(root, file)} must expose collaborators.updatePermission`);
  }

  // Both verbs now spell the segment `${id}` — axum will not mount them with
  // different names — so the method has to sit inside the same match as the
  // URL. With `[\s\S]*` between them, the PATCH template plus the DELETE method
  // further down the file satisfied the DELETE assertion, and either call site
  // could drift with the check none the wiser.
  if (!/\/collaborators\/\$\{id\}`,\s*\{\s*method:\s*'PATCH'/.test(source)) {
    failures.push(`${path.relative(root, file)} must PATCH /collaborators/{id}`);
  }

  if (!/body:\s*JSON\.stringify\(\{\s*permission\s*\}\)/.test(source)) {
    failures.push(`${path.relative(root, file)} must send the backend permission payload`);
  }

  if (!/remove\s*:\s*\([^)]*\bid\b[^)]*\)\s*=>/.test(source)) {
    failures.push(`${path.relative(root, file)} must expose collaborators.remove`);
  }

  if (!/\/collaborators\/\$\{id\}`,\s*\{\s*method:\s*'DELETE'/.test(source)) {
    failures.push(`${path.relative(root, file)} must DELETE /collaborators/{id}`);
  }

  // The removal must still carry the collaborator's *user* id, whatever the URL
  // segment is called — the page holds both keys and only one of them works.
  if (!/collaborators\.remove\([^)]*\.user_id\s*\)/.test(settingsPage)) {
    failures.push('Collaborators settings page must remove by collaborator.user_id, not the row id');
  }

  if (/\/collaborators\/\$\{id\}\/remove`[\s\S]*method:\s*'POST'/.test(source)) {
    failures.push(`${path.relative(root, file)} must not use legacy POST /collaborators/{id}/remove`);
  }
}

if (!/settings\/collaborators/.test(settingsLayout)) {
  failures.push('Repository settings nav must expose the collaborators page');
}

if (!/collaborators\.list\(/.test(settingsPage)) {
  failures.push('Collaborators settings page must load backend collaborators');
}

if (!/collaborators\.add\(/.test(settingsPage)) {
  failures.push('Collaborators settings page must add collaborators through the API client');
}

if (!/collaborators\.updatePermission\(/.test(settingsPage)) {
  failures.push('Collaborators settings page must update collaborator permissions');
}

if (!/collaborators\.remove\(/.test(settingsPage)) {
  failures.push('Collaborators settings page must remove collaborators');
}

if (failures.length > 0) {
  console.error('Collaborators frontend/backend contract failed:');
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log('Collaborators frontend/backend contract ok');
