// Validator-specific OpenAPI 3.1 subset. All server and CLI values are text nodes.
const $ = (id) => document.getElementById('ac-' + id);
const el = (tag, cls, ...children) => {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  n.append(...children);
  return n;
};
const box = (...nodes) => el('div', 'ac-stack', ...nodes);
const row = (...nodes) => el('div', 'ac-row', ...nodes);
const hint = (text) => el('span', 'ac-hint', text);
const badge = (text, cls = '') => el('span', 'ac-badge ' + cls, text);
const json = (v) => JSON.stringify(v, null, 2);
const stamp = (t) => (t ? new Date(t).toLocaleString() : '—');
const show = (v) => (v == null || v === '' ? '—' : typeof v === 'object' ? json(v) : String(v));
const problem = (e) => {
  if (e.name !== 'AbortError') $('notice').textContent = e.message;
};
function button(text, fn, cls = 'btn btn-sm') {
  const b = el('button', cls, text);
  b.type = 'button';
  b.onclick = async () => {
    try {
      await fn(b);
    } catch (e) {
      problem(e);
    }
  };
  return b;
}
function input(type, value = '') {
  const i = el('input', type === 'checkbox' ? '' : 'input');
  i.type = type;
  i.value = value;
  return i;
}
function options(n, values, current) {
  n.replaceChildren(...values.map((v) => (Array.isArray(v) ? new Option(v[1], v[0]) : new Option(v, v))));
  if ([...n.options].some((o) => o.value === current)) n.value = current;
}
function select(values = [], current = '') {
  const n = el('select', 'input');
  options(n, values, current);
  return n;
}
function kv(obj) {
  return el(
    'div',
    'ac-kv',
    ...Object.entries(obj).map(([k, v]) => el('div', '', el('span', '', k), show(v))),
  );
}
function fold(title, body, opened = false) {
  const d = el('details', 'ac-step', el('summary', '', title), body);
  d.open = opened;
  return d;
}
function tabs(items) {
  const bar = row(),
    body = box();
  function open(k) {
    for (const b of bar.children) b.setAttribute('aria-pressed', String(b.textContent === k));
    body.replaceChildren(items[k]());
  }
  for (const k of Object.keys(items)) bar.append(button(k, () => open(k), 'ac-tab'));
  open(Object.keys(items)[0]);
  return box(bar, body);
}
function download(data, name) {
  const link = el('a');
  link.href = URL.createObjectURL(data);
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 30000);
}
function copy(get) {
  return button('复制', async (b) => {
    await navigator.clipboard.writeText(get());
    b.textContent = '已复制';
    setTimeout(() => (b.textContent = '复制'), 1300);
  });
}
function code(text, name) {
  const pre = el('pre', 'wrap', text.slice(0, 64000));
  const tools = row(
    copy(() => text),
    button('换行', () => pre.classList.toggle('wrap')),
  );
  if (name) tools.append(button('下载', () => download(new Blob([text]), name)));
  if (text.length > 64000) tools.append(hint('仅预览前 64,000 字符'));
  return box(tools, pre);
}
function tree(data) {
  const root = el('div', 'ac-tree ac-mono'),
    search = input('search');
  search.placeholder = '查找字段或值';
  search.setAttribute('aria-label', search.placeholder);
  function branch(k, v, depth) {
    if (!v || typeof v !== 'object') return el('div', '', k + ' · ' + show(v).slice(0, 3000));
    const keys = Object.keys(v),
      node = el('details', '', el('summary', '', k + '  (' + keys.length + ')'));
    let offset = 0;
    function more() {
      const end = Math.min(offset + 60, keys.length);
      for (; offset < end; offset++) {
        const key = keys[offset];
        node.append(branch(key, v[key], depth + 1));
      }
      if (end < keys.length)
        node.append(
          button('继续加载', (b) => {
            b.remove();
            more();
          }),
        );
    }
    node.ontoggle = () => {
      if (node.open && !offset) more();
    };
    if (depth === 0) node.open = true;
    return node;
  }
  const draw = () => {
    root.replaceChildren();
    const q = search.value.trim().toLowerCase();
    if (!q) {
      root.append(branch('Response', data, 0));
      return;
    }
    let count = 0;
    function visit(v, path) {
      if (count >= 100) return;
      if (v && typeof v === 'object') {
        for (const [key, x] of Object.entries(v)) visit(x, path + '.' + key);
      } else if ((path + ' ' + v).toLowerCase().includes(q)) {
        root.append(el('div', '', path + ' · ' + show(v).slice(0, 500)));
        count++;
      }
    }
    visit(data, '$');
    root.prepend(hint('匹配 ' + count + ' 条，最多显示 100 条'));
  };
  search.oninput = draw;
  draw();
  return box(search, root);
}
const groups = {
  Public: '公开查询',
  Embed: '嵌入展示',
  Cells: '测试目标',
  Jobs: '测试任务',
  Reports: '诊断报告',
  Artifacts: '执行产物',
};
const scopes = {
  read: '查询',
  execute: '执行',
  cancel: '取消',
  artifacts: '下载',
  history: '历史',
  publish: '发布',
  temporary: '临时凭据',
};
const labels = {
  env: '环境',
  environment: '环境',
  agent: 'Agent',
  provider: '供应商',
  id: 'Job ID',
  other: '对比 Job ID',
  run: 'Run ID',
  artifact: '产物 ID',
  limit: '分段字节数',
  offset: '起始字节',
  theme: '主题',
  wait_seconds: '等待秒数',
  mode: '连接模式',
  purpose: '执行用途',
  temporary: 'Router 临时凭据',
  scenarios: '测试场景',
  expected_context: '预检摘要',
  expected_share_id: 'Share ID',
};
const errors = {
  ops_disabled: '私有 API 未启用',
  grant_required: '请重新授权',
  unauthorized: '授权已失效',
  invalid_token: '操作令牌无效或已过期',
  login_required: '管理会话已失效，请重新登录',
  csrf: '会话已变化，请刷新',
  disabled: '环境或目标未启用推理',
  unsupported_or_unconfigured: '协议、模型或目标未配置',
  missing_share: '尚未选择 Share',
  share_revoked: 'Share 权限已撤回',
  cooldown: 'Share 冷却中',
  budget: '今日预算不足',
  rate_limit: '调用过于频繁',
  stale_context: '配置已变化，请重新预检',
  target_changed: '目标已变更',
  busy_or_changed: '组合忙碌或目标已变更',
  idempotency_conflict: '幂等键已用于其他请求',
  maintenance: '服务维护中',
  expired: '产物已过期',
  job: '任务不存在或无权访问',
  scope: '权限不足',
};
const message = (reason) => errors[reason] || reason;
const ops = new Map(),
  panels = new Map();
const params = new URLSearchParams(location.search);
const seed = Object.fromEntries(
  ['env', 'agent', 'provider', 'run', 'id'].map((k) => [k, params.get(k) || '']),
);
const uuid = () =>
  crypto.randomUUID?.() ??
  Array.from(crypto.getRandomValues(new Uint8Array(16)), (x) => x.toString(16).padStart(2, '0')).join('');
