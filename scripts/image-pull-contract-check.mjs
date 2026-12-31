#!/usr/bin/env node

// A registry that does not answer must not read as a failed test.
//
// Why this exists: codeberg.org answered one `docker run` of the live import
// step with a TLS handshake timeout. The script that starts the server failed,
// `eval "$(…)"` dropped its exit code, and the import test ran against the
// Gitea of the round before, already removed — so the run of `main` was red with
// an import test that had nothing wrong with it (card_8df2811e1bdd).
//
// What is asserted, by running the real files against a `docker` that fails on
// demand:
//   1. `scripts/docker-pull.sh` waits out a short outage, names the image after
//      a long one, asks for nothing the daemon has, and is silent on stdout. It
//      ends a pull that hangs, on a machine without `timeout` (macOS) as well;
//   2. the step of regression.yml that runs the live import tests, taken from
//      the workflow as the runner would take it, goes on after one failed pull,
//      and stops before the test when the server could not be started;
// and, by reading them, that
//   3. no workflow step and no script evaluates `eval "$(…)"`, which goes on
//      when the command inside it failed.

import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, readFileSync, readdirSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { scratchDir } from './lib/scratch-dir.mjs';
import { shellCodeOnly } from './lib/shell-source.mjs';
import { parseWorkflowFile, selectWorkflowParser, workflowJobRuns } from './lib/workflow.mjs';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const failures = [];

function expect(condition, message, output = '') {
  if (!condition) failures.push(output ? `${message}\n${output.trim().replace(/^/gm, '    ')}` : message);
}

// ── The stand: programs that write down what they were asked ──

// `docker pull` of an image holding $FAIL_IMAGE fails $FAIL_TIMES times, and one of
// $HANG_IMAGE does not end by itself.
const DOCKER = `#!/usr/bin/env bash
echo "docker $*" >>"$STAND/calls"
case "$1" in
  image) grep -qxF "$3" "$STAND/present" 2>/dev/null; exit ;;
  pull)
    image="\${!#}"
    if [ "$image" = "$HANG_IMAGE" ]; then exec /bin/sleep 60; fi
    if [ -n "$FAIL_IMAGE" ] && [[ "$image" == *"$FAIL_IMAGE"* ]]; then
      failed="$(cat "$STAND/failed" 2>/dev/null || echo 0)"
      if [ "$failed" -lt "$FAIL_TIMES" ]; then
        echo $((failed + 1)) >"$STAND/failed"
        echo "net/http: TLS handshake timeout" >&2
        exit 1
      fi
    fi
    echo "$image"
    echo "$image" >>"$STAND/present" ;;
  run)
    if [ -n "$FAIL_RUN" ] && [[ "$*" == *"$FAIL_RUN"* ]]; then
      echo "no space left on device" >&2
      exit 125
    fi ;;
  exec) echo a-token ;;
esac
`;
// What the seeding script reads out of the answers: an id, and the label `bug`.
const CURL = `#!/usr/bin/env bash
case "$*" in
  *"-o /dev/null"*) ;;
  *GET*/labels*) echo '[{"id":1,"name":"bug"}]' ;;
  *) echo '{"id":1}' ;;
esac
`;
const CARGO = `#!/usr/bin/env bash
echo "cargo $PLOMBIR_GIT_TEST_GITEA_URL $PLOMBIR_GIT_TEST_GITEA_TOKEN" >>"$STAND/calls"
`;
const SLEEP = `#!/usr/bin/env bash
echo "sleep $*" >>"$STAND/calls"
`;
const NOTHING = '#!/usr/bin/env bash\n';

// What `scripts/docker-pull.sh` and the programs above need of the machine.
const TOOLS = ['bash', 'cat', 'grep'];

function onPath(name) {
  const found = process.env.PATH.split(delimiter).map((at) => join(at, name)).find((file) => existsSync(file));
  if (!found) throw new Error(`${name} is not on the PATH`);
  return found;
}

