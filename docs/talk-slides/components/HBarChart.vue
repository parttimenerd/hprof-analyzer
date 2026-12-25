<template>
  <figure class="hbar" :style="{ width: width + 'px' }">
    <div v-if="series.length > 1" class="legend">
      <span v-for="s in series" :key="s.name" class="key"><i :style="{ background: s.color }" />{{ s.name }}</span>
    </div>
    <svg :width="width" :height="height" role="img" :aria-label="title">
      <title>{{ title }}</title>
      <!-- recessive vertical grid -->
      <g v-for="t in ticks" :key="'g' + t">
        <line :x1="x(t)" :x2="x(t)" :y1="0" :y2="plotH" class="grid" />
        <text :x="x(t)" :y="plotH + 16" class="tick" text-anchor="middle">{{ t }}{{ unit }}</text>
      </g>
      <g v-for="(r, ri) in rows" :key="r.label">
        <text :x="labelW - 12" :y="rowY(ri) + groupH / 2 + 5" class="cat" text-anchor="end">{{ r.label }}</text>
        <g v-for="(v, vi) in r.values" :key="vi">
          <path :d="barPath(rowY(ri) + vi * (barH + 2), v)" :fill="r.color || series[vi].color">
            <title>{{ r.label }} · {{ series[vi].name }}: {{ fmt(v) }}{{ unit }}</title>
          </path>
          <text :x="x(v) + 6" :y="rowY(ri) + vi * (barH + 2) + barH / 2 + 5" class="val">{{ fmt(v) }}{{ unit }}<tspan v-if="series.length > 1 && directLabels" class="sname"> {{ series[vi].name }}</tspan></text>
        </g>
      </g>
      <line :x1="labelW" :x2="labelW" :y1="0" :y2="plotH" class="axis" />
    </svg>
    <figcaption v-if="source">{{ source }}</figcaption>
  </figure>
</template>

<script setup>
import { computed } from 'vue'
const props = defineProps({
  title: { type: String, required: true },
  rows: { type: Array, required: true },      // [{ label, values: [n, n, …], color? }] — one value per series; color overrides for single-series rows
  series: { type: Array, required: true },    // [{ name, color }] in fixed categorical order
  unit: { type: String, default: '' },
  max: { type: Number, default: 0 },
  tickStep: { type: Number, default: 0 },
  width: { type: Number, default: 820 },
  labelW: { type: Number, default: 230 },
  barH: { type: Number, default: 22 },
  rowGap: { type: Number, default: 16 },
  source: { type: String, default: '' },
  directLabels: { type: Boolean, default: true },
  decimals: { type: Number, default: 0 },
})
const groupH = computed(() => props.series.length * (props.barH + 2) - 2)
const plotH = computed(() => props.rows.length * (groupH.value + props.rowGap))
const height = computed(() => plotH.value + 24)
const vmax = computed(() => props.max || Math.max(...props.rows.flatMap(r => r.values)) * 1.15)
const plotW = computed(() => props.width - props.labelW - 150)
const x = (v) => props.labelW + (v / vmax.value) * plotW.value
const rowY = (i) => i * (groupH.value + props.rowGap) + props.rowGap / 2
const ticks = computed(() => {
  const step = props.tickStep || niceStep(vmax.value / 4)
  const out = []
  for (let t = 0; t <= vmax.value + 1e-9; t += step) out.push(+t.toFixed(6))
  return out
})
function niceStep(raw) {
  const p = 10 ** Math.floor(Math.log10(raw)); const m = raw / p
  return (m < 1.5 ? 1 : m < 3.5 ? 2 : m < 7.5 ? 5 : 10) * p
}
const fmt = (v) => v.toLocaleString('en-US', { maximumFractionDigits: props.decimals, minimumFractionDigits: props.decimals })
// bar anchored at the baseline, 4px rounded data end
function barPath(y, v) {
  const x0 = props.labelW, x1 = Math.max(x(v), x0 + 4), h = props.barH, r = Math.min(4, h / 2, x1 - x0)
  return `M${x0},${y} H${x1 - r} Q${x1},${y} ${x1},${y + r} V${y + h - r} Q${x1},${y + h} ${x1 - r},${y + h} H${x0} Z`
}
</script>

<style scoped>
.hbar { margin: 0 auto; font-family: 'Lato', sans-serif; text-align: left; }
.legend { display: flex; gap: 1.4rem; margin: 0 0 0.4rem 230px; font-size: 1.1rem; color: #444; }
.key i { display: inline-block; width: 0.8rem; height: 0.8rem; border-radius: 2px; margin-right: 0.4rem; vertical-align: -1px; }
.grid { stroke: #efefef; stroke-width: 1; }
.axis { stroke: #999; stroke-width: 1; }
.tick { fill: #777; font-size: 14px; }
.cat { fill: #191919; font-size: 18px; }
.val { fill: #191919; font-size: 17px; font-weight: 700; }
.sname { fill: #666; font-weight: 400; }
figcaption { margin: 0.3rem 0 0 230px; font-size: 0.8rem; color: #aaa; }
</style>
