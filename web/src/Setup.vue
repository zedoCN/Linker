<script setup lang="ts">
import { nextTick, reactive, ref, watch } from 'vue'
import { ArrowRight, ChevronDown, Gamepad2, Link2, Plus, Radio, SlidersHorizontal, X } from '@lucide/vue'
import TrafficFields from './TrafficFields.vue'
import { defaultTraffic, type TrafficPolicy } from './traffic'

type Mode = 'host' | 'guest'
type MappingDraft = {
  id: number
  protocol: 'tcp' | 'udp'
  target: string
  chunk_bytes: number | ''
  max_payload: number | ''
  idle_seconds: number | ''
  compression: 'off' | 'lz4'
  min_bytes: number | ''
}

const props = defineProps<{ relay: string; tcpLinks: number; busy: boolean }>()
const emit = defineEmits<{
  submit: [path: '/api/host' | '/api/join', body: Record<string, unknown>]
}>()

const modes = ['host', 'guest'] as const
const maxMappings = 8
const mode = ref<Mode>('host')
const relayAddress = ref(props.relay)
const mappingFields = ref<HTMLElement | null>(null)
const traffic = reactive<Record<Mode, TrafficPolicy>>({ host: defaultTraffic(), guest: defaultTraffic() })
let nextMappingId = 0
const mappings = ref<MappingDraft[]>([newMapping('127.0.0.1:25565')])

watch(() => props.relay, (relay, previous) => {
  if (relayAddress.value === previous) relayAddress.value = relay
})

function newMapping(target = ''): MappingDraft {
  return {
    id: nextMappingId++,
    protocol: 'tcp',
    target,
    chunk_bytes: 8192,
    max_payload: 1200,
    idle_seconds: 30,
    compression: 'off',
    min_bytes: 256,
  }
}

async function focusMapping(index: number) {
  await nextTick()
  mappingFields.value?.querySelectorAll<HTMLInputElement>('[name=target]')[index]?.focus()
}

function addMapping() {
  mappings.value.push(newMapping())
  void focusMapping(mappings.value.length - 1)
}

function removeMapping(index: number) {
  mappings.value.splice(index, 1)
  void focusMapping(Math.max(0, index - 1))
}

function mappingBody(mapping: MappingDraft) {
  const target = mapping.target.trim()
  const compression = mapping.compression === 'off' ? 'off' : { lz4: { min_bytes: Number(mapping.min_bytes) } }
  if (mapping.protocol === 'tcp') {
    return { tcp: { target, chunk_bytes: Number(mapping.chunk_bytes), compression } }
  }
  return { udp: { target, max_payload: Number(mapping.max_payload), idle_seconds: Number(mapping.idle_seconds), compression } }
}

function localPorts(value: string): number[] | null {
  if (!value.trim()) return []
  const ports = value.split(/[,，]/).map(part => part.trim())
  if (ports.length > maxMappings || ports.some(port => port && (!/^\d{1,5}$/.test(port) || Number(port) > 65535))) {
    return null
  }
  return ports.map(Number)
}

function clearValidation(event: Event) {
  const field = event.target as HTMLInputElement | HTMLTextAreaElement
  field.setCustomValidity('')
}

function requiredText(field: HTMLInputElement | HTMLTextAreaElement, message: string): boolean {
  const valid = Boolean(field.value.trim())
  field.setCustomValidity(valid ? '' : message)
  return field.reportValidity()
}

function revealInvalid(event: Event) {
  let details = (event.target as HTMLElement).closest('details')
  while (details) {
    details.open = true
    details = details.parentElement?.closest('details') ?? null
  }
}

