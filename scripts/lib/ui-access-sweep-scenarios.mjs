// Scenario actions are deliberately browser-only and fixture-agnostic. The
// runtime supplies the personas, live fixture ids and CDP-backed primitives;
// this registry supplies the actual UI paths and controls. Privileged flows
// have two explicit halves: the outsider sends the same live request first,
// while the resource still exists, and the owner then drives the real control.
// That ordering prevents destructive tests from turning a post-delete 404 into
// a vacuous authorization green.

async function dashboardCreateRepository(context) {
  const repository = context.repositoryFor(context.persona);
  await context.navigate('/dashboard');
  await context.click('.dashboard-header button.btn-primary');
  await context.fill('.create-form input[type="text"][required]', repository);
  await context.setChecked('.create-form input[type="checkbox"]', true, 0);
  await context.setChecked('.create-form input[type="checkbox"]', true, 1);
  await context.click('.create-form form button[type="submit"]');
  await context.waitForPath(`/${context.username}/${repository}`);
}

async function privateRepositoryPage(context) {
  await context.navigate(`/${context.ownerUsername}/${context.ownerRepository}`);
  if (context.persona === 'outsider') {
    await context.assertRepositoryConcealed();
    // The layout now refuses before mounting children. Probe the same routes
    // explicitly in the outsider's browser so their API refusals remain covered.
    await probeConcealedRepository(context, ['tree', 'branches', 'log']);
  }
}

async function privateRepositoryBlob(context) {
  await context.navigate(`/${context.ownerUsername}/${context.ownerRepository}/blob/README.md`);
  if (context.persona === 'outsider') {
    await context.assertRepositoryConcealed();
    await probeConcealedRepository(context, ['blob/README.md']);
  }
}

async function probeConcealedRepository(context, suffixes) {
  for (const suffix of suffixes) {
    const response = await context.request(
      `/api/v1/repos/${context.ownerUsername}/${context.ownerRepository}/${suffix}`,
    );
    if (response.status !== 404) throw new Error(`${suffix} did not conceal the private repository`);
  }
}

function privileged(owner, outsider) {
  return Object.freeze({ owner, outsider });
}

async function mirrorPassToEnd(context) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    const response = await context.request(settingsApi(context, '/mirror'));
    if (response.status === 200 && JSON.parse(response.text).last_sync_error) return;
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  throw new Error('the mirror pass of an unreachable remote recorded no failure');
}

async function requestSequence(context, requests) {
  for (const [path, options] of requests) await context.request(path, options);
}

// `PUT /star` is a server-side toggle, so the header refuses to fire it from a
// state it could not read: an outsider whose `GET /starred` is denied now sees
// the button's "state unavailable" form, and clicking it re-reads instead of
// sending a blind toggle (card_da6f696b88f2). The outsider therefore proves the
// route's own refusal with the same live request, exactly as `repo-watch` does,
// while the owner — whose read succeeds — still drives the real control.
const privateRepositoryStar = privileged(
  async (context) => {
    await context.navigate(`/${context.ownerUsername}/${context.ownerRepository}`);
    await context.click('.repo-actions button.action-btn', 0);
  },
  (context) => requestSequence(context, [
    [`/api/v1/repos/${context.ownerUsername}/${context.ownerRepository}/star`, { method: 'PUT' }],
  ]),
);

const adminUsersUnlock = privileged(
  async (context) => {
    await context.navigate('/admin/users');
    await context.clickWithin(
      '.users-table tbody tr',
      context.fixture.targetUsername,
      'button',
      'Unlock',
    );
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/users/${context.fixture.targetUserId}/unlock`, { method: 'POST' }],
    ['/api/v1/admin/users'],
  ]),
);

const adminUsersUpdate = privileged(
  async (context) => {
    await context.navigate('/admin/users');
    await context.clickWithin(
      '.users-table tbody tr',
      context.fixture.targetUsername,
      'button',
      'Edit',
    );
    await context.fill('#admin-user-display-name', 'Browser Sweep Target');
    await context.click('.modal .modal-actions .btn-primary');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/users/${context.fixture.targetUserId}`, {
      method: 'PATCH',
      json: { display_name: 'Outsider must not edit this account' },
    }],
    ['/api/v1/admin/users'],
  ]),
);

// card_9f18b657580b: the administrator's way to add a colleague to a closed
// instance. The outsider posts the same account first and must be refused.
const adminUsersCreate = privileged(
  async (context) => {
    await context.navigate('/admin/users');
    await context.click('.open-create-user');
    await context.fill('#admin-new-username', 'browser-sweep-created');
    await context.fill('#admin-new-email', 'browser-sweep-created@example.invalid');
    await context.click('.create-user-form button[type="submit"]');
  },
  (context) => requestSequence(context, [
    ['/api/v1/admin/users', {
      method: 'POST',
      json: {
        username: 'outsider-must-not-create',
        email: 'outsider-must-not-create@example.invalid',
      },
    }],
    ['/api/v1/admin/users'],
  ]),
);

// Ahead of `admin-users-delete`, which removes the same target account.
const adminUsersResetPassword = privileged(
  async (context) => {
    await context.navigate('/admin/users');
    await context.clickWithin(
      '.users-table tbody tr',
      context.fixture.targetUsername,
      'button',
      'Reset password',
    );
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/users/${context.fixture.targetUserId}/password-reset`, { method: 'POST' }],
  ]),
);

// The target is enrolled in MFA by the fixture seed, which is what makes the
// page offer this control for it. Ahead of `admin-users-delete` for the same
// reason the password reset is. The route needs sudo mode, which the sweep
// keeps the owner's session in (`withSudoWindow`).
const adminUsersResetMfa = privileged(
  async (context) => {
    await context.navigate('/admin/users');
    await context.clickWithin(
      '.users-table tbody tr',
      context.fixture.targetUsername,
      'button',
      'Reset MFA',
    );
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/users/${context.fixture.targetUserId}/mfa/reset`, { method: 'POST' }],
    ['/api/v1/admin/users'],
  ]),
);

const adminUsersDelete = privileged(
  async (context) => {
    await context.navigate('/admin/users');
    await context.clickWithin(
      '.users-table tbody tr',
      context.fixture.targetUsername,
      'button',
      'Delete',
    );
    await context.click('.modal .modal-actions .btn-danger');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/users/${context.fixture.targetUserId}`, { method: 'DELETE' }],
    ['/api/v1/admin/users'],
  ]),
);

const adminOrgsDelete = privileged(
  async (context) => {
    await context.navigate('/admin/orgs');
    await context.clickWithin('.orgs-table tbody tr', context.fixture.targetOrg, 'button', 'Delete');
    await context.click('.modal .modal-actions .btn-danger');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/orgs/${context.fixture.targetOrg}`, { method: 'DELETE' }],
    ['/api/v1/admin/orgs'],
  ]),
);

const adminRunnersRegister = privileged(
  async (context) => {
    await context.navigate('/admin/runners');
    await context.fill('.form-grid input[type="text"]', context.fixture.runnerName, 0);
    await context.fill('.form-grid input[type="text"]', context.fixture.runnerRepository, 1);
    // Labels are one input each now, added on demand.
    await context.click('.form-grid .add-runner-label');
    await context.click('.form-grid .add-runner-label');
    await context.fill('#runner-label-0', 'browser');
    await context.fill('#runner-label-1', 'sweep');
    await context.click('.form-grid .btn-primary');
    // `click` returns as soon as the button is clicked, not when its POST has
    // answered; reading the list straight away raced the registration and lost
    // on CI. The page lists the runner once the register call and the reload
    // behind it are done — wait for that, then read the API.
    await context.waitForText('.runners-table td.name', context.fixture.runnerName);
    const rows = await context.fetchJson('/api/v1/admin/runners');
    const runner = rows.find((row) => row.name === context.fixture.runnerName);
    if (!runner?.id) throw new Error(`registered runner ${context.fixture.runnerName} is absent from the admin list`);
    context.fixture.runnerId = runner.id;
  },
  (context) => requestSequence(context, [
    ['/api/v1/runners/register', {
      method: 'POST',
      json: {
        repository: context.fixture.runnerRepository,
        name: 'outsider-denied-runner',
        labels: ['browser', 'sweep'],
      },
    }],
    ['/api/v1/admin/runners'],
  ]),
);