const has = (s) => session.grant?.scopes.includes(s);
const allowed = (op) => !op.private || (!!session.grant && op.required.every(has));
const block = (op) =>
  !allowed(op) ? '需要 ' + op.required.join(' + ') + ' 权限' : op.cost && session.maintenance ? '维护中' : '';
const api = '/admin/api';
const prefix = '/api/ops/v1';
let spec,
  session = {},
  filter = 'all',
  recent = [],
  publicCalls = [],
  epoch = 0,
  watcher;
const ref = (v) =>
  v?.$ref
    ? v.$ref
        .slice(2)
        .split('/')
        .reduce((a, k) => a[k], spec)
    : v;
const escapePart = (v) => {
  if (!v || v === '.' || v === '..' || /[\/\\\x00-\x1f]/.test(v)) throw Error('路径参数无效');
  return encodeURIComponent(v);
};
function pathFor(op, fields) {
  let path = op.path;
  const q = new URLSearchParams();
  for (const p of op.params) {
    const value = fields[p.name];
    if (p.in === 'path') path = path.replace('{' + p.name + '}', escapePart(value));
    if (p.in === 'query' && value !== '' && value != null) q.set(p.name, value);
  }
  return path + (q.size ? '?' + q : '');
}
function headers() {
  return { 'X-Console-CSRF': session.csrf || '' };
}
async function admin(path, opts = {}) {
  const r = await fetch(api + path, {
    cache: 'no-store',
    redirect: 'error',
    ...opts,
    headers: { ...headers(), ...opts.headers },
  });
  if (!r.ok) throw Error(message((await r.json().catch(() => ({}))).error) || 'HTTP ' + r.status);
  return r.status === 204 ? null : r.json();
}
function clearSensitive() {
  epoch++;
  watcher?.abort();
  watcher = null;
  recent = [];
  jobList.replaceChildren();
  $('token').value = '';
  $('notice').textContent = '';
  $('job').hidden = true;
  $('job').replaceChildren();
  $('history').replaceChildren();
  $('list').replaceChildren();
  panels.clear();
  $('grant').replaceChildren();
}
async function refresh(force = false) {
  const previous = session,
    snap = epoch;
  const current = await admin('/session');
  if (snap !== epoch) return;
  const changed =
    force ||
    previous.online !== current.online ||
    previous.maintenance !== current.maintenance ||
    JSON.stringify(previous.grant) !== JSON.stringify(current.grant) ||
    previous.csrf !== current.csrf;
  session = current;
  const g = session.grant;
  $('state').replaceChildren(
    badge('● 服务在线', 'ac-good'),
    hint(session.online ? '私有 API 已启用' : '私有 API 未启用'),
    g
      ? badge(
          g.principal + ' · ' + Math.max(0, Math.ceil((g.expires - Date.now()) / 60000)) + ' 分钟',
          g.expires - Date.now() < 300000 ? 'ac-warn' : 'ac-good',
        )
      : hint(session.login ? '未授权' : '免密模式 · 仅公开查询'),
  );
  if (session.maintenance) $('state').append(badge('维护中', 'ac-warn'));
  $('auth').textContent = g ? '授权管理' : '授权';
  if (changed || !panels.size) {
    clearSensitive();
    renderList();

    const target = location.hash.slice(1);
    if (ops.has(target))
      focusOperation(target, { ...seed, id: new URLSearchParams(location.search).get('id') || '' });
    const currentId = new URLSearchParams(location.search).get('id');
    if (g && has('read') && target === 'status' && currentId) track(currentId);
  }
}
function authDialog() {
  const g = session.grant;
  $('token').value = '';
  $('auth-error').textContent = '';
  $('login').hidden = !session.login || !session.online;
  const view = $('grant');
  view.replaceChildren();
  if (!session.login) view.append(hint('启用管理密码并登录后才能调用私有接口。'));
  if (!session.online) view.append(hint('请配置 TSV_OPS_LISTEN 与 TSV_OPS_GRANTS 并重启服务。'));
  if (g)
    view.append(
      box(
        kv({ 主体: g.principal, 授权到期: stamp(g.expires), 每分钟请求: g.rpm, 授权组合: g.targets }),
        row(
          ...Object.entries(scopes).map(([k, v]) =>
            badge((has(k) ? '✓ ' : '− ') + v, has(k) ? 'ac-good' : ''),
          ),
        ),
        row(
          button('查看目标', () => {
            $('dialog').close();
            focusOperation('listCells', {}, true);
          }),
          button('解除授权', async () => {
            await admin('/deauthorize', { method: 'POST' });
            $('dialog').close();
            await refresh(true);
          }),
        ),
      ),
    );
  if (!$('dialog').open) $('dialog').showModal();
}
$('auth').onclick = authDialog;
$('close').onclick = () => $('dialog').close();
$('dialog').onclose = () => ($('token').value = '');
$('login').onsubmit = async (e) => {
  e.preventDefault();
  const token = $('token').value.trim();
  $('token').value = '';
  try {
    await admin('/authorize', { method: 'POST', headers: { Authorization: 'Bearer ' + token } });
    $('dialog').close();
    await refresh(true);
  } catch (err) {
    $('auth-error').textContent = err.message;
  }
};
function snippet(kind, op, path, body, key) {
  const env = op.private ? 'VALIDATOR_OPS_URL' : 'VALIDATOR_URL';
  const h = {};
  if (op.private) h.Authorization = 'Bearer $VALIDATOR_OPS_TOKEN';
  if (key) h['Idempotency-Key'] = key;
  if (body) h['Content-Type'] = 'application/json';
  const quote = (v) => "'" + v.replaceAll("'", "'\\''") + "'";
  if (kind === 'cURL')
    return [
      'curl -X ' + op.method + ' "$' + env + '"' + quote(path),
      ...Object.entries(h).map(
        ([k, v]) =>
          '-H ' +
          (k === 'Authorization' ? '"Authorization: Bearer $VALIDATOR_OPS_TOKEN"' : quote(k + ': ' + v)),
      ),
      ...(body ? ['--data-binary ' + quote(json(body))] : []),
    ].join(' \\\n  ');
  if (kind === 'Python') {
    if (op.private) delete h.Authorization;
    return (
      'import os, requests, json\nheaders = ' +
      json(h) +
      (op.private ? '\nheaders["Authorization"] = "Bearer " + os.environ["VALIDATOR_OPS_TOKEN"]' : '') +
      '\nr = requests.request("' +
      op.method +
      '", os.environ["' +
      env +
      '"] + ' +
      JSON.stringify(path) +
      ', headers=headers' +
      (body ? ', json=json.loads(' + JSON.stringify(JSON.stringify(body)) + ')' : '') +
      ', timeout=30)\nprint(r.status_code, r.content)'
    );
  }
  if (kind === 'Node.js') {
    if (op.private) delete h.Authorization;
    return (
      'const headers = ' +
      json(h) +
      ';\n' +
      (op.private ? 'headers.Authorization = "Bearer " + process.env.VALIDATOR_OPS_TOKEN;\n' : '') +
      'const res = await fetch(process.env.' +
      env +
      ' + ' +
      JSON.stringify(path) +
      ', {\n  method: "' +
      op.method +
      '", headers' +
      (body ? ', body: JSON.stringify(' + json(body) + ')' : '') +
      '\n});\nconsole.log(res.status, await res.' +
      (['bundle', 'artifact'].includes(op.id) ? 'arrayBuffer' : 'text') +
      '());'
    );
  }
  return (
    op.method +
    ' ' +
    path +
    ' HTTP/1.1\nHost: <validator-host>\n' +
    Object.entries(h)
      .map(([k, v]) => k + ': ' + v)
      .join('\n') +
    '\n\n' +
    (body ? json(body) : '')
  );
}
function workflow(body, key) {
  return (
    'import os, requests, time\ns = requests.Session()\ns.headers["Authorization"] = "Bearer " + os.environ["VALIDATOR_OPS_TOKEN"]\nbase = os.environ["VALIDATOR_OPS_URL"] + "/api/ops/v1"\n' +
    'c = s.get(base + ' +
    JSON.stringify('/cells/' + [body.environment, body.agent, body.provider].map(escapePart).join('/')) +
    ', timeout=15).json()\n' +
    'import json\nbody = json.loads(' +
    JSON.stringify(JSON.stringify(body)) +
    ')\n' +
    'if c["blocked"] or c["expected_context"] != body["expected_context"]: raise RuntimeError("Preflight changed")\n' +
    'r = s.post(base + "/jobs", json=body, headers={"Idempotency-Key": ' +
    JSON.stringify(key) +
    '}, timeout=30)\nr.raise_for_status()\njob = base + "/jobs/" + r.json()["job_id"]\n' +
    'while s.get(job, params={"wait_seconds": 20}, timeout=30).json()["state"] in ("queued","starting","running","cancelling"):\n    time.sleep(1)\nprint(s.get(job + "/report", timeout=15).json())'
  );
}

