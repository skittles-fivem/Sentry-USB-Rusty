import path from "path"
import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

const readOnlyPreview: Plugin = {
  name: 'read-only-device-preview',
  configureServer(server) {
    if (process.env.SENTRYUSB_READ_ONLY !== '1') return
    server.middlewares.use((request, response, next) => {
      if (request.url?.startsWith('/api/') && !['GET', 'HEAD', 'OPTIONS'].includes(request.method ?? '')) {
        response.writeHead(403, { 'Content-Type': 'application/json' })
        response.end(JSON.stringify({ error: 'This local preview is read-only.' }))
        return
      }
      next()
    })
  },
}

// The heavy vendors are for lazy routes only: a build whose first page needs
// one of them (directly or through another chunk) fails.
const smallStartup: Plugin = {
  name: 'small-startup',
  generateBundle(_options, bundle) {
    const queue = Object.values(bundle).flatMap((c) => (c.type === 'chunk' && c.isEntry ? [c.fileName] : []))
    const seen = new Set(queue)
    for (const file of queue) {
      if (/vendor-(charts|maps|term)|maplibre/.test(file)) this.error(`${file} would load with every page`)
      const chunk = bundle[file]
      for (const next of chunk?.type === 'chunk' ? chunk.imports : []) {
        if (!seen.has(next)) {
          seen.add(next)
          queue.push(next)
        }
      }
    }
  },
}

export default defineConfig({
  plugins: [react(), tailwindcss(), readOnlyPreview, smallStartup],
  resolve: {
    alias: {
      "@": path.resolve(import.meta.dirname, "./src"),
    },
  },
  build: {
    // Only the lazily loaded MapLibre library (~1,075 kB) exceeds Vite's 500 kB
    // default. The limit leaves room for MapLibre releases.
    chunkSizeWarningLimit: 1300,
    rolldownOptions: {
      output: {
        // Stable vendor chunks preserve library caches across app-only updates.
        codeSplitting: {
          // A group takes only what its test names. With dependencies included,
          // React ended up inside vendor-charts and every page loaded the charts.
          includeDependenciesRecursively: false,
          groups: [
            { name: 'vendor-react', test: /[\\/]node_modules[\\/](react|react-dom|react-router|react-router-dom|scheduler)[\\/]/, priority: 10 },
            { name: 'vendor-charts', test: /[\\/]node_modules[\\/]recharts[\\/]/ },
            { name: 'vendor-maps', test: /[\\/]node_modules[\\/]leaflet[\\/]/ },
            // MapLibre stays in Rolldown's own lazy chunks: grouping it with its CSS and the
            // Leaflet plugin resolved `import("maplibre-gl")` to an empty namespace.
            { name: 'vendor-term', test: /[\\/]node_modules[\\/]@xterm[\\/]/ },
            // Vendored icons change independently from the views that use them.
            { name: 'vendor-icons', test: /[\\/]src[\\/]components[\\/]icons\.tsx$/ },
          ],
        },
      },
    },
    // Do not preload heavy vendors that are reachable only through lazy routes.
    modulePreload: {
      resolveDependencies: (_filename, deps) =>
        deps.filter(
          (d) =>
            !d.includes('vendor-charts') &&
            !d.includes('vendor-maps') &&
            !d.includes('vendor-maplibre') &&
            !d.includes('vendor-term'),
        ),
    },
  },
  server: {
    allowedHosts: true,
    proxy: {
      // SENTRYUSB_API can point development at a remote backend.
      '/api': { target: process.env.SENTRYUSB_API || 'http://localhost:8788', ws: true },
      '/TeslaCam': process.env.SENTRYUSB_API || 'http://localhost:8788',
    },
  },
})
