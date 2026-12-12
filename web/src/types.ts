import type { TrafficPolicy } from './traffic'

export type Path = 'quic' | 'tcp' | null
export type Policy = 'auto' | 'prefer_udp' | 'tcp_only'
interface Quality {
  state: 'disabled' | 'observing' | 'degraded' | 'cooling_down' | 'probing_quic' | 'switching'
  probes: number
  consecutive_windows: number
  window: null | {
    probe_samples: number
    probe_timeouts: number
    loss_percent: number | null
    median_rtt_ms: number | null
    jitter_ms: number | null
  }
}
export interface Link {
  path: Path
  rtt_ms: number | null
  reason: string | null
  policy: Policy
  quality: Quality
  tcp_links: number | null
  wire_epoch: number | null
  wire: null | { sent: number; received: number; lost_packets: number | null; sent_packets: number | null }
}
type MappingConfig = { target?: string; compression: 'off' | { lz4: { min_bytes: number } } }
type Offer =
  | { tcp: MappingConfig & { chunk_bytes: number }; udp?: never }
  | { udp: MappingConfig & { max_payload: number; idle_seconds: number }; tcp?: never }
export type Mapping = Offer | { address: string; offer: Offer }

export interface Counters {
  probe_delivery: { samples: number; within_50_ms: number; within_100_ms: number; within_200_ms: number }
  sent: number
  received: number
  remote_received: number | null
  rtt_ms: number | null
  remote_relay_rtt_ms: number | null
  remote_relay_path: Path
  connections: number
  circuit_tag: string | null
  udp_budget: number | null
  udp_associations: number
  udp_oversize: number
  udp_dropped: number
  udp_send_full: number
  udp_receive_full: number
  udp_rejected: number
  udp_limited: number
  uplink_kib: number
  promoted: number
  feedback: null | {
    decision: 'sampling' | 'idle' | 'increase' | 'decrease' | 'timeout' | 'guard' | 'hold'
    guard_cuts: number
    queue_ms: number | null
    delivered_kib_s: number | null
  }
  mappings: {
    tx_input_bytes: number
    tx_encoded_bytes: number
    rx_payload_bytes: number
    compressed_frames: number
    compression_ns: number
    decompression_ns: number
  }[]
}
export interface Member { id: number; online: boolean; counters: Counters }
export interface Room {
  role: 'host' | 'guest'
  online: boolean
  address: string | null
  mappings: Mapping[]
  link: Link
  traffic: TrafficPolicy
  members: Member[]
}
export interface Sample { time_ms: number; generation: number; room: Room | null }
export interface Status { latest: Sample; history: Sample[]; relay: string; tcp_links: number }