const adminRunnersDelete = privileged(
  async (context) => {
    await context.navigate('/admin/runners');
    await context.clickWithin('.runners-table tbody tr', context.fixture.runnerName, 'button', 'Delete');
    await context.click('.modal .modal-actions .btn-danger');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/runners/${context.fixture.runnerId}`, { method: 'DELETE' }],
    ['/api/v1/admin/runners'],
  ]),
);

const adminAuditDetail = privileged(
  async (context) => {
    await context.navigate('/admin/audit');
    await context.select('.filters select', 'user.register', 0);
    await context.click('.audit-table tbody .btn-sm');
  },
  async (context) => {
    await context.request('/api/v1/admin/audit/logs?page=1&per_page=20');
    await context.request(`/api/v1/admin/audit/logs/${context.fixture.auditLogId}`);
  },
);

const adminSettingsAndLoginAttempts = privileged(
  async (context) => {
    await context.navigate('/admin/settings');
    await context.fill('#admin-banner-message', 'Browser access sweep');
    await context.clickByText('.actions button', 'Save Settings');
    await context.clickByText('.section-heading button', 'Refresh');
  },
  async (context) => {
    await context.request('/api/v1/admin/settings');
    await context.request('/api/v1/admin/settings', {
      method: 'PATCH',
      json: { banner_message: 'Outsider must not change this banner', banner_type: 'warning' },
    });
    await context.request('/api/v1/admin/login-attempts?page=1&per_page=20');
  },
);

function ldapProviderPayload(context) {
  return {
    name: context.fixture.ssoName,
    slug: context.fixture.ssoSlug,
    provider_type: 'ldap',
    ldap_host: 'ldap://127.0.0.1',
    ldap_port: context.fixture.ldapPort,
    ldap_bind_dn: 'cn=service,dc=example,dc=com',
    ldap_bind_password: 'browser-sweep-bind-secret',
    ldap_base_dn: 'dc=example,dc=com',
    ldap_user_filter: '(uid={username})',
    enabled: true,
    auto_provision: false,
    allowed_email_domains: '',
  };
}

const adminSsoCreate = privileged(
  async (context) => {
    await context.navigate('/admin/settings');
    await context.fill('#sso-name', context.fixture.ssoName);
    await context.fill('#sso-slug', context.fixture.ssoSlug);
    await context.select('#sso-type', 'ldap');
    await context.fill('#sso-ldap-host', 'ldap://127.0.0.1');
    await context.fill('#sso-ldap-port', String(context.fixture.ldapPort));
    await context.fill('#sso-ldap-bind-dn', 'cn=service,dc=example,dc=com');
    await context.fill('#sso-ldap-bind-password', 'browser-sweep-bind-secret');
    await context.fill('#sso-ldap-base-dn', 'dc=example,dc=com');
    await context.fill('#sso-ldap-filter', '(uid={username})');
    await context.clickByText('.sso-form .inline-actions button', 'Create Provider');
    // Same race as the runner above: wait until the page lists the provider.
    await context.waitForText('.provider-list .provider-meta', context.fixture.ssoSlug);
    const providers = await context.fetchJson('/api/v1/admin/sso/providers');
    const provider = providers.find((row) => row.slug === context.fixture.ssoSlug);
    if (!provider?.id) throw new Error(`created SSO provider ${context.fixture.ssoSlug} is absent from the admin list`);
    context.fixture.ssoProviderId = provider.id;
  },
  (context) => requestSequence(context, [
    ['/api/v1/admin/sso/providers', {
      method: 'POST',
      json: ldapProviderPayload(context),
    }],
    ['/api/v1/admin/sso/providers'],
  ]),
);

const adminSsoUpdate = privileged(
  async (context) => {
    await context.navigate('/admin/settings');
    await context.clickWithin('.provider-row', context.fixture.ssoName, 'button', 'Disable');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/sso/providers/${context.fixture.ssoProviderId}`, {
      method: 'PATCH',
      json: { ...ldapProviderPayload(context), enabled: false },
    }],
    ['/api/v1/admin/sso/providers'],
  ]),
);

const adminSsoTest = privileged(
  async (context) => {
    await context.navigate('/admin/settings');
    await context.clickWithin('.provider-row', context.fixture.ssoName, 'button', 'Test connection');
    await context.waitForSelector('.connection-result');
  },
  (context) => context.request(`/api/v1/admin/sso/providers/${context.fixture.ssoProviderId}/test`, {
    method: 'POST',
  }),
);

const adminSsoDelete = privileged(
  async (context) => {
    await context.navigate('/admin/settings');
    await context.clickWithin('.provider-row', context.fixture.ssoName, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [`/api/v1/admin/sso/providers/${context.fixture.ssoProviderId}`, { method: 'DELETE' }],
    ['/api/v1/admin/sso/providers'],
  ]),
);

function settingsApi(context, suffix = '') {
  return `/api/v1/repos/${context.ownerUsername}/${context.fixture.settingsRepository}${suffix}`;
}

function settingsPage(context, page) {
  return `/${context.ownerUsername}/${context.fixture.settingsRepository}/settings/${page}`;
}

function surfaceApi(context, suffix = '') {
  return `/api/v1/repos/${context.ownerUsername}/${context.ownerRepository}${suffix}`;
}

function surfacePage(context, suffix = '') {
  return `/${context.ownerUsername}/${context.ownerRepository}${suffix}`;
}

async function requestJson(context, path, options = {}) {
  const response = await context.request(path, options);
  if (response.status < 200 || response.status >= 400) {
    throw new Error(`${options.method || 'GET'} ${path} returned ${response.status}: ${response.text.slice(0, 240)}`);
  }
  try { return response.text ? JSON.parse(response.text) : null; } catch {
    throw new Error(`${options.method || 'GET'} ${path} returned non-JSON`);
  }
}

async function waitForWatchState(context, expected) {
  let last = null;
  for (let attempt = 0; attempt < 100; attempt += 1) {
    last = await context.fetchJson(`${surfaceApi(context)}/watch`);
    if (last.watch_state === expected) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`watch state stayed ${JSON.stringify(last?.watch_state)} instead of ${expected}`);
}

async function waitForBoardCard(context, boardId, columnId, note, expectedIndex = null) {
  let last = null;
  for (let attempt = 0; attempt < 100; attempt += 1) {
    last = await context.fetchJson(`${surfaceApi(context)}/boards/${boardId}`);
    const column = last.columns?.find((entry) => entry.column?.id === columnId);
    const index = column?.cards?.findIndex((card) => card.note === note) ?? -1;
    if (index >= 0 && (expectedIndex === null || index === expectedIndex)) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`board ${boardId} never placed ${JSON.stringify(note)} in column ${columnId} at ${expectedIndex}`);
}

async function waitForBoardCardAbsent(context, boardId, note) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    const board = await context.fetchJson(`${surfaceApi(context)}/boards/${boardId}`);
    const present = board.columns?.some((entry) =>
      entry.cards?.some((card) => card.note === note),
    );
    if (!present) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`board ${boardId} kept card ${JSON.stringify(note)} after browser delete`);
}

async function waitForBoardColumnAbsent(context, boardId, columnId) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    const board = await context.fetchJson(`${surfaceApi(context)}/boards/${boardId}`);
    if (!board.columns?.some((entry) => entry.column?.id === columnId)) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`board ${boardId} kept column ${columnId} after browser delete`);
}

async function waitForNewPipeline(context, previousIds) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    const result = await context.fetchJson(`${surfaceApi(context)}/pipelines`);
    const created = result.data?.find((pipeline) => !previousIds.includes(pipeline.id));
    if (created?.id) return created.id;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`manual pipeline never appeared after ${previousIds.join(', ')}`);
}