function submit(kind: Mode, event: SubmitEvent) {
  if (props.busy) return
  const form = event.currentTarget as HTMLFormElement
  const fields = new FormData(form)
  const access = {
    policy: fields.get('policy'),
    tcp_links: Number(fields.get('tcp_links')) || null,
    ...traffic[kind],
  }
  if (kind === 'host') {
    const relay = form.elements.namedItem('relay') as HTMLInputElement
    if (!requiredText(relay, '请填写中继地址。')) return
    for (const target of form.querySelectorAll<HTMLInputElement>('[name=target]')) {
      if (!requiredText(target, '请填写游戏服务的 IP 和端口。')) return
    }
    emit('submit', '/api/host', {
      relay: relay.value.trim(),
      mappings: mappings.value.map(mappingBody),
      lifetime_minutes: Number(fields.get('lifetime')) || null,
      ...access,
    })
  } else {
    const invite = form.elements.namedItem('invite') as HTMLTextAreaElement
    if (!requiredText(invite, '请粘贴房主发来的邀请码。')) return
    const port = form.elements.namedItem('port') as HTMLInputElement
    const ports = localPorts(port.value)
    if (!ports) {
      port.setCustomValidity('请用逗号分隔最多 8 个监听端口，每项可留空或填写 0 到 65535。')
      port.reportValidity()
      return
    }
    emit('submit', '/api/join', { invite: invite.value.trim(), local_ports: ports, ...access })
  }
}
</script>

