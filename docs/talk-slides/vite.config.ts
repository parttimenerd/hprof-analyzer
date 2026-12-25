import { defineConfig } from 'vite'

// Same workaround as the test-order deck: lightningcss chokes on Slidev's KaTeX CSS when minifying.
export default defineConfig({
  build: { cssMinify: false },
})