async function seedRepositorySurface(context) {
  const api = surfaceApi(context);

  // Reviewer requests accept only users who can read the private repository.
  // Grant the dedicated resource account the narrowest permission before the
  // PR detail scenario exercises request/remove through the real UI.
  await context.fetchJson(`${api}/collaborators`, {
    method: 'POST',
    json: { username: context.fixture.resourceUsername, permission: 'read' },
  });

  const issue = await context.fetchJson(`${api}/issues`, {
    method: 'POST',
    json: { title: 'Seeded surface issue', body: 'Browser sweep fixture', labels: [] },
  });
  const milestone = await context.fetchJson(`${api}/milestones`, {
    method: 'POST',
    json: { title: 'Seeded surface milestone', description: 'Browser sweep fixture' },
  });
  const label = await context.fetchJson(`${api}/labels`, {
    method: 'POST',
    json: { name: 'seeded-surface-label', color: '#00ff00', description: 'Browser sweep fixture' },
  });

  const board = await context.fetchJson(`${api}/boards`, {
    method: 'POST',
    json: { name: 'Seeded Surface Board', description: 'Browser sweep fixture' },
  });
  const fullBoard = await context.fetchJson(`${api}/boards/${board.id}`);
  const firstColumn = fullBoard.columns?.[0]?.column;
  const secondColumn = fullBoard.columns?.[1]?.column;
  if (!firstColumn?.id || !secondColumn?.id) {
    throw new Error(`seeded board ${board.id} did not return two columns`);
  }
  const firstCard = await context.fetchJson(`${api}/boards/${board.id}/columns/${firstColumn.id}/cards`, {
    method: 'POST',
    json: { note: 'Seeded board card one' },
  });
  const secondCard = await context.fetchJson(`${api}/boards/${board.id}/columns/${firstColumn.id}/cards`, {
    method: 'POST',
    json: { note: 'Seeded board card two' },
  });

  const wikiTitle = 'Seeded-Surface-Page';
  await context.fetchJson(`${api}/wiki`, {
    method: 'POST',
    json: { title: wikiTitle, content: '# Seeded surface page' },
  });
  await context.fetchJson(`${api}/wiki/${encodeURIComponent(wikiTitle)}`, {
    method: 'PATCH',
    json: { content: '# Seeded surface page\n\nRevised.', message: 'Seed revision' },
  });
  const wikiHistory = await context.fetchJson(`${api}/wiki/${encodeURIComponent(wikiTitle)}/history`);
  const wikiRevisionId = wikiHistory?.[0]?.id;
  if (!wikiRevisionId) throw new Error('seeded wiki page produced no revision');

  const timeEntry = await context.fetchJson(`${api}/issues/${issue.number}/time`, {
    method: 'POST',
    json: { duration_minutes: 30, description: 'Seeded time entry' },
  });

  const release = await context.fetchJson(`${api}/releases`, {
    method: 'POST',
    json: { tag_name: 'v-browser-sweep', title: 'Browser sweep release' },
  });
  const releaseAsset = await requestJson(context, `${api}/releases/${release.id}/assets`, {
    method: 'POST',
    headers: { 'x-asset-filename': 'browser-sweep.txt', 'content-type': 'text/plain' },
    body: 'browser sweep asset',
  });

  await requestJson(
    context,
    `${api}/packages/generic/publish?name=browser-sweep&version=1.0.0`,
    {
      method: 'POST',
      headers: {
        'content-type': 'application/octet-stream',
        'content-disposition': 'attachment; filename="browser-sweep.bin"',
      },
      body: 'browser sweep package',
    },
  );

  await context.fetchJson(`${api}/contents/.plombir-git-ci.yml`, {
    method: 'POST',
    json: {
      branch: 'main',
      message: 'Seed browser sweep pipeline',
      content: [
        'stages:',
        '  - test',
        '',
        'browser-sweep:',
        '  stage: test',
        '  script:',
        '    - echo browser-sweep',
        '',
      ].join('\n'),
    },
  });
  let pipeline = null;
  for (let attempt = 0; attempt < 40 && !pipeline; attempt += 1) {
    const result = await context.fetchJson(`${api}/pipelines`);
    pipeline = result.data?.[0] || null;
    if (!pipeline) await new Promise((resolve) => setTimeout(resolve, 250));
  }
  if (!pipeline?.id) throw new Error('browser sweep workflow produced no pipeline');
  let pipelineJob = null;
  for (let attempt = 0; attempt < 40 && !pipelineJob; attempt += 1) {
    const detail = await context.fetchJson(`${api}/pipelines/${pipeline.id}`);
    pipelineJob = detail.stages?.flatMap((entry) => entry.jobs || [])[0] || null;
    if (!pipelineJob) await new Promise((resolve) => setTimeout(resolve, 250));
  }
  if (!pipelineJob?.id) throw new Error(`browser sweep pipeline ${pipeline.id} produced no job`);

  await context.fetchJson(`${api}/branches/protection`, {
    method: 'POST',
    json: {
      branch_name: 'main',
      require_pr: true,
      require_approval: true,
      required_approvals: 2,
      require_status_check: false,
      required_status_checks: [],
      allow_force_push: false,
      require_signed_commits: false,
      allowed_push_users: [],
    },
  });

  // On the feature branch: `main` was just protected with `require_pr`, and
  // that holds the contents API to a pull request as it holds `git push`.
  const disposableFile = await context.fetchJson(`${api}/contents/delete-me.txt`, {
    method: 'POST',
    json: { branch: 'browser-feature', content: 'delete me', message: 'Seed disposable file' },
  });
  const featureLog = await context.fetchJson(`${api}/log?ref=browser-feature`);
  const commitSha = featureLog?.commits?.[0]?.sha;
  if (!commitSha) throw new Error('browser feature branch produced no commit');

  Object.assign(context.fixture, {
    surfaceIssueId: issue.id,
    surfaceIssueNumber: issue.number,
    surfaceMilestoneId: milestone.id,
    surfaceLabelId: label.id,
    surfaceBoardId: board.id,
    surfaceBoardFirstColumnId: firstColumn.id,
    surfaceBoardSecondColumnId: secondColumn.id,
    surfaceBoardFirstCardId: firstCard.id,
    surfaceBoardSecondCardId: secondCard.id,
    surfaceWikiTitle: wikiTitle,
    surfaceWikiRevisionId: wikiRevisionId,
    surfaceTimeEntryId: timeEntry.id,
    surfaceReleaseId: release.id,
    surfaceReleaseAssetId: releaseAsset.id,
    surfaceDisposableSha: disposableFile.commit_sha,
    surfaceCommitSha: commitSha,
    surfacePipelineId: pipeline.id,
    surfacePipelineJobId: pipelineJob.id,
  });
}

const repoContentCreateAndSeed = privileged(
  async (context) => {
    await context.navigate(`${surfacePage(context, '/new')}?path=feature.txt`);
    await context.fill('#file-content', 'browser feature branch\n');
    await context.fill('#commit-message', 'Create browser feature');
    // A branch that does not exist is created only once the author agrees to it.
    await context.fill('#target-branch', 'browser-feature');
    await context.setChecked('#create-branch', true);
    await context.click('.form-actions button.btn-primary');
    await context.waitForPath(surfacePage(context, '/blob/feature.txt'));
    await seedRepositorySurface(context);
  },
  (context) => context.request(`${surfaceApi(context)}/contents/outsider.txt`, {
    method: 'POST',
    json: { branch: 'main', content: 'must not land', message: 'Outsider write' },
  }),
);

const repoContentDelete = privileged(
  async (context) => {
    await context.navigate(`${surfacePage(context, '/blob/delete-me.txt')}?ref=browser-feature`);
    await context.clickByText('.file-actions button', 'Delete');
    await context.fill('#delete-message', 'Delete disposable browser fixture');
    await context.click('.delete-actions button.btn-danger');
    await context.waitForPath(surfacePage(context));
  },
  (context) => context.request(`${surfaceApi(context)}/contents/delete-me.txt?branch=browser-feature&message=denied&sha=${context.fixture.surfaceDisposableSha}`, {
    method: 'DELETE',
  }),
);

