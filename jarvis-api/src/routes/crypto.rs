//! Read-only crypto wallets of the owner (schema 0023): the list with EUR
//! values, add, remove and refresh. Owner session like every `/v1` route;
//! write bodies are capped at [`BODY_LIMIT`]. Every error text
//! is fixed and never carries the request: a refused body may hold a private
//! key or recovery phrase. The wallet routes answer 503 while the feature is
//! off. Until a wallet's first good refresh it is `pending` and counts for
//! nothing. A balance counts only with a price younger than an hour; stale
//! balances still count. Optional fields are absent, never null.
//! `GET /v1/trading/total` adds the wallets to the IBKR net liquidation and
//! also answers while either is off.
//!
//! Only HTTP lives here. The rules are in `crypto.rs`, the database queries in
//! `crypto/store.rs`.

use std::time::Duration;

use axum::{
    extract::{
        rejection::{JsonRejection, PathRejection},
        DefaultBodyLimit, Path, State,
    },
    http::StatusCode,
    routing::{self, get, post},
    Json, Router,
};
use jarvis_client_core::realtime::Event;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use jarvis_market_data::wallet::{evm_checksum, AddressError, Chain, WalletKind};

use crate::crypto::store::{self, CryptoStoreError, NewWallet, StoredBalance, StoredPrice, Wallet};
use crate::crypto::{
    self, checked_add, holds_key_material, kind_name, price_of, status, valuation, CryptoHandle,
    Line, OutOfRange, Total, CHAINS, CRYPTO, IBKR,
};
use crate::error::{api_error, bad_request, internal_error, not_found, ApiError, ApiResult};
use crate::time_text::ts;
use crate::{AppState, Authed};

/// Request bodies of the wallet routes.
const BODY_LIMIT: usize = 4 * 1024;
const DB_TIMEOUT: Duration = Duration::from_secs(10);

/// The crypto routes. `build_router` adds them to the rest, under the layers
/// every route shares.
pub(crate) fn router() -> Router<AppState> {
    let body_limit = DefaultBodyLimit::max(BODY_LIMIT);
    Router::new()
        .route("/v1/trading/total", get(portfolio_total))
        .route("/v1/trading/crypto", get(overview))
        .route("/v1/trading/crypto/wallets", post(create).layer(body_limit))
        .route(
            "/v1/trading/crypto/wallets/{id}",
            routing::delete(delete).layer(body_limit),
        )
        .route(
            "/v1/trading/crypto/refresh",
            post(refresh).layer(body_limit),
        )
}

/// The answer for each way the store can refuse.
fn store_failure(refused: CryptoStoreError) -> ApiError {
    match refused {
        CryptoStoreError::Address(_) | CryptoStoreError::Invalid(_) => {
            bad_request(&refused.to_string())
        }
        CryptoStoreError::Duplicate | CryptoStoreError::Full => {
            api_error(StatusCode::CONFLICT, &refused.to_string())
        }
        CryptoStoreError::NotFound => not_found("not found"),
        CryptoStoreError::Database | CryptoStoreError::InvalidData => {
            // Fixed text: the store keeps no database detail.
            tracing::warn!(error = %refused, "crypto wallet operation failed");
            internal_error()
        }
    }
}

/// Every wallet route answers 503 while the feature is off.
fn require_enabled(state: &AppState) -> ApiResult<()> {
    if state.crypto.enabled() {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "crypto wallets are not enabled",
        ))
    }
}

/// Run one store call, for at most [`DB_TIMEOUT`].
async fn bounded<T>(
    future: impl std::future::Future<Output = Result<T, CryptoStoreError>>,
) -> ApiResult<T> {
    match tokio::time::timeout(DB_TIMEOUT, future).await {
        Ok(result) => result.map_err(store_failure),
        Err(_) => {
            tracing::warn!("crypto wallet operation timed out");
            Err(internal_error())
        }
    }
}

/// One audit row per change: the device, the wallet id and kind, never the
/// address or label.
async fn audit(state: &AppState, authed: &Authed, event: &str, wallet: &Wallet) {
    let detail = format!("{} {}", wallet.id, kind_name(wallet.kind));
    crate::audit::record_security_event(state, Some(authed.device.id), event, "ok", Some(&detail))
        .await;
}

