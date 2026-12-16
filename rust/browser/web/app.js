'use strict';
const $ = (id) => document.getElementById(id);
function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text != null) node.textContent = text;
  return node;
}
const paths = {
  panel: 'M3 5h18v14H3z M9 5v14',
  plus: 'M5 12h14M12 5v14',
  close: 'M6 6l12 12M18 6L6 18',
  arrow: 'M9 6l6 6-6 6',
  play: 'M5 3l15 9L5 21z',
  reset: 'M3 11a9 9 0 1 1 2 7M3 4v7h7',
  refresh: 'M3 10a9 9 0 0 1 16-4l2 3m0-6v6h-6M21 14a9 9 0 0 1-16 4l-2-3m0 6v-6h6',
  db: 'M3 6c0-5 18-5 18 0s-18 5-18 0v12c0 5 18 5 18 0V6M3 12c0 5 18 5 18 0',
  chip: 'M5 5h14v14H5z M9 9h6v6H9z M9 2v3m6-3v3M9 19v3m6-3v3M2 9h3m-3 6h3M19 9h3m-3 6h3',
  clock: 'M12 3a9 9 0 1 1-.01 0M12 7v5l3 2',
  grid: 'M3 4h18v16H3zM3 10h18M3 15h18M10 10v10',
  trash: 'M3 6h18m-13 0V3h8v3M5 6l1 15h12l1-15M10 10v7m4-7v7',
  folder: 'M3 7V4h7l2 3h9v12H3zM3 10h18',
  copy: 'M8 8h12v13H8zM15 8V3H3v13h5',
  download: 'M12 3v12m-5-5 5 5 5-5M4 15v5h16v-5',
  search: 'M10 3a7 7 0 1 1-.01 0M15 15l6 6',
  chart: 'M4 3v17h17M9 15V9m5 6V5m5 10v-4',
  join: 'M9 6a6 6 0 1 1-.01 0M15 6a6 6 0 1 1-.01 0',
  edit: 'M4 16L17 3l4 4L8 20l-5 1zM14 6l4 4',
  stop: 'M5 5h14v14H5z',
};
function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS(svg.namespaceURI, 'path');
  path.setAttribute('d', paths[name]);
  svg.append(path);
  return svg;
}
document.querySelectorAll('[data-icon]').forEach((b) => b.prepend(icon(b.dataset.icon)));
const examples = [
  [
    '图书库存',
    'search',
    `-- 查询书店中的图书，按库存从高到低排列
SELECT id, title, author, category, price, stock
FROM books
ORDER BY stock DESC;`,
  ],
  [
    '分类汇总',
    'chart',
    `SELECT category, COUNT(*) AS titles, SUM(stock) AS inventory
FROM books
GROUP BY category
ORDER BY inventory DESC;`,
  ],
  [
    '多表连接',
    'join',
    `SELECT b.title, SUM(o.quantity) AS sold
FROM orders o
JOIN books b ON o.book_id = b.id
GROUP BY b.title
ORDER BY sold DESC;`,
  ],
  [
    '建表与写入',
    'edit',
    `CREATE TABLE IF NOT EXISTS notes (
  id INT PRIMARY KEY,
  body TEXT
);
DELETE FROM notes WHERE id = 1;
INSERT INTO notes VALUES (1, 'Hello, SeekDB!');
SELECT * FROM notes;`,
  ],
  [
    '事务回滚',
    'reset',
    `BEGIN;
UPDATE books SET stock = stock - 1 WHERE id = 1;
SELECT title, stock FROM books WHERE id = 1;
ROLLBACK;
SELECT title, stock FROM books WHERE id = 1;`,
  ],
  [
    '数据库信息',
    'db',
    `SELECT current_database() AS database_name,
       version() AS version;`,
  ],
];
const sql = $('sql'),
  aside = document.querySelector('aside');
let worker,
  busy = false,
  ready = false,
  active,
  running,
  selected,
  timer,
  serial = 0;
const tabs = [],
  history = [];
const msg = (text) => {
  $('toast').textContent = text;
  $('toast').classList.add('show');
  clearTimeout(timer);
  timer = setTimeout(() => $('toast').classList.remove('show'), 2400);
};
const token =
  /--[^\n]*|\/\*[\s\S]*?\*\/|'(?:[^']|'')*'|"(?:[^"]|"")*"|\b(?:select|as|from|where|order|by|limit|offset|asc|desc|insert|into|values|update|set|delete|create|drop|alter|table|view|index|primary|key|not|null|if|exists|distinct|case|when|then|else|end|and|or|having|group|like|join|left|inner|right|full|on|union|all|with|true|false|begin|commit|rollback|explain|returning|int|text|varchar|decimal|in|is|between|add|column|truncate|default|unique|references)\b|\b\d+(?:\.\d+)?\b|\b[a-z_]\w*(?=\s*\()/gi;