const repoWatch = privileged(
  async (context) => {
    await context.navigate(surfacePage(context));
    await context.click('.repo-actions button.action-btn', 1);
    await waitForWatchState(context, 'watching');
    await context.navigate(surfacePage(context));
    await context.waitForSelector('.repo-actions button.action-btn[aria-label="Watching"]');
    await context.click('.repo-actions button.action-btn', 1);
    await waitForWatchState(context, 'ignoring');
    await context.navigate(surfacePage(context));
    await context.waitForSelector('.repo-actions button.action-btn[aria-label="Ignoring"]');
    await context.click('.repo-actions button.action-btn', 1);
    await waitForWatchState(context, 'not_watching');
    await context.navigate(surfacePage(context));
    await context.waitForSelector('.repo-actions button.action-btn[aria-label="Watch"]');
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/watch`, { method: 'PUT', json: { mode: 'watching' } }],
    [`${surfaceApi(context)}/watch`, { method: 'DELETE' }],
  ]),
);

const repoFork = privileged(
  async (context) => {
    await context.navigate(`/${context.fixture.resourceUsername}/${context.fixture.forkSourceRepository}`);
    await context.click('.repo-actions button.fork-btn');
    await context.waitForPath(`/${context.username}/${context.fixture.forkSourceRepository}`);
  },
  (context) => context.request(
    `/api/v1/repos/${context.fixture.resourceUsername}/${context.fixture.forkSourceRepository}/fork`,
    { method: 'POST' },
  ),
);

const repoIssues = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/issues'));
    await context.clickByText('.issues-toolbar button', 'New Issue');
    await context.fill('.create-form input[type="text"]', 'Browser-created issue');
    await context.fill('.create-form textarea', 'Created through the live issue form');
    await context.click('.create-form button[type="submit"]');
    await context.waitForText('.issue-list', 'Browser-created issue');

    await context.navigate(surfacePage(context, `/issues/${context.fixture.surfaceIssueNumber}`));
    await context.fill('.comment-form textarea', 'Browser-created comment');
    await context.click('.comment-form button[type="submit"]');
    await context.waitForText('.comment', 'Browser-created comment');
    await context.click('.comment-form button.btn-close');

    // What `repo-issue-moderation` edits and deletes next (card_60961272e1ba):
    // the comment this scenario just created through the UI, and an issue of
    // its own — `repo-time-tracking` still needs the browser-created one.
    const comments = await context.fetchJson(`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/comments`);
    const comment = comments?.find((row) => row.body === 'Browser-created comment');
    if (!comment?.id) throw new Error('browser-created issue comment is absent from the list');
    context.fixture.surfaceIssueCommentId = comment.id;
    const disposable = await context.fetchJson(`${surfaceApi(context)}/issues`, {
      method: 'POST',
      json: { title: 'Disposable browser issue' },
    });
    if (!disposable?.number) throw new Error('disposable issue was not created');
    context.fixture.disposableIssueNumber = disposable.number;
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/issues`],
    [`${surfaceApi(context)}/issue_templates`],
    [`${surfaceApi(context)}/issue_config`],
    [`${surfaceApi(context)}/issues`, { method: 'POST', json: { title: 'Denied issue' } }],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}`],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/comments`],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/agent-runs`],
    [`${surfaceApi(context)}/milestones`],
    [`${surfaceApi(context)}/collaborators`],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}`, { method: 'PATCH', json: { state: 'closed' } }],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/comments`, { method: 'POST', json: { body: 'Denied comment' } }],
  ]),
);

// card_f07e83bd6bf4: a bot's owner reads every run of it on a page of its
// own. A bot's runs are its owner's, so each persona opens its own bot's page;
// the stand starts no agent run (no runner, no public address), so the page
// says the bot has not run yet.
async function settingsAgentRuns(context) {
  await context.navigate(`/settings/agents/${context.username}-agent/runs`);
  await context.waitForText('.agent-runs-page', 'has not run yet');
}

// card_c0dbf246d601: an agent run is cancelled from the issue it works on. The
// stand cannot run an agent — no runner takes the job — but it starts one:
// `ui-access-sweep-e2e.sh` turns agent runs and external runners on and names a
// public address no container needs to reach, so an assignment queues a run that waits. The owner sets the run's
// preconditions up through the API (the bot writes here, its profile lists the
// repository), assigns an issue and cancels that run on the issue page. The
// outsider sends the same cancel first, while the run is still live; the
// private repository conceals it.
async function startAgentRun(context, owner, repository, title) {
  const api = `/api/v1/repos/${owner}/${repository}`;
  const bot = `${context.username}-agent`;
  await context.fetchJson(`${api}/collaborators`, {
    method: 'POST',
    json: { username: bot, permission: 'write' },
  });
  await context.fetchJson(`/api/v1/users/bots/${bot}/agent`, {
    method: 'PUT',
    json: {
      enabled: true,
      preset: 'custom',
      image: 'alpine:3',
      command: 'true',
      repositories: [`${owner}/${repository}`],
    },
  });
  const issue = await context.fetchJson(`${api}/issues`, {
    method: 'POST',
    json: { title },
  });
  if (!issue?.number) throw new Error(`${title}: the issue was not created`);
  await context.fetchJson(`${api}/issues/${issue.number}`, {
    method: 'PATCH',
    json: { assignee: bot },
  });
  const runs = await context.fetchJson(`${api}/issues/${issue.number}/agent-runs`);
  const run = runs?.find((candidate) => candidate.active);
  if (!run) {
    const said = await context.fetchJson(`${api}/issues/${issue.number}/comments`);
    throw new Error(`${title}: assigning the bot started no run: ${JSON.stringify(said?.map((c) => c.body))}`);
  }
  return { issue: issue.number, run: run.id };
}

const agentRunCancel = privileged(
  async (context) => {
    const onIssue = await startAgentRun(
      context,
      context.ownerUsername,
      context.ownerRepository,
      'Agent run cancelled on its issue',
    );
    context.fixture.agentRunId = onIssue.run;
    await context.navigate(surfacePage(context, `/issues/${onIssue.issue}`));
    await context.click('.agent-runs .cancel-run');
    await context.waitForText('.agent-runs', 'Cancelled');
  },
  (context) => requestSequence(context, [
    [surfaceApi(context, `/agent-runs/${context.fixture.agentRunId ?? 1}/cancel`), { method: 'POST' }],
  ]),
);

// card_e574bdc1b5c0: on the bot's page of runs the cancel goes through the bot,
// not through the repository, and every account has that button for its own
// bot. Each persona starts a run in a repository of its own and stops it there.
async function settingsAgentRunCancel(context) {
  const name = 'agent-run-cancel';
  await context.fetchJson('/api/v1/repos', {
    method: 'POST',
    json: { name, is_private: true, auto_init: true, readme: 'default' },
  });
  const started = await startAgentRun(
    context,
    context.username,
    name,
    'Agent run cancelled on its bot page',
  );
  const row = `.run-table [data-run="${started.run}"]`;
  await context.navigate(`/settings/agents/${context.username}-agent/runs`);
  await context.click(`${row} .cancel-run`);
  await context.waitForText(row, 'Cancelled');
}

// card_60961272e1ba: a comment is edited and deleted by its author or a
// repository administrator, and an issue is deleted by an administrator only.
// The owner drives the real controls; the outsider sends the same requests
// first, while the comment and the issue still exist.
const repoIssueModeration = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, `/issues/${context.fixture.surfaceIssueNumber}`));
    await context.clickWithin('.comment', 'Browser-created comment', 'button.edit-comment', 'Edit');
    await context.fill('.comment-edit-input', 'Browser-edited comment');
    await context.click('.save-comment-edit');
    await context.waitForText('.comment', 'Browser-edited comment');
    await context.clickWithin('.comment', 'Browser-edited comment', 'button.delete-comment', 'Delete');
    await context.click('[role="dialog"] .confirm-delete-comment');
    await context.waitForTextAbsent('.issue-detail', 'Browser-edited comment');

    await context.navigate(surfacePage(context, `/issues/${context.fixture.disposableIssueNumber}`));
    await context.click('.delete-issue');
    await context.click('[role="dialog"] .confirm-delete-issue');
    await context.waitForPath(surfacePage(context, '/issues'));
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/issues/comments/${context.fixture.surfaceIssueCommentId}`, { method: 'PATCH', json: { body: 'Denied edit' } }],
    [`${surfaceApi(context)}/issues/comments/${context.fixture.surfaceIssueCommentId}`, { method: 'DELETE' }],
    [`${surfaceApi(context)}/issues/${context.fixture.disposableIssueNumber}`, { method: 'DELETE' }],
  ]),
);

const repoMilestones = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/milestones'));
    await context.fill('.editor input', 'Browser-created milestone');
    await context.click('.editor button[type="submit"]');
    await context.waitForText('.milestone-list', 'Browser-created milestone');

    await context.clickWithin('.milestone', 'Seeded surface milestone', 'button', 'Edit');
    await context.waitForText('.editor h2', 'Edit milestone');
    await context.fill('.editor input', 'Seeded surface milestone updated');
    await context.click('.editor button[type="submit"]');
    await context.waitForText('.milestone-list', 'Seeded surface milestone updated');

    await context.clickWithin('.milestone', 'Browser-created milestone', 'button', 'Delete');
    await context.click('.confirm-modal-accept');
    await context.waitForTextAbsent('.milestone-list', 'Browser-created milestone');
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/milestones`],
    [`${surfaceApi(context)}/milestones`, { method: 'POST', json: { title: 'Denied milestone' } }],
    [`${surfaceApi(context)}/milestones/${context.fixture.surfaceMilestoneId}`],
    [`${surfaceApi(context)}/milestones/${context.fixture.surfaceMilestoneId}`, { method: 'PATCH', json: { title: 'Denied update' } }],
    [`${surfaceApi(context)}/milestones/${context.fixture.surfaceMilestoneId}`, { method: 'DELETE' }],
  ]),
);

const repoBoards = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/boards'));
    await context.clickByText('.page-header button', 'Create Board');
    await context.fill('.modal input', 'Browser Surface Board');
    await context.clickByText('.modal-actions button', 'Create');
    await context.waitForText('.board-header', 'Browser Surface Board');
    const browserBoards = await context.fetchJson(`${surfaceApi(context)}/boards`);
    const browserBoard = browserBoards.find((board) => board.name === 'Browser Surface Board');
    if (!browserBoard?.id) throw new Error('browser-created board is absent from the board list');
    const browserFullBoard = await context.fetchJson(`${surfaceApi(context)}/boards/${browserBoard.id}`);
    const browserTargetColumnId = browserFullBoard.columns?.[1]?.column?.id;
    if (!browserTargetColumnId) throw new Error('browser-created board did not return a target column');

    await context.clickByText('.board-header-actions button', 'Edit');
    await context.fill('.board-edit-form input', 'Browser Surface Board Updated');
    await context.clickByText('.board-edit-form button', 'Save');
    await context.waitForText('.board-header', 'Browser Surface Board Updated');

    await context.click('.kanban-column .add-card-btn', 0);
    await context.fill('.kanban-column .inline-form input', 'Browser board card one', 0);
    await context.click('.kanban-column .inline-form button.btn-primary', 0);
    await context.waitForText('.kanban-column', 'Browser board card one');
    await context.click('.kanban-column .add-card-btn', 0);
    await context.fill('.kanban-column .inline-form input', 'Browser board card two', 0);
    await context.click('.kanban-column .inline-form button.btn-primary', 0);
    await context.waitForText('.kanban-column', 'Browser board card two');

    await context.clickWithin('.card', 'Browser board card one', 'button', '✎');
    await context.fill('.modal textarea', 'Browser board card one updated');
    await context.clickByText('.modal-actions button', 'Save');
    await context.waitForText('.kanban-column', 'Browser board card one updated');
    await context.clickWithin('.card', 'Browser board card one updated', 'button', '↓');
    const browserSourceColumnId = browserFullBoard.columns[0].column.id;
    await waitForBoardCard(
      context,
      browserBoard.id,
      browserSourceColumnId,
      'Browser board card one updated',
      1,
    );
    await context.selectWithin('.card', 'Browser board card one updated', 'select.card-move', browserTargetColumnId);
    await waitForBoardCard(
      context,
      browserBoard.id,
      browserTargetColumnId,
      'Browser board card one updated',
    );
    await context.waitForEnabled('.kanban-column:nth-child(2) .card button[title="Delete"]');
    await context.clickWithin('.card', 'Browser board card one updated', 'button', '×');
    await context.click('.confirm-modal-accept');
    await waitForBoardCardAbsent(context, browserBoard.id, 'Browser board card one updated');
    await context.waitForTextAbsent('.kanban-column', 'Browser board card one updated');
    await context.waitForEnabled('.card button[title="Delete"]');
    await context.click('.kanban-column:nth-child(2) .col-header button[title="Delete"]');
    await context.click('.confirm-modal-accept');
    await waitForBoardColumnAbsent(context, browserBoard.id, browserTargetColumnId);
    await context.waitForTextAbsent('.kanban-board', 'In Progress');
    await context.waitForEnabled('.card button[title="Delete"]');

    await context.clickWithin('.tab', 'Seeded Surface Board', 'button', '×');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/boards`],
    [`${surfaceApi(context)}/issues`],
    [`${surfaceApi(context)}/boards`, { method: 'POST', json: { name: 'Denied board' } }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}`],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}`, { method: 'PATCH', json: { name: 'Denied update' } }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}`, { method: 'DELETE' }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}/columns/${context.fixture.surfaceBoardSecondColumnId}`, { method: 'DELETE' }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}/columns/${context.fixture.surfaceBoardFirstColumnId}/cards`, { method: 'POST', json: { note: 'Denied card' } }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}/cards/${context.fixture.surfaceBoardFirstCardId}`, { method: 'PATCH', json: { note: 'Denied update' } }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}/cards/reorder`, { method: 'POST', json: { positions: [{ card_id: context.fixture.surfaceBoardFirstCardId, position: 1 }] } }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}/cards/${context.fixture.surfaceBoardFirstCardId}/move`, { method: 'POST', json: { column_id: context.fixture.surfaceBoardSecondColumnId, position: 0 } }],
    [`${surfaceApi(context)}/boards/${context.fixture.surfaceBoardId}/cards/${context.fixture.surfaceBoardSecondCardId}`, { method: 'DELETE' }],
  ]),
);

