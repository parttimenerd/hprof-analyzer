<!--
  Fallback recording for a live demo: a small button in the slide corner opens the
  recording full-screen with a chapter bar.
    <Recording src="casts/d01-swiss-cheese.cast" />   asciinema cast (chapters = its "m" markers)
    <Recording src="videos/d08.webm" />                video (chapters = videos/d08.chapters.json)
    <Recording src="casts/a.cast, casts/b.cast" />     one button per recording
    <Recording src="…" left />                         bottom-left (when the right corner is taken)
  While open, the keys belong to the player, not to Slidev:
    → ] PageDown  next chapter (the clicker skips chapters)    ← [ PageUp  previous chapter
    Space k  play/pause    1–9  jump to chapter    + −  speed (video)    Esc q  close
  Casts and videos are re-recorded by talk-demo/record-casts.sh and record-videos.sh.
-->
<template>
  <div class="rec-btns" :class="{ left }">
    <button v-for="f in files" :key="f" class="rec-btn" :title="`Play the recording (${nameOf(f)})`"
            @click.stop="openPlayer(f)">▶ {{ files.length > 1 ? nameOf(f).replace(/^d\d+[a-z]?-/, '') : 'recording' }}</button>
  </div>
  <Teleport to="body">
    <div v-if="open" class="rec-overlay" @click.self="close">
      <div class="rec-frame">
        <div class="rec-top">
          <span class="rec-name">{{ name }}</span>
          <span class="rec-hint">→ next · ← back · space pause · esc close</span>
          <button class="rec-x" @click="close" title="Close (Esc)">✕</button>
        </div>
        <div v-if="isCast" ref="castEl" class="rec-player"></div>
        <video v-else ref="videoEl" class="rec-player" :src="url" controls autoplay muted
               @timeupdate="onVideoTime" @ratechange="rate = videoEl.playbackRate"></video>
        <div class="rec-bar">
          <button class="rec-ctl" @click="prev" title="Previous chapter (←)">⏮</button>
          <button class="rec-ctl" @click="toggle" title="Play/pause (space)">⏯</button>
          <button class="rec-ctl" @click="next" title="Next chapter (→)">⏭</button>
          <span v-if="!isCast" class="rec-rate">{{ rate }}×</span>
          <div class="rec-chapters">
            <button v-for="(c, i) in chapters" :key="i" class="rec-chap" :class="{ on: i === current }"
                    @click="jump(i)" :title="`${fmt(c.time)} · key ${i + 1}`">
              <b>{{ i + 1 }}</b> {{ c.label }}
            </button>
            <span v-if="!chapters.length" class="rec-none">no chapters</span>
          </div>
        </div>
      </div>
    </div>
  </Teleport>
</template>

<script setup>
import { computed, nextTick, onBeforeUnmount, ref } from 'vue'

const props = defineProps({
  src: { type: String, required: true },
  idle: { type: Number, default: 2 }, // casts: cap pauses at this many seconds
  left: { type: Boolean, default: false }, // bottom-left instead of bottom-right
})

const base = import.meta.env.BASE_URL || '/'
const files = computed(() => props.src.split(',').map((f) => f.trim()).filter(Boolean))
const active = ref(files.value[0])
const nameOf = (f) => f.split('/').pop().replace(/\.(cast|webm)$/, '')
const url = computed(() => base + active.value.replace(/^\//, ''))
const isCast = computed(() => active.value.endsWith('.cast'))
const name = computed(() => nameOf(active.value))

const open = ref(false)
const chapters = ref([])
const current = ref(-1)
const rate = ref(1)
const castEl = ref(null)
const videoEl = ref(null)
let player = null
let castPaused = false

function loadPlayerLib() {
  if (window.AsciinemaPlayer) return Promise.resolve()
  if (!document.getElementById('asciinema-player-css')) {
    const l = document.createElement('link')
    l.id = 'asciinema-player-css'; l.rel = 'stylesheet'
    l.href = base + 'vendor/asciinema-player/asciinema-player.css'
    document.head.appendChild(l)
  }
  return new Promise((resolve, reject) => {
    const s = document.createElement('script')
    s.src = base + 'vendor/asciinema-player/asciinema-player.min.js'
    s.onload = resolve; s.onerror = reject
    document.head.appendChild(s)
  })
}

// chapters of a cast: its marker events, as absolute (uncompressed) times
function castChapters(text) {
  let t = 0
  const out = []
  for (const line of text.split('\n').slice(1)) {
    if (!line.trim()) continue
    const [dt, code, data] = JSON.parse(line)
    t += dt
    if (code === 'm') out.push({ time: t, label: data })
  }
  return out
}

async function openPlayer(f) {
  active.value = f
  chapters.value = []
  open.value = true
  current.value = -1
  window.addEventListener('keydown', onKey, true)
  await nextTick()
  if (isCast.value) {
    const [text] = await Promise.all([fetch(url.value).then((r) => r.text()), loadPlayerLib()])
    chapters.value = castChapters(text)
    player = window.AsciinemaPlayer.create({ data: text }, castEl.value, {
      autoPlay: true, fit: 'both', idleTimeLimit: props.idle, theme: 'asciinema',
      terminalFontFamily: "'JetBrains Mono', monospace", controls: true,
    })
    player.addEventListener('marker', ({ index }) => { current.value = index })
    player.addEventListener('playing', () => { castPaused = false })
    player.addEventListener('pause', () => { castPaused = true })
    player.addEventListener('ended', () => { castPaused = true })
  } else {
    chapters.value = await fetch(url.value.replace(/\.webm$/, '.chapters.json'))
      .then((r) => (r.ok ? r.json() : [])).catch(() => [])
  }
}

function close() {
  window.removeEventListener('keydown', onKey, true)
  if (player) { player.dispose(); player = null }
  open.value = false
  // give the keyboard back to Slidev (it ignores keys while a button has focus)
  document.activeElement && document.activeElement.blur && document.activeElement.blur()
}
onBeforeUnmount(close)

function onVideoTime() {
  const t = videoEl.value.currentTime
  let i = -1
  chapters.value.forEach((c, k) => { if (c.time <= t + 0.05) i = k })
  current.value = i
}

function jump(i) {
  if (i < 0 || i >= chapters.value.length) return
  current.value = i
  if (player) { player.seek({ marker: i }); player.play() }
  else if (videoEl.value) { videoEl.value.currentTime = chapters.value[i].time; videoEl.value.play() }
}
function next() {
  const i = current.value + 1
  if (i < chapters.value.length) return jump(i)
  // past the last chapter: go to the end
  if (player) player.seek('100%')
  else if (videoEl.value) videoEl.value.currentTime = videoEl.value.duration || 1e9
}
function prev() {
  // like a music player: back to the start of this chapter, or the one before if we just started it
  const i = current.value
  if (i <= 0) {
    if (player) { player.seek(0); player.play() } else if (videoEl.value) videoEl.value.currentTime = 0
    current.value = -1 // playback (marker event / timeupdate) sets it again
    return
  }
  if (player) return jump(i - 1)
  const v = videoEl.value
  jump(v.currentTime - chapters.value[i].time > 1.5 ? i : i - 1)
}
async function toggle() {
  if (player) {
    castPaused ? player.play() : player.pause()
    return
  }
  const v = videoEl.value
  v.paused ? v.play() : v.pause()
}
function speed(d) {
  if (!videoEl.value) return
  const steps = [0.5, 1, 1.5, 2, 4]
  const k = Math.max(0, Math.min(steps.length - 1, steps.indexOf(rate.value) + d))
  videoEl.value.playbackRate = rate.value = steps[k]
}

function onKey(e) {
  const k = e.key
  const handled = {
    ArrowRight: next, ']': next, PageDown: next,
    ArrowLeft: prev, '[': prev, PageUp: prev,
    ' ': toggle, k: toggle,
    Escape: close, q: close,
    '+': () => speed(1), '=': () => speed(1), '-': () => speed(-1),
  }[k] || (/^[1-9]$/.test(k) ? () => jump(+k - 1) : null)
  // swallow every key while open so Slidev doesn't change slides underneath
  e.stopImmediatePropagation()
  e.preventDefault()
  handled && handled()
}

const fmt = (t) => `${Math.floor(t / 60)}:${String(Math.floor(t % 60)).padStart(2, '0')}`
</script>

<style scoped>
/* fixed, not absolute: the scaled slide (transform) is the containing block, so the
   button lands in the slide corner whatever wrapper div it was placed in */
.rec-btns { position: fixed; right: 18px; bottom: 14px; z-index: 20; display: flex; gap: 6px; }
.rec-btns.left { right: auto; left: 18px; }
.rec-btn {
  font: 400 11px 'Lato', sans-serif; letter-spacing: 0.03em;
  color: #9a9a9a; background: transparent; border: 1px solid #dddddd; border-radius: 4px;
  padding: 2px 8px; cursor: pointer; opacity: 0.55;
}
.rec-btn:hover { opacity: 1; color: #e3001b; border-color: #e3001b; }
@media print { .rec-btns { display: none; } }
</style>

<style>
/* teleported to <body>, so not scoped */
.rec-overlay {
  position: fixed; inset: 0; z-index: 1000; background: rgba(0, 0, 0, 0.88);
  display: flex; align-items: center; justify-content: center;
}
.rec-frame { width: 92vw; height: 92vh; display: flex; flex-direction: column; gap: 8px; }
.rec-top { display: flex; align-items: center; gap: 16px; color: #bbb; font: 400 13px 'Lato', sans-serif; }
.rec-name { font-weight: 700; color: #fff; }
.rec-hint { opacity: 0.6; flex: 1; }
.rec-x { background: none; border: none; color: #ddd; font-size: 20px; cursor: pointer; }
.rec-player { flex: 1; min-height: 0; width: 100%; background: #121314; object-fit: contain; }
.rec-player .ap-wrapper { height: 100%; }
.rec-bar { display: flex; align-items: center; gap: 6px; font: 400 13px 'Lato', sans-serif; }
.rec-ctl { background: #2a2a2a; color: #eee; border: none; border-radius: 4px; padding: 4px 10px; cursor: pointer; font-size: 15px; }
.rec-rate { color: #bbb; margin: 0 6px; min-width: 2.5em; }
.rec-chapters { display: flex; gap: 6px; overflow-x: auto; flex: 1; margin-left: 8px; }
.rec-chap {
  white-space: nowrap; background: #1d1d1d; color: #cfcfcf; border: 1px solid #333; border-radius: 4px;
  padding: 4px 10px; cursor: pointer; font: inherit;
}
.rec-chap b { color: #888; margin-right: 4px; }
.rec-chap.on { border-color: #e3001b; color: #fff; }
.rec-chap.on b { color: #e3001b; }
.rec-none { color: #777; }
</style>
