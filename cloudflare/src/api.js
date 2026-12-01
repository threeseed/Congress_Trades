// Read-only JSON API over the Congress Trades database, used by the browsing UI.

import postgres from "postgres";

// Amount midpoint, used to weight trades by size (ranges like $1,001-$15,000).
const WEIGHT = `COALESCE((t.amount_min + COALESCE(t.amount_max, t.amount_min)) / 2, 1)::float8`;
const WHO = `COALESCE(t.bioguide_id, t.politician_name)`;
const NAME = `COALESCE(p.full_name, t.politician_name)`;

const PERIODS = new Set(["1d", "1w", "2w", "1m", "3m", "6m", "1y", "5y", "10y"]);

// Prefer the Hyperdrive pool (which handles TLS to the origin); fall back to
// a direct connection with DATABASE_URL.
function db(env) {
  const hyperdrive = env.HYPERDRIVE?.connectionString;
  const url = hyperdrive ?? env.DATABASE_URL;
  return postgres(url, {
    max: 5,
    fetch_types: false,
    prepare: false,
    ssl: hyperdrive || url.includes("sslmode=disable") ? false : "require",
  });
}

const intParam = (v, def, min, max) => {
  const n = Number.parseInt(v ?? "", 10);
  return Number.isFinite(n) ? Math.min(Math.max(n, min), max) : def;
};

// (a) Most popular currently-held stocks across politicians.
async function popular(sql, q) {
  const limit = intParam(q.get("limit"), 25, 1, 100);
  return sql.unsafe(
    `SELECT h.ticker, s.name, COUNT(DISTINCT COALESCE(h.bioguide_id, h.politician_name))::int AS holders,
            COUNT(*)::int AS open_positions, ROUND(AVG(h.days_held))::int AS avg_days_held,
            to_jsonb((array_agg(DISTINCT h.politician_name))[1:6]) AS politicians,
            lb.change_pct::float8 AS change_1y
     FROM holdings_detail h
     LEFT JOIN stocks s ON s.ticker = h.ticker
     LEFT JOIN stock_price_lookbacks lb ON lb.ticker = h.ticker AND lb.period = '1y'
     WHERE h.is_open
     GROUP BY h.ticker, s.name, lb.change_pct
     ORDER BY holders DESC, open_positions DESC
     LIMIT $1`,
    [limit],
  );
}

// (b) Biggest movers over a look-back period, with who held / traded them.
async function movers(sql, q) {
  const period = PERIODS.has(q.get("period")) ? q.get("period") : "1y";
  const dir = q.get("dir") === "down" ? "ASC" : "DESC";
  const limit = intParam(q.get("limit"), 15, 1, 100);
  return sql.unsafe(
    `SELECT lb.ticker, s.name, lb.change_pct::float8 AS change_pct, lb.close::float8 AS from_price,
            lb.price_date, lb.as_of,
            (SELECT to_jsonb(array_agg(DISTINCT h.politician_name)) FROM holdings_detail h
              WHERE h.ticker = lb.ticker AND h.is_open) AS holding,
            (SELECT to_jsonb(array_agg(DISTINCT h.politician_name)) FROM holdings_detail h
              WHERE h.ticker = lb.ticker AND NOT h.is_open) AS previously_held
     FROM stock_price_lookbacks lb
     JOIN stocks s ON s.ticker = lb.ticker
     WHERE lb.period = $1 AND lb.change_pct IS NOT NULL
     ORDER BY lb.change_pct ${dir}
     LIMIT $2`,
    [period, limit],
  );
}

// (c) Committees: top held stocks per committee (overview).
async function committees(sql) {
  return sql.unsafe(
    `WITH held AS (
       SELECT m.committee_code, h.ticker, COUNT(DISTINCT h.bioguide_id)::int AS holders
       FROM committee_memberships m
       JOIN holdings_detail h ON h.bioguide_id = m.bioguide_id AND h.is_open
       GROUP BY m.committee_code, h.ticker),
     ranked AS (
       SELECT *, ROW_NUMBER() OVER (PARTITION BY committee_code ORDER BY holders DESC, ticker) AS rn FROM held),
     recent AS (
       SELECT m.committee_code,
              COUNT(*) FILTER (WHERE t.transaction_type = 'P')::int AS buys_90d,
              COUNT(*) FILTER (WHERE t.transaction_type = 'S')::int AS sells_90d
       FROM committee_memberships m
       JOIN trades t ON t.bioguide_id = m.bioguide_id
       WHERE t.transaction_date >= CURRENT_DATE - 90
       GROUP BY m.committee_code)
     SELECT c.code, c.name, c.chamber, c.parent_code,
            (SELECT p.full_name FROM committee_memberships m JOIN politicians p USING (bioguide_id)
              WHERE m.committee_code = c.code AND m.is_leader LIMIT 1) AS chair,
            COALESCE(json_agg(json_build_object('ticker', r.ticker, 'holders', r.holders) ORDER BY r.rn)
                     FILTER (WHERE r.rn <= 5), '[]') AS top_stocks,
            COALESCE(MAX(rc.buys_90d), 0) AS buys_90d, COALESCE(MAX(rc.sells_90d), 0) AS sells_90d
     FROM committees c
     LEFT JOIN ranked r ON r.committee_code = c.code
     LEFT JOIN recent rc ON rc.committee_code = c.code
     GROUP BY c.code, c.name, c.chamber, c.parent_code
     ORDER BY (c.parent_code IS NOT NULL), c.chamber, c.name`,
  );
}