const repoTimeTracking = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/time_tracking'));
    await context.clickByText('.issue-item', 'Browser-created issue');
    await context.fill('#tt-dur', '0.5');
    await context.fill('#tt-desc', 'Browser-created time entry');
    await context.clickByText('.form-action button', 'Add');
    await context.waitForText('tbody', 'Browser-created time entry');
    await context.clickWithin('tbody tr', 'Browser-created time entry', 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/time`],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/time/total`],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/time`, { method: 'POST', json: { duration_minutes: 15 } }],
    [`${surfaceApi(context)}/issues/${context.fixture.surfaceIssueNumber}/time/${context.fixture.surfaceTimeEntryId}`, { method: 'DELETE' }],
  ]),
);

const repoWiki = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/wiki'));
    await context.clickByText('.toolbar button', 'New Page');
    await context.fill('.create-form input', 'Browser-Surface-Page');
    await context.fill('.create-form textarea', '# Browser surface page');
    await context.click('.create-form button[type="submit"]');
    await context.waitForPath(surfacePage(context, '/wiki/Browser-Surface-Page'));

    await context.clickByText('.header-actions button', 'Edit');
    await context.fill('.edit-area textarea', '# Browser surface page\n\nUpdated.');
    await context.clickByText('.edit-area button', 'Save');
    await context.waitForText('.wiki-content', 'Updated.');
    await context.clickByText('.header-actions button', 'History');
    await context.click('.revision-header');
    // The click fetches the revision; navigating on at once cancelled that
    // request before the sweep saw it, intermittently on CI. Wait for its text.
    await context.waitForText('.revision-content', 'Browser surface page');

    await context.navigate(surfacePage(context, `/wiki/${context.fixture.surfaceWikiTitle}`));
    await context.clickByText('.header-actions button', 'Delete');
    await context.click('.confirm-modal-accept');
    await context.waitForPath(surfacePage(context, '/wiki'));
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/wiki`],
    [`${surfaceApi(context)}/wiki`, { method: 'POST', json: { title: 'Denied', content: 'Denied' } }],
    [`${surfaceApi(context)}/wiki/${context.fixture.surfaceWikiTitle}`],
    [`${surfaceApi(context)}/wiki/${context.fixture.surfaceWikiTitle}`, { method: 'PATCH', json: { content: 'Denied' } }],
    [`${surfaceApi(context)}/wiki/${context.fixture.surfaceWikiTitle}/history`],
    [`${surfaceApi(context)}/wiki/${context.fixture.surfaceWikiTitle}/revisions/${context.fixture.surfaceWikiRevisionId}`],
    [`${surfaceApi(context)}/wiki/${context.fixture.surfaceWikiTitle}`, { method: 'DELETE' }],
  ]),
);

const repoLabels = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/settings/labels'));
    await context.clickByText('.page-header button', 'New label');
    await context.fill('#label-name', 'browser-surface-label');
    await context.fill('#label-desc', 'Browser-created label');
    await context.clickByText('.form-actions button', 'Create label');
    await context.waitForText('.labels-grid', 'browser-surface-label');

    await context.clickWithin('.label-card', 'browser-surface-label', 'button', '✏️');
    await context.fill('#label-name', 'browser-surface-label-updated');
    await context.clickByText('.form-actions button', 'Save label');
    await context.waitForText('.labels-grid', 'browser-surface-label-updated');

    await context.clickWithin('.label-card', 'browser-surface-label-updated', 'button', '🗑️');
    await context.clickByText('.form-actions button', 'Delete');
    await context.waitForTextAbsent('.labels-grid', 'browser-surface-label-updated');
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/labels`],
    [`${surfaceApi(context)}/labels`, { method: 'POST', json: { name: 'denied', color: '#ff0000' } }],
    [`${surfaceApi(context)}/labels/${context.fixture.surfaceLabelId}`, { method: 'PATCH', json: { name: 'denied' } }],
    [`${surfaceApi(context)}/labels/${context.fixture.surfaceLabelId}`, { method: 'DELETE' }],
  ]),
);

const repoReadSurface = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/network'));
    await context.waitForSelector('section[aria-labelledby="stargazers-title"][aria-busy="false"]');
    await context.waitForSelector('section[aria-labelledby="forks-title"][aria-busy="false"]');
    await context.navigate(surfacePage(context, `/commits/${context.fixture.surfaceCommitSha}`));
    await context.waitForSelector('.commit-status-page .commit-info, .commit-status-page .error-container');
    for (const path of [
      '/packages',
      '/packages/generic',
      '/packages/generic/browser-sweep',
      '/releases',
      '/releases/new',
      '/settings/branches',
      '/settings/collaborators',
      '/settings/environments',
      '/settings/tags',
      '/pipelines',
    ]) await context.navigate(surfacePage(context, path));
    await context.waitForSelector('.job-card');
    await context.click('.job-card');
    await context.waitForSelector('.log-modal');
    await context.click('.log-header .btn-close');
    await context.waitForSelector('.pipeline-trigger button[type="submit"]:not([disabled])');
    const previousPipelines = await context.fetchJson(`${surfaceApi(context)}/pipelines`);
    await context.click('.pipeline-trigger button[type="submit"]');
    await waitForNewPipeline(context, previousPipelines.data?.map((pipeline) => pipeline.id) || []);
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/stargazers`],
    [`${surfaceApi(context)}/forks`],
    [`${surfaceApi(context)}/commits/${context.fixture.surfaceCommitSha}/status`],
    [`${surfaceApi(context)}/commits/${context.fixture.surfaceCommitSha}/statuses`],
    [`${surfaceApi(context)}/commits/${context.fixture.surfaceCommitSha}/signature`],
    [`${surfaceApi(context)}/commits/${context.fixture.surfaceCommitSha}/diff`],
    [`${surfaceApi(context)}/packages/generic/list`],
    [`${surfaceApi(context)}/packages/generic/browser-sweep`],
    [`${surfaceApi(context)}/packages/generic/browser-sweep/versions`],
    [`${surfaceApi(context)}/tags`],
    [`${surfaceApi(context)}/branches/protection`],
    [`${surfaceApi(context)}/collaborators`],
    [`${surfaceApi(context)}/actions/environments`],
    [`${surfaceApi(context)}/tags/protection`],
    [`${surfaceApi(context)}/pipelines`],
    [`${surfaceApi(context)}/pipelines`, { method: 'POST', json: { ref: 'main', inputs: {} } }],
    [`${surfaceApi(context)}/pipelines/${context.fixture.surfacePipelineId}`],
    [`${surfaceApi(context)}/pipelines/${context.fixture.surfacePipelineId}/jobs/${context.fixture.surfacePipelineJobId}`],
    [`${surfaceApi(context)}/pipelines/${context.fixture.surfacePipelineId}/jobs/${context.fixture.surfacePipelineJobId}/log`],
    [`${surfaceApi(context)}/pipelines/${context.fixture.surfacePipelineId}/artifacts`],
    [`${surfaceApi(context)}/pipelines/workflow-dispatch`],
    ['/api/v1/instance'],
  ]),
);

