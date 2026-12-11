const el = id => document.getElementById(id);
let latest = null;
let samples = [];
let memberTableKey = '';
let stream;

function message(text, error = false) {
  el('message').textContent = text;
  el('message').hidden = !text;
  el('message').dataset.error = error;
}

async function api(path, body) {
  const options = body === undefined ? {} : {
    method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(body)
  };
  const response = await fetch(path, options);
  if (!response.ok) {
    let error = '操作失败，请重试。';
    try { error = (await response.json()).error || error; } catch {}
    throw new Error(error);
  }
  return response.status === 204 ? null : response.json();
}

async function action(button, callback) {
  if (button.disabled) return;
  button.disabled = true;
  message('');
  try { await callback(); } catch (error) { message(error.message, true); }
  finally { button.disabled = false; }
}

function selectMode(host) {
  el('show-host').setAttribute('aria-pressed', host);
  el('show-guest').setAttribute('aria-pressed', !host);
  el('host-form').hidden = !host;
  el('guest-form').hidden = host;
}
el('show-host').onclick = () => selectMode(true);
el('show-guest').onclick = () => selectMode(false);

el('host-form').onsubmit = event => {
  event.preventDefault();
  const form = new FormData(event.target);
  action(event.submitter, async () => update(await api('/api/host', {
    relay: form.get('relay').trim(), target: form.get('target').trim(),
    lifetime_minutes: Number(form.get('lifetime')) || null, policy: form.get('policy'),
  })));
};
el('guest-form').onsubmit = event => {
  event.preventDefault();
  const form = new FormData(event.target);
  action(event.submitter, async () => {
    update(await api('/api/join', {invite: form.get('invite').trim(), local_port: Number(form.get('port')) || 0, policy: form.get('policy')}));
    event.target.reset();
  });
};

async function copy(field, success) {
  try {
    await navigator.clipboard.writeText(field.value);
    message(success);
  } catch {
    field.focus();
    field.select();
    message('已选中文本，请手动复制。');
  }
}
el('copy-invite').onclick = event => action(event.currentTarget, async () => {
  const code = (await api('/api/invite')).invite;
  if (!code) throw new Error('当前邀请已失效，请在诊断面板轮换邀请。');
  el('invite-code').value = code;
  await copy(el('invite-code'), '邀请已复制。');
});
el('copy-address').onclick = () => copy(el('game-address'), '游戏地址已复制。');
el('leave').onclick = event => action(event.currentTarget, async () => {
  update(await api('/api/leave', {}));
  el('invite-code').value = '';
});
el('rotate').onclick = event => action(event.currentTarget, async () => {
  if (!confirm('轮换后，之前发送的邀请码会失效。继续轮换？')) return;
  await api('/api/invite/rotate', {});
  el('invite-code').value = '';
  message('邀请已轮换。');
});
el('disable').onclick = event => action(event.currentTarget, async () => {
  if (!confirm('作废后，新成员将无法使用旧邀请加入。继续作废？')) return;
  await api('/api/invite/disable', {});
  el('invite-code').value = '';
  message('邀请已作废。');
});

function update(sample) {
  if (!latest || sample.generation !== latest.generation) {
    samples = [];
    memberTableKey = '';
    el('invite-code').value = '';
  }
  latest = sample;
  if (sample.room && samples.at(-1)?.time_ms !== sample.time_ms) {
    samples.push(sample);
    samples = samples.filter(point => sample.time_ms - point.time_ms <= 900000).slice(-901);
  }
  const room = sample.room;
  el('setup').hidden = !!room;
  el('room').hidden = !room;
  el('status').dataset.online = !!room?.online;
  el('status').lastElementChild.textContent = room
    ? (room.online ? '通过 ' + pathName(room.link.path) + ' 联机' : '房间连接已断开')
    : '尚未加入房间';
  if (!room) return;
  const host = room.role === 'host';
  el('room-title').textContent = host ? '房主控制台' : '已加入的房间';
  el('guest-link').hidden = host;
  el('host-link').hidden = !host;
  el('invite-controls').hidden = !host;
  el('game-address').value = room.address || '';
  el('relay-path').textContent = pathName(room.link.path);
  el('relay-rtt').textContent = milliseconds(room.link.rtt_ms);
  if (!el('room-policy').disabled) el('room-policy').value = room.link.policy;
  const reason = room.link.reason;
  const detail = reason ? reason + (room.online ? '，已重新接入。若游戏断开，请重新连接。' : '。') : '';
  el('link-reason').hidden = !detail;
  if (el('link-reason').textContent !== detail) el('link-reason').textContent = detail;
  members(room);
  draw();
}

const pathName = path => path === 'quic' ? 'QUIC' : path === 'tcp' ? 'TCP/TLS' : '—';
el('room-policy').onchange = event => action(event.currentTarget, async () => {
  await api('/api/policy', {policy: event.currentTarget.value});
  message('接入策略已更新。');
});