/// A EUR value in whole cents, without trailing zeros: `"4090"`, `"0.5"`.
fn eur(value: Decimal) -> String {
    value.round_dp(2).normalize().to_string()
}

/// Add the price and the value to `body`, each only when known.
fn insert_price(body: &mut Map<String, Value>, price: Option<Decimal>, value: Option<Decimal>) {
    if let Some(price) = price {
        body.insert("price_eur".into(), price.normalize().to_string().into());
    }
    if let Some(value) = value {
        body.insert("value_eur".into(), eur(value).into());
    }
}

/// A wallet of the app contract; EVM addresses in their EIP-55 form.
fn wallet_body(wallet: &Wallet, lines: &[Line], now: OffsetDateTime) -> Result<Value, OutOfRange> {
    let address = match wallet.kind {
        WalletKind::Evm => evm_checksum(&wallet.address),
        WalletKind::Bitcoin | WalletKind::Solana => wallet.address.clone(),
    };
    let mut body = Map::new();
    body.insert("id".into(), wallet.id.clone().into());
    body.insert("kind".into(), kind_name(wallet.kind).into());
    body.insert("chains".into(), json!(wallet.chains));
    body.insert("address".into(), address.into());
    if let Some(label) = &wallet.label {
        body.insert("label".into(), label.clone().into());
    }
    body.insert("status".into(), status(wallet, now).into());
    if let Some(code) = &wallet.error {
        body.insert("error".into(), code.clone().into());
    }
    if let Some(at) = wallet.last_ok_at {
        body.insert("last_refresh_at".into(), ts(at).into());
    }
    if let Some(count) = wallet.other_tokens {
        body.insert("other_tokens".into(), count.into());
    }
    let mut value = Decimal::ZERO;
    let mut balances = Vec::new();
    for line in lines {
        value = checked_add(value, line.value.unwrap_or_default())?;
        let mut row = Map::new();
        row.insert("chain".into(), json!(line.chain));
        row.insert("asset".into(), line.asset.key.into());
        row.insert("symbol".into(), line.asset.symbol.into());
        row.insert("amount".into(), line.amount.normalize().to_string().into());
        insert_price(&mut row, line.price, line.value);
        balances.push(Value::Object(row));
    }
    body.insert("value_eur".into(), eur(value).into());
    body.insert("balances".into(), balances.into());
    Ok(Value::Object(body))
}

/// `GET /v1/trading/crypto`. `as_of` is the oldest good refresh, or now
/// while no wallet has one.
fn overview_body(
    wallets: &[Wallet],
    balances: &[StoredBalance],
    prices: &[StoredPrice],
    chains_available: &[Chain],
    now: OffsetDateTime,
) -> Result<Value, OutOfRange> {
    let valuation = valuation(wallets, balances, prices, now)?;
    let total = valuation.total;
    // `valuation.lines` has one entry per wallet, in the same order.
    let wallet_bodies = wallets
        .iter()
        .zip(&valuation.lines)
        .map(|(wallet, lines)| wallet_body(wallet, lines, now))
        .collect::<Result<Vec<_>, _>>()?;
    let assets: Vec<Value> = valuation
        .assets
        .iter()
        .map(|&(asset, amount, value)| {
            let mut row = Map::new();
            row.insert("asset".into(), asset.key.into());
            row.insert("symbol".into(), asset.symbol.into());
            row.insert("amount".into(), amount.normalize().to_string().into());
            insert_price(&mut row, price_of(prices, asset.key, now), value);
            if let Some(weight) = value
                .and_then(|value| value.checked_mul(Decimal::ONE_HUNDRED))
                .and_then(|value| value.checked_div(total))
            {
                row.insert("weight_pct".into(), eur(weight).into());
            }
            Value::Object(row)
        })
        .collect();
    let chains_available: Vec<Chain> = CHAINS
        .into_iter()
        .filter(|chain| chains_available.contains(chain))
        .collect();
    Ok(json!({
        "source": "crypto",
        "as_of": ts(valuation.as_of.unwrap_or(now)),
        "base_currency": "EUR",
        "total_eur": eur(total),
        "chains_available": chains_available,
        "wallets": wallet_bodies,
        "assets": assets,
    }))
}

