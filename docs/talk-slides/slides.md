---
theme: seriph
title: "Your JVM Is Out of Memory. Now What?"
info: |
  Voxxed Days Zürich, 2027-03-09 · 60 min.
  Deck v5: the speaker's PowerPoint style; notes under the code line they explain, no arrows across code, light takeaways.
  Speaker notes: full script synchronised with clicks ([click] markers), demo commands, fallbacks (public/casts/), ⏱ clock.
  Fallbacks: every demo slide has a faint "▶ recording" button (bottom-right): full-screen player with chapters; → / PageDown (clicker) = next chapter, ← back, space pause, 1–9 jump, Esc close. Re-record: talk-demo/record-casts.sh, record-videos.sh.
class: text-center
highlighter: shiki
lineNumbers: false
drawings:
  persist: false
transition: none
mdc: true
fonts:
  sans: 'Lato'
  serif: 'Lobster'   # loaded for .hand quotes; headings are pinned to Lato in style.css
  mono: 'JetBrains Mono'
  local: 'Arial Black'
  weights: '300,400,700,900'
  italic: false
layout: cover
background: '#ffffff'
---

<LightModeToggle />

<div class="statement medium" style="color:#111">Your JVM Is Out of Memory.<br/>Now What?</div>

<div class="mt-10" style="color:#111; font-size: 1.9rem">Johannes Bechberger</div>
<div style="color:#444; font-size: 1.3rem">mostlynerdless.de · OpenJDK Developer, SAP</div>

<img src="/sapmachine.svg" class="mascot" style="height: 9rem" />

<!--
⏱ 00:00 — Don't talk over the title. Don't introduce yourself yet. Walk to the terminal (already open, font size up, `cd docs/talk-demo`, `./demo.sh setup` ran before the talk).

COLD OPEN, two photos and one sentence, then run D1 (next slides).

Why no about-me here: the hook has to land in the first 30 seconds; who you are matters after they care about the problem.
-->

---
layout: none
title: "Swiss cheese"
---

<img src="/cheese-emmental.jpg" class="absolute inset-0 w-full h-full object-cover" />
<div class="photo-credit">Emmentaler · Manuel2, CC BY-SA 2.0 DE, Wikimedia Commons</div>

<!--
⏱ 00:05 · 5 s, say nothing or one word: "Switzerland."
-->

---
layout: none
title: "Cheese shop"
---

<img src="/cheese-shop.jpg" class="absolute inset-0 w-full h-full object-cover" />
<div class="photo-credit">Photo: natürli zürioberland ag</div>

<!--
⏱ 00:10 · 10 s
"Let's open a cheese shop. Online, of course: 300,000 cheeses from every dairy in the country."
Point at the labels if you like: "Every cheese has one name — Chilikäse, Weinbergkäse, Bachtelstein. No translations. Remember that."
Photo: natürli zürioberland ag (naturli-ag.ch), credited on the slide.
COLD OPEN line, then the code: "This JVM is about to run out of memory — and nothing in it leaks."
-->

---
layout: none
title: "Raclette"
---

<img src="/cheese-raclette.jpg" class="absolute inset-0 w-full h-full object-cover" />
<div class="photo-caption">Raclette: Germany's New Year's Eve dinner</div>
<div class="photo-credit">Photo: natürli zürioberland ag</div>

<!--
⏱ 00:20 · 10 s, a smile, then move on.
"And the bestseller? Raclette. In Germany, half the country melts it on New Year's Eve." (Raclette and fondue are the classic German Silvester dinners.)
Callback for later: Raclette is one of the six varieties in the demo's catalog.
Photo: natürli zürioberland ag (naturli-ag.ch), credited on the slide.
-->

---
layout: default
title: "D1 code"
---

# A cheese shop

<div class="code-md">

```java {all|2|3-5|all}
class Cheese {
  Map<Locale, String> names    = new HashMap<>();
  Map<String, String> pairings = new HashMap<>();
  List<String>        awards   = new ArrayList<>();
  List<Review>        reviews  = new ArrayList<>();
}
```

</div>

<div v-click="1" class="callout why" style="top: 137px">gets 1 name</div>
<div v-click="2" class="callout why" style="top: 172px">bestsellers only</div>
<div v-click="2" class="callout why" style="top: 206px">rarely won</div>
<div v-click="2" class="callout why" style="top: 241px">rarely written</div>

<div v-click="1" class="cite bottom">Greyerzer is Gruyère in French, but our demo stores one name per cheese.</div>

<div class="cmdline">./demo.sh swiss-cheese</div>


<!--
⏱ 00:15 · D1 · live · ~45 s including the code walk.

"Here's the cheese in our code. A cheese has a name — in Switzerland's four national languages…"

[click] "…German, French, Italian and Romansh. A map per cheese, created up front. And then our demo fills in one name per cheese. Greyerzer would be Gruyère in French — we ignore that. One entry, every time."

[click] "Wine pairings — we curate those for the bestsellers. Awards — almost no cheese ever wins one. Reviews — most cheeses are never reviewed. Three more collections, created in the constructor, just in case."

[click] "Let's load 300,000 cheeses into a 64 MB heap."
→ switch to the terminal: `./demo.sh swiss-cheese` (PACE=300 makes the counter climb visibly for ~7 s).
Watch: [cheese shop] 50'000 … 100'000 … 150'000 cheeses, heap used 24 / 38 / 54 MB → java.lang.OutOfMemoryError: Java heap space → heap dump ~115 MB.

If asked "but 64 MB is tiny": yes, on purpose — say it on the money slide.
FALLBACK: asciinema play public/casts/d01-swiss-cheese.cast
-->

---
layout: default
title: "Run D1"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it

<div class="hero">

```bash
./demo.sh swiss-cheese
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>300,000 cheeses into <span class="mono">-Xmx64m</span>, the counter climbs</li>
  <li><span class="mono">OutOfMemoryError</span> at about 190,000</li>
  <li>dump written: <span class="mono">dumps/swiss-cheese.hprof</span> (115 MB)</li>
</ol>

<Recording src="casts/d01-swiss-cheese.cast" dump="swiss-cheese.hprof" />

<!--
⏱ 00:45 · D1 live · ~20 s. Switch to the terminal (already in docs/talk-demo, font size up).
Type `./demo.sh swiss-cheese`. PACE (ms per 10,000 cheeses) defaults to 0, so `export PACE=300` in the stage terminal before the talk: the counter then climbs visibly for ~7 s.
Watch: [cheese shop] 50'000 … 150'000 cheeses, heap used 24 … 54 MB → java.lang.OutOfMemoryError: Java heap space → heap dump ~115 MB.
FALLBACK: the ▶ recording button (bottom right).
-->

---
layout: center
---

<div class="statement">Any ideas?</div>

<!--
⏱ 01:00 · 10–15 s. Really wait. Take two answers. Typical: "a leak", "too many cheeses", "the heap is too small".
None of them is quite it — that's the point of the next slide.
-->

---
layout: default
title: "D1 why"
---

# What one cheese costs

<div class="flex items-center justify-center gap-6 mt-10">
  <div class="dbox big">Cheese</div>
  <div class="flex flex-col gap-3">
    <div v-click="1" class="flex items-center gap-3"><div class="dbox">HashMap · names <span class="lbl">(1 entry)</span></div><span class="lbl">one name</span></div>
    <div v-click="2" class="flex items-center gap-3"><div class="dbox red">HashMap · pairings <span class="lbl red">empty</span></div><span class="lbl">bestsellers only</span></div>
    <div v-click="2" class="flex items-center gap-3"><div class="dbox red">ArrayList · awards <span class="lbl red">empty</span></div><span class="lbl">rarely won</span></div>
    <div v-click="2" class="flex items-center gap-3"><div class="dbox red">ArrayList · reviews <span class="lbl red">empty</span></div><span class="lbl">rarely written</span></div>
  </div>
</div>

<div v-click="3" class="grid grid-cols-2 gap-10 mt-12">
  <div><div class="num red">74.9%</div><div class="lbl">collections empty</div></div>
  <div><div class="num red">~45%</div><div class="lbl">heap in empty wrappers</div></div>
</div>

<!--
⏱ 01:15 · 45 s
"Let's draw one cheese."
[click] "One map with its one name in it."
[click] "And three collections that are empty. An empty HashMap or ArrayList is still an object: a header, a size field, a modCount… The backing array is lazy since Java 7u40, but the wrapper isn't."
[click] Numbers from the hprof-analyzer report on the OOM dump (Empty-Collection Cemetery): 576,153 of 769,069 tracked collections empty (re-measured 2026-12-25 after the cheese rename; same shape); ~32.7 MB of a 72 MB heap in empty/singleton wrappers.
"The fixed version — lazy fields, Map.of() — loads all 300,000 cheeses in about 44 MB."
Real world, if you want one line: Hadoop's job history server, 21.4% of a 32 GB heap wasted in empty or one-element collections (MAPREDUCE-7150).
"Hold on to that fix — we'll come back to it."
-->

---
layout: default
title: "Cheese names"
---

# Do cheese names need translating?

<table class="names-table">
<thead><tr><th>Deutsch</th><th>Français</th><th>Italiano</th></tr></thead>
<tbody>
<tr><td>Greyerzer</td><td>Gruyère</td><td>Groviera</td></tr>
<tr><td>Emmentaler</td><td>Emmental</td><td>Emmental</td></tr>
<tr><td>Sbrinz</td><td class="same">Sbrinz</td><td class="same">Sbrinz</td></tr>
<tr><td>Appenzeller</td><td class="same">Appenzeller</td><td>Appenzell</td></tr>
<tr><td>Mönchskopf</td><td>Tête de Moine</td><td>Testa di Monaco</td></tr>
<tr><td>Freiburger Vacherin</td><td>Vacherin fribourgeois</td><td>Vacherin friburghese</td></tr>
<tr><td>Raclette</td><td class="same">Raclette</td><td class="same">Raclette</td></tr>
<tr><td>Bündner Bergkäse</td><td>Fromage des Grisons</td><td>Formaggio dei Grigioni</td></tr>
<tr><td>Glarner Ziger</td><td>Sérac glaronais</td><td>Ricotta glaronese</td></tr>
<tr><td>Waadtländer Tomme</td><td>Tomme vaudoise</td><td>Tomme vodese</td></tr>
<tr><td>Berner Alpkäse</td><td>Fromage d'alpage bernois</td><td>Formaggio d'alpe bernese</td></tr>
<tr><td>Walliser Raclettekäse</td><td>Fromage à raclette du Valais</td><td>Formaggio da raclette vallesano</td></tr>
</tbody>
</table>

<div class="lbl absolute" style="right: 56px; top: 52px">grey: the same name</div>

<div v-click class="answer">Yes. Our demo ignores that:<br/><span class="red">one name per cheese.</span></div>

<!--
⏱ 01:40 · 20 s · why the names map is so empty.
"Do cheese names need translating? Yes: Greyerzer, Gruyère, Groviera. A few don't: Sbrinz is Sbrinz, Raclette is Raclette."
[click] "Our demo ignores all of that: every cheese gets exactly one name. A map with room for four languages, holding one entry."
Names table from the speaker (2026-12-26). In the demo, every cheese stores just its one name.
-->

---
layout: default
title: "Catalog plot"
---

# Why it died at 190,000 cheeses

<LineChart class="mt-2"
  title="Live heap vs number of cheeses, eager collections vs lazy fields, against the demo's 64 MB heap"
  :series="[
    { name: 'eager collections', color: '#e3001b', endLabel: 'eager: 343 B / cheese', points: [[0,0],[50,21.1],[100,38.1],[150,55.6],[200,72.5],[250,89.4],[300,106.4]] },
    { name: 'lazy + Map.of()', color: '#222222', endLabel: 'lazy: 117 B / cheese', points: [[0,0],[50,9.9],[100,15.7],[150,22.0],[200,27.6],[250,33.2],[300,39.1]] }
  ]"
  :yMax="112" :yStep="16" :xMax="300" :xStep="50" yLabel="live heap (MB)" yUnit="MB" xUnit="k"
  :refLine="{ y: 64, label: 'the demo heap: -Xmx64m' }" :width="870" :height="400"
  source="Measured 2026-12-24, JDK 26, classic headers; live bytes from the JVM's class histogram (x: thousands of cheeses)." />

<!--
⏱ 01:45 · 30 s · our own measurement, explains the crash exactly.
"Each eager cheese costs 343 bytes. The line crosses the 64 MB heap at about 180,000 cheeses — and the demo died at 190,000."
"The lazy version costs 117 bytes per cheese: all 300,000 fit in 39 MB."
"Same data. The only difference is four collections created just in case."
Data: target/review/eval/catalog.csv (Eval.java products / lean-products, 50k–300k; same object shape as Cheese / LeanCheese).
-->

---
layout: center
---

<div class="statement">We ran out of memory<br/>storing nothing.</div>

<div class="cite center">“…21.4% of it is wasted due to various suboptimal Java collections, mostly maps and lists that are either empty or contain only one element.”<span class="who">Misha Dmitriev on a 32 GB Hadoop heap, MAPREDUCE-7150</span></div>

<!--
⏱ 02:00 · Say it, pause, move on. This is the line people repeat.
-->

---
layout: default
title: "D2 code"
---

# A tiny HTTP endpoint

<div class="mt-10">

```java
String raw   = query.substring("number=".length());
```

<div v-click="1" class="note"><span class="mono">"1E50000000"</span>, from the request</div>

```java
String plain = new BigDecimal(raw).toPlainString();
```

<div v-click="2" class="note">50,000,000 digits</div>

```java
reply(exchange, 200, plain.length() + " digits");
```

</div>

<div class="cite bottom">“…has a <span class="mono">toPlainString()</span> result with over one billion characters”<span class="who">BigDecimal javadoc, JDK 25</span></div>

<div class="cmdline">./demo.sh parse-bomb</div>


<!--
⏱ 02:15 · D2 · live · ~40 s with the code.
"And it doesn't even take a million cheeses. Here's a tiny service that normalises numbers."
[click] "It takes a number from the query string. As a string: 1E50000000 — ten characters."
[click] "And it turns it into a plain decimal string. toPlainString() has to write out every digit: one followed by fifty million zeros. It pre-sizes a StringBuilder for all of them."
→ terminal: `./demo.sh parse-bomb` — one normal request (12.5) answers, then the bomb → "(connection closed: the server is gone)", dump ~58 MB.
"Unlike the catalog, this one kills any heap size: the attacker picks the exponent."
The JDK's own BigDecimal javadoc warns: a compact value can have "a toPlainString() result with over one billion characters".
FALLBACK: public/casts/d02-parse-bomb.cast
-->

---
layout: default
title: "Run D2"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it

<div class="hero">

```bash
./demo.sh parse-bomb
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li><span class="mono">?number=12.5</span> answers normally</li>
  <li><span class="mono">?number=1E50000000</span>: the server is gone</li>
  <li>dump written: <span class="mono">dumps/parse-bomb.hprof</span> (~58 MB)</li>
