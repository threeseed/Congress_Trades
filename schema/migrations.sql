-- Columns added to tables after they were first created. Run before schema.sql,
-- one statement per line; "duplicate column" (already applied) and "no such
-- table" (new database: schema.sql creates it with the column) are ignored.
-- Used by cloudflare/d1.sh and by `congress_trades init-db`.
ALTER TABLE holding_periods ADD COLUMN ticker TEXT;
ALTER TABLE holding_periods ADD COLUMN bioguide_id TEXT;
ALTER TABLE holding_periods ADD COLUMN politician_name TEXT;
