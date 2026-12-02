#!/usr/bin/env node

// Inventory-driven browser authorization sweep against ONE already-running
// ephemeral stand. The shell wrapper owns the stand; this process owns two
// accounts, Chrome, the scenario registry and the persona matrix.

import { dirname, resolve } from 'node:path';
import { createHash, createHmac } from 'node:crypto';
import { readFileSync, renameSync, writeFileSync } from 'node:fs';
import { connect, createServer } from 'node:net';
import { fileURLToPath } from 'node:url';

import { openChromeTab, launchChromeCdp } from './lib/chrome-cdp.mjs';
import { createPageReadinessWaiters, waitForValue } from './lib/browser-smoke-timing.mjs';
import { UI_ACCESS_SWEEP_SCENARIOS } from './lib/ui-access-sweep-scenarios.mjs';
import {
  REQUIRED_PERSONAS,
  assertPersonaResults,
  loadUiAccessSweepSpec,
  ratchetFailure,
  routeOwnsPath,
  validateUiAccessSweep,
} from './lib/ui-access-sweep.mjs';
import { buildInventory } from './ui-inventory.mjs';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const UI_WAIT_MS = positiveMilliseconds('UI_ACCESS_SWEEP_WAIT_MS', 20_000);
const CDP_COMMAND_MS = positiveMilliseconds('UI_ACCESS_SWEEP_CDP_COMMAND_MS', 10_000);
const CHROME_STARTUP_MS = positiveMilliseconds('UI_ACCESS_SWEEP_CHROME_STARTUP_MS', 20_000);
const CHROME = process.env.CHROME || '/usr/bin/google-chrome';

const USER = {
  owner: { username: 'sweep-owner', email: 'sweep-owner@example.com', repository: 'owner-private' },
  outsider: { username: 'sweep-outsider', email: 'sweep-outsider@example.com', repository: 'outsider-private' },
};
const PASSWORD = 'Qz7$wRtm';
const ADMIN_FIXTURE = Object.freeze({
  targetUsername: 'sweep-target',
  targetEmail: 'sweep-target@example.com',
  resourceUsername: 'sweep-resource-user',
  resourceEmail: 'sweep-resource-user@example.com',
  forkSourceRepository: 'sweep-fork-source',
  targetOrg: 'sweep-org-target',
  managedOrg: 'sweep-managed-org',
  settingsRepository: 'settings-private',
  branchName: 'seeded-main',
  secretName: 'SWEEP_DELETE',
  deployKeyTitle: 'Seeded browser sweep key',
  lfsPayload: 'seeded browser sweep LFS object',
  deployKey: 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA seeded-sweep',
  browserDeployKey: 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA browser-sweep',
  pushMirrorUrl: 'https://seeded-sweep.example.invalid/mirror.git',
  browserPushMirrorUrl: 'https://browser-sweep.example.invalid/mirror.git',
  browserPullMirrorUrl: 'https://browser-sweep.example.invalid/pull.git',
  environmentName: 'seeded-environment',
  tagPattern: 'seeded-*',
  webhookUrl: 'https://seeded-sweep.example.invalid/hook',
  browserWebhookUrl: 'https://browser-sweep.example.invalid/hook',
  teamName: 'seeded-team',
  runnerName: 'sweep-admin-runner',
  ssoName: 'Sweep LDAP',
  ssoSlug: 'sweep-ldap',
});

function positiveMilliseconds(name, fallback) {
  const raw = process.env[name];
  if (raw === undefined || raw === '') return fallback;
  const value = Number(raw);
  if (!Number.isInteger(value) || value <= 0) throw new Error(`${name} must be a positive integer`);
  return value;
}

function requiredLoopbackUrl(name) {
  const value = String(process.env[name] || '').replace(/\/$/, '');
  if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(value)) {
    throw new Error(`${name} must be a loopback ephemeral URL, got ${JSON.stringify(process.env[name] || '')}`);
  }
  return value;
}

function berLength(length) {
  if (length < 0x80) return Buffer.from([length]);
  if (length < 0x100) return Buffer.from([0x81, length]);
  return Buffer.from([0x82, length >> 8, length & 0xff]);
}

function ldapTlv(tag, content) {
  return Buffer.concat([Buffer.from([tag]), berLength(content.length), content]);
}

function ldapInteger(value) {
  const bytes = [];
  for (let current = value; current > 0; current >>>= 8) bytes.unshift(current & 0xff);
  if (bytes.length === 0) bytes.push(0);
  if (bytes[0] & 0x80) bytes.unshift(0);
  return ldapTlv(0x02, Buffer.from(bytes));
}

function ldapBindSuccess(messageId) {
  const result = Buffer.concat([
    ldapTlv(0x0a, Buffer.from([0])),
    ldapTlv(0x04, Buffer.alloc(0)),
    ldapTlv(0x04, Buffer.alloc(0)),
  ]);
  return ldapTlv(0x30, Buffer.concat([ldapInteger(messageId), ldapTlv(0x61, result)]));
}

function readBerLength(buffer, offset) {
  const first = buffer[offset];
  if (first === undefined) throw new Error('truncated BER length');
  if ((first & 0x80) === 0) return { length: first, next: offset + 1 };
  const width = first & 0x7f;
  if (width === 0 || width > 4 || offset + width >= buffer.length) {
    throw new Error('invalid BER length');
  }
  let length = 0;
  for (let index = 0; index < width; index += 1) {
    length = (length << 8) | buffer[offset + 1 + index];
  }
  return { length, next: offset + 1 + width };
}

function ldapFrameLength(buffer) {
  if (buffer.length < 2) return null;
  if (buffer[0] !== 0x30) throw new Error('LDAP fixture expected a BER sequence');
  const first = buffer[1];
  if ((first & 0x80) === 0) return 2 + first;
  const width = first & 0x7f;
  if (width === 0 || width > 4) throw new Error('LDAP fixture received an invalid BER length');
  if (buffer.length < 2 + width) return null;
  let length = 0;
  for (let index = 0; index < width; index += 1) length = (length << 8) | buffer[2 + index];
  const total = 2 + width + length;
  if (total > 64 * 1024) throw new Error('LDAP fixture rejected an oversized request');
  return total;
}

