#!/usr/bin/env node

// Census every production primitive that can move a Git ref without going
// through another Plombir Git function.  A new mover must declare which policy
// owns it; the three user-facing server-side commit producers additionally
// have to carry `ServerSideCommitPolicy` to the created commit.
//
// "Can move a ref" is wider than `push` and `update-ref` (card_4f51d61a783f).
// The census used to see only those two and gix `reference` /
// `edit_reference`, and stayed green while missing the path nearly every merge
// takes — gix `commit_as`, which writes the commit *and* moves the branch —
// as well as the `fetch` that publishes a pull mirror's branches (pruning the
// rest), the fork fetch into `refs/forks/*`, `clone` (a fork and an import
// create a repository with every branch and tag at once) and `symbolic-ref
// HEAD`. A mover outside the census is a mover outside every policy: the
// read-only mirror and the server-side LFS lock checks both rest on knowing
// each one.

import { readFileSync, readdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { productionRustCode, productionRustSource } from './lib/rust-source.mjs';

const scriptsDir = path.dirname(fileURLToPath(import.meta.url));
const root = process.env.PLOMBIR_GIT_SERVER_SIDE_REF_POLICY_ROOT
  ? path.resolve(process.env.PLOMBIR_GIT_SERVER_SIDE_REF_POLICY_ROOT)
  : path.resolve(scriptsDir, '..');
const cratesDir = path.join(root, 'crates');

// git subcommands that write refs in the repository they run in, or — `clone`
// — create one with refs. Worktree-only commands (`commit`, `checkout`,
// `rebase`, `merge`) are left out: they cannot run in a bare served repository,
// and the scratch clones they run in are published only through `push`.
const GIT_REF_COMMANDS = [
  'push',
  'update-ref',
  'fetch',
  'clone',
  'symbolic-ref',
  'remote',
  'branch',
  'tag',
  'replace',
  'reset',
  'notes',
  'pull',
];

// gix methods that move a ref. `commit` / `commit_as` / `tag` write an object
// and then update the named reference; the arity floor keeps sea-orm's
// zero-argument `transaction.commit()` out.
const GIX_REF_METHODS = new Map([
  ['reference', 1],
  ['edit_reference', 1],
  ['edit_references', 1],
  ['edit_references_as', 2],
  ['tag_reference', 1],
  ['commit', 4],
  ['commit_as', 6],
  ['tag', 5],
]);

const CLASSIFIED_MOVERS = new Map(
  [
    // What every change through it goes to; who calls it is a mover of its own.
    ['crates/rg-git/src/ref_transaction.rs', 'change_refs', 'git:update-ref', 'ref_transaction'],
    ['crates/rg-git/src/protocol/receive_pack.rs', 'change_refs_of', 'server:change_refs', 'canonical_receive_pack'],
    ['crates/rg-core/src/repo/service.rs', 'auto_init_repo', 'git:push', 'repository_initialization'],
    ['crates/rg-core/src/repo/service.rs', 'push_branch_with_lease', 'git:push', 'leased_server_side_publish'],
    ['crates/rg-core/src/repo/service.rs', 'set_bare_repo_head_to_branch', 'gix:edit_reference', 'head_metadata'],
    ['crates/rg-core/src/repo/service.rs', 'adopt_unborn_default_branch_with', 'git:symbolic-ref', 'locked_head_adoption'],
    ['crates/rg-core/src/repo/service.rs', 'fork_repo', 'git:clone', 'repository_creation'],
    // Where a contents edit and an applied suggestion are committed: its own
    // refs and index are moved, the repository's only by the leased push.
    ['crates/rg-core/src/repo/service.rs', 'prepare_edit_worktree', 'git:clone', 'scratch_clone'],
    ['crates/rg-core/src/repo/service.rs', 'prepare_edit_worktree', 'git:reset', 'scratch_clone'],
    ['crates/rg-core/src/pull_request/service.rs', 'git_rebase_merge', 'git:push', 'pull_request_merge_policy'],
    ['crates/rg-core/src/pull_request/service.rs', 'advance_base_branch', 'server:change_refs', 'pull_request_merge_policy'],
    ['crates/rg-core/src/pull_request/service.rs', 'run_fork_fetch', 'git:fetch', 'server_scratch_ref'],
    // The commits a pull request needs, under the server-private
    // `refs/plombir/`; `write_refs` refuses any other name (card_67ac65da9504).
    ['crates/rg-git/src/kept_refs.rs', 'write_refs', 'server:change_refs', 'kept_pull_request_commits'],
    ['crates/rg-core/src/pull_request/service.rs', 'bring_replay_home', 'git:fetch', 'object_transfer_only'],
    ['crates/rg-core/src/pull_request/service.rs', 'replay_rebase', 'git:clone', 'scratch_clone'],
    // The clone's own HEAD, at the commit the replay ended on.
    ['crates/rg-core/src/pull_request/service.rs', 'replay_rebase', 'git:update-ref', 'scratch_clone'],
    ['crates/rg-core/src/pull_request/merge_queue.rs', 'ensure_merge_group_ci', 'git:fetch', 'object_transfer_only'],
    ['crates/rg-core/src/pull_request/merge_queue.rs', 'delete_merge_group_ref', 'git:update-ref', 'internal_merge_queue_ref'],
    ['crates/rg-core/src/pull_request/merge_queue.rs', 'retire_losing_merge_group_pipeline', 'git:update-ref', 'internal_merge_queue_ref'],
    ['crates/rg-core/src/pull_request/merge_queue.rs', 'publish', 'git:update-ref', 'internal_merge_queue_ref'],
    ['crates/rg-core/src/pull_request/merge_queue.rs', 'drop', 'git:update-ref', 'internal_merge_queue_ref'],
    ['crates/rg-core/src/mirror/service.rs', 'publish_mirrored_refs', 'git:fetch', 'pull_mirror_publication'],
    ['crates/rg-core/src/mirror/service.rs', 'run_git_clone_mirror', 'git:clone', 'mirror_private_clone'],
    ['crates/rg-core/src/mirror/service.rs', 'run_git_remote_update', 'git:remote', 'mirror_private_clone'],
    ['crates/rg-core/src/mirror/service.rs', 'run_git_remote_update', 'git:fetch', 'mirror_private_clone'],
    ['crates/rg-core/src/import/service.rs', 'clone_repo_with_pull_heads', 'git:clone', 'repository_creation'],
    // The source's pull request heads, fetched into the staging clone before
    // it is installed, or by a later import under a name of that source's own
    // (card_e6384d980656). Only into the server-private `refs/imported-pulls/`:
    // `refs/pull/*` is the pipelines' name and holds no refs (card_03ed757463d4).
    ['crates/rg-core/src/import/service.rs', 'fetch_source_pull_heads', 'git:fetch', 'imported_pull_heads'],
    // A branch of its own, `pr-<n>/<branch>`, for an open pull request imported
    // from a fork: created only where there is none, deleted only while it is
    // where the import put it (card_e0da85bcaa76).
    ['crates/rg-core/src/import/pull_heads.rs', 'change_own_branch', 'git:update-ref', 'imported_pull_branch'],
    // The upstream action cache (`_ci_actions/`) is a private clone like a
    // mirror's: no client is served from it, and the ref only keeps a fetched
    // action's commit from being pruned.
    ['crates/rg-ci/src/actions.rs', 'load_from_upstream', 'git:update-ref', 'mirror_private_clone'],
    ['crates/rg-core/src/import/service.rs', 'import_wiki_pages_from_destination', 'git:clone', 'scratch_clone'],
  ].map(([file, symbol, primitive, policy]) => [
    `${file}:${symbol}:${primitive}`,
    { file, symbol, primitive, policy },
  ]),
);

// Whoever puts a ref on objects that may have been in the repository already
// shares the lock on them (`rg_core::repo::objects`) from the first look until
// the ref is written: deleted in between, they would leave the ref on a hole. So
// every mover says who takes the lock around it: a function, the call in it that
// takes the lock and one that has to come after. Or why nobody has to.
const NOTHING_TO_KEEP = [
  'creation', // Of a repository that has no row yet, so nobody deletes from it.
  'deletion', // Takes a ref away.
  'by_the_caller', // Every caller is a mover itself.
  'names_a_branch', // HEAD names a branch, not an object.
  'other_repository', // Not one that is served.
  'import', // Has the repository to itself (Subject::Repository).
];

const CORE = 'crates/rg-core/src';
const RECEIVE_PACK = 'crates/rg-git/src/protocol/receive_pack.rs';
const ARRIVED = 'crates/rg-git/src/protocol/receive_pack/arrived.rs';
const MERGE = [`${CORE}/pull_request/service.rs`, 'merge_under_lock', 'repo::objects::keep(', 'objects.scope(merge)'];
const MERGE_GROUP = [`${CORE}/pull_request/merge_queue.rs`, 'merge_group_ci', 'repo::objects::keep(', 'objects.scope(group)'];
const EDITORS = [
  [`${CORE}/repo/service.rs`, 'create_or_update_file', 'super::objects::keep(', 'objects.scope(edit)'],
  [`${CORE}/repo/service.rs`, 'delete_file', 'super::objects::keep(', 'objects.scope(edit)'],
  [`${CORE}/review/service.rs`, 'apply_suggestions', 'repo::objects::keep(', 'objects.scope(commit)'],
];

const OBJECTS_KEPT_BY = new Map([
  ['receive_pack.rs:change_refs_of', [
    // A push over HTTP, one over SSH, and the rest of both.
    [RECEIVE_PACK, 'process_push_with_rejections', 'read_update_commands(reader)', 'carry_out(repo_path, reader, commands, policy, applied)'],
    [ARRIVED, 'publish', 'BufReader::new(pack)', 'carry_out(repo_path, &mut pack, self.commands, policy, applied)'],
    [RECEIVE_PACK, 'carry_out', 'keep_objects(repo_path, &commands.updates, policy)', 'under(kept, receive)'],
    [RECEIVE_PACK, 'receive_and_publish', 'index_pack_via_git(', 'check_and_write_refs(repo_path, updates, policy, incoming, Some(applied))'],
    [RECEIVE_PACK, 'apply_server_ref_updates', 'keep_objects(repo_path, &updates, policy)', 'under(kept, publish)'],
    [RECEIVE_PACK, 'check_and_write_refs', 'run_blocking(', 'enforce_connectivity('],
    [`${CORE}/branch_protection/push_rules.rs`, 'load_receive_pack_policy', 'keep_objects: Some(', 'objects::ObjectsOf(repo_id)'],
  ]],
  ['ref_transaction.rs:change_refs', 'by_the_caller'],
  ['service.rs:auto_init_repo', 'creation'],
  ['service.rs:push_branch_with_lease', EDITORS],
  ['service.rs:set_bare_repo_head_to_branch', 'names_a_branch'],
  ['service.rs:adopt_unborn_default_branch_with', 'names_a_branch'],
  // The new repository is nobody's yet; it is the source that has to stay whole.
  ['service.rs:fork_repo', [
    [`${CORE}/repo/service.rs`, 'fork_repo', 'super::objects::keep(repo_root, source_repo.id)', 'source_objects.scope(clone)'],
  ]],
  ['service.rs:prepare_edit_worktree', EDITORS],
  ['service.rs:git_rebase_merge', [MERGE]],
  ['service.rs:advance_base_branch', [MERGE]],
  ['service.rs:run_fork_fetch', [
    MERGE,
    [`${CORE}/pull_request/service.rs`, 'compute_diff', 'repo::objects::keep(', 'objects.scope(diff)'],
    [`${CORE}/pull_request/service.rs`, 'compare_branches', 'repo::objects::keep(', 'objects.scope(comparison)'],
  ]],
  ['kept_refs.rs:write_refs', [
    MERGE,
    [`${CORE}/pull_request/service.rs`, 'create_pr', 'repo::objects::while_kept(', 'PendingCommit::local('],
    [`${CORE}/pull_request/held_commits.rs`, 'follow_with', 'let follow = async {', 'objects::while_kept(repo_root, base.id, follow)'],
    [`${CORE}/pull_request/held_commits.rs`, 'hold_rows_of', 'hold_rows_in_place(', 'objects::while_kept(repo_root, repository.id, hold)'],
  ]],
  ['service.rs:bring_replay_home', [MERGE]],
  ['service.rs:replay_rebase', [MERGE]],
  ['merge_queue.rs:ensure_merge_group_ci', [MERGE_GROUP]],
  ['merge_queue.rs:delete_merge_group_ref', 'deletion'],
  ['merge_queue.rs:retire_losing_merge_group_pipeline', [MERGE_GROUP]],
  ['merge_queue.rs:publish', [MERGE_GROUP]],
  ['merge_queue.rs:drop', 'deletion'],
  ['service.rs:publish_mirrored_refs', [
    [`${CORE}/mirror/service.rs`, 'publish_mirrored_refs', 'repo::objects::keep(', 'objects.scope(fetch)'],
  ]],
  ['service.rs:run_git_clone_mirror', 'other_repository'],
  ['service.rs:run_git_remote_update', 'other_repository'],
  ['service.rs:clone_repo_with_pull_heads', 'creation'],
  ['service.rs:fetch_source_pull_heads', 'import'],
  ['pull_heads.rs:change_own_branch', 'import'],
  ['actions.rs:load_from_upstream', 'other_repository'],
  ['service.rs:import_wiki_pages_from_destination', 'other_repository'],
]);

const SERVER_SIDE_POLICY_PRODUCERS = [
  ['crates/rg-core/src/repo/service.rs', 'create_or_update_file'],
  ['crates/rg-core/src/repo/service.rs', 'update_files_in_commit'],
  ['crates/rg-core/src/repo/service.rs', 'delete_file'],
].map(([file, symbol]) => ({ file, symbol }));

// Production git calls that take their arguments from a variable, where the
// census cannot read which command it is (card_bbd1165047c1), and the commands of
// `GIT_REF_COMMANDS` the function around each may name: only those that move no
// ref of a repository here.
const ARGUMENTS_IN_A_VARIABLE = new Map([
  ['crates/rg-core/src/branch_protection/authorship.rs:read_history', []], // rev-list
  // Its refs are the remote's.
  ['crates/rg-core/src/mirror/push.rs:run_git_push', ['push']],
  ['crates/rg-core/src/pull_request/replay.rs:commits_to_pick', []], // rev-list
  ['crates/rg-core/src/pull_request/service.rs:plombir_git_patch_text', []], // diff
  ['crates/rg-git/src/archive_text.rs:marked', []], // read-tree, check-attr
  ['crates/rg-git/src/kept_refs.rs:keep_if_blocking', []], // rev-list
  ['crates/rg-git/src/kept_refs.rs:any_contains', []], // for-each-ref
  ['crates/rg-git/src/maintenance.rs:run_gc', []], // gc
  ['crates/rg-git/src/protocol/push_checks.rs:shared_ancestor', []], // merge-base
  ['crates/rg-git/src/protocol/receive_pack.rs:tips_connected', []], // rev-list
  ['crates/rg-git/src/protocol/upload_pack.rs:send_packfile', []], // pack-objects
  ['crates/rg-git/src/protocol/v2.rs:load_commit_graph', []], // rev-list
  ['crates/rg-git/src/protocol/v2.rs:stream_packfile', []], // pack-objects
  ['crates/rg-git/src/protocol/want_check.rs:first_beyond_public', []], // rev-list
  ['crates/rg-git/src/ref_advertisement.rs:reachable_from_advertised_refs', []], // rev-list
]);

// What every call goes through hands on the arguments it was given.
const GIT_PLUMBING = ['cli_gateway.rs', 'credentials.rs', 'invocation.rs'].map(
  (file) => `crates/rg-git/src/${file}`,
);

function rustFiles(dir) {
  const out = [];
  for (const entry of readdirSync(dir, { withFileTypes: true }).sort((a, b) =>
    a.name.localeCompare(b.name),
  )) {
    if (entry.name.startsWith('.') || entry.name === 'target' || entry.name === 'tests') continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...rustFiles(full));
    else if (entry.isFile() && entry.name.endsWith('.rs')) out.push(full);
  }
  return out;
}