<template>
  <section id="setup" class="setup box" aria-labelledby="setup-title">
    <div class="setup-heading">
      <div class="setup-emblem" aria-hidden="true"><Gamepad2 :size="24" :stroke-width="1.7" /></div>
      <div>
        <h1 id="setup-title">一起联机</h1>
        <p class="muted">分享本机游戏，或凭邀请码加入好友的房间。</p>
      </div>
    </div>
    <div class="setup-tabs" aria-label="联机方式" role="group">
      <button id="show-host" type="button" :aria-pressed="mode === 'host'" @click="mode = 'host'">
        <Radio :size="17" aria-hidden="true" /> 开房
      </button>
      <button id="show-guest" type="button" :aria-pressed="mode === 'guest'" @click="mode = 'guest'">
        <Link2 :size="17" aria-hidden="true" /> 加入
      </button>
    </div>

    <form
      v-for="kind in modes" v-show="mode === kind" :id="kind + '-form'" :key="kind"
      class="setup-form" :aria-label="kind === 'host' ? '开房' : '加入'"
      @submit.prevent="submit(kind, $event)" @invalid.capture="revealInvalid"
    >
      <template v-if="kind === 'host'">
        <label>中继地址
          <input v-model="relayAddress" name="relay" :aria-describedby="!relay ? 'relay-help' : undefined" required placeholder="relay.example.com:7443"
            autocomplete="off" spellcheck="false" @input="clearValidation">
        </label>
        <p v-if="!relay" id="relay-help" class="muted hint">开房需要可用的中继地址。已有邀请码可直接选择「加入」。</p>
        <div class="mapping-heading">
          <h2>端口映射</h2>
          <button v-if="mappings.length < maxMappings" id="mapping-add" type="button" @click="addMapping">
            <Plus :size="15" aria-hidden="true" /> 添加映射
          </button>
        </div>
        <div id="mapping-fields" :ref="(element) => mappingFields = element as HTMLElement | null" class="mapping-list">
          <fieldset v-for="(mapping, index) in mappings" :key="mapping.id" class="mapping-field"
            :aria-label="'映射 ' + (index + 1)">
            <div class="mapping-basics">
              <label>游戏协议
                <select v-model="mapping.protocol" name="protocol">
                  <option value="tcp">TCP</option>
                  <option value="udp">UDP</option>
                </select>
              </label>
              <label>本机游戏地址
                <input v-model="mapping.target" name="target" required placeholder="127.0.0.1:25565"
                  autocomplete="off" spellcheck="false" @input="clearValidation">
              </label>
              <button v-if="mappings.length > 1" class="mapping-remove" type="button"
                :aria-label="'移除映射 ' + (index + 1)" title="移除映射" @click="removeMapping(index)">
                <X :size="16" aria-hidden="true" />
              </button>
            </div>
            <details class="mapping-tuning">
              <summary>分帧与压缩 <ChevronDown :size="15" aria-hidden="true" /></summary>
              <div class="paired tuning-options">
                <label v-if="mapping.protocol === 'tcp'">TCP 块上限（字节）
                  <input v-model="mapping.chunk_bytes" name="chunk_bytes" type="number" min="256" max="16384" required>
                </label>
                <template v-else>
                  <label>UDP 报文上限（字节）
                    <input v-model="mapping.max_payload" name="max_payload" type="number" min="1" max="8192" required>
                  </label>
                  <label>空闲回收（秒）
                    <input v-model="mapping.idle_seconds" name="idle_seconds" type="number" min="1" max="600" required>
                  </label>
                </template>
                <label>游戏载荷压缩
                  <select v-model="mapping.compression" name="compression">
                    <option value="off">关闭</option>
                    <option value="lz4">LZ4</option>
                  </select>
                </label>
                <label v-if="mapping.compression === 'lz4'">LZ4 起压尺寸（字节）
                  <input v-model="mapping.min_bytes" name="min_bytes" type="number" min="1" required
                    :max="mapping.protocol === 'tcp' ? Number(mapping.chunk_bytes) || 16384 : Number(mapping.max_payload) || 8192">
                </label>
              </div>
            </details>
          </fieldset>
        </div>
      </template>
      <label v-else>邀请码
        <textarea name="invite" required rows="3" placeholder="粘贴房主发来的邀请码"
          autocomplete="off" autocapitalize="off" spellcheck="false" @input="clearValidation"></textarea>
      </label>

      <details class="access-settings">
        <summary>
          <SlidersHorizontal :size="15" aria-hidden="true" />
          {{ kind === 'host' ? '邀请与接入设置' : '本地端口与接入设置' }}
          <ChevronDown :size="16" aria-hidden="true" />
        </summary>
        <div class="settings-content">
          <label v-if="kind === 'host'">有效期（分钟）
            <input name="lifetime" type="number" min="1" max="525600" placeholder="留空则在本房间存续时有效">
          </label>
          <template v-else>
            <label>监听端口
              <input name="port" placeholder="自动分配" aria-describedby="local-ports-help" autocomplete="off" @input="clearValidation">
            </label>
            <p id="local-ports-help" class="muted hint">多个端口按映射顺序用逗号分隔。留空位置自动分配。</p>
          </template>
          <div class="paired">
            <label>本机接入策略
              <select name="policy">
                <option value="auto">自动</option>
                <option value="prefer_udp">优先 UDP</option>
                <option value="tcp_only">仅 TCP</option>
              </select>
            </label>
            <label>TCP 接入连接数
              <input name="tcp_links" type="number" min="1" max="4" :placeholder="'默认 ' + tcpLinks + ' 条'">
            </label>
          </div>
          <p class="muted hint">TCP 连接数仅对本机 TCP/TLS 生效。单连接限速时可试 2–4 条，每条占一个中继名额。</p>
          <div class="traffic-options">
            <h2>本机流量策略</h2>
            <TrafficFields v-model="traffic[kind]" />
          </div>
        </div>
      </details>
      <button class="primary setup-submit" type="submit" :disabled="busy">
        {{ kind === 'host' ? (busy ? '正在创建…' : '创建房间') : (busy ? '正在加入…' : '加入房间') }}
        <ArrowRight v-if="!busy" :size="17" aria-hidden="true" />
      </button>
    </form>
  </section>
</template>