// (c) One committee: members, top held stocks, recent purchases and sales.
async function committee(sql, code, q) {
  const days = intParam(q.get("days"), 90, 7, 3650);
  const [info] = await sql.unsafe(`SELECT code, name, chamber, parent_code FROM committees WHERE code = $1`, [code]);
  if (!info) return null;
  const members = await sql.unsafe(
    `SELECT p.bioguide_id, p.full_name, p.party, p.state, m.title, m.is_leader, m.is_ranking,
            (SELECT COUNT(*)::int FROM trades t WHERE t.bioguide_id = p.bioguide_id) AS trades
     FROM committee_memberships m JOIN politicians p USING (bioguide_id)
     WHERE m.committee_code = $1
     ORDER BY m.is_leader DESC, m.is_ranking DESC, m.rank NULLS LAST`,
    [code],
  );
  const held = await sql.unsafe(
    `SELECT h.ticker, s.name, COUNT(DISTINCT h.bioguide_id)::int AS holders,
            to_jsonb(array_agg(DISTINCT h.politician_name)) AS politicians
     FROM committee_memberships m
     JOIN holdings_detail h ON h.bioguide_id = m.bioguide_id AND h.is_open
     LEFT JOIN stocks s ON s.ticker = h.ticker
     WHERE m.committee_code = $1
     GROUP BY h.ticker, s.name ORDER BY holders DESC, h.ticker LIMIT 20`,
    [code],
  );
  const recent = await sql.unsafe(
    `SELECT t.trade_id, t.transaction_type, t.transaction_date, t.disclosure_date, t.ticker,
            COALESCE(s.name, t.asset_name) AS name, ${NAME} AS politician,
            t.amount_min::float8, t.amount_max::float8, r.roi_pct::float8
     FROM committee_memberships m
     JOIN trades t ON t.bioguide_id = m.bioguide_id
     LEFT JOIN politicians p ON p.bioguide_id = t.bioguide_id
     LEFT JOIN stocks s ON s.ticker = t.ticker
     LEFT JOIN trade_returns r ON r.trade_id = t.trade_id
     WHERE m.committee_code = $1 AND t.transaction_type IN ('P', 'S')
       AND t.transaction_date >= CURRENT_DATE - $2::int
     ORDER BY t.transaction_date DESC LIMIT 100`,
    [code, days],
  );
  return {
    ...info,
    members,
    held,
    purchases: recent.filter((r) => r.transaction_type === "P"),
    sales: recent.filter((r) => r.transaction_type === "S"),
  };
}

// (d) Leaderboard by size-weighted directional ROI of trades disclosed in the window.
function leaderboardQuery(months, minTrades, limit) {
  return [
    `SELECT ${WHO} AS id, MAX(${NAME}) AS name, MAX(p.party) AS party, MAX(p.state) AS state,
            MAX(COALESCE(p.chamber, t.chamber)) AS chamber,
            COUNT(*)::int AS trades,
            AVG(r.directional_roi_pct)::float8 AS avg_roi,
            (SUM(r.directional_roi_pct * ${WEIGHT}) / SUM(${WEIGHT}))::float8 AS weighted_roi,
            (COUNT(*) FILTER (WHERE r.directional_roi_pct > 0)::float8 / COUNT(*)) AS win_rate,
            SUM(${WEIGHT})::float8 AS volume
     FROM trades t
     JOIN trade_returns r ON r.trade_id = t.trade_id
     LEFT JOIN politicians p ON p.bioguide_id = t.bioguide_id
     WHERE t.transaction_type IN ('P', 'S')
       AND ($1::int IS NULL OR t.disclosure_date >= CURRENT_DATE - make_interval(months => $1::int))
     GROUP BY ${WHO}
     HAVING COUNT(*) >= $2
     ORDER BY weighted_roi DESC
     LIMIT $3`,
    [months, minTrades, limit],
  ];
}

