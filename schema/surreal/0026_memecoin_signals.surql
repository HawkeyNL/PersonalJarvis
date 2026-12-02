BEGIN TRANSACTION;
-- Copy wallets, trend inputs and rug checks for the memecoin PAPER trader.
-- Paper only, like 0014: no row here is an order, an intent to execute or a
-- limit. Additive: rows written before 0026 stay valid, and an older Core
-- never writes or selects the new fields or tables.

-- Wallets the copy strategy may follow, keyed by their base58 address. A
-- dropped wallet names why. An owner's disable holds until the owner enables
-- it again. Stats cover the scoring window and are NONE until scored; money
-- is a decimal string, returns and lateness are basis points.
DEFINE TABLE IF NOT EXISTS memecoin_copy_wallets SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON memecoin_copy_wallets TYPE string ASSERT record::id($value) = /^[1-9A-HJ-NP-Za-km-z]{32,44}$/;
DEFINE FIELD source ON memecoin_copy_wallets TYPE string ASSERT $value IN ['owner', 'discovered'];
DEFINE FIELD status ON memecoin_copy_wallets TYPE string ASSERT $value IN ['candidate', 'probation', 'followed', 'dropped'] AND ($value = 'dropped') = (drop_reason != NONE);
DEFINE FIELD disabled_by_owner ON memecoin_copy_wallets TYPE bool;
DEFINE FIELD drop_reason ON memecoin_copy_wallets TYPE option<string> ASSERT $value = NONE OR $value IN ['drawdown', 'losing_streak', 'rug_exposure', 'front_runs_copiers', 'too_fast', 'inactive', 'clustered', 'claude_review'];
DEFINE FIELD score ON memecoin_copy_wallets TYPE option<string> ASSERT $value = NONE OR $value = /^-?[0-9]{1,20}(\.[0-9]{1,28})?$/;
DEFINE FIELD round_trips ON memecoin_copy_wallets TYPE int ASSERT $value >= 0 AND $value <= 1000000;
DEFINE FIELD mints ON memecoin_copy_wallets TYPE int ASSERT $value >= 0 AND $value <= 1000000;
DEFINE FIELD active_days ON memecoin_copy_wallets TYPE int ASSERT $value >= 0 AND $value <= 366;
DEFINE FIELD losing_streak ON memecoin_copy_wallets TYPE int ASSERT $value >= 0 AND $value <= 1000000;
DEFINE FIELD shadow_signals ON memecoin_copy_wallets TYPE int ASSERT $value >= 0 AND $value <= 1000000;
DEFINE FIELD median_hold_secs ON memecoin_copy_wallets TYPE option<int> ASSERT $value = NONE OR ($value >= 0 AND $value <= 100000000);
DEFINE FIELD median_return_bps ON memecoin_copy_wallets TYPE option<int> ASSERT $value = NONE OR ($value >= -10000 AND $value <= 100000000);
DEFINE FIELD median_lateness_bps ON memecoin_copy_wallets TYPE option<int> ASSERT $value = NONE OR ($value >= -10000 AND $value <= 100000000);
DEFINE FIELD net_pnl_usd ON memecoin_copy_wallets TYPE option<string> ASSERT $value = NONE OR $value = /^-?[0-9]{1,20}(\.[0-9]{1,28})?$/;
DEFINE FIELD max_drawdown_usd ON memecoin_copy_wallets TYPE option<string> ASSERT $value = NONE OR $value = /^[0-9]{1,20}(\.[0-9]{1,28})?$/;
DEFINE FIELD profit_factor ON memecoin_copy_wallets TYPE option<string> ASSERT $value = NONE OR $value = /^[0-9]{1,20}(\.[0-9]{1,28})?$/;
DEFINE FIELD last_trade_at ON memecoin_copy_wallets TYPE option<datetime>;
DEFINE FIELD scored_at ON memecoin_copy_wallets TYPE option<datetime>;
DEFINE FIELD changed_at ON memecoin_copy_wallets TYPE datetime;
DEFINE FIELD changed_by ON memecoin_copy_wallets TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 64;
DEFINE INDEX IF NOT EXISTS memecoin_copy_wallets_id ON memecoin_copy_wallets FIELDS id UNIQUE;

