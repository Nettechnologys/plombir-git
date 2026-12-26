#!/usr/bin/env node

// Mutation stand for exact-name-comparison-contract-check.mjs: every way to
// write the comparison it exists to refuse, and the ways it could go quiet.

import { appendFileSync, cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { runNode } from './lib/fixture-pool.mjs';
import { removeScratchDir, scratchDir } from './lib/scratch-dir.mjs';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const check = join(root, 'scripts', 'exact-name-comparison-contract-check.mjs');
const RELEASES = 'crates/rg-db/src/ops/release_ops.rs';
const TICKS = 'crates/rg-db/src/ops/ci_schedule_ops.rs';

const added = (file, body, refused) => ({
  mutate: (tree) => appendFileSync(join(tree, file), `\nfn mutant() {\n    ${body}\n}\n`),
  refused,
});

const cases = {
  'the tree as it is': { mutate: () => {}, refused: null },
  'a plain comparison': added(
    RELEASES,
    'q.filter(release::Column::TagName.eq(tag));',
    '`release.tag_name` is compared with `.eq(`',
  ),
  'a comparison over two lines': added(
    RELEASES,
    'q.filter(release::Column::TagName\n        .is_in(tags));',
    '`release.tag_name` is compared with `.is_in(`',
  ),
  'a comparison of a column expression': added(
    RELEASES,
    'q.filter(Expr::col((release::Entity, release::Column::TagName)).ne(tag));',
    '`release.tag_name` is compared with `.ne(`',
  ),
  'a comparison of `into_expr`': added(
    RELEASES,
    'q.filter(release::Column::TagName.into_expr().like(tag));',
    '`release.tag_name` is compared with `.like(`',
  ),
  'an imported `Column`': added(
    TICKS,
    'q.filter(Column::Workflow.eq(workflow));',
    '`ci_schedule_tick.workflow` is compared with `.eq(`',
  ),
  'an entity under another name': added(
    'crates/rg-core/src/lib.rs',
    'use rg_db::entities::pull_request as pr;\n    q.filter(pr::Column::HeadBranch.eq(b));',
    '`pull_request.head_branch` is compared with `.eq(`',
  ),
  // What the list of names used to miss (W12C-R1).
  'an environment': added(
    'crates/rg-db/src/ops/ci_environment_ops.rs',
    'q.filter(ci_environment::Column::Name.eq(name));',
    '`ci_environment.name` is compared with `.eq(`',
  ),
  'a column nobody has thought of': {
    mutate: (tree) => {
      const file = join(tree, 'crates/rg-db/src/entities/release.rs');
      const source = readFileSync(file, 'utf8');
      if (!source.includes('pub tag_name:')) throw new Error('the anchor in release.rs is gone');
      writeFileSync(file, source.replace('pub tag_name:', 'pub channel: Option<String>,\n    pub tag_name:'));
      appendFileSync(
        join(tree, RELEASES),
        '\nfn mutant() {\n    q.filter(release::Column::RepoId.eq(1)).filter(release::Column::Channel.eq(c));\n}\n',
      );
    },
    refused: '`release.channel` is compared with `.eq(`',
  },
  'a listed column nobody compares': {
    mutate: (tree) => {
      const file = join(tree, 'crates/rg-db/src/ops/instance_signing_key_ops.rs');
      const source = readFileSync(file, 'utf8');
      const mutated = source.replaceAll('Column::Kid.eq(', 'Column::Kid.gt(');
      if (mutated === source) throw new Error('the anchor in instance_signing_key_ops.rs is gone');
      writeFileSync(file, mutated);
    },
    refused: 'instance_signing_key.kid is listed here and nothing compares it',
  },
  'a column that is not text': added(RELEASES, 'q.filter(release::Column::RepoId.eq(1));', null),
  'a test': {
    mutate: (tree) =>
      appendFileSync(
        join(tree, RELEASES),
        '\n#[cfg(test)]\nmod mutant {\n    fn f() {\n        q.filter(release::Column::TagName.eq(t));\n    }\n}\n',
      ),
    refused: null,
  },
  'a listed column that was renamed': {
    mutate: (tree) => {
      const file = join(tree, 'crates/rg-db/src/entities/instance_signing_key.rs');
      const source = readFileSync(file, 'utf8');
      if (!source.includes('pub kid:')) throw new Error('the anchor in instance_signing_key.rs is gone');
      writeFileSync(file, source.replace('pub kid:', 'pub handle:'));
    },
    refused: 'instance_signing_key.kid is listed here and no entity has it',
  },
  'no sources to read': {
    mutate: (tree) => rmSync(join(tree, 'crates/rg-db/src/ops'), { recursive: true }),
    refused: 'this check saw nothing',
  },
};

const verdicts = await Promise.all(
  Object.entries(cases).map(async ([name, { mutate, refused }]) => {
    const tree = scratchDir(join(tmpdir(), 'plombir-git-exact-names-'));
    try {
      for (const crate of ['rg-db', 'rg-db-migration', 'rg-core']) {
        mkdirSync(join(tree, 'crates', crate), { recursive: true });
        cpSync(join(root, 'crates', crate, 'src'), join(tree, 'crates', crate, 'src'), {
          recursive: true,
        });
      }
      mutate(tree);
      const { status, output } = await runNode([check], { cwd: tree });
      const right = refused === null ? status === 0 : status === 1 && output.includes(refused);
      return right ? null : `${name}: exit ${status}\n${output}`;
    } finally {
      removeScratchDir(tree);
    }
  }),
);
const wrong = verdicts.filter(Boolean);
if (wrong.length > 0) {
  console.error(wrong.join('\n'));
  process.exit(1);
}
console.log(`exact name comparison stand ok (${verdicts.length} cases)`);
