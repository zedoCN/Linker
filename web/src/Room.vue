<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { Activity, Copy, LayoutGrid, LockKeyhole, Monitor, Server, Users, Cable } from '@lucide/vue'
import { describe, memberName, ms, pathName } from './format'
import type { Room } from './types'
import { useSession } from './session'
import RoomActions from './RoomActions.vue'
import FlowChart from './FlowChart.vue'
import Diagnostics from './Diagnostics.vue'

const props = defineProps<{ room: Room }>()
const session = useSession()
const actions = ref<InstanceType<typeof RoomActions>>()
const host = props.room.role === 'host'
const scope = ref(host ? 'all' : String(props.room.members[0].id))
const addresses = computed(() => props.room.mappings.map(describe))
const active = computed(() => props.room.members.filter(m => m.online))
const selected = computed(() => props.room.members.find(m => String(m.id) === scope.value))
const highest = computed(() => active.value.reduce<typeof selected.value>((best, m) =>
  !best || (m.counters.rtt_ms ?? -1) > (best.counters.rtt_ms ?? -1) ? m : best, undefined))
const focus = computed(() => selected.value ?? highest.value)
const title = computed(() => {
  if (scope.value === 'wire') return '本机线路'
  if (!host) return '我的连接'
  if (scope.value === 'host') return '房主本机'
  return selected.value ? memberName(selected.value.id) : '房间总计'
})
watch(() => props.room.members, members => {
  if (!['all', 'host', 'wire'].includes(scope.value) && !selected.value) {
    scope.value = host || !members.length ? 'all' : String(members[0].id)
  }
})

const icons = ['M1 0h1v1H1zM3 0h1v1H3zM0 1h5v1H0zM0 2h1v1H0zM2 2h1v1H2zM4 2h1v1H4zM0 3h5v1H0zM0 4h1v1H0zM4 4h1v1H4z',
  'M0 0h1v1H0zM2 0h1v1H2zM4 0h1v1H4zM0 1h5v1H0zM0 2h2v1H0zM3 2h2v1H3zM0 3h1v1H0zM4 3h1v1H4zM1 4h3v1H1z',
  'M2 0h1v1H2zM1 1h3v1H1zM0 2h1v1H0zM2 2h1v1H2zM4 2h1v1H4zM0 3h5v1H0zM1 4h1v1H1zM3 4h1v1H3z']
</script>

<template>
  <div class="head split flex-wrap">
    <div class="min-w-0">
      <div class="row flex-wrap">
        <h1>{{ host ? '我的联机房间' : '已加入的房间' }}</h1>
        <span v-if="!session.stale && room.online" class="badge"><i class="dot"/>
          {{ host ? active.length + ' 位好友在线' : '联机中' }}
        </span>
      </div>
      <div class="row muted flex-wrap mt-2">
        <span v-if="host">房主 · {{ addresses[0].protocol }}　{{ addresses[0].address }}{{ addresses.length > 1 ? ' 等 ' + addresses.length + ' 条映射' : '' }}</span>
        <span v-else>将下面的本地地址填入游戏</span>
        <span class="row"><LockKeyhole/>端到端加密</span>
      </div>
    </div>
    <RoomActions ref="actions" :room="room"/>
  </div>

  <div v-if="!host" class="box mb-5 p-4 grid gap-3">
    <div v-for="(item, i) in addresses" :key="i" class="split flex-wrap">
      <div class="row flex-wrap"><span class="muted">{{ item.protocol }} {{ i+1 }}</span><code :id="i===0 ? 'game-address' : undefined">{{ item.address }}</code></div>
      <button :class="{primary:i===0}" :aria-label="'复制 ' + item.protocol + ' ' + (i + 1) + ' 地址'" @click="actions?.copy(item.address, '游戏地址')"><Copy/>复制地址</button>
    </div>
  </div>
  <div v-if="!session.stale && (room.link.reason || !room.online)" class="notice warn mb-5" role="status">
    <Activity/><span>{{ room.link.reason || '房间已断开' }}。{{ room.online ? '若游戏断开，请用原地址重新连接。' :
      room.link.reason?.startsWith('未能恢复') ? (host ? '请检查中继，结束房间后重新开房。' : '请确认房主仍在线，离开后重新加入。') : '等待恢复连接。' }}</span>
  </div>

  <div class="layout">
    <aside class="box">
      <div class="split px-2 mb-4"><h2>{{ host ? '房间成员' : '我的线路' }}</h2><small>延迟</small></div>
      <div class="people">
        <button v-if="host" class="person" :aria-pressed="scope==='all'" @click="scope='all'">
          <span class="avatar ok"><LayoutGrid/></span><span>房间总计<small>{{ session.stale ? '待更新' : active.length + ' 位好友' }}</small></span>
        </button>
        <button v-for="m in room.members" :key="m.id" class="person" :data-member="m.id"
          :aria-pressed="scope===String(m.id)" @click="scope=String(m.id)">
          <span class="avatar" :class="'color' + (m.id % 3)">
            <svg viewBox="-1 -1 7 7" width="28" height="28" shape-rendering="crispEdges" aria-hidden="true"><path :d="icons[(m.id+2)%3]" fill="currentColor"/></svg>
          </span>
          <span>{{ host ? memberName(m.id) : '我的连接' }}<small>{{ session.stale ? '待更新' : m.online ?
            pathName(host ? m.counters.remote_relay_path : room.link.path) : '离线' }}</small></span>
          <span class="delay">{{ !session.stale && !m.online ? '离线' : session.stale ? '—' : ms(m.counters.rtt_ms) }}</span>
        </button>
      </div>
      <p v-if="host && !room.members.length" class="muted px-3 py-5">等待好友加入。复制邀请后发给想一起玩的朋友。</p>
      <div class="local">
        <button v-if="host" :aria-pressed="scope==='host'" @click="scope='host'"><Monitor/>房主本机</button>
        <button :aria-pressed="scope==='wire'" @click="scope='wire'"><Server/>本机到中继
          <span class="delay">{{ session.stale ? '—' : ms(room.link.rtt_ms) }}</span>
        </button>
      </div>
    </aside>
    <section class="panel box">
      <div v-if="host && !room.members.length && scope==='all'" class="waiting">
        <div class="row ok"><Monitor/><i/><Server/><i/><Users/></div>
        <h2>{{ session.stale ? '等待状态更新' : room.online ? '房间已开启' : '房间连接已断开' }}</h2>
        <p class="muted">好友加入后，这里会显示流量、联机延迟和两段连接路径。</p>
      </div>
      <FlowChart v-else :samples="session.samples" :scope="scope" :stale="session.stale" :title="title"/>
      <div v-if="!session.stale && room.online" class="route">
        <div class="split"><h3>{{ !selected && active.length>1 && scope!=='wire' ? '延迟最高的连接' : '连接路径' }}</h3>
          <small>更新于 {{ new Date(session.latest!.time_ms).toLocaleTimeString() }}</small>
        </div>
        <div class="path">
          <span class="row"><Monitor/>{{ host ? '房主' : '本机' }}</span>
          <span class="hop">{{ pathName(room.link.path) }} · {{ ms(room.link.rtt_ms) }}</span>
          <span class="row"><Server/>中继</span>
          <template v-if="focus && scope!=='wire'">
            <span class="hop">{{ focus.online ? pathName(focus.counters.remote_relay_path) + ' · ' + ms(focus.counters.remote_relay_rtt_ms) : '已断开' }}</span>
            <span class="row"><Monitor/>{{ host ? memberName(focus.id) : '房主' }}</span>
          </template>
        </div>
      </div>
    </section>
  </div>

  <Diagnostics v-if="!session.stale" :room="room" :selected="selected" :addresses="addresses" @revoke="id => actions?.revoke(id)"/>
  <div v-if="host" class="split flex-wrap mt-5">
    <h3 class="row muted"><Cable/>邀请管理</h3>
    <div class="row"><button :disabled="session.busy || session.stale" @click="actions?.rotate()">轮换邀请</button>
      <button class="danger" :disabled="session.busy || session.stale" @click="actions?.disable()">作废邀请</button></div>
  </div>
  <div class="h-10"/>
