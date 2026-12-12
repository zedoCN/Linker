<script setup lang="ts">
import { computed, ref, toRaw, watch } from 'vue'
import { defaultTraffic, type TrafficPolicy } from './traffic'

const model = defineModel<TrafficPolicy>({ required: true })

type RateMode = 'off' | 'fixed' | 'auto'
type DraftNumber = number | ''
type TrafficDraft = {
  mode: RateMode
  uplink_kib: DraftNumber
  min_kib: DraftNumber
  start_kib: DraftNumber
  target_ms: DraftNumber
  queue_guard: 'on' | 'off'
  udp_priority: DraftNumber
  interactive_bytes: DraftNumber
}
const presets = [
  { value: 'balanced', label: '均衡' },
  { value: 'latency', label: '低延迟' },
  { value: 'weak', label: '弱网保守启动' },
  { value: 'bulk', label: '吞吐优先' },
] as const
type Preset = (typeof presets)[number]['value']

const maxUplink = 4_194_303
const defaultCeiling = 8192
const draft = ref(toDraft(model.value))
const preset = ref<Preset | ''>(matchPreset(model.value))
const startLimit = computed(() => Number(draft.value.uplink_kib) || maxUplink)
const minLimit = computed(() => Number(draft.value.start_kib) || maxUplink)

function toDraft(policy: TrafficPolicy): TrafficDraft {
  return {
    mode: policy.adaptive ? 'auto' : policy.uplink_kib ? 'fixed' : 'off',
    uplink_kib: policy.uplink_kib ?? (policy.adaptive ? defaultCeiling : ''),
    min_kib: policy.adaptive?.min_kib ?? 32,
    start_kib: policy.adaptive?.start_kib ?? 256,
    target_ms: policy.adaptive?.target_ms ?? 35,
    queue_guard: policy.adaptive?.queue_guard ? 'on' : 'off',
    udp_priority: policy.udp_priority,
    interactive_bytes: policy.interactive_bytes || '',
  }
}

function inRange(value: DraftNumber, min: number, max: number): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= min && value <= max
}

function toPolicy(fields: TrafficDraft): TrafficPolicy | null {
  const policy = defaultTraffic()
  if (fields.interactive_bytes !== '') {
    if (!inRange(fields.interactive_bytes, 0, 2048)) return null
    policy.interactive_bytes = fields.interactive_bytes
  }
  if (fields.mode === 'off') return policy
  if (!inRange(fields.uplink_kib, 32, maxUplink) || !inRange(fields.udp_priority, 0, 90)) return null
  policy.uplink_kib = fields.uplink_kib
  policy.udp_priority = fields.udp_priority
  if (fields.mode === 'fixed') return policy
  if (
    !inRange(fields.start_kib, 32, fields.uplink_kib) ||
    !inRange(fields.min_kib, 32, fields.start_kib) ||
    !inRange(fields.target_ms, 5, 500)
  ) return null
  policy.adaptive = {
    min_kib: fields.min_kib,
    start_kib: fields.start_kib,
    target_ms: fields.target_ms,
    queue_guard: fields.queue_guard === 'on',
  }
  return policy
}

function presetPolicy(name: Preset, cap: number | null): TrafficPolicy {
  if (name === 'bulk') {
    return { ...defaultTraffic(), uplink_kib: cap, udp_priority: cap ? 0 : 60 }
  }
  const weak = name === 'weak'
  const ceiling = cap ?? defaultCeiling
  return {
    uplink_kib: ceiling,
    adaptive: {
      min_kib: 32,
      start_kib: Math.min(ceiling, weak ? 128 : 256),
      target_ms: weak ? 60 : 35,
      queue_guard: name === 'latency',
    },
    udp_priority: weak ? 70 : 60,
    interactive_bytes: 128,
  }
}

function matchPreset(policy: TrafficPolicy): Preset | '' {
  return presets.find(({ value }) => {
    const candidate = presetPolicy(value, policy.uplink_kib)
    return candidate.uplink_kib === policy.uplink_kib &&
      candidate.udp_priority === policy.udp_priority &&
      candidate.interactive_bytes === policy.interactive_bytes &&
      candidate.adaptive?.min_kib === policy.adaptive?.min_kib &&
      candidate.adaptive?.start_kib === policy.adaptive?.start_kib &&
      candidate.adaptive?.target_ms === policy.adaptive?.target_ms &&
      candidate.adaptive?.queue_guard === policy.adaptive?.queue_guard
  })?.value ?? ''
}