/// `GET /v1/trading/total`. `as_of` is the oldest part's, or now without
/// one; `partial` when a part that is set up has no value now.
fn total_body(total: &Total, now: OffsetDateTime) -> Value {
    let as_of = total
        .parts
        .iter()
        .map(|&(_, _, as_of)| as_of)
        .min()
        .unwrap_or(now);
    let parts: Vec<Value> = total
        .parts
        .iter()
        .map(|&(source, value, as_of)| {
            json!({ "source": source, "value": eur(value), "as_of": ts(as_of) })
        })
        .collect();
    json!({
        "source": "Jarvis",
        "as_of": ts(as_of),
        "base_currency": "EUR",
        "total": eur(total.value),
        "parts": parts,
        "partial": !total.missing.is_empty(),
    })
}

fn out_of_range(_: OutOfRange) -> ApiError {
    tracing::warn!("crypto wallet value out of range");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "crypto value out of range",
    )
}

/// Tell the apps the wallets changed.
fn notify_apps(state: &AppState) {
    state.realtime.publish_all(Event::CryptoUpdated {
        as_of: OffsetDateTime::now_utc(),
    });
}

/// The body of `POST /v1/trading/crypto/wallets`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateWallet {
    kind: WalletKind,
    address: String,
    #[serde(default)]
    chains: Option<Vec<Chain>>,
    #[serde(default)]
    label: Option<String>,
}

/// A body axum could not read, as a fixed text: its own message may quote
/// the body.
fn unreadable_body(rejection: JsonRejection) -> ApiError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        api_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
    } else {
        bad_request("invalid request body")
    }
}

/// The checked wallet in a request body, on chains this Core can read.
fn parse_new_wallet(
    body: Result<Json<Value>, JsonRejection>,
    crypto: &CryptoHandle,
) -> ApiResult<NewWallet> {
    let Json(body) = body.map_err(unreadable_body)?;
    // Key material first, wherever it is in the body, before any other check.
    if holds_key_material(&body) {
        return Err(store_failure(AddressError::KeyMaterial.into()));
    }
    let input: CreateWallet =
        serde_json::from_value(body).map_err(|_| bad_request("invalid request body"))?;
    let wallet = NewWallet::parse(
        input.kind,
        &input.address,
        input.chains,
        input.label.as_deref(),
    )
    .map_err(store_failure)?;
    if !crypto.offers(&wallet.chains) {
        return Err(bad_request("a chosen chain is not available on this Core"));
    }
    Ok(wallet)
}

/// `GET /v1/trading/crypto`: every wallet and asset with its EUR value.
async fn overview(_authed: Authed, State(state): State<AppState>) -> ApiResult {
    require_enabled(&state)?;
    let wallets = bounded(store::list(&state.db)).await?;
    let balances = bounded(store::balances(&state.db)).await?;
    let prices = bounded(store::prices(&state.db)).await?;
    overview_body(
        &wallets,
        &balances,
        &prices,
        state.crypto.chains(),
        OffsetDateTime::now_utc(),
    )
    .map(Json)
    .map_err(out_of_range)
}

/// `GET /v1/trading/total`: the IBKR net liquidation plus the crypto
/// wallets, in EUR. Answers while either is off; a part that cannot be read
/// is left out and marks the total partial.
async fn portfolio_total(_authed: Authed, State(state): State<AppState>) -> ApiResult {
    let now = OffsetDateTime::now_utc();
    let (ibkr, wallets) = tokio::join!(
        crypto::ibkr_part(&state.db, state.ibkr.is_some()),
        crypto::wallets_part(&state.db, state.crypto.enabled(), now),
    );
    let wallets = wallets.map_err(out_of_range)?;
    let total = crypto::total([(IBKR, ibkr), (CRYPTO, wallets)]).map_err(|_| {
        tracing::warn!("portfolio total out of range");
        api_error(StatusCode::INTERNAL_SERVER_ERROR, "value out of range")
    })?;
    Ok(Json(total_body(&total, now)))
}

/// `POST /v1/trading/crypto/refresh`: 202, or 429 within the cooldown.
async fn refresh(
    _authed: Authed,
    State(state): State<AppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_enabled(&state)?;
    match state.crypto.request_refresh() {
        Ok(()) => Ok((StatusCode::ACCEPTED, Json(json!({ "queued": true })))),
        Err(retry_after_secs) => Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "a refresh was asked for less than a minute ago",
                "retry_after_secs": retry_after_secs,
            })),
        )),
    }
}