const repoPullCreate = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/pulls'));
          await context.clickByText('.pulls-toolbar button', 'New Pull Request');
    // Index 1: the head-repository picker (fork pull requests) now comes first.
    await context.select('.create-form select', 'browser-feature', 1);
    await context.fill('.create-form input[type="text"]', 'Browser surface pull request');
    await context.fill('.create-form textarea', 'Created through the live pull request form');
    await context.click('.create-form button[type="submit"]');
    await context.waitForText('.pr-list', 'Browser surface pull request');
    const pulls = await context.fetchJson(`${surfaceApi(context)}/pulls?state=open`);
    const pull = pulls.data?.find((row) => row.title === 'Browser surface pull request');
    if (!pull?.number) throw new Error('browser-created pull request is absent from the list');
    context.fixture.surfacePullNumber = pull.number;
    const comment = await context.fetchJson(`${surfaceApi(context)}/pulls/${pull.number}/comments`, {
      method: 'POST',
      json: { path: 'feature.txt', line: 1, body: 'Seeded review thread' },
    });
    context.fixture.surfaceReviewCommentId = comment.id;
    // What `repo-pull-delete` deletes (card_ee4f318c50f1): a pull request of
    // its own, so the one every other scenario reads stays.
    await context.fetchJson(`${surfaceApi(context)}/branches`, {
      method: 'POST',
      json: { name: 'browser-doomed', from: 'browser-feature' },
    });
    const doomed = await context.fetchJson(`${surfaceApi(context)}/pulls`, {
      method: 'POST',
      json: { title: 'Disposable browser pull request', head: 'browser-doomed', base: 'main' },
    });
    if (!doomed?.number) throw new Error('disposable pull request was not created');
    context.fixture.disposablePullNumber = doomed.number;
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/pulls`],
    [`${surfaceApi(context)}/pull_request_template`],
    [`${surfaceApi(context)}/pulls`, {
      method: 'POST',
      json: { title: 'Denied pull', head: 'browser-feature', base: 'main' },
    }],
  ]),
);

const repoPullDetail = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, `/pulls/${context.fixture.surfacePullNumber}`));
    await context.clickByText('.pr-meta button', 'Convert to draft');
    await context.clickByText('.pr-meta button', 'Mark ready');

    await context.fill('.reviewer-form input', context.fixture.resourceUsername);
    await context.clickByText('.reviewer-form button', 'Request review');
    await context.waitForText('.reviewer-list', context.fixture.resourceUsername);
    await context.click('.reviewer-chip button');
    await context.waitForTextAbsent('.reviewers-box', context.fixture.resourceUsername);

    await context.clickByText('.thread footer button', 'Resolve');
    await context.waitForText('.thread footer button', 'Reopen');
    await context.clickByText('.pr-tabs button', 'Changes');
    await context.click('.comment-gutter button');
    await context.fill('.inline-comment-form textarea', 'Browser-created inline comment');
    await context.clickByText('.inline-comment-form button', 'Submit comment');
    await context.waitForText('.inline-thread', 'Browser-created inline comment');
    const reviewComments = await context.fetchJson(`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/comments`);
    const inline = reviewComments?.find((row) => row.body === 'Browser-created inline comment');
    if (!inline?.id) throw new Error('browser-created inline comment is absent from the list');
    context.fixture.surfaceInlineCommentId = inline.id;
    await context.clickByText('.pr-tabs button', 'Reviews');
    await context.fill('.review-form textarea', 'Browser-created review');
    await context.clickByText('.review-form button', 'Submit Review');
    await context.waitForText('.pr-tabs button', 'Reviews (1)');

    await context.clickByText('.pr-tabs button', 'Conversation');
    await context.clickByText('.merge-row button', 'Auto-merge when ready');
    await context.clickByText('.auto-merge-pending button', 'Disable auto-merge');
    await context.clickByText('.merge-row button', 'Join merge queue');
    await context.clickByText('.auto-merge-pending button', 'Leave queue');
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}`],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/diff`],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/reviews`],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/comments`],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/timeline`],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/reviewers`],
    [`${surfaceApi(context)}/merge-queue`],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}`, { method: 'PATCH', json: { draft: true } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/reviewers`, { method: 'POST', json: { username: context.fixture.resourceUsername } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/reviewers/${context.fixture.resourceUsername}`, { method: 'DELETE' }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/comments/${context.fixture.surfaceReviewCommentId}/resolution`, { method: 'PATCH', json: { resolved: true } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/comments`, { method: 'POST', json: { path: 'feature.txt', line: 1, body: 'Denied comment' } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/reviews`, { method: 'POST', json: { action: 'comment', body: 'Denied review' } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/auto-merge`, { method: 'PUT', json: { strategy: 'merge' } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/auto-merge`, { method: 'DELETE' }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/merge-queue`, { method: 'PUT', json: { strategy: 'merge' } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/merge-queue`, { method: 'DELETE' }],
  ]),
);

// card_60961272e1ba: the review-comment twin of `repo-issue-moderation`, on the
// inline comment `repo-pull-detail` created through the diff.
const repoReviewCommentModeration = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, `/pulls/${context.fixture.surfacePullNumber}`));
    await context.clickWithin('.thread-comment', 'Browser-created inline comment', 'button.edit-comment', 'Edit');
    await context.fill('.thread-comment .comment-edit-input', 'Browser-edited inline comment');
    await context.click('.thread-comment .save-comment-edit');
    await context.waitForText('.review-threads', 'Browser-edited inline comment');
    await context.clickWithin('.thread-comment', 'Browser-edited inline comment', 'button.delete-comment', 'Delete');
    await context.click('[role="dialog"] .confirm-delete-comment');
    await context.waitForTextAbsent('.review-threads', 'Browser-edited inline comment');
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/comments/${context.fixture.surfaceInlineCommentId}`, { method: 'PATCH', json: { body: 'Denied edit' } }],
    [`${surfaceApi(context)}/pulls/${context.fixture.surfacePullNumber}/comments/${context.fixture.surfaceInlineCommentId}`, { method: 'DELETE' }],
  ]),
);

// card_ee4f318c50f1: a repository administrator deletes an unmerged pull
// request from its page; the outsider sends the same request first, while the
// pull request still exists.
const repoPullDelete = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, `/pulls/${context.fixture.disposablePullNumber}`));
    await context.click('.delete-pr');
    await context.click('[role="dialog"] .confirm-delete-pr');
    await context.waitForPath(surfacePage(context, '/pulls'));
  },
  (context) => requestSequence(context, [
    [`${surfaceApi(context)}/pulls/${context.fixture.disposablePullNumber}`, { method: 'DELETE' }],
  ]),
);

const repoReleaseAssetDelete = privileged(
  async (context) => {
    await context.navigate(surfacePage(context, '/releases'));
    await context.clickWithin('.asset-row', 'browser-sweep.txt', 'button', 'Delete');
    await context.clickWithin('.asset-row', 'browser-sweep.txt', 'button', 'Delete');
    await context.waitForTextAbsent('.asset-list', 'browser-sweep.txt');
  },
  (context) => context.request(`${surfaceApi(context)}/releases/assets/${context.fixture.surfaceReleaseAssetId}`, {
    method: 'DELETE',
  }),
);

function branchProtectionPayload(context, includeBranch = false) {
  return {
    ...(includeBranch ? { branch_name: context.fixture.branchName } : {}),
    require_pr: true,
    require_status_check: false,
    required_status_checks: [],
    require_approval: true,
    required_approvals: 2,
    allow_force_push: false,
    require_signed_commits: false,
    allowed_push_users: [],
  };
}

const repoBranchProtections = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'branches'));
    await context.fill('#protected-branch', 'browser-created');
    await context.click('.rule-form button[type="submit"]');
    await context.waitForText('tbody tr', 'browser-created');
    await context.clickWithin('tbody tr', context.fixture.branchName, 'button', 'Edit');
    await context.fill('#required-approvals', '2');
    await context.click('.rule-form button[type="submit"]');
    await context.waitForTextAbsent('.rule-form', 'Cancel');
    await context.clickWithin('tbody tr', context.fixture.branchName, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/branches/protection'), {
      method: 'POST',
      json: { ...branchProtectionPayload(context, true), branch_name: 'outsider-created' },
    }],
    [settingsApi(context, `/branches/protection/${context.fixture.branchRuleId}`), {
      method: 'PATCH',
      json: branchProtectionPayload(context),
    }],
    [settingsApi(context, `/branches/protection/${context.fixture.branchRuleId}`), { method: 'DELETE' }],
  ]),
);

const repoCiSecrets = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'ci-secrets'));
    await context.fill('#secret-name', 'SWEEP_CREATED');
    await context.fill('#secret-value', 'browser-created-secret');
    await context.click('form button.btn-primary');
    await context.waitForText('article', 'SWEEP_CREATED');
    await context.clickWithin('article', context.fixture.secretName, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/actions/secrets')],
    [settingsApi(context, '/actions/secrets/OUTSIDER_SECRET'), {
      method: 'PUT',
      json: { value: 'outsider-must-not-write' },
    }],
    [settingsApi(context, `/actions/secrets/${context.fixture.secretName}`), { method: 'DELETE' }],
  ]),
);

const repoCollaborators = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'collaborators'));
    await context.select('tbody select', 'write');
    await context.clickWithin('tbody tr', context.fixture.resourceUsername, 'button', 'Save');
    await context.clickWithin('tbody tr', context.fixture.resourceUsername, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
    await context.waitForTextAbsent('tbody tr', context.fixture.resourceUsername);
    await context.fill('#collaborator-user', context.fixture.resourceUsername);
    await context.select('#collaborator-permission', 'admin');
    await context.click('.add-form button[type="submit"]');
    await context.waitForText('tbody tr', context.fixture.resourceUsername);
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/collaborators'), {
      method: 'POST',
      json: { username: context.fixture.resourceUsername, permission: 'write' },
    }],
    [settingsApi(context, `/collaborators/${context.fixture.collaboratorId}`), {
      method: 'PATCH',
      json: { permission: 'write' },
    }],
    [settingsApi(context, `/collaborators/${context.fixture.collaboratorUserId}/left-access`)],
    [settingsApi(context, `/collaborators/${context.fixture.collaboratorUserId}`), { method: 'DELETE' }],
  ]),
);

const repoDeployKeys = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'deploy-keys'));
    await context.fill('#deploy-key-title', 'Browser-created key');
    await context.fill('#deploy-public-key', context.fixture.browserDeployKey);
    await context.click('form button[type="submit"]');
    await context.waitForText('article', 'Browser-created key');
    await context.clickWithin('article', context.fixture.deployKeyTitle, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/keys')],
    [settingsApi(context, '/keys'), {
      method: 'POST',
      json: {
        title: 'Outsider key',
        public_key: context.fixture.browserDeployKey,
        read_only: false,
      },
    }],
    [settingsApi(context, `/keys/${context.fixture.deployKeyId}`), { method: 'DELETE' }],
  ]),
);

