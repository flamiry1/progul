import { defineConfig } from 'vite';

// Холст сценариев тянет за собой @xyflow/react, он крупный.
// Держим его отдельным куском, чтобы основной бандл оставался небольшим.
export default defineConfig({
  build: {
    rollupOptions: {
      output: {
        manualChunks: {
          flow: ['@xyflow/react'],
        },
      },
    },
  },
});
