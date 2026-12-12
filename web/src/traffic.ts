export type Adaptive = {
  min_kib: number
  start_kib: number
  target_ms: number
  queue_guard: boolean
}

export type TrafficPolicy = {
  uplink_kib: number | null
  adaptive: Adaptive | null
  udp_priority: number
  interactive_bytes: number
}

export function defaultTraffic(): TrafficPolicy {
  return {
    uplink_kib: null,
    adaptive: null,
    udp_priority: 60,
    interactive_bytes: 0,
  }
}