// A pull mirror closes the repository to pushes while it exists, so the owner
// takes it all the way round — configure, save, sync, delete — and leaves the
// shared repository as it found it. The remote never resolves: the sync is
// answered `200` at once and the failure is recorded on the mirror, as a real
// one is. A mirror is not deleted while its pass runs, so that is waited for, and
// the page has to show the failure without being loaded again.
const repoPullMirror = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'mirror'));
    await context.fill('#mirror-url', context.fixture.browserPullMirrorUrl);
    await context.click('form.mirror-form button[type="submit"]');
    await context.waitForText('.success-banner', 'Mirror configured.');
    await context.click('form.mirror-form button[type="submit"]');
    await context.waitForText('.success-banner', 'Mirror settings saved.');
    await context.clickByText('form.mirror-form button', 'Sync now');
    await mirrorPassToEnd(context);
    await context.waitForSelector('section .error-detail');
    await context.clickByText('form.mirror-form button', 'Delete mirror');
    await context.click('.confirm-modal-accept');
    await context.waitForText('.success-banner', 'Mirror deleted.');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/mirror')],
    [settingsApi(context, '/mirror'), {
      method: 'POST',
      json: { url: 'https://outsider-sweep.example.invalid/pull.git' },
    }],
    [settingsApi(context, '/mirror'), {
      method: 'PATCH',
      json: { url: 'https://outsider-sweep.example.invalid/pull.git' },
    }],
    [settingsApi(context, '/mirror/sync'), { method: 'POST' }],
    [settingsApi(context, '/mirror'), { method: 'DELETE' }],
  ]),
);

const repoPushMirrors = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'push-mirrors'));
    await context.fill('#push-mirror-url', context.fixture.browserPushMirrorUrl);
    await context.click('form.mirror-form button[type="submit"]');
    await context.waitForText('.mirror-url', context.fixture.browserPushMirrorUrl);
    await context.clickWithin('li.mirror', context.fixture.pushMirrorUrl, 'button', 'Push now');
    // The remote does not resolve, and the page shows that without a reload.
    await context.waitForText('li.mirror:has(.error-detail) .mirror-url', context.fixture.pushMirrorUrl);
    await context.clickWithin('li.mirror', context.fixture.pushMirrorUrl, 'button', 'Disable');
    await context.waitForText('.success-banner', 'Push mirror updated.');
    await context.clickWithin('li.mirror', context.fixture.pushMirrorUrl, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
    await context.waitForTextAbsent('.mirror-url', context.fixture.pushMirrorUrl);
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/push_mirrors')],
    [settingsApi(context, '/push_mirrors'), {
      method: 'POST',
      json: { url: 'https://outsider-sweep.example.invalid/mirror.git' },
    }],
    [settingsApi(context, `/push_mirrors/${context.fixture.pushMirrorId}/sync`), { method: 'POST' }],
    [settingsApi(context, `/push_mirrors/${context.fixture.pushMirrorId}`), {
      method: 'PATCH',
      json: { force: true },
    }],
    [settingsApi(context, `/push_mirrors/${context.fixture.pushMirrorId}`), { method: 'DELETE' }],
  ]),
);

const repoLfsStorage = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'lfs-storage'));
    await context.waitForText('tbody tr', context.fixture.lfsObjectOid.slice(0, 12));
    await context.clickWithin('section', 'Find unreferenced objects', 'button', 'Find unreferenced objects');
    await context.waitForText('.empty-state', 'Every object is still referenced');
    await context.clickWithin('tbody tr', context.fixture.lfsObjectOid.slice(0, 12), 'button', 'Remove');
    await context.click('.confirm-modal-accept');
    await context.waitForText('.outcome', 'too recently');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/lfs/usage')],
    [settingsApi(context, '/lfs/objects')],
    [settingsApi(context, '/lfs/orphans')],
    [settingsApi(context, '/lfs/orphans/prune'), {
      method: 'POST',
      json: { oids: [context.fixture.lfsObjectOid] },
    }],
  ]),
);

function environmentPayload(name) {
  return { name, protected: true, required_approvals: 2, allowed_approvers: [] };
}

const repoEnvironments = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'environments'));
    await context.fill('#environment-name', 'browser-environment');
    await context.click('form button.btn-primary');
    await context.waitForText('article', 'browser-environment');
    await context.clickWithin('article', context.fixture.environmentName, 'button', 'Edit');
    await context.fill('#required-approvals', '2');
    await context.clickByText('form button', 'Save changes');
    await context.waitForText('form button', 'Create environment');
    await context.clickWithin('article', context.fixture.environmentName, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/actions/environments'), {
      method: 'POST',
      json: environmentPayload('outsider-environment'),
    }],
    [settingsApi(context, `/actions/environments/${context.fixture.environmentId}`), {
      method: 'PUT',
      json: environmentPayload(context.fixture.environmentName),
    }],
    [settingsApi(context, `/actions/environments/${context.fixture.environmentId}`), { method: 'DELETE' }],
  ]),
);

const repoRetention = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'retention'));
    await context.fill('#artifact-days', '31');
    await context.fill('#cache-days', '8');
    await context.fill('#log-days', '90');
    await context.clickByText('form button', 'Save policy');
    await context.clickByText('form button', 'Clean expired storage now');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/actions/retention')],
    [settingsApi(context, '/actions/retention'), {
      method: 'PUT',
      json: { artifact_retention_days: 31, cache_retention_days: 8, log_retention_days: 90 },
    }],
    [settingsApi(context, '/actions/retention/expired'), { method: 'DELETE' }],
  ]),
);

const repoTagProtections = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'tags'));
    await context.fill('#tag-pattern', 'browser-*');
    await context.click('form button.btn-primary');
    await context.waitForText('article', 'browser-*');
    await context.clickWithin('article', context.fixture.tagPattern, 'button', 'Edit');
    await context.fill('#tag-allowed-users', context.ownerUsername);
    await context.clickByText('form button', 'Save changes');
    await context.waitForText('form button', 'Add protection');
    await context.clickWithin('article', context.fixture.tagPattern, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/tags/protection'), {
      method: 'POST',
      json: { pattern: 'outsider-*', allowed_users: [] },
    }],
    [settingsApi(context, `/tags/protection/${context.fixture.tagRuleId}`), {
      method: 'PATCH',
      json: { allowed_users: [context.ownerUsername] },
    }],
    [settingsApi(context, `/tags/protection/${context.fixture.tagRuleId}`), { method: 'DELETE' }],
  ]),
);

