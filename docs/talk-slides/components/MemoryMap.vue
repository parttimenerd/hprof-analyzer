<template>
  <div class="mm" :class="{ mini }">
    <div class="box container" :class="hl('container')">
      <div class="label">container / OS limit <span class="err">exit 137 · no Java error, no dump</span></div>
      <div class="box process" :class="hl('process')">
        <div class="label">JVM process (RSS)</div>
        <div class="box heap" :class="hl('heap')">
          <div class="label">heap (-Xmx) · young + old
            <span class="err">Java heap space · GC overhead limit exceeded · Requested array size exceeds VM limit</span>
          </div>
          <div v-if="!mini" class="dump">← the only box a heap dump sees</div>
        </div>
        <div class="row">
          <div class="box small" :class="hl('metaspace')"><div class="label">metaspace</div><span class="err">Metaspace · Compressed class space</span></div>
          <div class="box small" :class="hl('threads')"><div class="label">thread stacks</div><span class="err">unable to create native thread</span></div>
          <div class="box small" :class="hl('direct')"><div class="label">direct buffers</div><span class="err">Cannot reserve … direct buffer memory</span></div>
          <div class="box small dim" :class="hl('other')"><div class="label">code cache · GC · JNI</div><span class="err">NMT shows them</span></div>
        </div>
      </div>
    </div>
  </div>
</template>

<script setup>
const props = defineProps({
  highlight: { type: String, default: '' }, // container | process | heap | metaspace | threads | direct | other
  mini: { type: Boolean, default: false },
})
const hl = (name) => (props.highlight && props.highlight === name ? 'lit' : props.highlight ? 'faded' : '')
</script>

<style scoped>
/* thin black lines like the rest of the deck; red = OOM messages and the highlighted box */
.mm { font-family: 'JetBrains Mono', monospace; font-size: 0.95rem; color: #222; }
.box { border: 1.5px solid #333; border-radius: 8px; padding: 0.5rem 0.75rem; margin-top: 0.45rem; background: #fff; }
.container { border-style: dashed; }
.heap { border-width: 2px; }
.row { display: grid; grid-template-columns: repeat(4, 1fr); gap: 0.5rem; }
.dim { border-style: dashed; border-color: #aaa; color: #888; }
.label { font-weight: 700; }
.err { display: block; color: #e3001b; font-weight: 400; margin-top: 0.2rem; }
.dim .err { color: #999; }
.dump { margin-top: 0.3rem; color: #666; font-family: 'Lato', sans-serif; font-style: italic; }
.lit { border-color: #e3001b; border-width: 3px; }
.lit > .label { color: #e3001b; }
.faded { opacity: 0.3; }
.container.faded, .process.faded { opacity: 1; } /* keep the frame readable, fade the leaves */

/* mini: a "you are here" icon in the corner, no text, the highlighted box filled red */
.mm.mini { position: absolute; bottom: 1.1rem; right: 9rem; width: 7.5rem; font-size: 0; }
.mini .label, .mini .err, .mini .dump { display: none; }
.mini .box { padding: 3px; margin-top: 3px; border-width: 1px; border-radius: 3px; min-height: 0.5rem; }
.mini .heap { min-height: 1.1rem; }
.mini .row { gap: 3px; }
.mini .small { min-height: 0.7rem; }
.mini .lit { background: #e3001b; border-color: #e3001b; border-width: 1px; }
.mini .faded { opacity: 0.45; }
</style>

<style>
html.dark .mm { color: #eee; }
html.dark .mm .box { background: transparent; border-color: #ccc; }
</style>
