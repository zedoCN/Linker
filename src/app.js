const el = id => document.getElementById(id);
let latest = null;
let samples = [];
let memberTableKey = '';
let mappingListKey = '';
let stream;
let stale = false;
let sampleTimeout;
let noticeTimeout;

const MAX_MAPPINGS = 8;

function message(text, error = false) {
  clearTimeout(noticeTimeout);
  if (text && !error) noticeTimeout = setTimeout(() => message(''), 4000);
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
    let error = response.status === 422 && path === '/api/host'
      ? '请检查每条映射的游戏地址，填写 IP 和端口，例如 127.0.0.1:25565。'
      : '操作失败，请重试。';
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
  message('');
  el('show-host').setAttribute('aria-pressed', host);
  el('show-guest').setAttribute('aria-pressed', !host);
  el('host-form').hidden = !host;
  el('guest-form').hidden = host;
}
el('show-host').onclick = () => selectMode(true);
el('show-guest').onclick = () => selectMode(false);

function syncMappingFields() {
  const fields = [...el('mapping-fields').children];
  fields.forEach((field, index) => {
    field.querySelector('legend span').textContent = index + 1;
    const remove = field.querySelector('.mapping-remove');
    remove.hidden = fields.length === 1;
    remove.setAttribute('aria-label', `移除映射 ${index + 1}`);
  });
  el('mapping-add').hidden = fields.length >= MAX_MAPPINGS;
}

function addMappingField(target = '') {
  const field = el('mapping-template').content.firstElementChild.cloneNode(true);
  const address = field.querySelector('[name=target]');
  address.value = target;
  const protocol = field.querySelector('[name=protocol]');
  const compression = field.querySelector('[name=compression]');
  const threshold = field.querySelector('[name=min_bytes]');
  const tcpLimit = field.querySelector('[name=chunk_bytes]');
  const udpLimit = field.querySelector('[name=max_payload]');
  function syncTuning() {
    for (const options of field.querySelectorAll('[data-protocol]')) {
      options.hidden = options.dataset.protocol !== protocol.value;
      for (const input of options.querySelectorAll('input')) input.disabled = options.hidden;
    }
    threshold.disabled = compression.value === 'off';
    threshold.closest('label').hidden = threshold.disabled;
    const limit = protocol.value === 'tcp' ? tcpLimit : udpLimit;
    threshold.max = limit.value || limit.max;
  }
  protocol.onchange = compression.onchange = syncTuning;
  tcpLimit.oninput = udpLimit.oninput = syncTuning;
  field.addEventListener('invalid', event => {
    const detail = event.target.closest('details');
    if (detail) detail.open = true;
  }, true);
  syncTuning();
  field.querySelector('.mapping-remove').onclick = () => {
    const previous = field.previousElementSibling || field.nextElementSibling;
    field.remove();
    syncMappingFields();
    previous?.querySelector('[name=target]').focus();
  };
  el('mapping-fields').append(field);
  syncMappingFields();
  return address;
}
addMappingField('127.0.0.1:25565');
el('mapping-add').onclick = () => addMappingField().focus();

function hostMappings() {
  return [...el('mapping-fields').children].map(field => {
    const value = name => field.querySelector(`[name=${name}]`).value;
    const target = value('target').trim();
    const compression = value('compression') === 'off'
      ? 'off' : {lz4: {min_bytes: Number(value('min_bytes'))}};
    if (value('protocol') === 'tcp') {
      return {tcp: {target, chunk_bytes: Number(value('chunk_bytes')), compression}};
    }
    return {udp: {
      target, compression,
      max_payload: Number(value('max_payload')),
      idle_seconds: Number(value('idle_seconds')),
    }};
  });
}

function localPorts(value) {
  if (!value.trim()) return [];
  const ports = value.split(/[,，]/).map(part => part.trim());
  if (ports.length > MAX_MAPPINGS || ports.some(port => port && (!/^\d{1,5}$/.test(port) || Number(port) > 65535))) {
    throw new Error('请用逗号分隔最多 8 个监听端口，每项可留空或填写 0 到 65535。');
  }
  return ports.map(Number);
}

