import { defineStore } from 'pinia'
import { computed, onScopeDispose, ref, shallowRef } from 'vue'
import type { Sample, Status } from './types'

export async function request<T>(path: string, body?: unknown): Promise<T> {
  const response = await fetch(path, body === undefined ? {} : {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
  })
  if (!response.ok) {
    // Never echo a raw deserialization error: it could contain an invitation.
    const error = await response.json().catch(() => null)
    const fallback = response.status === 422 && path === '/api/host'
      ? '请检查映射地址，填写 IP 和端口，例如 127.0.0.1:25565。' : '操作失败，请检查客户端后重试。'
    throw new Error(error?.error || fallback)
  }
  if (response.status === 204) return undefined as T
  return response.json()
}

export const useSession = defineStore('session', () => {
  const relay = ref('')
  const tcpLinks = ref(1)
  const latest = shallowRef<Sample>()
  const samples = shallowRef<Sample[]>([])
  const stale = ref(false)
  const busy = ref(false)
  const error = ref('')
  const message = ref('')
  const room = computed(() => latest.value?.room)
  let stream: EventSource | undefined
  let deadline: number | undefined
  let timeout: number | undefined

  function update(sample: Sample) {
    const last = latest.value
    if (last && (last.generation > sample.generation ||
      (last.generation === sample.generation && last.time_ms > sample.time_ms))) return
    if (last && last.generation !== sample.generation) {
      samples.value = []
      error.value = message.value = ''
    }
    latest.value = sample
    if (sample.room) {
      const cutoff = sample.time_ms - 900_000
      const prior = samples.value.filter(s => s.time_ms >= cutoff && s.time_ms < sample.time_ms)
      samples.value = [...prior.slice(-900), sample]
    }
    window.clearTimeout(deadline)
    stale.value = false
    deadline = window.setTimeout(() => { stale.value = true }, Math.max(0, sample.time_ms + 3000 - Date.now()))
  }

  function notify(text: string) {
    window.clearTimeout(timeout)
    message.value = text
    timeout = window.setTimeout(() => { message.value = '' }, 3200)
  }

  async function run(action: () => Promise<void>) {
    if (busy.value) return
    busy.value = true
    error.value = message.value = ''
    try {
      await action()
    } catch (e) {
      error.value = e instanceof TypeError ? '无法联系本机客户端，请确认 Linker 仍在运行。' : (e as Error).message
    } finally {
      busy.value = false
    }
  }

  function connect() {
    return run(async () => {
      stream?.close()
      const status = await request<Status>('/api/status')
      relay.value = status.relay
      tcpLinks.value = status.tcp_links
      samples.value = status.history
      update(status.latest)
      stream = new EventSource('/api/events')
      stream.onmessage = event => update(JSON.parse(event.data))
      stream.onerror = () => { stale.value = true }
    })
  }
  onScopeDispose(() => {
    stream?.close()
    window.clearTimeout(timeout)
    window.clearTimeout(deadline)
  })
  return { latest, room, samples, relay, tcpLinks, stale, busy, message, error, connect, update, run, notify }
})
