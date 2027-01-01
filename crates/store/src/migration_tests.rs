use super::*;
use crate::serde_bridge::{BindExt, TakeExt};
use std::env;
use surrealdb::opt::auth::Root;

/// `apply_baseline_schema` with the test line in the error, so a failing
/// migration path names itself.
macro_rules! migrate {
    ($db:expr) => {
        apply_baseline_schema(&$db)
            .await
            .map_err(|error| format!("migration at line {}: {error:?}", line!()))?
    };
}

#[tokio::test]
#[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
async fn account_migration_preserves_legacy_state_and_rejects_unknown_schema(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    crate::testing::use_scratch(
        &db,
        format!("migration_fixture_{}", uuid::Uuid::now_v7().simple()),
        "before",
    )
    .await?;
    apply_through_six(&db).await?;
    db.query("CREATE users:fixture SET id = 'fixture', display_name = 'Migration fixture', status = 'active', created_at = time::now(), updated_at = time::now();")
        .await?.check()?;
    migrate!(db);
    migrate!(db); // Idempotent startup, no duplicate data.
    let mut result = db.query("SELECT version FROM schema_version:baseline; SELECT VALUE display_name FROM users:fixture;").await?.check()?;
    let version: Option<SchemaVersion> = result.take_serde(0)?;
    let names: Vec<String> = result.take_serde(1)?;
    assert_eq!(version.unwrap().version, 28);
    assert_eq!(names, ["Migration fixture"]);
    // Cold on-disk rollback is tested against RocksDB by the deployment
    // fixture; WebSocket connections intentionally do not implement exports.
    crate::testing::use_scratch_db(&db, "from_seven").await?;
    apply_through_seven(&db).await?;
    migrate!(db); // Also support 7 -> 10 explicitly.
    crate::testing::use_scratch_db(&db, "from_eight").await?;
    apply_through_eight(&db).await?;
    migrate!(db);
    crate::testing::use_scratch_db(&db, "from_nine").await?;
    apply_through_nine(&db).await?;
    migrate!(db);
    crate::testing::use_scratch_db(&db, "from_eleven").await?;
    apply_through_eleven(&db).await?;
    migrate!(db);
    let from_eleven: Option<SchemaVersion> = db
        .query("SELECT version FROM schema_version:baseline")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(from_eleven.unwrap().version, 28);
    crate::testing::use_scratch_db(&db, "from_twelve").await?;
    apply_through_twelve(&db).await?;
    // A v12 pairing row has none of the new optional fields and stays valid.
    db.query("CREATE device_pairing_requests SET id = 'legacy', user_id = 'fixture', candidate_name = 'old', candidate_platform = 'ios', candidate_public_key = <bytes>'k', candidate_fingerprint = 'f', nonce = <bytes>'n', status = 'pending', created_at = time::now(), expires_at = time::now() + 5m;")
        .await?.check()?;
    migrate!(db);
    let mut from_twelve = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE candidate_ip = NONE FROM device_pairing_requests:legacy;")
        .await?
        .check()?;
    let from_twelve_version: Option<SchemaVersion> = from_twelve.take_serde(0)?;
    assert_eq!(from_twelve_version.unwrap().version, 28);
    let legacy_has_no_ip: Vec<bool> = from_twelve.take_serde(1)?;
    assert_eq!(legacy_has_no_ip, [true]);
    // The database bounds the new fields even if Core validation regressed.
    let too_long = db
        .query("UPDATE device_pairing_requests:legacy SET candidate_ip = $ip;")
        .bind_vars(("ip", "1".repeat(46)))
        .await?
        .check();
    assert!(too_long.is_err());
    db.query("UPDATE device_pairing_requests:legacy SET candidate_ip = '192.0.2.1', candidate_user_agent = 'ua', candidate_app_version = '0.1.14', candidate_model = 'Pixel 9';")
        .await?
        .check()?;
    crate::testing::use_scratch_db(&db, "from_ten").await?;
    apply_through_ten(&db).await?;
    // A pending v10 account action stays valid across the migration.
    db.query("CREATE account_actions SET id = 'legacy', user_id = 'fixture', device_id = 'd', action = 'password-set', target = 'fixture', nonce = <bytes>'n', verifier = NONE, created_at = time::now(), expires_at = time::now() + 5m, consumed_at = NONE;")
        .await?.check()?;
    assert!(db
        .query("CREATE account_actions SET id = 'early', user_id = 'fixture', device_id = 'e', action = 'password-reset', target = 'fixture', nonce = <bytes>'n', verifier = NONE, created_at = time::now(), expires_at = time::now() + 5m, consumed_at = NONE;")
        .await?
        .check()
        .is_err());
    migrate!(db);
    let mut migrated = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE action FROM account_actions:legacy;")
        .await?
        .check()?;
    let migrated_version: Option<SchemaVersion> = migrated.take_serde(0)?;
    assert_eq!(migrated_version.unwrap().version, 28);
    let legacy: Vec<String> = migrated.take_serde(1)?;
    assert_eq!(legacy, ["password-set"]);
    db.query("CREATE account_actions SET id = 'reset', user_id = 'fixture', device_id = 'e', action = 'password-reset', target = 'fixture', nonce = <bytes>'n', verifier = NONE, created_at = time::now(), expires_at = time::now() + 5m, consumed_at = NONE;")
        .await?.check()?;
    // The database itself allows one pending recovery per owner.
    let pending = "CREATE account_recoveries SET id = $id, user_id = 'fixture', device_id = 'd', slot = 'fixture', verifier = NONE, status = 'pending', created_at = time::now(), expires_at = time::now() + 15m, resolved_at = NONE;";
    db.query(pending)
        .bind_vars(("id", "first"))
        .await?
        .check()?;
    assert!(db
        .query(pending)
        .bind_vars(("id", "second"))
        .await?
        .check()
        .is_err());
    // One push target per device; malformed kinds, tokens and environments
    // are refused by the schema itself.
    let (token, other) = ("ab".repeat(32), "cd".repeat(32));
    let create = |device: &str, kind: &str, target: &str, env: &str| {
        format!("CREATE device_push_targets SET id = '{device}', device_id = '{device}', kind = '{kind}', target = '{target}', apns_env = '{env}', updated_at = time::now();")
    };
    db.query(create("d", "apns", &token, "sandbox"))
        .await?
        .check()?;
    for bad in [
        // A second row for the same device.
        create("e", "apns", &other, "sandbox").replace("device_id = 'e'", "device_id = 'd'"),
        // The same token on a second device.
        create("e", "apns", &token, "sandbox"),
        create("e", "fcm", &other, "sandbox"),
        create("e", "apns", &"ab".repeat(16), "sandbox"),
        create("e", "apns", &"ab".repeat(101), "sandbox"),
        create("e", "apns", &other, "development"),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    db.query(create("e", "apns", &other, "production"))
        .await?
        .check()?;
    crate::testing::use_scratch_db(&db, "from_thirteen").await?;
    apply_through_thirteen(&db).await?;
    migrate!(db);
    let from_thirteen: Option<SchemaVersion> = db
        .query("SELECT version FROM schema_version:baseline")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(from_thirteen.unwrap().version, 28);
    // The paper tables enforce their shape even if Core validation regressed.
    let (mint, other) = (
        "So11111111111111111111111111111111111111112",
        "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263",
    );
    let trip = |id: &str, mint: &str, extra: &str| {
        format!("CREATE memecoin_paper_trips SET id = '{id}', slot = '{mint}', mint = '{mint}', strategy_version = 1, status = 'open', tokens = '10.5', cost_usd = '25.01', entry_liquidity_usd = '50000', exit_failures = 0, opened_at = time::now(){extra};")
    };
    db.query(trip("a", mint, "")).await?.check()?;
    // Each case breaks exactly one rule.
    for bad in [
        // A second open trip for the same mint.
        trip("b", mint, ""),
        // Closed fields on an open trip.
        trip("c", other, ", usd_out = '1'"),
        // A float instead of a decimal string.
        trip("d", other, "").replace("tokens = '10.5'", "tokens = '1e5'"),
        // Not a base58 mint.
        trip("e", "not-a-mint-0OIl-not-a-mint-0OIl-x", ""),
        // A stuck trip with exit fields, and a negative failure count.
        trip("g", other, ", exit_reason = 'stop_loss'").replace("status = 'open'", "status = 'stuck'"),
        trip("h", other, "").replace("exit_failures = 0", "exit_failures = -1"),
        // A closed trip without its exit fields.
        trip("f", other, "").replace("status = 'open'", "status = 'closed'").replace(&format!("slot = '{other}'"), "slot = 'f'"),
        "CREATE memecoin_candidates SET id = 'y', mint = 'So11111111111111111111111111111111111111112', observed_at = time::now(), strategy_version = 1, reason = 'because';".to_string(),
        // A pause without its time.
        "CREATE memecoin_paper_control SET id = 'paper', paused = true, paused_by = 'd';".to_string(),
        "CREATE memecoin_paper_costs SET id = 'z', kind = 'refund', usd = '1', at = time::now(), strategy_version = 1;".to_string(),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    // A stuck position still holds its mint.
    db.query(trip("s", other, "").replace("status = 'open'", "status = 'stuck'"))
        .await?
        .check()?;
    assert!(db.query(trip("s2", other, "")).await?.check().is_err());
    db.query("UPDATE memecoin_paper_trips:a SET status = 'closed', slot = 'a', closed_at = time::now(), usd_out = '30', exit_fees_usd = '0.02', net_pnl_usd = '-0.03', exit_reason = 'take_profit';")
        .await?
        .check()?;
    // Closed, so the mint is free for a new position.
    db.query(trip("b", mint, "")).await?.check()?;
    db.query("CREATE memecoin_candidates SET id = 'r', mint = 'So11111111111111111111111111111111111111112', observed_at = time::now(), strategy_version = 1, reason = 'lp_not_secured', price_usd = '0.0001', liquidity_usd = NONE;")
        .await?
        .check()?;
    crate::testing::use_scratch_db(&db, "from_fourteen").await?;
    apply_through_fourteen(&db).await?;
    migrate!(db);
    let from_fourteen: Option<SchemaVersion> = db
        .query("SELECT version FROM schema_version:baseline")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(from_fourteen.unwrap().version, 28);
    // The IBKR read model enforces its shape even if Core validation regressed.
    let position = |id: &str, extra: &str| {
        format!("CREATE ibkr_positions SET id = '{id}', conid = {id}, symbol = 'VWCE', asset_class = 'STK', currency = 'EUR', quantity = '12.5', avg_cost = '101.25', last_price = '120', market_value = '1500', unrealized_pnl = '-3.5'{extra};")
    };
    db.query(position("1", "")).await?.check()?;
    db.query("UPSERT ibkr_portfolio:current SET id = 'current', as_of = time::now(), base_currency = 'EUR', net_liquidation = '2500.5', cash = '-1000', skipped_count = 2, skipped_positions = [{ symbol: 'AAPL', currency: 'USD' }, { symbol: 'NOCUR' }];")
        .await?
        .check()?;
    db.query("UPSERT ibkr_portfolio_history:⟨2026-11-01⟩ SET id = '2026-11-01', t = time::now(), value = '2500.5';")
        .await?
        .check()?;
    // Each case breaks exactly one rule.
    for bad in [
        // The same contract twice.
        position("1", "").replace("id = '1'", "id = '9'"),
        position("2", ", name = ''"),
        position("3", "").replace("asset_class = 'STK'", "asset_class = 'stk'"),
        position("4", "").replace("currency = 'EUR'", "currency = 'EURO'"),
        // A float instead of a decimal string.
        position("5", "").replace("quantity = '12.5'", "quantity = '1e5'"),
        position("6", "").replace("conid = 6", "conid = 0"),
        "UPSERT ibkr_portfolio:current SET base_currency = 'USD';".to_string(),
        "UPSERT ibkr_portfolio:current SET cash = '1,5';".to_string(),
        "UPSERT ibkr_portfolio:current SET skipped_count = -1;".to_string(),
        "UPSERT ibkr_portfolio:current SET skipped_positions = [{ symbol: 'AAPL', currency: 'usd' }];".to_string(),
        "UPSERT ibkr_portfolio:current SET skipped_positions = [{ symbol: '' }];".to_string(),
        format!("UPSERT ibkr_portfolio:current SET skipped_positions = [{}];", ["{ symbol: 'X' }"; 51].join(", ")),
        "CREATE ibkr_portfolio_history SET id = 'x', t = time::now(), value = 'NaN';".to_string(),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_fifteen").await?;
    apply_through_fifteen(&db).await?;
    // A v15 session has no password anchor and stays valid.
    let session = |id: &str, extra: &str| {
        format!("CREATE sessions SET id = '{id}', user_id = 'u', device_id = 'd', token_hash = <bytes>'{id}', created_at = time::now(), expires_at = time::now() + 7d{extra};")
    };
    db.query(session("legacy", "")).await?.check()?;
    migrate!(db);
    let mut from_fifteen = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE password_verified_at = NONE FROM sessions:legacy;")
        .await?
        .check()?;
    let from_fifteen_version: Option<SchemaVersion> = from_fifteen.take_serde(0)?;
    assert_eq!(from_fifteen_version.unwrap().version, 28);
    let legacy_has_no_anchor: Vec<bool> = from_fifteen.take_serde(1)?;
    assert_eq!(legacy_has_no_anchor, [true]);
    db.query(session(
        "anchored",
        ", password_verified_at = time::now(), password_revision = 'r'",
    ))
    .await?
    .check()?;
    // The anchor keeps its shape even if Core validation regressed.
    for bad in [
        session("bad_time", ", password_verified_at = 'yesterday'"),
        session(
            "bad_revision",
            &format!(", password_revision = '{}'", "r".repeat(65)),
        ),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_sixteen").await?;
    apply_through_sixteen(&db).await?;
    // A v16 strategy version and trips have none of the new fields.
    let version = |n: u32, extra: &str| {
        format!("CREATE memecoin_strategy_versions SET id = 'v{n}', version = {n}, params = '{{}}', created_at = time::now(){extra};")
    };
    db.query(version(1, "")).await?.check()?;
    db.query(trip("old", mint, "")).await?.check()?;
    db.query("UPDATE memecoin_paper_trips:old SET status = 'closed', slot = 'old', closed_at = time::now(), usd_out = '20', exit_fees_usd = '0.02', net_pnl_usd = '-5.03', exit_reason = 'time_stop';")
        .await?
        .check()?;
    db.query(trip("held", mint, "")).await?.check()?;
    migrate!(db);
    let mut from_sixteen = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE strategy_id = NONE AND family = NONE FROM memecoin_strategy_versions:v1;")
        .await?
        .check()?;
    let from_sixteen_version: Option<SchemaVersion> = from_sixteen.take_serde(0)?;
    assert_eq!(from_sixteen_version.unwrap().version, 28);
    let legacy_has_no_lineage: Vec<bool> = from_sixteen.take_serde(1)?;
    assert_eq!(legacy_has_no_lineage, [true]);
    // Legacy rows still pass every rule when they are written again.
    db.query("UPDATE memecoin_strategy_versions:v1 SET created_at = time::now(); UPDATE memecoin_paper_trips:old SET exit_failures = 0;")
        .await?
        .check()?;
    let lineage = ", strategy_id = 'momentum-a', family = 'a', author = 'claude'";
    db.query(version(
        2,
        &format!(
            "{lineage}, parent_version = 1, rationale = 'Tighter stop.', backtest = '{}'",
            r#"{"trades":3}"#
        ),
    ))
    .await?
    .check()?;
    let strategy = |id: &str, extra: &str| {
        format!("CREATE memecoin_strategies SET id = '{id}', active_version = 2, enabled = true, disabled_by_owner = false, changed_at = time::now(), changed_by = 'seed'{extra};")
    };
    db.query(strategy("momentum-a", "")).await?.check()?;
    let decision = |id: &str, extra: &str| {
        format!("CREATE memecoin_decisions SET id = '{id}', at = time::now(), call_id = 'call-1'{extra};")
    };
    db.query(decision("enter", &format!(", kind = 'enter', strategy_version = 2, mint = '{mint}', size_bps = 2500, reason_code = 'volume_spike', rationale = 'Volume rose.', model = 'claude-sonnet-4-5', input_tokens = 900, output_tokens = 120")))
        .await?
        .check()?;
    db.query(decision("down", ", kind = 'worker_unavailable'"))
        .await?
        .check()?;
    let observation = |id: &str, extra: &str| {
        format!("CREATE memecoin_observations SET id = '{id}', mint = '{mint}', at = time::now(), price_usd = '0.0001', liquidity_usd = '50000', daily = true{extra};")
    };
    db.query(observation("o1", "")).await?.check()?;
    let universe = |mint: &str, extra: &str| {
        format!("CREATE memecoin_universe SET id = '{mint}', mint = '{mint}', pool = '{other}', program = '{other}', migrated_at = time::now(){extra};")
    };
    db.query(universe(mint, "")).await?.check()?;
    db.query("UPDATE memecoin_paper_trips:held SET status = 'closed', slot = 'held', closed_at = time::now(), usd_out = '30', exit_fees_usd = '0.02', net_pnl_usd = '4.97', exit_reason = 'trailing_stop', peak_value_usd = '31.5';")
        .await?
        .check()?;
    // Each case breaks exactly one rule.
    for bad in [
        version(10, &lineage.replace("momentum-a", "Momentum_A")),
        version(11, &lineage.replace("'a'", "'d'")),
        // Lineage without a strategy, and a strategy without an author.
        version(12, ", family = 'a'"),
        version(18, ", parent_version = 1"),
        version(19, ", author = 'seed'"),
        version(20, ", rationale = 'r'"),
        version(21, ", backtest = '{}'"),
        version(22, &format!("{lineage}, backtest = '1'")),
        version(13, &lineage.replace(", author = 'claude'", "")),
        version(14, &format!("{lineage}, parent_version = 14")),
        version(15, &lineage.replace("'claude'", "'owner'")),
        version(16, &format!("{lineage}, rationale = '{}'", "r".repeat(601))),
        // 2050 characters, but 4098 bytes.
        version(
            17,
            &format!("{lineage}, backtest = '\"{}\"'", "é".repeat(2048)),
        ),
        // An owner's disable while enabled.
        strategy("b", "").replace("disabled_by_owner = false", "disabled_by_owner = true"),
        strategy("c", "").replace("'seed'", "''"),
        strategy("d", "").replace("active_version = 2", "active_version = 0"),
        strategy("Bad_Id", ""),
        decision("x1", ", kind = 'buy'"),
        decision("x2", &format!(", kind = 'enter', mint = '{mint}'")),
        decision("x3", ", kind = 'skip', size_bps = 100"),
        decision("x4", ", kind = 'exit'"),
        decision(
            "x5",
            &format!(", kind = 'enter', mint = '{mint}', size_bps = 10001"),
        ),
        decision("x6", ", kind = 'skip', reason_code = 'Not-Snake'"),
        decision(
            "x7",
            &format!(", kind = 'skip', rationale = '{}'", "r".repeat(301)),
        ),
        decision("x8", ", kind = 'hold'").replace("call-1", "call 1"),
        decision("x9", ", kind = 'hold', output_tokens = -1"),
        observation("o2", "").replace("'0.0001'", "'1e-4'"),
        observation("o3", "").replace(", daily = true", ""),
        // A second row for the same mint.
        universe(mint, "").replace(&format!("id = '{mint}'"), "id = 'u2'"),
        universe(other, "").replace(&format!("pool = '{other}'"), "pool = 'not-base58-0OIl'"),
        "UPDATE memecoin_paper_trips:old SET exit_reason = 'panic';".to_string(),
        "UPDATE memecoin_paper_trips:old SET peak_value_usd = '-1';".to_string(),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_seventeen").await?;
    apply_through_seventeen(&db).await?;
    db.query(strategy("momentum-a", "").replace("active_version = 2", "active_version = 1"))
        .await?
        .check()?;
    migrate!(db);
    let mut from_seventeen = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE record::id(id) FROM memecoin_strategies;")
        .await?
        .check()?;
    let from_seventeen_version: Option<SchemaVersion> = from_seventeen.take_serde(0)?;
    assert_eq!(from_seventeen_version.unwrap().version, 28);
    let kept: Vec<String> = from_seventeen.take_serde(1)?;
    assert_eq!(kept, ["momentum-a"]);
    // The roadmap tables enforce their shape even if Core validation regressed.
    let (r, i, d) = (
        "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
        "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c",
        "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5d",
    );
    let roadmap = |id: &str, extra: &str| {
        format!("CREATE roadmaps SET id = '{id}', title = 'Plan', description = NONE, phases = ['Now', 'Next'], revision = 1, created_at = time::now(), updated_at = time::now(){extra};")
    };
    db.query(roadmap(r, "")).await?.check()?;
    let item = |id: &str, extra: &str| {
        format!("CREATE roadmap_items SET id = '{id}', roadmap_id = '{r}', title = 'Item', status = 'planned', phase = 'Now', position = 0, depends_on = [], links = [], created_at = time::now(), updated_at = time::now(){extra};")
    };
    db.query(item(d, "")).await?.check()?;
    db.query(item(i, &format!(", depends_on = ['{d}'], notes = 'Line one\nline two', links = [{{ kind: 'pr', repo: 'HawkeyNL/PersonalJarvis', number: 214, state: 'open' }}, {{ kind: 'release', repo: 'a/b', tag: 'v0.0.78' }}, {{ kind: 'url', url: 'https://example.com/a?b=c' }}], auto_status = 'in_progress'")))
        .await?
        .check()?;
    let change = |id: &str, extra: &str| {
        format!("CREATE roadmap_changes SET id = '{id}', roadmap_id = '{r}', revision = 2, at = time::now(), author = 'owner', device_id = '{d}', action = 'item_updated', item_id = '{i}', title = 'Item', fields = ['status'], from_status = 'planned', to_status = 'ready'{extra};")
    };
    db.query(change(i, "")).await?.check()?;
    db.query(change(
        d,
        &format!(", author = 'jarvis', proposal_id = '{r}'"),
    ))
    .await?
    .check()?;
    db.query(change(r, ", author = 'github', device_id = NONE"))
        .await?
        .check()?;
    let proposal = |id: &str, extra: &str| {
        format!("CREATE roadmap_proposals SET id = '{id}', roadmap_id = '{r}', base_revision = 1, ops = ['{{\"op\":\"update_item\"}}'], rationale = 'Merged.', status = 'pending', created_at = time::now(), expires_at = time::now() + 14d{extra};")
    };
    db.query(proposal(r, "")).await?.check()?;
    db.query(proposal(
        i,
        &format!(", status = 'accepted', decided_at = time::now(), decided_by = '{d}'"),
    ))
    .await?
    .check()?;
    db.query(proposal(d, ", status = 'stale', decided_at = time::now()"))
        .await?
        .check()?;
    // Each case breaks exactly one rule.
    let x = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5e";
    for bad in [
        roadmap(x, "").replace("'Plan'", "''"),
        roadmap(x, &format!(", title = '{}'", "t".repeat(121))),
        roadmap(x, "").replace("['Now', 'Next']", "['Now', 'Now']"),
        roadmap(x, "").replace("['Now', 'Next']", "['']"),
        roadmap(
            x,
            &format!(
                ", phases = [{}]",
                (0..21)
                    .map(|n| format!("'p{n}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        roadmap(x, "").replace("revision = 1", "revision = 0"),
        item(x, "").replace(&format!("roadmap_id = '{r}'"), "roadmap_id = 'plan'"),
        item(x, "").replace("'planned'", "'done'"),
        item(x, ", auto_status = 'done'"),
        item(x, &format!(", title = '{}'", "t".repeat(201))),
        item(x, "").replace("position = 0", "position = 100001"),
        item(x, &format!(", notes = '{}'", "n".repeat(4001))),
        item(x, &format!(", depends_on = ['{d}', '{d}']")),
        item(x, ", depends_on = ['not-a-uuid']"),
        item(x, ", links = [{ kind: 'commit' }]"),
        item(x, ", links = [{ kind: 'pr', repo: 'owner', number: 1 }]"),
        item(
            x,
            ", links = [{ kind: 'pr', repo: '-owner/repo', number: 1 }]",
        ),
        item(x, ", links = [{ kind: 'pr', repo: 'a/b', number: 0 }]"),
        item(
            x,
            ", links = [{ kind: 'release', repo: 'a/b', tag: 'v 1' }]",
        ),
        item(x, ", links = [{ kind: 'url', url: 'http://example.com' }]"),
        item(
            x,
            ", links = [{ kind: 'url', url: 'https://exa mple.com' }]",
        ),
        item(
            x,
            ", links = [{ kind: 'pr', repo: 'a/b', number: 1, state: 'Open!' }]",
        ),
        item(
            x,
            &format!(
                ", links = [{}]",
                ["{ kind: 'url', url: 'https://a.b' }"; 11].join(", ")
            ),
        ),
        change(x, "").replace("'owner'", "'admin'"),
        // An owner change without a device, a GitHub change with one, and
        // a Jarvis change that is no accepted proposal.
        change(x, ", device_id = NONE"),
        change(x, ", author = 'github'"),
        change(x, ", author = 'jarvis'"),
        change(x, &format!(", proposal_id = '{r}'")),
        change(x, "").replace("'item_updated'", "'item_moved'"),
        change(x, ", item_id = NONE"),
        change(x, "").replace("'item_updated'", "'roadmap_updated'"),
        change(x, "").replace("['status']", "['owner']"),
        change(x, ", to_status = 'done'"),
        proposal(x, ", ops = []"),
        proposal(x, &format!(", ops = [{}]", ["'{}'"; 21].join(", "))),
        proposal(x, &format!(", ops = ['\"{}\"']", "é".repeat(12288))),
        proposal(x, &format!(", rationale = '{}'", "r".repeat(1001))),
        proposal(x, "").replace("'pending'", "'open'"),
        proposal(x, ", decided_at = time::now()"),
        proposal(x, ", status = 'rejected', decided_at = time::now()"),
        proposal(
            x,
            &format!(", status = 'stale', decided_at = time::now(), decided_by = '{d}'"),
        ),
        proposal(x, ", status = 'accepted', decided_at = time::now()"),
        proposal(x, "").replace("time::now() + 14d", "time::now() - 1d"),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_eighteen").await?;
    apply_through_eighteen(&db).await?;
    // Before 0027, SurrealDB 4 reads `array<string, 20>` as exactly 20
    // phases (2.x: at most 20), so the legacy row has all 20.
    let twenty: Vec<String> = (1..=20).map(|n| format!("'P{n}'")).collect();
    db.query(roadmap(r, "").replace("['Now', 'Next']", &format!("[{}]", twenty.join(", "))))
        .await?
        .check()?;
    migrate!(db);
    let mut from_eighteen = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE record::id(id) FROM roadmaps;")
        .await?
        .check()?;
    let from_eighteen_version: Option<SchemaVersion> = from_eighteen.take_serde(0)?;
    assert_eq!(from_eighteen_version.unwrap().version, 28);
    let kept: Vec<String> = from_eighteen.take_serde(1)?;
    assert_eq!(kept, [r]);
    // The job tables enforce their shape even if Core validation regressed.
    let job = |id: &str, extra: &str| {
        format!("CREATE scheduled_jobs SET id = '{id}', kind = 'dependency_review', cadence = 'weekly', weekday = 1, at_minute = 420, enabled = true, revision = 1, params = {{}}, created_at = time::now(), updated_at = time::now(){extra};")
    };
    // Each case breaks exactly one rule.
    for bad in [
        job(x, "").replace("'dependency_review'", "'research'"),
        job(x, ", cadence = 'daily'"),
        job(x, "").replace("'weekly'", "'monthly'"),
        job(x, "").replace("weekday = 1", "weekday = NONE"),
        job(x, "").replace("weekday = 1", "weekday = 8"),
        job(x, "").replace("at_minute = 420", "at_minute = 1440"),
        job(x, "").replace("revision = 1", "revision = 0"),
        job(x, ", params = { roadmap_id: 'plan' }"),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    db.query(job(
        r,
        &format!(", params = {{ roadmap_id: '{d}' }}, last_slot_at = time::now()"),
    ))
    .await?
    .check()?;
    let run = |id: &str, extra: &str| {
        format!("CREATE scheduled_job_runs SET id = '{id}', job_id = '{r}', kind = 'dependency_review', slot_at = d'2026-11-09T06:00:00Z', trigger = 'schedule', status = 'ok', priorities = [], started_at = time::now(), finished_at = time::now(){extra};")
    };
    db.query(run(r, ", slot_at = d'2026-11-16T06:00:00Z', error_code = 'repo_failed', facts = '{\"alerts\":[]}', summary = 'Line one\nline two', summary_source = 'claude', priorities = [{ ref: 'a1', rank: 1, reason: 'Fix first.' }, { ref: 'p12', rank: 2, reason: 'Merge.' }]"))
        .await?
        .check()?;
    db.query(run(
        i,
        ", status = 'running', finished_at = NONE, trigger = 'owner', slot_at = time::now()",
    ))
    .await?
    .check()?;
    db.query(run(
        d,
        ", slot_at = d'2026-11-02T06:00:00Z', status = 'missed'",
    ))
    .await?
    .check()?;
    for bad in [
        run(x, "").replace("'dependency_review'", "'research'"),
        run(x, "").replace(&format!("job_id = '{r}'"), "job_id = 'job'"),
        // The same slot of the same job twice.
        run(x, ", slot_at = d'2026-11-16T06:00:00Z'"),
        run(x, ", trigger = 'cron'"),
        run(x, ", status = 'done'"),
        run(x, ", status = 'running'"),
        run(x, ", finished_at = NONE"),
        run(x, ", error_code = 'Bad code'"),
        run(x, &format!(", error_code = '{}'", "e".repeat(49))),
        run(x, ", facts = 'x'"),
        run(x, &format!(", facts = '\"{}\"'", "é".repeat(32768))),
        run(x, ", summary = '', summary_source = 'claude'"),
        run(
            x,
            &format!(
                ", summary = '{}', summary_source = 'claude'",
                "s".repeat(2001)
            ),
        ),
        run(x, ", summary = 'Done.'"),
        run(x, ", summary_source = 'claude'"),
        run(x, ", summary = 'Done.', summary_source = 'model'"),
        run(x, ", priorities = [{ ref: 'x1', rank: 1, reason: 'r' }]"),
        run(x, ", priorities = [{ ref: 'a0', rank: 1, reason: 'r' }]"),
        run(x, ", priorities = [{ ref: 'a1', rank: 0, reason: 'r' }]"),
        run(x, ", priorities = [{ ref: 'a1', rank: 21, reason: 'r' }]"),
        run(x, ", priorities = [{ ref: 'a1', rank: 1, reason: '' }]"),
        run(
            x,
            &format!(
                ", priorities = [{{ ref: 'a1', rank: 1, reason: '{}' }}]",
                "r".repeat(301)
            ),
        ),
        run(
            x,
            &format!(
                ", priorities = [{}]",
                ["{ ref: 'a1', rank: 1, reason: 'r' }"; 21].join(", ")
            ),
        ),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_nineteen").await?;
    apply_through_nineteen(&db).await?;
    // A message stored before 0020 has no attachments and stays valid.
    let message = |id: &str, extra: &str| {
        format!("CREATE chat_messages SET id = '{id}', conversation_id = '{r}', user_id = '{d}', role = 'user', content = 'Hello', created_at = time::now(){extra};")
    };
    db.query(message(r, "")).await?.check()?;
    migrate!(db);
    let mut from_nineteen = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE attachments = NONE FROM chat_messages;")
        .await?
        .check()?;
    let from_nineteen_version: Option<SchemaVersion> = from_nineteen.take_serde(0)?;
    assert_eq!(from_nineteen_version.unwrap().version, 28);
    let legacy_has_no_attachments: Vec<bool> = from_nineteen.take_serde(1)?;
    assert_eq!(legacy_has_no_attachments, [true]);
    db.query(message(i, &format!(", attachments = ['{r}', '{d}']")))
        .await?
        .check()?;
    // The photo table enforces its shape even if Core validation regressed.
    let photo = |id: &str, extra: &str| {
        format!("CREATE chat_photos SET id = '{id}', user_id = '{d}', conversation_id = NONE, saved = false, width = 1600, height = 1, bytes = 1048576, created_at = time::now(){extra};")
    };
    db.query(photo(r, "")).await?.check()?;
    db.query(photo(
        i,
        &format!(", conversation_id = '{r}', saved = true"),
    ))
    .await?
    .check()?;
    // Each case breaks exactly one rule.
    for bad in [
        photo("not-a-uuid", ""),
        photo(x, "").replace("width = 1600", "width = 1601"),
        photo(x, "").replace("width = 1600", "width = 0"),
        photo(x, "").replace("height = 1", "height = 0"),
        photo(x, "").replace("bytes = 1048576", "bytes = 1048577"),
        photo(x, "").replace("bytes = 1048576", "bytes = 0"),
        photo(x, "").replace("saved = false", "saved = NONE"),
        // The same id twice.
        photo(r, ""),
        message(x, &format!(", attachments = ['{r}', '{r}']")),
        message(x, ", attachments = ['photo']"),
        message(
            x,
            &format!(
                ", attachments = ['{r}', '{d}', '{i}', '{x}', '{}']",
                uuid::Uuid::nil()
            ),
        ),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_twenty").await?;
    apply_through_twenty(&db).await?;
    // A stored job makes 0021 rebuild the kind index over an existing row,
    // which once failed to commit on RocksDB.
    db.query(job(r, "")).await?.check()?;
    migrate!(db);
    let mut from_twenty = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE origin = NONE AND every = NONE AND run_count = NONE AND params.title = NONE FROM scheduled_jobs;")
        .await?
        .check()?;
    let from_twenty_version: Option<SchemaVersion> = from_twenty.take_serde(0)?;
    assert_eq!(from_twenty_version.unwrap().version, 28);
    #[derive(serde::Deserialize)]
    struct TableInfo {
        indexes: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
    }
    let info: Option<TableInfo> = db
        .query("INFO FOR TABLE scheduled_jobs")
        .await?
        .check()?
        .take_serde(0)?;
    let indexes = info.unwrap().indexes;
    assert!(indexes.contains_key("scheduled_jobs_by_kind"));
    assert!(!indexes.contains_key("scheduled_jobs_kind"));
    // A job stored before 0021 keeps its shape, stays valid when written and
    // may now have a second of its kind.
    let legacy: Vec<bool> = from_twenty.take_serde(1)?;
    assert_eq!(legacy, [true]);
    db.query("UPDATE scheduled_jobs SET at_minute = 0;")
        .await?
        .check()?;
    db.query(job(i, "")).await?.check()?;
    let new_job = |id: &str, extra: &str| {
        format!("CREATE scheduled_jobs SET id = '{id}', kind = 'prompt', cadence = 'monthly', month_day = 31, every = 6, start_date = '2026-11-13', max_runs = 2, run_count = 0, origin = 'owner', owner_id = '{d}', at_minute = 540, enabled = true, revision = 1, params = {{ title: 'News', instruction: 'Summarize the AI news', notify: true }}, failure_count = 0, created_at = time::now(), updated_at = time::now(){extra};")
    };
    let fresh_id = || uuid::Uuid::now_v7().to_string();
    for good in [
        new_job(&fresh_id(), ""),
        new_job(&fresh_id(), ", kind = 'reminder', cadence = 'once', month_day = NONE, every = NONE, max_runs = NONE, params = { title: 'Call', text: 'Call the bank.' }"),
        new_job(&fresh_id(), ", kind = 'disk_check', cadence = 'daily', month_day = NONE, every = 1, start_date = NONE, max_runs = NONE, params = { threshold_percent: 80 }"),
        new_job(&fresh_id(), &format!(", origin = 'jarvis', expires_at = time::now() + 30d, conversation_id = '{r}'")),
        new_job(&fresh_id(), ", enabled = false, failure_count = 3, paused_reason = 'paused_after_failures'"),
    ] {
        db.query(&good).await?.check()?;
    }
    db.query(run(
        &fresh_id(),
        ", kind = 'prompt', summary = 'Answer.', summary_source = 'web'",
    ))
    .await?
    .check()?;
    // Each case breaks exactly one rule.
    for bad in [
        new_job(x, ", kind = 'shell'"),
        new_job(x, ", month_day = NONE"),
        new_job(x, ", month_day = 0"),
        new_job(x, ", month_day = 32"),
        new_job(x, ", cadence = 'daily'"),
        new_job(x, ", every = 0"),
        new_job(x, ", every = 366"),
        new_job(x, ", start_date = NONE"),
        new_job(x, ", start_date = '13-11-2026'"),
        new_job(x, ", cadence = 'once', month_day = NONE, every = 1"),
        new_job(x, ", cadence = 'once', month_day = NONE, max_runs = NONE"),
        new_job(x, ", cadence = 'once', month_day = NONE, every = 1, max_runs = NONE, start_date = NONE"),
        new_job(x, ", max_runs = 0"),
        new_job(x, ", max_runs = 101"),
        new_job(x, ", run_count = -1"),
        new_job(x, ", origin = 'system'"),
        new_job(x, ", origin = 'jarvis'"),
        new_job(x, ", origin = 'jarvis', expires_at = time::now() + 30d, kind = 'reminder', params = { title: 'Call' }"),
        new_job(x, ", owner_id = 'owner'"),
        new_job(x, ", conversation_id = 'chat'"),
        new_job(x, ", failure_count = -1"),
        new_job(x, ", paused_reason = 'paused_after_failures'"),
        new_job(x, ", enabled = false, paused_reason = 'tired'"),
        new_job(x, ", params = { title: '', instruction: 'Search' }"),
        new_job(x, &format!(", params = {{ title: '{}', instruction: 'Search' }}", "t".repeat(61))),
        new_job(x, &format!(", params = {{ title: 'News', instruction: '{}' }}", "i".repeat(501))),
        new_job(x, ", params = { title: 'Call', text: '' }"),
        new_job(x, ", params = { threshold_percent: 49 }"),
        new_job(x, ", params = { threshold_percent: 100 }"),
        run(x, ", kind = 'shell', slot_at = d'2026-11-23T06:00:00Z'"),
        run(x, ", slot_at = d'2026-11-23T06:00:00Z', summary = 'Answer.', summary_source = 'search'"),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_twentyone").await?;
    apply_through_twentyone(&db).await?;
    // Stored jobs and runs of every kind before 0022 widens the kind lists.
    db.query(job(r, "")).await?.check()?;
    db.query(new_job(i, "")).await?.check()?;
    // Before 0027, SurrealDB 4 reads `array<object, 20>` as exactly 20.
    let priorities: Vec<String> = (1..=20)
        .map(|rank| format!("{{ ref: 'a{rank}', rank: {rank}, reason: 'r' }}"))
        .collect();
    db.query(run(
        r,
        &format!(", priorities = [{}]", priorities.join(", ")),
    ))
    .await?
    .check()?;
    migrate!(db);
    let mut from_twentyone = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE kind FROM scheduled_jobs ORDER BY kind;")
        .await?
        .check()?;
    let from_twentyone_version: Option<SchemaVersion> = from_twentyone.take_serde(0)?;
    assert_eq!(from_twentyone_version.unwrap().version, 28);
    let kinds: Vec<String> = from_twentyone.take_serde(1)?;
    assert_eq!(kinds, ["dependency_review", "prompt"]);
    db.query("UPDATE scheduled_jobs SET at_minute = 0; UPDATE scheduled_job_runs SET summary = 'Kept.', summary_source = 'deterministic';")
        .await?
        .check()?;
    let health = fresh_id();
    db.query(job(
        &health,
        &format!(", kind = 'health_review', cadence = 'daily', weekday = NONE, params = {{ roadmap_id: '{d}' }}"),
    ))
    .await?
    .check()?;
    db.query(run(
        &fresh_id(),
        &format!(", job_id = '{health}', kind = 'health_review', status = 'partial', error_code = 'source_unavailable', facts = '{{}}', summary = 'Nothing to fix.', summary_source = 'deterministic'"),
    ))
    .await?
    .check()?;
    db.query("UPSERT scheduled_job_guards:create SET touched_at = time::now() RETURN NONE;")
        .await?
        .check()?;
    for bad in [
        new_job(x, ", kind = 'health'"),
        run(x, ", kind = 'health', slot_at = d'2026-11-30T06:00:00Z'"),
        "UPSERT scheduled_job_guards:create SET touched_at = 'now';".to_owned(),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_twentytwo").await?;
    apply_through_twentytwo(&db).await?;
    db.query(job(r, "")).await?.check()?;
    migrate!(db);
    let from_twentytwo: Option<SchemaVersion> = db
        .query("SELECT version FROM schema_version:baseline")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(from_twentytwo.unwrap().version, 28);
    // The wallet tables enforce their shape even if Core validation regressed.
    let evm = format!("0x{}", "ab".repeat(20));
    let wallet = |id: &str, extra: &str| {
        format!("CREATE crypto_wallets SET id = '{id}', kind = 'evm', address = '{evm}', chains = ['ethereum', 'base'], created_at = time::now(){extra};")
    };
    let solana = "So11111111111111111111111111111111111111112";
    for good in [
        wallet(r, ", label = 'Cold storage'"),
        wallet(i, ", kind = 'bitcoin', address = 'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4', chains = ['bitcoin']"),
        wallet(d, ", kind = 'bitcoin', address = '1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2', chains = ['bitcoin'], last_ok_at = time::now()"),
        wallet(&fresh_id(), &format!(", kind = 'solana', address = '{solana}', chains = ['solana'], other_tokens = 3, error = 'rate_limited'")),
        format!("CREATE crypto_balances SET id = '{r}:ethereum:eth', wallet_id = '{r}', chain = 'ethereum', asset = 'eth', amount = '1.5', as_of = time::now();"),
        format!("CREATE crypto_balances SET id = '{r}:base:usdc', wallet_id = '{r}', chain = 'base', asset = 'usdc', amount = '0', as_of = time::now();"),
        "CREATE crypto_prices SET id = 'eth', eur = '3012.5', as_of = time::now();".to_owned(),
        "UPSERT crypto_wallet_guards:create SET touched_at = time::now() RETURN NONE;".to_owned(),
    ] {
        db.query(&good).await?.check()?;
    }
    let other = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
    // Each case breaks a rule on an address not stored yet.
    let spare = format!("0x{}", "cd".repeat(20));
    let broken = |extra: &str| wallet(x, &format!(", address = '{spare}'{extra}"));
    let balance = |extra: &str| {
        format!("CREATE crypto_balances SET id = '{x}:ethereum:eth', wallet_id = '{x}', chain = 'ethereum', asset = 'eth', amount = '2', as_of = time::now(){extra};")
    };
    let price = |extra: &str| {
        format!("CREATE crypto_prices SET id = 'sol', eur = '150', as_of = time::now(){extra};")
    };
    for bad in [
        wallet("wallet", &format!(", address = '0x{}'", "cd".repeat(20))),
        broken(", kind = 'cardano'"),
        broken(&format!(", address = '0x{}'", "AB".repeat(20))),
        broken(", kind = 'bitcoin', chains = ['bitcoin']"),
        broken(", address = 'tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx', kind = 'bitcoin', chains = ['bitcoin']"),
        broken(&format!(", kind = 'solana', address = '{other}'")),
        broken(", chains = []"),
        broken(", chains = ['ethereum', 'ethereum']"),
        broken(", chains = ['ethereum', 'solana']"),
        broken(", label = ''"),
        broken(&format!(", label = '{}'", "l".repeat(41))),
        broken(", error = 'boom'"),
        broken(", other_tokens = 1"),
        broken(&format!(", kind = 'solana', address = '{other}', chains = ['solana'], other_tokens = -1")),
        // The same address twice (the UNIQUE index on kind and address).
        wallet(x, ""),
        balance(", wallet_id = 'wallet'"),
        balance(", chain = 'tron'"),
        balance(", asset = 'ETH'"),
        balance(", amount = '-1'"),
        balance(", amount = '1e5'"),
        "CREATE crypto_prices SET id = 'SOL', eur = '150', as_of = time::now();".to_owned(),
        "UPSERT crypto_wallet_guards:create SET touched_at = 'now';".to_owned(),
        price(", eur = '0'"),
        price(", eur = '0.000'"),
        price(", eur = '-150'"),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    crate::testing::use_scratch_db(&db, "from_twentythree").await?;
    apply_through_twentythree(&db).await?;
    db.query("CREATE conversations SET id = 'legacy', user_id = 'fixture', title = 'Old chat', created_at = time::now(), updated_at = time::now();")
        .await?
        .check()?;
    migrate!(db);
    migrate!(db); // Idempotent.
    let mut from_twentythree = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE [title, history_summary = NONE, summary_through = NONE, summary_untrusted = NONE] FROM conversations:legacy;")
        .await?
        .check()?;
    let from_twentythree_version: Option<SchemaVersion> = from_twentythree.take_serde(0)?;
    assert_eq!(from_twentythree_version.unwrap().version, 28);
    let legacy: Vec<(String, bool, bool, bool)> = from_twentythree.take_serde(1)?;
    assert_eq!(legacy, [("Old chat".to_owned(), true, true, true)]);
    // The database caps the summary even if Core's cap regressed.
    let summary = "UPDATE conversations:legacy SET history_summary = $s, summary_through = time::now(), summary_untrusted = false;";
    db.query(summary)
        .bind_vars(("s", "é".repeat(2000)))
        .await?
        .check()?;
    for bad in [String::new(), "a".repeat(2001)] {
        assert!(db
            .query(summary)
            .bind_vars(("s", bad))
            .await?
            .check()
            .is_err());
    }
    for bad in [
        "UPDATE conversations:legacy SET summary_through = 'yesterday';",
        "UPDATE conversations:legacy SET summary_untrusted = 'yes';",
    ] {
        assert!(db.query(bad).await?.check().is_err(), "{bad}");
    }
    migrate!(db); // A rerun keeps the summary.
    let kept: Vec<usize> = db
        .query("SELECT VALUE string::len(history_summary) FROM conversations:legacy;")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(kept, [2000]);
    crate::testing::use_scratch_db(&db, "from_twentyfour").await?;
    apply_through_twentyfour(&db).await?;
    db.query("CREATE conversations SET id = 'legacy', user_id = 'fixture', title = 'Old chat', created_at = time::now(), updated_at = time::now(), history_summary = 'Kept.', summary_through = time::now(), summary_untrusted = false;")
        .await?
        .check()?;
    migrate!(db);
    migrate!(db); // Idempotent.
    let mut from_twentyfour = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE history_summary FROM conversations:legacy;")
        .await?
        .check()?;
    let from_twentyfour_version: Option<SchemaVersion> = from_twentyfour.take_serde(0)?;
    assert_eq!(from_twentyfour_version.unwrap().version, 28);
    let legacy: Vec<String> = from_twentyfour.take_serde(1)?;
    assert_eq!(legacy, ["Kept."]);
    // The memory table enforces its shape even if Core validation regressed.
    let fact = |id: &str, user: &str, extra: &str| {
        format!("CREATE memories SET id = '{id}', user_id = '{user}', text = 'Likes tea', key = 'likes tea', sensitivity = 10, created_by = 'jarvis', source_conversation_id = '{r}', revision = 1, created_at = time::now(), updated_at = time::now(){extra};")
    };
    let longest = format!(
        ", text = '{}', key = '{}'",
        "é".repeat(300),
        "é".repeat(400)
    );
    db.query(fact(r, "fixture", &longest)).await?.check()?;
    let n = fresh_id();
    for bad in [
        fact(&n, "fixture", &format!(", text = '{}'", "a".repeat(301))),
        fact(&n, "fixture", ", text = ''"),
        fact(&n, "fixture", &format!(", key = '{}'", "b".repeat(401))),
        fact(&n, "fixture", ", key = ''"),
        fact(&n, "", ""),
        fact("not-a-uuid", "fixture", ""),
        // The same normalised text twice for one owner.
        fact(&n, "fixture", &format!(", key = '{}'", "é".repeat(400))),
        fact(&n, "fixture", ", sensitivity = 0"),
        fact(&n, "fixture", ", sensitivity = 11"),
        fact(&n, "fixture", ", sensitivity = 'high'"),
        fact(&n, "fixture", ", sensitivity = NONE"),
        fact(&n, "fixture", ", created_by = 'web'"),
        fact(&n, "fixture", ", source_conversation_id = 'chat-1'"),
        fact(&n, "fixture", ", revision = 0"),
        "UPSERT memory_guards:create SET touched_at = 'now';".to_owned(),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    // Another owner may hold the same text; a fact may name no chat.
    db.query(fact(
        &n,
        "other",
        &format!("{longest}, created_by = 'owner', source_conversation_id = NONE"),
    ))
    .await?
    .check()?;
    migrate!(db); // A rerun keeps the facts.
    let mut kept: Vec<String> = db
        .query("SELECT VALUE user_id FROM memories;")
        .await?
        .check()?
        .take_serde(0)?;
    kept.sort();
    assert_eq!(kept, ["fixture", "other"]);
    crate::testing::use_scratch_db(&db, "from_twentyfive").await?;
    apply_through_twentyfive(&db).await?;
    // v25 memecoin rows have none of the new fields.
    db.query(version(1, "")).await?.check()?;
    db.query(version(
        2,
        ", strategy_id = 'momentum-a', family = 'c', author = 'seed'",
    ))
    .await?
    .check()?;
    db.query(trip("old", mint, "")).await?.check()?;
    db.query("UPDATE memecoin_paper_trips:old SET status = 'closed', slot = 'old', closed_at = time::now(), usd_out = '20', exit_fees_usd = '0.02', net_pnl_usd = '-5.03', exit_reason = 'agent_exit';")
        .await?
        .check()?;
    db.query(observation("o1", "")).await?.check()?;
    db.query(universe(mint, "")).await?.check()?;
    let candidate = |id: &str, reason: &str| {
        format!("CREATE memecoin_candidates SET id = '{id}', mint = '{mint}', observed_at = time::now(), strategy_version = 1, reason = '{reason}';")
    };
    db.query(candidate("c1", "sell_impact_too_high"))
        .await?
        .check()?;
    migrate!(db);
    migrate!(db); // Idempotent.
    let mut from_twentyfive = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE volume_1h_usd = NONE AND buys_1h = NONE AND sells_1h = NONE FROM memecoin_observations:o1; SELECT VALUE creator = NONE FROM memecoin_universe; SELECT VALUE [family, exit_reason] FROM memecoin_strategy_versions:v2, memecoin_paper_trips:old;")
        .await?
        .check()?;
    let from_twentyfive_version: Option<SchemaVersion> = from_twentyfive.take_serde(0)?;
    assert_eq!(from_twentyfive_version.unwrap().version, 28);
    let legacy_has_no_activity: Vec<bool> = from_twentyfive.take_serde(1)?;
    assert_eq!(legacy_has_no_activity, [true]);
    let legacy_has_no_creator: Vec<bool> = from_twentyfive.take_serde(2)?;
    assert_eq!(legacy_has_no_creator, [true]);
    let legacy_values: Vec<Vec<Option<String>>> = from_twentyfive.take_serde(3)?;
    assert_eq!(
        legacy_values,
        [
            vec![Some("c".to_owned()), None],
            vec![None, Some("agent_exit".to_owned())]
        ]
    );
    // Legacy rows still pass every rule when they are written again.
    db.query("UPDATE memecoin_strategy_versions SET created_at = time::now(); UPDATE memecoin_paper_trips SET exit_failures = 0; UPDATE memecoin_observations SET daily = false; UPDATE memecoin_universe SET migrated_at = time::now(); UPDATE memecoin_candidates SET observed_at = time::now();")
        .await?
        .check()?;
    // The widened values are accepted.
    for family in ["copy", "trend"] {
        let n = if family == "copy" { 3 } else { 4 };
        db.query(version(
            n,
            &format!(", strategy_id = '{family}', family = '{family}', author = 'seed'"),
        ))
        .await?
        .check()?;
    }
    for reason in ["leader_exit", "rug_exit"] {
        db.query(format!(
            "UPDATE memecoin_paper_trips:old SET exit_reason = '{reason}';"
        ))
        .await?
        .check()?;
    }
    for reason in [
        "creator_holds_too_much",
        "bundled_launch",
        "creator_selling",
    ] {
        db.query(candidate(reason, reason)).await?.check()?;
    }
    db.query(observation(
        "o2",
        ", volume_1h_usd = '125000.5', buys_1h = 40, sells_1h = 0",
    ))
    .await?
    .check()?;
    db.query(format!("UPDATE memecoin_universe SET creator = '{other}';"))
        .await?
        .check()?;
    // The copy tables enforce their shape even if Core validation regressed.
    let third = "4k3Dyjzvzp8eMZWUXbBCjEvwSkkk59S5iCNLY3QrkX6R";
    let wallet = |id: &str, extra: &str| {
        format!("CREATE memecoin_copy_wallets SET id = '{id}', source = 'owner', status = 'candidate', disabled_by_owner = false, round_trips = 0, mints = 0, active_days = 0, losing_streak = 0, shadow_signals = 0, changed_at = time::now(), changed_by = 'seed'{extra};")
    };
    db.query(wallet(mint, "")).await?.check()?;
    db.query(
        wallet(other, ", drop_reason = 'rug_exposure', disabled_by_owner = true, score = '-12.5', round_trips = 31, mints = 12, active_days = 9, losing_streak = 2, shadow_signals = 14, median_hold_secs = 95, median_return_bps = -40, median_lateness_bps = 310, net_pnl_usd = '-3.2', max_drawdown_usd = '12', profit_factor = '1.35', last_trade_at = time::now(), scored_at = time::now()")
            .replace("source = 'owner'", "source = 'discovered'")
            .replace("status = 'candidate', disabled_by_owner = false", "status = 'dropped'")
            .replace("round_trips = 0, mints = 0, active_days = 0, losing_streak = 0, shadow_signals = 0, ", ""),
    )
    .await?
    .check()?;
    let sig = "5".repeat(88);
    let signal = |id: &str, extra: &str| {
        format!("CREATE memecoin_copy_signals SET id = '{id}', wallet = '{mint}', mint = '{other}', side = 'buy', leader_signature = '{sig}', slot = 312000000, leader_at = time::now(), detected_at = time::now(), leader_price_usd = '0.00012', strategy_version = 3{extra};")
    };
    db.query(signal(
        "entered",
        ", outcome = 'entered', fill_at = time::now(), our_price_usd = '0.000125', lateness_bps = 416, trip_id = 'old'",
    ))
    .await?
    .check()?;
    db.query(
        signal(
            "shadow",
            ", outcome = 'shadow', fill_at = time::now(), our_price_usd = '0.00011', lateness_bps = -833",
        )
        .replace("side = 'buy'", "side = 'sell'"),
    )
    .await?
    .check()?;
    db.query(
        signal(
            "exit",
            ", outcome = 'entered', fill_at = time::now(), our_price_usd = '0.0001', lateness_bps = 0, trip_id = 'old'",
        )
        .replace("side = 'buy'", "side = 'sell'"),
    )
    .await?
    .check()?;
    for reason in [
        "price_ran",
        "stale",
        "leader_already_out",
        "small_leader",
        "queue_full",
        "filter",
        "caps",
        "paused",
        "disabled",
    ] {
        db.query(signal(
            reason,
            &format!(", outcome = 'skipped', skip_reason = '{reason}'"),
        ))
        .await?
        .check()?;
    }
    // Each case breaks exactly one rule.
    for bad in [
        version(
            5,
            ", strategy_id = 'x', family = 'momentum', author = 'seed'",
        ),
        "UPDATE memecoin_paper_trips:old SET exit_reason = 'rugged';".to_owned(),
        candidate("c2", "creator_dumped"),
        observation("o3", ", buys_1h = -1"),
        observation("o4", ", sells_1h = 'many'"),
        observation("o5", ", volume_1h_usd = '1e5'"),
        "UPDATE memecoin_universe SET creator = 'not-base58-0OIl';".to_owned(),
        wallet("not-base58-0OIl", ""),
        wallet(third, "").replace("'owner'", "'claude'"),
        wallet(third, "").replace("'candidate'", "'following'"),
        // Dropped without a reason, and a reason without the drop.
        wallet(third, "").replace("'candidate'", "'dropped'"),
        wallet(third, ", drop_reason = 'drawdown'"),
        wallet(third, ", drop_reason = 'bored'").replace("'candidate'", "'dropped'"),
        wallet(third, ", score = '1e3'"),
        wallet(third, "").replace("round_trips = 0", "round_trips = -1"),
        wallet(third, "").replace("active_days = 0", "active_days = 367"),
        wallet(third, ", median_return_bps = -10001"),
        wallet(third, ", max_drawdown_usd = '-1'"),
        wallet(third, ", profit_factor = '-1'"),
        wallet(third, "").replace("'seed'", "''"),
        wallet(third, "").replace("'seed'", &format!("'{}'", "s".repeat(65))),
        wallet(third, ", median_hold_secs = -1"),
        wallet(third, ", median_hold_secs = 100000001"),
        wallet(third, ", median_lateness_bps = -10001"),
        wallet(third, ", median_lateness_bps = 100000001"),
        wallet(third, ", net_pnl_usd = '1e3'"),
        wallet(third, "").replace("mints = 0", "mints = 1000001"),
        wallet(third, "").replace("losing_streak = 0", "losing_streak = 1000001"),
        wallet(third, "").replace("shadow_signals = 0", "shadow_signals = 1000001"),
        signal("x1", ""),
        signal("x2", ", outcome = 'skipped'"),
        signal(
            "x3",
            ", outcome = 'entered', skip_reason = 'stale', trip_id = 'old'",
        ),
        signal("x4", ", outcome = 'skipped', skip_reason = 'bored'"),
        signal("x5", ", outcome = 'copied'"),
        signal("x6", ", outcome = 'shadow'").replace("'buy'", "'swap'"),
        signal("x7", ", outcome = 'shadow'").replace(&sig, &"5".repeat(63)),
        signal("x8", ", outcome = 'shadow'").replace(&sig, &"0".repeat(88)),
        signal("x9", ", outcome = 'shadow'")
            .replace(&format!("wallet = '{mint}'"), "wallet = 'not-base58-0OIl'"),
        signal("x10", ", outcome = 'shadow'").replace("slot = 312000000", "slot = -1"),
        signal("x11", ", outcome = 'shadow'").replace("'0.00012'", "'1e-4'"),
        signal("x12", ", outcome = 'shadow', lateness_bps = -10001"),
        signal("x13", ", outcome = 'entered', trip_id = ''"),
        signal("x14", ", outcome = 'shadow'")
            .replace("strategy_version = 3", "strategy_version = 0"),
        signal("x15", ", outcome = 'shadow', fill_at = 'soon'"),
        // Only an entered signal names a trip, and it always does.
        signal("x16", ", outcome = 'entered'"),
        signal("x17", ", outcome = 'shadow', trip_id = 'old'"),
        signal(
            "x18",
            ", outcome = 'skipped', skip_reason = 'stale', trip_id = 'old'",
        ),
        signal("x19", ", outcome = 'shadow'")
            .replace(&format!("mint = '{other}'"), "mint = 'not-base58-0OIl'"),
        signal("x20", ", outcome = 'shadow', our_price_usd = '1,5'"),
        signal("x21", ", outcome = 'shadow'")
            .replace("detected_at = time::now()", "detected_at = 'now'"),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    migrate!(db); // A rerun keeps the rows.
    let mut kept = db
        .query("SELECT VALUE record::id(id) FROM memecoin_copy_wallets; SELECT count() FROM memecoin_copy_signals WHERE wallet = $w AND detected_at > time::now() - 1h GROUP ALL;")
        .bind_vars(("w", mint))
        .await?
        .check()?;
    let mut wallets: Vec<String> = kept.take_serde(0)?;
    wallets.sort();
    assert_eq!(wallets, [other, mint]);
    let signals: Option<i64> = kept.take_serde((1, "count"))?;
    assert_eq!(signals, Some(12));
    crate::testing::use_scratch_db(&db, "from_twentyseven").await?;
    apply_through_twentyseven(&db).await?;
    db.query("CREATE users:fixture SET id = 'fixture', display_name = 'Migration fixture', status = 'active', created_at = time::now(), updated_at = time::now();")
        .await?.check()?;
    migrate!(db);
    migrate!(db); // Idempotent.
    let mut from_twentyseven = db
        .query("SELECT version FROM schema_version:baseline; SELECT VALUE display_name FROM users:fixture;")
        .await?
        .check()?;
    let from_twentyseven_version: Option<SchemaVersion> = from_twentyseven.take_serde(0)?;
    assert_eq!(from_twentyseven_version.unwrap().version, 28);
    let kept: Vec<String> = from_twentyseven.take_serde(1)?;
    assert_eq!(kept, ["Migration fixture"]);
    // The copier tables enforce their shape even if Core validation regressed.
    let sha = "a".repeat(64);
    let channel = "CREATE copier_channels SET id = '11', guild_id = '1', name = 'Signals', changed_at = time::now(), changed_by = 'owner';";
    let config = format!("CREATE copier_configs SET id = '11:2', channel_id = '11', version = 2, parent_version = 1, author = 'jarvis', config = '{{}}', config_sha256 = '{sha}', created_at = time::now();");
    let approval = format!("CREATE copier_approvals SET id = '{r}', channel_id = '11', version = 2, config_sha256 = '{sha}', signed = '{{}}', approved_at = time::now();");
    let copier_signal = format!("CREATE copier_signals SET id = '21', channel_id = '11', author_id = '31', seq = 0, instance_id = '{r}', posted_at = time::now(), received_at = time::now(), backfilled = false, kind = 'skipped', signal_like = false, outcome = '{{}}', reason = 'no_match', config_version = 2;");
    let dispatch = "CREATE copier_dispatches SET id = 'simulation:21-e1700000000000', message_id = '21', channel_id = '11', environment = 'simulation', config_version = 2, intent = '{}', result = 'opened', t_sent = time::now(), updated_at = time::now();";
    let followup = "CREATE copier_followups SET id = 'simulation:23', message_id = '23', target_message_id = '21', channel_id = '11', environment = 'simulation', link = 'reply', actions = '[]', config_version = 2, result = 'pending', posted_at = time::now(), t_added = time::now(), updated_at = time::now();";
    let cursor = format!("CREATE copier_cursor SET id = 'ingest', instance_id = '{r}', seq = 0, last_gap_seq = 0, last_gap_at = time::now(), updated_at = time::now();");
    let gap = format!("CREATE copier_gaps SET id = '11', instance_id = '{r}', seq = 0, at = time::now(), updated_at = time::now();");
    for good in [
        channel,
        &config,
        &approval,
        &copier_signal,
        dispatch,
        followup,
        "UPDATE copier_followups SET notified_at = time::now();",
        &cursor,
        &gap,
    ] {
        db.query(good).await?.check()?;
    }
    let undispatched: Vec<bool> = db
        .query("SELECT VALUE dispatched FROM copier_signals")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(undispatched, [false]);
    // Each case breaks exactly one rule.
    let other_signal = copier_signal.replace("'21'", "'22'");
    let other_dispatch = dispatch.replace("simulation:21-e1700000000000", "simulation:22");
    let other_followup = followup.replace("simulation:23", "simulation:24");
    for bad in [
        channel.replace("'11'", "'general'"),
        channel
            .replace("'11'", "'12'")
            .replace("'Signals'", &format!("'{}'", "n".repeat(101))),
        config.replace("'11:2'", "'11:3'"), // The same version twice.
        config
            .replace("'11:2'", "'11:3'")
            .replace(" version = 2", " version = 3")
            .replace("parent_version = 1", "parent_version = 3"),
        config
            .replace("'11:2'", "'11:3'")
            .replace(" version = 2", " version = 3")
            .replace("'jarvis'", "'claude'"),
        approval.clone(), // The same request twice.
        approval.replace(r, "not-a-uuid"),
        copier_signal.clone(),
        other_signal.replace("'31'", "'someone'"),
        other_signal.replace("'skipped'", "'ignored'"),
        other_signal.replace("'no_match'", "'Buy gold now!'"),
        other_signal.replace("kind =", "text = 'Buy gold now!', kind ="),
        other_signal.replace("'{}'", &format!("'{}'", "x".repeat(4097))),
        other_signal.replace(
            "kind =",
            &format!("edit_outcome = '{}', kind =", "x".repeat(4097)),
        ),
        other_signal.replace("kind =", "edit_reason = 'Buy gold now!', kind ="),
        other_signal.replace("outcome = '{}', ", ""),
        other_dispatch.replace("simulation:22", "live:22"),
        other_dispatch.replace("simulation:22", "simulation:22-x1"),
        other_dispatch.replace("simulation:22", "simulation:22-d"),
        other_dispatch.replace("'opened'", "'It was opened'"),
        other_dispatch.replace("intent = '{}', ", ""),
        other_dispatch.replace("config_version = 2, ", ""),
        followup.into(),
        other_followup.replace("simulation:24", "simulation:24-x1"),
        other_followup.replace("target_message_id = '21'", "target_message_id = 'gold'"),
        other_followup.replace("'reply'", "'guess'"),
        other_followup.replace("link =", "notified_at = 'yes', link ="),
        other_followup.replace("'pending'", "'Close gold now!'"),
        other_followup.replace("'[]'", &format!("'{}'", "x".repeat(1025))),
        other_followup.replace("link =", "text = 'Close gold now!', link ="),
        cursor.replace("'ingest'", "'other'"),
        "UPDATE copier_cursor SET last_gap_at = NONE;".into(),
        gap.replace("'11'", "'general'"),
        "UPDATE copier_gaps SET at = NONE;".into(),
    ] {
        assert!(db.query(&bad).await?.check().is_err(), "{bad}");
    }
    // A fresh database goes straight to the current schema.
    crate::testing::use_scratch_db(&db, "fresh").await?;
    migrate!(db);
    let fresh: Option<SchemaVersion> = db
        .query("SELECT version FROM schema_version:baseline")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(fresh.unwrap().version, 28);
    // 0027 keeps the routing fields Core writes on every usage row.
    let routed: Option<String> = db
        .query("CREATE llm_usage SET id = 'u1', ts = time::now(), backend = 'b', model = 'm', input_tokens = 0, output_tokens = 0, cache_read_tokens = 0, cache_write_tokens = 0, cost_eur = 0.0, requested_route = 'r', actual_provider = 'p', cost_estimate_classification = 'c'; SELECT VALUE actual_provider FROM llm_usage;")
        .await?
        .check()?
        .take_serde(1)?;
    assert_eq!(routed.as_deref(), Some("p"));
    db.query(photo(r, "")).await?.check()?;
    db.query("UPDATE schema_version:baseline SET version = 99;")
        .await?
        .check()?;
    assert!(matches!(
        apply_baseline_schema(&db).await,
        Err(StoreError::UnsupportedSchema(99))
    ));
    Ok(())
}