function relative(file) {
  return path.relative(root, file).split(path.sep).join('/');
}

function closingDelimiter(code, open, opening, closing) {
  let depth = 0;
  for (let index = open; index < code.length; index += 1) {
    if (code[index] === opening) depth += 1;
    else if (code[index] === closing) {
      depth -= 1;
      if (depth === 0) return index;
    }
  }
  return null;
}

function functionRanges(code) {
  const ranges = [];
  const declaration = /\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^>{;]*>)?\s*\(/g;
  let match;
  while ((match = declaration.exec(code)) !== null) {
    const openParen = code.indexOf('(', match.index);
    const closeParen = closingDelimiter(code, openParen, '(', ')');
    if (closeParen === null) continue;
    const openBrace = code.indexOf('{', closeParen + 1);
    const semicolon = code.indexOf(';', closeParen + 1);
    if (openBrace < 0 || (semicolon >= 0 && semicolon < openBrace)) continue;
    const closeBrace = closingDelimiter(code, openBrace, '{', '}');
    if (closeBrace === null) continue;
    ranges.push({ symbol: match[1], start: match.index, end: closeBrace + 1 });
  }
  return ranges;
}

function ownerAt(ranges, index) {
  return ranges
    .filter((range) => index >= range.start && index < range.end)
    .sort((left, right) => right.start - left.start)[0] ?? null;
}

