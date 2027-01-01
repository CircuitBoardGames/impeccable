/**
 * .forgejo/gate.py holds skill/ and every generated copy of it to one linux-x64 digest that is not upstream's: a
 * single copy that names upstream's lets its launcher put upstream's engine over the fork's in the shared cache.
 * Each case is a scratch repository with the files that the gate reads, and a made-up digest for the fork's engine.
 */
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SUMS = 'scripts/engine-checksums.txt';
const COPIES = ['.agent', '.agents', '.claude', '.cursor', '.devin', '.dsh', '.gemini', '.github', '.hermes', '.kiro', '.omp', '.opencode', '.pi',
  '.qoder', '.rovodev', '.trae', '.trae-cn', '.veto', '.vibe', 'cursor-plugin', 'plugin'].map(d => `${d}/skills/impeccable`);
const ALL = ['skill', 'workspace/custom-skills/impeccable', ...COPIES];
const VERSION = fs.readFileSync(path.join(ROOT, 'skill/scripts/VERSION'), 'utf8').trim();
const UPSTREAM = fs.readFileSync(path.join(ROOT, '.forgejo/upstream-engine.txt'), 'utf8').trim().split(' ')[2];
const OURS = 'ab'.repeat(32);

/** The gate's exit code and output for the tree in which copy D names the digests that edit(D) gives (default: ours). */
function gate(t, edit = () => undefined) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'impeccable-gate-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  for (const f of ['.forgejo', 'plugin/agents', 'plugin/skills/impeccable/SKILL.md', 'plugin/skills/impeccable/reference/visualize.md', 'scripts/release.mjs'])
    fs.cpSync(path.join(ROOT, f), path.join(dir, f), { recursive: true });
  for (const d of ALL) for (const f of ['scripts/VERSION', SUMS]) fs.cpSync(path.join(ROOT, d, f), path.join(dir, d, f));
  const git = (...a) => execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@t', ...a], { cwd: dir, encoding: 'utf8' }).trim();
  git('init', '-q'); git('add', '-A', '-f'); git('commit', '-qm', 'the engine is built from this');
  const record = `# fork engine: engine-v${VERSION}-hub1 built from ${git('rev-parse', 'HEAD')}\n`;
  for (const d of ALL) {
    const rest = fs.readFileSync(path.join(dir, d, SUMS), 'utf8').split('\n').filter(l => l && !/^# fork engine:| impeccable-linux-x64 /.test(l));
    const named = edit(d) ?? [OURS];
    fs.writeFileSync(path.join(dir, d, SUMS), [...rest, ...named.map(x => `${VERSION} impeccable-linux-x64 ${x}`), record].join('\n'));
  }
  const r = spawnSync('python3', ['.forgejo/gate.py'], { cwd: dir, encoding: 'utf8' });
  return { code: r.status, out: r.stdout + r.stderr };
}

test('the list of copies here is the one that is tracked', { skip: fs.existsSync(path.join(ROOT, '.git')) ? false : 'not a git checkout' }, () => {
  const tracked = execFileSync('git', ['ls-files', '*' + SUMS], { cwd: ROOT, encoding: 'utf8' }).trim().split('\n');
  assert.deepEqual(tracked.sort(), ALL.map(d => `${d}/${SUMS}`).sort());
});

test('the gate is green when every copy names the one digest of the fork', t => {
  const { code, out } = gate(t);
  assert.equal(code, 0, out);
});

test('the gate is red for upstream\'s digest everywhere, and for none', t => {
  for (const named of [[UPSTREAM], [UPSTREAM.toUpperCase()], []]) {
    const { code, out } = gate(t, () => named);
    assert.equal(code, 1, out);
    assert.match(out, /^skill\/scripts\/engine-checksums\.txt: impeccable-linux-x64 of .* must be the digest of the engine that this fork built/m);
  }
});

for (const d of ['.claude/skills/impeccable', 'plugin/skills/impeccable', 'workspace/custom-skills/impeccable']) {
  for (const [what, named] of [['upstream\'s digest', [UPSTREAM]], ['another', ['cd'.repeat(32)]], ['none', []], ['two', [OURS, UPSTREAM]]]) {
    test(`the gate is red when only ${d} names ${what}`, t => {
      const { code, out } = gate(t, x => (x === d ? named : undefined));
      assert.equal(code, 1, out);
      const said = out.split('\n').filter(l => l.includes(SUMS + ':'));
      assert.equal(said.length, 1, out);
      assert.ok(said[0].startsWith(`${d}/${SUMS}: names `), out);
    });
  }
}