function parseLdapRequest(frame) {
  let offset = readBerLength(frame, 1).next;
  if (frame[offset] !== 0x02) throw new Error('LDAP fixture received no message id');
  const messageIdLength = readBerLength(frame, offset + 1);
  offset = messageIdLength.next;
  let messageId = 0;
  for (let index = 0; index < messageIdLength.length; index += 1) {
    messageId = (messageId << 8) | frame[offset + index];
  }
  offset += messageIdLength.length;
  return { messageId, operation: frame[offset] };
}

async function startLdapFixture(port = 0) {
  const sockets = new Set();
  const server = createServer((socket) => {
    sockets.add(socket);
    let pending = Buffer.alloc(0);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => {});
    socket.on('data', (chunk) => {
      try {
        pending = Buffer.concat([pending, chunk]);
        for (;;) {
          const total = ldapFrameLength(pending);
          if (total === null || pending.length < total) return;
          const request = parseLdapRequest(pending.subarray(0, total));
          pending = pending.subarray(total);
          if (request.operation === 0x60) socket.write(ldapBindSuccess(request.messageId));
          else if (request.operation === 0x42) socket.end();
          else throw new Error(`LDAP fixture does not implement operation 0x${request.operation.toString(16)}`);
        }
      } catch {
        socket.destroy();
      }
    });
  });
  await new Promise((accept, reject) => {
    const failed = (error) => reject(error);
    server.once('error', failed);
    server.listen(port, '127.0.0.1', () => {
      server.off('error', failed);
      accept();
    });
  });
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('LDAP fixture has no TCP address');
  return {
    port: address.port,
    close: async () => {
      for (const socket of sockets) socket.destroy();
      await new Promise((accept, reject) => server.close((error) => (error ? reject(error) : accept())));
    },
  };
}

/**
 * The stand's public address (card_c0dbf246d601). An agent run starts only on
 * an instance with `[server] external_url`, and the config has to name it
 * before the server picks its port. So this listener takes a port of its own
 * — and keeps it: nothing is bound, released and bound again — and the config
 * names it. Each connection is relayed to the server whose address the sweep
 * writes into `targetFile` once the stand is up; one that arrives earlier is
 * closed. The address has to answer, because LFS builds its action URLs from
 * it.
 */
async function startPublicAddressFixture(targetFile) {
  const sockets = new Set();
  const track = (socket) => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
  };
  const server = createServer((client) => {
    track(client);
    let port = null;
    try {
      const target = readFileSync(targetFile, 'utf8').trim();
      const match = /^127\.0\.0\.1:(\d+)$/.exec(target);
      if (match) port = Number(match[1]);
    } catch {}
    if (port === null) {
      client.destroy();
      return;
    }
    const upstream = connect(port, '127.0.0.1');
    track(upstream);
    client.on('error', () => upstream.destroy());
    upstream.on('error', () => client.destroy());
    client.pipe(upstream);
    upstream.pipe(client);
  });
  await new Promise((accept, reject) => {
    const failed = (error) => reject(error);
    server.once('error', failed);
    server.listen(0, '127.0.0.1', () => {
      server.off('error', failed);
      accept();
    });
  });
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('public address fixture has no TCP address');
  return {
    port: address.port,
    close: async () => {
      for (const socket of sockets) socket.destroy();
      await new Promise((accept, reject) => server.close((error) => (error ? reject(error) : accept())));
    },
  };
}

/** Tell the public address fixture where the stand's server listens. */
function publishPublicTarget(backendUrl) {
  const targetFile = process.env.UI_ACCESS_SWEEP_PUBLIC_TARGET;
  if (!targetFile) throw new Error('UI_ACCESS_SWEEP_PUBLIC_TARGET must name the public address fixture\'s target file');
  const staged = `${targetFile}.staged`;
  writeFileSync(staged, `${new URL(backendUrl).host}\n`, { mode: 0o600 });
  renameSync(staged, targetFile);
}

async function runLdapFixtureProcess() {
  const targetFile = process.env.UI_ACCESS_SWEEP_PUBLIC_TARGET;
  if (!targetFile) throw new Error('UI_ACCESS_SWEEP_PUBLIC_TARGET must name the target file');
  const directory = await startLdapFixture();
  const publicAddress = await startPublicAddressFixture(targetFile);
  // Line 1 the LDAP port, line 2 the public address's.
  process.stdout.write(`${directory.port}\n${publicAddress.port}\n`);
  await new Promise((accept) => {
    process.once('SIGINT', accept);
    process.once('SIGTERM', accept);
  });
  await publicAddress.close();
  await directory.close();
}

function directInvocation() {
  return process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
}

async function jsonRequest(url, options = {}) {
  const response = await fetch(url, options);
  const text = await response.text();
  let body = null;
  try { body = text ? JSON.parse(text) : null; } catch {}
  if (!response.ok) {
    throw new Error(`${options.method || 'GET'} ${new URL(url).pathname} returned ${response.status}: ${text.slice(0, 240)}`);
  }
  return body;
}

