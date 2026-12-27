// Run with node crates/frag-server/tests/admin-policy.mjs.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('../assets/admin.html', import.meta.url), 'utf8');
const section = (start, end) => html.slice(html.indexOf(start), html.indexOf(end, html.indexOf(start)));

test('scoped admin preserves workspace policy and other rules', async () => {
  const elements = {};
  const $ = id => elements[id] ??= { classList: { toggle() {} } };
  const state = { me: { role: 'admin', workspace_id: 'eng' } };
  const old = { name: 'one', pattern: 'a' };
  let fail = false;
  const writes = [];
  const apiFetch = async (_, options) => {
    if (options) return writes.push(options.body);
    if (fail) throw new Error('offline');
    return { workspaces: [{ id: 'eng', secret_policy: 'redact', auto_publish: 'manual', extra_patterns: [old] }] };
  };
  const ui = Function('state', '$', 'apiFetch', `
    const toast = () => {}, esc = String, pickArray = res => res.workspaces;
    const localStorage = { setItem() {} }, updateWorkspaceLabels = () => {};
    ${section('function isGlobalAdmin()', 'function currentUser()')}
    ${section('async function loadWorkspaces()', 'function updateWorkspaceLabels()')}
    ${section('function loadedPolicy()', 'async function loadTokens()')}
    return { loadWorkspaces, loadFirewallView, addCustomRule, saveWorkspacePolicy };
  `)(state, $, apiFetch);
  await ui.loadWorkspaces();
  await ui.loadFirewallView();
  $('custom-rx-name').value = 'two';
  $('custom-rx-pat').value = 'b';
  await ui.addCustomRule();
  assert.deepEqual(writes, [{ extra_patterns: [old, { name: 'two', pattern: 'b' }] }]);
  $('fw-policy-sel').value = 'strict';
  await ui.saveWorkspacePolicy();
  assert.deepEqual(writes[1], { secret_policy: 'strict' });
  fail = true;
  await ui.loadWorkspaces();
  await ui.loadFirewallView();
  await ui.saveWorkspacePolicy();
  assert.equal($('fw-save-policy-btn').disabled, true);
  assert.equal(writes.length, 2);
});