function syncTraffic(form) {
  const mode = form.elements.rate_mode.value;
  for (const block of form.querySelectorAll('[data-paced], [data-auto]')) {
    block.hidden = block.hasAttribute('data-auto') ? mode !== 'auto' : mode === 'off';
    const input = block.querySelector('input, select');
    if (input) input.disabled = block.hidden;
  }
  const cap = form.elements.uplink_kib;
  if (mode === 'auto' && !cap.value && document.activeElement !== cap) cap.value = '8192';
  const start = form.elements.start_kib;
  start.max = cap.value || cap.max;
  form.elements.min_kib.max = start.value || cap.max;
}

// Presets fill the draft only. The room stores the resulting numbers.
function trafficPreset(name, fields) {
  const cap = fields.rate_mode.value === 'off' ? null : Number(fields.uplink_kib.value) || null;
  if (name === 'bulk') {
    return {uplink_kib: cap, adaptive: null, udp_priority: cap ? 0 : 60, interactive_bytes: 0};
  }
  const weak = name === 'weak';
  return {
    uplink_kib: cap ?? 8192,
    adaptive: {
      min_kib: 32, start_kib: Math.min(cap ?? 8192, weak ? 128 : 256),
      target_ms: weak ? 60 : 35, queue_guard: name === 'latency',
    },
    udp_priority: weak ? 70 : 60, interactive_bytes: 128,
  };
}

for (const group of document.querySelectorAll('.traffic-fields')) {
  group.append(el('traffic-template').content.cloneNode(true));
  const form = group.closest('form');
  syncTraffic(form);
  group.addEventListener('input', event => {
    const preset = form.elements.preset;
    if (event.target === preset) {
      if (preset.value) fillTraffic(form, trafficPreset(preset.value, form.elements));
    } else {
      preset.value = '';
      if (event.target !== form.elements.uplink_kib || form.elements.uplink_kib.value) syncTraffic(form);
    }
    if (form.id === 'traffic-form') el('traffic-result').textContent = '尚未应用';
  });
  form.addEventListener('reset', () => queueMicrotask(() => syncTraffic(form)));
  group.addEventListener('invalid', () => { group.closest('details').open = true; }, true);
}

function trafficOptions(form) {
  const mode = form.get('rate_mode');
  return {
    uplink_kib: mode === 'off' ? null : Number(form.get('uplink_kib')),
    adaptive: mode === 'auto' ? {
      min_kib: Number(form.get('min_kib')), start_kib: Number(form.get('start_kib')),
      target_ms: Number(form.get('target_ms')), queue_guard: form.get('queue_guard') === 'on',
    } : null,
    udp_priority: mode === 'off' ? 60 : Number(form.get('udp_priority')),
    interactive_bytes: Number(form.get('interactive_bytes')),
  };
}

function accessOptions(form) {
  return {
    policy: form.get('policy'),
    tcp_links: Number(form.get('tcp_links')) || null,
    ...trafficOptions(form),
  };
}

function fillTraffic(form, policy) {
  const fields = form.elements;
  fields.rate_mode.value = policy.adaptive ? 'auto' : policy.uplink_kib ? 'fixed' : 'off';
  fields.uplink_kib.value = policy.uplink_kib ?? (policy.adaptive ? 8192 : '');
  fields.interactive_bytes.value = policy.interactive_bytes || '';
  fields.udp_priority.value = policy.udp_priority;
  fields.queue_guard.value = policy.adaptive?.queue_guard ? 'on' : 'off';
  for (const key of ['min_kib', 'start_kib', 'target_ms']) {
    fields[key].value = policy.adaptive?.[key] ?? fields[key].defaultValue;
  }
  syncTraffic(form);
}