function callArguments(source, code, open) {
  const close = closingDelimiter(code, open, '(', ')');
  if (close === null) return null;
  const args = [];
  let start = open + 1;
  let depth = 0;
  for (let index = open + 1; index < close; index += 1) {
    const character = code[index];
    if ('([{'.includes(character)) depth += 1;
    else if (')]}'.includes(character)) depth -= 1;
    else if (character === ',' && depth === 0) {
      args.push(source.slice(start, index).trim());
      start = index + 1;
    }
  }
  if (depth !== 0) return null;
  args.push(source.slice(start, close).trim());
  return args;
}

const variableCalls = [];

// gix reads `packed-refs` before it locks it, also in 0.70.0. To delete a ref it writes
// back what it read, without what `git gc` packed in between: branches of others are
// lost (card_a91643041f41). To compare a ref with what it should be at it finds what
// was there before, and overwrites the push that came in between.
const BY_GIT_ONLY = new RegExp(
  [
    '\\bChange\\s*::\\s*(?:Delete\\b|\\*|\\{[^}]*\\bDelete\\b)',
    '\\b(?:RefEdit|Reference)\\s*::\\s*delete\\w*',
    '\\.\\s*delete\\s*\\(\\s*\\)',
    '\\bPackedRefs\\s*::\\s*(?:DeletionsAnd\\w+|\\*|\\{)',
    '\\.\\s*packed_refs\\s*\\(',
    '\\brefs\\s*\\.\\s*transaction\\s*\\(',
    '\\bPreviousValue\\s*::\\s*(?:Must\\w+|Existing\\w+|\\*|\\{)',
  ].join('|'),
  'g',
);
const byGix = [];

