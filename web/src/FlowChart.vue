<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import uPlot from 'uplot'
import 'uplot/dist/uPlot.min.css'
import { formatRate, isMemberScope, ratePoints, type RatePoint } from './rates'
import type { Sample } from './types'

const props = defineProps<{ samples: Sample[]; scope: string; stale: boolean; title: string }>()
const periods = [1, 5, 15] as const
const period = ref<(typeof periods)[number]>(1)
const showLatency = ref(false)
const graph = ref<HTMLElement | null>(null)
const canvasHost = ref<HTMLElement | null>(null)
const hoverIndex = ref<number | null>(null)
const hoverRight = ref(false)
let plot: uPlot | undefined
let plotMode: boolean | undefined
let resizeObserver: ResizeObserver | undefined

const clock = new Intl.DateTimeFormat('zh-CN', {
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hourCycle: 'h23',
})

const wire = computed(() => props.scope === 'wire')
const member = computed(() => isMemberScope(props.scope))
const latencyMode = computed(() => member.value && showLatency.value)
const latestSample = computed(() => props.samples.at(-1))
const points = computed(() => ratePoints(props.samples, props.scope, period.value * 60_000))
const lastPoint = computed(() => points.value.at(-1))
const upLabel = computed(() => wire.value ? '发往中继' : '上行')
const downLabel = computed(() => wire.value ? '来自中继' : '下行')
const rttLabel = computed(() => wire.value ? '到中继的延迟'
  : member.value || latestSample.value?.room?.role === 'guest' ? '联机延迟' : '最高联机延迟')
const direction = computed(() => wire.value ? '本机与中继之间的线路流量'
  : props.scope === 'host' ? '游戏载荷 · 上行发往加入者' : '游戏载荷 · 上行发往房主')
const up = computed(() => formatRate(props.stale ? null : lastPoint.value?.up))
const down = computed(() => formatRate(props.stale ? null : lastPoint.value?.down))
const rtt = computed(() => props.stale ? null : lastPoint.value?.rtt ?? null)
const measured = computed(() => points.value.some(point =>
  latencyMode.value ? point.rtt != null : point.up != null || point.down != null))
const chartPoints = computed(() => {
  if (!latencyMode.value) return points.value
  const separated: RatePoint[] = []
  for (const point of points.value) {
    const previous = separated.at(-1)
    // Current RTT can be known immediately on a new circuit. Keep the point
    // and insert a gap before it so it cannot connect back to the old circuit.
    if (previous?.rtt != null && point.rtt != null && !point.connected && point.time > previous.time) {
      separated.push({ time: (point.time + previous.time) / 2, up: null, down: null, rtt: null, connected: false })
    }
    separated.push(point)
  }
  return separated
})
const hovered = computed(() => hoverIndex.value == null ? null : chartPoints.value[hoverIndex.value])
const emptyMessage = computed(() => latencyMode.value ? '等待联机延迟样本' : '等待流量样本')
const plotLabel = computed(() => `最近 ${period.value} 分钟的${latencyMode.value ? '联机延迟' : wire.value ? '本机中继线路' : '游戏载荷'}曲线`)

function rateText(value: number | null) {
  const formatted = formatRate(value)
  return formatted.unit ? `${formatted.value} ${formatted.unit}` : formatted.value
}

function series(stroke: string, dashed = false): uPlot.Series {
  return {
    stroke,
    fill: stroke + '17',
    width: 1.8,
    dash: dashed ? [4, 3] : [],
    spanGaps: false,
    points: {
      show: true,
      size: 4,
      width: 0,
      fill: stroke,
      filter: (chart, seriesIndex) => {
        const values = chart.data[seriesIndex]
        const isolated: number[] = []
        for (let index = 0; index < values.length; index++) {
          if (values[index] != null && values[index - 1] == null && values[index + 1] == null) isolated.push(index)
        }
        return isolated
      },
    },
  }
}