// The authenticator's side of a TOTP enrolment (RFC 6238 over RFC 4226, SHA-1,
// six digits, 30-second steps — what `POST /users/mfa/setup` hands out). The
// seed needs one real code: enabling MFA on the target account is what makes
// the admin page offer "Reset MFA" for it.
function totpCode(base32Secret, now = Date.now()) {
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
  const bytes = [];
  let bits = 0;
  let value = 0;
  for (const char of base32Secret.replace(/=+$/u, '').toUpperCase()) {
    const index = alphabet.indexOf(char);
    if (index < 0) throw new Error(`MFA setup secret is not base32: ${JSON.stringify(char)}`);
    value = (value << 5) | index;
    bits += 5;
    if (bits >= 8) {
      bytes.push((value >>> (bits - 8)) & 0xff);
      bits -= 8;
    }
  }
  const counter = Buffer.alloc(8);
  counter.writeBigUInt64BE(BigInt(Math.floor(now / 1000 / 30)));
  const digest = createHmac('sha1', Buffer.from(bytes)).update(counter).digest();
  const offset = digest[digest.length - 1] & 0x0f;
  const binary =
    ((digest[offset] & 0x7f) << 24)
    | (digest[offset + 1] << 16)
    | (digest[offset + 2] << 8)
    | digest[offset + 3];
  return String(binary % 1_000_000).padStart(6, '0');
}

async function registerPersonas(backendUrl) {
  const tokens = {};
  // The stand has no account yet (`--no-founder`), so the first registration
  // becomes the administrator and needs the one-time setup token the server
  // wrote into the stand's data directory; `ephemeral-stand.sh` exports it.
  // Once the owner exists the server ignores the header.
  const setupToken = String(process.env.STAND_SETUP_TOKEN || '');
  if (!setupToken) throw new Error('STAND_SETUP_TOKEN is empty: the stand has no setup token for its first account');
  for (const persona of REQUIRED_PERSONAS) {
    const account = USER[persona];
    const body = await jsonRequest(`${backendUrl}/api/v1/users/register`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-setup-token': setupToken },
      body: JSON.stringify({ username: account.username, email: account.email, password: PASSWORD }),
    });
    if (!body?.token) throw new Error(`registration returned no token for ${persona}`);
    tokens[persona] = body.token;
  }

  for (const persona of REQUIRED_PERSONAS) {
    const profile = await jsonRequest(`${backendUrl}/api/v1/users/me`, {
      headers: { authorization: `Bearer ${tokens[persona]}` },
    });
    const expectedAdmin = persona === 'owner';
    if (profile?.username !== USER[persona].username || profile?.is_admin !== expectedAdmin) {
      throw new Error(
        `${persona} fixture has username=${JSON.stringify(profile?.username)} is_admin=${JSON.stringify(profile?.is_admin)}; `
          + `expected ${USER[persona].username} / ${expectedAdmin}`,
      );
    }
  }
  return tokens;
}