<style scoped>
.setup {
  position: relative;
  isolation: isolate;
  width: min(100%, 550px);
  margin: clamp(26px, 6vh, 72px) auto 32px;
  padding: clamp(16px, 4vw, 30px);
  overflow: hidden;
}
.setup::before {
  position: absolute;
  z-index: -1;
  inset: 0 0 auto auto;
  width: 175px;
  height: 105px;
  content: '';
  background: radial-gradient(circle, var(--lime) 1px, transparent 1.6px) 0 0 / 13px 13px;
  mask-image: radial-gradient(ellipse at top right, #000, transparent 72%);
  opacity: .35;
  pointer-events: none;
}
.setup-heading { display: flex; align-items: center; gap: 14px; position: relative; }
.setup-heading h1 { margin: 0; font-size: clamp(24px, 4.5vw, 31px); line-height: 1.2; font-weight: 650; }
.setup-heading p { margin: 5px 0 0; font-size: 13px; line-height: 1.5; }
.setup-emblem {
  display: grid;
  place-items: center;
  width: 46px;
  height: 46px;
  flex: none;
  border: 1px solid color-mix(in srgb, var(--lime), transparent 76%);
  border-radius: 13px;
  color: var(--lime);
  background: color-mix(in srgb, var(--lime), transparent 91%);
}
.setup-emblem .lucide { width: 24px; height: 24px; }
.setup-tabs {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 4px;
  padding: 4px;
  margin: 24px 0 18px;
  border: 1px solid var(--border);
  border-radius: 11px;
  background: var(--bg);
}
.setup-tabs button { border-color: transparent; border-radius: 7px; padding: 7px 8px; color: var(--muted); }
.setup-tabs button[aria-pressed='true'] {
  color: var(--lime);
  background: color-mix(in srgb, var(--lime), var(--box) 93%);
}
.setup-form, .mapping-list, .settings-content, .traffic-options { display: grid; gap: 12px; }
.setup-form { gap: 14px; }
.mapping-heading { display: flex; align-items: center; justify-content: space-between; gap: 10px; }
.mapping-heading h2, .traffic-options h2 { margin: 0; font-size: 14px; font-weight: 640; }
#mapping-add { gap: 4px; padding: 5px 9px; color: var(--muted); font-size: 12px; }
.mapping-field {
  min-width: 0;
  margin: 0;
  padding: 11px 12px 6px;
  border: 1px solid var(--border);
  border-radius: 10px;
  background: color-mix(in srgb, var(--bg), var(--box) 42%);
}
.mapping-basics { display: flex; align-items: end; gap: 10px; }
.mapping-basics > label:first-child { flex: 0 0 86px; }
.mapping-basics > label:nth-child(2) { flex: 1; min-width: 0; }
.mapping-remove { padding: 6px; min-width: 32px; min-height: 36px; color: var(--muted); }
.mapping-tuning { margin-top: 7px; border: 0; }
.setup-form summary {
  display: flex;
  align-items: center;
  justify-content: start;
  gap: 7px;
  padding: 8px 0;
  color: var(--muted);
  list-style: none;
  font-size: 13px;
}
.setup-form summary::-webkit-details-marker { display: none; }
.setup-form summary:hover { color: var(--text); }
.setup-form summary svg:last-child { margin-left: auto; }
.setup-form details[open] > summary svg:last-child { transform: rotate(180deg); }
.paired { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 11px; }
.paired label { min-width: 0; }
.tuning-options { padding: 3px 0 7px; }
.access-settings { border: 0; border-top: 1px solid var(--border); border-radius: 0; }
.access-settings summary { min-height: 39px; }
.settings-content { padding: 6px 0 8px; }
.traffic-options { padding-top: 12px; border-top: 1px solid var(--border); }
.hint { margin: -5px 0 0; font-size: 12px; line-height: 1.6; }
.setup-submit { width: 100%; min-height: 42px; }
.setup-form textarea { resize: vertical; overflow-wrap: anywhere; }

@media (max-width: 410px) {
  .setup { margin-top: 20px; }
  .setup-heading { gap: 10px; }
  .setup-emblem { width: 40px; height: 40px; border-radius: 10px; }
  .mapping-basics { gap: 7px; }
  .mapping-basics > label:first-child { flex-basis: 74px; }
  .mapping-basics select { padding-inline: 6px; }
  .mapping-field { padding-inline: 8px; }
  .paired { grid-template-columns: 1fr; }
}
</style>