-- One swap of a copy wallet and what paper did with it. A skipped signal
-- names why; `fill_at` and our price are NONE when nothing was quoted.
-- Lateness is our price against the leader's, in basis points. Exactly an
-- entered signal names its paper trip: the trip a buy opened or a sell
-- (`leader_exit`) closed; shadow and skipped signals never do. Pruned after
-- 90 days.
DEFINE TABLE IF NOT EXISTS memecoin_copy_signals SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD id ON memecoin_copy_signals TYPE string;
DEFINE FIELD wallet ON memecoin_copy_signals TYPE string ASSERT $value = /^[1-9A-HJ-NP-Za-km-z]{32,44}$/;
DEFINE FIELD mint ON memecoin_copy_signals TYPE string ASSERT $value = /^[1-9A-HJ-NP-Za-km-z]{32,44}$/;
DEFINE FIELD side ON memecoin_copy_signals TYPE string ASSERT $value IN ['buy', 'sell'];
DEFINE FIELD leader_signature ON memecoin_copy_signals TYPE string ASSERT $value = /^[1-9A-HJ-NP-Za-km-z]{64,88}$/;
DEFINE FIELD slot ON memecoin_copy_signals TYPE int ASSERT $value >= 0;
DEFINE FIELD leader_at ON memecoin_copy_signals TYPE datetime;
DEFINE FIELD detected_at ON memecoin_copy_signals TYPE datetime;
DEFINE FIELD fill_at ON memecoin_copy_signals TYPE option<datetime>;
DEFINE FIELD leader_price_usd ON memecoin_copy_signals TYPE string ASSERT $value = /^[0-9]{1,20}(\.[0-9]{1,28})?$/;
DEFINE FIELD our_price_usd ON memecoin_copy_signals TYPE option<string> ASSERT $value = NONE OR $value = /^[0-9]{1,20}(\.[0-9]{1,28})?$/;
DEFINE FIELD lateness_bps ON memecoin_copy_signals TYPE option<int> ASSERT $value = NONE OR ($value >= -10000 AND $value <= 100000000);
DEFINE FIELD outcome ON memecoin_copy_signals TYPE string ASSERT $value IN ['entered', 'shadow', 'skipped'] AND ($value = 'skipped') = (skip_reason != NONE) AND ($value = 'entered') = (trip_id != NONE);
DEFINE FIELD skip_reason ON memecoin_copy_signals TYPE option<string> ASSERT $value = NONE OR $value IN ['price_ran', 'stale', 'leader_already_out', 'small_leader', 'queue_full', 'filter', 'caps', 'paused', 'disabled'];
DEFINE FIELD trip_id ON memecoin_copy_signals TYPE option<string> ASSERT $value = NONE OR (string::len($value) >= 1 AND string::len($value) <= 64);
DEFINE FIELD strategy_version ON memecoin_copy_signals TYPE int ASSERT $value >= 1;
DEFINE INDEX IF NOT EXISTS memecoin_copy_signals_id ON memecoin_copy_signals FIELDS id UNIQUE;
DEFINE INDEX IF NOT EXISTS memecoin_copy_signals_wallet_at ON memecoin_copy_signals FIELDS wallet, detected_at;
DEFINE INDEX IF NOT EXISTS memecoin_copy_signals_detected ON memecoin_copy_signals FIELDS detected_at;

-- New strategy families, exits and filter reasons. Widening an ASSERT keeps
-- every stored value valid; no index changes.
DEFINE FIELD OVERWRITE family ON memecoin_strategy_versions TYPE option<string> ASSERT $value = NONE OR ($value IN ['a', 'b', 'c', 'copy', 'trend'] AND strategy_id != NONE);
DEFINE FIELD OVERWRITE exit_reason ON memecoin_paper_trips TYPE option<string> ASSERT $value = NONE OR $value IN ['liquidity_drop', 'stop_loss', 'take_profit', 'time_stop', 'trailing_stop', 'agent_exit', 'leader_exit', 'rug_exit'];
DEFINE FIELD OVERWRITE reason ON memecoin_candidates TYPE option<string> ASSERT $value = NONE OR $value IN ['data_unavailable', 'stale_snapshot', 'invalid_snapshot', 'denied', 'mint_authority_active', 'freeze_authority_active', 'unknown_extension', 'extension_not_allowed', 'extension_authority_active', 'lp_not_secured', 'lp_unlocks_too_soon', 'liquidity_too_low', 'pool_too_young', 'holder_concentration_too_high', 'no_sell_route', 'sell_impact_too_high', 'creator_holds_too_much', 'bundled_launch', 'creator_selling'];

-- Hourly activity for the trend signal, and the creator for the rug checks.
-- Rows written before 0026 have none.
DEFINE FIELD IF NOT EXISTS volume_1h_usd ON memecoin_observations TYPE option<string> ASSERT $value = NONE OR $value = /^[0-9]{1,20}(\.[0-9]{1,28})?$/;
DEFINE FIELD IF NOT EXISTS buys_1h ON memecoin_observations TYPE option<int> ASSERT $value = NONE OR ($value >= 0 AND $value <= 100000000);
DEFINE FIELD IF NOT EXISTS sells_1h ON memecoin_observations TYPE option<int> ASSERT $value = NONE OR ($value >= 0 AND $value <= 100000000);
DEFINE FIELD IF NOT EXISTS creator ON memecoin_universe TYPE option<string> ASSERT $value = NONE OR $value = /^[1-9A-HJ-NP-Za-km-z]{32,44}$/;

UPDATE schema_version:baseline SET version = 26, applied_at = time::now();
COMMIT TRANSACTION;
