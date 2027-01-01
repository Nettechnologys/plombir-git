#!/usr/bin/env node

// A name that Git, a package client or a person chose is compared byte for byte.
//
// On MySQL a plain `Column::HeadBranch.eq(..)` compares by the collation of the
// column, which takes `é` in one code point for `é` in two: a push to one branch
// moved the pull requests of another (card_68c0134891d0). `rg_db::exact` asks
// for the bytes as well.
//
// So every text column of every entity is compared through it, unless
// `COMPARED_AS_IT_IS` says why its values have no such double. The names used to
// be listed here instead, and what nobody listed nobody saw: an environment, a
// matrix job and a team were found under a name that was not theirs (W12C-R1).

import { readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';

import { loadProductionRust } from './lib/rust-consumer-contract.mjs';
import { rustStructBody } from './lib/rust-source.mjs';

const COMPARED_AS_IT_IS = [
  {
    why: 'a word of this program: a state, a kind, a role, an event',
    columns: {
      agent_run: ['status'],
      audit_log: ['action', 'resource_type'],
      comment_reaction: ['content'],
      email_confirmation: ['purpose'],
      import_task: ['status'],
      imported_object: ['kind'],
      instance_signing_key: ['status'],
      issue: ['original_service', 'state'],
      issue_comment: ['original_service'],
      login_log: ['auth_provider'],
      merge_queue_entry: ['status'],
      milestone: ['state'],
      mirror: ['status'],
      notification: ['reason', 'subject_type'],
      notification_delivery: ['channel', 'event_key', 'status'],
      organization_member: ['role'],
      package_registry: ['package_type'],
      pipeline: ['status', 'trigger_type'],
      pipeline_job: ['status', 'when_condition'],
      pipeline_job_step: ['status'],
      pipeline_stage: ['status'],
      pr_review: ['action', 'original_service'],
      pull_request: ['auto_merge_strategy', 'original_service', 'state'],
      release: ['original_service'],
      repo_collaborator: ['permission'],
      repo_number_floor: ['space'],
      repo_watch: ['watch_state'],
      repository_redirect: ['namespace_kind'],
      runner: ['status'],
      thread_subscription: ['subject_type'],
      user: ['auth_provider'],
      webhook: ['events', 'scope_kind'],
    },
  },
  {
    why: 'made here in ASCII: a digest, a random token, a uuid, a date, or a path that ends in one',
    columns: {
      access_token: ['token_hash'],
      agent_run_quota: ['day'],
      artifact: ['file_path'],
      attachment: ['blob_key', 'uuid'],
      ci_cache_entry: ['file_path', 'key_hash', 'scope_hash', 'version_hash'],
      deploy_key: ['fingerprint'],
      email_confirmation: ['token_hash'],
      instance_signing_key: ['kid'],
      known_browser: ['witness_hash'],
      lfs_object: ['publisher_token'],
      mfa_backup_code: ['code_hash'],
      mirror_sync_lease: ['token'],
      notification_delivery: ['event_id'],
      oci_publication_lease: ['storage_key', 'token'],
      oci_upload: ['uuid'],
      password_reset_token: ['token_hash'],
      pipeline: ['concurrency_key'],
      pipeline_job_turn: ['concurrency_key'],
      push_mirror: ['lease_token'],
      repository_transfer_lease: ['token'],
      retired_notification_warning: ['lease_token'],
      runner: ['token_hash'],
      runner_job_stop: ['concurrency_key'],
      ssh_key: ['fingerprint'],
      user: ['password_hash', 'pending_totp_secret', 'totp_secret'],
      webauthn_ceremony_spend: ['ceremony_id'],
      withheld_push: ['ref_key'],
    },
  },
  {
    why: 'the id of a Git, LFS or OCI object, in hexadecimal',
    columns: {
      branch_push: ['new_sha'],
      commit_status: ['sha'],
      lfs_object: ['oid'],
      merge_queue_entry: ['merge_group_sha'],
      oci_blob: ['digest'],
      oci_manifest: ['digest'],
      pipeline: ['commit_sha'],
      pull_request: ['ci_approved_sha', 'head_sha', 'merge_commit_sha'],
      withheld_push: ['commit_sha'],
    },
  },
  {
    why: 'its door lets in ASCII only',
    columns: {
      ci_secret: ['name'],
      ci_variable: ['name'],
      imported_object: ['origin'],
      org_ci_variable: ['name'],
    },
  },
  {
    why: 'an account, an organization or a repository, which is one whatever its case, in ASCII',
    columns: {
      import_task: ['target_name', 'target_owner'],
      login_log: ['username'],
      oci_repository: ['namespace'],
      organization: ['name'],
      repository: ['name'],
      repository_redirect: ['name'],
      user: ['username'],
    },
  },
  {
    why: 'a document compared with the very text read from it a moment before, to see that nobody else wrote it',
    columns: {
      ci_environment: ['allowed_approver_ids'],
      passkey_credential: ['passkey'],
      protected_branch: ['allowed_push_user_ids'],
      protected_tag: ['allowed_user_ids'],
    },
  },
  {
    why: 'the comparison only narrows down the rows, and the code looks at each',
    columns: {
      import_task: ['source_url'],
      mirror: ['url'],
      release_asset: ['attestation'],
      webhook: ['url'],
    },
  },
];

// `gt` and `lt` are the cursor of a listing and have to agree with its
// `ORDER BY`, which is the collation's.
const COMPARISONS = 'eq|ne|is_in|is_not_in|starts_with|ends_with|contains|like|not_like';

const root = process.cwd();
const crates = path.join(root, 'crates');
const home = path.join(crates, 'rg-db', 'src', 'exact.rs');
const ops = path.join(crates, 'rg-db', 'src', 'ops') + path.sep;
const failures = [];

const variant = (field) =>
  field
    .split('_')
    .map((part) => part[0].toUpperCase() + part.slice(1))
    .join('');

const entities = path.join(crates, 'rg-db', 'src', 'entities');
const columns = new Map();
for (const file of readdirSync(entities).sort()) {
  if (!file.endsWith('.rs') || file === 'mod.rs') continue;
  const entity = file.slice(0, -'.rs'.length);
  const model = rustStructBody(readFileSync(path.join(entities, file), 'utf8'), 'Model');
  if (model === null) {
    failures.push(`${path.join('crates/rg-db/src/entities', file)} has no \`Model\` this check can read`);
    continue;
  }
  for (const [, field] of model.matchAll(/\bpub\s+(\w+)\s*:\s*(?:Option\s*<\s*)?String\b/g)) {
    columns.set(`${entity}::${variant(field)}`, `${entity}.${field}`);
  }
}

const texts = new Set(columns.values());
const compares = new Map();
for (const { columns: listed } of COMPARED_AS_IT_IS) {
  for (const [entity, fields] of Object.entries(listed)) {
    for (const field of fields) {
      const name = `${entity}.${field}`;
      if (!texts.has(name)) {
        failures.push(`${name} is listed here and no entity has it: correct the list`);
      }
      if (compares.has(name)) failures.push(`${name} is listed here twice`);
      compares.set(name, 0);
    }
  }
}

// `package::Column::Name`, `package::Column::Name.into_expr()` and
// `Expr::col((package::Entity, package::Column::Name))` are the same column.
const compared = new RegExp(
  String.raw`(?:\b(\w+)\s*::\s*)?\bColumn\s*::\s*(\w+)[\s)]*(?:\.\s*into_(?:simple_)?expr\s*\(\s*\)\s*)?\.\s*(${COMPARISONS})\s*\(`,
  'g',
);

let through = 0;
for (const [file, source] of loadProductionRust(crates)) {
  // A `mod x_tests` is a test behind a `cfg` that is not in the file itself.
  if (file === home || file.endsWith('_tests.rs')) continue;
  through += !file.startsWith(ops)
    ? 0
    : [...source.matchAll(/\bexact\s*::\s*(?:eq|is_in|may_\w+|taken_for)\s*\(/g)].length;
  // A bare `Column::X` is the column of the entity whose `Column` is imported,
  // for the file or for one function; an alias stands for its module.
  const imported = new Set();
  const aliases = new Map();
  for (const [, tree] of source.matchAll(/\buse\s+(?:crate|rg_db)\s*::\s*entities\s*::\s*([^;]+);/g)) {
    for (const [, entity] of tree.matchAll(/\b([a-z]\w*)\s*::\s*(?:\{[^}]*\bColumn\b|Column\b)/g)) {
      imported.add(entity);
    }
    for (const [, entity, alias] of tree.matchAll(/\b([a-z]\w*)\s+as\s+([a-z]\w*)/g)) {
      aliases.set(alias, entity);
    }
    for (const [, entity, alias] of tree.matchAll(
      /\b([a-z]\w*)\s*::\s*\{[^}]*\bself\s+as\s+([a-z]\w*)/g,
    )) {
      aliases.set(alias, entity);
    }
  }
  for (const [, entity] of source.matchAll(/\buse\s+(?:super\s*::\s*)?([a-z]\w*)\s*::\s*(?:\{[^}]*\bColumn\b|Column\b)/g)) {
    imported.add(entity);
  }
  for (const match of source.matchAll(compared)) {
    const [, prefix, column, how] = match;
    const owners = prefix ? [aliases.get(prefix) ?? prefix] : [...imported];
    const names = owners.map((entity) => columns.get(`${entity}::${column}`)).filter(Boolean);
    for (const known of names) if (compares.has(known)) compares.set(known, compares.get(known) + 1);
    const name = names.find((candidate) => !compares.has(candidate));
    if (!name) continue;
    const line = source.slice(0, match.index).split('\n').length;
    failures.push(
      `${path.relative(root, file)}:${line}: \`${name}\` is compared with \`.${how}(\`, which on ` +
        'MySQL takes another name for this one. Ask through `rg_db::exact` instead, and give the ' +
        'column a case-sensitive collation there; or say in `COMPARED_AS_IT_IS` why it has no double.',
    );
  }
}

for (const [name, times] of compares) {
  if (times === 0 && texts.has(name)) {
    failures.push(`${name} is listed here and nothing compares it: take it off the list`);
  }
}

if (through === 0) {
  failures.push(
    'nothing in rg-db/src/ops asks through `rg_db::exact`, so this check saw nothing. ' +
      'Fix the path, not the code.',
  );
}

if (failures.length > 0) {
  console.error('exact name comparison contract failed:');
  for (const failure of failures) console.error(`- ${failure}`);
  process.exit(1);
}
console.log(
  `exact name comparison contract ok (${texts.size} text columns, ${compares.size} compared as they are, ${through} comparisons in rg-db ask through rg_db::exact)`,
);
