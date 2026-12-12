<script setup lang="ts">
import { computed, onMounted } from 'vue'
import { CircleAlert, Check, X } from '@lucide/vue'
import Setup from './Setup.vue'
import Room from './Room.vue'
import { request, useSession } from './session'
import type { Sample } from './types'

const session = useSession()
onMounted(session.connect)
const status = computed(() => {
  if (session.stale) return '状态未更新'
  if (!session.latest) return '正在连接本机客户端'
  if (!session.room) return '本机客户端就绪'
  if (!session.room.online) return '房间连接已断开'
  return '已连接中继'
})
function enter(path: string, body: unknown) {
  session.run(async () => session.update(await request<Sample>(path, body)))
}
</script>

<template>
  <header class="mast">
    <div class="wrap split">
      <div class="brand row">
        <svg width="30" height="30" viewBox="0 0 32 32" aria-hidden="true">
          <path d="M12 3h7l-8 14h7l-4 7H1zM20 29h-7l8-14h-7l4-7h13z" fill="currentColor"/>
        </svg>
        Linker
      </div>
      <div class="row muted text-sm" role="status">
        <span class="dot" :class="session.stale || session.room?.online === false ? 'warn' : 'ok'"/>{{ status }}
      </div>
    </div>
  </header>
  <main class="wrap">
    <div v-if="session.stale" class="notice warn split">
      <span>最后更新于 {{ new Date(session.latest!.time_ms).toLocaleTimeString() }}。请确认本机客户端仍在运行。</span>
      <button :disabled="session.busy" @click="session.connect">重新连接</button>
    </div>
    <Room v-if="session.room" :key="session.latest!.generation" :room="session.room" />
    <Setup v-else-if="session.latest" :relay="session.relay" :tcp-links="session.tcpLinks"
      :busy="session.busy || session.stale" @submit="enter"/>
    <div v-else class="flex justify-center mt-12">
      <button v-if="!session.busy" @click="session.connect">重试</button>
      <span v-else>正在读取本机状态…</span>
    </div>
  </main>
  <footer class="wrap muted text-center mb-6"><a href="/licenses.txt" target="_blank" rel="noopener">开源组件许可</a></footer>
  <div v-if="session.message || session.error" class="toast row" :class="{warn: session.error}" role="status">
    <CircleAlert v-if="session.error" /><Check v-else class="ok" />
    <span>{{ session.error || session.message }}</span>
    <button aria-label="关闭提示" class="icon" @click="session.error = session.message = ''"><X /></button>
  </div>
</template>