// Status snapshots and live samples may serialize fields in different orders.
function sameTraffic(a, b) {
  return b && a.uplink_kib === b.uplink_kib && a.udp_priority === b.udp_priority &&
    a.interactive_bytes === b.interactive_bytes &&
    ['min_kib', 'start_kib', 'target_ms', 'queue_guard'].every(key => a.adaptive?.[key] === b.adaptive?.[key]);
}

function editTraffic(policy) {
  const form = el('traffic-form');
  fillTraffic(form, policy);
  const fields = form.elements;
  const active = trafficOptions(new FormData(form));
  fields.preset.value = [...fields.preset.options].find(option => option.value &&
    sameTraffic(trafficPreset(option.value, fields), active))?.value ?? '';
  el('traffic-result').textContent = '';
}

el('traffic-reset').onclick = () => editTraffic(latest.room.traffic);
el('traffic-form').onsubmit = async event => {
  event.preventDefault();
  const form = event.target;
  const button = event.submitter;
  const draft = trafficOptions(new FormData(form));
  const generation = latest.generation;
  button.disabled = true;
  try {
    const sample = await api('/api/traffic', {generation, traffic: draft});
    if (latest.generation !== generation) return;
    update(sample);
    el('traffic-result').textContent = '已应用到本机的所有成员通道。';
  } catch (error) {
    el('traffic-result').textContent = error.message;
  } finally {
    button.disabled = false;
  }
};

