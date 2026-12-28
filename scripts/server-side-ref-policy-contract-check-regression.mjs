#!/usr/bin/env node

import {
  appendFileSync,
  cpSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { scratchDir } from './lib/scratch-dir.mjs';
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir } from 'node:os';

const scriptsDir = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(scriptsDir, '..');
const check = path.join(scriptsDir, 'server-side-ref-policy-contract-check.mjs');
const fixture = scratchDir(path.join(tmpdir(), 'plombir-git-ref-policy-'));
const sources = [
  'crates/rg-git/src/protocol/receive_pack.rs',
  'crates/rg-git/src/protocol/receive_pack/arrived.rs',
  'crates/rg-git/src/kept_refs.rs',
  'crates/rg-git/src/ref_transaction.rs',
  'crates/rg-core/src/repo/service.rs',
  'crates/rg-core/src/pull_request/service.rs',
  'crates/rg-core/src/pull_request/merge_queue.rs',
  'crates/rg-core/src/mirror/service.rs',
  'crates/rg-core/src/import/service.rs',
  'crates/rg-core/src/import/pull_heads.rs',
  'crates/rg-ci/src/actions.rs',
  // No movers here, but functions that take a lock for one.
  'crates/rg-core/src/branch_protection/push_rules.rs',
  'crates/rg-core/src/pull_request/held_commits.rs',
  'crates/rg-core/src/review/service.rs',
  // Nor here, but git calls whose arguments are in a variable.
  'crates/rg-core/src/branch_protection/authorship.rs',
  'crates/rg-core/src/mirror/push.rs',
  'crates/rg-core/src/pull_request/replay.rs',
  'crates/rg-git/src/archive_text.rs',
  'crates/rg-git/src/maintenance.rs',
  'crates/rg-git/src/protocol/push_checks.rs',
  'crates/rg-git/src/protocol/upload_pack.rs',
  'crates/rg-git/src/protocol/v2.rs',
  'crates/rg-git/src/protocol/want_check.rs',
  'crates/rg-git/src/ref_advertisement.rs',
];

for (const relative of sources) {
  const target = path.join(fixture, relative);
  mkdirSync(path.dirname(target), { recursive: true });
  cpSync(path.join(root, relative), target);
}

function run() {
  return spawnSync(process.execPath, [check], {
    cwd: root,
    env: { ...process.env, PLOMBIR_GIT_SERVER_SIDE_REF_POLICY_ROOT: fixture },
    encoding: 'utf8',
  });
}

function expectGreen(label) {
  const result = run();
  if (result.status !== 0) {
    throw new Error(`${label} unexpectedly failed:\n${result.stdout}${result.stderr}`);
  }
}

function expectRed(label, needle) {
  const result = run();
  const output = `${result.stdout}${result.stderr}`;
  if (result.status === 0 || !output.includes(needle)) {
    throw new Error(`${label} did not fail on ${JSON.stringify(needle)}:\n${output}`);
  }
}

