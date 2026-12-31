#!/usr/bin/env node
import assert from 'node:assert/strict';
import path from 'node:path';
import { loadProductionRust } from './lib/rust-consumer-contract.mjs';
import { checkPrivateForkSources, checkDirectForkFetches } from './private-fork-source-contract-check.mjs';

const production = loadProductionRust(path.resolve('crates'));
assert.deepEqual(checkPrivateForkSources(production), [], 'baseline must be green');
const service = path.resolve('crates/rg-core/src/pull_request/service.rs');
const queue = path.resolve('crates/rg-core/src/pull_request/merge_queue.rs');
const held = path.resolve('crates/rg-core/src/pull_request/held_commits.rs');
const policy = path.resolve('crates/rg-core/src/pull_request/fork_source.rs');
const mutations = [
  [service, 'fork_source::may_publish(', 'fork_source::unchecked('],
  [service, 'if frozen', 'if false'],
  [service, 'fork_source::open(db, repo_root, &head_repo)', 'unchecked(db, repo_root, &head_repo)'],
  [service, 'fork.as_ref().map_or(&*head_repo_path, ', 'named(&head_repo_path, '],
  [service, 'fork.as_ref().map_or(&*head_path, ', 'named(&head_path, '],
  [held, 'Arc::new(super::fork_source::open(', 'Arc::new(unchecked('],
  [held, 'Some(super::fork_source::open(', 'Some(unchecked('],
  [held, 'SourceAt::Fork(super::fork_source::open(', 'SourceAt::Fork(unchecked('],
  [held, 'let held = super::fork_source::open(', 'let held = unchecked('],
  [policy, 'hold_directory_of_for_request(db', 'open_directory(db'],
  [queue, 'fork_source::resolve(', 'fork_source::unchecked('],
  [policy, 'can_write_repo(', 'can_read_repo('],
  [policy, 'is_usable()', 'is_active'],
  [policy, 'let verdict = is_live(', 'let verdict = unchecked('],
  [held, 'fork_source::resolve(db, pr)', 'fork_source::unchecked(db, pr)'],
  [held, 'Source::Unavailable => Err(', 'Source::Unavailable => publish('],
  // A fork that is not asked whether it is still in place.
  [service, 'fork.still_in_place(db, repo_root).await?;\n    }\n    let (head_sha', '}\n    let (head_sha'],
  [service, 'fork.still_in_place(db, repo_root).await?;\n    }\n    let (diff', '}\n    let (diff'],
  [service, 'fork.still_in_place(db, repo_root).await?;\n    }\n    let (comparison', '}\n    let (comparison'],
  [held, 'if let Err(error) = fork.still_in_place(db, repo_root).await {', 'if let Err(error) = brought {'],
  [held, 'fork.still_in_place(db, repo_root).await?;\n    }\n    let Some(tip)', '}\n    let Some(tip)'],
  [held, 'held.still_in_place(db, repo_root).await?;', ''],
  // The same for one that is opened again.
  [held, 'readable_source(db, repo_root, &repository', 'unchecked(db, repo_root, &repository'],
  [held, 'follow_with(db, repo_root, &pr, &tip).await?', 'follow_with(db, repo_root, &pr, &tip).await.ok()'],
  // A row that is moved before its head is on a ref (card_67ac65da9504).
  [policy, 'hold(pr.clone()).await?', 'hold(pr.clone()).await.unwrap_or(HeadConsent::Stands)'],
];
for (const [file, oldText, newText] of mutations) {
  const changed = new Map(production);
  assert(changed.get(file).includes(oldText), `mutation anchor ${oldText}`);
  changed.set(file, changed.get(file).replace(oldText, newText));
  assert(checkPrivateForkSources(changed).length, `gate survived removing ${oldText}`);
}
for (const sink of ['run_fork_fetch', 'bring_from_fork', 'move_head', 'compare_and_swap_open_head_sha', 'move_open_head_without_consent', 'update_open_head_sha', 'advance_open_head_sha']) {
  const changed = new Map(production);
  changed.set(path.resolve('crates/rg-core/src/pull_request/unreviewed.rs'), `fn bypass() { ${sink}(); }`);
  assert(checkPrivateForkSources(changed).length, `unreviewed ${sink} bypass survived`);
}
const bypass = path.resolve('crates/rg-core/src/pull_request/unreviewed.rs');
assert(checkDirectForkFetches(
  new Map([[bypass, 'fn bypass() { git.run(&[       ]); }']]),
  new Map([[bypass, 'fn bypass() { git.run(&["fetch"]); }']]),
).length, 'a new direct Git fetch bypass survived');
console.log('Private fork source regression: 31 mutations rejected');