const repoWebhooks = privileged(
  async (context) => {
    await context.navigate(settingsPage(context, 'webhooks'));
    await context.fill('#webhook-url', context.fixture.browserWebhookUrl);
    await context.click('.webhook-form button[type="submit"]');
    await context.waitForText('.hook-item', context.fixture.browserWebhookUrl);
    await context.setCheckedWithin(
      '.hook-item',
      context.fixture.webhookUrl,
      'input[type="checkbox"]',
      false,
    );
    await context.waitForText('.hook-item', 'Disabled');
    await context.clickWithin('.hook-item', context.fixture.webhookUrl, 'button', 'View deliveries');
    await context.waitForSelector('.delivery-item');
    await context.clickByText('.delivery-item button', 'Redeliver');
    await context.waitForEnabled('.delivery-item button');
    await context.clickWithin('.hook-item', context.fixture.webhookUrl, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
  },
  (context) => requestSequence(context, [
    [settingsApi(context, '/hooks')],
    [settingsApi(context, '/hooks'), {
      method: 'POST',
      json: {
        url: 'https://outsider.example.invalid/hook',
        content_type: 'json',
        active: true,
        events: ['issue.opened'],
      },
    }],
    [settingsApi(context, `/hooks/${context.fixture.webhookId}`)],
    [settingsApi(context, `/hooks/${context.fixture.webhookId}`), {
      method: 'PATCH',
      json: { active: false },
    }],
    [settingsApi(context, `/hooks/${context.fixture.webhookId}/deliveries`)],
    [settingsApi(
      context,
      `/hooks/${context.fixture.webhookId}/deliveries/${context.fixture.webhookDeliveryId}/redeliver`,
    ), { method: 'POST' }],
    [settingsApi(context, `/hooks/${context.fixture.webhookId}`), { method: 'DELETE' }],
  ]),
);

function scopedWebhooks(pagePath, apiPath, hookIdField, deliveryIdField) {
  return privileged(
    async (context) => {
      await context.navigate(pagePath(context));
      await context.waitForText('.scoped-webhooks article', context.fixture.webhookUrl);
      await context.fill('.scoped-webhooks form input[type="url"]', context.fixture.browserWebhookUrl);
      await context.click('.scoped-webhooks form button[type="submit"]');
      await context.waitForText('.scoped-webhooks article', context.fixture.browserWebhookUrl);
      await context.setCheckedWithin(
        '.scoped-webhooks article',
        context.fixture.webhookUrl,
        'input[type="checkbox"]',
        false,
      );
      await context.waitForText('.scoped-webhooks article', 'Disabled');
      await context.clickWithin('.scoped-webhooks article', context.fixture.webhookUrl, 'button', 'View deliveries');
      await context.waitForSelector('.scoped-webhooks article li button');
      await context.clickByText('.scoped-webhooks article li button', 'Redeliver');
      await context.waitForEnabled('.scoped-webhooks article li button');
      await context.clickWithin('.scoped-webhooks article', context.fixture.browserWebhookUrl, 'button', 'Delete');
      await context.clickByText('[role="dialog"] button', 'Delete');
    },
    (context) => {
      const path = apiPath(context);
      const hookId = context.fixture[hookIdField];
      const deliveryId = context.fixture[deliveryIdField];
      return requestSequence(context, [
        [path],
        [path, {
          method: 'POST',
          json: { url: 'https://outsider.example.invalid/hook', events: ['issue.opened'] },
        }],
        [`${path}/${hookId}`, { method: 'PATCH', json: { active: false } }],
        [`${path}/${hookId}/deliveries`],
        [`${path}/${hookId}/deliveries/${deliveryId}/redeliver`, { method: 'POST' }],
        [`${path}/${hookId}`, { method: 'DELETE' }],
      ]);
    },
  );
}

const orgWebhooks = scopedWebhooks(
  (context) => `/orgs/${context.fixture.managedOrg}/hooks`,
  (context) => `/api/v1/orgs/${context.fixture.managedOrg}/hooks`,
  'orgWebhookId',
  'orgWebhookDeliveryId',
);
const systemWebhooks = scopedWebhooks(
  () => '/admin/hooks',
  () => '/api/v1/admin/hooks',
  'systemWebhookId',
  'systemWebhookDeliveryId',
);

// card_3625a7b89abb: the general settings form, on the repository
// `repo-transfer` moves away right after. Only the description changes, so the
// repository keeps the name and visibility every later scenario relies on.
const repoSettingsGeneral = privileged(
  async (context) => {
    await context.navigate(`/${context.ownerUsername}/${context.fixture.settingsRepository}/settings`);
    await context.fill('#repo-description', 'Browser-edited description');
    await context.click('.save-general');
    await context.waitForText('.general-form', 'Settings saved.');
  },
  (context) => context.request(settingsApi(context), {
    method: 'PATCH',
    json: { description: 'Denied description' },
  }),
);

const repoTransfer = privileged(
  async (context) => {
    await context.navigate(
      `/${context.ownerUsername}/${context.fixture.settingsRepository}/settings`,
    );
    await context.fill('#new-owner', context.fixture.managedOrg);
    await context.click('.transfer-section button.btn-warning');
    // The transfer confirms in the page's own dialog, which names the source
    // and the destination, not in window.confirm() (card_270a0a77fd79).
    await context.click('[role="dialog"] .confirm-modal-accept');
    await context.waitForPath(
      `/${context.fixture.managedOrg}/${context.fixture.settingsRepository}`,
    );
  },
  (context) => requestSequence(context, [
    [settingsApi(context, `/transfer/left-access?new_owner=${context.fixture.managedOrg}`)],
    [settingsApi(context, '/transfer'), {
      method: 'POST',
      json: { new_owner: context.fixture.managedOrg },
    }],
  ]),
);

const organizationAdmin = privileged(
  async (context) => {
    await context.navigate(`/orgs/${context.fixture.managedOrg}`);
    await context.clickByText('.header-actions button', 'Edit');
    await context.fill('.edit-organization input[type="text"]', 'Managed Browser Sweep Updated');
    await context.click('.edit-organization button[type="submit"]');
    await context.clickWithin('.managed-item', context.fixture.teamName, 'button', 'View members');
    await context.clickWithin('.team-members .compact-item', context.fixture.resourceUsername, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
    await context.clickWithin('.managed-item', context.fixture.teamName, 'button', 'Delete');
    await context.click('.confirm-modal-accept');
    await context.selectWithin(
      '.grid .section:last-child .item',
      context.fixture.resourceUsername,
      '.role-select',
      'admin',
    );
    await context.clickWithin(
      '.grid .section:last-child .item',
      context.fixture.resourceUsername,
      'button',
      'Delete',
    );
    await context.click('.confirm-modal-accept');
    await context.fill('.grid .section:last-child .member-form input', context.fixture.resourceUsername);
    await context.click('.grid .section:last-child .member-form button[type="submit"]');
    await context.fill('.grid .section:first-child .create-form input', 'browser-team');
    await context.click('.grid .section:first-child .create-form button[type="submit"]');
    await context.clickWithin('.managed-item', 'browser-team', 'button', 'View members');
    await context.fill('.team-members .member-form input', context.fixture.resourceUsername);
    await context.click('.team-members .member-form button[type="submit"]');
    await context.clickByText('.header-actions button', 'Delete organization');
    await context.click('.confirm-modal-accept');
    await context.waitForPath('/orgs');
  },
  (context) => requestSequence(context, [
    [`/api/v1/orgs/${context.fixture.managedOrg}`, {
      method: 'PATCH',
      json: {
        display_name: 'Outsider must not edit this organization',
        description: '',
        visibility: 'private',
      },
    }],
    [`/api/v1/orgs/${context.fixture.managedOrg}/members`, {
      method: 'POST',
      json: { username: context.fixture.resourceUsername, role: 'member' },
    }],
    [`/api/v1/orgs/${context.fixture.managedOrg}/members/${context.fixture.resourceUserId}`, {
      method: 'PATCH',
      json: { role: 'admin' },
    }],
    [`/api/v1/orgs/${context.fixture.managedOrg}/members/${context.fixture.resourceUserId}/left-access`],
    [`/api/v1/orgs/${context.fixture.managedOrg}/members/${context.fixture.resourceUserId}`, { method: 'DELETE' }],
    [`/api/v1/orgs/${context.fixture.managedOrg}/teams`, {
      method: 'POST',
      json: { name: 'outsider-team', permission: 'read' },
    }],
    [`/api/v1/orgs/${context.fixture.managedOrg}/teams/${context.fixture.teamId}/left-access`],
    [`/api/v1/orgs/${context.fixture.managedOrg}/teams/${context.fixture.teamId}`, { method: 'DELETE' }],
    [`/api/v1/orgs/${context.fixture.managedOrg}/teams/${context.fixture.teamId}/members`, {
      method: 'POST',
      json: { username: context.fixture.resourceUsername, role: 'member' },
    }],
    [`/api/v1/orgs/${context.fixture.managedOrg}/teams/${context.fixture.teamId}/members/${context.fixture.resourceUserId}/left-access`],
    [`/api/v1/orgs/${context.fixture.managedOrg}/teams/${context.fixture.teamId}/members/${context.fixture.resourceUserId}`, {
      method: 'DELETE',
    }],
    [`/api/v1/orgs/${context.fixture.managedOrg}`, { method: 'DELETE' }],
  ]),
);

export const UI_ACCESS_SWEEP_SCENARIOS = new Map([
  ['dashboard-create-repository', dashboardCreateRepository],
  ['private-repository-page', privateRepositoryPage],
  ['private-repository-star', privateRepositoryStar],
  ['private-repository-blob', privateRepositoryBlob],
  ['repo-content-create-and-seed', repoContentCreateAndSeed],
  ['repo-content-delete', repoContentDelete],
  ['repo-watch', repoWatch],
  ['repo-fork', repoFork],
  ['repo-issues', repoIssues],
  ['repo-issue-moderation', repoIssueModeration],
  ['settings-agent-runs', settingsAgentRuns],
  ['agent-run-cancel', agentRunCancel],
  ['settings-agent-run-cancel', settingsAgentRunCancel],
  ['repo-milestones', repoMilestones],
  ['repo-boards', repoBoards],
  ['repo-time-tracking', repoTimeTracking],
  ['repo-wiki', repoWiki],
  ['repo-labels', repoLabels],
  ['repo-read-surface', repoReadSurface],
  ['repo-pull-create', repoPullCreate],
  ['repo-pull-detail', repoPullDetail],
  ['repo-review-comment-moderation', repoReviewCommentModeration],
  ['repo-pull-delete', repoPullDelete],
  ['repo-release-asset-delete', repoReleaseAssetDelete],
  ['admin-users-unlock', adminUsersUnlock],
  ['admin-users-update', adminUsersUpdate],
  ['admin-users-create', adminUsersCreate],
  ['admin-users-reset-password', adminUsersResetPassword],
  ['admin-users-reset-mfa', adminUsersResetMfa],
  ['admin-users-delete', adminUsersDelete],
  ['admin-orgs-delete', adminOrgsDelete],
  ['admin-runners-register', adminRunnersRegister],
  ['admin-runners-delete', adminRunnersDelete],
  ['admin-audit-detail', adminAuditDetail],
  ['admin-settings-and-login-attempts', adminSettingsAndLoginAttempts],
  ['admin-sso-create', adminSsoCreate],
  ['admin-sso-update', adminSsoUpdate],
  ['admin-sso-test', adminSsoTest],
  ['admin-sso-delete', adminSsoDelete],
  ['repo-branch-protections', repoBranchProtections],
  ['repo-ci-secrets', repoCiSecrets],
  ['repo-collaborators', repoCollaborators],
  ['repo-deploy-keys', repoDeployKeys],
  ['repo-pull-mirror', repoPullMirror],
  ['repo-push-mirrors', repoPushMirrors],
  ['repo-lfs-storage', repoLfsStorage],
  ['repo-environments', repoEnvironments],
  ['repo-retention', repoRetention],
  ['repo-tag-protections', repoTagProtections],
  ['repo-webhooks', repoWebhooks],
  ['org-webhooks', orgWebhooks],
  ['system-webhooks', systemWebhooks],
  ['repo-settings-general', repoSettingsGeneral],
  ['repo-transfer', repoTransfer],
  ['organization-admin', organizationAdmin],
]);