function discoverMovers(file) {
  const bytes = readFileSync(file, 'utf8');
  const code = productionRustCode(bytes);
  const source = productionRustSource(bytes);
  const ranges = functionRanges(code);
  const movers = [];

  if (!file.endsWith('_tests.rs')) {
    for (const { index, 0: written } of code.matchAll(BY_GIT_ONLY)) {
      const line = code.slice(0, index).split('\n').length;
      const symbol = ownerAt(ranges, index)?.symbol ?? '<outside-function>';
      byGix.push(`${relative(file)}:${line} (${symbol}, ${written.replace(/\s+/g, ' ')})`);
    }
  }

  const record = (index, primitive, call) => {
    const owner = ownerAt(ranges, index);
    movers.push({
      file: relative(file),
      symbol: owner?.symbol ?? '<outside-function>',
      primitive,
      line: code.slice(0, index).split('\n').length,
      body: owner ? source.slice(owner.start, owner.end) : '',
      call,
    });
  };

  // The arguments of git come first, behind the gateway for an `Invocation`, and the
  // repository it runs in after them: as an option, or as a path. The hooks of a push
  // are run on a database and a path, and are no git.
  const argumentsAt = (args) => (/^&?\s*(?:self\s*\.\s*)?(?:git|gateway)$/.test(args[0]) ? 1 : 0);
  const inAVariable = (args) => {
    const [list = '', repository = ''] = args.slice(argumentsAt(args));
    if (!/^&?\s*[a-z_]\w*(?:\.as_slice\(\))?$/.test(list)) return false;
    if (/^(?:None$|Some\s*\()/.test(repository)) return true;
    const path = /^&?\s*(?:self\s*\.\s*)?\w*(?:repo|path|dir|bare|tree)\w*(?:\.as_path\(\))?$/;
    return path.test(repository) && !/^&?\s*(?:\w+_)?db$/.test(list);
  };
  const recordVariable = (index) => {
    if (GIT_PLUMBING.includes(relative(file)) || file.endsWith('_tests.rs')) return;
    const owner = ownerAt(ranges, index);
    variableCalls.push({
      key: `${relative(file)}:${owner?.symbol ?? '<outside-function>'}`,
      line: code.slice(0, index).split('\n').length,
      body: owner ? source.slice(owner.start, owner.end) : '',
    });
  };

  const runCall = /\.(?:run\w*|transfer|spawn_async)\s*\(/g;
  for (const match of code.matchAll(runCall)) {
    const open = code.indexOf('(', match.index);
    const args = callArguments(source, code, open);
    if (args && inAVariable(args)) {
      recordVariable(match.index);
      continue;
    }
    const list = args?.[argumentsAt(args)];
    const command = list?.match(/^&\s*(?:vec!\s*)?\[\s*"([a-z-]+)"/s)?.[1];
    if (command && GIT_REF_COMMANDS.includes(command)) {
      record(match.index, `git:${command}`, list);
    }
  }

  for (const match of code.matchAll(/(?<!\bfn\s+)\bchange_refs\s*\(/g)) {
    const args = callArguments(source, code, code.indexOf('(', match.index));
    record(match.index, 'server:change_refs', args?.join(', ') ?? '');
  }

  const gixCall = /\.([a-z_]+)\s*\(/g;
  for (const match of code.matchAll(gixCall)) {
    const minimumArity = GIX_REF_METHODS.get(match[1]);
    if (minimumArity === undefined) continue;
    const args = callArguments(source, code, code.indexOf('(', match.index));
    const arity = args === null || (args.length === 1 && args[0] === '') ? 0 : args.length;
    if (arity >= minimumArity) record(match.index, `gix:${match[1]}`, args.join(', '));
  }

  return movers;
}

function functionBody(file, symbol) {
  const bytes = readFileSync(path.join(root, file), 'utf8');
  const code = productionRustCode(bytes);
  const source = productionRustSource(bytes);
  const matches = functionRanges(code).filter((range) => range.symbol === symbol);
  if (matches.length !== 1) return null;
  return source.slice(matches[0].start, matches[0].end);
}

const files = rustFiles(cratesDir).filter((file) => /^crates\/rg-[^/]+\//.test(relative(file)));
const movers = files.flatMap(discoverMovers);
const failures = [];
const seen = new Set();

for (const change of byGix) {
  failures.push(
    `${change} lets gix delete or compare a ref, which loses what git packs at that moment: use rg_git::ref_transaction::change_refs.`,
  );
}

for (const mover of movers) {
  const key = `${mover.file}:${mover.symbol}:${mover.primitive}`;
  const classification = CLASSIFIED_MOVERS.get(key);
  if (!classification) {
    failures.push(
      `Unclassified production ref mover ${mover.file}:${mover.line} (${mover.symbol}, ${mover.primitive}).`,
    );
    continue;
  }
  seen.add(key);

  const where = `${mover.file}:${mover.symbol}`;
  const literals = [...mover.call.matchAll(/"((?:[^"\\]|\\.)*)"/g)].map((literal) => literal[1]);
  const refspecs = literals.filter((literal) => literal.includes(':'));

  if (classification.policy === 'repository_creation') {
    // `--bare` copies branches and tags; `--mirror` copies every ref the source
    // has, `refs/replace/*` and `refs/pull/*` included, into a repository the
    // server then reads and serves (card_03ed757463d4).
    if (!literals.includes('--bare') || literals.includes('--mirror')) {
      failures.push(`${where} must create the repository with \`clone --bare\`, never \`--mirror\`.`);
    }
  }

  if (classification.policy === 'pull_mirror_publication') {
    const outside = refspecs.filter(
      (refspec) => !/^\+?refs\/(heads|tags)\/\*:refs\/\1\/\*$/.test(refspec),
    );
    if (refspecs.length === 0 || outside.length > 0) {
      failures.push(
        `${where} publishes ${JSON.stringify(outside)} — a pull mirror may write only refs/heads/* and refs/tags/* of the served repository.`,
      );
    }
  }

  if (classification.policy === 'imported_pull_heads') {
    // The refspecs are chosen by a `match` beside the call, so they are read
    // from the whole body rather than from the call's own literals.
    const bodyRefspecs = [...mover.body.matchAll(/"((?:[^"\\]|\\.)*)"/g)]
      .map((literal) => literal[1])
      .filter((literal) => /^\+?refs\//.test(literal) && literal.includes(':'));
    const outside = bodyRefspecs.filter(
      (refspec) =>
        !/^\+refs\/(pull|merge-requests)\/\*\/head:refs\/imported-pulls\/(\{name\}\/)?\*\/head$/.test(refspec),
    );
    if (bodyRefspecs.length === 0 || outside.length > 0) {
      failures.push(
        `${where} fetches ${JSON.stringify(outside)} — imported pull request heads may land only under refs/imported-pulls/.`,
      );
    }
    if (!literals.includes('--no-tags')) {
      failures.push(`${where} fetches pull request heads without \`--no-tags\`.`);
    }
  }

  if (classification.policy === 'server_scratch_ref' && !literals.includes('--no-tags')) {
    // A fetch with a destination follows tags into refs/tags/* — past tag
    // protection and the post-push hooks.
    failures.push(`${where} fetches into a scratch ref without \`--no-tags\`.`);
  }

  if (classification.policy === 'object_transfer_only') {
    if (refspecs.length > 0 || literals.includes('--tags')) {
      failures.push(`${where} is classified object-transfer-only but stores refs (${JSON.stringify([...refspecs, ...literals.filter((literal) => literal === '--tags')])}).`);
    }
  }

  if (classification.policy === 'leased_server_side_publish') {
    if (!mover.body.includes('--force-with-lease=')) {
      failures.push(`${mover.file}:${mover.symbol} does not enforce an explicit ref lease.`);
    }
    if (!mover.body.includes('validate_edit_branch')) {
      failures.push(`${mover.file}:${mover.symbol} publishes a branch without validating its name.`);
    }
  }

  if (classification.policy === 'locked_head_adoption') {
    if (!mover.body.includes('lock_default_branch(&repo_path)')) {
      failures.push(`${where} moves HEAD without the shared default-branch lock.`);
    }
    if (!mover.body.includes('write_row(branch.clone())') ||
        !mover.body.includes('restore unborn repository HEAD')) {
      failures.push(`${where} does not keep row publication and HEAD compensation inside the lock.`);
    }
  }
}

const variableOwners = new Set();
for (const { key, line, body } of variableCalls) {
  variableOwners.add(key);
  const may = ARGUMENTS_IN_A_VARIABLE.get(key);
  if (!may) {
    failures.push(
      `${key} (line ${line}) gives git its arguments in a variable: write them at the call, or name the function in ARGUMENTS_IN_A_VARIABLE.`,
    );
    continue;
  }
  const named = GIT_REF_COMMANDS.filter(
    (command) => body.includes(`"${command}"`) && !may.includes(command),
  );
  if (named.length > 0) {
    failures.push(
      `${key} (line ${line}) gives git its arguments in a variable and names ${named.join(', ')}: write them at the call.`,
    );
  }
}
for (const key of ARGUMENTS_IN_A_VARIABLE.keys()) {
  if (!variableOwners.has(key)) {
    failures.push(`${key} gives git no arguments in a variable any more: take it off ARGUMENTS_IN_A_VARIABLE.`);
  }
}

const lockTakers = new Map();
for (const mover of CLASSIFIED_MOVERS.values()) {
  const name = `${path.posix.basename(mover.file)}:${mover.symbol}`;
  const kept = OBJECTS_KEPT_BY.get(name);
  if (Array.isArray(kept)) {
    for (const taker of kept) lockTakers.set(taker.join(' '), taker);
  } else if (!NOTHING_TO_KEEP.includes(kept)) {
    failures.push(`${name} moves a ref and does not say who keeps the objects it names (OBJECTS_KEPT_BY).`);
  }
}
for (const [file, symbol, first, second] of lockTakers.values()) {
  const body = functionBody(file, symbol) ?? '';
  const taken = body.indexOf(first);
  if (taken < 0 || body.indexOf(second, taken) < 0) {
    failures.push(
      `${file}:${symbol} no longer keeps the objects it puts a ref on: expected \`${first}\`, then \`${second}\`.`,
    );
  }
}

for (const producer of SERVER_SIDE_POLICY_PRODUCERS) {
  const body = functionBody(producer.file, producer.symbol);
  if (body === null) {
    failures.push(
      `Server-side policy producer disappeared or is ambiguous: ${producer.file}:${producer.symbol}.`,
    );
    continue;
  }
  if (!body.includes('ServerSideCommitPolicy')) {
    failures.push(`${producer.file}:${producer.symbol} no longer carries ServerSideCommitPolicy.`);
  }
  if (!body.includes('verify_created_commit')) {
    failures.push(
      `${producer.file}:${producer.symbol} no longer verifies the created commit before publishing.`,
    );
  }
  // Between the two: who makes the commit is written down before the branch
  // moves, or the branch does not move (card_1b189c69b5ec).
  const verified = body.indexOf('verify_created_commit');
  const recorded = body.indexOf('push_policy.record_publication(&commit_sha)?');
  const published = body.indexOf('push_branch_with_lease');
  if (recorded < verified || published < recorded) {
    failures.push(
      `${producer.file}:${producer.symbol} does not record whose commit it publishes before the branch moves.`,
    );
  }
  if (!body.includes('push_branch_with_lease')) {
    failures.push(
      `${producer.file}:${producer.symbol} no longer publishes through push_branch_with_lease.`,
    );
  }
}

for (const [key, classification] of CLASSIFIED_MOVERS) {
  if (!seen.has(key)) {
    failures.push(
      `Classified ref mover disappeared or changed shape: ${classification.file}:${classification.symbol} (${classification.primitive}, ${classification.policy}).`,
    );
  }
}

if (movers.length < CLASSIFIED_MOVERS.size) {
  failures.push(
    `Ref-mover census found only ${movers.length}; expected at least ${CLASSIFIED_MOVERS.size}.`,
  );
}

if (failures.length > 0) {
  for (const failure of failures) console.log(`FAIL ${failure}`);
  process.exit(1);
}

const byPolicy = new Map();
for (const classification of CLASSIFIED_MOVERS.values()) {
  byPolicy.set(classification.policy, (byPolicy.get(classification.policy) ?? 0) + 1);
}
console.log(
  `Server-side ref policy census ok: ${movers.length} mover(s), ` +
    [...byPolicy]
      .map(([policy, count]) => `${policy}=${count}`)
      .join(', '),
);