/// `POST /v1/trading/crypto/wallets`: 201 with the new wallet.
async fn create(
    authed: Authed,
    State(state): State<AppState>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_enabled(&state)?;
    let new_wallet = parse_new_wallet(body, &state.crypto)?;
    let wallet = bounded(store::create(&state.db, &new_wallet)).await?;
    audit(&state, &authed, "crypto.wallet_added", &wallet).await;
    // Read its balances right away, or as soon as the cooldown allows.
    state.crypto.refresh_soon();
    notify_apps(&state);
    // No balances yet, so the new wallet has no lines.
    let body = wallet_body(&wallet, &[], OffsetDateTime::now_utc()).map_err(out_of_range)?;
    Ok((StatusCode::CREATED, Json(body)))
}

/// `DELETE /v1/trading/crypto/wallets/{id}`: remove the wallet and its
/// balances.
async fn delete(
    authed: Authed,
    State(state): State<AppState>,
    id: Result<Path<Uuid>, PathRejection>,
) -> ApiResult {
    require_enabled(&state)?;
    let Path(id) = id.map_err(|_| bad_request("invalid wallet id"))?;
    let removed = bounded(store::delete(&state.db, &id.to_string())).await?;
    audit(&state, &authed, "crypto.wallet_removed", &removed).await;
    notify_apps(&state);
    Ok(Json(json!({ "deleted": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{total, Part};

    fn wallet(kind: WalletKind, address: &str) -> Wallet {
        Wallet {
            id: "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".into(),
            kind,
            address: address.into(),
            chains: vec![Chain::Ethereum, Chain::Base],
            label: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            last_ok_at: None,
            error: None,
            other_tokens: None,
        }
    }

    #[test]
    fn key_material_is_found_anywhere_in_a_body() {
        let hex = "4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318";
        for body in [
            json!({"label": {"nested": [hex]}}),
            json!({ hex: "key name" }),
            json!({"address": vec![7; 64]}),
        ] {
            assert!(holds_key_material(&body), "{body}");
        }
        let fine = json!({"kind": "evm", "address": "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed", "chains": ["base"], "label": "Cold"});
        assert!(!holds_key_material(&fine));
    }

    fn balance(wallet_id: &str, chain: Chain, asset: &str, amount: &str) -> StoredBalance {
        StoredBalance {
            wallet_id: wallet_id.into(),
            chain,
            asset: asset.into(),
            amount: amount.parse().unwrap(),
        }
    }

    fn price(asset: &str, eur: &str, as_of: OffsetDateTime) -> StoredPrice {
        StoredPrice {
            asset: asset.into(),
            eur: eur.parse().unwrap(),
            as_of,
        }
    }

    #[test]
    fn bodies_match_the_app_contract() {
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let evm = wallet(
            WalletKind::Evm,
            "0x5aaeb6053f3e94c9b9a09f33669435e7ef1beaed",
        );
        let body = wallet_body(&evm, &[], now).unwrap();
        assert_eq!(
            body,
            json!({
                "id": "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
                "kind": "evm",
                "chains": ["ethereum", "base"],
                "address": "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed",
                "status": "pending",
                "value_eur": "0",
                "balances": [],
            })
        );
        let mut refreshed = wallet(
            WalletKind::Solana,
            "So11111111111111111111111111111111111111112",
        );
        refreshed.id = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c".into();
        refreshed.label = Some("Phantom".into());
        refreshed.last_ok_at = Some(now - time::Duration::minutes(5));
        refreshed.other_tokens = Some(2);
        let body = wallet_body(&refreshed, &[], now).unwrap();
        assert_eq!(
            (&body["status"], &body["label"], &body["other_tokens"]),
            (&json!("ok"), &json!("Phantom"), &json!(2))
        );
        assert_eq!(body["last_refresh_at"], "1970-01-01T23:55:00Z");
        refreshed.last_ok_at = Some(now - time::Duration::hours(2));
        assert_eq!(
            wallet_body(&refreshed, &[], now).unwrap()["status"],
            "stale"
        );
        refreshed.error = Some("rate_limited".into());
        let failed = wallet_body(&refreshed, &[], now).unwrap();
        assert_eq!(
            (&failed["status"], &failed["error"]),
            (&json!("error"), &json!("rate_limited"))
        );

        let all = CHAINS.to_vec();
        let overview = overview_body(&[evm, refreshed], &[], &[], &all, now).unwrap();
        assert_eq!(overview["as_of"], "1970-01-01T22:00:00Z");
        assert_eq!(overview["source"], "crypto");
        assert_eq!(
            overview["chains_available"].as_array().map(Vec::len),
            Some(7)
        );
        let empty = overview_body(&[], &[], &[], &[Chain::Solana, Chain::Bitcoin], now).unwrap();
        assert_eq!(empty["as_of"], "1970-01-02T00:00:00Z");
        assert_eq!(empty["chains_available"], json!(["bitcoin", "solana"]));
    }

    #[test]
    fn values_count_only_fresh_prices_and_stale_balances() {
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let mut evm = wallet(
            WalletKind::Evm,
            "0x5aaeb6053f3e94c9b9a09f33669435e7ef1beaed",
        );
        // Stale balances still count.
        evm.last_ok_at = Some(now - time::Duration::hours(3));
        let id = evm.id.clone();
        let balances = [
            balance(&id, Chain::Base, "usdc", "100"),
            balance(&id, Chain::Ethereum, "eth", "0.5"),
            balance(&id, Chain::Base, "eth", "1.5"),
            balance(&id, Chain::Base, "dai", "7"),
            balance(&id, Chain::Base, "scam", "1000"),
            balance("other-wallet", Chain::Base, "eth", "9"),
        ];
        let prices = [
            price("eth", "2000", now - time::Duration::minutes(10)),
            price("usdc", "0.9", now - time::Duration::minutes(59)),
            // Too old: shown without a price, not counted.
            price("dai", "0.9", now - time::Duration::minutes(61)),
        ];
        let body = overview_body(&[evm], &balances, &prices, &CHAINS, now).unwrap();
        assert_eq!(body["total_eur"], "4090");
        let wallet = &body["wallets"][0];
        assert_eq!(wallet["value_eur"], "4090");
        assert_eq!(
            wallet["balances"],
            json!([
                {"chain": "ethereum", "asset": "eth", "symbol": "ETH", "amount": "0.5", "price_eur": "2000", "value_eur": "1000"},
                {"chain": "base", "asset": "eth", "symbol": "ETH", "amount": "1.5", "price_eur": "2000", "value_eur": "3000"},
                {"chain": "base", "asset": "usdc", "symbol": "USDC", "amount": "100", "price_eur": "0.9", "value_eur": "90"},
                {"chain": "base", "asset": "dai", "symbol": "DAI", "amount": "7"},
            ])
        );
        assert_eq!(
            body["assets"],
            json!([
                {"asset": "eth", "symbol": "ETH", "amount": "2", "price_eur": "2000", "value_eur": "4000", "weight_pct": "97.8"},
                {"asset": "usdc", "symbol": "USDC", "amount": "100", "price_eur": "0.9", "value_eur": "90", "weight_pct": "2.2"},
                {"asset": "dai", "symbol": "DAI", "amount": "7"},
            ])
        );
        let text = body.to_string();
        assert!(!text.contains("scam") && !text.contains("other-wallet"));
    }

    #[test]
    fn totals_add_the_valued_parts_and_flag_missing_ones() {
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let synced = now - time::Duration::hours(5);
        let ibkr = Part::Valued {
            value: "1000.506".parse().unwrap(),
            as_of: synced,
        };
        // Stale balances count with their time; unpriced and pending ones
        // count for nothing.
        let mut btc = wallet(
            WalletKind::Bitcoin,
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
        );
        btc.chains = vec![Chain::Bitcoin];
        btc.last_ok_at = Some(now - time::Duration::hours(3));
        let mut evm = wallet(
            WalletKind::Evm,
            "0x5aaeb6053f3e94c9b9a09f33669435e7ef1beaed",
        );
        evm.id = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c".into();
        evm.last_ok_at = Some(now - time::Duration::minutes(10));
        let mut pending = wallet(
            WalletKind::Solana,
            "So11111111111111111111111111111111111111112",
        );
        pending.id = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5d".into();
        let balances = [
            balance(&btc.id, Chain::Bitcoin, "btc", "0.5"),
            balance(&evm.id, Chain::Base, "dai", "7"),
            balance(&pending.id, Chain::Solana, "sol", "3"),
        ];
        let prices = [
            price("btc", "50000", now - time::Duration::minutes(5)),
            price("sol", "100", now - time::Duration::minutes(5)),
            price("dai", "0.9", now - time::Duration::hours(2)),
        ];
        let wallets = [btc, evm, pending.clone()];
        let valued = valuation(&wallets, &balances[..2], &prices, now).unwrap();
        let crypto = Part::crypto(&wallets, &valued);
        assert_eq!(
            crypto,
            Part::Valued {
                value: "25000".parse().unwrap(),
                as_of: now - time::Duration::hours(3),
            }
        );

        let both = total([(IBKR, ibkr), (CRYPTO, crypto)]).unwrap();
        assert_eq!(
            total_body(&both, now),
            json!({
                "source": "Jarvis",
                "as_of": "1970-01-01T19:00:00Z",
                "base_currency": "EUR",
                "total": "26000.51",
                "parts": [
                    {"source": "IBKR", "value": "1000.51", "as_of": "1970-01-01T19:00:00Z"},
                    {"source": "crypto", "value": "25000", "as_of": "1970-01-01T21:00:00Z"},
                ],
                "partial": false,
            })
        );
        let ibkr_only = total_body(&total([(IBKR, ibkr), (CRYPTO, Part::Off)]).unwrap(), now);
        assert_eq!(
            (&ibkr_only["total"], &ibkr_only["partial"]),
            (&json!("1000.51"), &json!(false))
        );
        let crypto_only = total_body(&total([(IBKR, Part::Off), (CRYPTO, crypto)]).unwrap(), now);
        assert_eq!(
            (&crypto_only["total"], &crypto_only["parts"][0]["source"]),
            (&json!("25000"), &json!("crypto"))
        );
        // A part that is set up but unreadable is left out: partial.
        let partial = total([(IBKR, Part::Unavailable), (CRYPTO, crypto)]).unwrap();
        assert_eq!(partial.missing, [IBKR]);
        let body = total_body(&partial, now);
        assert_eq!(
            (&body["total"], &body["partial"], &body["as_of"]),
            (
                &json!("25000"),
                &json!(true),
                &json!("1970-01-01T21:00:00Z")
            )
        );
        let nothing = total_body(
            &total([(IBKR, Part::Off), (CRYPTO, Part::Off)]).unwrap(),
            now,
        );
        assert_eq!(
            nothing,
            json!({"source": "Jarvis", "as_of": "1970-01-02T00:00:00Z", "base_currency": "EUR", "total": "0", "parts": [], "partial": false})
        );

        // Only pending wallets: set up, no value yet. No wallets: off.
        let waiting = std::slice::from_ref(&pending);
        let none_yet = valuation(waiting, &balances, &prices, now).unwrap();
        assert_eq!(Part::crypto(waiting, &none_yet), Part::Unavailable);
        let empty = valuation(&[], &[], &prices, now).unwrap();
        assert_eq!(Part::crypto(&[], &empty), Part::Off);

        // More than 20 integer digits, either sign, fails the sum.
        let huge = |value: &str| Part::Valued {
            value: value.parse().unwrap(),
            as_of: now,
        };
        for (a, b) in [
            ("60000000000000000000", "60000000000000000000"),
            ("-60000000000000000000", "-60000000000000000000"),
            ("100000000000000000000", "0"),
        ] {
            assert!(
                total([(IBKR, huge(a)), (CRYPTO, huge(b))]).is_err(),
                "{a} {b}"
            );
        }
    }

    #[test]
    fn values_beyond_twenty_digits_are_refused() {
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let evm = wallet(
            WalletKind::Evm,
            "0x5aaeb6053f3e94c9b9a09f33669435e7ef1beaed",
        );
        let huge = "99999999999999999999";
        let balances = [
            balance(&evm.id, Chain::Base, "eth", huge),
            balance(&evm.id, Chain::Ethereum, "eth", huge),
        ];
        let prices = [price("eth", "1", now)];
        assert!(overview_body(&[evm], &balances, &prices, &CHAINS, now).is_err());
    }
}