</ol>

<Recording src="casts/d02-parse-bomb.cast, casts/d02b-parse-bomb-huge.cast" dump="parse-bomb.hprof, parse-bomb-huge.hprof" />

<!--
⏱ 02:45 · D2 live · ~20 s. → terminal: `./demo.sh parse-bomb` — one normal request (12.5) answers, then the bomb → "(connection closed: the server is gone)", dump ~58 MB.
FALLBACK: the ▶ recording button (two casts: the normal bomb, and the huge exponent that dies before the buffer exists).
-->

---
layout: default
title: "D2 why"
---

# 10 characters in, 50 MB out

<div class="flex items-center justify-center gap-5 mt-14">
  <div class="dbox big">1E50000000</div>
  <div class="lbl">10 bytes</div>
  <div class="text-4xl">→</div>
  <div v-click="1" class="dbox big red">1000000000000000000000000000…</div>
</div>

<div v-click="1" class="mt-6 lbl red">50,000,001 digits · one 50 MB byte[] on a 64 MB heap</div>

<div v-click="2" class="statement medium mt-12">Ten characters.</div>

<div class="cite bottom">“Jackson will attempt to write out the whole number, no matter how large the exponent.”<span class="who">jackson-core #315 (fixed in 2.7.7)</span></div>

<!--
⏱ 03:00
"Ten bytes in the request."
[click] "Fifty megabytes in one array. That's an amplification of five million."
Real world: Jackson had exactly this (jackson-core #315, WRITE_BIGDECIMAL_AS_PLAIN); Jackson 2.15 added StreamReadConstraints with a 1,000-character number limit; JSON-java CVE-2026-59171 (2026) is the same bug.
[click] "Hundreds of thousands of cheeses with nothing in them. Ten characters. Neither of them was a leak."
Optional one-liner: openhtmltopdf, December 2026: "the attack is 311 bytes" — it's not always your code.
-->

---
layout: default
title: "Memory is money"
---

# Most of this doesn't crash. It just costs.

<img src="/ram-prices-light.svg" class="mx-auto -mt-2" style="max-height: 440px" />

<!--
⏱ 03:45 · 45 s
"Both demos crash because I gave them a tiny heap — 64 megabytes. In production, with a real heap, most of this code doesn't crash. It just quietly wastes memory: more RAM, more GC time, bigger instances."
"And memory just got expensive." Point at the curve.
Precise (reviewers flagged this): DDR4 8 Gb chip contract price $1.35 (Jan 2025) → $28 (Nov 2026), ~20×; that's legacy PC chips. Server DRAM: +90% in Q1 2026 alone (TrendForce). Hyperscalers locked in prices; you didn't.
Bridge: "So even when nothing crashes, the waste costs money."
-->

---
layout: center
---

<div class="statement medium">Two dead JVMs.<br/>Now what?</div>

<!--
⏱ 04:30
SPOKEN, the five steps (no agenda slide): "So, now what? Read the error, capture the dump, analyze it, fix it — and protect it."
-->

---
layout: center
title: "About"
---

<img src="/sapmachine.svg" class="mx-auto" style="height: 22rem" />
<img src="/qr-sapmachine.svg" class="qr-corner" />

<!--
⏱ 04:50 · 20 s
"I'm Johannes. I work in the SapMachine team at SAP — that's SAP's OpenJDK distribution — mostly on profilers; the CPU-time profiler in JDK 25 is one of mine. And I built hprof-analyzer, which you'll see in a few minutes."
Show of hands: "Who has taken a heap dump? … Who has opened one?" (Expect: many / few. Use it: "Then this talk is for the second group.")
-->

---
layout: center
---

<div class="hand">Who you gonna call?</div>

<v-click>

<div class="text-3xl mt-10">Nobody. The heap dump is your only witness.</div>

</v-click>

<!--
⏱ 05:15 · §2 starts (target end 11:00).
Ghostbusters beat. [click] "Nobody. The heap dump is your only witness." — the detective frame starts here, lightly.
-->

---
layout: default
title: "Memory map"
---

# Which box died?

<MemoryMap class="zoom-120" />

<!--
⏱ 05:30 · READ (≈1:15). This picture comes back all talk long: "which box are we in?"
Walk it outside-in:
- The container or OS limit: if you cross it, the kernel kills the JVM — exit code 137, no Java error, no dump.
- Inside: the JVM process. Most people only think of the blue box, the heap (-Xmx): "Java heap space", "GC overhead limit exceeded" (the slow death of a slow leak), "Requested array size exceeds VM limit".
- Next to it: metaspace for classes, a stack per thread, direct buffers for NIO, code cache, GC structures, JNI.
"Read the text after the colon: it tells you which box died."
Container rule: -Xmx must leave room for everything else. Default MaxRAMPercentage is 25% — a 2 GB pod gets a 512 MB heap; typical settings are 50–75%.
-->

---
layout: default
title: "Run D4"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it

<div class="hero" style="top: 205px">

```bash
./demo.sh direct-oom
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>1 MB direct buffers, kept in a list</li>
  <li><span class="mono">-XX:MaxDirectMemorySize=64m</span>, <span class="mono">HeapDumpOnOutOfMemoryError</span> on</li>
  <li>dies: <span class="mono">Cannot reserve … direct buffer memory</span></li>
  <li><span class="mono">ls dumps/</span>: look for the dump</li>
</ol>

<Recording src="casts/d04-direct-oom.cast" />

<!--
⏱ 06:40 · D4 live · ~20 s. → terminal: `./demo.sh direct-oom`. Then `ls dumps/ | grep direct-oom` — nothing. Next slide reveals "No dump."
FALLBACK: the ▶ recording.
-->

---
layout: default
title: "No dump"
---

# Direct buffer memory

<div class="stage">
<div class="fade-bg big">

```text
OutOfMemoryError: Cannot reserve 1048576 bytes
                  of direct buffer memory
```

</div>
<div v-click class="shout xl absolute inset-0 flex items-center justify-center">No dump.</div>
</div>

<div class="cmdline">./demo.sh direct-oom</div>

<div class="cite bottom">Direct buffer memory, with a healthy heap<span class="who">eBay SRE case study: “Triaging a Non-Heap JVM Out of Memory Issue”, 2018</span></div>


<!--
⏱ 06:45 · D4 · live · 30 s
→ terminal: `./demo.sh direct-oom` — 1 MB direct buffers kept in a list, -XX:MaxDirectMemorySize=64m, HeapDumpOnOutOfMemoryError ON.
"It dies with 'Cannot reserve … direct buffer memory'. And look in the directory —"
[click] "— no dump. HeapDumpOnOutOfMemoryError only fires for errors the VM throws; this one is thrown by Java code in java.nio.Bits, after it tried System.gc() and nine retries."
Same for "unable to create native thread" and, of course, the OOM killer.
eBay's SRE team hit exactly this with a healthy heap (2018).
"So sometimes the dump can't help. And sometimes it has nothing in it: with a big enough exponent, the parse bomb dies before the buffer exists — a 4 MB dump. Then only the stack has the answer, and hprof-analyzer leads with it: 'OutOfMemoryError Thrown Here — thread HTTP-Dispatcher, in StringBuilder.<init> ← BigDecimal.toPlainString ← ParseBomb.parse'." (casts/d02b-parse-bomb-huge.cast; signal oom-thrower, needs a CI build after the 2026-12-26 push.)
FALLBACK: public/casts/d04-direct-oom.cast
-->

---
layout: default
title: "Capture"
---

# Turn it on. Today.

<div class="code-xl mt-10">

```bash
-XX:+HeapDumpOnOutOfMemoryError
-XX:HeapDumpPath=/dumps
```

<div v-click="1" class="note">off by default!</div>

```bash
-XX:+ExitOnOutOfMemoryError
```

<div v-click="2" class="note">then restart cleanly</div>

</div>

<!--
⏱ 07:30 · CAPTURE (≈3:30 for the whole beat)
[click] "HeapDumpOnOutOfMemoryError is off by default. Every JVM in production should have it — with a path on a volume that survives the container."
[click] "And ExitOnOutOfMemoryError: after an OOM the JVM is in an undefined state. Don't limp on; exit and let Kubernetes restart you." (Since 8u92.)
-->

---
layout: default
title: "Catch it?"
---

# Can I catch it?

<div class="quote-block">“There are a number of scenarios where you may wish to catch an OutOfMemoryError and in my experience (on Windows and Solaris JVMs), only very infrequently is OutOfMemoryError the death-knell to a JVM.<br/><br/>There is only one good reason to catch an OutOfMemoryError and that is to close down gracefully, cleanly releasing resources and logging the reason for the failure best you can (if it is still possible to do so).”</div>
<div class="lbl mt-1">— Chris, <a href="https://stackoverflow.com/a/2680784">accepted answer on Stack Overflow</a></div>

<div v-click class="code-sm mt-3 ml-14 tight-code">

```java
for (Item item : batch) {
  try {
    process(item);
  } catch (OutOfMemoryError e) {
    log.error("item {} too large, skipped", item.id());
  }
}
```

</div>

<!--
⏱ 40 s · right after the flags: it's the obvious question.
"Can't I just catch it? The accepted answer on the classic Stack Overflow question —" read the quote, slowly; stress "close down gracefully".
"Why so careful? An OutOfMemoryError can hit any thread, including threads you don't own: they die, and whatever waits on them hangs. Tomcat keeps running after an OOM on a servlet thread and has been known to go catatonic." (answer 2679410)
[click] "If you do catch it, keep it to what Chris says: report it, release, skip the item — don't retry, don't limp on. This only works when one oversized allocation failed and nothing else was touched." (answer 4745520: a single multi-gigabyte array; answer 2679906: IntelliJ catches it, asks you to raise its memory, then exits.)
"For everything else: ExitOnOutOfMemoryError, on every thread."
Error Javadoc, if asked: "serious problems that a reasonable application should not try to catch".
Source (downloaded copy in ~/Downloads): https://stackoverflow.com/questions/2679330/catching-java-lang-outofmemoryerror — accepted answer by Chris: https://stackoverflow.com/a/2680784
-->

---
layout: default
title: "jcmd"
---

# Or take one, any time

<div class="hero">

```bash
jcmd $PID GC.heap_dump -gz=1 heap.hprof.gz
```

</div>

<div v-click="1" class="callout" style="left: 400px; top: 330px">compressed on the fly</div>
<Arrow v-click="1" x1="500" y1="325" x2="500" y2="262" color="#e3001b" width="3" />

<div class="cmdline">./demo.sh jcmd-dump</div>


<!--
⏱ 08:00 · D3 · live · 30 s
→ terminal: `./demo.sh jcmd-dump` (starts the shop, jcmd -l, GC.heap_dump -gz=1) — ~12 MB uncompressed, ~3.7 MB written.
"jcmd talks to the running JVM. Without -all it runs a full GC first and dumps only live objects."
[click] "-gz=1 compresses while it writes. Level 1, not 9: deflate is slow, and level 1 already gets most of the gain."
FALLBACK: public/casts/d03-jcmd-dump.cast
-->

---
layout: default
title: "Run D3"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it

<div class="hero" style="top: 205px">

```bash
./demo.sh jcmd-dump
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>starts the shop in the background</li>
  <li><span class="mono">jcmd -l</span> finds its pid</li>
  <li><span class="mono">jcmd $PID GC.heap_dump -gz=1 …</span></li>
  <li><span class="mono">dumps/jcmd-dump.hprof.gz</span>: 3.7 MB instead of 12 MB</li>
</ol>

<Recording src="casts/d03-jcmd-dump.cast" dump="jcmd-dump.hprof.gz" />

<!--
⏱ 08:10 · D3 live · ~20 s. → terminal: `./demo.sh jcmd-dump` (starts the shop, jcmd -l, GC.heap_dump -gz=1, stops the shop).
FALLBACK: the ▶ recording.
-->

---
layout: default
title: "How a dump is written"
hide: true
---

# How a heap dump is written

<div class="flex items-center justify-center gap-3 mt-14">
  <div class="dbox big red">safepoint:<br/>all threads stop</div>
  <div class="text-3xl">→</div>
  <div v-click="1" class="dbox big">(full GC)</div>
  <div v-click="1" class="text-3xl">→</div>
  <div v-click="2" class="dbox big">walk the heap,<br/>write records</div>
  <div v-click="2" class="text-3xl">→</div>
  <div v-click="3" class="dbox big">threads resume</div>
</div>

<div v-click="4" class="mt-6">
<HBarChart
  title="Stop-the-world pause of jcmd GC.heap_dump by dump threads, 528 MB live heap"
  :series="[{ name: 'pause', color: '#222222' }]"
  :rows="[ { label: '-parallel=1', values: [1.08] }, { label: '-parallel=2', values: [0.66] }, { label: '-parallel=4', values: [0.56] }, { label: '-parallel=8', values: [0.54] } ]"
  unit=" s" :max="1.2" :tickStep="0.4" :width="620" :labelW="120" :barH="20" :rowGap="10" :decimals="2"
  source="Median of 3, safepoint log, JDK 26, 12-core Mac; the merge (~0.8 s) runs after the threads resume." />
</div>

<!--
⏱ background, 40 s
"What happens when you press the button: the JVM brings every thread to a safepoint — your application stops."
[click] "Without -all, it runs a full GC first, so only live objects end up in the file."
[click] "Then it walks the whole heap and writes one record per object, plus class and thread information and the stack of every thread."
[click] "And then your threads resume."
[click] "The pause grows with the heap. Since JDK 22 the dump is written in parallel segments (JDK-8306441), default since 23. Our measurement on 528 MB live: 1.08 s pause single-threaded, 0.66 s with 2 threads, ~0.55 s with 4–8 — the merge into one file (~0.8 s) happens after your threads resume, so the total time barely changes; the pause halves."
Production tip: take dumps from an instance you've taken out of the load balancer.
-->

---
layout: default
title: "Dump size plot"
---

# Up to 2× your heap. gzip: 3–6× smaller.

<HBarChart class="mt-2"
  title="Live heap, heap dump size and gzip level 1 size for four talk demos"
  :series="[{ name: 'live heap', color: '#bdbdbd' }, { name: 'heap dump', color: '#e3001b' }, { name: 'dump, gzip -1', color: '#222222' }]"
  :rows="[
    { label: 'swiss-cheese', values: [72.1, 120.9, 23.2] },
    { label: 'memo-cache', values: [70.6, 117.9, 33.7] },
    { label: 'tiny-objects', values: [45.1, 84.6, 16.7] },
    { label: 'parse-bomb', values: [44.3, 50.9, 3.8] }
  ]"
  unit=" MB" :max="140" :tickStep="20" :barH="17" :rowGap="14" :decimals="0" :directLabels="false"
  source="Measured 2026-12-24 on the demo dumps (reachable heap from hprof-analyzer; gzip -1 of the .hprof)." />