function paint() {
  const v = sql.value,
    layer = $('paint');
  let pos = 0;
  const fragment = document.createDocumentFragment();
  for (const m of v.matchAll(token)) {
    const t = m[0];
    fragment.append(
      v.slice(pos, m.index),
      el(
        'span',
        /^[-/]/.test(t)
          ? 'cm'
          : /^['"]/.test(t)
            ? 'str'
            : /^\d/.test(t)
              ? 'num'
              : /^\s*\(/.test(v.slice(m.index + t.length, m.index + t.length + 6))
                ? 'fn'
                : 'kw',
        t,
      ),
    );
    pos = m.index + t.length;
  }
  fragment.append(v.slice(pos) + '\n');
  layer.replaceChildren(fragment);
  $('numbers').textContent = v
    .split('\n')
    .map((_, i) => i + 1)
    .join('\n');
  active.text = v;
  [...$('examples').children].forEach((item, i) => item.classList.toggle('active', v === examples[i][2]));
  sync();
}
function sync() {
  const lines = sql.value.slice(0, sql.selectionStart).split('\n');
  $('cursor').textContent = `行 ${lines.length}，列 ${lines.at(-1).length + 1}`;
  $('line').style.transform = `translateY(${26 * (lines.length - 1) - sql.scrollTop}px)`;
  $('numbers').style.transform = `translateY(-${sql.scrollTop}px)`;
  $('paint').style.transform = `translate(${-sql.scrollLeft}px, -${sql.scrollTop}px)`;
  if (!busy) $('label').textContent = sql.selectionStart === sql.selectionEnd ? '运行' : '运行选中';
}
sql.oninput = paint;
sql.onscroll = sql.onkeyup = sql.onselect = sql.onclick = sync;
sql.onkeydown = (e) => {
  if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) {
    e.preventDefault();
    if (!busy) execute();
  }
  if (e.key === 'Tab') {
    e.preventDefault();
    sql.setRangeText('  ', sql.selectionStart, sql.selectionEnd, 'end');
    paint();
  }
};
if (navigator.platform.includes('Mac')) document.querySelector('kbd').textContent = '⌘ ↵';
function activate(tab) {
  active = tab;
  $('tabs').replaceChildren();
  for (const t of tabs) {
    const row = el('div', t === tab ? 'tab active' : 'tab');
    const button = el('button', '', t.title);
    button.prepend(el('em', '', 'SQL'));
    button.onclick = () => activate(t);
    row.append(button);
    if (tabs.length > 1) {
      const close = el('button', 'icon');
      close.title = '关闭查询';
      close.append(icon('close'));
      close.onclick = () => {
        tabs.splice(tabs.indexOf(t), 1);
        activate(active === t ? tabs.at(-1) : active);
      };
      row.append(close);
    }
    $('tabs').append(row);
  }
  $('tabs').querySelector('.active').scrollIntoView({ block: 'nearest', inline: 'nearest' });
  sql.value = tab.text;
  sql.setSelectionRange(0, 0);
  sql.scrollTop = sql.scrollLeft = 0;
  paint();
  render();
}
function openQuery(text = '', title = '') {
  const found = text && tabs.find((t) => t.text === text);
  if (found) activate(found);
  else {
    const t = { text, title: title || '查询 ' + ++serial };
    tabs.push(t);
    activate(t);
  }
  aside.classList.remove('open');
  if (innerWidth > 720) sql.focus();
}
$('add').onclick = () => openQuery();
$('toggle').onclick = () => aside.classList.toggle('open');
$('clear').onclick = () => {
  sql.value = '';
  paint();
  sql.focus();
};
$('import').onclick = () => $('file').click();
$('file').onchange = async (e) => {
  const f = e.target.files[0];
  if (f && f.size <= 256 * 1024) openQuery(await f.text(), f.name.slice(0, 30));
  else if (f) msg('请打开小于 256 KB 的 SQL 文件');
  e.target.value = '';
};
function dialog(title) {
  $('dialogTitle').textContent = title;
  $('dialogBody').replaceChildren();
  $('dialog').showModal();
  return $('dialogBody');
}
$('close').onclick = () => $('dialog').close();
$('history').onclick = () => {
  const body = dialog('本次会话的历史记录');
  if (!history.length) body.textContent = '尚未运行 SQL';
  for (const h of history) {
    const b = el('button', 'past', h.at + '   ' + h.text.replace(/\s+/g, ' '));
    b.title = h.text;
    b.onclick = () => {
      $('dialog').close();
      openQuery(h.text);
    };
    body.append(b);
  }
};
for (const [name, ico, text] of examples) {
  const b = el('button', 'example', name);
  b.prepend(icon(ico));
  b.title = '在编辑器中打开';
  b.onclick = () => openQuery(text);
  $('examples').append(b);
}
function schema(fields) {
  const tables = $('tables');
  const expanded = new Set([...tables.querySelectorAll('details[open]')].map((d) => d.dataset.name));
  const groups = new Map();
  tables.replaceChildren();
  for (const [name, column, type] of fields) {
    if (!groups.has(name)) {
      const d = el('details'),
        head = el('summary', 'entry');
      d.dataset.name = name;
      d.open = expanded.has(name);
      const arrow = icon('arrow');
      arrow.classList.add('chevron');
      const preview = el('button', 'icon');
      preview.append(icon('play'));
      preview.title = '查询 ' + name;
      preview.onclick = (e) => {
        e.preventDefault();
        openQuery('SELECT * FROM public."' + name.replaceAll('"', '""') + '"\nLIMIT 100;');
        if (!busy) execute();
      };
      head.append(arrow, icon('grid'), el('span', '', name), preview);
      d.append(head);
      tables.append(d);
      groups.set(name, d);
    }
    const line = el('div', 'field', column);
    line.append(el('small', '', type));
    groups.get(name).append(line);
  }
  $('total').textContent = groups.size;
}
function render() {
  const result = active.answer;
  const out = $('out');
  out.replaceChildren();
  $('steps').replaceChildren();
  $('summary').textContent = '';
  $('copy').disabled = $('export').disabled = true;
  selected = null;
  if (!result) {
    out.append(
      el(
        'div',
        'empty',
        busy && running === active
          ? '运行中…'
          : !ready
            ? '正在初始化 SeekDB…'
            : '运行 SQL 后，结果会显示在这里。',
      ),
    );
    return;
  }
  const { results, ms } = result;
  if (!results.length) {
    out.append(el('div', 'empty', '没有可执行的 SQL。'));
    return;
  }
  if (results.length > 1)
    results.forEach((r, i) => {
      const b = el('button', i === active.step ? 'active' : '', `${i + 1}  ${r.tag || 'ERROR'}`);
      b.onclick = () => {
        active.step = i;
        render();
      };
      $('steps').append(b);
    });
  $('steps').querySelector('.active')?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  const r = results[active.step];
  $('summary').textContent = (r.count == null ? '' : r.count + ' 行   ·   ') + ms.toFixed(1) + ' ms';
  if (r.error) {
    const lines = [
      (r.code ? '[' + r.code + ']  ' : '') + r.error,
      r.detail,
      r.hint,
      r.position && '字符位置 ' + r.position,
    ];
    out.append(el('div', 'message bad', lines.filter(Boolean).join('\n')));
    return;
  }
  for (const n of r.notices) out.append(el('div', 'message', n));
  if (!r.columns.length) {
    out.append(
      el('div', 'message', r.tag + '  执行成功' + (r.count == null ? '' : '，影响 ' + r.count + ' 行')),
    );
    return;
  }
  selected = r;
  $('copy').disabled = $('export').disabled = false;
  const table = el('table'),
    head = el('thead'),
    row = el('tr'),
    body = el('tbody');
  for (const title of ['#', ...r.columns]) row.append(el('th', '', title));
  head.append(row);
  r.rows.forEach((values, i) => {
    const tr = el('tr');
    tr.append(el('td', '', i + 1));
    for (const v of values) {
      const cell = el('td', v === null ? 'null' : '', v ?? 'NULL');
      cell.ondblclick = () => dialog('单元格内容').append(el('p', '', v ?? 'NULL'));
      tr.append(cell);
    }
    body.append(tr);
  });
  table.append(head, body);
  out.append(table);
  if (!r.rows.length) out.append(el('div', 'empty', '查询结果为空'));
  if (r.count > r.rows.length) $('summary').textContent += ' · 仅显示前 ' + r.rows.length + ' 行';
}
function setBusy(state) {
  busy = state;
  $('run').disabled = !ready;
  $('run').classList.toggle('busy', busy);
  $('run')
    .querySelector('svg')
    .replaceWith(icon(busy ? 'stop' : 'play'));
  $('run').querySelector('kbd').hidden = busy;
  $('refresh').disabled = !ready || busy;
  if (busy) $('label').textContent = '停止';
  else sync();
}
function execute(refresh = false) {
  if (busy || !ready) return;
  const text = refresh ? '' : (sql.value.slice(sql.selectionStart, sql.selectionEnd) || sql.value).trim();
  if (!text && !refresh) return msg('请先输入 SQL');
  if (text.length > 262144 || text.includes('\0')) return msg('SQL 超长或包含空字符');
  running = refresh ? null : active;
  if (running) {
    history.unshift({ at: new Date().toLocaleTimeString('zh-CN', { hour12: false }), text });
    history.length = Math.min(history.length, 50);
    running.answer = null;
  }
  setBusy(true);
  if (running) render();
  worker.postMessage({ sql: text });
}
function fatal(reason) {
  worker?.terminate();
  ready = false;
  setBusy(false);
  $('status').className = 'error';
  $('status').textContent = '已停止';
  $('out').replaceChildren(el('div', 'message bad', String(reason) + '\n请重置数据库后重试。'));
}
function boot() {
  worker?.terminate();
  ready = false;
  running = active;
  setBusy(true);
  $('run').disabled = true;
  $('status').textContent = '加载中';
  $('status').className = '';
  $('tx').textContent = '';
  $('tables').replaceChildren();
  $('total').textContent = '';
  $('out').replaceChildren(el('div', 'empty', '正在加载 WebAssembly，初始化 SeekDB…'));
  worker = new Worker('worker.js');
  worker.onerror = (e) => fatal(e.message);
  worker.onmessage = ({ data }) => {
    if (data.fatal) return fatal(data.fatal);
    ready = true;
    setBusy(false);
    $('status').textContent = '已就绪';
    $('status').className = 'ready';
    $('tx').textContent = data.failed ? '事务失败，请回滚' : data.transaction ? '事务中' : '';
    if (data.schema) schema(data.schema);
    if (running) {
      running.answer = data;
      running.step = data.results.length - 1;
      if (active === running) render();
    } else msg(data.transaction ? '事务结束后可刷新' : '已刷新数据表');
    running = null;
  };
  worker.postMessage({ sql: examples[0][2] });
}
function reset() {
  const body = dialog('重置数据库？');
  body.append(
    el('p', '', '将停止当前查询，清除本页数据库中的所有改动并恢复书店示例。已打开的 SQL 文本会保留。'),
  );
  const ok = el('button', 'primary', '确认重置');
  ok.onclick = () => {
    $('dialog').close();
    for (const t of tabs) t.answer = null;
    openQuery(examples[0][2]);
    boot();
  };
  body.append(ok);
}
$('run').onclick = () => (busy ? reset() : execute());
$('reset').onclick = reset;
$('refresh').onclick = () => execute(true);
function rowsText(csv) {
  const escape = (v) => {
    if (v === null) return '';
    if (!csv) return v;
    return '"' + v.replaceAll('"', '""') + '"';
  };
  return [selected.columns, ...selected.rows]
    .map((row) => row.map(escape).join(csv ? ',' : '\t'))
    .join('\r\n');
}
$('copy').onclick = async () => {
  const text = rowsText(false);
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const area = el('textarea');
    area.value = text;
    document.body.append(area);
    area.select();
    const copied = document.execCommand('copy');
    area.remove();
    if (!copied) return msg('浏览器未授予复制权限');
  }
  msg('结果已复制');
};
$('export').onclick = () => {
  const a = el('a');
  a.href = URL.createObjectURL(new Blob(['\ufeff', rowsText(true)], { type: 'text/csv;charset=utf-8' }));
  a.download = 'query-result.csv';
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 1000);
};
$('resize').onpointerdown = (e) => {
  e.target.setPointerCapture(e.pointerId);
  e.target.onpointermove = (event) => {
    const rect = $('workspace').getBoundingClientRect();
    $('workspace').style.setProperty(
      '--split',
      Math.min(rect.height - 120, Math.max(160, event.clientY - rect.top)) + 'px',
    );
  };
  e.target.onlostpointercapture = () => {
    e.target.onpointermove = null;
  };
};
openQuery(examples[0][2]);
boot();
