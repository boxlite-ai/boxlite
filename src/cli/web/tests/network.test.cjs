// Run with node --test src/cli/web/tests/network.test.cjs after make _ensure-apps-deps.
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { createRequire } = require('node:module');
const { JSDOM } = createRequire(join(__dirname, '../../../../apps/package.json'))('jsdom');

const source = name => readFileSync(join(__dirname, '..', name), 'utf8');
const tick = () => new Promise(resolve => setImmediate(resolve));

async function consolePage(t, outbound, options = {}) {
  const { window } = new JSDOM(source('index.html'), {
    url: 'http://localhost/#/' + (options.route || 'boxes/demo/network'),
    runScripts: 'outside-only',
  });
  t.after(() => window.close());
  const writes = [];
  const network = { outbound, inbound: { mode: 'disabled' } };
  window.fetch = async (path, { method, body }) => {
    if (path === '/ui/session') return Response.json({ signed_in: true });
    if (path === '/v1/images') return Response.json({ images: [] });
    if (method === 'GET') return Response.json({ box_id: 'demo', status: 'running', network });
    const direction = path.split('/').pop();
    const policy = body && JSON.parse(body);
    writes.push({ path, policy });
    if (options.reject?.(direction, policy)) {
      return Response.json({ error: { message: 'rejected' } }, { status: 400 });
    }
    if (method === 'PUT') network[direction] = policy;
    return Response.json({ box_id: 'demo' });
  };
  window.eval(source('app.js'));
  await tick();
  const get = selector => window.document.querySelector(selector);
  function input(selector, value) {
    const el = get(selector);
    el.value = value;
    el.dispatchEvent(new window.Event('input', { bubbles: true }));
    el.dispatchEvent(new window.Event('change', { bubbles: true }));
  }
  async function click(selector = '#main button.primary') {
    get(selector).click();
    await tick();
  }
  return { writes, get, input, click };
}

test('an allow edit keeps saved denials', async t => {
  const { input, click, writes } = await consolePage(t, {
    mode: 'enabled', allow_net: ['example.org'], deny_net: ['blocked.example.org'],
  });
  input('#out-allow', 'example.net');
  await click();
  assert.deepEqual(writes, [{
    path: '/v1/boxes/demo/network/outbound',
    policy: { mode: 'enabled', allow_net: ['example.net'], deny_net: ['blocked.example.org'] },
  }]);
});

test('a stored port marker never clears a live denial without consent', async t => {
  const out = { mode: 'enabled', allow_net: ['example.org:443'], deny_net: [] };
  let live = ['blocked.example.org'];
  const { input, click, writes } = await consolePage(t, out, {
    reject(direction, policy) {
      if (live.length && !policy.deny_net) return true;
      live = policy.deny_net || [];
      return false;
    },
  });
  await click();
  assert.equal(writes.length, 0);
  input('#out-allow', 'example.org:8443');
  await click();
  assert.equal(writes.length, 1);
  assert.equal('deny_net' in writes[0].policy, false);
  assert.deepEqual(live, ['blocked.example.org']);
  await click('#clear-deny');
  await click();
  assert.deepEqual(writes[1].policy.deny_net, []);
  assert.deepEqual(live, []);
  input('#out-allow', 'example.org:443');
  await click();
  assert.equal('deny_net' in writes[2].policy, false);
});

test('clear is explicit even on an empty saved list and consumed on failure', async t => {
  const out = { mode: 'enabled', allow_net: [] };
  const { click, input, writes } = await consolePage(t, out, { reject: () => true });
  await click('#clear-deny');
  await click();
  assert.deepEqual(writes[0].policy.deny_net, []);
  input('#out-mode', 'disabled');
  await click();
  assert.equal('deny_net' in writes[1].policy, false);
});

test('editing historical port text requires deliberate replacement', async t => {
  const out = { mode: 'enabled', allow_net: ['api.example.com:8443'] };
  const { get, input, click, writes } = await consolePage(t, out);
  assert.equal(get('#out-allow').value, '');
  await click('#replace-out');
  await click();
  assert.equal(writes.length, 0);
  input('#out-mode', 'allow');
  input('#out-allow', out.allow_net[0]);
  await click('#cancel-network');
  assert.equal(writes.length, 0);
  await click('#replace-out');
  input('#out-mode', 'allow');
  input('#out-allow', out.allow_net[0]);
  await click();
  assert.equal(writes.length, 1);
  assert.deepEqual(writes[0].policy, out);
});

test('a failed inbound change does not replay a successful outbound clear', async t => {
  const out = { mode: 'enabled', allow_net: [], deny_net: ['example.org'] };
  const { get, input, click, writes } = await consolePage(t, out, { reject: dir => dir === 'inbound' });
  input('#in-mode', 'enabled');
  await click('#clear-deny');
  await click();
  assert.equal(get('#out-deny').value, '');
  assert.match(get('#main [role=status]').textContent, /Outbound: saved.*Inbound: rejected/);
  input('#in-mode', 'enabled');
  await click();
  assert.deepEqual(writes.map(w => w.path.split('/').pop()), ['outbound', 'inbound', 'inbound']);
});

test('disabled mode and re-enable preserve denials and blank text cannot clear them', async t => {
  const out = { mode: 'enabled', allow_net: [], deny_net: ['example.org'] };
  const { input, click, writes } = await consolePage(t, out);
  for (const value of ['', ',', 'a,,b']) {
    input('#out-deny', value);
    await click();
    assert.equal(writes.length, 0);
  }
  input('#out-deny', 'example.org');
  for (const mode of ['disabled', 'enabled']) {
    input('#out-mode', mode);
    await click();
    assert.deepEqual(writes.at(-1).policy, { ...out, mode });
  }
});

test('surrounding whitespace in saved rules cannot trigger an outbound write', async t => {
  for (const out of [
    { mode: 'enabled', allow_net: [' example.org '] },
    { mode: 'enabled', allow_net: [], deny_net: [' example.org:443 '] },
  ]) {
    const { input, click, writes } = await consolePage(t, out);
    await click();
    assert.equal(writes.length, 0);
    input('#in-mode', 'enabled');
    await click();
    assert.deepEqual(writes.map(w => w.path), ['/v1/boxes/demo/network/inbound']);
  }
});

test('missing or invalid outbound details allow only inbound edits', async t => {
  for (const out of [undefined, { mode: 'enabled', allow_net: [], deny_net: null }]) {
    const { input, click, get, writes } = await consolePage(t, out);
    assert.equal(get('#out-mode'), null);
    input('#in-mode', 'enabled');
    await click();
    assert.deepEqual(writes.map(w => w.path), ['/v1/boxes/demo/network/inbound']);
  }
});

test('creation and preview use the same list and reject empty tokens', async t => {
  const { get, input, click, writes } = await consolePage(t, undefined, { route: 'new' });
  input('#deny', 'example.org,,bad');
  await click();
  assert.equal(writes.length, 0);
  input('#deny', '*.example.org, [2001:db8::1]:53');
  assert.match(get('pre.term').textContent, /--deny-net '\*\.example\.org'.*--deny-net '\[2001:db8::1\]:53'/s);
  await click();
  assert.deepEqual(writes[0].policy.network.outbound.deny_net, ['*.example.org', '[2001:db8::1]:53']);
});