async function seedFixtures(backendUrl, tokens) {
  const ownerJson = (path, options = {}) => jsonRequest(`${backendUrl}/api/v1${path}`, {
    method: options.method || 'GET',
    headers: {
      authorization: `Bearer ${tokens.owner}`,
      ...(options.json === undefined ? {} : { 'content-type': 'application/json' }),
    },
    ...(options.json === undefined ? {} : { body: JSON.stringify(options.json) }),
  });

  const target = await jsonRequest(`${backendUrl}/api/v1/users/register`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      username: ADMIN_FIXTURE.targetUsername,
      email: ADMIN_FIXTURE.targetEmail,
      password: PASSWORD,
    }),
  });
  if (!target?.token) throw new Error('target-user registration returned no token');
  const targetProfile = await jsonRequest(`${backendUrl}/api/v1/users/me`, {
    headers: { authorization: `Bearer ${target.token}` },
  });
  if (!Number.isInteger(targetProfile?.id)) throw new Error('target-user profile returned no numeric id');

  // The target stands on a second factor, so `/admin/users` offers "Reset MFA"
  // for it (`admin-users-reset-mfa`). Enrolled through the real endpoints with
  // the registration session: a PAT could not, and since decision #5
  // the enable step wants the account password as well as a code.
  const mfaSetup = await jsonRequest(`${backendUrl}/api/v1/users/mfa/setup`, {
    method: 'POST',
    headers: { authorization: `Bearer ${target.token}` },
  });
  if (typeof mfaSetup?.secret !== 'string' || mfaSetup.secret === '') {
    throw new Error('target-user MFA setup returned no secret');
  }
  const mfaEnabled = await jsonRequest(`${backendUrl}/api/v1/users/mfa/enable`, {
    method: 'POST',
    headers: { authorization: `Bearer ${target.token}`, 'content-type': 'application/json' },
    body: JSON.stringify({ code: totpCode(mfaSetup.secret), password: PASSWORD }),
  });
  if (mfaEnabled?.enabled !== true) throw new Error('target-user MFA enable did not report enabled');

  const resourceUser = await jsonRequest(`${backendUrl}/api/v1/users/register`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      username: ADMIN_FIXTURE.resourceUsername,
      email: ADMIN_FIXTURE.resourceEmail,
      password: PASSWORD,
    }),
  });
  if (!resourceUser?.token) throw new Error('resource-user registration returned no token');
  const resourceProfile = await jsonRequest(`${backendUrl}/api/v1/users/me`, {
    headers: { authorization: `Bearer ${resourceUser.token}` },
  });
  if (!Number.isInteger(resourceProfile?.id)) throw new Error('resource-user profile returned no numeric id');
  await jsonRequest(`${backendUrl}/api/v1/repos`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${resourceUser.token}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({
      name: ADMIN_FIXTURE.forkSourceRepository,
      is_private: true,
      auto_init: true,
    }),
  });
  await jsonRequest(
    `${backendUrl}/api/v1/repos/${ADMIN_FIXTURE.resourceUsername}/${ADMIN_FIXTURE.forkSourceRepository}/collaborators`,
    {
      method: 'POST',
      headers: {
        authorization: `Bearer ${resourceUser.token}`,
        'content-type': 'application/json',
      },
      body: JSON.stringify({ username: USER.owner.username, permission: 'read' }),
    },
  );

  const failedLogin = await fetch(`${backendUrl}/api/v1/users/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ login: ADMIN_FIXTURE.targetUsername, password: `${PASSWORD}-wrong` }),
  });
  if (failedLogin.status !== 401) {
    throw new Error(`target-user failed-login fixture returned ${failedLogin.status}, expected 401`);
  }

  await jsonRequest(`${backendUrl}/api/v1/orgs`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${tokens.owner}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({
      name: ADMIN_FIXTURE.targetOrg,
      display_name: 'Browser Sweep Organization',
      visibility: 'private',
    }),
  });

  await ownerJson('/orgs', {
    method: 'POST',
    json: {
      name: ADMIN_FIXTURE.managedOrg,
      display_name: 'Managed Browser Sweep Organization',
      visibility: 'private',
    },
  });
  await ownerJson('/repos', {
    method: 'POST',
    json: { name: ADMIN_FIXTURE.settingsRepository, is_private: true },
  });

  const repoPath = `/repos/${USER.owner.username}/${ADMIN_FIXTURE.settingsRepository}`;
  const branchRule = await ownerJson(`${repoPath}/branches/protection`, {
    method: 'POST',
    json: {
      branch_name: ADMIN_FIXTURE.branchName,
      require_pr: true,
      require_approval: true,
      required_approvals: 1,
      require_status_check: false,
      required_status_checks: [],
      allow_force_push: false,
      require_signed_commits: false,
      allowed_push_users: [],
    },
  });
  await ownerJson(`${repoPath}/actions/secrets/${ADMIN_FIXTURE.secretName}`, {
    method: 'PUT',
    json: { value: 'seeded-browser-secret' },
  });
  const collaborator = await ownerJson(`${repoPath}/collaborators`, {
    method: 'POST',
    json: { username: ADMIN_FIXTURE.resourceUsername, permission: 'read' },
  });
  const deployKey = await ownerJson(`${repoPath}/keys`, {
    method: 'POST',
    json: {
      title: ADMIN_FIXTURE.deployKeyTitle,
      public_key: ADMIN_FIXTURE.deployKey,
      read_only: true,
    },
  });
  // A push mirror to an address that never resolves: the owner's controls act
  // on a real row, and the background pass that tries it only records a
  // failure on that row.
  const pushMirror = await ownerJson(`${repoPath}/push_mirrors`, {
    method: 'POST',
    json: { url: ADMIN_FIXTURE.pushMirrorUrl, sync_on_commit: false, sync_interval_seconds: 0 },
  });
  // One LFS object in the settings repository, uploaded the way `git lfs push`
  // does, so the LFS storage page has a row whose Remove control the owner can
  // drive. It is minutes old, so the server keeps it and says why.
  const lfsOid = createHash('sha256').update(ADMIN_FIXTURE.lfsPayload).digest('hex');
  const lfsBatch = await ownerJson(`${repoPath}/lfs/objects/batch`, {
    method: 'POST',
    json: {
      operation: 'upload',
      objects: [{ oid: lfsOid, size: Buffer.byteLength(ADMIN_FIXTURE.lfsPayload) }],
      transfers: ['basic'],
    },
  });
  const lfsUpload = lfsBatch?.objects?.[0]?.actions?.upload;
  if (!lfsUpload?.href) throw new Error('LFS fixture batch returned no upload action');
  const lfsStored = await fetch(lfsUpload.href, {
    method: 'PUT',
    headers: lfsUpload.header || {},
    body: ADMIN_FIXTURE.lfsPayload,
  });
  if (!lfsStored.ok) throw new Error(`LFS fixture upload returned ${lfsStored.status}`);
  const environment = await ownerJson(`${repoPath}/actions/environments`, {
    method: 'POST',
    json: {
      name: ADMIN_FIXTURE.environmentName,
      protected: true,
      required_approvals: 1,
      allowed_approvers: [],
    },
  });
  const tagRule = await ownerJson(`${repoPath}/tags/protection`, {
    method: 'POST',
    json: { pattern: ADMIN_FIXTURE.tagPattern, allowed_users: [] },
  });
  const webhook = await ownerJson(`${repoPath}/hooks`, {
    method: 'POST',
    json: {
      url: ADMIN_FIXTURE.webhookUrl,
      content_type: 'json',
      active: true,
      events: ['issue.opened'],
    },
  });
  const orgHookPath = `/orgs/${ADMIN_FIXTURE.managedOrg}/hooks`;
  const orgWebhook = await ownerJson(orgHookPath, {
    method: 'POST',
    json: {
      url: ADMIN_FIXTURE.webhookUrl,
      content_type: 'json',
      active: true,
      events: ['issue.opened'],
    },
  });
  const systemWebhook = await ownerJson('/admin/hooks', {
    method: 'POST',
    json: {
      url: ADMIN_FIXTURE.webhookUrl,
      content_type: 'json',
      active: true,
      events: ['issue.opened'],
    },
  });
  await ownerJson('/repos', {
    method: 'POST',
    json: { name: 'hook-source', org: ADMIN_FIXTURE.managedOrg, is_private: true },
  });
  await ownerJson(`/repos/${ADMIN_FIXTURE.managedOrg}/hook-source/issues`, {
    method: 'POST',
    json: { title: 'Seed scoped webhook deliveries', body: 'Browser sweep fixture', labels: [] },
  });
  await ownerJson(`${repoPath}/issues`, {
    method: 'POST',
    json: { title: 'Seed a webhook delivery', body: 'Browser sweep fixture', labels: [] },
  });

  const delivery = await waitForValue({
    read: async () => {
      const deliveries = await ownerJson(`${repoPath}/hooks/${webhook.id}/deliveries`);
      return deliveries[0] || null;
    },
    accept: (value) => Number.isInteger(value?.id),
    description: 'webhook fixture delivery id',
    timeoutMs: UI_WAIT_MS,
  });
  async function scopedDelivery(path, hookId, description) {
    return waitForValue({
      read: async () => {
        const deliveries = await ownerJson(`${path}/${hookId}/deliveries`);
        return deliveries[0] || null;
      },
      accept: (value) => Number.isInteger(value?.id),
      description,
      timeoutMs: UI_WAIT_MS,
    });
  }
  const orgDelivery = await scopedDelivery(orgHookPath, orgWebhook.id, 'organization webhook fixture delivery id');
  const systemDelivery = await scopedDelivery('/admin/hooks', systemWebhook.id, 'instance webhook fixture delivery id');

  const orgMember = await ownerJson(`/orgs/${ADMIN_FIXTURE.managedOrg}/members`, {
    method: 'POST',
    json: { username: ADMIN_FIXTURE.resourceUsername, role: 'member' },
  });
  const team = await ownerJson(`/orgs/${ADMIN_FIXTURE.managedOrg}/teams`, {
    method: 'POST',
    json: { name: ADMIN_FIXTURE.teamName, permission: 'read' },
  });
  const teamMember = await ownerJson(`/orgs/${ADMIN_FIXTURE.managedOrg}/teams/${team.id}/members`, {
    method: 'POST',
    json: { username: ADMIN_FIXTURE.resourceUsername, role: 'member' },
  });

  // Each persona's own bot, whose page of runs `settings-agent-runs` opens
  // (card_f07e83bd6bf4): a bot's runs are its owner's to read, so each persona
  // reads its own.
  for (const persona of ['owner', 'outsider']) {
    await jsonRequest(`${backendUrl}/api/v1/users/bots`, {
      method: 'POST',
      headers: { authorization: `Bearer ${tokens[persona]}`, 'content-type': 'application/json' },
      body: JSON.stringify({ username: `${USER[persona].username}-agent` }),
    });
  }

  const audit = await jsonRequest(`${backendUrl}/api/v1/admin/audit/logs?page=1&per_page=20`, {
    headers: { authorization: `Bearer ${tokens.owner}` },
  });
  const auditLogId = audit?.logs?.[0]?.id;
  if (!Number.isInteger(auditLogId)) throw new Error('admin fixture setup produced no audit log id');

  return {
    ...ADMIN_FIXTURE,
    targetUserId: targetProfile.id,
    resourceUserId: resourceProfile.id,
    branchRuleId: branchRule.id,
    collaboratorId: collaborator.id,
    collaboratorUserId: collaborator.user_id,
    deployKeyId: deployKey.id,
    pushMirrorId: pushMirror.id,
    lfsObjectOid: lfsOid,
    environmentId: environment.id,
    tagRuleId: tagRule.id,
    webhookId: webhook.id,
    webhookDeliveryId: delivery.id,
    orgWebhookId: orgWebhook.id,
    orgWebhookDeliveryId: orgDelivery.id,
    systemWebhookId: systemWebhook.id,
    systemWebhookDeliveryId: systemDelivery.id,
    orgMemberId: orgMember.id,
    teamId: team.id,
    teamMemberId: teamMember.id,
    auditLogId,
    runnerRepository: `${USER.owner.username}/${ADMIN_FIXTURE.settingsRepository}`,
    runnerId: null,
    ssoProviderId: null,
  };
}

async function evaluate(tab, expression) {
  const result = await tab.send('Runtime.evaluate', {
    expression,
    returnByValue: true,
    awaitPromise: true,
  });
  if (result?.exceptionDetails) {
    throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text || 'browser evaluation failed');
  }
  return result?.result?.value;
}

async function waitFor(tab, description, expression) {
  return waitForValue({
    read: () => evaluate(tab, expression),
    accept: Boolean,
    description,
    timeoutMs: UI_WAIT_MS,
  });
}

function responseMatches(coverage, response, routeUrls) {
  let path;
  try { path = new URL(response.url).pathname; } catch { return false; }
  return response.method === coverage.method && routeOwnsPath(coverage.routeUrl, path, routeUrls);
}

async function openPersonaTab({ browser, frontendUrl, token }) {
  const requests = new Map();
  const requestedUrls = [];
  const responses = [];
  const problems = [];
  const httpFailures = [];
  const pageLoads = createPageReadinessWaiters({
    timeoutMs: UI_WAIT_MS,
    readyEvent: 'networkAlmostIdle',
  });
  const tab = await openChromeTab({
    cdpRoot: browser.cdpRoot,
    commandTimeoutMs: CDP_COMMAND_MS,
    lifecycleEvents: true,
    onEvent: (payload) => {
      if (payload.method === 'Page.lifecycleEvent') {
        pageLoads.observe(payload.params);
      } else if (payload.method === 'Network.requestWillBeSent') {
        requests.set(payload.params.requestId, payload.params.request.method);
        requestedUrls.push(payload.params.request.url);
      } else if (payload.method === 'Network.responseReceived') {
        const response = payload.params.response;
        responses.push({
          method: requests.get(payload.params.requestId) || 'GET',
          url: response.url,
          status: Number(response.status),
        });
        if (Number(response.status) >= 500 && /\/api\//.test(response.url)) {
          httpFailures.push({
            method: requests.get(payload.params.requestId) || 'GET',
            url: response.url,
            status: Number(response.status),
          });
        }
      } else if (payload.method === 'Runtime.exceptionThrown') {
        const details = payload.params?.exceptionDetails;
        const message = details?.exception?.description || details?.text || 'runtime exception';
        problems.push(`browser exception: ${message.split('\n')[0]}`);
      } else if (payload.method === 'Log.entryAdded' && payload.params?.entry?.level === 'error') {
        const message = payload.params.entry.text || 'console error';
        // Network.responseReceived is the status authority and every API 5xx
        // is rejected below. Chromium logs the same response a second time as
        // "Failed to load resource", which adds no independent evidence.
        if (!/Failed to load resource|server responded with a status/i.test(message)) {
          problems.push(`console error: ${message.split('\n')[0]}`);
        }
      }
    },
  });

  // Scenario selectors use English labels; do not inherit the host browser's
  // language (macOS Chrome can ignore --lang for navigator.language).
  await tab.send('Page.addScriptToEvaluateOnNewDocument', {
    source: `if (location.origin === ${JSON.stringify(frontendUrl)}) localStorage.setItem('locale', 'en');`,
  });
  await tab.send('Network.clearBrowserCookies');
  const cookie = await tab.send('Network.setCookie', {
    name: 'plombir_git_token',
    value: token,
    url: frontendUrl,
    path: '/',
    httpOnly: true,
    sameSite: 'Strict',
  });
  if (!cookie.success) throw new Error('Chrome refused the persona auth cookie');
  return { ...tab, responses, problems, httpFailures, pageLoads, requestedUrls };
}

function browserContext({ tab, frontendUrl, persona, fixture }) {
  const username = USER[persona].username;
  const ensureFrontendOrigin = async () => {
    const origin = await evaluate(tab, 'window.location.origin');
    if (origin !== frontendUrl) {
      await tab.send('Page.navigate', { url: `${frontendUrl}/dashboard` });
      await waitFor(tab, 'dashboard document for browser request', 'document.readyState !== "loading"');
    }
  };
  const request = async (path, options = {}) => {
    await ensureFrontendOrigin();
    const init = {
      method: options.method || 'GET',
      credentials: 'include',
      headers: { ...(options.headers || {}) },
    };
    if (options.json !== undefined) {
      init.headers['content-type'] = 'application/json';
      init.body = JSON.stringify(options.json);
    } else if (options.body !== undefined) {
      init.body = options.body;
    }
    return evaluate(tab, `(async () => {
      const response = await fetch(${JSON.stringify(path)}, ${JSON.stringify(init)});
      return { status: response.status, url: response.url, text: await response.text() };
    })()`);
  };
  return {
    persona,
    username,
    fixture,
    ownerUsername: USER.owner.username,
    ownerRepository: USER.owner.repository,
    repositoryFor: (which) => USER[which].repository,
    assertRepositoryConcealed: async () => {
      await waitFor(tab, 'full repository 404',
        'document.querySelector(".error-page .status")?.textContent.trim() === "404"');
      const leaked = await evaluate(tab, `Boolean(
        document.querySelector('.repo-header, .repo-tabs, .repo-actions, .clone-dropdown')
        || document.body.textContent.includes(${JSON.stringify(USER.owner.repository)})
        || document.title.includes(${JSON.stringify(USER.owner.repository)})
      )`);
      if (leaked) throw new Error('a concealed repository exposed its name or controls');
      const repoPath = `/api/v1/repos/${USER.owner.username}/${USER.owner.repository}`;
      const gateResponses = tab.responses.filter((response) =>
        response.method === 'GET' && new URL(response.url).pathname === repoPath);
      if (gateResponses.length === 0 || gateResponses.some((response) => response.status !== 404)) {
        throw new Error('the concealed repository layout did not receive an API 404');
      }
      const prefix = `${repoPath}/`;
      if (tab.requestedUrls.some((url) => new URL(url).pathname.startsWith(prefix))) {
        throw new Error('a concealed repository mounted a child and sent its API request');
      }
    },
    navigate: async (path) => {
      const result = await tab.send('Page.navigate', { url: `${frontendUrl}${path}` });
      const readiness = tab.pageLoads.wait(`document for ${path}`);
      readiness.followNavigation(result);
      await readiness.promise;
      await waitFor(
        tab,
        `path ${path}`,
        `(window.location.pathname + window.location.search) === ${JSON.stringify(path)} && window.location.pathname`,
      );
    },
    waitForPath: (path) => waitFor(
      tab,
      `path ${path}`,
      `window.location.pathname === ${JSON.stringify(path)} && window.location.pathname`,
    ),
    waitForSelector: (selector) => waitFor(
      tab,
      `selector ${selector}`,
      `Boolean(document.querySelector(${JSON.stringify(selector)}))`,
    ),
    waitForText: (selector, expectedText) => waitFor(
      tab,
      `${selector} text ${expectedText}`,
      `[...document.querySelectorAll(${JSON.stringify(selector)})]
        .some((element) => element.textContent.includes(${JSON.stringify(expectedText)}))`,
    ),
    waitForTextAbsent: (selector, unexpectedText) => waitFor(
      tab,
      `${selector} without text ${unexpectedText}`,
      `![...document.querySelectorAll(${JSON.stringify(selector)})]
        .some((element) => element.textContent.includes(${JSON.stringify(unexpectedText)}))`,
    ),
    waitForEnabled: (selector, index = 0) => waitFor(
      tab,
      `enabled ${selector}[${index}]`,
      `(() => {
        const element = document.querySelectorAll(${JSON.stringify(selector)})[${index}];
        return Boolean(element && !element.disabled);
      })()`,
    ),
    fill: async (selector, value, index = 0) => {
      await waitFor(tab, `${selector}[${index}]`, `(() => {
        const element = document.querySelectorAll(${JSON.stringify(selector)})[${index}];
        if (!element || element.disabled) return false;
        const prototype = element instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
        Object.getOwnPropertyDescriptor(prototype, 'value').set.call(element, ${JSON.stringify(value)});
        element.dispatchEvent(new Event('input', { bubbles: true }));
        element.dispatchEvent(new Event('change', { bubbles: true }));
        return element.value === ${JSON.stringify(value)};
      })()`);
    },
    setChecked: async (selector, checked, index = 0) => {
      await waitFor(tab, `${selector}[${index}] checked=${checked}`, `(() => {
        const element = document.querySelectorAll(${JSON.stringify(selector)})[${index}];
        if (!element || element.disabled) return false;
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'checked').set.call(element, ${checked});
        element.dispatchEvent(new Event('input', { bubbles: true }));
        element.dispatchEvent(new Event('change', { bubbles: true }));
        return element.checked === ${checked};
      })()`);
    },
    setCheckedWithin: async (containerSelector, containingText, targetSelector, checked, index = 0) => {
      const expression = `(() => {
        const container = [...document.querySelectorAll(${JSON.stringify(containerSelector)})]
          .find((element) => element.textContent.includes(${JSON.stringify(containingText)}));
        const element = container?.querySelectorAll(${JSON.stringify(targetSelector)})[${index}];
        return Boolean(element && !element.disabled);
      })()`;
      await waitFor(tab, `${targetSelector}[${index}] inside ${containingText} checked=${checked}`, expression);
      const changed = await evaluate(tab, `(() => {
        const container = [...document.querySelectorAll(${JSON.stringify(containerSelector)})]
          .find((element) => element.textContent.includes(${JSON.stringify(containingText)}));
        const element = container?.querySelectorAll(${JSON.stringify(targetSelector)})[${index}];
        if (!(element instanceof HTMLInputElement) || element.disabled) return false;
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'checked').set.call(element, ${checked});
        element.dispatchEvent(new Event('input', { bubbles: true }));
        element.dispatchEvent(new Event('change', { bubbles: true }));
        return element.checked === ${checked};
      })()`);
      if (!changed) throw new Error(`could not set ${targetSelector}[${index}] inside ${containingText}`);
    },
    select: async (selector, value, index = 0) => {
      await waitFor(tab, `${selector}[${index}] value=${value}`, `(() => {
        const element = document.querySelectorAll(${JSON.stringify(selector)})[${index}];
        if (!(element instanceof HTMLSelectElement) || element.disabled) return false;
        element.value = ${JSON.stringify(value)};
        element.dispatchEvent(new Event('input', { bubbles: true }));
        element.dispatchEvent(new Event('change', { bubbles: true }));
        return element.value === ${JSON.stringify(value)};
      })()`);
    },
    selectWithin: async (containerSelector, containingText, targetSelector, value, index = 0) => {
      const expression = `(() => {
        const container = [...document.querySelectorAll(${JSON.stringify(containerSelector)})]
          .find((element) => element.textContent.includes(${JSON.stringify(containingText)}));
        const element = container?.querySelectorAll(${JSON.stringify(targetSelector)})[${index}];
        return Boolean(element instanceof HTMLSelectElement && !element.disabled);
      })()`;
      await waitFor(tab, `${targetSelector}[${index}] inside ${containingText} value=${value}`, expression);
      const selected = await evaluate(tab, `(() => {
        const container = [...document.querySelectorAll(${JSON.stringify(containerSelector)})]
          .find((element) => element.textContent.includes(${JSON.stringify(containingText)}));
        const element = container?.querySelectorAll(${JSON.stringify(targetSelector)})[${index}];
        if (!(element instanceof HTMLSelectElement) || element.disabled) return false;
        element.value = ${JSON.stringify(String(value))};
        element.dispatchEvent(new Event('input', { bubbles: true }));
        element.dispatchEvent(new Event('change', { bubbles: true }));
        return element.value === ${JSON.stringify(String(value))};
      })()`);
      if (!selected) {
        throw new Error(`could not select ${value} in ${targetSelector}[${index}] inside ${containingText}`);
      }
    },
    click: async (selector, index = 0) => {
      await waitFor(tab, `click enabled ${selector}[${index}]`, `(() => {
        const element = document.querySelectorAll(${JSON.stringify(selector)})[${index}];
        if (!element || element.disabled) return false;
        element.click();
        return true;
      })()`);
    },
    clickByText: async (selector, expectedText, index = 0) => {
      const expression = `(() => {
        const matches = [...document.querySelectorAll(${JSON.stringify(selector)})]
          .filter((element) => element.textContent.trim().includes(${JSON.stringify(expectedText)}));
        const element = matches[${index}];
        if (!element || element.disabled) return false;
        element.click();
        return true;
      })()`;
      await waitFor(tab, `click ${selector} text ${expectedText}`, expression);
    },
    clickWithin: async (containerSelector, containingText, targetSelector, targetText) => {
      const expression = `(() => {
        const container = [...document.querySelectorAll(${JSON.stringify(containerSelector)})]
          .find((element) => element.textContent.includes(${JSON.stringify(containingText)}));
        if (!container) return false;
        const target = [...container.querySelectorAll(${JSON.stringify(targetSelector)})]
          .find((element) => element.textContent.trim().includes(${JSON.stringify(targetText)}));
        if (!target || target.disabled) return false;
        target.click();
        return true;
      })()`;
      await waitFor(tab, `click ${targetText} inside ${containingText}`, expression);
    },
    request,
    fetchJson: async (path, options = {}) => {
      const response = await request(path, options);
      if (response.status < 200 || response.status >= 400) {
        throw new Error(`${options.method || 'GET'} ${path} returned ${response.status}: ${response.text.slice(0, 240)}`);
      }
      try { return response.text ? JSON.parse(response.text) : null; } catch {
        throw new Error(`${options.method || 'GET'} ${path} returned non-JSON`);
      }
    },
  };
}

async function runScenarioForPersona({
  scenario,
  runner,
  persona,
  browser,
  frontendUrl,
  token,
  fixture,
  routeUrls,
}) {
  const tab = await openPersonaTab({ browser, frontendUrl, token });
  try {
    const action = typeof runner === 'function' ? runner : runner?.[persona];
    if (typeof action !== 'function') throw new Error(`${scenario.id} has no ${persona} browser action`);
    await action(browserContext({ tab, frontendUrl, persona, fixture }));
    await waitForValue({
      read: () => scenario.covers
        .filter((coverage) => !tab.responses.some(
          (response) => responseMatches(coverage, response, routeUrls),
        ))
        .map((coverage) => `${coverage.method} ${coverage.routeUrl}`),
      accept: (missing) => missing.length === 0,
      description: `${scenario.id} network calls for ${persona}`,
      timeoutMs: UI_WAIT_MS,
    });
    if (tab.eventErrors.length > 0) throw tab.eventErrors[0];
    if (tab.problems.length > 0) throw new Error(tab.problems.join(' | '));
    if (tab.httpFailures.length > 0) {
      throw new Error(tab.httpFailures
        .map((response) => `HTTP ${response.status} on ${response.url}`)
        .join(' | '));
    }
    return tab.responses;
  } catch (error) {
    const visible = await evaluate(tab, `({
      path: location.pathname + location.search,
      headings: [...document.querySelectorAll('h1, h2, .error-page .status')].slice(0, 8).map(e => e.textContent.trim().slice(0, 160)),
      buttons: [...document.querySelectorAll('button')].slice(0, 30).map(e => e.textContent.trim().slice(0, 80)),
      errors: [...document.querySelectorAll('.error, .error-message, .delete-error')].slice(0, 4).map(e => e.textContent.trim().slice(0, 240))
    })`).catch(() => null);
    const responses = tab.responses.slice(-20).map((response) => ({
      method: response.method,
      path: new URL(response.url).pathname,
      status: response.status,
    }));
    throw new Error(
      `${scenario.id} [${persona}]: ${error.message}; browser=${JSON.stringify(visible)}; `
        + `responses=${JSON.stringify(responses)}; problems=${JSON.stringify(tab.problems.slice(0, 8))}`,
      { cause: error },
    );
  } finally {
    await tab.close();
  }
}

/**
 * A persona's token with at least five minutes of sudo mode left.
 *
 * Registration answers a session in sudo mode for ten minutes, and the routes
 * that mint keys, tokens, passkeys and runners refuse a session outside it
 * (`reason: sudo_required`), which in the browser opens the confirmation
 * prompt instead of the scenario's request. The sweep outlasts ten minutes, so
 * a scenario starts from a session that confirmed itself recently — through
 * the same `POST /users/me/sudo` the prompt calls.
 */
async function withSudoWindow(backendUrl, token) {
  const [, payload] = token.split('.');
  const claims = JSON.parse(Buffer.from(payload, 'base64url').toString('utf8'));
  if ((claims.sudo_exp ?? 0) - Date.now() / 1000 > 300) return token;
  const body = await jsonRequest(`${backendUrl}/api/v1/users/me/sudo`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` },
    body: JSON.stringify({ password: PASSWORD }),
  });
  if (!body?.token) throw new Error('sudo step-up returned no token');
  return body.token;
}

