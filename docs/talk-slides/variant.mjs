// Writes the public version of the deck: the stage deck (slides.md) minus the demo cue slides.
//
//   node variant.mjs [out.md] [--hash]
//
// Slides whose frontmatter has `demoCue: true` ("Run it", "Open the dump in MAT", …) get
// `hide: true`, so Slidev leaves them out of the build, the PDF export and the overview; the
// "▶ demo" tags on the slides that stay are removed, and the "hprof-analyzer" buttons point at docs/talk-dumps. --hash switches on the hash router (GitHub
// Pages: deep links like /talk/#/12 instead of /talk/12). Default output: slides.public.md, next
// to slides.md, so components/, public/ and style.css resolve the same way.
import { existsSync, readdirSync, readFileSync, writeFileSync } from 'node:fs'

const args = process.argv.slice(2)
const out = args.find(a => !a.startsWith('--')) ?? 'slides.public.md'
let src = readFileSync(new URL('./slides.md', import.meta.url), 'utf8')

let cues = 0
src = src.replace(/\n---\n((?:[A-Za-z][A-Za-z0-9_]*:[^\n]*\n)+)---\n/g, (block, fm) => {
  if (!/^demoCue:\s*true\s*$/m.test(fm) || /^hide:/m.test(fm)) return block
  cues++
  return `\n---\n${fm}hide: true\n---\n`
})
const tags = (src.match(/<div class="cue-tag">▶ demo<\/div>\n?/g) ?? []).length
src = src.replace(/\n?<div class="cue-tag">▶ demo<\/div>\n?/g, '\n')
// The "hprof-analyzer" buttons open dumps from the speaker's laptop (127.0.0.1). In the public
// version they point at the gzipped copies in docs/talk-dumps/ (served by Pages next to the web
// tool) where one exists; the rest (the secrets dumps) lose their button.
const packed = new Set(existsSync(new URL('../talk-dumps/', import.meta.url)) ? readdirSync(new URL('../talk-dumps/', import.meta.url)) : [])
let dumpButtons = 0, dropped = 0
src = src.replace(/ dump="([^"]*)"/g, (_, list) => {
  const pub = list.split(',').map(d => d.trim()).filter(Boolean)
    .map(d => d.endsWith('.gz') ? d : d + '.gz').filter(d => packed.has(d) || (dropped++, false))
  dumpButtons += pub.length
  return pub.length ? ` public-dump="${pub.join(', ')}"` : ''
})
if (args.includes('--hash')) src = src.replace(/^---\n/, '---\nrouterMode: hash\n')

writeFileSync(new URL(`./${out}`, import.meta.url), src)
console.log(`${out}: ${cues} demo cue slides hidden, ${tags} demo tags removed, ${dumpButtons} dump buttons point to docs/talk-dumps (${dropped} unpublished dumps dropped)`)
