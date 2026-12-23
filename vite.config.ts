import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';

// The backend is the Rust `locationd` binary (serves /api/* and the built bundle in production).
// For `npm run dev`, proxy API calls to a locally running locationd.
const backend = process.env.LOCATIOND_URL ?? 'http://127.0.0.1:8765';

export default defineConfig({
  plugins: [react(), tailwindcss()],
  server: {
    // Google AI Studio previews the app on this port.
    host: '0.0.0.0',
    port: 3000,
    hmr: false,
    proxy: { '/api': backend, '/health': backend },
  },
});
