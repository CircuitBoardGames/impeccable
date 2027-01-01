import assert from 'node:assert/strict';
import { test } from 'node:test';
import fs from 'node:fs';
import path from 'node:path';
import { allCases, buildInvocation, stageWorkspace } from './lib.mjs';
import contextCases from './cases/context.mjs';

const opts = { impl: 'bin', bin: '/test/impeccable', ws: '/test/workspace', isolatedHome: '/test/home' };

test('every oracle verb disables personal taste by default', () => {
  for (const verb of ['context', 'detect', 'doctor', 'taste-refresh']) {
    const { env } = buildInvocation({ verb }, opts);
    assert.equal(env.IMPECCABLE_NO_TASTE, '1');
  }
});

test('the taste case explicitly enables only its isolated copy', () => {
  const tasteCase = contextCases.find(c => c.id === 'context-taste-ready');
  const { env } = buildInvocation(tasteCase, opts);
  assert.equal(env.IMPECCABLE_NO_TASTE, undefined);
  assert.equal(env.IMPECCABLE_HOME, '/test/workspace/.oracle-taste');
});

// The home is beside the workspace unless a case says `homeInside`. Upstream's cases write to `.oracle-home` in the workspace:
// without that word the engine never sees what they wrote, and the golden records another case (or nothing at all).
test('a case that writes or lists files of .oracle-home has its home there', async () => {
  const lost = [];
  let inside = 0;
  for (const c of await allCases()) {
    if (c.homeInside) { inside++; continue; }
    // Such a case names the folder to the engine itself.
    if (JSON.stringify([c.env, ...(c.steps || []).map(s => s.env)]).includes('.oracle-home')) continue;
    const lists = (c.files || []).some(f => f.startsWith('.oracle-home'));
    const source = [c, ...(c.steps || [])].map(s => String(s.setup || '')).join('\n');
    const ws = stageWorkspace(c.workspace);
    try {
      // A step's setup may need what an earlier step made, so only its text is read.
      if (typeof c.setup === 'function') c.setup(ws);
      if (lists || source.includes('oracle-home') || fs.existsSync(path.join(ws, '.oracle-home'))) lost.push(c.id);
    } finally {
      fs.rmSync(ws, { recursive: true, force: true });
    }
  }
  assert.ok(inside > 20, `only ${inside} cases with homeInside were seen`);
  assert.deepEqual(lost, []);
});
