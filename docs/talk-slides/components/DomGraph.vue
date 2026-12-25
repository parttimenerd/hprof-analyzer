<template>
  <svg :width="w" :height="h" class="dg" role="img" :aria-label="tree ? 'dominator tree' : 'object graph'">
    <defs>
      <marker :id="mid" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
        <path d="M0,0 L10,5 L0,10 z" fill="#333" />
      </marker>
    </defs>
    <line v-for="e in edges" :key="e[0] + e[1]" v-bind="edge(e)" class="e" :marker-end="`url(#${mid})`" />
    <g v-for="(n, k) in nodes" :key="k">
      <rect :x="n.x - n.w / 2" :y="n.y - 17" :width="n.w" height="34" rx="6" :class="n.red ? 'n red' : 'n'" />
      <text :x="n.x" :y="n.y + 5" text-anchor="middle" :class="n.red ? 't red' : 't'">{{ n.label }}</text>
    </g>
  </svg>
</template>

<script setup>
import { computed } from 'vue'
const props = defineProps({ tree: { type: Boolean, default: false } })
const w = 360, h = 330
const mid = computed(() => (props.tree ? 'arr-t' : 'arr-g'))
// same objects in both pictures; only the edges differ
const nodes = computed(() => props.tree
  ? { root: { x: 180, y: 30, w: 70, label: 'root' }, A: { x: 60, y: 140, w: 44, label: 'A' }, B: { x: 140, y: 140, w: 44, label: 'B' },
      C: { x: 270, y: 140, w: 150, label: 'C retains 60 MB', red: true }, D: { x: 270, y: 260, w: 44, label: 'D', red: true } }
  : { root: { x: 180, y: 30, w: 70, label: 'root' }, A: { x: 100, y: 110, w: 44, label: 'A' }, B: { x: 260, y: 110, w: 44, label: 'B' },
      C: { x: 180, y: 190, w: 44, label: 'C' }, D: { x: 180, y: 280, w: 110, label: 'D: 60 MB', red: true } })
const edges = computed(() => props.tree
  ? [['root', 'A'], ['root', 'B'], ['root', 'C'], ['C', 'D']]
  : [['root', 'A'], ['root', 'B'], ['A', 'C'], ['B', 'C'], ['C', 'D']])
// shorten each edge so it starts/ends at the box border (boxes are 34px high)
function edge([a, b]) {
  const p = nodes.value[a], q = nodes.value[b]
  const dx = q.x - p.x, dy = q.y - p.y, len = Math.hypot(dx, dy)
  const s = 20 / Math.abs(dy / len || 1), t = 22 / Math.abs(dy / len || 1)
  return { x1: p.x + (dx / len) * s, y1: p.y + (dy / len) * s, x2: q.x - (dx / len) * t, y2: q.y - (dy / len) * t }
}
</script>

<style scoped>
.dg { overflow: visible; }
.e { stroke: #333; stroke-width: 1.6; }
.n { fill: #fff; stroke: #333; stroke-width: 2; }
.n.red { stroke: #e3001b; }
.t { font-family: 'JetBrains Mono', monospace; font-size: 15px; fill: #191919; }
.t.red { fill: #e3001b; }
</style>