function draw() {
  const host = canvasHost.value
  const bounds = graph.value
  if (!host || !bounds || bounds.clientWidth === 0) return
  if (!measured.value) {
    plot?.destroy()
    plot = undefined
    hoverIndex.value = null
    return
  }

  const latency = latencyMode.value
  const size = { width: bounds.clientWidth, height: bounds.clientHeight }
  const end = (latestSample.value?.time_ms ?? Date.now()) / 1000
  const start = end - period.value * 60
  const times = chartPoints.value.map(point => point.time / 1000)
  const data: uPlot.AlignedData = latency
    ? [times, chartPoints.value.map(point => point.rtt)]
    : [times, chartPoints.value.map(point => point.up), chartPoints.value.map(point => point.down)]

  if (plot && plotMode === latency) {
    if (plot.width !== size.width || plot.height !== size.height) plot.setSize(size)
    const chart = plot
    chart.batch(() => {
      chart.setData(data)
      chart.setScale('x', { min: start, max: end })
    })
    return
  }

  plot?.destroy()
  hoverIndex.value = null
  plotMode = latency
  const styles = getComputedStyle(host)
  const color = (name: string) => styles.getPropertyValue(name).trim()
  const axis: uPlot.Axis = {
    stroke: color('--muted'),
    font: '11px ui-monospace, Menlo, monospace',
    ticks: { show: false },
  }
  plot = new uPlot({
    ...size,
    padding: [9, 26, 0, 0],
    legend: { show: false },
    cursor: { y: false, drag: { x: false, y: false, setScale: false } },
    scales: {
      x: { time: true, auto: false, min: start, max: end },
      y: { range: (_chart, _min, max) => [0, Math.max(1, max * 1.15)] },
    },
    series: latency
      ? [{}, series(color('--warn'))]
      : [{}, series(color('--lime')), series(color('--cyan'), true)],
    axes: [
      { ...axis, size: 24, gap: 7, space: 79, grid: { show: false },
        values: (_chart, values) => values.map(value => clock.format(value * 1000)) },
      { ...axis, size: latency ? 69 : 88, gap: 7, space: 28,
        grid: { stroke: color('--border'), width: 1 },
        values: (_chart, values) => values.map(value => value === 0 ? '0'
          : latency ? `${value} ms` : rateText(value)) },
    ],
    hooks: {
      setCursor: [chart => {
        const index = chart.cursor.idx
        const left = chart.cursor.left ?? -1
        const point = index == null ? null : chartPoints.value[index]
        const cursorTime = chart.posToVal(left, 'x') * 1000
        hoverIndex.value = point && Math.abs(point.time - cursorTime) <= 1500 ? index ?? null : null
        hoverRight.value = left >= chart.rect.width / 2
      }],
    },
  }, data, host)
}

function clearCursor() {
  hoverIndex.value = null
  plot?.setCursor({ left: -10, top: -10 })
}

function touchCursor(event: PointerEvent) {
  if (!plot || event.pointerType === 'mouse') return
  const rect = plot.over.getBoundingClientRect()
  const left = Math.max(0, Math.min(rect.width, event.clientX - rect.left))
  const top = Math.max(0, Math.min(rect.height, event.clientY - rect.top))
  plot.setCursor({ left, top })
}

function keyCursor(event: KeyboardEvent) {
  if (!plot) return
  if (event.key === 'Escape') {
    clearCursor()
    return
  }
  const step = event.key === 'ArrowLeft' ? -1 : event.key === 'ArrowRight' ? 1 : 0
  if (!step) return
  event.preventDefault()
  const index = Math.max(0, Math.min(chartPoints.value.length - 1,
    (hoverIndex.value ?? chartPoints.value.length) + step))
  const point = chartPoints.value[index]
  if (point) plot.setCursor({ left: plot.valToPos(point.time / 1000, 'x'), top: plot.rect.height / 2 })
}

watch([() => props.scope, period, latencyMode], clearCursor)
watch([chartPoints, latencyMode, measured], draw, { flush: 'post' })
onMounted(() => {
  draw()
  if (graph.value) {
    resizeObserver = new ResizeObserver(draw)
    resizeObserver.observe(graph.value)
  }
})
onBeforeUnmount(() => {
  resizeObserver?.disconnect()
  plot?.destroy()
})
</script>

