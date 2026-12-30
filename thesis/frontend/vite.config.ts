import { defineConfig } from "vite";
import vue from "@vitejs/plugin-vue";

export default defineConfig({
  plugins: [vue()],
  server: {
    host: "127.0.0.1",
    proxy: {
      "/api": {
        target: "http://127.0.0.1:18766",
        changeOrigin: true,
        // The API enforces same origin. Rewrite only local Vite's own origin.
        configure(proxy) {
          proxy.on("proxyReq", (request, incoming) => {
            if (incoming.headers.origin === "http://" + incoming.headers.host) {
              request.setHeader("origin", "http://127.0.0.1:18766");
            }
          });
        }
      }
    }
  },
  build: { target: "es2022" }
});