el('host-form').onsubmit = event => {
  event.preventDefault();
  const form = new FormData(event.target);
  action(event.submitter, async () => update(await api('/api/host', {
    relay: form.get('relay').trim(), mappings: hostMappings(),
    lifetime_minutes: Number(form.get('lifetime')) || null, ...accessOptions(form),
  })));
};
el('guest-form').onsubmit = event => {
  event.preventDefault();
  const form = new FormData(event.target);
  action(event.submitter, async () => {
    update(await api('/api/join', {
      invite: form.get('invite').trim(), local_ports: localPorts(form.get('port')), ...accessOptions(form),
    }));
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
  if (latest && (sample.generation < latest.generation ||
      (sample.generation === latest.generation && sample.time_ms < latest.time_ms))) return;
  stale = false;
  clearTimeout(sampleTimeout);
  if (sample.room) sampleTimeout = setTimeout(markStale, Math.max(0, sample.time_ms + 3000 - Date.now()));
  if (!latest || sample.generation !== latest.generation) {
    samples = [];
    memberTableKey = '';
    mappingListKey = '';
    el('invite-code').value = '';
  }
  if (sample.room && (sample.generation !== latest?.generation ||
      !sameTraffic(sample.room.traffic, latest?.room?.traffic))) {
    editTraffic(sample.room.traffic);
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
  const policy = room.traffic;
  const mode = policy.adaptive?.queue_guard ? '自动调速 · 排队保护' : policy.adaptive ? '自动调速' : policy.uplink_kib ? '固定上限' : '不限速';
  el('traffic-summary').textContent = mode + (policy.uplink_kib ? ' · ' + policy.uplink_kib + ' KiB/s' : '') + (policy.interactive_bytes ? ' · 交互优先 ' + policy.interactive_bytes + ' B' : '');
  el('sample-time').textContent = '更新于 ' + new Date(sample.time_ms).toLocaleTimeString();
  el('room-title').textContent = host ? '房主控制台' : '已加入的房间';
  el('host-link').hidden = !host;
  el('invite-controls').hidden = !host;
  renderMappings(room, host);
  el('relay-path').textContent = pathName(room.link.path) + (room.link.tcp_links ? ' × ' + room.link.tcp_links : '');
  const quality = qualityNote(room.link.quality);
  el('quality-note').textContent = quality;
  el('quality-note').hidden = !quality;
  el('relay-rtt').textContent = milliseconds(room.link.rtt_ms);
  const wire = room.link.wire;
  el('wire-sent').textContent = formatBytes(wire?.sent);
  el('wire-received').textContent = formatBytes(wire?.received);
  el('wire-lost-packets').textContent = wire?.lost_packets == null ? '未知' : `${wire.lost_packets} 包`;
  el('wire-note').textContent = room.link.path === 'quic' ? '统计 UDP 载荷字节，含 QUIC 协议开销与重传。'
    : room.link.path === 'tcp' ? '统计 TCP 套接字字节，含 TLS 记录和握手。' : '';
  if (!el('room-policy').disabled) el('room-policy').value = room.link.policy;
  const reason = room.link.reason;
  let detail = reason ? reason + '。' : '';
  if (reason && room.online) detail += '若游戏断开，请用原地址重新连接。';
  if (!room.online && reason?.startsWith('未能恢复')) {
    detail += host ? '请检查中继，离开后重新开房。' : '请确认房主仍在线，离开后重新加入。';
  }
  el('link-reason').hidden = !detail;
  if (el('link-reason').textContent !== detail) el('link-reason').textContent = detail;
  el('member-table').hidden = !room.members.length;
  el('member-note').textContent = room.members.length
    ? '在实时流量中切换查看范围。' + (host ? '上行和下行以加入者为准。' : '')
    : '还没有成员加入。复制邀请发给朋友吧。';
  members(room);
  draw();
}

function renderMappings(room, host) {
  const key = JSON.stringify([room.role, room.mappings]);
  if (mappingListKey === key) return;
  mappingListKey = key;
  const title = el('mapping-heading');
  title.textContent = host ? '端口映射' : '填入游戏的本地地址';
  const entries = room.mappings.map((mapping, index) => {
    const {tcp, udp} = host ? mapping : mapping.offer;
    const config = udp || tcp;
    const labelText = `${udp ? 'UDP' : 'TCP'} ${index + 1}`;
    const item = document.createElement('li');
    const row = document.createElement('div');
    row.className = 'mapping-address';
    if (host) {
      const label = document.createElement('strong');
      label.textContent = labelText;
      const address = document.createElement('code');
      address.textContent = config.target;
      row.append(label, address);
    } else {
      const label = document.createElement('label');
      label.textContent = labelText;
      const address = document.createElement('input');
      address.readOnly = true;
      address.value = mapping.address;
      if (index === 0) address.id = 'game-address';
      const button = document.createElement('button');
      button.type = 'button';
      button.textContent = '复制地址';
      button.setAttribute('aria-label', `复制 ${labelText} 地址`);
      button.onclick = () => copy(address, '游戏地址已复制。');
      label.append(address);
      row.append(label, button);
    }
    item.append(row);
    const meta = document.createElement('small');
    const framing = udp ? `配置上限 ${udp.max_payload} B · 空闲回收 ${udp.idle_seconds} 秒`
      : `块上限 ${tcp.chunk_bytes} B`;
    const lz4 = config.compression.lz4;
    meta.textContent = `${framing} · ${lz4 ? `LZ4 ≥ ${lz4.min_bytes} B` : '压缩关闭'}`;
    item.append(meta);
    return item;
  });
  el('room-mappings').replaceChildren(...entries);
}

const pathName = path => path === 'quic' ? 'QUIC' : path === 'tcp' ? 'TCP/TLS' : '—';
el('room-policy').onchange = event => action(event.currentTarget, async () => {
  await api('/api/policy', {policy: event.currentTarget.value});
  message('接入策略已更新。');
});

const milliseconds = value => value == null ? '—' : `${value.toFixed(1)} ms`;
const codecTime = nanoseconds => `${(nanoseconds / 1e6).toFixed(3)} ms`;

function qualityNote({state, window: sample}) {
  const label = {
    observing: '自动选路 · 监测中', degraded: '自动选路 · 线路波动',
    cooling_down: '自动选路 · 等待复测', probing_quic: '自动选路 · 正在复测 QUIC',
    switching: '正在重建接入',
  }[state];
  if (!label) return '';
  if (!sample || state === 'switching') return label;
  const loss = sample.loss_percent == null ? '—' : sample.loss_percent.toFixed(2) + '%';
  return label + '。最近一次 QUIC 采样：RTT 中位数 ' + milliseconds(sample.median_rtt_ms)
    + ' · 抖动 ' + milliseconds(sample.jitter_ms) + ' · 估计丢包 ' + loss
    + ' · 超时 ' + sample.probe_timeouts + '/' + (sample.probe_timeouts + sample.probe_samples);
}

function deliveryNote(probe) {
  if (!probe.samples) return '端到端可靠探测 · 等待回显';
  const rates = [50, 100, 200].map(ms => {
    const ratio = probe['within_' + ms + '_ms'] / probe.samples;
    return ms + ' ms 内 ' + (ratio * 100).toFixed(1) + '%';
  });
  return '端到端可靠探测 · 最近 ' + probe.samples + ' 次（含超时） · ' + rates.join(' · ');
}

function mappingMetrics(mappings, host) {
  const details = document.createElement('details');
  details.className = 'mapping-metrics';
  const summary = document.createElement('summary');
  const list = document.createElement('ul');
  for (const [index, mapping] of mappings.entries()) {
    const item = document.createElement('li');
    const label = document.createElement('strong');
    label.textContent = `${(host ? mapping.udp : mapping.offer.udp) ? 'UDP' : 'TCP'} ${index + 1}`;
    item.append(label, document.createElement('div'), document.createElement('small'), document.createElement('small'));
    list.append(item);
  }
  const delivery = document.createElement('small');
  delivery.className = 'probe-delivery';
  const feedback = document.createElement('small');
  feedback.className = 'feedback';
  details.append(summary, feedback, delivery, list);
  return details;
}

function members(room) {
  const host = room.role === 'host';
  const udp = room.mappings.some(mapping => host ? !!mapping.udp : !!mapping.offer.udp);
  const key = `${room.role}:${udp}:` + room.members.map(member => `${member.id}:${member.online}`).join(',');
  if (memberTableKey !== key) {
    memberTableKey = key;
    el('udp-column').hidden = !udp;
    el('member-actions').hidden = !host;
    const container = el('members');
    container.replaceChildren();
    const select = el('scope');
    const previous = select.value;
    select.replaceChildren(new Option(host ? '房间总计' : '我的连接', 'all'));
    if (host) select.add(new Option('房主本机', 'host'));
    select.add(new Option('本机中继线路', 'wire'));
    const headings = [...el('member-table').querySelectorAll('th:not([hidden])')];
    for (const member of room.members) {
      if (host) select.add(new Option(`成员 ${member.id}`, member.id));
      const row = container.insertRow();
      row.insertCell().textContent = host ? `成员 ${member.id}` : '本机';
      row.insertCell().textContent = member.online ? '在线' : '离线';
      row.insertCell();
      row.insertCell();
      row.insertCell();
      if (udp) {
        const cell = row.insertCell();
        cell.className = 'udp-stats';
        cell.append(document.createElement('div'), document.createElement('small'),
          document.createElement('small'), document.createElement('small'));
      }
      row.insertCell().append(mappingMetrics(room.mappings, host));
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
      }

      for (const cell of row.cells) cell.dataset.label = headings[cell.cellIndex].textContent;
    }
    if ([...select.options].some(option => option.value === previous)) select.value = previous;
  }
  for (const [index, member] of room.members.entries()) {
    const row = el('members').rows[index];
    row.cells[2].textContent = milliseconds(member.online ? member.counters.rtt_ms : null);
    row.cells[3].textContent = member.online && member.counters.remote_relay_path
      ? pathName(member.counters.remote_relay_path) + ' · ' + milliseconds(member.counters.remote_relay_rtt_ms) : '—';
    row.cells[4].textContent = member.online ? member.counters.connections : '—';
    if (udp) {
      const {udp_associations, udp_budget, udp_oversize, udp_dropped, udp_rejected} = member.counters;
      const [active, dropped, queues, tag] = row.cells[5].children;
      const budget = udp_budget == null ? '—' : `${udp_budget} B`;
      active.textContent = member.online ? `关联 ${udp_associations} · 原样报文上限 ${budget}` : '—';
      dropped.textContent = `超限 ${udp_oversize} · 丢弃 ${udp_dropped} · 拒收 ${udp_rejected}`;
      queues.textContent = `其中发送队列满 ${member.counters.udp_send_full} · 接收队列满 ${member.counters.udp_receive_full} · 上行限速丢弃 ${member.counters.udp_limited}`;
      tag.textContent = member.counters.circuit_tag ? `诊断编号 ${member.counters.circuit_tag}` : '';
    }
    const mappings = row.querySelector('.mapping-metrics');
    mappings.hidden = !member.online;
    const cap = member.counters.uplink_kib;
    mappings.querySelector('summary').textContent = room.mappings.length + ' 条映射' + (cap ? ' · 上行 ' + cap + ' KiB/s' : '');
    const {feedback, promoted} = member.counters;
    const lines = [];
    if (feedback) {
      const decision = {sampling: '采样中', idle: '低负载', increase: '提速', decrease: '降速', timeout: '探测超时', guard: '提前降速', hold: '保持'}[feedback.decision];
      const rate = feedback.delivered_kib_s == null ? '—' : feedback.delivered_kib_s + ' KiB/s';
      const delay = feedback.queue_ms == null ? '—' : feedback.queue_ms + ' ms';
      lines.push('自动调速 · ' + decision, '对端实收 ' + rate, 'RTT 增量 ' + delay);
      if (room.traffic.adaptive?.queue_guard) lines.push('累计提前降速 ' + feedback.guard_cuts + ' 次');
    }
    if (room.traffic.interactive_bytes || promoted) lines.push('累计优先发送 ' + promoted + ' 块');
    mappings.querySelector('.feedback').textContent = lines.join(' · ');
    mappings.querySelector('.probe-delivery').textContent = deliveryNote(member.counters.probe_delivery);
    for (const [mapping, item] of [...mappings.querySelectorAll('li')].entries()) {
      const counts = member.counters.mappings[mapping];
      const [, traffic, codec, limit] = item.children;
      const config = host ? room.mappings[mapping] : room.mappings[mapping].offer;
      const budget = member.counters.udp_budget;
      limit.textContent = config.udp && budget != null
        ? `本机不压缩时最多发送 ${Math.min(config.udp.max_payload, budget)} B` : '';
      traffic.textContent = counts ? `原始发送 ${formatBytes(counts.tx_input_bytes)} → 编码 ${formatBytes(counts.tx_encoded_bytes)} · 收到 ${formatBytes(counts.rx_payload_bytes)}` : '—';
      codec.textContent = counts ? `压缩 ${counts.compressed_frames} 帧 · 压缩耗时 ${codecTime(counts.compression_ns)} · 解压耗时 ${codecTime(counts.decompression_ns)}` : '';
    }
  }
}

function values(sample, scope) {
  const room = sample.room;
  if (scope === 'wire') {
    if (!room.online || !room.link.wire || room.link.wire_epoch == null) return null;
    return {members: room.link.wire_epoch, upstream: room.link.wire.sent,
      downstream: room.link.wire.received, rtt: room.link.rtt_ms};
  }
  const host = room.role === 'host';
  const active = room.members.filter(member => member.online && (scope === 'all' || scope === 'host' || String(member.id) === scope));
  if (!room.online || (!host && !active.length) || (!active.length && scope !== 'all' && scope !== 'host')) return null;
  const sum = key => {
    const amounts = active.map(({counters}) => counters[key]);
    return amounts.some(amount => amount == null) ? null : amounts.reduce((total, amount) => total + amount, 0);
  };
  const upstream = sum(host && scope !== 'host' ? 'received' : 'remote_received');
  const downstream = sum(host && scope !== 'host' ? 'remote_received' : 'received');
  return {members: [room.link.path, ...active.map(member => [member.id, member.counters.circuit_tag, member.counters.remote_relay_path].join(':'))].join(','), upstream, downstream,
    rtt: active.length === 1 ? active[0].counters.rtt_ms : null};
}

function formatBytes(value) {
  if (value == null) return '—';
  if (value >= 1073741824) return `${(value / 1073741824).toFixed(2)} GiB`;
  if (value >= 1048576) return `${(value / 1048576).toFixed(1)} MiB`;
  if (value >= 1024) return `${(value / 1024).toFixed(1)} KiB`;
  return `${Math.round(value)} B`;
}
const rate = value => value == null ? '—' : `${formatBytes(value)}/s`;

function draw() {
  if (!latest?.room) return;
  const scope = el('scope').value;
  const wire = scope === 'wire';
  el('up-label').textContent = el('up-legend').textContent = wire ? '发往中继' : '上行';
  el('down-label').textContent = el('down-legend').textContent = wire ? '来自中继' : '下行';
  el('traffic-direction').textContent = wire ? '本机与中继之间的线路流量'
    : scope === 'host' ? '房主视角 · 上行发往加入者' : '加入者视角 · 上行发往房主';
  const room = latest.room;
  const online = room.members.filter(member => member.online).length;
  const showCount = room.role === 'host' && (scope === 'all' || scope === 'host') && online !== 1;
  el('rtt-label').textContent = wire ? '到中继的延迟' : showCount ? '在线成员' : '联机延迟';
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
  el('up-rate').textContent = stale ? '—' : rate(points.at(-1)?.up);
  el('down-rate').textContent = stale ? '—' : rate(points.at(-1)?.down);
  el('rtt').textContent = stale || !room.online ? '—' : showCount
    ? String(online)
    : milliseconds(values(latest, scope)?.rtt);
  const canvas = el('chart');
  canvas.setAttribute('aria-label', wire ? '最近 15 分钟的本机中继线路曲线' : '最近 15 分钟的游戏载荷曲线');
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
  const measured = points.flatMap(point => [point.up, point.down]).filter(value => value != null);
  const peak = measured.length ? Math.max(...measured) : null;
  const ceiling = Math.max(1, peak);
  const latestTime = latest.time_ms;
  const horizon = Math.min(900000, Math.max(10000, latestTime - (points[0]?.time || latestTime)));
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
      else {
        ctx.moveTo(x, y);
        ctx.fillRect(x - 1, y - 1, 2, 2);
      }
      drawing = true;
    }
    ctx.stroke();
  }
  el('scale').textContent = peak != null ? `${horizon < 60000 ? Math.ceil(horizon / 1000) + ' 秒' : Math.ceil(horizon / 60000) + ' 分钟'} · 峰值 ${rate(peak)}` : '等待流量样本';
}
el('scope').onchange = draw;
window.addEventListener('resize', draw);