const descriptions = {
  listCells: '列出当前操作主体可访问的环境、Agent、供应商和 Share。',
  preflight: '读取目标、机器、协议、版本与预算。只读预检不会发起推理。',
  submit: '默认独立诊断。正式矩阵测试需要 publish 权限，将影响公开结论。',
  status: '最多等待 20 秒。查询超时不会取消任务。',
  events: '接收最多 20 秒的实时任务快照。',
  replay: '按原配置重新预检和执行，使用新预算及幂等键。',
  cancel: '仅停止该任务，已发出的请求可能产生费用。',
  report: '查看分场景的执行证据和对账进度。',
  compare: '对比两次任务的目标、凭据指纹、CLI 和测试结果。',
  artifact: '按字节读取脱敏输出，每次最多 1 MiB。',
  bundle: '下载报告和未过期产物。超过 32 MiB 请分段读取。',
  history: '按 Run ID 查询报告。非 API 运行需要 history 权限，仅返回已保存证据。',
};
function makeForm(op, parent, initial) {
  const fields = {},
    group = el('form', 'ac-stack'),
    controls = el('div', 'ac-grid'),
    body = el('div', 'ac-grid');
  const status = box(),
    example = box(),
    output = box(),
    pathView = el('code', 'ac-url');
  const edit = el('textarea', 'input ac-mono');
  edit.rows = 15;
  edit.hidden = true;
  edit.setAttribute('aria-label', 'JSON Body');
  const submit = op.id === 'submit',
    target = submit || op.id === 'preflight';
  const schema = submit ? ref(op.requestBody.content['application/json'].schema) : null;
  const keyParam = op.params.find((p) => p.in === 'header');
  const key = keyParam ? input('text', uuid()) : null;
  const chosen = [],
    identity = ['environment', 'agent', 'provider'];
  const supplied = Object.fromEntries(Object.entries(initial).filter(([, v]) => v));
  if (submit) supplied.environment = supplied.env || supplied.environment;
  let cells = [],
    cell,
    loading = false,
    mode = 'form',
    touched = false,
    serial = 0,
    busy = false,
    lastPayload;
  const myEpoch = epoch;
  const btn = el('button', 'btn ac-primary', op.cost ? '执行测试' : '执行 Execute');
  btn.type = 'submit';
  const add = (name, s, required, desc, container) => {
    let field;
    const value = supplied[name] ?? s.default ?? '';
    if (name === 'scenarios') {
      field = row();
      for (const [i, sc] of s.items.enum.entries()) {
        const c = input('checkbox', sc);
        c.checked = true;
        chosen.push(c);
        field.append(el('label', '', c, [' 基础对话', ' 工具调用', ' 多轮续聊'][i]));
      }
    } else if (name === 'temporary') {
      field = input('checkbox');
      field.disabled = !has('temporary');
    } else if (target && ['env', ...identity].includes(name)) {
      field = select(value ? [value] : []);
      field.disabled = true;
    } else if (s.enum) {
      field = select(s.enum, value);
      if (name === 'purpose') field.options[1].disabled = !has('publish');
    } else {
      field = input(s.type === 'integer' ? 'number' : 'text', value);
      if (name.startsWith('expected_')) field.readOnly = true;
      if (s.minimum != null) field.min = s.minimum;
      if (s.maximum != null) field.max = s.maximum;
      if (s.format === 'uuid') field.placeholder = 'UUID';
      if (['other', 'id'].includes(name)) {
        field.setAttribute('list', 'recent-jobs');
      }
    }
    if (field.matches('input,select')) {
      field.name = name;
      field.required = required && field.type !== 'checkbox';
      field.setAttribute('aria-label', name);
    }
    fields[name] = field;
    const wrap = el(
      name === 'scenarios' ? 'div' : 'label',
      'ac-field',
      (labels[name] || name) + (required ? ' *' : ''),
      field,
      el('small', '', name + ' · ' + (s.type || 'enum') + (desc ? ' · ' + desc : '')),
    );
    container.append(wrap);
  };
  for (const p of op.params)
    if (p.in !== 'header') add(p.name, p.schema, !!p.required, p.description, controls);
  if (submit)
    for (const k of [
      ...identity,
      'mode',
      'purpose',
      'scenarios',
      'temporary',
      'expected_share_id',
      'expected_context',
    ]) {
      const s = schema.properties[k];
      add(k, s, schema.required.includes(k), s.description, body);
    }
  function values() {
    const result = {};
    for (const [k, n] of Object.entries(fields))
      result[k] =
        k === 'scenarios'
          ? chosen.filter((v) => v.checked).map((v) => v.value)
          : n.type === 'checkbox'
            ? n.checked
            : n.value;
    return result;
  }
  function request() {
    const v = submit && mode === 'json' ? JSON.parse(edit.value) : values();
    if (submit) {
      if (
        !v ||
        typeof v !== 'object' ||
        Array.isArray(v) ||
        Object.keys(v).some((k) => !Object.hasOwn(schema.properties, k))
      )
        throw Error('JSON 含未知字段');
      for (const k of schema.required) if (typeof v[k] !== 'string' || !v[k]) throw Error('缺少 ' + k);
      v.scenarios ??= schema.properties.scenarios.items.enum;
      v.mode ??= 'default';
      v.purpose ??= 'diagnostic';
      v.temporary ??= false;
      if (
        !Array.isArray(v.scenarios) ||
        !v.scenarios.length ||
        new Set(v.scenarios).size !== v.scenarios.length ||
        v.scenarios.some((k) => !schema.properties.scenarios.items.enum.includes(k))
      )
        throw Error('请检查场景列表');
      if (!schema.properties.purpose.enum.includes(v.purpose) || typeof v.temporary !== 'boolean')
        throw Error('请检查执行用途与临时凭据参数');
      if (!cell || [...identity, 'expected_context', 'expected_share_id'].some((k) => v[k] !== cell[k]))
        throw Error('目标或预检摘要不匹配，请在表单选择目标并重新预检');
      if (!cell.modes.includes(v.mode)) throw Error('此组合不支持当前模式');
      if (v.purpose === 'matrix' && (!has('publish') || v.temporary || v.scenarios.length !== 3))
        throw Error('发布需 publish 权限、全部场景及当前配置凭据');
      if (v.temporary && (!has('temporary') || !cell.temporary_supported || v.mode !== 'default'))
        throw Error('无法使用临时凭据');
    }
    if (key && !/^[\x21-\x7e]{1,128}$/.test(key.value)) throw Error('请填写有效幂等键');
    return { path: pathFor(op, v), payload: submit ? v : null, key: key?.value };
  }
  function preview() {
    if (key && lastPayload && touched) {
      key.value = uuid();
      lastPayload = null;
    }
    if (key && lastPayload && lastPayload !== key.value) lastPayload = null;
    if (op.cost && !lastPayload) btn.textContent = '执行测试';
    if (submit) toggle.disabled = mode === 'form' && (!cell || loading);
    btn.disabled = true;
    example.replaceChildren();
    pathView.textContent = op.path;
    let r;
    try {
      r = request();
    } catch (e) {
      example.append(hint(e.message));
      return;
    }
    pathView.textContent = r.path;
    const codes = {};
    for (const kind of ['cURL', 'Python', 'Node.js', 'HTTP'])
      codes[kind] = () => code(snippet(kind, op, r.path, r.payload, r.key));
    if (submit) codes['完整流程'] = () => code(workflow(r.payload, r.key));
    example.append(tabs(codes));
    let reason = block(op);
    if (target && !cell && !reason) reason = '请先完成目标预检';
    if (submit && cell) {
      const v = r.payload,
        count = v.scenarios.reduce((n, k) => n + (k === 'multi_turn' ? 2 : 1), 0);
      const cost = (count * cell.reserved) / 4;
      example.prepend(
        badge(
          (v.purpose === 'matrix' ? '更新公开矩阵' : '独立诊断') +
            ' · 预计 ' +
            count +
            ' 次起，预留 ' +
            cost +
            '，今日剩余 ' +
            cell.budget_remaining,
          v.purpose === 'matrix' ? 'ac-bad' : 'ac-warn',
        ),
      );
      if (cell.blocked) reason = message(cell.blocked);
      else if (cost > cell.budget_remaining) reason = message('budget');
    }
    if (reason) example.prepend(hint(reason));
    btn.disabled = !!reason || busy || loading;
  }
  const targetNames = submit ? identity : ['env', 'agent', 'provider'];
  function cascade(start = 0) {
    let matches = cells;
    for (const [i, name] of targetNames.entries()) {
      const n = fields[name],
        k = identity[i];
      if (i >= start) {
        const opts = [...new Set(matches.map((c) => c[k]))];
        options(n, opts, n.value || supplied[name]);
        n.disabled = !opts.length;
      }
      matches = matches.filter((c) => c[k] === n.value);
    }
  }
  async function preflight(reload = false) {
    if (!target || !has('read')) return;
    const seq = ++serial;
    loading = true;
    cell = null;
    if (submit) {
      fields.expected_context.value = '';
      fields.expected_share_id.value = '';
    }
    status.replaceChildren(hint('读取授权组合并预检…'));
    preview();
    try {
      if (!cells.length || reload) {
        const list = await admin('/ops/v1/cells');
        if (seq !== serial) return;
        const desired = targetNames.map((k) => fields[k].value || supplied[k]);
        const match = list.find((c) => identity.every((k, i) => !desired[i] || desired[i] === c[k]));
        if (!match && list.length)
          throw Error('指定目标不可用或未授权。请核对授权，或点击重置后重新选择目标。');
        cells = list;
        if (match) targetNames.forEach((k, i) => options(fields[k], [match[identity[i]]]));
        cascade();
      }
      if (!cells.length) throw Error('没有可用的授权目标，请检查授权范围和 Share 配置。');
      const path = '/ops/v1/cells/' + targetNames.map((k) => escapePart(fields[k].value)).join('/');
      const c = await admin(path);
      if (seq !== serial) return;
      cell = c;
      if (submit) {
        for (const k of ['expected_context', 'expected_share_id']) fields[k].value = c[k];
        options(fields.mode, c.modes, fields.mode.value);
        fields.temporary.disabled =
          !fields.temporary.checked && (!has('temporary') || !c.temporary_supported);
      }
      status.replaceChildren(
        el(
          'div',
          'ac-pane ac-stack',
          row(
            badge(c.blocked ? message(c.blocked) : '✓ 预检通过', c.blocked ? 'ac-warn' : 'ac-good'),
            hint('按当前配置 · 版本为最近探测值'),
          ),
          kv({
            'Share ID': c.expected_share_id,
            模型: c.model,
            协议: c.protocol,
            'CLI 版本': c.version,
            执行机: c.machine_label,
            凭据来源: c.credential_source,
            '今日剩余（未减预留）': c.budget_remaining,
            冷却截止: stamp(c.cooldown_until),
          }),
        ),
      );
      if (c.blocked) {
        const dest = c.blocked === 'disabled' ? '/admin/agents' : '/admin/providers';
        const a = el('a', '', '查看配置 →');
        a.href = dest;
        status.append(a);
      }
    } catch (e) {
      if (seq === serial) status.replaceChildren(el('div', 'ac-bad', e.message));
    } finally {
      if (seq === serial) {
        loading = false;
        preview();
      }
    }
  }
  if (target)
    targetNames.forEach(
      (k, i) =>
        (fields[k].onchange = () => {
          cascade(i + 1);
          preflight();
        }),
    );
  function swap() {
    if (mode === 'form') {
      edit.value = json(values());
      mode = 'json';
      body.hidden = true;
      edit.hidden = false;
    } else {
      let payload;
      try {
        payload = request().payload;
      } catch (e) {
        if (!confirm(e.message + '。放弃 JSON 更改并返回表单？')) return;
        payload = values();
      }
      for (const [k, v] of Object.entries(payload)) {
        if (k === 'scenarios') chosen.forEach((n) => (n.checked = v.includes(n.value)));
        else if (k === 'temporary') fields[k].checked = v;
        else fields[k].value = v;
      }
      mode = 'form';
      edit.hidden = true;
      body.hidden = false;
    }
    group.noValidate = mode === 'json';
    toggle.textContent = mode === 'form' ? 'JSON Body' : '返回表单';
    preview();
  }
  const toggle = button('JSON Body', swap);
  const tools = row(hint(descriptions[op.id] || op.description));
  if (target)
    tools.append(
      button('重新预检', () => {
        if (mode === 'json') throw Error('请先返回表单');
        return preflight(true);
      }),
    );
  if (submit) tools.append(toggle);
  if (op.private && !allowed(op)) tools.append(button('授权', authDialog));
  const actions = row(
    btn,
    button('重置', () => makeForm(op, parent, {})),
  );
  actions.classList.add('ac-actions');
  group.append(tools);
  if (controls.childElementCount) group.append(controls);
  if (submit) group.append(body, edit);
  if (target) group.append(status);
  if (key) {
    key.required = true;
    key.maxLength = 128;
    key.setAttribute('aria-label', 'Idempotency-Key');
    group.append(
      el('label', 'ac-field', 'Idempotency-Key *', key),
      row(
        button('生成新键', () => {
          key.value = uuid();
          lastPayload = null;
          preview();
        }),
        hint('超时重试请保留原键。再次消费需使用新键。'),
      ),
    );
  }
  group.append(hint('Request · 外部接口路径'), pathView, actions);
  const examplePane = box(el('h4', '', '调用示例'), example);
  examplePane.classList.add('ac-pane');
  const dual = el('div', 'ac-dual ac-stack', group, examplePane);
  parent.replaceChildren(dual, fold('请求与响应规范 · Schema', tree(expandSchema(op))), output);
  group.oninput = (e) => {
    touched = e.target !== key;
    preview();
    touched = false;
  };
  group.onsubmit = async (e) => {
    e.preventDefault();
    if (busy || btn.disabled) return;
    try {
      const r = request();
      if (op.id === 'replay') {
        busy = true;
        preview();
        const original = await admin('/ops/v1/jobs/' + escapePart(fields.id.value) + '/report');
        if (myEpoch !== epoch || request().path !== r.path || key.value !== r.key) return;
        const old = original.request;
        const publish = old.purpose === 'matrix';
        if (publish && !has('publish')) throw Error('复跑公开任务需要 publish 权限');
        if (old.temporary && !has('temporary')) throw Error('复跑临时凭据任务需要 temporary 权限');
        if (
          !confirm(
            [old.environment, old.agent, old.provider].join(' / ') +
              ' · ' +
              old.purpose +
              ' · 原预留 ' +
              original.reserved +
              '。复跑将再次消耗预算。' +
              (publish ? '将更新公开矩阵。' : '') +
              '确认执行？',
          )
        )
          return;
      }
      if (op.id === 'cancel' && !confirm('确认取消指定任务？')) return;
      if (r.payload?.purpose === 'matrix' && !confirm('确认使用全部场景测试并更新公开矩阵？')) return;
      if (key) lastPayload = r.key;
      busy = true;
      preview();
      output.replaceChildren(hint('请求中…'));
      const result = await execute(op, r, output);
      if (myEpoch !== epoch) return;
      if (result?.job_id && op.cost) {
        btn.textContent = '用原键重试';
        if (has('read')) track(result.job_id);
      }
      if (result?.error === 'stale_context' && submit) {
        cell = null;
        status.replaceChildren(hint('目标已变更，请重新预检'));
      }
    } catch (e) {
      output.replaceChildren(el('div', 'ac-bad', e.message));
    } finally {
      busy = false;
      preview();
    }
  };
  preview();
  if (target) preflight();
  return { execute: () => group.requestSubmit() };
}
function expandSchema(op) {
  function expand(v, depth) {
    if (depth > 18 || v == null || typeof v !== 'object') return v;
    if (v.$ref) return expand(ref(v), depth + 1);
    if (Array.isArray(v)) return v.map((x) => expand(x, depth + 1));
    return Object.fromEntries(Object.entries(v).map(([k, w]) => [k, expand(w, depth + 1)]));
  }
  return expand({ parameters: op.params, body: op.requestBody, responses: op.responses }, 0);
}

