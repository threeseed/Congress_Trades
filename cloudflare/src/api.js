// Read-only JSON API over the Congress Trades D1 database, used by the browsing UI.

// Amount midpoint, used to weight trades by size (ranges like $1,001-$15,000).
const WEIGHT = `COALESCE((t.amount_min + COALESCE(t.amount_max, t.amount_min)) / 2.0, 1.0)`;
const WHO = `COALESCE(t.bioguide_id, t.politician_name)`;
const NAME = `COALESCE(p.full_name, t.politician_name)`;

const PERIODS = new Set(["1d", "1w", "2w", "1m", "3m", "6m", "1y", "5y", "10y"]);

const intParam = (v, def, min, max) => {
  const n = Number.parseInt(v ?? "", 10);
  return Number.isFinite(n) ? Math.min(Math.max(n, min), max) : def;
};

// D1 occasionally fails a query transiently (overload, network); retry once.
async function all(db, sql, ...params) {
  try {
    return (await db.prepare(sql).bind(...params).all()).results;
  } catch (e) {
    await new Promise((r) => setTimeout(r, 250));
    return (await db.prepare(sql).bind(...params).all()).results;
  }
}

// Parse JSON-array columns produced by json_group_array().
function parseJson(rows, ...cols) {
  for (const r of rows) for (const c of cols) if (typeof r[c] === "string") r[c] = JSON.parse(r[c]);
  return rows;
}

// (a) Most popular currently-held stocks (pre-aggregated in agg_tickers).
async function popular(db, q) {
  const rows = await all(
    db,
    `SELECT a.ticker, COALESCE(s.name, ss.issuer_name) AS name, a.holders, a.open_positions, a.avg_days_held,
            a.holding AS politicians, lb.change_pct AS change_1y, ss.status AS stock_status, ss.reason AS stock_reason
     FROM agg_tickers a
     LEFT JOIN stocks s ON s.ticker = a.ticker
     LEFT JOIN stock_status ss ON ss.ticker = a.ticker
     LEFT JOIN stock_price_lookbacks lb ON lb.ticker = a.ticker AND lb.period = '1y'
     WHERE a.holders > 0
     ORDER BY a.holders DESC, a.open_positions DESC
     LIMIT ?`,
    intParam(q.get("limit"), 25, 1, 100),
  );
  return parseJson(rows, "politicians");
}

// (b) Biggest movers over a look-back period, with who held / traded them.
async function movers(db, q) {
  const period = PERIODS.has(q.get("period")) ? q.get("period") : "1y";
  const dir = q.get("dir") === "down" ? "ASC" : "DESC";
  const rows = await all(
    db,
    `SELECT lb.ticker, s.name, lb.change_pct, lb.close AS from_price, lb.price_date, lb.as_of,
            a.holding, a.previously_held
     FROM stock_price_lookbacks lb
     JOIN stocks s ON s.ticker = lb.ticker
     LEFT JOIN agg_tickers a ON a.ticker = lb.ticker
     WHERE lb.period = ? AND lb.change_pct IS NOT NULL
     ORDER BY lb.change_pct ${dir}
     LIMIT ?`,
    period,
    intParam(q.get("limit"), 15, 1, 100),
  );
  return parseJson(rows, "holding", "previously_held");
}

// (c) Committees overview (pre-aggregated in agg_committees).
async function committees(db) {
  const rows = await all(
    db,
    `SELECT c.code, c.name, c.chamber, c.parent_code, a.chair,
            COALESCE(a.top_stocks, '[]') AS top_stocks,
            COALESCE(a.buys_90d, 0) AS buys_90d, COALESCE(a.sells_90d, 0) AS sells_90d
     FROM committees c
     LEFT JOIN agg_committees a ON a.code = c.code
     ORDER BY (c.parent_code IS NOT NULL), c.chamber, c.name`,
  );
  return parseJson(rows, "top_stocks");
}

