<script setup lang="ts">
import { computed } from 'vue'
import { bytes, describe, memberName, ms, pathName } from './format'
import { request, useSession } from './session'
import type { Member, Room } from './types'

const props = defineProps<{room:Room; selected?:Member; addresses:ReturnType<typeof describe>[]}>()
defineEmits<{revoke:[id:number]}>()
const session = useSession()
const host = props.room.role === 'host'
const link = computed(() => props.room.link)
const quality = computed(() => link.value.quality.window)
const members = computed(() => props.selected ? [props.selected] : props.room.members)
const udp = computed(() => props.addresses.some(item => item.protocol === 'UDP'))
const states = {
  disabled:'手动选路', observing:'监测中', degraded:'线路波动', cooling_down:'等待复测',
  probing_quic:'正在复测 QUIC', switching:'正在重建接入',
}
const decisions = {
  sampling:'采样中', idle:'低负载', increase:'提速', decrease:'降速', timeout:'探测超时', guard:'提前降速', hold:'保持',
}
const deadlines = [50, 100, 200] as const
function changePolicy(event:Event) {
  const field = event.target as HTMLSelectElement
  const policy = field.value
  session.run(async () => {
    await request<void>('/api/policy', { policy })
    session.notify('本机接入策略已更新')
  }).finally(() => { field.value = link.value.policy })
}
</script>
<template>
  <details class="box diagnostics">
    <summary>成员与线路诊断</summary>
    <div class="split flex-wrap">
      <div>
        <h3>本机到中继 · {{ pathName(link.path) }} · {{ ms(link.rtt_ms) }}</h3>
        <p class="muted">{{ states[link.quality.state] }} <span v-if="link.tcp_links"> · TCP 接入 {{ link.tcp_links }} 条</span></p>
      </div>
      <label>本机接入策略
        <select id="room-policy" :value="link.policy" :disabled="session.busy" @change="changePolicy">
          <option value="auto">自动</option><option value="prefer_udp">优先 UDP</option><option value="tcp_only">仅 TCP</option>
        </select>
      </label>
    </div>
    <p>线路累计发送 {{ bytes(link.wire?.sent) }} · 接收 {{ bytes(link.wire?.received) }} · QUIC 丢包估计 {{ link.wire?.lost_packets ?? '—' }}</p>
    <p class="muted" v-if="link.path">{{ link.path === 'quic' ? '统计 UDP 载荷字节，含 QUIC 开销和重传。' : '统计 TCP 套接字字节，含 TLS 记录和握手。' }}</p>
    <p v-if="quality">上次 QUIC 采样 · RTT 中位数 {{ ms(quality.median_rtt_ms) }} · 抖动 {{ ms(quality.jitter_ms) }} · 丢包 {{ quality.loss_percent == null ? '—' : quality.loss_percent.toFixed(2)+'%' }} · 超时 {{ quality.probe_timeouts }}/{{ quality.probe_timeouts + quality.probe_samples }}</p>

    <h3 class="section">端口映射</h3>
    <p v-for="(a,i) in addresses" :key="i">
      {{ a.protocol }} {{ i+1 }}　<code>{{ a.address }}</code> · {{ a.size }} · {{ a.codec }}
    </p>
    <section v-for="{ id, counters:c, online } in members" :key="id" class="section">
      <div class="split flex-wrap">
        <h3>{{ host ? memberName(id) : '本机' }} · {{ online ? '在线' : '离线' }}</h3>
        <button v-if="host" class="danger" :disabled="session.busy" @click="$emit('revoke', id)">撤销成员</button>
      </div>
      <template v-if="online">
        <p>联机延迟 {{ ms(c.rtt_ms) }} · 对端到中继 {{ pathName(c.remote_relay_path) }} {{ ms(c.remote_relay_rtt_ms) }} · 游戏 TCP {{ c.connections }} 条</p>
        <p>累计发送 {{ bytes(c.sent) }} · 收到 {{ bytes(c.received) }} · 对端收到 {{ bytes(c.remote_received) }}</p>
        <p>上行预算 {{ c.uplink_kib ? c.uplink_kib + ' KiB/s' : '不限速' }} · 累计优先发送 {{ c.promoted }} 块</p>
        <p v-if="c.feedback">自动调速 · {{ decisions[c.feedback.decision] }} · 对端实收 {{ c.feedback.delivered_kib_s == null ? '—' : c.feedback.delivered_kib_s+' KiB/s' }} · RTT 增量 {{ ms(c.feedback.queue_ms) }}
          <span v-if="room.traffic.adaptive?.queue_guard"> · 累计提前降速 {{ c.feedback.guard_cuts }} 次</span></p>
        <p v-if="c.probe_delivery.samples">端到端可靠探测 · 最近 {{ c.probe_delivery.samples }} 次（含超时）
          <span v-for="n in deadlines" :key="n"> · {{ n }} ms 内 {{ (100*c.probe_delivery[`within_${n}_ms`]/c.probe_delivery.samples).toFixed(1) }}%</span></p>
        <p v-else>端到端可靠探测 · 等待回显</p>
        <template v-if="udp">
          <p>本机 UDP · 关联 {{ c.udp_associations }} · 超限 {{ c.udp_oversize }} · 丢弃 {{ c.udp_dropped }} · 拒收 {{ c.udp_rejected }}</p>
          <p class="muted">发送队列满 {{ c.udp_send_full }} · 接收队列满 {{ c.udp_receive_full }} · 上行限速丢弃 {{ c.udp_limited }}</p>
        </template>
        <p v-if="c.circuit_tag" class="muted">诊断编号 {{ c.circuit_tag }}</p>
        <details class="mt-3">
          <summary>逐映射收发与压缩</summary>
          <div v-for="(m,i) in c.mappings" :key="i" class="mt-3">
            {{ addresses[i].protocol }} {{ i+1 }} · 原始发送 {{ bytes(m.tx_input_bytes) }} → 编码 {{ bytes(m.tx_encoded_bytes) }} · 收到 {{ bytes(m.rx_payload_bytes) }}
            <p class="muted">压缩 {{ m.compressed_frames }} 帧 · 压缩耗时 {{ (m.compression_ns/1e6).toFixed(3) }} ms · 解压耗时 {{ (m.decompression_ns/1e6).toFixed(3) }} ms</p>
            <p v-if="addresses[i].maxPayload && c.udp_budget != null">本机不压缩时最多发送 {{ Math.min(addresses[i].maxPayload!, c.udp_budget) }} B</p>
          </div>
        </details>
      </template>
    </section>
  </details>
</template>
<style scoped>
.diagnostics { margin-top:18px; padding:17px 22px; font-size:13px; overflow-wrap:anywhere; font-variant-numeric:tabular-nums }
.diagnostics>summary { font-size:15px; font-weight:600 }
.section { border-top:1px solid var(--border); padding-top:16px; margin-top:18px }
p { margin:6px 0 }
button, select { font-size:13px; padding:8px 12px }
@media(max-width:530px){.diagnostics{padding:16px}}
</style>