// Without `timeout` there is nothing on the PATH but the stand and TOOLS.
function stand({ hasTimeout = true } = {}) {
  const directory = scratchDir(join(tmpdir(), 'plombir-git-image-pull-'));
  const bin = join(directory, 'bin');
  mkdirSync(bin);
  const programs = { docker: DOCKER, curl: CURL, cargo: CARGO, sleep: SLEEP, git: NOTHING };
  for (const [name, body] of Object.entries(programs)) {
    writeFileSync(join(bin, name), body);
    chmodSync(join(bin, name), 0o755);
  }
  if (!hasTimeout) {
    for (const name of TOOLS) symlinkSync(onPath(name), join(bin, name));
  }
  return {
    has(image) {
      writeFileSync(join(directory, 'present'), `${image}\n`);
    },
    run(args, { failImage = '', failTimes = 0, failRun = '', hangImage = '' } = {}) {
      const result = spawnSync('bash', args, {
        cwd: root,
        encoding: 'utf8',
        timeout: 60_000,
        env: {
          ...process.env,
          PATH: hasTimeout ? `${bin}:${process.env.PATH}` : bin,
          STAND: directory,
          FAIL_IMAGE: failImage,
          FAIL_TIMES: String(failTimes),
          FAIL_RUN: failRun,
          HANG_IMAGE: hangImage,
          DOCKER_PULL_ATTEMPT_SECS: hangImage ? '1' : '',
          GITEA_LIVE_IMAGE: '',
        },
      });
      const calls = join(directory, 'calls');
      return {
        status: result.status,
        stdout: result.stdout ?? '',
        output: `${result.stdout ?? ''}${result.stderr ?? ''}`,
        calls: existsSync(calls) ? readFileSync(calls, 'utf8').trim().split('\n') : [],
      };
    },
  };
}

const count = (calls, start) => calls.filter((call) => call.startsWith(start)).length;

// ── 1. The helper ──
const PULL = 'scripts/docker-pull.sh';
const IMAGE = 'registry.example/forge:1';
for (const [hasTimeout, where] of [[true, ''], [false, ' without `timeout`']]) {
  const helper = `${PULL}${where}`;
  const once = stand({ hasTimeout }).run([PULL, IMAGE], { failImage: IMAGE, failTimes: 1 });
  expect(once.status === 0, `${helper} gives up after one failed pull`, once.output);
  expect(count(once.calls, 'docker pull') === 2, `${helper} does not pull again after one failure`, once.calls.join('\n'));
  // The pause, not the seconds in which a pull is looked at.
  expect(count(once.calls, 'sleep 5') === 1, `${helper} asks again without waiting`, once.calls.join('\n'));
  expect(once.stdout === '', `${helper} writes to stdout, which its callers evaluate`, once.stdout);

  const never = stand({ hasTimeout }).run([PULL, IMAGE, 'other:1'], { failImage: IMAGE, failTimes: 1000 });
  expect(never.status === 1, `${helper} succeeds without the image (exit ${never.status})`, never.output);
  expect(
    never.output.includes(`${IMAGE} could not be pulled`) && never.output.includes('TLS handshake timeout'),
    `${helper} does not name the image and what docker said of it`,
    never.output,
  );

  const hangs = stand({ hasTimeout }).run([PULL, IMAGE], { hangImage: IMAGE });
  expect(
    hangs.status === 1 && count(hangs.calls, 'docker pull') === 4 && hangs.output.includes(`${IMAGE} could not be pulled`),
    `${helper} does not end a pull that hangs (exit ${hangs.status})`,
    hangs.output,
  );

  const local = stand({ hasTimeout });
  local.has(IMAGE);
  const kept = local.run([PULL, IMAGE], { failImage: IMAGE, failTimes: 1000 });
  expect(
    kept.status === 0 && count(kept.calls, 'docker pull') === 0,
    `${helper} asks the registry for an image the daemon has`,
    kept.output,
  );
}