try {
  expectGreen('clean classified census');

  const repoService = path.join(fixture, 'crates/rg-core/src/repo/service.rs');
  const cleanRepoService = readFileSync(repoService, 'utf8');
  writeFileSync(
    repoService,
    cleanRepoService.replace(
      'let _lock = lock_default_branch(&repo_path).await?;',
      'let _lock = ();',
    ),
  );
  expectRed('unlocked HEAD adoption mutation', 'without the shared default-branch lock');
  writeFileSync(repoService, cleanRepoService);
  appendFileSync(
    repoService,
    '\nfn unclassified_ref_writer(git: &rg_git::cli_gateway::GitCommandGateway) {\n' +
      '    let _ = git.run_or_bail(&["update-ref", "refs/heads/main", "deadbeef"], None);\n' +
      '}\n',
  );
  expectRed('new mover mutation', 'Unclassified production ref mover');
  writeFileSync(repoService, cleanRepoService);
  appendFileSync(
    repoService,
    '\nfn unclassified_transfer(invocation: &Invocation, git: &Gateway, url: &str) {\n' +
      '    let _ = invocation.transfer(git, &["fetch", "--progress", url], None, None);\n' +
      '}\n',
  );
  expectRed('new transfer mutation', 'unclassified_transfer, git:fetch');

  // card_bbd1165047c1: the same with its arguments in a variable went unseen.
  for (const [what, call] of [
    ['transfer', 'invocation.transfer(git, &args, Some(path), None)'],
    ['run', 'git.run(&args, Some(path))'],
    ['run in an environment', 'git.run_with_env(&args, Some(path), &[("GIT_REF_PARANOIA", "0")])'],
    ['run without a repository', 'git.run_or_bail(args.as_slice(), None)'],
    ['run in a repository in a variable', 'git.run(&args, repo_path)'],
    ['the same in an environment', 'git.run_with_env(&args, repo_path, &[("K", "V")])'],
    ['run with a name like that of a database', 'git.run(&args_db, Some(path))'],
    ['run in a tree', 'git.run_with_env(&args, &worktree, &[("K", "V")])'],
  ]) {
    writeFileSync(repoService, cleanRepoService);
    appendFileSync(
      repoService,
      '\nfn arguments_in_a_variable(invocation: &Invocation, git: &Gateway, url: &str, path: &Path) {\n' +
        '    let mut args = vec!["fetch", "--progress"];\n' +
        '    args.push(url);\n' +
        `    let _ = ${call};\n` +
        '}\n',
    );
    expectRed(`${what} with a variable mutation`, 'repo/service.rs:arguments_in_a_variable');
  }
  writeFileSync(
    repoService,
    `${cleanRepoService}\nfn moves_a_ref(path: &Path) {\n    let _ = change_refs(path, &changes, "why", None);\n}\n`,
  );
  expectRed('another caller of change_refs mutation', 'moves_a_ref, server:change_refs');

  writeFileSync(
    repoService,
    `${cleanRepoService}\nfn runs_the_hooks(repo_path: &Path) {\n    hooks.run(&hook_db, &repo_path, &owner);\n}\n`,
  );
  expectGreen('hooks that are run on a repository');

  // card_a91643041f41: a deletion through gix, alone or among updates, or an update
  // that expects something of the ref.
  for (const deletion of [
    'let _ = Change::Delete { expected, log };',
    'use gix::refs::transaction::Change::{Delete, Update};',
    'use gix::refs::transaction::Change::*;',
    'let _ = gix::refs::transaction::RefEdit::delete(name);',
    'let _ = repo.find_reference(name)?.delete();',
    'let _ = PackedRefs::DeletionsAndNonSymbolicUpdates(objects);',
    'use gix::refs::file::transaction::PackedRefs::*;',
    'let _ = gix::Reference::delete(reference);',
    'let _ = repo.refs.transaction().prepare(edits, fail, fail);',
    'let _ = transaction.packed_refs(mode);',
    'let expected = PreviousValue::MustExistAndMatch(target);',
    'let expected = gix::refs::transaction::PreviousValue::MustNotExist;',
  ]) {
    writeFileSync(repoService, `${cleanRepoService}\nfn deletes_a_ref() {\n    ${deletion}\n}\n`);
    expectRed(`"${deletion}" mutation`, 'lets gix delete or compare a ref');
  }
  const pushMirror = path.join(fixture, 'crates/rg-core/src/mirror/push.rs');
  const cleanPushMirror = readFileSync(pushMirror, 'utf8');
  const fetching = cleanPushMirror.replace('vec!["push", "--porcelain",', 'vec!["fetch", "--porcelain",');
  if (fetching === cleanPushMirror) {
    throw new Error('the push of a mirror no longer names its command the way this mutation expects');
  }
  writeFileSync(repoService, cleanRepoService);
  writeFileSync(pushMirror, fetching);
  expectRed('a named function with another command mutation', 'in a variable and names fetch');
  writeFileSync(pushMirror, cleanPushMirror);

  writeFileSync(
    repoService,
    cleanRepoService.replace(
      'push_policy.verify_created_commit(',
      'push_policy.observe_created_commit(',
    ),
  );
  expectRed(
    'dropped commit verification mutation',
    'no longer verifies the created commit before publishing',
  );

  writeFileSync(
    repoService,
    cleanRepoService.replace('        push_policy.record_publication(&commit_sha)?;\n', ''),
  );
  expectRed(
    'dropped push record mutation',
    'does not record whose commit it publishes before the branch moves',
  );

  writeFileSync(
    repoService,
    cleanRepoService.replaceAll('--force-with-lease=', '--force='),
  );
  expectRed('dropped lease mutation', 'does not enforce an explicit ref lease');

  writeFileSync(
    repoService,
    cleanRepoService.replace(
      '        push_branch_with_lease(\n',
      '        publish_branch_without_lease(\n',
    ),
  );
  expectRed(
    'producer bypasses leased publisher mutation',
    'no longer publishes through push_branch_with_lease',
  );

  writeFileSync(
    repoService,
    cleanRepoService.replace(
      'git.run(&["clone", "--bare", &source_url, &target_arg], None)',
      'git.run(&["clone", "--mirror", &source_url, &target_arg], None)',
    ),
  );
  expectRed('fork created with clone --mirror mutation', 'never `--mirror`');

  // Whoever puts a ref on objects that may have been there already holds the
  // lock on them (card_81374c0867fb).
  for (const [file, call, without] of [
    ['repo/service.rs', 'objects.scope(edit)', 'edit'],
    ['repo/service.rs', 'source_objects.scope(clone)', 'clone'],
    ['pull_request/service.rs', 'objects.scope(diff)', 'diff'],
    ['pull_request/service.rs', 'objects.scope(comparison)', 'comparison'],
    ['review/service.rs', 'objects.scope(commit)', 'commit'],
    ['mirror/service.rs', 'objects.scope(fetch)', 'fetch'],
    ['pull_request/merge_queue.rs', 'objects.scope(group)', 'group'],
    ['pull_request/service.rs', 'objects.scope(merge)', 'merge'],
    ['pull_request/held_commits.rs', 'objects::while_kept(repo_root, base.id, follow)', 'follow'],
    ['branch_protection/push_rules.rs', 'Some(Arc::new(crate::repo::objects::ObjectsOf(repo_id)))', 'None'],
    ['../../rg-git/src/protocol/receive_pack.rs', 'under(kept, receive)', 'receive'],
    ['../../rg-git/src/protocol/receive_pack.rs', 'under(kept, publish)', 'publish'],
    [
      '../../rg-git/src/protocol/receive_pack/arrived.rs',
      'carry_out(repo_path, &mut pack, self.commands, policy, applied)',
      'receive_and_publish(repo_path, &mut pack, self.commands, policy, applied)',
    ],
  ]) {
    const full = path.join(fixture, 'crates/rg-core/src', file);
    const clean = readFileSync(full, 'utf8');
    if (!clean.includes(call)) throw new Error(`${file} has no \`${call}\` to take away`);
    writeFileSync(full, clean.replace(call, without));
    expectRed(`${call} taken away`, 'no longer keeps the objects it puts a ref on');
    writeFileSync(full, clean);
  }

  const pullService = path.join(fixture, 'crates/rg-core/src/pull_request/service.rs');
  const cleanPullService = readFileSync(pullService, 'utf8');
  // The path nearly every merge takes, and the one the census used to miss
  // (card_4f51d61a783f): a new `commit_as` outside every classified merge.
  appendFileSync(
    pullService,
    '\nfn unclassified_commit_writer(repo: &gix::Repository, tree: gix::ObjectId, parent: gix::ObjectId) {\n' +
      '    let signature = merge_signature("0 +0000");\n' +
      '    let _ = repo.commit_as(signature, signature, "refs/heads/main", "m", tree, [parent]);\n' +
      '}\n',
  );
  expectRed('new commit_as mutation', 'Unclassified production ref mover');

  writeFileSync(pullService, cleanPullService);
  appendFileSync(
    pullService,
    '\nfn unclassified_fetch(git: &rg_git::cli_gateway::GitCommandGateway, from: &str) {\n' +
      '    let _ = git.run(\n        &[\n            "fetch",\n            from,\n' +
      '            "+refs/heads/*:refs/heads/*",\n        ],\n        None,\n    );\n}\n',
  );
  expectRed('new fetch-into-branches mutation', 'Unclassified production ref mover');

  writeFileSync(
    pullService,
    cleanPullService.replace(
      '            "fetch",\n            "--no-tags",\n            &head_repo_path',
      '            "fetch",\n            &head_repo_path',
    ),
  );
  expectRed('fork fetch follows tags mutation', 'without `--no-tags`');
  writeFileSync(pullService, cleanPullService);

  const mirrorService = path.join(fixture, 'crates/rg-core/src/mirror/service.rs');
  const cleanMirrorService = readFileSync(mirrorService, 'utf8');
  writeFileSync(
    mirrorService,
    cleanMirrorService.replace('"+refs/tags/*:refs/tags/*",', '"+refs/*:refs/*",'),
  );
  expectRed('mirror publishes every ref mutation', 'a pull mirror may write only');
  writeFileSync(mirrorService, cleanMirrorService);

  const mergeQueue = path.join(fixture, 'crates/rg-core/src/pull_request/merge_queue.rs');
  const cleanMergeQueue = readFileSync(mergeQueue, 'utf8');
  const taggedMergeQueue = cleanMergeQueue.replace(
    /"fetch",(\s+)&head_repo_path/,
    '"fetch",$1"--tags",$1&head_repo_path',
  );
  if (taggedMergeQueue === cleanMergeQueue) {
    throw new Error('the merge queue no longer fetches a fork head the way this mutation expects');
  }
  writeFileSync(mergeQueue, taggedMergeQueue);
  expectRed('object transfer stores tags mutation', 'is classified object-transfer-only but stores refs');
  writeFileSync(mergeQueue, cleanMergeQueue);

  writeFileSync(repoService, cleanRepoService);
  appendFileSync(
    repoService,
    '\nasync fn database_commit_decoy(txn: sea_orm::DatabaseTransaction) {\n' +
      '    let _ = txn.commit().await;\n}\n' +
      '\n// decoy.run(&["push", "origin", "main"], None);\n' +
      'const REF_MOVER_DECOY: &str = r#"git.run(&["update-ref", "refs/heads/main", "x"], None)"#;\n' +
      '#[cfg(test)]\nfn test_only_ref_writer(git: &rg_git::cli_gateway::GitCommandGateway) {\n' +
      '    let _ = git.run(&["push", "origin", "main"], None);\n}\n',
  );
  expectGreen('comments, strings, and cfg(test) decoys');

  console.log('Server-side ref policy census mutation stand ok');
} finally {
  rmSync(fixture, { recursive: true, force: true });
}
