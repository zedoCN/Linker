// End-to-end browser check using only isolated loopback processes and identities.
import { chromium } from 'playwright-core';
import { spawn, execFileSync } from 'node:child_process';
import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import net from 'node:net';
import dgram from 'node:dgram';
import assert from 'node:assert/strict';

const root = resolve(import.meta.dirname, '../..');
const temp = await mkdtemp(join(tmpdir(), 'linker-browser-'));
const processes = [];
const errors = [];
let browser, echo, udpEcho, stopLoad = false, load;
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));

async function start(binary, args) {
  const child = spawn(join(root, 'target/release', binary), args, { stdio: ['ignore', 'pipe', 'pipe'] });
  processes.push(child);
  return await new Promise((resolve, reject) => {
    let output = '';
    const timer = setTimeout(() => reject(new Error(`${binary} did not announce address`)), 10000);
    child.once('error', reject);
    child.once('exit', code => reject(new Error(`${binary} exited before ready: ${code}`)));
    child.stdout.on('data', chunk => {
      output += chunk;
      const address = output.match(/127\.0\.0\.1:\d+/)?.[0];
      if (address) { clearTimeout(timer); resolve(address); }
    });
  });
}
async function status(page) {
  return page.evaluate(async () => {
    const response = await fetch('/api/status');
    if (!response.ok) throw new Error(`status HTTP ${response.status}`);
    return response.json();
  });
}
async function waitFor(fn, description, timeout = 20000) {
  const end = Date.now() + timeout;
  while (Date.now() < end) {
    const value = await fn();
    if (value) return value;
    await delay(200);
  }
  throw new Error(`Timed out: ${description}`);
}
async function noOverflow(page, label) {
  const dimensions = await page.evaluate(() => ({
    viewport: document.documentElement.clientWidth,
    content: document.documentElement.scrollWidth,
    offenders: [...document.querySelectorAll('body *')].filter(e => e.getBoundingClientRect().right > document.documentElement.clientWidth + 1).slice(0, 8).map(e => ({ tag: e.tagName, class: e.className, right: Math.round(e.getBoundingClientRect().right) })),
  }));
  assert.ok(dimensions.content <= dimensions.viewport, `${label}: horizontal overflow ${JSON.stringify(dimensions)}`);
}
async function screenshot(page, name) {
  if (process.env.LINKER_SCREENSHOTS) {
    await mkdir(process.env.LINKER_SCREENSHOTS, { recursive: true });
    await page.screenshot({ path: join(process.env.LINKER_SCREENSHOTS, `${name}.png`), fullPage: true, animations: 'disabled',
      mask: [page.locator('[name=invite]'), page.locator('[aria-label=待复制内容]')] });
  }
}
async function udpTraffic(address) {
  const [host, port] = address.split(':');
  const socket = dgram.createSocket('udp4');
  const payload = Buffer.from('Linker UDP loopback verification');
  try {
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('UDP echo timeout')), 10000);
      socket.once('error', reject);
      socket.once('message', data => {
        clearTimeout(timer);
        try { assert.deepEqual(data, payload); resolve(); } catch (error) { reject(error); }
      });
      socket.send(payload, Number(port), host);
    });
  } finally { socket.close(); }
}
async function variableTraffic(address) {
  const [host, port] = address.split(':');
  const socket = net.connect(Number(port), host);
  let sent = 0, received = 0;
  let failure;
  socket.on('error', error => { failure = error; });
  socket.on('data', data => {
    if (!data.every(byte => byte === 0x71)) failure = new Error('variable echo mismatch');
    received += data.length;
  });
  await new Promise((resolve, reject) => { socket.once('connect', resolve); socket.once('error', reject); });
  try {
    const start = Date.now();
    while (!stopLoad && !failure) {
      const rate = [20, 70, 130, 45, 110][Math.floor((Date.now() - start) / 3000) % 5];
      const payload = Buffer.alloc(Math.round(rate * 1024 / 10), 0x71);
      socket.write(payload); sent += payload.length;
      await delay(100);
    }
    await waitFor(() => failure || received === sent, 'variable TCP echo drain', 10000);
    if (failure) throw failure;
    assert.equal(received, sent);
  } finally { socket.destroy(); }
}
async function echoTraffic(address) {
  const [host, port] = address.split(':');
  const payload = Buffer.alloc(128 * 1024, 0x5a);
  await new Promise((resolve, reject) => {
    const socket = net.connect(Number(port), host);
    const chunks = [];
    let size = 0;
    socket.setTimeout(10000, () => socket.destroy(new Error('TCP echo timeout')));
    socket.on('connect', () => socket.write(payload));
    socket.on('data', chunk => {
      chunks.push(chunk); size += chunk.length;
      if (size >= payload.length) {
        try { assert.deepEqual(Buffer.concat(chunks), payload); socket.end(); resolve(); }
        catch (error) { socket.destroy(); reject(error); }
      }
    });
    socket.on('error', reject);
  });
}
try {
  const config = join(temp, 'openssl.cnf'), cert = join(temp, 'relay.pem'), key = join(temp, 'relay.key');
  await writeFile(config, '[req]\nprompt = no\ndistinguished_name = dn\nx509_extensions = ext\n[dn]\nCN = Linker loopback test\n[ext]\nsubjectAltName = IP:127.0.0.1\n');
  execFileSync('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes', '-days', '1', '-config', config, '-out', cert, '-keyout', key], { stdio: 'ignore' });
  echo = net.createServer(socket => socket.pipe(socket));
  await new Promise((resolve, reject) => { echo.once('error', reject); echo.listen(0, '127.0.0.1', resolve); });
  udpEcho = dgram.createSocket('udp4');
  udpEcho.on('message', (data, peer) => udpEcho.send(data, peer.port, peer.address));
  await new Promise(resolve => udpEcho.bind(0, '127.0.0.1', resolve));
  const relay = await start('linker-relay', ['127.0.0.1:0', cert, key, '16', '1048576']);
  const clientArgs = ['--no-open', '--relay', relay, '--relay-ca', cert, '--identity'];
  const hostAddress = await start('linker', [...clientArgs, join(temp, 'host.key')]);
  const guestAddress = await start('linker', [...clientArgs, join(temp, 'guest.key')]);
  browser = await chromium.launch({ headless: true, executablePath: process.env.CHROME_PATH || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' });
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const host = await context.newPage(), guest = await context.newPage();
  for (const page of [host, guest]) {
    page.on('pageerror', error => errors.push(`pageerror: ${error.message}`));
    page.on('console', message => { if (message.type() === 'error' && /content security policy|CSP/i.test(message.text())) errors.push(`CSP: ${message.text()}`); });
    await page.addInitScript(() => document.addEventListener('securitypolicyviolation', event => console.error(`CSP violation: ${event.violatedDirective}`)));
  }
  await Promise.all([host.goto(`http://${hostAddress}`), guest.goto(`http://${guestAddress}`)]);
  await host.locator('#host-form [name=target]').fill(`127.0.0.1:${echo.address().port}`);
  await host.locator('#mapping-add').click();
  await host.locator('#host-form [name=protocol]').nth(1).selectOption('udp');
  await host.locator('#host-form [name=target]').nth(1).fill(`127.0.0.1:${udpEcho.address().port}`);
  await noOverflow(host, 'setup');
  await screenshot(host, 'setup');
  await host.locator('#host-form .primary').click();
  await waitFor(async () => (await status(host)).latest.room?.online, 'host online');
  // Exercise the actual copy button without changing the user's clipboard.
  await host.evaluate(() => {
    Object.defineProperty(navigator, 'clipboard', { value: { writeText: async text => { window.roomInvite = text; } } });
  });
  await host.locator('#copy-invite').click();
  await host.waitForFunction(() => !!window.roomInvite);
  const invite = await host.evaluate(async () => {
    const response = await fetch('/api/invite');
    if (!response.ok) throw new Error(`invite HTTP ${response.status}`);
    const copied = window.roomInvite;
    delete window.roomInvite;
    if ((await response.json()).invite !== copied) throw new Error('copied invitation mismatch');
    return copied;
  });
  assert.ok(invite, 'missing invite');
  await guest.locator('#show-guest').click();
  await guest.locator('#guest-form [name=invite]').fill(invite);
  await guest.locator('#guest-form .primary').click();
  const room = await waitFor(async () => {
    const room = (await status(guest)).latest.room;
    return room?.online && room.members.some(member => member.online) && room.mappings[0]?.address && room;
  }, 'guest joined');
  await waitFor(async () => (await status(host)).latest.room?.members.some(member => member.online), 'host sees guest');
  await echoTraffic(room.mappings[0].address);
  await udpTraffic(room.mappings[1].address);
  await waitFor(async () => {
    const counters = (await status(host)).latest.room?.members[0]?.counters;
    return counters && (counters.received > 0 || counters.remote_received > 0);
  }, 'traffic counters');
  await host.locator('[data-member]').first().click();
  assert.equal(await host.locator('[data-member]').first().getAttribute('aria-pressed'), 'true');
  await waitFor(async () => (await status(host)).latest.room?.members[0]?.counters.rtt_ms != null, 'member RTT');
  await waitFor(async () => await host.locator('.chart:not(.empty)').count(), 'chart samples');
  await host.getByRole('group', { name: '曲线时间范围' }).getByRole('button', { name: '5 分钟', exact: true }).click();
  assert.equal(await host.getByRole('group', { name: '曲线时间范围' }).getByRole('button', { name: '5 分钟', exact: true }).getAttribute('aria-pressed'), 'true');
  const chart = host.locator('.chart');
  await chart.focus();
  await chart.press('ArrowLeft');
  await host.locator('.tooltip').waitFor({ state: 'visible' });
  await host.getByRole('button', { name: '延迟', exact: true }).click();
  await waitFor(async () => await host.locator('.chart:not(.empty)').count(), 'RTT chart samples');
  await host.locator('.chart').focus();
  await host.locator('.chart').press('ArrowLeft');
  await host.locator('.tooltip').waitFor({ state: 'visible' });
  await host.getByRole('button', { name: '流量', exact: true }).click();
  await host.getByText('成员与线路诊断', { exact: true }).click();
  await host.getByText('逐映射收发与压缩', { exact: true }).waitFor({ state: 'visible' });
  await host.getByText('成员与线路诊断', { exact: true }).click();
  await host.getByRole('group', { name: '曲线时间范围' }).getByRole('button', { name: '1 分钟', exact: true }).click();
  if (process.env.LINKER_SCREENSHOTS) {
    load = variableTraffic(room.mappings[0].address);
    await delay(20000);
  }
  await noOverflow(host, 'host room');
  await screenshot(host, 'host');
  await host.locator('#settings').click();
  const preset = host.locator('#traffic-form [name=preset]');
  await preset.selectOption('weak');
  await host.locator('#traffic-form [name=uplink_kib]').fill('96');
  await preset.selectOption('latency');
  assert.equal(await host.locator('#traffic-form [name=start_kib]').inputValue(), '96');
  await host.getByRole('button', { name: '撤销编辑' }).click();
  assert.equal(await host.locator('#traffic-form [name=rate_mode]').inputValue(), 'off');
  await preset.selectOption('latency');
  await noOverflow(host, 'traffic settings');
  await screenshot(host, 'policy');
  await host.locator('#traffic-form .primary').click();
  await waitFor(async () => (await status(host)).latest.room?.traffic?.adaptive?.queue_guard === true, 'latency policy applied');
  await host.locator('#traffic-form').waitFor({ state: 'hidden' });
  assert.equal((await status(guest)).latest.room.traffic.adaptive, null);
  if (process.env.LINKER_SCREENSHOTS) await host.locator('.toast').waitFor({ state: 'hidden' });
  await noOverflow(guest, 'guest room');
  await screenshot(guest, 'guest');
  for (const width of [375, 320]) {
    await host.setViewportSize({ width, height: 800 });
    await host.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await screenshot(host, `host-${width}`);
    await noOverflow(host, `${width}px`);
    await guest.setViewportSize({ width, height: 800 });
    await guest.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await screenshot(guest, `guest-${width}`);
    await noOverflow(guest, `guest ${width}px`);
  }
  stopLoad = true;
  if (load) await load;
  await host.reload();
  await host.locator('[data-member]').first().waitFor();
  await host.locator('.chart:not(.empty)').waitFor();
  await host.getByRole('button', { name: '作废邀请' }).click();
  await host.locator('#confirm .primary').click();
  await waitFor(() => host.evaluate(async () => (await (await fetch('/api/invite')).json()).invite === null), 'invitation disabled');
  await host.getByRole('button', { name: '轮换邀请' }).click();
  await host.locator('#confirm .primary').click();
  await waitFor(() => host.evaluate(async () => !!(await (await fetch('/api/invite')).json()).invite), 'invitation rotated');
  await udpTraffic(room.mappings[1].address);
  await guest.locator('#leave').click();
  await guest.locator('#confirm .primary').click();
  await waitFor(async () => !(await status(guest)).latest.room, 'guest left');
  await host.locator('#leave').click();
  await host.locator('#confirm .primary').click();
  await waitFor(async () => !(await status(host)).latest.room, 'host left');
  assert.deepEqual(errors, [], errors.join('\n'));
  console.log('PASS: room creation, join, TCP and UDP echo, member selection, live policy, leave, CSP/page errors and responsive overflow');
} finally {
  stopLoad = true;
  if (load) await load.catch(() => {});
  await browser?.close();
  echo?.close();
  udpEcho?.close();
  for (const child of processes) child.kill('SIGTERM');
  await Promise.all(processes.map(child => new Promise(resolve => {
    if (child.exitCode !== null || child.signalCode !== null) return resolve();
    child.once('exit', resolve);
    setTimeout(() => { child.kill('SIGKILL'); resolve(); }, 2000).unref();
  })));
  await rm(temp, { recursive: true, force: true });
}