// ── 2 + 3. The workflows ──
const { parser, missing } = selectWorkflowParser();
const liveSteps = [];
if (!parser) {
  failures.push(`no YAML parser available (tried ${missing.join(', ')}) — the workflows cannot be read as documents`);
} else {
  const EVALUATED = /\beval\b[^\n;#|&]*(\$\(|`)/;
  const CURE = 'take the output into a variable first (`out="$(…)"`, then `eval "${out}"`): `eval "$(…)"` goes on when the command failed';
  let read = 0;
  const workflows = '.github/workflows';
  for (const name of readdirSync(join(root, workflows)).filter((file) => /\.ya?ml$/.test(file))) {
    const parsed = parseWorkflowFile(parser, join(root, workflows, name));
    if (!parsed.ok || !parsed.jobs) {
      failures.push(`${workflows}/${name} could not be read as a workflow`);
      continue;
    }
    for (const [job, definition] of Object.entries(parsed.jobs)) {
      for (const run of workflowJobRuns(definition).runs) {
        read += 1;
        const code = shellCodeOnly(run);
        if (EVALUATED.test(code)) failures.push(`${workflows}/${name}: a step of \`${job}\` — ${CURE}`);
        if (code.includes('gitea-import-live.sh up')) liveSteps.push(run);
      }
    }
  }
  expect(read >= 20, `only ${read} workflow steps read — the reader is broken, not the steps`);
  for (const name of readdirSync(join(root, 'scripts'), { recursive: true }).filter((file) => file.endsWith('.sh'))) {
    const code = shellCodeOnly(readFileSync(join(root, 'scripts', name), 'utf8'));
    if (EVALUATED.test(code)) failures.push(`scripts/${name} — ${CURE}`);
  }
  for (const known of ['eval "$(some command)"', 'eval -- "$(some command)"', 'eval "export A=$(some command)"']) {
    expect(EVALUATED.test(known), `the reader of \`eval "$(…)"\` does not know \`${known}\``);
  }
  expect(!EVALUATED.test('eval "${seeded}"; out="$(some command)"'), 'the reader of `eval "$(…)"` takes a safe `eval` for one');
  expect(liveSteps.length === 1, `${liveSteps.length} workflow steps start scripts/gitea-import-live.sh; this check knows one`);
}

if (liveSteps.length === 1) {
  // A step without `shell:` runs as the runner runs it: `bash -e <file>`.
  const step = (options) => {
    const directory = scratchDir(join(tmpdir(), 'plombir-git-image-pull-step-'));
    const file = join(directory, 'step.sh');
    writeFileSync(file, liveSteps[0]);
    return stand().run(['-e', file], options);
  };
  const tested = (calls) => calls.filter((call) => call.startsWith('cargo '));
  const TEST = 'cargo http://127.0.0.1:13000 a-token';

  const well = step({});
  expect(
    well.status === 0 && tested(well.calls).join() === [TEST, TEST].join(),
    'the live import step does not test both servers when nothing fails',
    `${well.output}\n${well.calls.join('\n')}`,
  );
  const once = step({ failImage: 'forgejo', failTimes: 1 });
  expect(
    once.status === 0 && tested(once.calls).length === 2,
    'the live import step does not outlive one failed pull',
    once.output,
  );
  for (const [what, options, said] of [
    ['its image cannot be pulled', { failImage: 'forgejo', failTimes: 1000 }, /forgejo\S* could not be pulled/],
    ['its container cannot be started', { failRun: 'forgejo' }, /no space left on device/],
  ]) {
    const broken = step(options);
    expect(broken.status !== 0, `the live import step is green when Forgejo is missing: ${what}`, broken.output);
    expect(
      tested(broken.calls).length === 1,
      `the live import test runs without its server when ${what}`,
      broken.calls.join('\n'),
    );
    expect(said.test(broken.output), `the live import step does not say that ${what}`, broken.output);
  }
}

if (failures.length > 0) {
  console.error(`❌ ${failures.length} problem(s) with how CI pulls images:\n`);
  for (const failure of failures) console.error(`  - ${failure}`);
  process.exit(1);
}
console.log('✅ image pulls: an outage of a registry is waited out or named, and no test runs without its server');
