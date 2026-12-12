<script setup lang="ts">
import { nextTick, ref, shallowRef } from 'vue'
import { Copy, SlidersHorizontal } from '@lucide/vue'
import { request, useSession } from './session'
import { memberName } from './format'
import type { Room, Sample } from './types'
import TrafficFields from './TrafficFields.vue'
import Modal from './Modal.vue'

const props = defineProps<{ room: Room }>()
const session = useSession()
const host = props.room.role === 'host'
const draft = shallowRef(props.room.traffic)
const dialog = ref<'settings' | 'copy' | 'confirm'>()
const fallback = ref('')
const manual = ref<HTMLInputElement>()
let previous: HTMLElement | null = null
function open(name: typeof dialog.value) {
  previous = document.activeElement as HTMLElement
  session.error = ''
  dialog.value = name
}
function close() {
  dialog.value = undefined
  fallback.value = ''
  session.error = ''
  nextTick(() => previous?.focus())
}

async function copy(text: string, subject: string) {
  try {
    await navigator.clipboard.writeText(text)
    session.notify(subject + '已复制')
  } catch {
    fallback.value = text
    open('copy')
    await nextTick()
    manual.value?.select()
  }
}

function invite() {
  session.run(async () => {
    const generation = session.latest!.generation
    const result = await request<{invite:string | null}>('/api/invite')
    if (generation !== session.latest?.generation) return
    if (!result.invite) throw new Error('邀请已失效。请在邀请管理中轮换邀请。')
    await copy(result.invite, '邀请')
  })
}

function apply() {
  session.run(async () => {
    const generation = session.latest!.generation
    const sample = await request<Sample>('/api/traffic', { generation, traffic: draft.value })
    if (generation !== session.latest?.generation) return
    session.update(sample)
    close()
    session.notify('本机流量策略已应用，无需重新连接。')
  })
}

const confirmation = shallowRef({ title:'', description:'', path:'', success:'' })
function confirm(title: string, description: string, path: string, success: string) {
  confirmation.value = { title, description, path, success }
  open('confirm')
}
function execute() {
  session.run(async () => {
    const { path, success } = confirmation.value
    const sample = await request<Sample | null>(path, {})
    if (sample) session.update(sample)
    close()
    session.notify(success)
  })
}
const leaveLabel = host ? '结束房间' : '离开房间'
function revoke(id: number) {
  confirm('撤销' + memberName(id), '这会断开该成员并轮换共享邀请。之前发出的邀请也会失效。',
    '/api/members/' + id + '/revoke', '成员已撤销，邀请已轮换。')
}
function rotate() {
  confirm('轮换邀请', '旧邀请将失效。已经联机的成员不受影响。', '/api/invite/rotate', '邀请已轮换，请重新复制。')
}
function disable() {
  confirm('作废邀请', '新成员将无法加入。再次轮换邀请可以恢复分享。', '/api/invite/disable', '邀请已作废。')
}
defineExpose({ copy, revoke, rotate, disable })
</script>
<template>
  <div class="actions row">
    <button v-if="host" id="copy-invite" class="primary" :disabled="session.busy || session.stale" @click="invite"><Copy/>复制邀请</button>
    <button id="settings" :disabled="session.busy || session.stale" @click="draft = {...room.traffic}; open('settings')"><SlidersHorizontal/>流量策略</button>
    <button id="leave" :disabled="session.busy" @click="confirm(leaveLabel, host ? '所有成员的游戏连接将中断，房间邀请也会失效。' : '你的游戏连接将中断。再次加入需要有效邀请。', '/api/leave', '已' + leaveLabel)">{{ leaveLabel }}</button>
  </div>
  <Modal v-if="dialog === 'settings'" title="本机流量策略" description="只控制本机发出的数据，对当前房间的所有成员生效。离开房间后清除。" @close="close">
    <form id="traffic-form" @submit.prevent="apply">
      <TrafficFields v-model="draft"/>
      <div class="row mt-6 flex-wrap justify-end">
        <button type="button" :disabled="session.busy" @click="draft = {...room.traffic}">撤销编辑</button>
        <button class="primary" :disabled="session.busy || session.stale">应用到当前房间</button>
      </div>
    </form>
  </Modal>
  <Modal v-if="dialog === 'confirm'" v-bind="{ title: confirmation.title, description: confirmation.description }" @close="close">
    <div id="confirm" class="row justify-end">
      <button :disabled="session.busy" @click="close">取消</button>
      <button class="primary danger" :disabled="session.busy" @click="execute">{{ confirmation.title }}</button>
    </div>
  </Modal>
  <Modal v-if="dialog === 'copy'" title="手动复制" description="浏览器未允许自动复制，请复制下面的内容。" @close="close">
    <input ref="manual" aria-label="待复制内容" :value="fallback" readonly @focus="manual?.select()">
  </Modal>
</template>
<style scoped>
.actions { flex-wrap:wrap }
@media(max-width:560px) {
  .actions { width:100%; gap:6px }
  .actions button { font-size:13px; padding:11px 8px; gap:5px; flex:auto }
  .actions .primary { flex-grow:2 }
}
</style>
