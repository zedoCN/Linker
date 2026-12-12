import type { Sample } from './types.ts'

export type RatePoint = {
  time: number
  up: number | null
  down: number | null
  rtt: number | null
  connected: boolean
}

type ScopeValues = {
  connection: string | number
  upstream: number | null
  downstream: number | null
  rtt: number | null
}

export function isMemberScope(scope: string) {
  return scope !== 'all' && scope !== 'host' && scope !== 'wire'
}

function scopeValues(sample: Sample, scope: string): ScopeValues | null {
  const room = sample.room
  if (!room?.online) return null

  if (scope === 'wire') {
    const link = room.link
    if (!link.wire || link.wire_epoch == null) return null
    return {
      connection: link.wire_epoch,
      upstream: link.wire.sent,
      downstream: link.wire.received,
      rtt: link.rtt_ms,
    }
  }

  const memberScope = isMemberScope(scope)
  const active = room.members.filter(member => member.online
    && (!memberScope || String(member.id) === scope))
  if (active.length === 0 && (room.role !== 'host' || memberScope)) return null

  let received = 0
  let remoteReceived: number | null = 0
  let rtt: number | null = null
  const circuits: string[] = []
  for (const member of active) {
    const counters = member.counters
    received += counters.received
    remoteReceived = remoteReceived == null || counters.remote_received == null
      ? null
      : remoteReceived + counters.remote_received
    if (counters.rtt_ms != null) rtt = Math.max(rtt ?? 0, counters.rtt_ms)
    circuits.push([member.id, counters.circuit_tag, counters.remote_relay_path].join(':'))
  }
  const hostReceiver = room.role === 'host' && scope !== 'host'
  return {
    connection: [room.link.path, ...circuits.sort()].join(','),
    upstream: hostReceiver ? received : remoteReceived,
    downstream: hostReceiver ? remoteReceived : received,
    rtt,
  }
}

function delta(before: number | null, after: number | null, elapsed: number) {
  return before != null && after != null && after >= before
    ? (after - before) * 1000 / elapsed
    : null
}

export function ratePoints(samples: readonly Sample[], scope: string, windowMs: number): RatePoint[] {
  const latest = samples.at(-1)
  if (!latest) return []

  const start = latest.time_ms - windowMs
  const points: RatePoint[] = []
  let previous: Sample | undefined
  let prior: ScopeValues | null = null
  for (const sample of samples) {
    if (sample.generation !== latest.generation) continue
    const current = scopeValues(sample, scope)
    if (sample.time_ms >= start) {
      const before = prior
      const elapsed = sample.time_ms - (previous?.time_ms ?? sample.time_ms)
      const continuous = before != null && current != null
        && before.connection === current.connection && elapsed > 0 && elapsed <= 3000
      points.push({
        time: sample.time_ms,
        up: continuous ? delta(before.upstream, current.upstream, elapsed) : null,
        down: continuous ? delta(before.downstream, current.downstream, elapsed) : null,
        rtt: current?.rtt ?? null,
        connected: continuous,
      })
    }
    previous = sample
    prior = current
  }
  return points
}

export function formatRate(value: number | null | undefined) {
  if (value == null) return { value: '—', unit: '' }
  if (value >= 1073741824) return { value: (value / 1073741824).toFixed(2), unit: 'GiB/s' }
  if (value >= 1048576) return { value: (value / 1048576).toFixed(1), unit: 'MiB/s' }
  if (value >= 1024) return { value: (value / 1024).toFixed(1), unit: 'KiB/s' }
  return { value: String(Math.round(value)), unit: 'B/s' }
}