// (c) One committee: members, top held stocks, recent purchases and sales.
async function committee(db, code, q) {
  const days = intParam(q.get("days"), 90, 7, 3650);
  const info = await db.prepare(`SELECT code, name, chamber, parent_code FROM committees WHERE code = ?`).bind(code).first();
  if (!info) return null;
  const [members, held, recent] = await Promise.all([
    all(
      db,
      `SELECT p.bioguide_id, p.full_name, p.party, p.state, m.title, m.is_leader, m.is_ranking,
              (SELECT COUNT(*) FROM trades t WHERE t.bioguide_id = p.bioguide_id) AS trades
       FROM committee_memberships m JOIN politicians p ON p.bioguide_id = m.bioguide_id
       WHERE m.committee_code = ?
       ORDER BY m.is_leader DESC, m.is_ranking DESC, m.rank IS NULL, m.rank`,
      code,
    ),
    all(
      db,
      `SELECT a.ticker, COALESCE(s.name, ss.issuer_name) AS name, a.holders, a.politicians,
              ss.status AS stock_status, ss.reason AS stock_reason
       FROM agg_committee_held a
       LEFT JOIN stocks s ON s.ticker = a.ticker
       LEFT JOIN stock_status ss ON ss.ticker = a.ticker
       WHERE a.committee_code = ?
       ORDER BY a.holders DESC, a.ticker LIMIT 20`,
      code,
    ).then((r) => parseJson(r, "politicians")),
    all(
      db,
      `SELECT t.trade_id, t.transaction_type, t.transaction_date, t.disclosure_date, t.ticker,
              COALESCE(s.name, t.asset_name) AS name, ${NAME} AS politician,
              t.amount_min, t.amount_max, r.roi_pct,
              (SELECT status FROM stock_status ss WHERE ss.ticker = t.ticker) AS stock_status,
              (SELECT reason FROM stock_status ss WHERE ss.ticker = t.ticker) AS stock_reason
       FROM committee_memberships m
       JOIN trades t ON t.bioguide_id = m.bioguide_id
       LEFT JOIN politicians p ON p.bioguide_id = t.bioguide_id
       LEFT JOIN stocks s ON s.ticker = t.ticker
       LEFT JOIN trade_returns r ON r.trade_id = t.trade_id
       WHERE m.committee_code = ? AND t.transaction_type IN ('P', 'S')
         AND t.transaction_date >= date('now', ?)
       ORDER BY t.transaction_date DESC LIMIT 100`,
      code,
      `-${days} days`,
    ),
  ]);
  return {
    ...info,
    members,
    held,
    purchases: recent.filter((r) => r.transaction_type === "P"),
    sales: recent.filter((r) => r.transaction_type === "S"),
  };
}

// (d) Leaderboard by size-weighted directional ROI (pre-aggregated in agg_leaderboard).
function leaderboard(db, window, minTrades, limit) {
  return all(
    db,
    `SELECT id, name, party, state, chamber, trades, avg_roi, weighted_roi, win_rate, volume
     FROM agg_leaderboard
     WHERE window = ? AND trades >= ?
     ORDER BY weighted_roi DESC
     LIMIT ?`,
    window,
    minTrades,
    limit,
  );
}