<!--
⏱ 40 s · the evaluation behind the "up to 2×" claim.
"Blue is the live heap, orange the dump file, green the same file with gzip level 1."
"Object-heavy heaps — millions of small objects — come out at 1.7 to 1.9 times the heap: every reference becomes an 8-byte ID in the file, and every object gets a record header."
"The parse bomb is mostly one big byte array, so the file is barely bigger than the heap — and that array is mostly zeros, so it compresses 13×."
"Compressed, every dump here is smaller than the heap it came from."
Numbers: swiss-cheese 72→121 MB (1.68×) → 23 MB gz; memo 1.67×; tiny 1.88×; parse-bomb 1.15× → 3.8 MB. Also measured: boxed-numbers 1.55×, secrets 1.24×.
-->

---
layout: center
title: "Thanks, Ralf"
---

<img src="/sapmachine.svg" class="mx-auto" style="height: 13rem" />

<div class="hand mt-6" style="font-size: 3.6rem">Thank you, Ralf Schmelter</div>

<div class="statement mt-4" style="font-size: 2rem">and the SapMachine team</div>

<div class="lbl mt-8" style="font-size: 1.2rem">jcmd GC.heap_dump -gz · JDK 15 &nbsp;·&nbsp; -XX:HeapDumpGzipLevel · JDK 17</div>

<!--
⏱ 20 s · the shout-out. Say it warmly, don't rush.
"Compression is one flag — and it was built by Ralf Schmelter from our SapMachine team: jcmd -gz in JDK 15, backported to 11.0.14, and -XX:HeapDumpGzipLevel for the automatic dump in JDK 17. Every current LTS has it."
"So if you've ever shipped a compressed heap dump from production: thank Ralf. And the SapMachine team — we build SAP's OpenJDK, and we upstream things like this so every JDK gets them."
(JBS: "about factor 3 in our tests".)
-->

---
layout: default
title: "gzip levels"
---

# gzip level: 1, not 9

<div class="grid grid-cols-2 gap-4 mt-4">
<HBarChart
  title="Heap dump size by gzip level, 4 GB live heap"
  :series="[{ name: 'file size', color: '#222222' }]"
  :rows="[ { label: 'raw', values: [6.96] }, { label: '-gz=1', values: [2.10] }, { label: '-gz=3', values: [1.89] }, { label: '-gz=6', values: [1.74] }, { label: '-gz=9', values: [1.58] } ]"
  unit=" GB" :max="7.5" :tickStep="2.5" :width="430" :labelW="80" :barH="22" :rowGap="12" :decimals="1" />
<HBarChart
  title="Heap dump time by gzip level, 4 GB live heap"
  :series="[{ name: 'dump time', color: '#e3001b' }]"
  :rows="[ { label: 'raw', values: [4.7] }, { label: '-gz=1', values: [3.2] }, { label: '-gz=3', values: [4.7] }, { label: '-gz=6', values: [9.7] }, { label: '-gz=9', values: [110] } ]"
  unit=" s" :max="120" :tickStep="40" :width="430" :labelW="80" :barH="22" :rowGap="12" :decimals="1" />
</div>

<div class="text-center lbl mt-2">size (left) · time (right) · 4 GB live heap, jcmd GC.heap_dump, SapMachine 25, 128-core Linux, measured 2026-12-25</div>

<div v-click class="statement medium mt-10" style="font-size: 2.4rem">-gz=9: <span style="color:#e3001b">35× slower</span> for 25% less.</div>