<template>
  <div class="flow">
    <div class="split flow-heading">
      <h2>{{ title }} · {{ latencyMode ? '延迟' : '流量' }}</h2>
      <div class="row selectors" role="group" aria-label="曲线时间范围">
        <button v-for="minutes in periods" :key="minutes" type="button"
          :aria-pressed="period === minutes" @click="period = minutes">{{ minutes }} 分钟</button>
      </div>
    </div>

    <dl class="metrics">
      <div>
        <dt><i class="key-up" aria-hidden="true"></i>{{ upLabel }}</dt>
        <dd>{{ up.value }}<small v-if="up.unit">{{ up.unit }}</small></dd>
      </div>
      <div>
        <dt><i class="key-down" aria-hidden="true"></i>{{ downLabel }}</dt>
        <dd>{{ down.value }}<small v-if="down.unit">{{ down.unit }}</small></dd>
      </div>
      <div>
        <dt><i v-if="latencyMode" class="key-rtt" aria-hidden="true"></i>{{ rttLabel }}</dt>
        <dd>{{ rtt == null ? '—' : rtt.toFixed(1) }}<small v-if="rtt != null">ms</small></dd>
      </div>
    </dl>

    <div v-if="member" class="row selectors mode" role="group" aria-label="曲线指标">
      <button type="button" :aria-pressed="!latencyMode" @click="showLatency = false">流量</button>
      <button type="button" :aria-pressed="latencyMode" @click="showLatency = true">延迟</button>
    </div>

    <div ref="graph" class="chart" :class="{ empty: !measured }"
      role="group" :aria-label="plotLabel" :tabindex="measured ? 0 : undefined"
      @pointerdown="touchCursor" @pointermove="touchCursor" @pointercancel="clearCursor"
      @keydown="keyCursor" @blur="clearCursor">
      <div ref="canvasHost" aria-hidden="true"></div>
      <p v-if="!measured" class="empty-label muted">{{ emptyMessage }}</p>
      <div v-if="hovered && measured" class="tooltip" :class="{ 'near-start': hoverRight }">
        <div class="muted">{{ clock.format(hovered.time) }}</div>
        <div v-if="latencyMode">{{ rttLabel }} {{ hovered.rtt == null ? '—' : `${hovered.rtt.toFixed(1)} ms` }}</div>
        <template v-else>
          <div><i class="key-up" aria-hidden="true"></i>{{ upLabel }} {{ rateText(hovered.up) }}</div>
          <div><i class="key-down" aria-hidden="true"></i>{{ downLabel }} {{ rateText(hovered.down) }}</div>
        </template>
      </div>
    </div>

    <div class="split chart-note muted">
      <span>{{ latencyMode ? '端到端可靠探测' : direction }}</span>
      <span v-if="stale && latestSample" class="stale">最后更新 {{ clock.format(latestSample.time_ms) }}</span>
    </div>
  </div>
</template>

<style scoped>
.flow { min-width: 0; }
.flow-heading { flex-wrap: wrap; }
.flow h2 { margin: 0; font-size: 17px; font-weight: 600; }
.selectors { gap: 2px; padding: 3px; background: var(--bg); border-radius: 9px; width: fit-content; }
.selectors button { border: 0; border-radius: 6px; padding: 5px 12px; min-height: 28px; font-size: 12px; color: var(--muted); white-space: nowrap; }
.selectors button[aria-pressed="true"] { color: var(--text); background: color-mix(in srgb, var(--text) 14%, var(--box)); }
.metrics { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 8px; margin: 24px 0 20px; }
.metrics dt { display: flex; align-items: center; gap: 7px; color: var(--muted); font-size: 13px; }
.metrics dd { display: flex; align-items: baseline; flex-wrap: wrap; gap: 0 5px; margin: 2px 0 0; font-size: 27px; font-weight: 550; letter-spacing: -.7px; font-variant-numeric: tabular-nums; line-height: 1.35; }
.metrics small { color: var(--muted); font-size: 12px; font-weight: 400; letter-spacing: 0; white-space: nowrap; }
.metrics i, .tooltip i { display: inline-block; flex: 0 0 auto; width: 10px; height: 3px; border-radius: 3px; }
.key-up { background: var(--lime); }
.key-down { background: var(--cyan); }
.key-rtt { background: var(--warn); }
.mode { margin: 0 0 5px auto; }
.chart { position: relative; height: 188px; contain: inline-size; overflow: clip; touch-action: pan-y; }
.chart.empty { border: 1px dashed var(--border); border-radius: 9px; }
.chart:focus-visible { outline: 2px solid var(--cyan); outline-offset: 2px; border-radius: 6px; }
.chart :deep(.u-cursor-x) { border-color: var(--muted); }
.empty-label { position: absolute; inset: 0; display: grid; place-items: center; margin: 0; font-size: 13px; pointer-events: none; }
.tooltip { position: absolute; inset: 8px 8px auto auto; z-index: 2; pointer-events: none; border: 1px solid var(--border); border-radius: 9px; background: var(--bg); padding: 7px 10px; font-size: 12px; font-variant-numeric: tabular-nums; }
.tooltip.near-start { inset: 8px auto auto 8px; }
.tooltip i { margin-inline-end: 5px; vertical-align: middle; }
.chart-note { flex-wrap: wrap; font-size: 12px; gap: 3px 10px; margin-top: 7px; }
.stale { color: var(--warn); }

@media (max-width: 820px) {
  .metrics dd { font-size: 22px; }
}
@media (max-width: 530px) {
  .flow h2 { font-size: 15px; }
  .selectors button { padding: 5px 8px; }
  .metrics { margin: 20px 0 15px; }
  .metrics dt { font-size: 12px; gap: 5px; }
  .metrics dd { font-size: 20px; column-gap: 3px; }
  .metrics small { font-size: 11px; }
  .chart { height: 150px; }
}
</style>
