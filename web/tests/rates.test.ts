import assert from 'node:assert/strict'
import test from 'node:test'
import { formatRate, ratePoints } from '../src/rates.ts'
import type { Sample } from '../src/types.ts'

type Room = NonNullable<Sample['room']>
type Member = Room['members'][number]

function member(
  id: number, received: number, remoteReceived: number | null, options: {
    circuit?: string; online?: boolean; path?: Member['counters']['remote_relay_path']; rtt?: number | null
  } = {},
): Member {
  return {
    id,
    online: options.online ?? true,
    counters: {
      received,
      remote_received: remoteReceived,
      circuit_tag: options.circuit ?? 'first',
      remote_relay_path: options.path ?? 'quic',
      rtt_ms: options.rtt === undefined ? 21 : options.rtt,
    } as Member['counters'],
  }
}

function sample(time: number, members: Member[], options: {
  online?: boolean; generation?: number; role?: Room['role']; link?: Partial<Room['link']>
} = {}): Sample {
  return {
    generation: options.generation ?? 1,
    time_ms: time,
    room: {
      role: options.role ?? 'host',
      online: options.online ?? true,
      link: { path: 'quic', ...options.link } as Room['link'],
      members,
    } as Room,
  }
}

function latest(samples: Sample[], scope = 'all') {
  const point = ratePoints(samples, scope, 60_000).at(-1)
  assert.ok(point)
  return point
}

test('uses guest perspective for room totals and member traffic', () => {
  const start = sample(1000, [member(1, 100, 500), member(2, 93, 710)])
  const end = sample(2000, [member(2, 132, 810, { rtt: 57 }), member(1, 208, 700)])
  const samples = [start, end]
  assert.deepEqual(latest(samples), { time: 2000, up: 147, down: 300, rtt: 57, connected: true })
  assert.deepEqual(latest(samples, '1'), { time: 2000, up: 108, down: 200, rtt: 21, connected: true })
  assert.deepEqual(latest(samples, 'host'), { time: 2000, up: 300, down: 147, rtt: 57, connected: true })

  const guest = [
    sample(1000, [member(1, 100, 500)], { role: 'guest' }),
    sample(2000, [member(1, 208, 700)], { role: 'guest' }),
  ]
  assert.deepEqual(latest(guest), { time: 2000, up: 200, down: 108, rtt: 21, connected: true })
})

test('keeps zero distinct from missing or reset counters in each direction', () => {
  const start = sample(1000, [member(1, 100, 100)])
  const unavailable = sample(2000, [member(1, 100, null, { rtt: null })])
  assert.deepEqual(latest([start, unavailable]), { time: 2000, up: 0, down: null, rtt: null, connected: true })
  const reset = sample(2500, [member(1, 95, 130)])
  assert.deepEqual(latest([start, reset]), { time: 2500, up: null, down: 20, rtt: 21, connected: true })
  const empty = latest([sample(1000, []), sample(2000, [])])
  assert.deepEqual([empty.up, empty.down], [0, 0])
  assert.equal(formatRate(0).value, '0')
  assert.equal(formatRate(null).value, '—')
})

test('breaks rate intervals across circuits, route changes, membership, long gaps and offline samples', () => {
  const start = sample(1000, [member(1, 100, 500)])
  for (const end of [
    sample(2000, [member(1, 300, 800, { circuit: 'second' })]),
    sample(2000, [member(1, 300, 800, { path: 'tcp' })]),
    sample(2000, [member(1, 300, 800)], { link: { path: 'tcp' } }),
    sample(2000, [member(1, 300, 800), member(2, 100, 200)]),
    sample(4001, [member(1, 300, 800)]),
    sample(2000, [member(1, 300, 800, { online: false })]),
    sample(2000, [member(1, 300, 800)], { online: false }),
  ]) {
    const point = latest([start, end])
    assert.deepEqual([point.up, point.down, point.connected], [null, null, false])
  }
  const idle = sample(2000, [member(1, 300, 800, { online: false })])
  const reconnect = sample(3000, [member(1, 1000, 1000, { rtt: 31 })])
  assert.deepEqual(latest([start, idle, reconnect], '1'), { time: 3000, up: null, down: null, rtt: 31, connected: false })
})

test('uses the wire epoch and local send and receive counters', () => {
  const wireSample = (time: number, sent: number, received: number, epoch: Room['link']['wire_epoch']) =>
    sample(time, [], { link: { wire_epoch: epoch, wire: { sent, received } as NonNullable<Room['link']['wire']>, rtt_ms: 13 } })
  const start = wireSample(1000, 100, 150, 1)
  const next = wireSample(2000, 125, 200, 1)
  const reconnect = wireSample(3000, 400, 500, 2)
  assert.deepEqual(latest([start, next], 'wire'), { time: 2000, up: 25, down: 50, rtt: 13, connected: true })
  assert.deepEqual(latest([start, next, reconnect], 'wire'), { time: 3000, up: null, down: null, rtt: 13, connected: false })
})

test('uses a predecessor outside the time window without mixing room generations', () => {
  const prev = sample(1000, [member(1, 100, 100)])
  const first = sample(2000, [member(1, 200, 300)])
  const end = sample(62_000, [member(1, 300, 500)])
  const points = ratePoints([prev, first, end], '1', 60_000)
  assert.deepEqual(points.map(({ time, up, down }) => [time, up, down]), [[2000, 100, 200], [62_000, null, null]])

  const replaced = sample(3000, [member(1, 300, 400)], { generation: 2 })
  assert.deepEqual(ratePoints([first, replaced], '1', 60_000), [
    { time: 3000, up: null, down: null, rtt: 21, connected: false },
  ])
})