async function start() {
  const initial = await api('/api/status');
  el('host-form').elements.relay.value = initial.relay;
  el('relay-help').hidden = !!initial.relay;
  for (const field of document.querySelectorAll('[name=tcp_links]')) {
    field.placeholder = '默认 ' + initial.tcp_links + ' 条';
  }
  latest = initial.latest;
  if (latest.room) editTraffic(latest.room.traffic);
  samples = initial.history;
  update(latest);
  stream = new EventSource('/api/events');
  stream.onmessage = event => update(JSON.parse(event.data));
  stream.onerror = markStale;
}

function markStale() {
  if (stale) return;
  stale = true;
  el('status').dataset.online = false;
  el('status').lastElementChild.textContent = '本地状态未更新';
  el('sample-time').textContent = '最后更新 ' + new Date(latest.time_ms).toLocaleTimeString();
  for (const id of ['up-rate', 'down-rate', 'rtt', 'relay-rtt', 'relay-path', 'wire-sent', 'wire-received']) {
    el(id).textContent = '—';
  }
  el('wire-lost-packets').textContent = '未知';
  el('wire-note').textContent = '';
  el('quality-note').hidden = true;
  el('traffic-summary').textContent = '等待更新';
  el('link-reason').hidden = true;
  el('member-table').hidden = true;
  el('member-note').textContent = '等待本地客户端更新。请确认 Linker 仍在运行。';
}
start().catch(error => message(error.message, true));