function table(columns, rows) {
  const tr = (cells, kind) =>
    el('tr', '', ...cells.map((x) => el(kind, '', x instanceof Node ? x : show(x))));
  return el(
    'div',
    'ac-scroll',
    el('table', '', el('thead', '', tr(columns, 'th')), el('tbody', '', ...rows.map((r) => tr(r, 'td')))),
  );
}
function markdown(text) {
  const out = box();
  let rows = [];
  function flush() {
    if (rows.length) {
      out.append(table(rows[0], rows.slice(1)));
      rows = [];
    }
  }
  for (const line of text.split('\n').slice(0, 500)) {
    if (line.startsWith('|')) {
      if (!/^\|[\s|:-]+$/.test(line))
        rows.push(
          line
            .split('|')
            .slice(1, -1)
            .map((x) => x.trim()),
        );
    } else {
      flush();
      if (line) out.append(el(line.startsWith('#') ? 'h3' : 'p', '', line.replace(/^#+\s*/, '')));
    }
  }
  flush();
  return out;
}
function turns(report) {
  return report.scenarios.flatMap((s) =>
    (Array.isArray(s.attempts) ? s.attempts : []).flatMap((a) => a.turns),
  );
}
function httpRows(exchanges) {
  if (!exchanges.length) return hint('没有可用 HTTP 交换记录，无法据此判断实际请求次数。');
  const result = box();
  exchanges.forEach((h, i) =>
    result.append(
      fold(
        '#' +
          (i + 1) +
          ' · ' +
          h.method +
          ' ' +
          h.path +
          ' · ' +
          h.status +
          ' · ' +
          h.ttfb_ms +
          ' / ' +
          h.duration_ms +
          ' ms',
        kv({
          '请求 ID': h.request_id,
          '入口 ID': h.ingress_id,
          请求模型: h.request_model,
          'Router 回执': h.receipt_status,
          错误码: h.error_code,
          'Retry-After': h.retry_after,
          请求字节: h.req_bytes,
          响应字节: h.resp_bytes,
          流式: h.is_stream,
          流结束: h.stream_completed,
          时间: stamp(h.started_at),
        }),
      ),
    ),
  );
  return result;
}
function scenarioView(report) {
  const view = box();
  for (const s of report.scenarios) {
    const detail = box(kv({ 期望: s.expected, 判定原因: s.reason, 'Router 状态': s.router_http_status }));
    for (const a of s.attempts) {
      const content = box(hint('续聊 · ' + show(a.continuation)));
      for (const t of a.turns) {
        const turn = box(
          kv({
            退出码: t.exit_code,
            信号: t.signal,
            '耗时 ms': t.duration_ms,
            超时: t.timed_out,
            'CLI 模型': t.cli_model,
            观测: t.capture,
          }),
          code(t.command || ''),
          tree({ argv: t.argv, config: t.config, events: t.events }),
        );
        for (const name of ['stdout', 'stderr']) {
          const stream = t[name];
          if (stream)
            turn.append(
              fold(
                name +
                  ' · ' +
                  stream.state +
                  ' · ' +
                  stream.captured_bytes +
                  ' / ' +
                  stream.total_bytes +
                  ' B' +
                  (stream.truncated ? ' · 已截断' : ''),
                code(stream.excerpt || ''),
              ),
            );
        }
        turn.append(httpRows(t.http));
        content.append(fold('Turn #' + t.turn + ' · ' + t.stage, turn, true));
      }
      detail.append(
        fold('Attempt #' + a.number + ' · ' + show(a.verdict) + ' · ' + show(a.reason), content, true),
      );
    }
    view.append(fold(s.name + ' · ' + s.verdict + ' · ' + s.attempts.length + ' 次尝试', detail));
  }
  return view;
}
function artifacts(report) {
  const view = box();
  if (!has('artifacts')) return hint('读取产物需要 artifacts 权限');
  view.append(button('下载 ZIP', () => focusOperation('bundle', { id: report.job_id }, true)));
  for (const t of turns(report))
    for (const name of ['stdout', 'stderr']) {
      const s = t[name];
      if (!s?.artifact_id) continue;
      const item = row(hint(t.id + ' · ' + name + ' · ' + s.export_bytes + ' B · ' + s.state));
      if (s.state !== 'expired')
        item.append(
          button('分段查看', () =>
            focusOperation('artifact', { id: report.job_id, artifact: s.artifact_id }, true),
          ),
        );
      view.append(item);
    }
  return view;
}
function reportView(v) {
  const actions = row(copy(() => json(v)));
  if (has('execute')) actions.append(button('重新执行', () => focusOperation('replay', { id: v.job_id })));
  actions.append(button('比较历史任务', () => focusOperation('compare', { id: v.job_id })));
  const r = v.request || {};
  return box(
    actions,
    tabs({
      概览: () =>
        box(
          kv({
            任务: v.job_id,
            'Run ID': v.run_id,
            目标: [r.environment, r.agent, r.provider].join(' / '),
            用途: r.purpose,
            执行状态: v.state,
            测试结论: v.verdict,
            原因: v.reason,
            '耗时 ms': v.duration_ms,
            '预留 / 实扣': v.reserved + ' / ' + v.debited,
            对账: v.reconciliation?.state,
            关联方式: v.reconciliation?.match,
            报告版本: v.report_version,
          }),
          hint('证据缺口 · ' + (v.evidence_gaps.join(' / ') || '未发现')),
          tree({ suggestions: v.suggestions, timeline: v.timeline }),
        ),
      执行上下文: () =>
        box(
          kv({
            'CLI 版本': v.agent?.version,
            二进制: v.agent?.binary,
            执行机: v.agent?.machine_ref || v.agent?.backend,
            模型: v.target?.configured_model,
            协议: v.target?.protocol,
            'Share ID': v.target?.share_id,
            凭据来源: v.target?.credential?.source,
            凭据指纹: v.target?.credential?.ref,
          }),
          tree({
            agent: v.agent,
            target: v.target,
            request: v.request,
            principal: v.principal,
            validator: v.validator_version,
            judgement: v.judgement_version,
          }),
        ),
      场景: () => scenarioView(v),
      HTTP: () => httpRows(turns(v).flatMap((t) => t.http)),
      产物: () => artifacts(v),
      '原始 JSON': () => code(json(v), 'report.json'),
    }),
  );
}
async function stream(r, send) {
  const reader = r.body.getReader(),
    decoder = new TextDecoder();
  let buffer = '';
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split('\n');
      buffer = lines.pop();
      for (const line of lines) if (line.startsWith('data:')) send(JSON.parse(line.slice(5)));
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}
function responseView(op, data, text, mime, r) {
  const views = {};
  if (data?.request && Array.isArray(data.scenarios)) views['诊断报告'] = () => reportView(data);
  if (data?.changes)
    views['差异'] = () =>
      table(
        ['字段', '之前', '之后'],
        data.changes.map((c) => [c.field, c.before, c.after]),
      );
  if (op.id === 'listCells' && Array.isArray(data))
    views['组合'] = () =>
      table(
        ['环境', 'Agent', '供应商', '模型', '状态', '操作'],
        data.map((c) => [
          c.environment,
          c.agent,
          c.provider,
          c.model,
          message(c.blocked) || '可预检',
          button('预检', () =>
            focusOperation('preflight', { env: c.environment, agent: c.agent, provider: c.provider }),
          ),
        ]),
      );
  if (data !== undefined) views['结构化'] = () => tree(data);
  if (mime.includes('svg')) {
    views['图片'] = () => {
      const img = el('img');
      img.alt = '矩阵预览';
      img.src = 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(text);
      return img;
    };
  }
  if (mime.includes('markdown') || op.path.endsWith('.md')) views['预览'] = () => markdown(text);
  if (r.status !== 204)
    views[data === undefined ? '源码' : 'JSON'] = () =>
      code(data === undefined ? text : json(data), data === undefined ? 'response.txt' : 'response.json');
  views.Headers = () =>
    code(
      [...r.headers]
        .filter(([k]) => !['authorization', 'set-cookie', 'cookie'].includes(k))
        .map(([k, v]) => k + ': ' + v)
        .join('\n'),
    );
  views.Schema = () => tree(expandSchema(op).responses);
  const view = box(tabs(views));
  if (op.id === 'preflight' && data?.expected_context)
    view.prepend(
      button('带入创建任务', () =>
        focusOperation('submit', { env: data.environment, agent: data.agent, provider: data.provider }),
      ),
    );
  if (data?.job_id && has('read'))
    view.prepend(
      row(
        el('code', '', data.job_id),
        copy(() => data.job_id),
        button('打开报告', () => focusOperation('report', { id: data.job_id }, true)),
      ),
    );
  return view;
}
async function execute(op, r, output) {
  const start = performance.now(),
    snap = epoch;
  const h = op.private ? headers() : {};
  if (r.key) h['Idempotency-Key'] = r.key;
  if (r.payload) h['Content-Type'] = 'application/json';
  const res = await fetch(op.private ? '/admin' + r.path : r.path, {
    method: op.method,
    headers: h,
    body: r.payload ? JSON.stringify(r.payload) : undefined,
    cache: 'no-store',
    redirect: 'error',
  });
  const mime = res.headers.get('content-type') || '';
  const result = box(),
    meta = row(badge(res.status + ' ' + (res.statusText || ''), res.ok ? 'ac-good' : 'ac-bad'));
  output.classList.add('ac-response');
  output.replaceChildren(meta, result);
  let size, data;
  if (snap !== epoch) return;
  if (mime.includes('event-stream')) {
    const list = box();
    result.append(list);
    await stream(res, (v) => {
      if (epoch === snap) list.prepend(fold(stamp(Date.now()) + ' · ' + v.state, tree(v)));
    });
  } else if (op.id === 'bundle' && res.ok) {
    const blob = await res.blob();
    size = blob.size;
    if (snap === epoch) {
      const save = () => download(blob, 'validator-report.zip');
      save();
      result.append(button('再次下载', save));
    }
  } else {
    const raw = await res.arrayBuffer();
    size = raw.byteLength;
    const text = new TextDecoder().decode(raw);
    if (mime.includes('json')) data = JSON.parse(text);
    if (!res.ok) result.append(el('div', 'ac-bad', message(data?.error) || '请求失败'));
    if (res.status === 204) result.append(hint('操作成功'));
    if (op.id === 'artifact' && res.ok)
      result.append(button('下载当前分段', () => download(new Blob([raw]), 'artifact.bin')));
    result.append(responseView(op, data, text, mime, res));
    if ((res.status === 401 || res.status === 403) && op.private && snap === epoch) await refresh();
  }
  const duration = Math.round(performance.now() - start);
  meta.append(hint(duration + ' ms · ' + (size == null ? '流式' : size.toLocaleString() + ' B')));
  if (!op.private)
    publicCalls.unshift({
      at: Date.now(),
      source: '本页',
      operation: op.id,
      status: res.status,
      duration_ms: duration,
      bytes: size,
    });
  if (publicCalls.length > 50) publicCalls.length = 50;
  return data;
}

const states = {
  queued: '排队中',
  starting: '准备执行',
  running: '执行中',
  cancelling: '正在取消',
  cancelled: '已取消',
  completed: '执行完成',
  rejected: '执行被拒绝',
  interrupted: '执行中断',
};
const terminal = (v) => ['completed', 'cancelled', 'rejected', 'interrupted'].includes(v?.state);
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
async function track(id) {
  recent = [id, ...recent.filter((v) => v !== id)].slice(0, 50);
  jobList.replaceChildren(...recent.map((v) => new Option(v, v)));
  watcher?.abort();
  const ctrl = new AbortController();
  watcher = ctrl;
  const signal = ctrl.signal,
    job = $('job'),
    progress = box(),
    details = box();
  const base = '/ops/v1/jobs/' + escapePart(id);
  const locationUrl = new URL(location.href);
  locationUrl.searchParams.set('id', id);
  locationUrl.hash = 'status';
  history.replaceState(null, '', locationUrl);
  const cancel = button('取消任务', async () => {
    if (!confirm('确认取消该任务？')) return;
    await admin(base + '/cancel', { method: 'POST' });
    cancel.disabled = true;
  });
  const actions = row(
    el('h3', '', '任务进度'),
    el('code', '', id),
    copy(() => id),
    cancel,
    button('查看事件', () => focusOperation('events', { id }, true)),
    button('查看报告', () => focusOperation('report', { id }, true)),
    button('收起', () => {
      ctrl.abort();
      job.hidden = true;
      history.replaceState(null, '', api);
    }),
  );
  job.hidden = false;
  job.replaceChildren(box(actions, progress, details));
  job.scrollIntoView({ block: 'start' });
  let last,
    seq = 0;
  function draw(v) {
    if (signal.aborted) return;
    last = v;
    cancel.hidden = !has('cancel') || terminal(v);
    const bar = el('progress');
    bar.max = v.requested_scenarios || 1;
    bar.value = v.finished_scenarios;
    progress.replaceChildren(
      row(
        badge(states[v.state] || v.state, v.state === 'completed' && v.verdict === 'pass' ? 'ac-good' : ''),
        hint(
          stamp(v.created) +
            ' · Run #' +
            show(v.run_id) +
            ' · 判定 ' +
            show(v.verdict) +
            ' · ' +
            v.completed_turns +
            ' 轮 · ' +
            Math.max(0, Math.round(((terminal(v) ? v.updated : Date.now()) - v.created) / 1000)) +
            ' s',
        ),
        hint(v.reason || ''),
      ),
      bar,
      row(
        ...(v.scenario_progress || []).map((s) =>
          badge(
            s.name +
              ' · ' +
              s.status +
              ' · 尝试 ' +
              s.attempts +
              (s.last_attempt ? ' · ' + s.last_attempt : ''),
          ),
        ),
      ),
    );
  }
  try {
    while (!signal.aborted && !terminal(last)) {
      if (document.hidden) {
        await delay(1500);
        continue;
      }
      try {
        const res = await fetch(api + base + '/events', { headers: headers(), signal, cache: 'no-store' });
        if (!res.ok || !res.headers.get('content-type')?.includes('event-stream')) {
          if ([401, 403, 404, 429].includes(res.status)) throw Error('HTTP ' + res.status);
          throw Error('stream');
        }
        await stream(res, draw);
        if (!terminal(last)) await delay(1200);
      } catch (e) {
        if (signal.aborted) return;
        if (e.message.startsWith('HTTP')) throw e;
        draw(await admin(base + '?wait_seconds=10', { signal }));
        await delay(2500);
      }
    }
    while (!signal.aborted) {
      const report = await admin(base + '/report', { signal });
      if (signal.aborted) return;
      if (seq !== report.report_version) {
        seq = report.report_version;
        details.replaceChildren(reportView(report));
      }
      if (report.reconciliation?.state !== 'pending' || !['completed', 'cancelled'].includes(report.state))
        break;
      await delay(30000);
    }
  } catch (e) {
    if (!signal.aborted) {
      details.replaceChildren(
        hint('追踪已暂停 · ' + e.message),
        button('恢复查询', () => track(id)),
      );
      refresh().catch(problem);
    }
  }
}

const jobList = el('datalist');
jobList.id = 'recent-jobs';
$('history').after(jobList);
function renderList() {
  for (const [group, label] of Object.entries(groups)) {
    const section = el('details', 'ac-group', el('summary', '', label + ' · ' + group));
    section.open = ['Public', 'Cells', 'Jobs', 'Reports'].includes(group);
    for (const op of ops.values()) {
      if (op.tags[0] !== group) continue;
      const panel = el('div', 'ac-content ac-stack');
      const summary = el(
        'summary',
        '',
        badge(op.method, op.method === 'POST' ? 'ac-post' : ''),
        el('code', '', op.path),
        el('span', 'ac-title', op.summary),
        el(
          'span',
          'ac-perm ac-muted',
          (op.cost ? '消耗额度 · ' : '') + (op.private ? op.required.join(' + ') : '公开'),
        ),
      );
      const item = el('details', 'ac-op', summary, panel);
      item.id = op.id;
      const entry = {
        op,
        item,
        panel,
        section,
        open(fields) {
          entry.form = makeForm(op, panel, fields);
        },
      };
      item.ontoggle = () => {
        if (item.open && !entry.form) entry.open({});
      };
      section.append(item);
      panels.set(op.id, entry);
    }
    $('list').append(section);
  }
  if (!has('read') && filter === 'history') filter = 'all';
  filterList();
}
function focusOperation(id, fields = {}, run = false) {
  const entry = panels.get(id);
  if (!entry) return;
  $('search').value = '';
  $('method').value = '';
  $('allowed').checked = false;
  filter = 'all';
  filterList();
  entry.section.open = true;
  entry.item.open = true;
  entry.open(fields);
  entry.item.scrollIntoView({ block: 'start' });
  const url = new URL(location.href);
  url.hash = id;
  history.replaceState(null, '', url);
  // A deep link may prepare a form, but can never issue a write.
  if (run && entry.op.method === 'GET') entry.form.execute();
}
function filterList() {
  const q = $('search').value.toLowerCase().trim();
  $('tabs').replaceChildren(
    ...[
      ['all', '全部 ' + ops.size],
      ['public', '公开 6'],
      ['private', '诊断 12'],
      ['history', '最近调用'],
    ].map(([key, name]) => {
      const b = button(
        name,
        () => {
          filter = key;
          filterList();
        },
        'ac-tab',
      );
      b.setAttribute('aria-pressed', String(key === filter));
      return b;
    }),
  );
  $('history').hidden = filter !== 'history';
  $('list').hidden = filter === 'history';
  for (const name of ['search', 'method', 'allowed', 'expand'])
    $(name).closest('label, input, select, button').hidden = filter === 'history';
  $('allowed').parentElement.hidden = filter === 'history';
  if (filter === 'history') {
    loadHistory().catch(problem);
    return;
  }
  for (const { item, op } of panels.values()) {
    item.hidden =
      ![op.path, op.method, op.summary, op.id].join(' ').toLowerCase().includes(q) ||
      ($('method').value && $('method').value !== op.method) ||
      ($('allowed').checked && !!block(op)) ||
      (filter === 'public' && op.private) ||
      (filter === 'private' && !op.private);
  }
  for (const group of $('list').children) {
    const count = group.querySelectorAll('.ac-op:not([hidden])').length;
    group.hidden = !count;
    if (q || filter !== 'all' || $('method').value) group.open = true;
    const title = group.firstChild;
    title.textContent = title.textContent.split('  / ')[0] + '  / ' + count;
  }
  $('notice').textContent = $('list').querySelector('.ac-op:not([hidden])') ? '' : '没有符合筛选条件的接口';
}
async function loadHistory() {
  const snap = epoch,
    view = $('history');
  const fetchPage = async (query) => (has('read') ? admin('/history?' + query) : []);
  const rows = await fetchPage('');
  if (snap !== epoch) return;
  recent = [...new Set(rows.map((v) => v.job).filter(Boolean))];
  jobList.replaceChildren(...recent.map((v) => new Option(v, v)));

  const method = select([['', '全部接口'], ...[...ops.values()].map((o) => [o.id, o.summary])]);
  const status = input('number');
  status.placeholder = 'HTTP 状态';
  status.min = 100;
  status.max = 599;
  const date = input('date'),
    list = box(),
    pages = [null];
  for (const [n, label] of [
    [status, 'HTTP 状态'],
    [method, '历史接口'],
    [date, '起始日期'],
  ])
    n.setAttribute('aria-label', label);
  const apply = async (initial = false) => {
    const q = new URLSearchParams();
    const before = pages.at(-1);
    if (before) q.set('before', before);
    if (method.value) q.set('operation', method.value);
    if (status.value) q.set('status', status.value);
    const since = date.value ? Date.parse(date.value + 'T00:00:00') : 0;
    if (since) q.set('since', since);
    const page = initial ? rows : await fetchPage(q);
    if (snap !== epoch) return;
    const combined = page.slice();
    if (!before)
      combined.push(
        ...publicCalls.filter(
          (v) =>
            v.at >= since &&
            (!method.value || method.value === v.operation) &&
            (!status.value || +status.value === v.status),
        ),
      );
    combined.sort((a, b) => b.at - a.at);
    const visible = [];
    for (const v of combined) {
      const prev = visible.at(-1);
      if (
        ['events', 'status'].includes(v.operation) &&
        prev &&
        prev.job === v.job &&
        prev.operation === v.operation &&
        prev.status === v.status
      ) {
        prev.count++;
        continue;
      }
      visible.push({ ...v, count: 1 });
    }
    const controls = row();
    if (before)
      controls.append(
        button('上一页', () => {
          pages.pop();
          return apply();
        }),
      );
    if (page.length === 50)
      controls.append(
        button('下一页', () => {
          pages.push(page.at(-1).seq);
          return apply();
        }),
      );
    list.replaceChildren(
      visible.length
        ? table(
            ['时间', '接口', '来源', 'HTTP', '耗时', '大小', '操作'],
            visible.map((v) => {
              const op = ops.get(v.operation);
              const action = button(v.job ? '查看报告' : '打开接口', () =>
                v.job ? focusOperation('report', { id: v.job }, true) : focusOperation(v.operation),
              );
              return [
                stamp(v.at),
                (op?.summary || v.operation) + (v.count > 1 ? ' ×' + v.count : ''),
                v.source,
                show(v.status) + (v.error ? ' ' + v.error : ''),
                show(v.duration_ms) + ' ms',
                v.bytes == null ? '—' : v.bytes + ' B',
                action,
              ];
            }),
          )
        : hint('暂无调用记录'),
      controls,
    );
  };
  view.replaceChildren(
    box(
      hint('公开查询仅保留本页记录。私有记录按授权主体隔离，耗时统计至响应头返回。'),
      row(
        method,
        status,
        date,
        button('查询', () => {
          pages.splice(1);
          return apply();
        }),
      ),
      list,
    ),
  );
  await apply(true);
}
$('expand').onclick = () => {
  const open = $('expand').textContent === '全部展开';
  for (const { item, section } of panels.values())
    if (!item.hidden) {
      section.open = true;
      item.open = open;
    }
  $('expand').textContent = open ? '全部折叠' : '全部展开';
};
$('quick').onclick = () => {
  focusOperation('submit', seed);
  if (!session.grant) authDialog();
};
$('search').oninput = filterList;
$('method').onchange = filterList;
$('allowed').onchange = filterList;
async function boot() {
  spec = await admin('/openapi.json');
  for (const [path, methods] of Object.entries(spec.paths)) {
    for (const [method, op] of Object.entries(methods)) {
      const id = op.operationId;
      ops.set(id, {
        ...op,
        id,
        method: method.toUpperCase(),
        path,
        private: path.startsWith(prefix + '/'),
        required: id === 'submit' ? ['read', 'execute'] : op['x-required-scopes'] || [],
        cost: !!op['x-consumes-budget'],
        params: (op.parameters || []).map(ref),
      });
    }
  }
  await refresh();
  window.addEventListener('hashchange', () => focusOperation(location.hash.slice(1), seed));
  window.addEventListener('pagehide', clearSensitive);
  window.addEventListener('pageshow', (e) => {
    if (e.persisted) location.reload();
  });
  const recheck = () =>
    refresh().catch((e) => {
      clearSensitive();
      session = {};
      $('state').textContent = '管理会话不可用，请刷新页面';
      problem(e);
    });
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) recheck();
  });
  setInterval(() => {
    if (!document.hidden) recheck();
  }, 30000);
}
boot().catch(problem);
