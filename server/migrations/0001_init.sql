-- Hosted storage, Stripe subscriptions, free-tier accounting, and hosted remote MCP tables.
-- Idempotent so both fresh installs and existing production databases migrate cleanly.

CREATE TABLE IF NOT EXISTS subscribers (
	id TEXT PRIMARY KEY,
	customer TEXT NOT NULL,
	subscription TEXT NOT NULL,
	status TEXT NOT NULL,
	until INTEGER NOT NULL,
	plan TEXT
);
CREATE INDEX IF NOT EXISTS subscribers_subscription ON subscribers (subscription);

CREATE TABLE IF NOT EXISTS storage (
	subscriber TEXT PRIMARY KEY,
	bucket TEXT NOT NULL,
	key TEXT NOT NULL,
	previous TEXT,
	ended INTEGER NOT NULL,
	account TEXT,
	sealed TEXT,
	overdrawn INTEGER NOT NULL DEFAULT 0,
	record TEXT,
	rotated_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS storage_account ON storage (account);
CREATE INDEX IF NOT EXISTS storage_bucket ON storage (bucket);
CREATE INDEX IF NOT EXISTS storage_ended ON storage (ended) WHERE ended > 0;

CREATE TABLE IF NOT EXISTS free_given (
	address TEXT NOT NULL,
	at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS free_given_address ON free_given (address, at);
CREATE INDEX IF NOT EXISTS free_given_at ON free_given (at);

CREATE TABLE IF NOT EXISTS mcp_clients (
	client_id TEXT PRIMARY KEY,
	client_name TEXT NOT NULL,
	redirect_uris TEXT NOT NULL,
	token_endpoint_auth_method TEXT NOT NULL,
	client_secret_hash TEXT,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS mcp_codes (
	id TEXT PRIMARY KEY,
	code_hash TEXT NOT NULL,
	client_id TEXT NOT NULL,
	client_name TEXT NOT NULL,
	redirect_uri TEXT NOT NULL,
	code_challenge TEXT NOT NULL,
	scope TEXT NOT NULL,
	account_hash TEXT NOT NULL,
	server_half TEXT NOT NULL,
	folders TEXT NOT NULL,
	read_only INTEGER NOT NULL,
	expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS mcp_codes_expires ON mcp_codes (expires_at);

CREATE TABLE IF NOT EXISTS mcp_tokens (
	id TEXT PRIMARY KEY,
	account_hash TEXT NOT NULL,
	client_id TEXT NOT NULL,
	client_name TEXT NOT NULL,
	server_half TEXT NOT NULL,
	access_hash TEXT NOT NULL,
	refresh_hash TEXT,
	folders TEXT NOT NULL,
	read_only INTEGER NOT NULL,
	access_expires_at INTEGER NOT NULL,
	refresh_expires_at INTEGER NOT NULL,
	created_at INTEGER NOT NULL,
	last_used_at INTEGER NOT NULL,
	revoked INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS mcp_tokens_account ON mcp_tokens (account_hash, revoked);

CREATE TABLE IF NOT EXISTS mcp_pairings (
	id TEXT PRIMARY KEY,
	poll_token_hash TEXT NOT NULL,
	purpose TEXT NOT NULL,
	client_id TEXT NOT NULL,
	client_name TEXT NOT NULL,
	redirect_uri TEXT NOT NULL,
	code_challenge TEXT NOT NULL,
	state TEXT NOT NULL,
	scope TEXT NOT NULL,
	folders TEXT NOT NULL,
	read_only INTEGER NOT NULL,
	status TEXT NOT NULL,
	public_key TEXT,
	wrapped_result TEXT,
	expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS mcp_pairings_expires ON mcp_pairings (expires_at);

CREATE TABLE IF NOT EXISTS mcp_preview_usage (
	account_hash TEXT PRIMARY KEY,
	calls INTEGER NOT NULL DEFAULT 0,
	updated_at INTEGER NOT NULL
);
