<template>
  <figure class="line" :style="{ width: width + 'px' }">
    <div v-if="series.length > 1 && !series.every(s => s.endLabel)" class="legend">
      <span v-for="s in series" :key="s.name" class="key"><i :style="{ background: s.color }" />{{ s.name }}</span>
    </div>
    <svg :width="width" :height="height" role="img" :aria-label="title">
      <title>{{ title }}</title>
      <g v-for="t in yTicks" :key="'y' + t">
        <line :x1="padL" :x2="padL + plotW" :y1="y(t)" :y2="y(t)" class="grid" />
        <text :x="padL - 8" :y="y(t) + 4" class="tick" text-anchor="end">{{ t }}</text>
      </g>
      <g v-for="t in xTicks" :key="'x' + t">
        <text :x="x(t)" :y="padT + plotH + 18" class="tick" text-anchor="middle">{{ t }}{{ xUnit }}</text>
      </g>
      <text :x="padL - 40" :y="padT - 10" class="axisname">{{ yLabel }}</text>
      <!-- reference line (e.g. the -Xmx limit), dashed, labelled -->
      <g v-if="refLine">
        <line :x1="padL" :x2="padL + plotW" :y1="y(refLine.y)" :y2="y(refLine.y)" class="ref" />
        <text :x="padL + plotW" :y="y(refLine.y) - 6" class="reflbl" text-anchor="end">{{ refLine.label }}</text>
      </g>
      <g v-for="s in series" :key="s.name">
        <polyline :points="s.points.map(p => `${x(p[0])},${y(p[1])}`).join(' ')" :stroke="s.color" class="ln" />
        <circle v-for="(p, i) in s.points" :key="i" :cx="x(p[0])" :cy="y(p[1])" r="7" class="hit"><title>{{ s.name }} · {{ p[0] }}{{ xUnit }}: {{ p[1] }} {{ yUnit }}</title></circle>
        <circle :cx="x(last(s)[0])" :cy="y(last(s)[1])" r="4.5" :fill="s.color" stroke="#fff" stroke-width="2" />
        <text :x="x(last(s)[0]) + 9" :y="y(last(s)[1]) + 5" class="end">{{ s.endLabel || s.name }}</text>
      </g>
      <line :x1="padL" :x2="padL + plotW" :y1="padT + plotH" :y2="padT + plotH" class="axis" />
    </svg>
    <figcaption v-if="source">{{ source }}</figcaption>
  </figure>
</template>

<script setup>
import { computed } from 'vue'
const props = defineProps({
  title: { type: String, required: true },
  series: { type: Array, required: true },   // [{ name, color, points: [[x, y], …], endLabel? }]
  yMax: { type: Number, required: true },
  xMax: { type: Number, required: true },
  yStep: { type: Number, default: 16 },
  xStep: { type: Number, default: 5 },
  yLabel: { type: String, default: '' },
  yUnit: { type: String, default: '' },
  xUnit: { type: String, default: '' },
  refLine: { type: Object, default: null },  // { y, label }
  width: { type: Number, default: 820 },
  height: { type: Number, default: 330 },
  source: { type: String, default: '' },
  padR: { type: Number, default: 190 },  // room for the end labels
})
const padL = 56, padT = 24
const plotW = computed(() => props.width - padL - props.padR)
const plotH = computed(() => props.height - padT - 30)
const x = (v) => padL + (v / props.xMax) * plotW.value
const y = (v) => padT + plotH.value - (v / props.yMax) * plotH.value
const range = (max, step) => { const o = []; for (let t = 0; t <= max; t += step) o.push(t); return o }
const yTicks = computed(() => range(props.yMax, props.yStep))
const xTicks = computed(() => range(props.xMax, props.xStep))
const last = (s) => s.points[s.points.length - 1]
</script>

<style scoped>
.line { margin: 0 auto; font-family: 'Lato', sans-serif; text-align: left; }
.legend { display: flex; gap: 1.4rem; margin: 0 0 0.3rem 56px; font-size: 1.1rem; color: #444; }
.key i { display: inline-block; width: 0.8rem; height: 0.8rem; border-radius: 2px; margin-right: 0.4rem; vertical-align: -1px; }
.grid { stroke: #efefef; stroke-width: 1; }
.axis { stroke: #999; stroke-width: 1; }
.tick { fill: #777; font-size: 15px; }
.axisname { fill: #666; font-size: 15px; }
.ln { fill: none; stroke-width: 3.5; stroke-linejoin: round; stroke-linecap: round; }
.hit { fill: transparent; }
.ref { stroke: #191919; stroke-width: 1.5; stroke-dasharray: 5 4; }
.reflbl { fill: #191919; font-size: 16px; font-weight: 400; }
.end { fill: #191919; font-size: 18px; font-weight: 700; }
figcaption { margin: 0.2rem 0 0 56px; font-size: 0.8rem; color: #aaa; }
</style>
