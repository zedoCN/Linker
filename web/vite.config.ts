import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import tailwindcss from '@tailwindcss/vite'

// Axum embeds the page, two bundles and their license notices. No CDN, inline JS or separate web server.
export default defineConfig({
  plugins: [vue(), tailwindcss()],
  build: {
    license: { fileName: 'licenses.txt' },
    cssCodeSplit: false,
    modulePreload: false,
    rollupOptions: {
      output: {
        entryFileNames: 'app.js',
        assetFileNames: 'app[extname]',
        inlineDynamicImports: true,
      },
    },
  },
})
