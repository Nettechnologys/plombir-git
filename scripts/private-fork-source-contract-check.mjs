#!/usr/bin/env node
// Publishing a private source must keep checking the PR author's authority.
// This ratchet complements request/ODB tests; it is not a Rust type checker.
import path from 'node:path';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { loadProductionRust, blankRustComments, stripCfgTestItems } from './lib/rust-consumer-contract.mjs';

function functions(source) {
  const result = [];
  for (const match of source.matchAll(/^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)\b/gm)) {
    const open = source.indexOf('{', match.index);
    if (open < 0) continue;
    let end = open + 1, depth = 1;
    while (end < source.length && depth) {
      if (source[end] === '{') depth++;
      if (source[end] === '}') depth--;
      end++;
    }
    result.push({ name: match[1], open, end, body: source.slice(open, end) });
  }
  return result;
}

const SERVICE = 'crates/rg-core/src/pull_request/service.rs';
const SOURCE = 'crates/rg-core/src/pull_request/fork_source.rs';
const HELD = 'crates/rg-core/src/pull_request/held_commits.rs';
const QUEUE = 'crates/rg-core/src/pull_request/merge_queue.rs';

export function checkPrivateForkSources(production) {
  const failures = [], entries = new Map();
  for (const [file, source] of production) {
    const relative = path.relative(process.cwd(), path.resolve(file)).split(path.sep).join('/');
    const fns = functions(source);
    for (const fn of fns) entries.set(`${relative}:${fn.name}`, fn.body);
    for (const call of source.matchAll(/\b(run_fork_fetch|bring_from_fork|move_head|compare_and_swap_open_head_sha|move_open_head_without_consent|update_open_head_sha|advance_open_head_sha)\s*\(/g)) {
      if (/\bfn\s+$/.test(source.slice(0, call.index))) continue;
      const fn = fns.find(f => f.open < call.index && f.end > call.index);
      const key = `${relative}:${fn?.name ?? '<unclassified>'}`;
      const allowed = call[1] === 'run_fork_fetch'
        ? [`${SERVICE}:compute_diff`, `${SERVICE}:compare_branches`, `${SERVICE}:merge_claimed_pr`, `${HELD}:bring_from_fork`]
        : call[1] === 'bring_from_fork'
          ? [`${SERVICE}:create_pr`, `${HELD}:follow_with`]
        : call[1] === 'move_head'
          ? [`${SOURCE}:refresh_open_heads`, `${SOURCE}:advance_open_heads`, `${HELD}:follow_opened`]
        : ['compare_and_swap_open_head_sha', 'move_open_head_without_consent'].includes(call[1])
          ? [`${SOURCE}:move_head`] : [];
      if (!allowed.includes(key)) failures.push(`${key}: unreviewed ${call[1]} source-publication path`);
    }
  }
  const requireBefore = (key, guard, sink) => {
    const body = entries.get(key);
    const at = body?.indexOf(guard) ?? -1;
    const until = sink ? (body?.indexOf(sink) ?? -1) : body?.length;
    if (at < 0 || until === undefined || until < 0 || at >= until) failures.push(`${key}: ${guard} must precede ${sink ?? 'completion'}`);
  };
  requireBefore(`${SERVICE}:create_pr`, 'fork_source::may_publish(', 'try_get_branch_sha(');
  // The fork's head is copied into the base for good: by whoever opens the pull
  // request, and afterwards by whatever follows its branch.
  requireBefore(`${SERVICE}:create_pr`, 'fork_source::may_publish(', 'bring_from_fork(');
  requireBefore(`${HELD}:follow_with`, 'fork_source::resolve(', 'bring_from_fork(');
  requireBefore(`${HELD}:follow_with`, 'Source::Unavailable => Err(', 'bring_from_fork(');
  requireBefore(`${SERVICE}:compute_diff`, 'fork_source::resolve(', 'change_repository(');
  requireBefore(`${SERVICE}:compute_diff`, 'if frozen', 'require_pull_request_branch(');
  requireBefore(`${SERVICE}:compute_diff`, 'recorded_diff_revs(', 'require_pull_request_branch(');
  // The name of a fork may be another repository's by the time it is read
  // (card_42ff5428c21d): it is read through the directory that `open` holds.
  requireBefore(`${SOURCE}:open`, 'hold_directory_of_for_request(db, repo_root, fork.id)');
  for (const name of ['compute_diff', 'compare_branches']) {
    requireBefore(`${SERVICE}:${name}`, 'fork_source::open(', 'change_repository(');
    requireBefore(`${SERVICE}:${name}`, '.map_or(&*head', 'run_fork_fetch(');
  }
  requireBefore(`${SERVICE}:create_pr`, 'fork_source::may_publish(', 'fork_source::open(');
  requireBefore(`${SERVICE}:create_pr`, 'fork_source::open(', 'try_get_branch_sha(');
  requireBefore(`${HELD}:follow_with`, 'fork_source::open(', 'bring_from_fork(');
  requireBefore(`${HELD}:pushed_since`, 'fork_source::open(', 'tip_containing(');
  requireBefore(`${HELD}:readable_source`, 'fork_source::resolve(', 'fork_source::open(');
  requireBefore(`${HELD}:head_still_in_a_fork`, 'fork_source::open(', 'tip_containing(');
  // The fork is asked whether it is still in place before anything that was read of it is
  // used, a failure included.
  const inPlace = '.still_in_place(db, repo_root).await';
  for (const [key, used] of [
    [`${SERVICE}:create_pr`, 'let (head_sha, base_sha) = read?'],
    [`${SERVICE}:compute_diff`, 'let (diff, key) = read?'],
    [`${SERVICE}:compare_branches`, 'let (comparison, key) = read?'],
    [`${HELD}:bring_from_fork`, 'pending.discard()'],
    [`${HELD}:pushed_since`, 'tip? else'],
    [`${HELD}:head_still_in_a_fork`, 'tip?.is_none()'],
  ]) {
    requireBefore(key, inPlace, used);
  }
  requireBefore(`${SERVICE}:merge_under_lock`, 'fork_source::is_live(', 'ops::claim_merge(');
  requireBefore(`${SERVICE}:merge_claimed_pr`, 'fork_source::resolve(', 'require_pull_request_branch(');
  requireBefore(`${SERVICE}:try_auto_merge`, 'fork_source::is_live(', 'merge_pr_holding(');
  requireBefore(`${QUEUE}:ensure_merge_group_ci`, 'fork_source::resolve(', 'fork_head_ci_is_approved(');
  requireBefore('crates/rg-core/src/pull_request/ci.rs:fork_head_ci_is_approved', 'fork_source::is_live(', 'ci_approved_sha');
  requireBefore('crates/rg-core/src/push_hooks.rs:synchronize_open_pr_heads', 'fork_source::refresh_open_heads(');
  requireBefore('crates/rg-core/src/review/service.rs:apply_suggestions', 'fork_source::advance_open_heads(');
  for (const name of ['refresh_open_heads', 'advance_open_heads']) {
    requireBefore(`${SOURCE}:${name}`, 'cached_is_live(', 'hold(pr.clone())');
    // `?`: a head that could not be held never reaches the row.
    requireBefore(`${SOURCE}:${name}`, 'hold(pr.clone()).await?', 'move_head(');
  }
  // A pull request that is opened again goes to a tip its source may still show, and
  // only once the base holds it.
  requireBefore(`${HELD}:follow_opened`, 'readable_source(', 'source.tip(');
  requireBefore(`${HELD}:follow_opened`, 'follow_with(db, repo_root, &pr, &tip).await?', 'move_head(');
  requireBefore(`${SOURCE}:cached_is_live`, 'is_live(', 'verdicts.insert(');
  for (const check of ['deleted_at.is_some()', 'is_usable()', 'can_write_repo(']) {
    requireBefore(`${SOURCE}:may_publish`, check);
  }
  return failures;
}

export function checkDirectForkFetches(production, originals) {
  const failures = [];
  // A new direct fetch must not silently sidestep the shared helper's caller
  // allowlist. Only the existing helper and the separately gated queue own one.
  for (const [file, source] of production) {
    if (!file.includes('/pull_request/')) continue;
    const relative = path.relative(process.cwd(), file).split(path.sep).join('/');
    const fns = functions(source);
    const strings = blankRustComments(stripCfgTestItems(originals.get(file)));
    for (const match of strings.matchAll(/"fetch"/g)) {
      const fn = fns.find(f => f.open < match.index && f.end > match.index);
      const key = `${relative}:${fn?.name ?? '<unclassified>'}`;
      // A replay is fetched from its own temporary worktree, built solely
      // from already-held base objects; it never reads a foreign repository.
      if (![`${SERVICE}:run_fork_fetch`, `${QUEUE}:ensure_merge_group_ci`, `${SERVICE}:bring_replay_home`].includes(key)) failures.push(`${key}: unreviewed direct fork fetch`);
    }
  }
  return failures;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const production = loadProductionRust(path.resolve('crates'));
  const originals = new Map([...production.keys()].filter(file => file.includes('/pull_request/')).map(file => [file, readFileSync(file, 'utf8')]));
  const failures = [...checkPrivateForkSources(production), ...checkDirectForkFetches(production, originals)];
  if (failures.length) {
    console.error(failures.join('\n')); process.exitCode = 1;
  } else console.log('Private fork source: creation, refresh, diff, CI and merge gates verified');
}