function choosePreset(event: Event) {
  const value = (event.target as HTMLSelectElement).value as Preset | ''
  if (value) {
    const fields = draft.value
    const cap = fields.mode !== 'off' && inRange(fields.uplink_kib, 32, maxUplink) ? fields.uplink_kib : null
    draft.value = toDraft(presetPolicy(value, cap))
  }
  preset.value = value
}

function chooseMode(event: Event) {
  const mode = (event.target as HTMLSelectElement).value as RateMode
  const uplink = draft.value.uplink_kib
  draft.value = { ...draft.value, mode, uplink_kib: mode === 'auto' && uplink === '' ? defaultCeiling : uplink }
}

let published: TrafficPolicy | null = null
let resetting = false
watch(draft, fields => {
  if (resetting) return
  preset.value = ''
  const valid = toPolicy(fields)
  if (valid) {
    published = valid
    model.value = valid
  }
}, { deep: true, flush: 'sync' })
watch(model, policy => {
  if (toRaw(policy) === published) return
  resetting = true
  draft.value = toDraft(policy)
  preset.value = matchPreset(policy)
  resetting = false
})

function revealInvalid(event: Event) {
  let details = (event.target as HTMLElement).closest('details')
  while (details) {
    details.open = true
    details = details.parentElement?.closest('details') ?? null
  }
}
</script>

<template>
  <div class="traffic-fields" @invalid.capture="revealInvalid">
    <div class="traffic-grid">
      <label>策略预设
        <select name="preset" :value="preset" @change="choosePreset">
          <option value="">自定义</option>
          <option v-for="option in presets" :key="option.value" :value="option.value">{{ option.label }}</option>
        </select>
      </label>
      <label>本机上行调度
        <select name="rate_mode" :value="draft.mode" @change="chooseMode">
          <option value="off">不限速</option>
          <option value="fixed">固定上限</option>
          <option value="auto">自动调速</option>
        </select>
      </label>
      <label v-if="draft.mode !== 'off'">每成员上限（KiB/s）
        <input v-model="draft.uplink_kib" name="uplink_kib" type="number" min="32" :max="maxUplink" required>
      </label>
      <template v-if="draft.mode === 'auto'">
        <label>最低（KiB/s）
          <input v-model="draft.min_kib" name="min_kib" type="number" min="32" :max="minLimit" required>
        </label>
        <label>起始（KiB/s）
          <input v-model="draft.start_kib" name="start_kib" type="number" min="32" :max="startLimit" required>
        </label>
        <label>排队目标（ms）
          <input v-model="draft.target_ms" name="target_ms" type="number" min="5" max="500" required>
        </label>
        <label>排队保护
          <select v-model="draft.queue_guard" name="queue_guard">
            <option value="off">关闭</option>
            <option value="on">提前降速（实验）</option>
          </select>
        </label>
      </template>
      <label v-if="draft.mode !== 'off'">UDP 优先份额（%）
        <input v-model="draft.udp_priority" name="udp_priority" type="number" min="0" max="90" required>
      </label>
      <label>TCP 交互优先（字节）
        <input v-model="draft.interactive_bytes" name="interactive_bytes" type="number" min="0" max="2048" placeholder="关闭">
      </label>
    </div>
    <p class="muted">预设保留当前的上限，填入的参数仍可修改。TCP 交互优先可试 128 字节，留空或填 0 关闭。</p>
    <p v-if="draft.mode !== 'off'" class="muted">房主按活跃成员数分摊上行，UDP 优先额度闲时可共享。</p>
    <p v-if="draft.mode === 'auto'" class="muted">自动调速根据 RTT 增量调整预算。开启排队保护后探测更频繁，可能降低吞吐。</p>
  </div>
</template>

<style scoped>
.traffic-fields { display: grid; gap: 8px; }
.traffic-grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 10px 12px; }
.traffic-grid label { min-width: 0; }
.traffic-fields p { margin: 0; font-size: 12px; line-height: 1.6; }
@media (max-width: 390px) {
  .traffic-grid { grid-template-columns: 1fr; }
}
</style>
