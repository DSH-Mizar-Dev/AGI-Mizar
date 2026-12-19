import { fileURLToPath } from 'node:url'
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

/**
 * The dev server proxies the kernel's API, so `pnpm dev` talks to a real kernel
 * on the same machine without a token in the URL. Set AGI_API to point it at a
 * kernel that is not on the default port.
 */
export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('./src', import.meta.url)),
    },
  },
  server: {
    port: 5273,
    proxy: {
      '/api': {
        target: process.env.AGI_API ?? 'http://127.0.0.1:19392',
        ws: true,
        changeOrigin: true,
      },
    },
  },
  build: {
    // The kernel embeds this directory; a single chunk keeps the embed simple.
    outDir: 'dist',
    emptyOutDir: true,
    rollupOptions: {
      output: {
        // Split the vendor libraries the app never changes out of the app
        // chunk, so a page edit does not re-download React, motion or icons
        // and no single chunk trips Vite's 500 kB warning.
        manualChunks(id) {
          const path = id.replace(/\\/g, '/')
          if (!path.includes('/node_modules/')) return
          const inPackage = (name: string) => path.includes(`/node_modules/${name}/`)
          if (inPackage('react') || inPackage('react-dom') || inPackage('scheduler')) {
            return 'react'
          }
          if (
            inPackage('motion') ||
            inPackage('motion-dom') ||
            inPackage('motion-utils') ||
            inPackage('framer-motion')
          ) {
            return 'motion'
          }
          if (inPackage('lucide-react')) return 'icons'
          if (
            path.includes('/node_modules/@radix-ui/') ||
            path.includes('/node_modules/@number-flow/') ||
            inPackage('radix-ui') ||
            inPackage('number-flow') ||
            inPackage('esm-env') ||
            inPackage('cmdk') ||
            inPackage('sonner') ||
            inPackage('class-variance-authority') ||
            inPackage('clsx') ||
            inPackage('tailwind-merge')
          ) {
            return 'ui'
          }
          return 'vendor'
        },
      },
    },
  },
})