async function leaderboard(sql, q) {
  const w = q.get("window");
  const months = w === "6" ? 6 : w === "12" ? 12 : null;
  const minTrades = intParam(q.get("min_trades"), 3, 1, 100);
  return sql.unsafe(...leaderboardQuery(months, minTrades, intParam(q.get("limit"), 50, 1, 200)));
}

// (e) Recommended portfolio: stocks the top politicians bought recently and
// still hold, scored by the buyer's track record, recency and price momentum.
async function portfolio(sql, q) {
  const leaders = intParam(q.get("leaders"), 10, 1, 50);
  const size = intParam(q.get("size"), 10, 1, 30);
  const [lbSql, lbParams] = leaderboardQuery(null, 5, leaders);
  const top = (await sql.unsafe(lbSql, lbParams)).filter((l) => l.weighted_roi > 0);
  if (top.length === 0) return { leaders: [], picks: [] };
  const picks = await sql.unsafe(
    `WITH leaders AS (
       SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(id text, name text, weighted_roi float8)),
     buys AS (
       SELECT t.ticker, l.name, l.weighted_roi, t.disclosure_date
       FROM trades t
       JOIN leaders l ON l.id = ${WHO}
       JOIN holding_periods h ON h.purchase_trade_id = t.trade_id AND h.is_open
       WHERE t.transaction_type = 'P' AND t.disclosure_date >= CURRENT_DATE - 180),
     scored AS (
       SELECT ticker,
              SUM(weighted_roi * EXP(-(CURRENT_DATE - disclosure_date) / 90.0)) AS conviction,
              to_jsonb(array_agg(DISTINCT name)) AS backers, MAX(disclosure_date) AS last_bought
       FROM buys GROUP BY ticker)
     SELECT sc.ticker, s.name, sc.backers, sc.last_bought,
            m.change_pct::float8 AS momentum_3m,
            (sc.conviction * (1 + GREATEST(LEAST(COALESCE(m.change_pct, 0), 50), -50) / 100))::float8 AS score
     FROM scored sc
     LEFT JOIN stocks s ON s.ticker = sc.ticker
     LEFT JOIN stock_price_lookbacks m ON m.ticker = sc.ticker AND m.period = '3m'
     WHERE COALESCE(m.change_pct, 0) > -20
     ORDER BY score DESC
     LIMIT $2`,
    [JSON.stringify(top.map(({ id, name, weighted_roi }) => ({ id, name, weighted_roi }))), size],
  );
  const total = picks.reduce((a, p) => a + Math.max(p.score, 0), 0);
  return {
    leaders: top,
    picks: picks.map((p) => ({ ...p, weight: total > 0 ? Math.max(p.score, 0) / total : 0 })),
  };
}

async function summary(sql) {
  const [s] = await sql.unsafe(
    `SELECT (SELECT COUNT(*) FROM trades)::int AS trades,
            (SELECT COUNT(DISTINCT COALESCE(bioguide_id, politician_name)) FROM trades)::int AS politicians,
            (SELECT COUNT(DISTINCT ticker) FROM trades)::int AS tickers,
            (SELECT MAX(disclosure_date) FROM trades) AS latest_disclosure,
            (SELECT MAX(as_of) FROM stock_price_lookbacks) AS prices_as_of`,
  );
  return s;
}

export async function handleApi(url, env) {
  const sql = db(env);
  const q = url.searchParams;
  const path = url.pathname.replace(/^\/api\/?/, "");
  try {
    let body;
    if (path === "summary") body = await summary(sql);
    else if (path === "popular") body = await popular(sql, q);
    else if (path === "movers") body = await movers(sql, q);
    else if (path === "committees") body = await committees(sql);
    else if (path.startsWith("committees/")) {
      body = await committee(sql, decodeURIComponent(path.slice("committees/".length)), q);
      if (!body) return Response.json({ error: "unknown committee" }, { status: 404 });
    } else if (path === "leaderboard") body = await leaderboard(sql, q);
    else if (path === "portfolio") body = await portfolio(sql, q);
    else return Response.json({ error: "not found" }, { status: 404 });
    return Response.json(body, { headers: { "Cache-Control": "public, max-age=300" } });
  } catch (e) {
    console.error(e);
    return Response.json({ error: "query failed" }, { status: 500 });
  } finally {
    await sql.end({ timeout: 1 });
  }
}