const milliseconds = value => value == null ? '—' : `${value.toFixed(1)} ms`;
function members(room) {
  const host = room.role === 'host';
  const key = room.role + room.members.map(member => `${member.id}:${member.online}`).join(',');
  if (memberTableKey !== key) {
    memberTableKey = key;
    const container = el('members');
    container.replaceChildren();
    const select = el('scope');
    const previous = select.value;
    select.replaceChildren(new Option(host ? '房间总计' : '我的连接', 'all'));
    if (host) select.add(new Option('房主本机', 'host'));
    for (const member of room.members) {
      if (host) select.add(new Option(`成员 ${member.id}`, member.id));
      const row = container.insertRow();
      row.insertCell().textContent = host ? `成员 ${member.id}` : '本机';
      row.insertCell().textContent = member.online ? '在线' : '离线';
      row.insertCell();
      row.insertCell();
      row.insertCell();
      if (host) {
        const button = document.createElement('button');
        button.textContent = '撤销';
        button.setAttribute('aria-label', `撤销成员 ${member.id}`);
        button.onclick = () => action(button, async () => {
          if (!confirm(`撤销成员 ${member.id} 会断开其游戏连接，并轮换共享邀请。继续操作？`)) return;
          el('invite-code').value = '';
          update(await api(`/api/members/${member.id}/revoke`, {}));
          message('成员已撤销，邀请已轮换。');
        });
        row.insertCell().append(button);
      } else {
        row.insertCell().textContent = '—';
      }
    }
    if ([...select.options].some(option => option.value === previous)) select.value = previous;
  }
  for (const [index, member] of room.members.entries()) {
    const row = el('members').rows[index];
    row.cells[2].textContent = milliseconds(member.online ? member.counters.rtt_ms : null);
    row.cells[3].textContent = member.online && member.counters.remote_relay_path
      ? pathName(member.counters.remote_relay_path) + ' · ' + milliseconds(member.counters.remote_relay_rtt_ms) : '—';
    row.cells[4].textContent = member.online ? member.counters.connections : '—';
  }
}

function values(sample, scope) {
  const room = sample.room;
  const host = room.role === 'host';
  const active = room.members.filter(member => member.online && (scope === 'all' || scope === 'host' || String(member.id) === scope));
  if (!room.online || (!host && !active.length) || (!active.length && scope !== 'all' && scope !== 'host')) return null;
  const sum = key => {
    const amounts = active.map(({counters}) => counters[key]);
    return amounts.some(amount => amount == null) ? null : amounts.reduce((total, amount) => total + amount, 0);
  };
  const upstream = sum(host && scope !== 'host' ? 'received' : 'remote_received');
  const downstream = sum(host && scope !== 'host' ? 'remote_received' : 'received');
  return {members: [room.link.path, ...active.map(member => member.id + ':' + member.counters.remote_relay_path)].join(','), upstream, downstream,
    rtt: active.length === 1 ? active[0].counters.rtt_ms : null};
}

function rate(value) {
  if (value == null) return '—';
  if (value >= 1048576) return `${(value / 1048576).toFixed(1)} MiB/s`;
  if (value >= 1024) return `${(value / 1024).toFixed(1)} KiB/s`;
  return `${Math.round(value)} B/s`;
}

function draw() {
  if (!latest?.room) return;
  const scope = el('scope').value;
  const points = [];
  for (let index = 1; index < samples.length; index++) {
    const previous = samples[index - 1];
    const current = samples[index];
    const a = values(previous, scope);
    const b = values(current, scope);
    const duration = (current.time_ms - previous.time_ms) / 1000;
    const available = a && b && a.members === b.members && duration > 0 && duration <= 3;
    const delta = name => available && a[name] != null && b[name] != null && b[name] >= a[name]
      ? (b[name] - a[name]) / duration : null;
    points.push({time: current.time_ms,
      up: delta('upstream'), down: delta('downstream')});
  }
  el('up-rate').textContent = rate(points.at(-1)?.up);
  el('down-rate').textContent = rate(points.at(-1)?.down);
  el('rtt').textContent = milliseconds(values(latest, scope)?.rtt);
  const canvas = el('chart');
  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  const pixels = window.devicePixelRatio || 1;
  canvas.width = Math.round(width * pixels);
  canvas.height = Math.round(height * pixels);
  const ctx = canvas.getContext('2d');
  ctx.scale(pixels, pixels);
  ctx.strokeStyle = '#36506d';
  for (const y of [1, height / 2, height - 1]) {
    ctx.beginPath();
    ctx.moveTo(0, y);
    ctx.lineTo(width, y);
    ctx.stroke();
  }
  const ceiling = Math.max(1, ...points.map(point => Math.max(point.up || 0, point.down || 0)));
  const latestTime = latest.time_ms;
  const horizon = Math.min(900000, Math.max(30000, latestTime - (points[0]?.time || latestTime)));
  for (const [name, color] of [['up', '#70adff'], ['down', '#6fdbb6']]) {
    ctx.strokeStyle = color;
    ctx.fillStyle = color;
    ctx.lineWidth = 2;
    ctx.setLineDash(name === 'down' ? [5, 2] : []);
    ctx.beginPath();
    let drawing = false;
    for (const point of points) {
      if (point[name] == null) { drawing = false; continue; }
      const x = width - 2 - (latestTime - point.time) / horizon * width;
      const y = height - 2 - point[name] / ceiling * (height - 4);
      if (drawing) ctx.lineTo(x, y);
      else ctx.moveTo(x, y);
      drawing = true;
    }
    ctx.stroke();
  }
  el('scale').textContent = points.length ? `${horizon < 60000 ? Math.ceil(horizon / 1000) + ' 秒' : Math.ceil(horizon / 60000) + ' 分钟'} · 峰值 ${rate(ceiling)}` : '最近 15 分钟';
}
el('scope').onchange = draw;
window.addEventListener('resize', draw);

async function start() {
  const initial = await api('/api/status');
  el('host-form').elements.relay.value = initial.relay;
  latest = initial.latest;
  samples = initial.history;
  update(latest);
  stream = new EventSource('/api/events');
  stream.onmessage = event => update(JSON.parse(event.data));
  stream.onerror = () => {
    el('status').dataset.online = false;
    el('status').lastElementChild.textContent = '正在重新连接本地界面';
    for (const id of ['up-rate', 'down-rate', 'rtt']) el(id).textContent = '—';
  };
}
start().catch(error => message(error.message, true));
