#!/usr/bin/env node

// Mutation stand for workflow-yaml-contract-check.mjs. It runs the real check
// against a copy of the workflows, mutated one way at a time, and asserts the
// check goes red naming what changed.

import { spawnSync } from 'node:child_process';
import { cpSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { scratchDir } from './lib/scratch-dir.mjs';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const check = join(root, 'scripts', 'workflow-yaml-contract-check.mjs');

function runFixture(name, file, before, after, expectedStatus, expectedOutput) {
  const fixture = scratchDir(join(tmpdir(), 'plombir-git-workflow-yaml-'));
  try {
    const workflows = join(fixture, '.github', 'workflows');
    cpSync(join(root, '.github', 'workflows'), workflows, { recursive: true });
    const path = join(workflows, file);
    const source = readFileSync(path, 'utf8');
    if (!source.includes(before)) {
      throw new Error(`${name}: fixture anchor disappeared: ${JSON.stringify(before)}`);
    }
    writeFileSync(path, source.replace(before, after));
    const result = spawnSync(process.execPath, [check], {
      env: { ...process.env, PLOMBIR_GIT_WORKFLOW_YAML_ROOT: fixture },
      encoding: 'utf8',
    });
    const output = `${result.stdout ?? ''}${result.stderr ?? ''}`;
    if (result.status !== expectedStatus || !output.includes(expectedOutput)) {
      throw new Error(
        `${name}: expected exit ${expectedStatus} and ${JSON.stringify(expectedOutput)}, `
          + `got exit ${result.status}\n${output}`,
      );
    }
    console.log(`✅ ${name}`);
  } finally {
    rmSync(fixture, { recursive: true, force: true });
  }
}

const VALIDATE = '  validate:\n    runs-on: ubuntu-24.04\n    timeout-minutes: 10\n';
const NO_LIMIT = 'release.yml: job `validate` has no `timeout-minutes`';

runFixture('the workflows as they are', 'release.yml', VALIDATE, VALIDATE, 0, 'workflow yaml: ');
runFixture(
  'a job without a limit',
  'release.yml',
  VALIDATE,
  VALIDATE.replace('    timeout-minutes: 10\n', ''),
  1,
  NO_LIMIT,
);
runFixture(
  'a limit that is no number',
  'release.yml',
  VALIDATE,
  VALIDATE.replace('10', "'soon'"),
  1,
  NO_LIMIT,
);
runFixture(
  'a job that calls a workflow has its limits there',
  'release.yml',
  'jobs:\n',
  'jobs:\n  called:\n    uses: ./.github/workflows/cla.yml\n',
  0,
  'workflow yaml: ',
);
