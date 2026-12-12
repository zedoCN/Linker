import type { Mapping, Path } from './types'

export const pathName = (path: Path) => path === 'tcp' ? 'TCP/TLS' : path === 'quic' ? 'QUIC' : '—'
export const ms = (n?: number | null) => n == null ? '—' : n.toFixed(1) + ' ms'
export const memberName = (id: number) => '成员 ' + String(id).padStart(2, '0')

export function bytes(value?: number | null) {
  if (value == null) return '—'
  const i = Math.min(3, Math.floor(Math.log(Math.max(value, 1)) / Math.log(1024)))
  return (value / 1024 ** i).toFixed(i ? 1 : 0) + ' ' + ['B', 'KiB', 'MiB', 'GiB'][i]
}

export function describe(mapping: Mapping) {
  const offer = 'offer' in mapping ? mapping.offer : mapping
  const config = offer.tcp ?? offer.udp
  return {
    address: 'address' in mapping ? mapping.address : config.target!,
    protocol: offer.tcp ? 'TCP' : 'UDP',
    maxPayload: offer.udp?.max_payload,
    size: offer.tcp ? '块上限 ' + offer.tcp.chunk_bytes + ' B'
      : '报文上限 ' + offer.udp.max_payload + ' B · 空闲回收 ' + offer.udp.idle_seconds + ' 秒',
    codec: config.compression === 'off' ? '压缩关闭' : 'LZ4 ≥ ' + config.compression.lz4.min_bytes + ' B',
  }
}
