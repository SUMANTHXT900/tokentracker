import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";

const host = process.env.TAURI_DEV_HOST;

function tokscaleRealDataBridge(): Plugin {
  const cache = new Map<string, { at: number; body: string }>();
  const inflight = new Map<string, Promise<string>>();
  let lastScanAt: string | null = null;

  const binPath = path.resolve(
    __dirname,
    "src-tauri",
    "target",
    "debug",
    "examples",
    process.platform === "win32" ? "dump_snapshot.exe" : "dump_snapshot",
  );

  function runDump(args: string[]): Promise<string> {
    return new Promise((resolve, reject) => {
      if (!existsSync(binPath)) {
        reject(new Error(`Real snapshot binary not found at ${binPath}`));
        return;
      }
      execFile(binPath, args, { maxBuffer: 64 * 1024 * 1024 }, (err, stdout, stderr) => {
        if (err) {
          reject(new Error(stderr || err.message));
          return;
        }
        resolve(stdout);
      });
    });
  }

  return {
    name: "tokscale-real-data-bridge",
    // Dev-only: `configureServer` never runs in `vite build` / preview, so no
    // production middleware leak. TTL 30s + in-flight dedup per key.
    configureServer(server) {
      server.middlewares.use(async (req, res, next) => {
        if (!req.url?.startsWith("/__tokentracker/")) {
          next();
          return;
        }
        const url = new URL(req.url, "http://localhost:1420");
        res.setHeader("Content-Type", "application/json");

        if (url.pathname === "/__tokentracker/live-status") {
          res.end(
            JSON.stringify({
              watching: true,
              last_scan_at: lastScanAt,
              pending_files: 0,
              errors: [],
            }),
          );
          return;
        }

        if (url.pathname === "/__tokentracker/rescan") {
          const t0 = Date.now();
          // Scoped invalidation: keep the unfiltered entry, drop filtered keys.
          for (const k of [...cache.keys()]) if (k !== "||") cache.delete(k);
          inflight.clear();
          try {
            const json = await runDump([]);
            cache.set("||", { at: Date.now(), body: json });
            lastScanAt = new Date().toISOString();
            const parsed = JSON.parse(json);
            const count = parsed.sessions?.length ?? 0;
            res.end(
              JSON.stringify({
                scanned_files: count,
                new_records: count,
                took_ms: Date.now() - t0,
              }),
            );
          } catch (e) {
            res.statusCode = 500;
            res.end(JSON.stringify({ error: String(e) }));
          }
          return;
        }

        if (url.pathname === "/__tokentracker/snapshot") {
          const rawClients = url.searchParams.get("clients") || "";
          const since = url.searchParams.get("since") || "";
          const until = url.searchParams.get("until") || "";
          // Normalize: sort/dedupe clients, validate dates (YYYY-MM-DD, since<=until).
          const clients = [...new Set(rawClients.split(",").map((s) => s.trim()).filter(Boolean))]
            .sort()
            .join(",");
          const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;
          if ((since && !DATE_RE.test(since)) || (until && !DATE_RE.test(until))) {
            res.statusCode = 400;
            res.end(JSON.stringify({ error: "invalid date, expected YYYY-MM-DD" }));
            return;
          }
          if (since && until && since > until) {
            res.statusCode = 400;
            res.end(JSON.stringify({ error: "since must be <= until" }));
            return;
          }
          const key = `${clients}|${since}|${until}`;
          const cached = cache.get(key);
          if (cached && Date.now() - cached.at < 30_000) {
            res.end(cached.body);
            return;
          }
          const existing = inflight.get(key);
          if (existing) {
            try {
              const body = await existing;
              res.end(body);
            } catch (e) {
              res.statusCode = 500;
              res.end(JSON.stringify({ error: String(e) }));
            }
            return;
          }
          const args: string[] = [];
          if (clients) args.push("--clients", clients);
          if (since) args.push("--since", since);
          if (until) args.push("--until", until);
          const p = runDump(args);
          inflight.set(key, p);
          try {
            const json = await p;
            cache.set(key, { at: Date.now(), body: json });
            lastScanAt = new Date().toISOString();
            res.end(json);
          } catch (e) {
            res.statusCode = 500;
            res.end(JSON.stringify({ error: String(e) }));
          } finally {
            inflight.delete(key);
          }
          return;
        }

        next();
      });
    },
  };
}

/**
 * Group heavy runtime libraries into stable, cacheable chunks.
 *
 * The old object form only matched `echarts/core`, leaving the rest of
 * echarts/zrender/tslib in the entry chunk and forcing `charts` to be
 * preloaded. Matching every module by package keeps each library whole:
 * charts stay behind the lazy `import()` boundary, and the entry chunk only
 * contains app code plus the unassigned small helpers.
 */
function manualChunks(id: string): string | undefined {
  const normalized = id.replace(/\\/g, "/");
  const marker = "/node_modules/";
  const idx = normalized.indexOf(marker);
  let rest: string;
  if (idx !== -1) {
    rest = normalized.slice(idx + marker.length);
  } else if (normalized.startsWith("node_modules/")) {
    rest = normalized.slice("node_modules/".length);
  } else {
    return undefined;
  }
  const [first, second] = rest.split("/");
  if (!first) return undefined;
  const pkg = first.startsWith("@") ? `${first}/${second ?? ""}` : first;
  if (pkg === "echarts" || pkg === "zrender" || pkg === "tslib") return "charts";
  if (pkg === "react" || pkg === "react-dom" || pkg === "scheduler") return "vendor";
  if (pkg === "motion" || pkg === "framer-motion" || pkg === "motion-dom" || pkg === "motion-utils") {
    return "motion";
  }
  if (pkg.startsWith("@tanstack/")) return "query";
  return undefined;
}

export default defineConfig({
  plugins: [react(), tailwindcss(), tokscaleRealDataBridge()],
  clearScreen: false,
  build: {
    sourcemap: false,
    // The lazy ECharts chunk is ~504 kB (loaded only when Overview/Models
    // charts mount); keep the threshold just above it so real regressions in
    // other chunks still warn.
    chunkSizeWarningLimit: 520,
    rollupOptions: {
      output: {
        manualChunks,
      },
    },
  },
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host ? { protocol: "ws", host, port: 1421 } : undefined,
    watch: { ignored: ["**/src-tauri/**"] },
  },
});