// (e) Recommended portfolio: stocks the top politicians bought recently and
// still hold, scored by the buyer's track record, recency and price momentum.
async function portfolio(db, q) {
  const size = intParam(q.get("size"), 10, 1, 30);
  const top = (await leaderboard(db, "all", 5, intParam(q.get("leaders"), 10, 1, 50))).filter((l) => l.weighted_roi > 0);
  if (top.length === 0) return { leaders: [], picks: [] };
  const buys = await all(
    db,
    `SELECT t.ticker, ${WHO} AS id, t.disclosure_date, s.name, m.change_pct AS momentum_3m,
            julianday('now') - julianday(t.disclosure_date) AS age_days
     FROM trades t
     JOIN holding_periods h ON h.purchase_trade_id = t.trade_id AND h.is_open
     LEFT JOIN stocks s ON s.ticker = t.ticker
     LEFT JOIN stock_price_lookbacks m ON m.ticker = t.ticker AND m.period = '3m'
     WHERE t.transaction_type = 'P' AND t.disclosure_date >= date('now', '-180 days')
       AND t.ticker NOT IN (SELECT ticker FROM stock_status WHERE status = 'delisted')
       AND ${WHO} IN (SELECT value FROM json_each(?))`,
    JSON.stringify(top.map((l) => l.id)),
  );
  const leader = new Map(top.map((l) => [l.id, l]));
  const byTicker = new Map();
  for (const b of buys) {
    const l = leader.get(b.id);
    const e = byTicker.get(b.ticker) ?? { ticker: b.ticker, name: b.name, momentum_3m: b.momentum_3m, conviction: 0, backers: new Set(), last_bought: b.disclosure_date };
    e.conviction += l.weighted_roi * Math.exp(-b.age_days / 90);
    e.backers.add(l.name);
    if (b.disclosure_date > e.last_bought) e.last_bought = b.disclosure_date;
    byTicker.set(b.ticker, e);
  }
  const picks = [...byTicker.values()]
    .filter((p) => (p.momentum_3m ?? 0) > -20)
    .map((p) => ({
      ticker: p.ticker,
      name: p.name,
      backers: [...p.backers],
      last_bought: p.last_bought,
      momentum_3m: p.momentum_3m,
      score: p.conviction * (1 + Math.max(Math.min(p.momentum_3m ?? 0, 50), -50) / 100),
    }))
    .sort((a, b) => b.score - a.score)
    .slice(0, size);
  const total = picks.reduce((a, p) => a + Math.max(p.score, 0), 0);
  return { leaders: top, picks: picks.map((p) => ({ ...p, weight: total > 0 ? Math.max(p.score, 0) / total : 0 })) };
}

// Pipeline runs: recent runs, and one run's steps and logs (incremental via ?after=<log_id>).
// A run whose heartbeat is older than 10 minutes while "running" is reported as stalled.
const RUN_COLS = `run_id, command, started_at, updated_at, finished_at, current_step, errors, error,
  CASE WHEN status = 'running' AND updated_at < strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-10 minutes')
       THEN 'stalled'
       WHEN status = 'failed' AND error LIKE 'interrupted%' THEN 'interrupted'
       ELSE status END AS status`;

async function runs(db, q) {
  return all(db, `SELECT ${RUN_COLS} FROM pipeline_runs ORDER BY run_id DESC LIMIT ?`, intParam(q.get("limit"), 20, 1, 50));
}

async function run(db, id, q) {
  const r = id === "latest"
    ? await db.prepare(`SELECT ${RUN_COLS} FROM pipeline_runs ORDER BY run_id DESC LIMIT 1`).first()
    : await db.prepare(`SELECT ${RUN_COLS} FROM pipeline_runs WHERE run_id = ?`).bind(intParam(id, 0, 0, 1e12)).first();
  if (!r) return null;
  const level = q.get("level") || null;
  const [steps, logs] = await Promise.all([
    all(db, `SELECT step, position, done, total, detail, status, started_at, finished_at
             FROM pipeline_steps WHERE run_id = ? ORDER BY position`, r.run_id),
    all(db, `SELECT log_id, ts, level, step, message FROM pipeline_logs
             WHERE run_id = ?1 AND log_id > ?2 AND (?3 IS NULL OR level = ?3)
             ORDER BY log_id LIMIT ?4`,
      r.run_id, intParam(q.get("after"), 0, 0, 1e12), level, intParam(q.get("limit"), 500, 1, 2000)),
  ]);
  return { ...r, steps, logs };
}

// Tickers with no price data and what EDGAR says happened to them.
async function delisted(db) {
  return all(
    db,
    `SELECT ss.ticker, COALESCE(s.name, ss.issuer_name) AS name, ss.status, ss.delisted_date, ss.reason_code,
            ss.reason, ss.issuer_name, ss.successor_name, ss.source_url,
            (SELECT COUNT(*) FROM trades t WHERE t.ticker = ss.ticker) AS trades,
            COALESCE((SELECT a.holders FROM agg_tickers a WHERE a.ticker = ss.ticker), 0) AS holders
     FROM stock_status ss LEFT JOIN stocks s ON s.ticker = ss.ticker
     ORDER BY ss.status = 'delisted' DESC, ss.delisted_date DESC`,
  );
}

