// Builds dev/preview.html: the real panel with made-up data, for a normal browser.
//   node dev/preview.mjs && open dev/preview.html
// Add #settings, #usage, #approve, #menubar, #today or #inbox to the address, plus -dark for dark mode.
import { readFileSync, writeFileSync } from 'node:fs';

const now = Date.now() / 1000;
const session = o => ({ path: '/Users/me/projects/' + o.project, todos: [], step: '', tokens: 48200, files: 3,
  started: '10:12', log: [], pending_cmd: null, terminal: null, approvals: [], jump: true, stuck: false, quiet_for: 0, ...o });
const todos = (done, ...labels) => labels.map((label, i) => ({ label, done: i < done }));
const icon = (id, name, hidden, more = {}) => ({ id, name, icon: null, hidden, watchable: false, watched: false, ...more });
const usage = [
  { agent: 'codex', connected: true, tokens_today: null, note: '', windows: [
    { label: '5 hours', used_percent: 29, resets_at: now + 9000 }, { label: 'Week', used_percent: 20, resets_at: now + 400000 }],
    accounts: [
      { name: 'personal', plan: 'plus', active: false, windows: [{ label: '5 hours', used_percent: 0, resets_at: 0 }, { label: 'Week', used_percent: 62, resets_at: now + 200000 }] },
      { name: 'work', plan: 'team', active: true, windows: [
        { label: '5 hours', used_percent: 29, resets_at: now + 9000 }, { label: 'Week', used_percent: 20, resets_at: now + 400000 }] }] },
  { agent: 'claude', connected: true, tokens_today: null, note: '', windows: [
    { label: '5 hours', used_percent: 54, resets_at: now + 5400 }, { label: 'Week', used_percent: 38, resets_at: now + 300000 }] },
  { agent: 'qwen', connected: true, windows: [], tokens_today: 3200000, note: 'Qwen records tokens but no usage limits.' }];
const run = (agent, project, task, elapsed, time, status = 'done') => ({ agent, project, task, elapsed, time, status });
const replies = {
  get_settings: { launch: true, menubar: 'status', poll: 2, paused: false, notify_done: true, notify_input: true, notify_error: true,
    notify_stuck: true, notify_conflict: true, stuck_minutes: 10, sound: false, approvals: true, shortcuts: true, rules: true,
    agents: { claude: true, codex: true, gemini: true, qwen: true } },
  get_inbox: [
    { id: 1, kind: 'conflict', session: 'codex:2', agent: 'codex', project: 'api', task: 'Add pagination to the orders endpoint',
      detail: 'Claude Code and Codex CLI both edited src/app.ts', at: now - 90, jump: true },
    { id: 2, kind: 'done', session: 'claude:4', agent: 'claude', project: 'web-shop', task: 'Add the discount field',
      detail: '', at: now - 540, jump: false }],
  get_sessions: [
    session({ id: 'claude:1', agent: 'claude', model: 'opus', project: 'web-shop', task: 'Fix the cart total rounding', status: 'waiting', elapsed: 80,
      approvals: [{ id: '1', tool: 'Bash', detail: 'npm run test\n# Run the cart tests', truncated: false, rule: 'npm run test' }] }),
    session({ id: 'codex:2', agent: 'codex', model: 'gpt-codex', project: 'api', task: 'Add pagination to the orders endpoint', status: 'working',
      step: 'Editing orders.rs', elapsed: 260 }),
    session({ id: 'claude:3', agent: 'claude', model: 'sonnet', project: 'docs-site', task: 'Write the migration guide', status: 'working',
      step: 'Drafting step 3', elapsed: 415, todos: todos(2, 'Outline', 'Breaking changes', 'Upgrade steps', 'Examples') }),
    session({ id: 'codex:4', agent: 'codex', model: 'gpt-codex', project: 'kitcutbar', task: 'Tidy the release notes', status: 'idle', elapsed: 300 }),
    session({ id: 'qwen:5', agent: 'qwen', model: 'qwen3-coder', project: 'blog', task: 'Rewrite the about page', status: 'idle', elapsed: 1500, jump: false })],
  get_history: [], get_usage: usage, get_rules: [{ id: '1', path: '/Users/me/projects/web-shop', command: 'npm run test', uses: 4 }],
  hook_status: { installed: true, files: [] }, qwen_hook_status: { installed: true, files: [] },
  menubar_state: { trusted: true, enabled: true, revealed: false, profiles: [{ name: 'Work', active: true }, { name: 'Recording', active: false }],
    items: [icon('a', 'Cloud Drive', true), icon('b', 'VPN', true, { watchable: true, watched: true }), icon('c', 'Clipboard', true),
      icon('d', 'Calendar', false), icon('e', 'Music', false)] },
  daily_summary: { date: 'today', finished: 4, failed: 1, seconds: 7800,
    by_agent: [{ agent: 'claude', count: 3, seconds: 5400 }, { agent: 'codex', count: 2, seconds: 2400 }],
    items: [run('claude', 'web-shop', 'Add the discount field', 1260, '14:20'), run('codex', 'api', 'Speed up the search query', 1500, '13:05'),
      run('claude', 'docs-site', 'Fix broken links', 540, '11:40'), run('codex', 'api', 'Upgrade the database driver', 900, '10:55', 'error'),
      run('claude', 'web-shop', 'Refactor the checkout form', 3600, '10:02')] },
};
const stub = `<script>
const R=${JSON.stringify(replies).replaceAll('<', '\\u003c')}, [view,dark]=location.hash.slice(1).split('-');
localStorage.setItem('kitcutbar-usage-open',view==='usage'?'1':'0');
localStorage.setItem('kitcutbar-theme',dark?'dark':'light');
window.__TAURI__={core:{invoke:async(c,a)=>{
  if(c==='inbox_dismiss')return R.get_inbox=R.get_inbox.filter(x=>x.id!==a.id);
  if(c==='inbox_clear')return R.get_inbox=[];
  return R[c];
}},event:{listen:async()=>{}}};
addEventListener('hashchange',()=>location.reload());
addEventListener('load',()=>setTimeout(()=>{
  const press=q=>document.querySelector(q)?.click();
  if(view==='inbox')press('[data-tab="active"]');
  if(view==='settings')press('[data-action="settings"]');
  if(view==='approve')press('[data-action="approval"]');
  if(view==='menubar')press('[data-tab="menubar"]');
  if(view==='today'){press('[data-tab="history"]');setTimeout(()=>press('[data-mode="today"]'),100)}
},200));
</script>
`;
const page = readFileSync(new URL('../ui/index.html', import.meta.url), 'utf8');
const at = page.indexOf('<script>');
writeFileSync(new URL('preview.html', import.meta.url), page.slice(0, at) + stub + page.slice(at));