export async function main() {
  const frontendUrl = requiredLoopbackUrl('STAND_FRONTEND_URL');
  const backendUrl = requiredLoopbackUrl('STAND_BACKEND_URL');
  const inventory = buildInventory();
  const routeUrls = inventory.routes.map((route) => route.url).filter(Boolean);
  const spec = loadUiAccessSweepSpec(ROOT);
  const report = validateUiAccessSweep(inventory, spec);
  const ratchet = ratchetFailure(inventory, spec);
  if (ratchet) throw new Error(ratchet);

  const missingRunners = spec.scenarios.filter((scenario) => !UI_ACCESS_SWEEP_SCENARIOS.has(scenario.id));
  if (missingRunners.length > 0) throw new Error(`no runtime for scenario(s): ${missingRunners.map((s) => s.id).join(', ')}`);

  console.log(
    `UI access sweep: ${report.inventoryEntries.length} inventory call entries traversed, `
      + `${report.coveredEntries.length} covered by ${spec.scenarios.length} scenario(s)`,
  );
  const ldapPort = Number.parseInt(process.env.UI_ACCESS_SWEEP_LDAP_PORT || '', 10);
  if (!Number.isInteger(ldapPort) || ldapPort < 1 || ldapPort > 65_535) {
    throw new Error(
      'UI_ACCESS_SWEEP_LDAP_PORT must name the fixture endpoint approved before the stand starts',
    );
  }
  publishPublicTarget(backendUrl);
  const tokens = await registerPersonas(backendUrl);
  const fixture = { ...await seedFixtures(backendUrl, tokens), ldapPort };
  const browser = await launchChromeCdp({
    chromePath: CHROME,
    chromeArgs: ['--headless=new', '--disable-gpu', '--no-sandbox', '--disable-dev-shm-usage', 'about:blank'],
    cdpPort: process.env.CDP_PORT,
    profilePrefix: 'plombir-git-ui-access-sweep-',
    startupTimeoutMs: CHROME_STARTUP_MS,
  });
  try {
    for (const scenario of spec.scenarios) {
      const observed = new Map();
      const runner = UI_ACCESS_SWEEP_SCENARIOS.get(scenario.id);
      const personaOrder = scenario.personaOrder || REQUIRED_PERSONAS;
      for (const persona of personaOrder) {
        process.stdout.write(`  ${scenario.id} [${persona}] ... `);
        tokens[persona] = await withSudoWindow(backendUrl, tokens[persona]);
        const responses = await runScenarioForPersona({
          scenario,
          runner,
          persona,
          browser,
          frontendUrl,
          token: tokens[persona],
          fixture,
          routeUrls,
        });
        observed.set(persona, responses);
        console.log('observed');
      }
      assertPersonaResults(scenario, observed, routeUrls);
      console.log(`  ${scenario.id}: ${personaOrder.join(' + ')} satisfy Access`);
    }
  } finally {
    await browser.cleanup();
  }

  console.log(
    `✅ UI access sweep passed: ${spec.scenarios.length} scenario(s), ${report.coveredEntries.length} inventory entries, `
      + `${inventory.browserSweep.coveredRoutes} UI route(s); ratchet ${spec.ratchet.maxUiRoutesWithoutFrontendTest}`,
  );
}

if (directInvocation()) {
  const fixtureOnly = process.argv.includes('--ldap-fixture');
  try {
    if (fixtureOnly) await runLdapFixtureProcess();
    else await main();
  } catch (error) {
    console.error(`❌ ${fixtureOnly ? 'LDAP fixture' : 'UI access sweep'} failed: ${error.message}`);
    process.exitCode = 1;
  }
}