// (f) Common trades: same stock and direction, several politicians within a week.
async function common(db, q) {
  const type = q.get("type") === "P" || q.get("type") === "S" ? q.get("type") : null;
  const days = q.get("days") === "all" ? null : intParam(q.get("days"), 365, 7, 3650);
  const sort = { politicians: "c.politicians DESC, c.start_date DESC", return: "avg_return DESC",
    volume: "c.volume DESC" }[q.get("sort")] ?? "c.start_date DESC";
  const rows = await all(
    db,
    `SELECT c.group_key, c.ticker, COALESCE(s.name, ss.issuer_name) AS name, c.transaction_type, c.start_date, c.end_date,
            c.politicians, c.trades, c.volume, c.names,
            AVG(r.roi_pct) AS avg_roi,
            AVG(r.directional_roi_pct) AS avg_return,
            ss.status AS stock_status, ss.reason AS stock_reason
     FROM agg_common_trades c
     LEFT JOIN agg_common_trade_members m ON m.group_key = c.group_key
     LEFT JOIN trade_returns r ON r.trade_id = m.trade_id
     LEFT JOIN stocks s ON s.ticker = c.ticker
     LEFT JOIN stock_status ss ON ss.ticker = c.ticker
     WHERE (?1 IS NULL OR c.transaction_type = ?1)
       AND c.politicians >= ?2
       AND (?3 IS NULL OR c.start_date >= date('now', '-' || ?3 || ' days'))
     GROUP BY c.group_key
     ORDER BY ${sort}
     LIMIT ?4`,
    type,
    intParam(q.get("min"), 2, 2, 50),
    days,
    intParam(q.get("limit"), 100, 1, 500),
  );
  return parseJson(rows, "names");
}

// (g) One politician: profile, committees, stats, open positions and trades.
// `id` is a bioguide id or a name as filed (for former members).
async function politician(db, id) {
  const p = await db
    .prepare(
      `SELECT bioguide_id, full_name, party, state, district, chamber FROM politicians
       WHERE bioguide_id = ?1 OR full_name = ?1
          OR bioguide_id = (SELECT bioguide_id FROM trades WHERE politician_name = ?1 AND bioguide_id IS NOT NULL LIMIT 1)
       LIMIT 1`,
    )
    .bind(id)
    .first();
  const key = p?.bioguide_id ?? id;
  // Trades are matched by bioguide id when known, else by the filed name.
  const filter = p ? "t.bioguide_id = ?1" : "t.bioguide_id IS NULL AND t.politician_name = ?1";
  const [committees, stats, holdings, trades] = await Promise.all([
    p
      ? all(db, `SELECT c.code, c.name, c.parent_code, m.title, m.is_leader, m.is_ranking FROM committee_memberships m
                 JOIN committees c ON c.code = m.committee_code WHERE m.bioguide_id = ?
                 ORDER BY m.is_leader DESC, m.is_ranking DESC, c.parent_code IS NOT NULL, c.name`, key)
      : [],
    all(db, `SELECT window, trades, avg_roi, weighted_roi, win_rate, volume FROM agg_leaderboard WHERE id = ?`, key),
    all(db, `SELECT h.ticker, COALESCE(s.name, ss.issuer_name) AS name, h.purchase_date, h.days_held,
                    ss.status AS stock_status, ss.reason AS stock_reason
             FROM holdings_detail h LEFT JOIN stocks s ON s.ticker = h.ticker
             LEFT JOIN stock_status ss ON ss.ticker = h.ticker
             WHERE h.is_open AND ${p ? "h.bioguide_id = ?1" : "h.bioguide_id IS NULL AND h.politician_name = ?1"}
             ORDER BY h.purchase_date DESC LIMIT 300`, key),
    all(db, `SELECT t.trade_id, t.transaction_date, t.disclosure_date, t.transaction_type, t.is_partial, t.owner,
                    t.ticker, COALESCE(s.name, t.asset_name) AS name, t.asset_type, t.amount_min, t.amount_max,
                    r.roi_pct, r.directional_roi_pct, ss.status AS stock_status, ss.reason AS stock_reason,
                    t.politician_name
             FROM trades t LEFT JOIN stocks s ON s.ticker = t.ticker
             LEFT JOIN trade_returns r ON r.trade_id = t.trade_id
             LEFT JOIN stock_status ss ON ss.ticker = t.ticker
             WHERE ${filter}
             ORDER BY t.transaction_date DESC LIMIT 1000`, key),
  ]);
  if (!p && trades.length === 0) return null;
  return {
    id: key,
    name: p?.full_name ?? trades[0]?.politician_name ?? id,
    party: p?.party ?? null,
    state: p?.state ?? null,
    district: p?.district ?? null,
    chamber: p?.chamber ?? null,
    current_member: Boolean(p),
    committees,
    stats: Object.fromEntries(stats.map((x) => [x.window, x])),
    holdings,
    trades,
  };
}

