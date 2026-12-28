#!/usr/bin/env node

// Runs the real `check-grafana-dashboards.mjs` against a stand-in for docker and
// a Grafana that answers from memory: a port that somebody else took is tried
// again, and nothing else is.

import { spawn } from 'node:child_process';
import { chmodSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { adoptChild, scratchDir } from './lib/scratch-dir.mjs';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const check = join(root, 'scripts', 'check-grafana-dashboards.mjs');

const work = scratchDir(join(tmpdir(), 'plombir-git-grafana-dashboards-'));
const repository = join(work, 'repository');
const bin = join(work, 'bin');
for (const dir of ['provisioning', 'dashboards']) {
  mkdirSync(join(repository, 'deploy', 'grafana', dir), { recursive: true });
}
mkdirSync(bin);
writeFileSync(
  join(repository, 'deploy', 'docker-compose.observability.yml'),
  'services:\n  grafana:\n    environment:\n      GF_USERS_ALLOW_SIGN_UP: "false"\n',
);
writeFileSync(
  join(repository, 'deploy', 'grafana', 'dashboards', 'one.json'),
  JSON.stringify({
    uid: 'one',
    title: 'One',
    panels: [{ id: 1, type: 'timeseries', datasource: { type: 'prometheus', uid: 'prom' }, targets: [] }],
  }),
);

const ANSWERS = {
  '/api/health': { database: 'ok', version: '0.0.0' },
  '/api/search': [{ uid: 'one' }],
  '/api/plugins?type=panel': [{ id: 'timeseries' }],
  '/api/plugins?type=datasource': [{ id: 'prometheus' }],
  '/api/datasources': [{ name: 'Prometheus', uid: 'prom', type: 'prometheus' }],
};
const grafana = createServer((request, response) => {
  const answer = ANSWERS[request.url] ?? ANSWERS[request.url.split('?')[0]];
  response.writeHead(answer ? 200 : 404, { 'Content-Type': 'application/json' });
  response.end(JSON.stringify(answer ?? {}));
});
await new Promise((ready) => grafana.listen(0, '127.0.0.1', ready));

// Like docker, it keeps the container of a `run` that found its port taken, and
// refuses another of the same name.
const journal = join(work, 'journal');
writeFileSync(
  join(bin, 'docker'),
  `#!${process.execPath}
const fs = require('node:fs');
const [command, ...args] = process.argv.slice(2);
const journal = process.env.STAND_JOURNAL;
const lines = fs.readFileSync(journal, 'utf8').split('\\n').filter(Boolean);
fs.appendFileSync(journal, command + '\\n');
const say = (text) => process.stdout.write(text + '\\n');
if (command === 'run') {
  if (lines.lastIndexOf('run') > lines.lastIndexOf('rm')) {
    process.stderr.write('docker: Error response from daemon: Conflict. The container name is already in use.\\n');
    process.exit(125);
  }
  const failures = JSON.parse(process.env.STAND_FAILURES);
  const failure = failures[lines.filter((line) => line === 'run').length];
  if (failure) {
    process.stderr.write(failure.stderr + '\\n');
    process.exit(failure.status);
  }
}
if (command === 'port') say('127.0.0.1:' + process.env.STAND_PORT);
if (command === 'inspect') say('true 0');
if (command === 'logs') say('logger=provisioning.dashboard level=info msg="finished to provision dashboards"');
`,
);
chmodSync(join(bin, 'docker'), 0o755);

function run(failures) {
  writeFileSync(journal, '');
  return new Promise((done, failed) => {
    const child = spawn(process.execPath, [check, repository], {
      env: {
        ...process.env,
        PATH: `${bin}${delimiter}${process.env.PATH}`,
        GRAFANA_IMAGE: 'grafana/grafana:stand',
        STAND_JOURNAL: journal,
        STAND_PORT: String(grafana.address().port),
        STAND_FAILURES: JSON.stringify(failures),
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    adoptChild(child);
    let output = '';
    child.stdout.on('data', (chunk) => { output += chunk; });
    child.stderr.on('data', (chunk) => { output += chunk; });
    child.on('error', failed);
    child.on('close', (status) => {
      const commands = readFileSync(journal, 'utf8').split('\n').filter(Boolean);
      done({
        status,
        output,
        runs: commands.filter((command) => command === 'run').length,
        left: commands.lastIndexOf('run') > commands.lastIndexOf('rm'),
      });
    });
  });
}

const inUse = {
  status: 125,
  stderr: 'docker: Error response from daemon: failed to set up container networking: driver failed programming '
    + 'external connectivity on endpoint x: failed to bind host port 127.0.0.1:32801/tcp: address already in use',
};
const allocated = {
  status: 125,
  stderr: 'docker: Error response from daemon: Bind for 127.0.0.1:32801 failed: port is already allocated.',
};
const CASES = [
  { name: 'a free port at once', failures: [], status: 0, runs: 1 },
  { name: 'a port taken once', failures: [inUse], status: 0, runs: 2 },
  { name: 'a port another container took', failures: [allocated, inUse], status: 0, runs: 3 },
  { name: 'a port taken every time', failures: [inUse, inUse, inUse], status: 1, runs: 3, says: inUse.stderr },
  {
    name: 'an image that does not exist',
    failures: [{ status: 125, stderr: 'docker: Error response from daemon: manifest unknown' }],
    status: 1,
    runs: 1,
    says: 'manifest unknown',
  },
  {
    name: 'a program in the container that says the same',
    failures: [{ status: 1, stderr: 'listen tcp :3000: bind: address already in use' }],
    status: 1,
    runs: 1,
    says: 'address already in use',
  },
];

let failed = 0;
for (const { name, failures, status, runs, says = '' } of CASES) {
  const result = await run(failures);
  const ok = result.status === status && result.runs === runs && !result.left && result.output.includes(says);
  if (!ok) failed += 1;
  console.log(
    ok
      ? `✅ ${name}`
      : `❌ ${name}: expected exit ${status} after ${runs} run(s) and no container left, got exit ${result.status} `
        + `after ${result.runs}${result.left ? ', and one left' : ''}\n${result.output}`,
  );
}
grafana.close();
process.exitCode = failed > 0 ? 1 : 0;
