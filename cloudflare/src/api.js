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

async function all(db, sql, ...params) {
  const { results } = await db.prepare(sql).bind(...params).all();
  return results;
}

// Parse JSON-array columns produced by json_group_array().
function parseJson(rows, ...cols) {
  for (const r of rows) for (const c of cols) if (typeof r[c] === "string") r[c] = JSON.parse(r[c]);
  return rows;
}

// (a) Most popular currently-held stocks across politicians.
async function popular(db, q) {
  const rows = await all(
    db,
    `SELECT h.ticker, COALESCE(s.name, ss.issuer_name, MAX(h.stock_name)) AS name,
            COUNT(DISTINCT COALESCE(h.bioguide_id, h.politician_name)) AS holders,
            COUNT(*) AS open_positions, CAST(ROUND(AVG(h.days_held)) AS INTEGER) AS avg_days_held,
            json_group_array(DISTINCT h.politician_name) AS politicians,
            lb.change_pct AS change_1y, ss.status AS stock_status, ss.reason AS stock_reason
     FROM holdings_detail h
     LEFT JOIN stocks s ON s.ticker = h.ticker
     LEFT JOIN stock_status ss ON ss.ticker = h.ticker
     LEFT JOIN stock_price_lookbacks lb ON lb.ticker = h.ticker AND lb.period = '1y'
     WHERE h.is_open
     GROUP BY h.ticker
     ORDER BY holders DESC, open_positions DESC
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
            (SELECT json_group_array(DISTINCT h.politician_name) FROM holdings_detail h
              WHERE h.ticker = lb.ticker AND h.is_open) AS holding,
            (SELECT json_group_array(DISTINCT h.politician_name) FROM holdings_detail h
              WHERE h.ticker = lb.ticker AND NOT h.is_open) AS previously_held
     FROM stock_price_lookbacks lb
     JOIN stocks s ON s.ticker = lb.ticker
     WHERE lb.period = ? AND lb.change_pct IS NOT NULL
     ORDER BY lb.change_pct ${dir}
     LIMIT ?`,
    period,
    intParam(q.get("limit"), 15, 1, 100),
  );
  return parseJson(rows, "holding", "previously_held");
}

// (c) Committees: top held stocks per committee (overview).
async function committees(db) {
  const rows = await all(
    db,
    `WITH held AS (
       SELECT m.committee_code, h.ticker, COUNT(DISTINCT h.bioguide_id) AS holders
       FROM committee_memberships m
       JOIN holdings_detail h ON h.bioguide_id = m.bioguide_id AND h.is_open
       GROUP BY m.committee_code, h.ticker),
     ranked AS (
       SELECT *, ROW_NUMBER() OVER (PARTITION BY committee_code ORDER BY holders DESC, ticker) AS rn FROM held),
     top AS (
       SELECT committee_code, json_group_array(json_object('ticker', ticker, 'holders', holders)) AS top_stocks
       FROM (SELECT * FROM ranked WHERE rn <= 5 ORDER BY committee_code, rn)
       GROUP BY committee_code),
     recent AS (
       SELECT m.committee_code,
              SUM(t.transaction_type = 'P') AS buys_90d,
              SUM(t.transaction_type = 'S') AS sells_90d
       FROM committee_memberships m
       JOIN trades t ON t.bioguide_id = m.bioguide_id
       WHERE t.transaction_date >= date('now', '-90 days')
       GROUP BY m.committee_code)
     SELECT c.code, c.name, c.chamber, c.parent_code,
            (SELECT p.full_name FROM committee_memberships m JOIN politicians p ON p.bioguide_id = m.bioguide_id
              WHERE m.committee_code = c.code AND m.is_leader LIMIT 1) AS chair,
            COALESCE(top.top_stocks, '[]') AS top_stocks,
            COALESCE(rc.buys_90d, 0) AS buys_90d, COALESCE(rc.sells_90d, 0) AS sells_90d
     FROM committees c
     LEFT JOIN top ON top.committee_code = c.code
     LEFT JOIN recent rc ON rc.committee_code = c.code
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
      `SELECT h.ticker, s.name, COUNT(DISTINCT h.bioguide_id) AS holders,
              json_group_array(DISTINCT h.politician_name) AS politicians,
              ss.status AS stock_status, ss.reason AS stock_reason
       FROM committee_memberships m
       JOIN holdings_detail h ON h.bioguide_id = m.bioguide_id AND h.is_open
       LEFT JOIN stocks s ON s.ticker = h.ticker
       LEFT JOIN stock_status ss ON ss.ticker = h.ticker
       WHERE m.committee_code = ?
       GROUP BY h.ticker ORDER BY holders DESC, h.ticker LIMIT 20`,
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

// (d) Leaderboard by size-weighted directional ROI of trades disclosed in the window.
function leaderboard(db, months, minTrades, limit) {
  return all(
    db,
    `SELECT ${WHO} AS id, MAX(${NAME}) AS name, MAX(p.party) AS party, MAX(p.state) AS state,
            MAX(COALESCE(p.chamber, t.chamber)) AS chamber,
            COUNT(*) AS trades,
            AVG(r.directional_roi_pct) AS avg_roi,
            SUM(r.directional_roi_pct * ${WEIGHT}) / SUM(${WEIGHT}) AS weighted_roi,
            CAST(SUM(r.directional_roi_pct > 0) AS REAL) / COUNT(*) AS win_rate,
            SUM(${WEIGHT}) AS volume
     FROM trades t
     JOIN trade_returns r ON r.trade_id = t.trade_id
     LEFT JOIN politicians p ON p.bioguide_id = t.bioguide_id
     WHERE t.transaction_type IN ('P', 'S')
       AND (?1 IS NULL OR t.disclosure_date >= date('now', '-' || ?1 || ' months'))
     GROUP BY ${WHO}
     HAVING COUNT(*) >= ?2
     ORDER BY weighted_roi DESC
     LIMIT ?3`,
    months,
    minTrades,
    limit,
  );
}

// (e) Recommended portfolio: stocks the top politicians bought recently and
// still hold, scored by the buyer's track record, recency and price momentum.
async function portfolio(db, q) {
  const size = intParam(q.get("size"), 10, 1, 30);
  const top = (await leaderboard(db, null, 5, intParam(q.get("leaders"), 10, 1, 50))).filter((l) => l.weighted_roi > 0);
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
            (SELECT COUNT(DISTINCT h.politician_name) FROM holdings_detail h WHERE h.ticker = ss.ticker AND h.is_open) AS holders
     FROM stock_status ss LEFT JOIN stocks s ON s.ticker = ss.ticker
     ORDER BY ss.status = 'delisted' DESC, ss.delisted_date DESC`,
  );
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

export async function handleApi(url, env) {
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
        w === "6" ? 6 : w === "12" ? 12 : null,
        intParam(q.get("min_trades"), 3, 1, 100),
        intParam(q.get("limit"), 50, 1, 200),
      );
    } else if (path === "portfolio") body = await portfolio(db, q);
    else if (path === "runs") body = await runs(db, q);
    else if (path === "delisted") body = await delisted(db);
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
    return Response.json({ error: "query failed" }, { status: 500 });
  }
}
