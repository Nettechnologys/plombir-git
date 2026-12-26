#!/usr/bin/env node

// The CI runner that the compose files offer, commented out, gives its jobs
// nothing of the server.
//
// Why this exists: a job without an `image:` runs inside the runner's own
// container, as the runner's own user. The example mounted the server's data
// volume there and loaded the server's `.env`, so any pushed job could read
// the signing secret, the at-rest key, the database and every private
// repository (card_f6a0ba938d22). The block is a YAML comment, so nothing
// that reads the compose files ever saw it.
//
// So the block is uncommented the way an operator does it, the result is read
// by the YAML parser, and the service in it is held to this:
//
//   1. It shares no file, volume, variable or namespace with the server, and
//      does not get the Docker socket, which is the host and so the server too.
//   2. It can reach the server: they have a network in common, and the image's
//      health check, which asks the server's port, is off.
//
// That its command starts as written is `crates/rg-runner/tests/compose_example.rs`.

import { readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { scratchDir } from './lib/scratch-dir.mjs';
import { parseYamlFile, selectYamlParser } from './lib/yaml-parser.mjs';

const root = resolve(process.argv[2] ?? join(dirname(fileURLToPath(import.meta.url)), '..'));
const FILES = ['deploy/docker-compose.hostdir.yml', 'deploy/docker-compose.yml'];
const SERVER = 'plombir-git';
const RUNNER_VARIABLES = new Set(['PLOMBIR_GIT_RUNNER_ID', 'PLOMBIR_GIT_RUNNER_TOKEN']);
// What the example may take from the operator's `.env`: its identity, and what
// the image is built with.
const SUBSTITUTIONS = new Set([
  ...RUNNER_VARIABLES,
  'PLOMBIR_GIT_UID',
  'PLOMBIR_GIT_GID',
  'PLOMBIR_GIT_SOURCE_COMMIT',
]);
// Each of these hands the container something of another one, or of the host.
const SHARING_KEYS = [
  'env_file', 'volumes_from', 'extends', 'secrets', 'configs', 'devices',
  'privileged', 'pid', 'ipc', 'network_mode', 'cap_add',
];

const failures = [];

/** The document with the commented `runner` service made part of it. */
function withRunner(text) {
  const lines = text.split('\n');
  const first = lines.findIndex((line) => line === '  # runner:');
  if (first < 0) return null;
  let end = first;
  while (end < lines.length && lines[end].startsWith('  #')) end += 1;
  return lines
    .map((line, index) => (index >= first && index < end ? line.replace(/^ {2}# ?/, '  ') : line))
    .join('\n');
}

/** `{ source, target }` of one `volumes:` entry, short or long syntax. */
function mount(entry) {
  if (entry !== null && typeof entry === 'object') {
    return { source: entry.source === undefined ? null : String(entry.source), target: String(entry.target) };
  }
  const parts = String(entry).split(':');
  return parts.length === 1 ? { source: null, target: parts[0] } : { source: parts[0], target: parts[1] };
}

function names(value) {
  if (value === undefined || value === null) return [];
  return Array.isArray(value) ? value.map((item) => String(item).split('=')[0]) : Object.keys(value);
}

function networks(service) {
  const joined = names(service.networks);
  return joined.length > 0 ? joined : ['default'];
}

function checkRunner(file, server, runner) {
  const fail = (what) => failures.push(`${file}: the runner example ${what}`);

  for (const key of SHARING_KEYS) {
    if (runner[key] !== undefined) fail(`sets \`${key}\`: ${JSON.stringify(runner[key])}`);
  }
  for (const name of names(runner.environment)) {
    if (!RUNNER_VARIABLES.has(name)) fail(`hands its jobs the variable ${name}`);
  }
  for (const [, name] of JSON.stringify(runner).matchAll(/\$\{([A-Za-z_][A-Za-z0-9_]*)/g)) {
    if (!SUBSTITUTIONS.has(name)) fail(`takes ${name} from the server's .env`);
  }

  const ofServer = (server.volumes ?? []).map(mount);
  for (const { source, target } of (runner.volumes ?? []).map(mount)) {
    if (source !== null && ofServer.some((theirs) => theirs.source === source)) {
      fail(`mounts \`${source}\`, which is the server's`);
    }
    if (target === '/data' || target.startsWith('/data/')) fail(`mounts something at \`${target}\``);
    if (`${source} ${target}`.includes('docker.sock')) fail('mounts the Docker socket, which is root on the host');
  }

  const shared = networks(runner).filter((name) => networks(server).includes(name));
  if (shared.length === 0) fail(`is on no network of the server (${networks(server).join(', ')})`);
  if (runner.healthcheck?.disable !== true) {
    fail("keeps the image's health check, which asks for a server in the runner's own container");
  }
}

const { parser, missing } = selectYamlParser();
if (!parser) {
  console.error(`No YAML parser available (tried ${missing.join(', ')}); the compose files cannot be read.`);
  process.exit(1);
}

const scratch = scratchDir(join(tmpdir(), 'plombir-git-runner-example-'));
for (const file of FILES) {
  const text = withRunner(readFileSync(join(root, file), 'utf8'));
  if (text === null) {
    failures.push(`${file}: offers no commented \`runner\` service any more`);
    continue;
  }
  const uncommented = join(scratch, 'compose.yml');
  writeFileSync(uncommented, text);
  const parsed = parseYamlFile(parser, uncommented);
  if (!parsed.ok) {
    failures.push(`${file}: is not YAML once the runner is uncommented: ${parsed.diagnostic ?? parsed.kind}`);
    continue;
  }
  const { [SERVER]: server, runner } = parsed.document?.services ?? {};
  if (!server || !runner) {
    failures.push(`${file}: has no \`${SERVER}\` and \`runner\` services once the runner is uncommented`);
    continue;
  }
  checkRunner(file, server, runner);
}

if (failures.length > 0) {
  console.error('❌ deploy runner example contract failed:');
  for (const failure of failures) console.error(`  - ${failure}`);
  process.exit(1);
}
console.log(`✅ deploy runner example contract: ${FILES.length} examples share nothing with the server but a network`);
