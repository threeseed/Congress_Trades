// Cloudflare Worker that runs the Congress Trades pipeline in a Container.
//
// - Cron trigger: runs `congress_trades all` daily.
// - POST /run?cmd=<command>  (Authorization: Bearer <RUN_TOKEN>): run one step now.
// - GET  /api/*               : public read-only JSON for the browsing UI (public/).
// - GET  /status             (Authorization: Bearer <RUN_TOKEN>): last run status.
//
// Bindings: DB (D1). Vars: D1_ACCOUNT_ID, D1_DATABASE_ID.
// Secrets: D1_API_TOKEN (Cloudflare API token with D1 edit, used by the container), RUN_TOKEN.

import { DurableObject } from "cloudflare:workers";
import { handleApi } from "./api.js";

const COMMANDS = ["all", "init-db", "committees", "house", "senate", "stocks", "holdings", "roi"];
const MAX_RUNTIME_MS = 6 * 60 * 60 * 1000;

export class PipelineJob extends DurableObject {
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/status") {
      return Response.json({
        running: this.ctx.container.running,
        last: (await this.ctx.storage.get("last")) ?? null,
      });
    }
    const cmd = url.searchParams.get("cmd") ?? "all";
    if (this.ctx.container.running) {
      return Response.json({ error: "a run is already in progress" }, { status: 409 });
    }
    const startedAt = new Date().toISOString();
    this.ctx.container.start({
      entrypoint: ["/usr/local/bin/congress_trades", cmd],
      enableInternet: true,
      env: {
        D1_ACCOUNT_ID: this.env.D1_ACCOUNT_ID,
        D1_DATABASE_ID: this.env.D1_DATABASE_ID,
        D1_API_TOKEN: this.env.D1_API_TOKEN,
      },
    });
    await this.ctx.container.setInactivityTimeout(MAX_RUNTIME_MS);
    await this.ctx.storage.put("last", { cmd, startedAt, state: "running" });
    this.ctx.waitUntil(
      this.ctx.container
        .monitor()
        .then(() => ({ state: "succeeded" }))
        .catch((e) => ({ state: "failed", error: String(e) }))
        .then(async (r) => {
          await this.ctx.storage.put("last", { cmd, startedAt, finishedAt: new Date().toISOString(), ...r });
          // If the container died without recording an outcome, close the run in D1.
          await this.env.DB.prepare(
            `UPDATE pipeline_runs SET status = 'failed', finished_at = strftime('%Y-%m-%dT%H:%M:%SZ','now'),
               error = COALESCE(error, ?) WHERE status = 'running' AND started_at >= ?`,
          ).bind(`container stopped (${r.state}${r.error ? ": " + r.error : ""})`, startedAt.slice(0, 19) + "Z").run().catch(() => {});
        }),
    );
    return Response.json({ started: cmd, startedAt }, { status: 202 });
  }
}

function job(env) {
  return env.JOB.get(env.JOB.idFromName("pipeline"));
}

function authorised(request, env) {
  const token = env.RUN_TOKEN;
  return token && request.headers.get("Authorization") === `Bearer ${token}`;
}

export default {
  async scheduled(_event, env, ctx) {
    ctx.waitUntil(job(env).fetch("https://job/run?cmd=all", { method: "POST" }));
  },

  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname.startsWith("/api/") && request.method === "GET") {
      return handleApi(url, env);
    }
    if (url.pathname !== "/run" && url.pathname !== "/status") {
      return env.ASSETS.fetch(request);
    }
    if (!authorised(request, env)) {
      return new Response("unauthorised", { status: 401 });
    }
    if (url.pathname === "/status" && request.method === "GET") {
      return job(env).fetch("https://job/status");
    }
    if (url.pathname === "/run" && request.method === "POST") {
      const cmd = url.searchParams.get("cmd") ?? "all";
      if (!COMMANDS.includes(cmd)) {
        return Response.json({ error: `unknown command; use one of ${COMMANDS.join(", ")}` }, { status: 400 });
      }
      return job(env).fetch(`https://job/run?cmd=${cmd}`, { method: "POST" });
    }
    return new Response("not found", { status: 404 });
  },
};