<!--
⏱ 30 s · OPTIONAL (the dump-size slide already makes the point; keep this if you're on time).
"A 4 GB heap, every gzip level. Raw: 7 GB in 4.7 seconds. Level 1: 2.1 GB in 3.2 seconds — smaller AND faster."
[click] "Level 9: 1.6 GB — a quarter smaller than level 1 — but 110 seconds. 35 times slower, while your application is stopped."
Same pattern at every size we measured (256 MB … 16 GB): level 9 is 30–35× slower than level 1 for 20–27% less.
Data: docs/talk-demo/bench/gzip-bench.sh on the ThinkStation → ~/talk-bench/results.csv (time = the JVM's own "Heap dump file created … in X secs").
-->

---
layout: default
title: "gzip is faster"
---

# Compressing is faster than not compressing

<HBarChart class="mt-4"
  title="Heap dump time, raw vs -gz=1, by live heap size"
  :series="[{ name: 'raw .hprof', color: '#bdbdbd' }, { name: '-gz=1', color: '#e3001b' }]"
  :rows="[
    { label: '1 GB heap', values: [1.25, 0.96] },
    { label: '4 GB heap', values: [4.7, 3.2] },
    { label: '16 GB heap', values: [44.8, 12.5] }
  ]"
  unit=" s" :max="50" :tickStep="10" :barH="26" :rowGap="22" :decimals="1" :width="870" :directLabels="false"
  source="jcmd GC.heap_dump, SapMachine 25, 128-core Linux, 2026-12-25; 16 GB heap: 20.6 GB raw vs 6.2 GB compressed." />

<div v-click class="statement medium mt-4" style="font-size: 2.2rem">16 GB heap: <span style="color:#e3001b">3.6× faster</span>, 3.3× smaller.</div>

<!--
⏱ 30 s · OPTIONAL · our ThinkStation measurement, the strongest argument for -gz=1.
"Here's the surprise: compressing is faster than not compressing."
"At 1 GB, level 1 is already faster than the raw dump. At 16 GB, the raw dump writes 20 GB and takes 45 seconds; level 1 writes 6 GB in 12.5 seconds."
[click] "Three and a half times faster, three times smaller."
Why: the JVM compresses on several threads in parallel (it took in 1.65 GB/s at 16 GB; single-threaded `gzip -1` manages ~0.11 GB/s), so the bottleneck is the disk — and the compressed dump writes a third of the bytes.
Caveat (Q&A): synthetic heap (records, strings, small maps, random byte[]); the 16 GB run had compressed oops off (-Xmx49g), so its dump is 1.26× the heap instead of ~1.7×.
Real dumps compress better: VS Code 1.09 GB → 292 MB (3.7×), naive-bayes 1.31 GB → 300 MB (4.4×), a 34 GB production dump → 8.1 GB (4.4×), hyperalloc 11 GB → 549 MB (20×, mostly zeros).
-->

---
layout: default
title: "JFR"
---

# Can't afford a dump?

<div class="mt-6">

```bash
jcmd $PID JFR.start settings=profile
```

<div v-click="1" class="note">samples objects that stay alive</div>

```bash
jcmd $PID JFR.dump path-to-gc-roots=true \
                   filename=leak.jfr
```

<div v-click="2" class="note">…and their path to a GC root</div>

</div>

<div class="cite bottom">“Solving Memory Leaks without Heap Dumps”<span class="who">Marcus Hirt (JDK Mission Control), hirt.se</span></div>

<!--
⏱ 09:10 · 30 s
"A dump pauses the JVM and is as big as the heap. Sometimes you can't afford that in production."
[click] "JFR's profile settings record allocation samples and the Old Object Sample: a small, fixed sample of objects that stay alive."
[click] "path-to-gc-roots adds the reference chain for each of them. It's the smoke detector; the dump is the forensics." No retained sizes in JFR.
In OpenJDK since 11. CHECK before the talk: JDK-8382740 (generational ZGC: disable the event until 27 / 26.0.2 / 25.0.4).
-->

---
layout: default
title: "Actuator"
---

# Or just ask for one

<div class="hero">

```bash
curl http://shop/actuator/heapdump -o shop.hprof
```

</div>

<div v-click="1" class="callout" style="left: 250px; top: 300px">remember this endpoint.</div>
<Arrow v-click="1" x1="370" y1="295" x2="370" y2="262" color="#e3001b" width="3" />

<div v-click="2" class="absolute" style="left: 56px; right: 56px; top: 360px">

```bash
cf java heap-dump my-app
```

<div class="note">Cloud Foundry · plugin by the SapMachine team</div>

</div>

<div class="cmdline">./demo.sh heapdump-endpoint</div>


<!--
⏱ 09:45 · D5 · live · 30 s
→ terminal: `./demo.sh heapdump-endpoint` (a busy 8090 is fine: demo.sh picks the next free port and says so) — a tiny server hands out its own heap dump over HTTP, 17 MB.
"Spring Boot's Actuator has a heapdump endpoint. It's not exposed over HTTP by default — exposing it is a misconfiguration."
[click] "Remember this endpoint." (Planted for §8.)
[click] Cloud Foundry in one breath: "On Cloud Foundry, `cf java heap-dump my-app` — and since plugin 4.0.3 with --redact: it streams the download through the redactor, so the unredacted dump is never written to your disk." (Planted for §10.)
SEGUE: "We have the witness. Let's interrogate it — first with the tool most of you know."
FALLBACK: public/casts/d05-heapdump-endpoint.cast
-->

---
layout: default
title: "Run D5"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it

<div class="hero" style="top: 205px">

```bash
./demo.sh heapdump-endpoint
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>a tiny server with a heap dump endpoint (port 8090)</li>
  <li><span class="mono">curl …/heapdump -o …</span>: one GET</li>
  <li><span class="mono">dumps/heapdump-endpoint.hprof</span>: 17 MB of its memory</li>
</ol>

<Recording src="casts/d05-heapdump-endpoint.cast" dump="heapdump-endpoint.hprof" />

<!--
⏱ 09:55 · D5 live · ~20 s. → terminal: `./demo.sh heapdump-endpoint`; a busy 8090 is fine: demo.sh picks the next free port and prints it.
"No password, no auth. One GET, and you have its memory." (Planted for §8.)
FALLBACK: the ▶ recording.
-->

---
layout: center
---

<div class="statement">Let's ask the witness.</div>

<!--
⏱ 11:00 · §3 starts (target end 17:15) · switch to MAT. `./demo.sh setup` pre-indexed dumps/swiss-cheese.hprof — unless you re-ran D1, then MAT parses again (4 s).
-->

---
layout: default
title: "Open in MAT"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Open the dump in Eclipse MAT

<ol class="cue-steps big" style="top: 120px">
  <li><b>File → Open Heap Dump…</b> → <span class="mono">dumps/swiss-cheese.hprof</span></li>
  <li>Getting Started wizard: <b>Leak Suspects Report</b> → Finish</li>
  <li>Problem Suspect 1 → Details → <b>Shortest Paths To the Accumulation Point</b></li>
  <li>toolbar: <b>Dominator Tree</b>, sorted by Retained Heap</li>
  <li><b>Java Collections → Collection Fill Ratio</b>: almost all at 0%</li>
</ol>

<div class="lbl absolute" style="left: 3.5rem; bottom: 1.4rem">pre-indexed by <span class="mono">./demo.sh setup</span>: opens in seconds</div>

<Recording src="videos/d06.webm" dump="swiss-cheese.hprof" />

<!--
⏱ 11:10 · switch to MAT (/Applications/MemoryAnalyzer.app, already open, window maximised, font zoomed).
`./demo.sh setup` writes MAT's index files next to dumps/swiss-cheese.hprof, so step 1 doesn't parse. If you re-ran D1 on stage, the index is stale: MAT re-parses (a few seconds) — or rerun `./demo.sh setup` before the talk.
The next slides recap what you showed (MAT's suspect text, GC model, dominators, retained size).
FALLBACK: the ▶ recording (video d06.webm: Leak Suspects → Problem Suspect 1 → path to the accumulation point).
-->

---
layout: default
title: "D6 MAT"
---

# Eclipse MAT

<img src="/qr-mat.svg" class="qr-corner" />

<div class="lbl mt-6" style="font-size:1.2rem">Leak Suspects → Problem Suspect 1</div>

<img src="/mat-suspect-1.png" class="mt-3" style="width: 860px; border: 1px solid #ddd" />

<div v-click class="callout" style="left: 56px; top: 400px">suspect: keeps &gt;10% of the heap alive</div>

<Recording src="videos/d06.webm" dump="swiss-cheese.hprof" />

<!--
⏱ 11:15 · D6 · live in the MAT GUI · 3 min. FALLBACK: video public/videos/d06.webm (MAT's Leak Suspects HTML report: pie → Problem Suspect 1 → shortest path to the accumulation point), else this slide's screenshot.
Click path, say each step:
1. File → Open Heap Dump → dumps/swiss-cheese.hprof → Leak Suspects report.
   MAT 1.17 says "One instance of java.util.ArrayList … occupies 95%" or "The class SwissCheese … 95%" (varies by dump).
   "MAT calls anything over 10% of the heap a suspect."
2. Right-click the suspect → Path to GC Roots → exclude all phantom/weak/soft etc. references.
   Path on screen: SwissCheese.CATALOG → ArrayList → Object[] → SwissCheese$Cheese → HashMap (empty).
3. Dominator tree, sorted by retained heap: the catalog on top.
4. Java Collections → Collection Fill Ratio: almost everything at 0%. "MAT's team called this 'Memory for nothing' — in 2007."
Next slides recap the GC model and retained size on the projector after you come back from MAT.
[click] (back on this slide) the red line: "MAT calls anything that keeps more than 10% of the heap alive a suspect."
-->

---
layout: default
title: "GC model"
---

# The GC keeps everything it can reach

<div class="flex items-center justify-center gap-1 mt-10 zoom-120">
  <div class="dbox sm red">GC root</div>
  <div class="text-2xl">→</div>
  <div class="dbox sm">static CATALOG</div>
  <div class="text-2xl">→</div>
  <div class="dbox sm">ArrayList</div>
  <div class="text-2xl">→</div>
  <div class="dbox sm">Cheese ×190k</div>
  <div class="text-2xl">→</div>
  <div class="dbox sm red">empty HashMap</div>
</div>

<div v-click="1" class="mt-10 lbl" style="font-size: 1.3rem">roots: static fields · thread stacks · JNI references · monitors</div>

<div v-click="2" class="statement medium mt-12" style="font-size: 2.4rem">A leak: still reachable,<br/>never used again.</div>

<!--
⏱ 14:15 · 45 s · the GC model, on the real path you just showed in MAT.
"The garbage collector starts at the roots and keeps everything it can reach. Everything else is garbage. That's the whole rule."
[click] "Roots are static fields — like this catalog — thread stacks, JNI references, monitors." (Speaker note for Q&A: virtual thread stacks are NOT GC roots, JEP 444.)
[click] "So in Java, a leak is something you can still reach but will never use again. In C, a leak is memory you lost the pointer to. In Java it's the opposite: the GC works perfectly — your references are the problem."
-->

---
layout: default
title: "Dominators"
---

# Who dominates whom?

<div class="grid grid-cols-2 gap-6 mt-2 zoom-130">
  <div class="flex flex-col items-center"><div class="lbl mb-2">the object graph</div><DomGraph /></div>
  <div v-click="1" class="flex flex-col items-center"><div class="lbl mb-2">the dominator tree</div><DomGraph tree /></div>
</div>

<!--
⏱ background, 60 s · makes MAT's dominator tree and "retained size" readable.
"Left: a tiny object graph. D holds the 60 MB. Who keeps D alive?"
"A? No — if A goes away, D is still reachable through B. Same for B. But every path from the root to D goes through C. C dominates D."
[click] "The dominator tree draws exactly that: each object hangs under the one object that every path must pass through. C retains 60 MB — if C were gone, D would be garbage. A and B retain almost nothing."
"That's why the histogram misleads: it would tell you 'byte[] is big'. The dominator tree tells you C is the owner."
MAT's definition (Eclipse MAT help): x dominates y if "every path in the object graph from the start (or the root) node to y must go through x". Algorithm trivia for Q&A: Lengauer–Tarjan, 1979.
-->

---
layout: center
title: "Retained"
---

<div class="grid grid-cols-2 gap-24">
  <div><div class="statement medium">48 bytes</div><div class="sub">one <span class="mono">Cheese</span> itself</div></div>
  <div v-click><div class="statement medium" style="color:#e3001b">68 MB</div><div class="sub">what <span class="mono">CATALOG</span> keeps alive</div></div>
</div>

<div class="cite center">retained set: “objects which would be removed by GC when X is garbage collected”<span class="who">Eclipse MAT help</span></div>

<!--
⏱ 15:00 · 1 min
"Shallow size: the object itself. A Cheese is 48 bytes."
[click] "Retained size: everything that would be freed if this object were collected. The catalog retains 68 MB."
"That's why you sort by retained size, not by the histogram: the histogram names the type — HashMap, Object[] — the dominator tree names the owner."
Caveat if asked: retained sizes don't add up; shared objects count only for their common dominator. And a dominator path proves reachability now, not a leak — growth needs two dumps.
30-second diagnosis, say it: "What fills the heap? Who holds it? Why is it alive? Does it grow?"
"We know who holds the memory. How do we fix it? Hold that thought."
SEGUE: "Case 2 is different: one request, one thread. Let's see it in the report."
-->

---
layout: default
title: "Open the report"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Open the dump in hprof-analyzer

<div class="hero" style="top: 150px">

```bash
hprof-analyzer dumps/parse-bomb.hprof \
               dumps/parse-bomb-report.html
open dumps/parse-bomb-report.html
```

</div>

<ol class="cue-steps" style="top: 340px">
  <li><b>Memory Triage</b>: read the headline</li>
  <li><b>Threads</b> → <span class="mono">HTTP-Dispatcher</span> → its stack locals</li>
  <li>the stack: <span class="mono">toPlainString → … → Arrays.copyOfRange</span></li>
</ol>

<Recording src="videos/d08.webm" dump="parse-bomb.hprof" />

<!--
⏱ 17:10 · `./demo.sh setup` already wrote dumps/parse-bomb-report.html: on stage just `open dumps/parse-bomb-report.html` (browser tab can be pre-opened). Show the command anyway — it's the whole "how".
FALLBACK: the ▶ recording (video d08.webm).
-->

---
layout: default
title: "D8"
---

# One request, one thread

<img src="/qr-hprof-analyzer.svg" class="qr-corner" />

<div class="out mt-20" style="font-size: 2.3rem">
  <span class="tag">CRITICAL</span>Thread <span class="mono">HTTP-Dispatcher</span>: <span class="red">92%</span> of the heap<br/>
  one <span class="mono">byte[]</span> of <span class="red">48 MB</span> in <span class="mono">Arrays.copyOfRange</span>
  <div class="src">hprof-analyzer report, Memory Triage (shortened)</div>
</div>

<div class="cmdline">hprof-analyzer dumps/parse-bomb.hprof dumps/parse-bomb-report.html</div>

<Recording src="videos/d08.webm" dump="parse-bomb.hprof" />

<!--
⏱ 17:15 · §4 (target end 22:15) · D8 · live in the browser: dumps/parse-bomb-report.html (pre-built by setup). FALLBACK: video public/videos/d08.webm (~25 s: headline → Threads → HTTP-Dispatcher locals → copyOfRange), else this slide.
Read the headline aloud: "java.lang.Thread retains 47.7 MB — 92% of the heap. On thread HTTP-Dispatcher, the largest stack local is a byte[] of 47.7 MB in Arrays.copyOfRange."
Next signal (hprof-analyzer with the 2026-12-26 rules, i.e. a CI build after that push — re-run `./demo.sh setup` to fetch it): "One Array Dominates the Heap: one byte[] of 47.7 MB (50,000,001 elements) is 92.1% of the reachable heap, held by StringBuilder#value, a stack local of thread HTTP-Dispatcher in Arrays.copyOfRange — bound the input before building it." And, as a last-straw note: the OutOfMemoryError was thrown in Arrays.copyOfRange ← String.<init> ← StringBuilder.toString ← BigDecimal.toPlainString ← ParseBomb.parse.
Then: the Threads section → the stack: ParseBomb.parse → BigDecimal.toPlainString → StringBuilder.toString → Arrays.copyOfRange.
"Humongous: anything at least half a G1 region goes straight into old-gen regions; on a 64 MB heap regions are 1 MB, so this array spans 48 of them."
Fix: cap the number length or exponent before parsing — Jackson's StreamReadConstraints does exactly that.
-->

---
layout: center
---

<div class="hand">“Now we can analyze our<br/>512 GB files with ease.”</div>
<div class="text-xl mt-6 opacity-70">– a customer</div>

<!--
⏱ 19:30 · 30 s · why hprof-analyzer exists: report-first, fast, works in CI, a report you can share instead of the dump, and dumps that don't fit on a laptop.
-->

---
layout: default
title: "Toolbox"
---

# Two tools. Which one when?

<div class="grid grid-cols-2 gap-10 mt-10">
  <div class="tool-card"><img src="/qr-mat.svg" class="w-24" /><div><div class="guide-h">Eclipse MAT</div><div class="lbl">deep dive · OQL</div></div></div>
  <div class="tool-card"><img src="/qr-hprof-analyzer.svg" class="w-24" /><div><div class="guide-h">hprof-analyzer</div><div class="lbl">report · CI · huge dumps</div></div></div>
</div>

<div v-click class="mt-10 lbl" style="font-size:1.3rem">and together: hprof-analyzer writes MAT's index files</div>

<!--
⏱ 20:30 · 30 s · fair, not bashing — MAT just did the first analysis.
"They work together: hprof-analyzer can write MAT's index files, so MAT opens a big dump without its own expensive first parse."
Small print: VisualVM (quick look, no leak suspects), Jifa, JProfiler (has an MCP server), YourKit, HeapHero/GCeasy (SaaS — uploading the dump means uploading your data; hold that thought).
SEGUE: "Two cases, two tools. Now: the usual suspects."
-->

---
layout: center
---

<div class="statement">The usual suspects</div>

<div class="absolute bottom-8 right-14 text-center"><img src="/qr-victor-java-memory.svg" class="w-28 mx-auto" /><div class="lbl mt-1">Victor Rentea · java-memory</div></div>

<!--
⏱ 22:15 · §6 (target end 33:00) · CHECKPOINT: late? drop #5 and the Waste details.
Credit, say it: "Most of what follows I learned from people who did this before me — Victor Rentea collected these patterns from over 150 companies. His repo has 24 more with heap dumps, and a bounty if you find a new one." (QR.)
Game for the room: "I show you code; you tell me which box of the memory map and what you'd look for."
-->

---
layout: default
title: "#1 memo code"
---


# It never forgets

<div class="code-xl mt-6">

```java
@Cacheable("quotes")
```

<div v-click="1" class="note">default cache: a map, no limit</div>

```java
Quote quote(String sku, long requestId) { … }
```

<div v-click="2" class="note">request id in the key: every call adds one</div>

</div>

<div class="lbl absolute" style="left: 3.5rem; bottom: 3.2rem">the demo, without Spring: <span class="mono">memo.computeIfAbsent(new QuoteKey(sku, requestId), …)</span></div>

<div class="cite bottom">“…not really recommended for production usage”<span class="who">Spring Boot docs, on the default cache provider</span></div>

<div class="cmdline">./demo.sh memo-cache</div>


<!--
⏱ 23:00 · D10 · live · 75 s
"Which box? … The heap. What grows?"
[click] "@Cacheable without a cache library: Spring uses a plain ConcurrentHashMap — Spring's own docs say: not for production. No size limit, no eviction."
[click] "And the key contains the request id. Every call is a miss. Every call adds an entry. Forever."
→ terminal: `./demo.sh memo-cache` → OOM after ~800,000 requests.
Report signal: map-entry-dominance — "797,000 map-entry objects are 32.6% of all live objects".
Fix: a real cache with a bound and an expiry (Caffeine maximumSize + expireAfterWrite), and a key without the request id.
Real world: Apicurio Registry #9733 (2026), auth caches keyed by a credential hash grew forever.
FALLBACK: public/casts/d10-memo-cache.cast · screenshot public/report-memo-cache.png
-->

---
layout: default
title: "Run D10"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it, then open the report

<div class="hero sm" style="top: 150px">

```bash
./demo.sh memo-cache
hprof-analyzer dumps/memo-cache.hprof memo.html
open memo.html
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>OOM after about 800,000 requests</li>
  <li>Memory Triage: <b>map entries</b> are a third of all objects</li>
  <li>the holder: the cache map, the key: the request id</li>
</ol>

<Recording src="casts/d10-memo-cache.cast" dump="memo-cache.hprof" />

<!--
⏱ 23:30 · D10 live · ~40 s. → terminal: `./demo.sh memo-cache` → OOM after ~800,000 requests, dump in dumps/memo-cache.hprof.
Report: setup warmed the cache, so the HTML report takes seconds. Signal: map-entry-dominance — "797,000 map-entry objects are 32.6% of all live objects".
FALLBACK: the ▶ recording, or public/report-memo-cache.png.
-->

---
layout: default
title: "#4 ThreadLocal code"
---


# One missing line

<div class="code-lg">

```java
static final ThreadLocal<List<AuditEntry>> AUDIT =
    ThreadLocal.withInitial(ArrayList::new);
```

<div v-click="1" class="note">one list per thread</div>

```java
AUDIT.get().add(new AuditEntry(user, "GET /orders", …));
```

<div v-click="2" class="note">every request appends</div>

```java
executor.submit(() -> handleRequest(n));
// finally { AUDIT.remove(); }   ← missing
```

<div v-click="3" class="note">pool threads never die</div>

</div>

<div class="cmdline">./demo.sh start threadlocal-pool</div>

<!--
⏱ 24:15 · code walk 45 s, then D11
[click] "A ThreadLocal: every thread gets its own audit list. Convenient — any method can append to it."
[click] "Every request adds an entry, with a 2 KB payload."
[click] "And the requests run on a thread pool. Pool threads never die, so the list is never dropped. One remove() in a finally block is missing."
"Which box? The heap. What would you look for? Not one big object — eight threads, each holding a bit."
-->

---
layout: default
title: "#4 why"
---

# Why it stays alive

<div class="flex items-center justify-center gap-4 mt-28">
  <div class="dbox big">pool-1-thread-3</div>
  <div class="text-3xl">→</div>
  <div class="dbox">ThreadLocalMap</div>
  <div class="text-3xl">→</div>
  <div class="flex flex-col gap-2">
    <div class="dbox grey dashed">key: ThreadLocal <span class="lbl">(weak)</span></div>
    <div v-click="1" class="dbox red">value: List&lt;AuditEntry&gt; <span class="lbl red">(strong)</span></div>
  </div>
</div>

<div v-click="2" class="mt-14 lbl" style="font-size: 1.4rem">×8 worker threads · Tomcat's default is <span class="red">200</span></div>

<div class="cite bottom">“developers often forget to call remove, so per-thread data is often retained for longer than necessary”<span class="who">JEP 506, Scoped Values (final in JDK 25)</span></div>


<!--
⏱ 25:00 · 30 s, then the live demo
"Every thread has a ThreadLocalMap. The key — the ThreadLocal — is a weak reference."
[click] "But the value is strong. As long as the thread lives, the list lives. And pool threads live forever."
[click] "Here eight threads. Tomcat's default is 200 — 200 copies." JEP 506 (Scoped Values, final in 25): "developers often forget to call remove".
→ LIVE D11: `./demo.sh start threadlocal-pool` then `./demo.sh generate-load --status` (a busy 8090 is fine: demo.sh picks the next free port and says so).
Narrate the meter: "1,500 requests a second. Watch old-gen: young GCs clean up each request's garbage, but old-gen only climbs — that's the leak." OOM after ~19 s, dump 71 MB.
Then `./demo.sh start threadlocal-pool-fixed` + generate-load: old-gen flat at 12 MB. "One line."
Report signal: thread-local-pool-accumulation — "8 threads each pin a thread-local footprint, 60 MB, 95% of the heap".
FALLBACK: casts/d11a-threadlocal-pool.cast, d11b-threadlocal-pool-fixed.cast
-->

---
layout: default
title: "Run D11"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it under load

<div class="hero" style="top: 170px">

```bash
./demo.sh start threadlocal-pool
./demo.sh generate-load --status
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>1,500 requests a second, a live heap meter</li>
  <li>old-gen only climbs: OOM after ~19 s, dump written</li>
  <li>then: <span class="mono">./demo.sh start threadlocal-pool-fixed</span> + the same load: flat</li>
</ol>

<Recording src="casts/d11a-threadlocal-pool.cast, casts/d11b-threadlocal-pool-fixed.cast" dump="threadlocal-pool-load.hprof" />

<!--
⏱ 25:15 · D11 live · ~60 s. A busy 8090 is fine: demo.sh picks the next free port and prints it.
Narrate the meter: "Young GCs clean up each request; old-gen only climbs — that's the leak." OOM after ~19 s, dump 71 MB.
Then `./demo.sh start threadlocal-pool-fixed` + `./demo.sh generate-load --status`: old-gen flat at 12 MB. `./demo.sh stop` afterwards.
Report signal: thread-local-pool-accumulation — "8 threads each pin a thread-local footprint, 60 MB, 95% of the heap".
FALLBACK: the ▶ recordings (leaky, fixed).
-->

---
layout: default
title: "Generations"
---

# Most objects die young

<div class="flex items-center justify-center gap-3 mt-10 zoom-140">
  <div class="flex flex-col items-center gap-1"><div class="dbox big">Eden</div><div class="lbl">new objects</div></div>
  <div class="text-3xl">→</div>
  <div class="flex flex-col items-center gap-1"><div class="dbox big">Survivor</div><div class="lbl">survived a young GC</div></div>
  <div class="text-3xl">→</div>
  <div class="flex flex-col items-center gap-1"><div class="dbox big">Old</div><div class="lbl">survived many</div></div>
</div>

<div v-click="1" class="mt-10 lbl" style="font-size:1.3rem">young GC: frequent, cheap, only looks at the young part</div>
<div v-click="2" class="mt-3 lbl red" style="font-size:1.3rem">a leak: objects that reach Old — and never leave</div>

<!--
⏱ background, 40 s · OPTIONAL (cut first if behind the 22:15 checkpoint; the old-gen plot carries the point alone) — say it while you start D11.
"The JVM bets on one thing: most objects die young. A request's temporary objects live for milliseconds."
"New objects go to Eden. Whatever survives a young collection moves to a survivor space, and after surviving a few, to the old generation."
[click] "Young collections are frequent and cheap: they only look at the young part, and almost everything there is already dead."
[click] "A leak is the opposite: objects that make it to old and never leave. Old fills up, full collections get longer and more frequent — 'GC overhead limit exceeded' — and finally 'Java heap space'. That's why a small leak per request can take hours or days to kill a production JVM."
Next slide: the real meter from this demo.
-->

---
layout: default
title: "Old-gen plot"
---

# Old-gen that only climbs is your leak

<LineChart class="mt-2"
  title="Old generation over time under 1,500 requests per second, leaky vs fixed ThreadLocal pool"
  :series="[
    { name: 'missing remove()', color: '#e3001b', endLabel: 'missing remove() → OOM', points: [[1,9],[2,9],[3,9],[4,9],[5,19],[6,22],[7,26],[8,29],[9,32],[10,36],[11,39],[12,43],[13,46],[14,49],[15,52],[16,56],[17,58],[18,58]] },
    { name: 'with remove()', color: '#222222', endLabel: 'with remove(): flat', points: [[1,12],[2,12],[3,12],[4,12],[5,12],[6,12],[7,12],[8,12],[9,12],[10,12],[11,12],[12,12],[13,12],[14,12],[15,12],[16,12],[17,12],[18,12],[19,12],[20,12],[21,12],[22,12],[23,12],[24,12],[25,12],[26,12],[27,12],[28,12],[29,12]] }
  ]"
  :yMax="72" :yStep="16" :xMax="30" :xStep="5" yLabel="old gen (MB)" yUnit="MB" xUnit="s"
  :refLine="{ y: 64, label: '-Xmx64m' }" :width="870" :height="400" :padR="150"
  source="Measured on the stage Mac (JDK 26) with ./demo.sh generate-load --status; one sample per second." />

<!--
⏱ after D11 (or instead of it, if the live demo fails) · 45 s
"This is the meter from the demo you just saw, one sample per second."
"Orange: the leaky pool. Old-gen climbs about 3 MB a second, from 9 to 58 MB, until the 64 MB limit — OOM after 18 seconds."
"Blue: the same load with one remove() in a finally block. Old-gen flat at 12 MB for 29 seconds. The total heap goes up and down — young GCs doing their job — but nothing reaches old-gen."
"This is the one plot to remember: a healthy JVM's old-gen goes up and comes back down after a full GC. A leaking one only goes up."
Data: parsed from public/casts/d11a-threadlocal-pool.cast and d11b-threadlocal-pool-fixed.cast.
-->

---
layout: default
title: "#5 subList code"
---


# "Just keep the last 10"

<div class="code-lg">

```java {all|2|4|all}
void add(Event e) {
  window.add(e);
  if (window.size() > 10)
    window = window.subList(window.size() - 10, window.size());
}
```

</div>

<div v-click="2" class="callout" style="left: 200px; top: 330px">a view: keeps the whole old list</div>
<Arrow v-click="2" x1="300" y1="325" x2="330" y2="245" color="#e3001b" width="3" />

<!--
⏱ 26:15 · 45 s · cut first if late.
"A sliding window: keep the last ten events."
[click] "Add the new one."
[click] "And narrow the list with subList. Looks cheap — nothing is copied." "Which box? What grows?"
-->

---
layout: default
title: "#5 why"
---

# A view of a view of a view

<div class="flex flex-col items-center gap-3 mt-4 zoom-120">
  <div class="dbox">window = SubList (last 10)</div>
  <div class="text-2xl">↓ parent</div>
  <div v-click="1" class="dbox">SubList</div>
  <div v-click="1" class="text-2xl">↓ parent</div>
  <div v-click="1" class="dbox">SubList … ×56,000</div>
  <div v-click="2" class="text-2xl">↓ root</div>
  <div v-click="2" class="dbox big red">ArrayList with every event ever added</div>
</div>

<!--
⏱ 26:45 · 30 s
"The window looks like ten elements."
[click] "But each subList is a view of the previous view."
[click] "And at the bottom is the original list, with every event ever added. Nothing can be collected." Report signal: sublist-backing-leak, 56,635 live SubLists.
Fix: copy — new ArrayList<>(list.subList(…)) — or use an ArrayDeque. The JDK made exactly this trade for String.substring in 7u6.
-->

---
layout: default
title: "Outside the heap"
---

# Outside the heap

<MemoryMap highlight="metaspace" class="zoom-120" />

<!--
⏱ 27:15 · act 2 · "The memory map again — another box."
-->

---
layout: default
title: "#8 classloaders"
---


# One loader per tenant

<div class="code-lg">

```java
Class<?> plugin = new TenantClassLoader(bytes)
                      .loadClass(Plugin.class.getName());
```

<div v-click="1" class="note">per tenant: a copy of every class</div>

```java
PLUGINS.put(tenant, plugin.getConstructor(String.class).newInstance(tenant));
```

<div v-click="2" class="note">a static map: never unloads</div>

</div>

<!--
⏱ 27:45 · 60 s
[click] "A plugin system: every tenant gets its own class loader, so every tenant gets its own copy of every class — in metaspace."
[click] "And a static map holds the plugin instance. The instance points to its class, the class to its loader, the loader to all its classes. Nothing can be unloaded."
"Which box? Metaspace. Error: 'OutOfMemoryError: Metaspace'." Report signal: classloader-explosion — 5,053 live class loaders, "typical apps use tens".
Real world: one long-lived reference does it — a ThreadLocal on a container thread, a JDBC driver in DriverManager. Tomcat ships JreMemoryLeakPreventionListener for exactly this; Metaspace climbs a step per redeploy. GROOVY-7683: restarts every 3–4 days.
Fix: don't keep loaders reachable; cap -XX:MaxMetaspaceSize so it fails cleanly.
-->

---
layout: default
title: "#9 direct code"
---


# A tiny object, a big buffer

<div class="code-lg">

```java
PENDING_UPLOADS.add(ByteBuffer.allocateDirect(1024 * 1024));
```

</div>

<div class="flex items-end justify-center gap-10 mt-8">
  <div class="flex flex-col items-center gap-2"><div class="dbox">DirectByteBuffer</div><div class="lbl">on the heap · ~64 bytes</div></div>
  <div class="text-4xl pb-10">→</div>
  <div v-click class="flex flex-col items-center gap-2">
    <div class="dbox red" style="width: 330px; height: 170px; display: flex; align-items: center; justify-content: center; font-size: 1.6rem">1 MB native memory</div>
    <div class="lbl red" style="font-size: 1.3rem">invisible in the dump</div>
  </div>
</div>

<div class="cmdline">./demo.sh direct-buffers</div>


<!--
⏱ 29:00 · D12 · live · 60 s
"Remember the dump-less OOM from the beginning? Here's how it looks from the heap side."
"A DirectByteBuffer on the heap is tiny —"
[click] "— but it owns a megabyte of native memory. The native memory is only freed when the tiny object is collected."
→ terminal: `./demo.sh direct-buffers` (it dumps itself before the limit). Report signal: off-heap — "128 MB of app-attributable native memory is held by live DirectByteBuffers" (it subtracts the JDK's own boot image buffer).
Fix: pool and release buffers, watch NMT (-XX:NativeMemoryTracking=summary), or FFM Arena for deterministic release.
FALLBACK: casts/d12-direct-buffers.cast
-->

---
layout: default
title: "Run D12"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run it, then open the report

<div class="hero sm" style="top: 150px">

```bash
./demo.sh direct-buffers
hprof-analyzer dumps/direct-buffers.hprof direct.html
open direct.html
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>it dumps itself before the 128 MB limit</li>
  <li>the heap looks harmless: tiny objects</li>
  <li>Memory Triage: <b>128 MB native memory</b> held by DirectByteBuffers</li>
</ol>

<Recording src="casts/d12-direct-buffers.cast" dump="direct-buffers.hprof" />

<!--
⏱ 29:40 · D12 live · ~40 s. Report signal: off-heap — "128 MB of app-attributable native memory is held by live DirectByteBuffers" (it subtracts the JDK's own boot image buffer).
FALLBACK: the ▶ recording, or public/report-direct-buffers.png.
-->

---
layout: center
---

<div class="statement medium">Nothing leaks.<br/>You still pay.</div>

<div class="cite center">Java objects “can easily consume a factor of 2-5x more space than the ‘raw’ data”<span class="who">Apache Spark tuning guide</span></div>

<!--
⏱ 30:00 · act 3, waste. Callback: "Remember the RAM prices? This is where they hurt."
-->

---
layout: default
title: "#10 boxed code"
---

# Every number, an object

<div class="code-md">

```java {all|1-2|5-6|all}
List<Long>   timestamps = new ArrayList<>();
List<Double> values     = new ArrayList<>();

void add(long t, double v) {
  timestamps.add(t);   // new Long(t)
  values.add(v);       // new Double(v)
}
```

</div>

<div v-click="2" class="callout" style="left: 545px; top: 236px">← an object per number</div>

<div class="cite bottom">“more than 20% of live data can be taken by object headers alone”<span class="who">JEP 450, Compact Object Headers</span></div>

<div class="cmdline">./demo.sh boxed-numbers</div>

<!--
⏱ 30:20 · D13 · live · 60 s
"A metrics store: a time series of timestamps and values."
[click] "As lists of Long and Double."
[click] "Every add boxes the primitive: a new object per number."
-->

---
layout: default
title: "Run D13"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run both, then open the reports

<div class="hero sm" style="top: 150px">

```bash
./demo.sh boxed-numbers
./demo.sh tiny-objects
hprof-analyzer dumps/boxed-numbers.hprof boxed.html
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>boxed-numbers: <b>78.5%</b> of the heap is <span class="mono">Long</span> and <span class="mono">Double</span> boxes</li>
  <li>tiny-objects: <b>57.6%</b> is object headers</li>
  <li>same report for <span class="mono">dumps/tiny-objects.hprof</span>, then <span class="mono">open</span> both</li>
</ol>

<Recording src="casts/d13a-boxed-numbers.cast, casts/d13b-tiny-objects.cast" dump="boxed-numbers.hprof, tiny-objects.hprof" />

<!--
⏱ 30:50 · D13 live · ~60 s. Signals: boxed-primitive-bloat (2,001,169 boxes, 78.5%), fixed-per-object-overhead (57.6%, computed with 12-byte headers).
FALLBACK: the ▶ recordings, or public/report-boxed-numbers.png / report-tiny-objects.png.
-->

---
layout: default
title: "#10 why"
---

# 8 bytes of data, 24 bytes of memory

<div class="bytes mt-10">
  <div class="brow"><span class="bname">List&lt;Long&gt;</span>
    <span class="seg ref" style="width: 72px">ref</span><span class="arrow">→</span>
    <span class="seg hdr" style="width: 216px">header 12</span><span class="seg val" style="width: 144px">value 8</span><span class="seg pad" style="width: 72px">pad 4</span>
    <span class="btot red">24 B</span></div>
  <div v-click="1" class="brow"><span class="bname">long[]</span>
    <span class="seg val" style="width: 144px">value 8</span>
    <span class="btot">8 B</span></div>
</div>

<div v-click="2" class="grid grid-cols-3 gap-8 mt-14">
  <div><div class="num red">78.5%</div><div class="lbl">of the heap: boxes</div></div>
  <div><div class="num red">57.6%</div><div class="lbl">object headers</div></div>
  <div><div class="num red">13.5%</div><div class="lbl">duplicate Strings</div></div>
</div>


<!--
⏱ 31:15 · 75 s · #10, #11 and #12 together.
"A Long in a list: a 4-byte reference to a 24-byte object — 12 bytes of header, 8 of value, padding."
[click] "In a long[] it's 8 bytes, inline. Three to four times less." Spark's tuning guide: Java objects "can easily consume a factor of 2-5x more space than the 'raw' data".
[click] Report numbers: boxed-numbers dump: 2,001,169 boxes, 78.5% of the heap (boxed-primitive-bloat).
"#11, tiny objects — two million Pixel records: the report says headers are 57.6% of the heap (fixed-per-object-overhead, computed with 12-byte headers). Compact headers wouldn't even help here: see the next slide."
"#12, duplicate strings: 300,000 orders, each with its own copy of 'SHIPPED'. JEP 192 measured ~13.5% of an average heap as duplicate Strings."
"And the Swiss cheese? The report calls it the Empty-Collection Cemetery."
FALLBACK: casts/d13a-boxed-numbers.cast, d13b-tiny-objects.cast
SEGUE: "We've seen all the suspects. But case 1 is still open: the Swiss cheese isn't fixed yet."
-->

---
layout: default
title: "Compact headers plot"
---

# Compact object headers: who wins?

<HBarChart class="mt-2"
  title="Live bytes with classic 12-byte and compact 8-byte object headers, JDK 26"
  :series="[{ name: 'classic headers (12 B)', color: '#bdbdbd' }, { name: 'compact headers (8 B)', color: '#222222' }]"
  :rows="[
    { label: '1M boxed Long + Double', values: [60.1, 44.6] },
    { label: '250k cheeses, eager', values: [89.4, 81.5] },
    { label: '1M Pixel(byte,byte,byte)', values: [24.2, 24.5] },
    { label: 'long[] + double[]', values: [20.1, 20.4] }
  ]"
  unit=" MB" :max="100" :tickStep="20" :barH="22" :rowGap="18" :decimals="1" :directLabels="false" :width="860" :labelW="250"
  source="Measured 2026-12-24, SapMachine 26, -XX:±UseCompactObjectHeaders; live bytes from the JVM's class histogram." />

<!--
⏱ act 3 · 60 s · OPTIONAL (cut if behind the 33:00 checkpoint; keep one sentence: "compact headers help boxed numbers by a quarter, but don't fix the design") · our own evaluation (target/review/eval/Eval.java).
"JDK 25 made compact object headers a product feature — 8 instead of 12 bytes per object — and JDK 27 turns them on by default. SapMachine 26 already has them on."
"Boxed numbers: minus 26% — a Long goes from 24 to 16 bytes."
"The eager cheese catalog: minus 9%."
"But look at the Pixel: three bytes of data. 12 + 3 and 8 + 3 both round up to 16, because objects are 8-byte aligned. No gain at all."
"And primitive arrays don't care: one header for a million values."
"So compact headers help, but they don't fix the design. long[] still beats List<Long> by 2 to 3×."
Caveat for the report numbers: HPROF doesn't record whether compact headers were on; hprof-analyzer (and MAT) assume 12-byte headers, so header-overhead figures are overstated on JVMs with compact headers.
-->

---
layout: center
---

<div class="statement">Case 1 is still open.</div>

<!--
⏱ 33:00 · §7 (target end 38:30) · CHECKPOINT: late? one sentence for "can't help", skip D7.
"Let's get help." Where AI is good: driving the boring loop (load, triage, suspects, path to root), writing OQL from a question, and above all connecting heap evidence to the source code — the heap shows what, the code shows why.
-->

---
layout: default
title: "Start D14"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Ask the assistant

<div class="hero" style="top: 170px">

```bash
claude mcp add hprof -- hprof-analyzer mcp
claude
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>once, before the talk: register the MCP server</li>
  <li>start <span class="mono">claude</span> in <span class="mono">docs/talk-demo</span></li>
  <li>type: <i>Why does the catalog use so much memory? Fix it.</i></li>
  <li>let it run: load_dump → dominator path → edit the code</li>
</ol>

<!--
⏱ 33:25 · D14 live · start Claude Code in docs/talk-demo. Register the MCP server BEFORE the talk (use the setup build: `claude mcp add hprof -- $PWD/.analyzer/current/hprof-analyzer mcp`) and check `claude mcp list` shows it connected.
If it stalls: say so, and switch to the D7 run on the next slides (the fix itself).
-->

---
layout: default
title: "D14"
---

# Ask the assistant

<div class="code-md mt-8">

```text {all|3|4|5|all}
> Why does the catalog use so much memory? Fix it.

  load_dump(swiss-cheese.hprof)   → 74.9% empty collections
  get_dominator_path(…)           → SwissCheese.CATALOG → Cheese
  edit SwissCheese.java           → lazy fields, Map.of(DE, name)
```

</div>


<!--
⏱ 33:30 · D14 · live with recorded fallback · 2 min · Claude Code with the hprof MCP server (it runs .analyzer/current from setup).
Type the prompt. While it works, narrate the tool calls:
[click] "It loads the dump through the MCP server — the model never sees the dump, only a compact verdict: 74.9% of the collections are empty."
[click] "It asks for the path to the root: the catalog holds the cheeses."
[click] "And it opens the code and makes the fields lazy — Map.of for the one name."
[click] Then D7: `./demo.sh swiss-cheese-fixed` → all 300,000 cheeses in ~44 MB. FALLBACK: casts/d07-swiss-cheese-fixed.cast
Point at one tool-log line where a customer email came back from a query result: "That crossed the boundary." (Plants §8.)
Fairness: "MAT found the owner. With the code open you'd have found this fix too. The agent connects the two in one step."
-->

---
layout: default
title: "Run D7"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Run the fix

<div class="hero" style="top: 205px">

```bash
./demo.sh swiss-cheese-fixed
```

</div>

<ol class="cue-steps" style="top: 330px">
  <li>the same 300,000 cheeses, lazy collections</li>
  <li><span class="mono">Map.of(DE, name)</span> for the one name</li>
  <li>all of them fit: <b>~44 MB</b> of the 64 MB heap</li>
</ol>

<Recording src="casts/d07-swiss-cheese-fixed.cast" dump="swiss-cheese-fixed.hprof" />

<!--
⏱ 35:30 · D7 live · ~15 s. → terminal: `./demo.sh swiss-cheese-fixed` → "300'000 cheeses loaded, heap used 44 MB" (heap used includes garbage; the plot's 39 MB is live data only).
FALLBACK: the ▶ recording.
-->

---
layout: default
title: "Fix plot"
---

# Case 1, closed

<HBarChart class="mt-10"
  title="Live heap of 250,000 cheeses: eager collections vs lazy fields with Map.of"
  :series="[{ name: 'live heap', color: '#222222' }]"
  :rows="[ { label: 'eager collections', values: [89.4], color: '#e3001b' }, { label: 'lazy fields + Map.of()', values: [33.2] } ]"
  unit=" MB" :max="100" :tickStep="20" :barH="52" :rowGap="34" :decimals="0" :width="870"
  source="250,000 cheeses, JDK 26, classic headers; live bytes from the JVM's class histogram." />

<div v-click class="statement medium mt-6" style="font-size: 2.4rem">2.7× less memory. Same data.</div>

<!--
⏱ after D7 · 30 s · the payoff of hook 1.
"Same 250,000 cheeses, same names. Eager collections: 89 MB. Lazy fields and Map.of for the one name: 33 MB."
[click] "2.7 times less memory, same data. And in the demo: the whole catalog now fits in the 64 MB heap — about 44 MB."
-->

---
layout: center
---

<div class="statement medium">It can't read a heap dump.</div>

<div class="cite center">“models do not use their context uniformly”<span class="who">Chroma, “Context Rot”, 18 LLMs, 2025</span></div>

<!--
⏱ 36:00 · 1 min
"1 GB of dump as hex is about 500 million tokens — 500 times a big context window. And models don't use long context evenly: Chroma measured 18 models in 2025 — 'models do not use their context uniformly'."
Other limits: hallucinated causality ("anything called *Cache must be the leak"), transient dominators (a Thread at dump time, while the real root is a static field), and "leak or just a big heap?" needs traffic and two dumps.
-->

---
layout: center
---

<div class="statement medium">Deterministic analysis first.<br/>AI interprets.</div>

<!--
⏱ 37:00 · 1 min
"So we help the AI: the tool does the graph work — dominators, retained sizes, root paths — and hands the model a small verdict. Fewer tokens, numbers from tools instead of the model, and the dump never enters the model."
SEGUE (pivot, pause before it): "But wait. What did we just send to the AI?"
-->

---
layout: center
---

<div class="statement medium">Where did you<br/>upload that dump?</div>

<div class="cite center">you grant “a worldwide, transferable and sub-licensable right to use, copy, modify, distribute, publish, and process … your User Content”<span class="who">terms of service of an online heap-dump analyzer, 2026</span></div>

<!--
⏱ 38:30 · §8 (target end 42:00)
-->

---
layout: default
title: "D15 code"
---

# What the dump knows

<div class="code-lg">

```java
SESSIONS.put(token, new Session(customer));
```

<div v-click="1" class="note">names, e-mails, IBANs, cards</div>

```java
static final String STRIPE_KEY = "sk_test_4eC39H…";
```

<div v-click="2" class="note">a hard-coded secret</div>

```java
String dbPassword = System.getProperty("db.password");
```

<div v-click="3" class="note">config and env vars, too</div>

```java
ORDER_ROWS.add(row);   // cached result set
```

<div v-click="4" class="note">database rows</div>

</div>

<div class="cmdline">./demo.sh secrets</div>

<!--
⏱ 38:45 · D15 code · 40 s
"Here's a shop that does what real services do."
[click] "Sessions with customers: names, e-mails, IBANs, card numbers."
[click] "A Stripe key as a constant."
[click] "The database password from a system property; AWS keys from environment variables."
[click] "And a cached query result: 30,000 order rows — customer name, e-mail, IBAN, card number. Database contents, sitting in the heap."
"Credentials, personal data, database contents. Nobody wrote 'put the password into the heap'. Env vars, config and caches do it by default."
PREPARED: dumps/secrets.hprof (67 MB, 30,000 customers) already exists from `./demo.sh setup` — don't regenerate on stage.
-->

---
layout: default
title: "D15 mock upload"
---

<div class="cue-tag">▶ demo</div>

# Free. No signup. 60 seconds.

<img src="/mock-upload.png" class="shot absolute" style="height: 375px; left: 56px; top: 96px" />

<div v-click class="callout" style="left: 700px; top: 200px; font-size: 1.6rem">“encrypted in transit<br/>and deleted<br/>after analysis”</div>

<div class="cmdline">./demo.sh mock  →  drop docs/talk-demo/dumps/secrets.hprof</div>

<Recording src="videos/d15.webm" dump="secrets.hprof" />

<!--
⏱ 39:25 · D15 · live · 60 s · the mock "online analyzer" HeapAnalyzer.io (docs/mock-hprof-upload, fake SaaS).
BEFORE THE TALK: `./demo.sh mock` in a second terminal (serves docs/ on 127.0.0.1:8765, opens the page; works offline). Online copy: https://parttimenerd.github.io/hprof-analyzer/mock-hprof-upload/ (redeploy first: the local copy has the column-overlap fix).
"Your service just died. Here's a site that promises the answer in sixty seconds. Free, no signup."
Drag docs/talk-demo/dumps/secrets.hprof (67.2 MB) into the box → "Analyze heap dump" → the fake progress bar.
[click] "And it's encrypted in transit and deleted after analysis. What could go wrong?"
FALLBACK: video public/videos/d15.webm, else the next slide's screenshot.
-->

---
layout: default
title: "D15 reveal"
---

<img src="/mock-reveal.png" class="shot absolute" style="height: 500px; left: 50%; top: 26px; transform: translateX(-50%)" />

<!--
⏱ 40:25 · 30 s · let it land, say nothing for two seconds.
"Thirty thousand secrets. Bearer tokens, the database URL with its password, the Stripe key, the AWS key pair."
"This page did it in your browser — it never uploaded anything. A real site would have had all of it."
Numbers: the mock counts credentials only (30,006 in 5 categories); hprof-analyzer's detect-secrets also counts personal data: 120,011 (next slides).
-->

---
layout: center
---

<div class="statement medium">2.3% of exposed Actuators<br/>hand out <span style="color:#e3001b; font-weight:900">heap dumps</span>.</div>

<div class="cite center"><span class="who">Wiz, Dec 2024: ~92,000 Actuator endpoints on Shodan; 2.3% of exposed instances serve /heapdump without auth</span></div>

<!--
⏱ 40:15 · 1 min · callback to the endpoint you asked them to remember.
Wiz, 2024: of exposed Spring Boot Actuators, 2.3% serve /heapdump without auth. TeleMessage, May 2025: one GET, a 150 MB dump with plaintext passwords. SANS, July 2026: scanners now try admin:admin on /heapdump.
And the "online analyzers": HeapHero's terms (quoted, unnamed, on the "Where did you upload" slide) grant them a "worldwide, transferable and sub-licensable right to use … your User Content". A leaked dump with personal data is a GDPR breach: 72 hours to notify.
SEGUE: "And this isn't hypothetical."
-->

---
layout: center
title: "Volkswagen"
---

<div class="hand" style="font-size: 2.35rem; line-height: 1.3">“…he was able to retrieve the heap dump from<br/>the VW internal environment because it was<br/>not password protected. […] Within that heap dump<br/>were listed, in plain text, various active <span style="color:#e3001b">AWS credentials</span>.”</div>

<div class="lbl mt-6 text-center" style="font-size: 1.1rem">Evan Schuman, CSO Online, 2 January 2025<br/>“Volkswagen massive data leak caused by a failure to secure AWS credentials”</div>

<div v-click class="statement mt-10" style="font-size: 2.2rem"><span style="color:#e3001b">9.5 TB</span> of location data · <span style="color:#e3001b">15 million+</span> cars</div>

<!--
⏱ 30 s · the real-world proof for the Actuator slide.
"Volkswagen's software subsidiary Cariad. An exposed Spring Boot Actuator heap dump endpoint. And in that dump —" read the quote.
[click] "Those keys opened an AWS bucket: 9.5 terabytes of event data with location coordinates, from more than 15 million enrolled vehicles."
Verbatim from the article (paragraphs 7–8): "Using the tools, Flüpke said that he was able to retrieve the heap dump from the VW internal environment because it was not password protected. A heap dump lists various objects within a Java Virtual Machine (JVM) […]. Within that heap dump were listed, in plain text, various active AWS credentials." The tools: "Subfinder, GoBuster and Spring".
Optional dry punchline — VW's reply, same article: "the access to the data happened in a very complex multilayered process." VW invalidated the AWS credentials after being alerted.
Found by a researcher (Flüpke), analysed by Michael Kreil, presented at 38C3 (Chaos Communication Congress, Dec 27, 2024). Sources: CSO Online, 2025-01-02 (quotes: "Within that heap dump were listed, in plain text, various active AWS credentials", "more than 15 million enrolled vehicles", "the 9.5TB of event data"); Wiz threat write-up.
Use these numbers, NOT the "3.3 million records" that circulates in older summaries.
SEGUE: "So the witness knows too much. Before it talks to anyone else: what exactly does it know?"
-->

---
layout: default
title: "detect-secrets"
---

<div class="cue-tag">▶ demo</div>

# Ask it first

<div class="grid grid-cols-2 gap-16 mt-8 secret-cols">
<div>
  <div class="guide-h">Credentials</div>
  <div class="srow"><span>bearer tokens</span><b>30,001</b></div>
  <div class="srow"><span>AWS key pair</span><b>1</b></div>
  <div class="srow"><span>Stripe key</span><b>1</b></div>
  <div class="srow"><span>JDBC URL + password</span><b>1</b></div>
  <div class="srow"><span>passwords in config</span><b>5</b></div>
</div>
<div v-click="1">
  <div class="guide-h">Personal data</div>
  <div class="srow"><span>e-mail addresses</span><b>30,001</b></div>
  <div class="srow"><span>IBANs</span><b>30,000</b></div>
  <div class="srow"><span>card numbers</span><b>30,000</b></div>
  <div class="lbl mt-3">checksum-validated</div>
</div>
</div>

<div v-click="2" class="note mt-8" style="font-size: 1.5rem">masked, with the holder: <span class="mono">Customer.email</span></div>

<div class="cmdline">hprof-analyzer detect-secrets dumps/secrets.hprof   # 2.4 s</div>

<!--
⏱ 40:55 · 45 s · hprof-analyzer feature 1: detect-secrets.
"Before you share a dump, ask it what it knows. hprof-analyzer detect-secrets — same dump, two and a half seconds."
"Credentials: the bearer tokens of every session, the AWS key pair from the environment, the Stripe key, the JDBC URL with its password."
[click] "And personal data — the online analyzer didn't even count that: thirty thousand e-mails, IBANs and card numbers. Checksum-validated, so no false alarms from random digits."
[click] "Values are masked by default, and it tells you who holds them — Customer.email — so you know which field to fix."
Credential patterns from betterleaks (MIT). --format json / tsv for CI; --no-personal-data for credentials only; --verbatim to show values.
Real output (2026-12-25, dumps/secrets.hprof, 30,000 customers): 10 categories, 120,011 findings.
-->

---
layout: default
title: "Format"
---

# There is no spec

<div class="mt-12">

```text
// HPROF binary format - description copied from:
//   src/share/demo/jvmti/hprof/hprof_io.c
```

<div v-click class="note mt-2">a demo agent, deleted in JDK 9</div>

<div class="lbl mt-10" style="font-size: 1.1rem">openjdk/jdk · src/hotspot/share/services/heapDumper.cpp, line 78</div>

<div class="cite mt-10">…and no redaction in the JDK either: “the consensus prefers to leave this functionality to external tools”<span class="who">JDK-8337517, withdrawn 2024</span></div>

</div>


<!--
⏱ 42:00 · §10 (target end 48:30) · CHECKPOINT: late? skip the walk, go straight to the HPROF structure slide.
Live, ~1.5 min: heapDumper.cpp in the IDE or on GitHub (permalink in talk-structure.md §9), zoomed. FALLBACK: video public/videos/d16.webm (the five stops below, ~25 s).
"The format your production data is written in has no spec document — just a comment in HotSpot."
[click] "And it was copied from a demo agent that was deleted in JDK 9."
Stops: the header "JAVA PROFILE 1.0.2" → HPROF_UTF8, the symbol table: names AND string literals → INSTANCE_DUMP: primitive fields → PRIM_ARRAY_DUMP: every String's bytes (compact strings, byte[] since JDK 9).
-->

---
layout: default
title: "Show D16"
demoCue: true
---

<div class="cue-tag">▶ demo</div>

# Read the format

<div class="hero" style="top: 170px">

```bash
src/hotspot/share/services/heapDumper.cpp:78
```

</div>

<ol class="cue-steps" style="top: 300px">
  <li>open it on GitHub (permalink in the notes)</li>
  <li>the header: <span class="mono">JAVA PROFILE 1.0.2</span></li>
  <li><span class="mono">HPROF_UTF8</span>: names <i>and</i> string literals</li>
  <li><span class="mono">INSTANCE_DUMP</span>: raw field bytes</li>
  <li><span class="mono">PRIM_ARRAY_DUMP</span>: every String's bytes</li>
</ol>

<Recording src="videos/d16.webm" />

<!--
⏱ 42:15 · D16 live · ~90 s · heapDumper.cpp, lines 78–339 (permalink in talk-structure.md §9: https://github.com/openjdk/jdk/blob/d686f9ca18243cc500e9ec7eb620b7a7c6c095ff/src/hotspot/share/services/heapDumper.cpp#L78-L339). Open in the browser or IDE, zoom in, scroll through the four stops.
FALLBACK: the ▶ recording (video d16.webm).
-->

---
layout: default
title: "HPROF structure"
---

# Inside an HPROF file

<div class="flex flex-col items-start gap-1 mt-0 ml-6 code-sm zoom-110">
  <div class="dbox">"JAVA PROFILE 1.0.2" · id size · timestamp</div>
  <div v-click="1" class="dbox red">HPROF_UTF8 · names and string literals</div>
  <div class="dbox">LOAD_CLASS · STACK_TRACE · STACK_FRAME</div>
  <div class="dbox">HEAP_DUMP_SEGMENT</div>
  <div class="flex flex-col gap-2 ml-12">
    <div class="dbox">CLASS_DUMP · field layout</div>
    <div v-click="2" class="dbox red">INSTANCE_DUMP · raw field bytes</div>
    <div class="dbox">OBJ_ARRAY_DUMP · references</div>
    <div v-click="3" class="dbox red">PRIM_ARRAY_DUMP · every String's bytes</div>
  </div>
  <div class="dbox">HEAP_DUMP_END</div>
</div>

<div v-click="4" class="absolute right-12 top-48 text-left lbl" style="font-size:1.2rem; line-height:1.8">
  <span class="lbl red">lean</span> redaction: the arrays<br/>→ analysis unchanged<br/><br/>
  <span class="lbl red">complete</span>: all three<br/>→ changes the dominator tree
</div>

<!--
⏱ §10 · 60 s · the map for the redaction part (and the fallback if the live heapDumper.cpp walk fails).
"An HPROF file is a flat list of records: tag, length, body."
"Header first. Then the symbol table —"
[click] "— HPROF_UTF8: class names, field names, and string literals from the constant pool. A hard-coded password lands here."
"Classes, stack traces. Then the heap, in segments of at most 4 GB, because the length field is 32 bits."
[click] "INSTANCE_DUMP: the raw bytes of every object's fields. Primitive fields like an account balance live here."
[click] "PRIM_ARRAY_DUMP: every primitive array — and since JDK 9 every String is a byte array. Environment variables, -D properties, passwords, customer names."
"Three red boxes: three places a redactor has to clean."
[click] "Lean redaction zeroes every primitive array — every String — and keeps the object graph identical, so the analysis doesn't change. Complete redaction also zeroes primitive fields and the symbol table — but that changes the dominator tree, so it's no good for leak analysis."
"The JDK decided not to build this in: JDK-8337517 was withdrawn in 2024 — 'leave this functionality to external tools'."
-->

---
layout: default
title: "D18"
---

<div class="cue-tag">▶ demo</div>

# Forget the secrets, keep the leak

<div class="steps mt-8">
  <div class="lbl" style="grid-column: 1 / -1; font-size: 1.1rem">$ hprof-analyzer …</div>
  <div class="cmd">detect-secrets secrets.hprof</div><div class="res red">120,011 secrets</div>
  <div v-click="1" class="cmd">redact secrets.hprof lean.hprof</div><div v-click="1" class="res">arrays zeroed</div>
  <div v-click="2" class="cmd">detect-secrets lean.hprof</div><div v-click="2" class="res red">2 left</div>
  <div v-click="3" class="cmd">heap report --section leaks</div><div v-click="3" class="res">identical, byte for byte</div>
</div>

<div class="cmdline">./demo.sh redact</div>

<Recording src="casts/d18-redact.cast" dump="secrets.hprof, secrets-lean.hprof" />

<!--
⏱ 44:30 · D18 · live · 60 s (53 s with setup's 30,000-customer dump; NOT the 150k one — 4 min)
"Detect: the 120,011 findings from before."
[click] "Redact, lean."
[click] "Detect again: two findings left — both in the JVM's symbol table: the hard-coded Stripe key and one e-mail literal. Complete mode removes those too."
[click] "And the leak suspects of original and redacted dump —"
→ the script prints "→ leak suspects section identical (byte for byte) after lean redaction".
"Run it where the dump was taken, before it leaves the box."
FALLBACK: casts/d18-redact.cast
-->

---
layout: center
---

<div class="statement medium">Same leak suspects,<br/>byte for byte.</div>

<!--
⏱ 46:30 · the climax. Slowly: "Same leak suspects, byte for byte — and the secrets are gone." Pause. "Case closed."
-->

---
layout: default
title: "Redact where it's taken"
---

# Redact before it leaves the box

<img src="/qr-find-leaks.svg" class="qr-corner" />

<div class="steps mt-6" style="row-gap: 1.15rem">
  <div class="cmd">hprof-analyzer redact in.hprof out.hprof.gz</div><div class="res">your laptop, CI</div>
  <div v-click="1" class="cmd">cf java heap-dump --redact my-app</div><div v-click="1" class="res">Cloud Foundry</div>
  <div v-click="2" class="cmd">find-leaks · in the browser</div><div v-click="2" class="res">no upload</div>
  <div v-click="3" class="cmd">MCP: redact(…)</div><div v-click="3" class="res">your AI assistant</div>
  <div v-click="4" class="cmd">java -agentpath:…heap_dumper_sanitizer…</div><div v-click="4" class="res"><span class="red">before disk</span> <span class="lbl">experimental</span></div>
</div>

<div v-click="5" class="lbl mt-6" style="font-size: 1.3rem">the result still opens in MAT · marked <span class="red">redacted</span></div>

<!--
⏱ 47:00 · 60 s · hprof-analyzer feature 2: redaction wherever the dump is taken. CHECKPOINT: late? one sentence and move on.
"The one rule: redact where the dump was taken, before it travels."
"On a laptop or in CI: hprof-analyzer redact — and it writes gzip directly."
[click] "On Cloud Foundry: the cf java plugin, since 4.0.3, streams the dump straight into the redactor while it downloads, so the unredacted dump is never written to your disk."
[click] "In the browser: the same engine as WebAssembly — that's what scanned the dump in the 'online analyzer' a few minutes ago. Nothing is uploaded." (QR → find-leaks.)
[click] "And for your AI assistant: the MCP server has a redact tool, so the agent never needs the raw dump."
[click] "And if even that is too late: an experimental native agent of mine hooks the JVM's dump writer and zeroes every primitive array before the bytes reach the disk — with jcmd, with -gz, with parallel dumps. The raw dump never exists."
  heap-dumper-sanitizer in github.com/parttimenerd/native-java-agent-hacks: patches HotSpot's DumpWriter::flush (runs before compression), lean-style (primitive arrays incl. String data; scalars, references, names stay), appends a redaction marker; HotSpot JDK 25 and 27 (OpenJDK/SapMachine), macOS aarch64 + Linux x86_64; research code — patches VM internals, may crash other builds; dumps taken before a dynamic attach aren't sanitized.
[click] "The redacted file is still a normal HPROF: MAT opens it. hprof-analyzer appends a marker record, so its report shows a 'Redacted dump' banner."
Honesty line if asked: class names, field names, thread names and the object graph stay — it reduces exposure, it's not anonymisation.
-->

---
layout: center
---

<div class="statement medium">…and the Romansh maps<br/>are now <span class="mono">Map.of()</span>.</div>

<!--
⏱ 48:30 · §11 (target end 51:30) · callback first, smile.
-->

---
layout: default
title: "Takeaways"
---

# Three things

<div class="text-left mt-14 ml-10 takeaways">

<v-clicks>

1. **OOM ≠ leak.**
2. **Retained size → path to GC roots.**
3. **A heap dump is production data.**

</v-clicks>

</div>

<!--
⏱ 49:00 · 45 s
[click] "An OutOfMemoryError isn't automatically a leak. Read the error, ask what fills the heap, then whether it grows."
[click] "Sort by retained size and follow the path to the GC roots: the dominator tree names the owner, the histogram doesn't."
[click] "And a heap dump is production data. Redact it before it leaves."
-->

---
layout: default
title: "Survival guide"
---

# Survival guide

<div class="grid gap-6 mt-4 text-left zoom-110" style="grid-template-columns: 0.8fr 1.25fr 1.15fr">
<div>

<div class="guide-h">Two tools</div>

<div class="flex gap-4 mt-3 items-end">
  <div class="text-center"><img src="/qr-mat.svg" class="w-28" /><div class="mt-1 text-sm whitespace-nowrap">Eclipse MAT</div></div>
  <div class="text-center"><img src="/qr-hprof-analyzer.svg" class="w-28" /><div class="mt-1 text-sm whitespace-nowrap">hprof-analyzer</div></div>
</div>

</div>
<div>

<div class="guide-h">Heap dumps</div>

<div class="guide-code">

```bash
-XX:+HeapDumpOnOutOfMemoryError
-XX:HeapDumpGzipLevel=1
-XX:+ExitOnOutOfMemoryError

jcmd $PID GC.heap_dump \
     -gz=1 heap.hprof.gz
```

</div>
</div>
<div>

<div class="guide-h">Allocation samples</div>

<div class="guide-code">

```bash
jcmd $PID JFR.start \
     settings=profile
jcmd $PID JFR.dump \
     path-to-gc-roots=true \
     filename=rec.jfr
jfr view allocation-by-site \
     rec.jfr
```

</div>
</div>
</div>

<div class="mt-8 text-base opacity-60">Johannes Bechberger · mostlynerdless.de · @parttimenerd</div>

<img src="/sapmachine.svg" class="mascot" />

<Recording src="casts/bonus-hash-collisions.cast" dump="hash-collisions.hprof" left />

<!--
⏱ 49:45 · the last slide; it stays up during Q&A.
"Two tools: MAT for the deep dive, hprof-analyzer for the report, CI and big dumps — and redaction before you share."
"Heap dumps: turn them on, compressed, and exit on OOM. Or take one with jcmd -gz=1."
"Allocation samples: JFR's profile settings, path-to-gc-roots, and jfr view allocation-by-site — when a dump is too expensive."
Not on the slide, say if there's time: NMT for off-heap, MaxRAMPercentage 50–75 in containers, cf java heap-dump --redact.
LAST SENTENCE: "An OutOfMemoryError is a question. The heap dump has the answer — and your customers' data. Find the first; protect the second."
Q&A until 60:00. Backup: format details, hash collisions (casts/bonus-hash-collisions.cast), virtual threads aren't GC roots (JEP 444), soft vs weak references.
-->
