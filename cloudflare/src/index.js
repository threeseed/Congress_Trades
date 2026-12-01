// Cloudflare Worker that runs the Congress Trades pipeline in a Container.
//
// - Cron trigger: runs `congress_trades all` daily.
// - GET|POST /run?cmd=<command>: start a run now (public; one at a time, 10-minute cooldown).
// - GET  /api/*               : public read-only JSON for the browsing UI (public/).
// - GET  /status             : container state and last run (public).
//
// Bindings: DB (D1). Vars: D1_ACCOUNT_ID, D1_DATABASE_ID.
// Secrets: D1_API_TOKEN (Cloudflare API token with D1 edit, used by the container),
//          SEC_USER_AGENT (optional; contact for SEC EDGAR lookups of delisted stocks).

import { DurableObject } from "cloudflare:workers";
import { handleApi } from "./api.js";

const COMMANDS = ["all", "init-db", "committees", "house", "senate", "stocks", "holdings", "roi", "aggregate"];
const MAX_RUNTIME_MS = 6 * 60 * 60 * 1000;
// A Durable Object that is not handling anything is shut down by Cloudflare, and
// its container gets SIGTERM (then SIGKILL 15 minutes later). An alarm loop keeps
// the object awake for as long as the container runs.
const KEEPALIVE_MS = 60 * 1000;
// Interrupted runs (container killed, platform restart, redeploy) are resumed.
// Every step skips work already saved, so a resumed run continues where it stopped.
const MAX_RESUMES = 3;
const RESUME_DELAY_MS = 30 * 1000;
// Minimum gap after the last run before the public /run starts another.
const RUN_COOLDOWN_MS = 10 * 60 * 1000;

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
    const current = await this.ctx.storage.get("last");
    if (this.ctx.container.running || current?.state === "resuming") {
      return Response.json({ error: "a run is already in progress" }, { status: 409 });
    }
    // /run is public: allow a manual start only after a cooldown since the last run.
    const prev = await this.ctx.storage.get("last");
    const since = prev ? Date.now() - Date.parse(prev.finishedAt ?? prev.startedAt) : Infinity;
    if (url.searchParams.get("source") !== "cron" && since < RUN_COOLDOWN_MS) {
      const wait = Math.ceil((RUN_COOLDOWN_MS - since) / 60000);
      return Response.json({ error: `a run finished recently; try again in ${wait} min` }, { status: 429 });
    }
    const last = await this.launch(cmd, 0);
    return Response.json({ started: cmd, startedAt: last.startedAt }, { status: 202 });
  }

  async launch(cmd, resumes) {
    this.ctx.container.start({
      entrypoint: ["/usr/local/bin/congress_trades", cmd],
      enableInternet: true,
      env: {
        D1_ACCOUNT_ID: this.env.D1_ACCOUNT_ID,
        D1_DATABASE_ID: this.env.D1_DATABASE_ID,
        D1_API_TOKEN: this.env.D1_API_TOKEN,
        ...(this.env.SEC_USER_AGENT ? { SEC_USER_AGENT: this.env.SEC_USER_AGENT } : {}),
      },
    });
    await this.ctx.container.setInactivityTimeout(MAX_RUNTIME_MS);
    const last = { cmd, startedAt: new Date().toISOString(), state: "running", resumes };
    await this.ctx.storage.put("last", last);
    await this.ctx.storage.setAlarm(Date.now() + KEEPALIVE_MS);
    // Record the outcome as soon as the container exits (the alarm loop is the backstop).
    this.ctx.waitUntil(
      this.ctx.container.monitor().then(
        () => this.onStopped(null),
        (e) => this.onStopped(String(e)),
      ),
    );
    return last;
  }

  // Keep-alive loop: re-arm while the container runs; handle its exit otherwise.
  async alarm() {
    const pending = await this.ctx.storage.get("last");
    if (pending?.state === "resuming" && !this.ctx.container.running) {
      try {
        await this.launch(pending.cmd, pending.resumes);
      } catch (e) {
        // The old container may still be shutting down: try again shortly.
        const tries = (pending.startTries ?? 0) + 1;
        if (tries <= 10) {
          await this.ctx.storage.put("last", { ...pending, startTries: tries, error: String(e) });
          await this.ctx.storage.setAlarm(Date.now() + RESUME_DELAY_MS);
        } else {
          await this.ctx.storage.put("last", { ...pending, state: "failed", error: `could not restart: ${e}` });
        }
      }
      return;
    }
    if (this.ctx.container.running) {
      const started = Date.parse((await this.ctx.storage.get("last"))?.startedAt ?? 0);
      if (Date.now() - started > MAX_RUNTIME_MS) {
        this.ctx.container.signal(15); // SIGTERM: the pipeline saves progress and exits
      }
      await this.ctx.storage.setAlarm(Date.now() + KEEPALIVE_MS);
      return;
    }
    await this.onStopped("container exited");
  }

  async onStopped(error) {
    const last = await this.ctx.storage.get("last");
    if (!last || last.state !== "running" || this.ctx.container.running) return;
    const finishedAt = new Date().toISOString();
    await this.ctx.storage.put("last", { ...last, state: error ? "failed" : "succeeded", error, finishedAt });
    await this.ctx.storage.deleteAlarm();

    // The pipeline records its own outcome in D1. A run still marked "running", or
    // one the pipeline recorded as interrupted, did not finish: close it and resume.
    const since = last.startedAt.slice(0, 19) + "Z";
    const run = await this.env.DB.prepare(
      `SELECT run_id, status, error FROM pipeline_runs WHERE started_at >= ? ORDER BY run_id DESC LIMIT 1`,
    ).bind(since).first().catch(() => null);
    const died = run?.status === "running";
    const interrupted = died || (run?.status === "failed" && /^interrupted/.test(run.error ?? ""));
    if (died) {
      await this.env.DB.prepare(
        `UPDATE pipeline_runs SET status = 'failed', finished_at = strftime('%Y-%m-%dT%H:%M:%SZ','now'),
           error = ? WHERE run_id = ?`,
      ).bind(`interrupted: container stopped${error ? " (" + error + ")" : ""}`, run.run_id).run().catch(() => {});
    }
    if (interrupted && last.resumes < MAX_RESUMES) {
      // Resume from the alarm after a pause, once the old container is gone.
      await this.ctx.storage.put("last", { ...last, state: "resuming", resumes: last.resumes + 1, error, finishedAt });
      await this.ctx.storage.setAlarm(Date.now() + RESUME_DELAY_MS);
    }
  }
}

function job(env) {
  return env.JOB.get(env.JOB.idFromName("pipeline"));
}

export default {
  async scheduled(_event, env, ctx) {
    ctx.waitUntil(job(env).fetch("https://job/run?cmd=all&source=cron", { method: "POST" }));
  },

  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname.startsWith("/api/") && request.method === "GET") {
      return handleApi(url, env);
    }
    if (url.pathname !== "/run" && url.pathname !== "/status") {
      return env.ASSETS.fetch(request);
    }
    if (url.pathname === "/status" && request.method === "GET") {
      return job(env).fetch("https://job/status");
    }
    if (url.pathname === "/run" && (request.method === "POST" || request.method === "GET")) {
      const cmd = url.searchParams.get("cmd") ?? "all";
      if (!COMMANDS.includes(cmd)) {
        return Response.json({ error: `unknown command; use one of ${COMMANDS.join(", ")}` }, { status: 400 });
      }
      return job(env).fetch(`https://job/run?cmd=${encodeURIComponent(cmd)}`, { method: "POST" });
    }
    return new Response("not found", { status: 404 });
  },
};