async function summary(db) {
  return db
    .prepare(
      `SELECT (SELECT COUNT(*) FROM trades) AS trades,
              (SELECT COUNT(DISTINCT COALESCE(bioguide_id, politician_name)) FROM trades) AS politicians,
              (SELECT COUNT(DISTINCT ticker) FROM trades) AS tickers,
              (SELECT MAX(disclosure_date) FROM trades) AS latest_disclosure,
              (SELECT MAX(last_date) FROM stocks) AS prices_as_of`,
    )
    .first();
}

// Small per-isolate cache: the data changes once a day, so identical API
// requests within a couple of minutes are served from memory instead of D1.
// (Cloudflare's edge cache is not available on *.workers.dev addresses.)
const CACHE_MS = 2 * 60 * 1000;
const CACHE_MAX = 300;
const cache = new Map();

export async function handleApi(url, env) {
  const cacheable = !url.pathname.startsWith("/api/runs");
  const key = url.pathname + url.search;
  if (cacheable) {
    const hit = cache.get(key);
    if (hit && Date.now() - hit.at < CACHE_MS) {
      return new Response(hit.body, { headers: { "Content-Type": "application/json", "Cache-Control": "public, max-age=300", "X-Cache": "HIT" } });
    }
  }
  const res = await handleApiUncached(url, env);
  if (cacheable && res.ok) {
    const body = await res.clone().text();
    if (cache.size >= CACHE_MAX) cache.delete(cache.keys().next().value);
    cache.set(key, { at: Date.now(), body });
  }
  return res;
}

async function handleApiUncached(url, env) {
  const db = env.DB;
  const q = url.searchParams;
  const path = url.pathname.replace(/^\/api\/?/, "");
  try {
    let body;
    if (path === "summary") body = await summary(db);
    else if (path === "popular") body = await popular(db, q);
    else if (path === "movers") body = await movers(db, q);
    else if (path === "committees") body = await committees(db);
    else if (path.startsWith("committees/")) {
      body = await committee(db, decodeURIComponent(path.slice("committees/".length)), q);
      if (!body) return Response.json({ error: "unknown committee" }, { status: 404 });
    } else if (path === "leaderboard") {
      const w = q.get("window");
      body = await leaderboard(
        db,
        w === "6" || w === "12" ? w : "all",
        intParam(q.get("min_trades"), 3, 1, 100),
        intParam(q.get("limit"), 50, 1, 200),
      );
    } else if (path === "portfolio") body = await portfolio(db, q);
    else if (path === "runs") body = await runs(db, q);
    else if (path === "delisted") body = await delisted(db);
    else if (path === "common") body = await common(db, q);
    else if (path.startsWith("politicians/")) {
      body = await politician(db, decodeURIComponent(path.slice("politicians/".length)));
      if (!body) return Response.json({ error: "no such politician" }, { status: 404 });
    }
    else if (path.startsWith("runs/")) {
      body = await run(db, decodeURIComponent(path.slice("runs/".length)), q);
      if (!body) return Response.json({ error: "no runs yet" }, { status: 404 });
      return Response.json(body, { headers: { "Cache-Control": "no-store" } });
    }
    else return Response.json({ error: "not found" }, { status: 404 });
    const cache = path === "runs" ? "no-store" : "public, max-age=300";
    return Response.json(body, { headers: { "Cache-Control": cache } });
  } catch (e) {
    console.error(e);
    // Include the database's reason (e.g. a D1 limit) so failures can be diagnosed.
    const reason = String(e?.cause?.message ?? e?.message ?? e).slice(0, 300);
    return Response.json({ error: `query failed: ${reason}` }, { status: 500 });
  }
}