</template>

<style scoped>
.head { margin:36px 0 28px; gap:18px; overflow-wrap:anywhere }
.badge { display:inline-flex; gap:7px; align-items:center; font-size:12px; border-radius:99px; padding:4px 10px; color:var(--lime); background:#c0f57512 }
.layout { display:grid; grid-template-columns:300px minmax(0,1fr); gap:18px }
aside { padding:22px 12px 12px; display:flex; flex-direction:column }
.people { display:grid; gap:6px; max-height:420px; overflow:auto }
aside button { padding:13px 11px; justify-content:flex-start; text-align:left; border:1px solid transparent; gap:12px; width:100% }
aside button[aria-pressed=true] { border-color:#c0f57548; background:#c0f5750e }
aside button:focus-visible { outline-offset:-3px }
.person { font-size:15px; font-weight:600 }
.person small { display:block; font-weight:400; font-size:12px; margin-top:3px }
.avatar { display:grid; place-items:center; width:38px; height:38px; border-radius:12px; flex:none; background:#2a2d35 }
.color1 { color:#b29af6; background:#b29af624 }
.color2 { color:#71cbb9; background:#71cbb924 }
.color0 { color:#ffc08a; background:#ffc08a24 }
.delay { margin-left:auto; font:13px ui-monospace,Menlo,monospace }
.local { margin-top:auto; padding-top:18px }
.local::before { content:''; display:block; margin:0 10px 10px; border-top:1px solid var(--border) }
.panel { padding:22px 26px; display:flex; flex-direction:column }
.waiting { flex:1; min-height:236px; display:grid; justify-items:center; align-content:center; gap:12px; text-align:center }
.waiting i { height:1px; width:42px; background:#454e42 }
.waiting .lucide { width:24px; height:24px }
.route { border-top:1px solid var(--border); margin-top:17px; padding-top:18px }
.path { display:flex; align-items:center; gap:10px; margin:18px 0 4px; font-size:13px }
.hop { flex:1; color:var(--muted); font-size:12px; text-align:center; border-bottom:1px dashed #626772; padding-bottom:5px; position:relative; bottom:10px }
.hop:after,.hop:before { content:''; width:5px; height:5px; border-radius:50%; background:#838692; position:absolute; bottom:-3px; right:0 }
.hop:before { left:0 }
@media(max-width:900px){
  .layout { grid-template-columns:1fr }
  .people { grid-template-columns:repeat(2,minmax(0,1fr)); max-height:220px }
  .local { display:flex; border-top:1px solid var(--border); margin-top:12px; padding:6px 0 0 }
  .local::before { display:none }
  .local button { width:auto; flex:auto; font-size:12px; padding:9px; gap:7px }
  .local .delay { font-size:11px }
  aside { padding:16px 10px 10px }
  .head { margin:22px 0 18px }
}
@media(max-width:560px){
  .panel { padding:16px 12px }
  .person { display:grid; grid-template-columns:auto 1fr; gap:0 8px; padding:9px 6px; font-size:13px }
  .avatar { grid-row:span 2; width:30px; height:30px }
  .delay { margin:3px 0 0; font-size:11px }
  .person small { display:none }
  .local .lucide,.path .lucide { display:none }
  .path { gap:6px; font-size:12px }
  .hop { font-size:10px }
}
</style>
