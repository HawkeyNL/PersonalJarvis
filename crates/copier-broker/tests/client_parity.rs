//! The approvals clients build with `jarvis_client_core::copier` must be byte
//! for byte what this broker verifies.

use ed25519_dalek::{Signer, SigningKey};
use jarvis_client_core::copier as client;
use jarvis_copier_broker::signed::{
    Approval, Grant, MandateGrant, PinnedKeys, ResumeGrant, SignedRequest,
};
use jarvis_copier_risk::{EntryMode, Environment, Mandate, Strategy, TrimSome};
use rust_decimal::Decimal;
use serde::{de::DeserializeOwned, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

const NO_STATE: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Every field is written out, without `..`: a field added to the broker's
/// mandate stops this test from compiling until the client mirror has it,
/// even when the field is optional and absent from the JSON.
fn mandate(environment: Environment, entry_mode: EntryMode, trim_some: TrimSome) -> Mandate {
    Mandate {
        environment,
        expires_at_ms: 1_800_000_000_123,
        instruments: vec!["BTCUSDT".into(), "XAUTUSDT".into()],
        risk_per_trade_pct: Decimal::new(25, 2),
        daily_loss_pct: Decimal::new(10, 1),
        weekly_loss_pct: Decimal::from(2),
        max_open_positions: 4,
        max_trades_per_day: 5,
        max_leverage: 6,
        sl_min_distance_pct: Decimal::new(3, 1),
        sl_max_distance_pct: Decimal::from(11),
        tp_max_distance_pct: Decimal::from(40),
        max_signal_age_ms: 61_000,
        max_entry_deviation_bps: 51,
        slippage_bps: 31,
        stop_slippage_bps: 101,
        maintenance_margin_pct: Decimal::new(26, 1),
        cooldown_after_losses: 7,
        cooldown_ms: 8_000,
        strategy: Strategy {
            entry_mode,
            tp1_moves_sl_to_entry: false,
            tp_allocation_pct: vec![Decimal::from(40), Decimal::new(125, 1)],
            trim_some,
        },
    }
}

/// `operation` is the broker's type. The client mirror must parse its JSON
/// (unknown fields are refused), sign identical bytes, and produce a request
/// the broker accepts.
fn assert_parity<G, O>(operation: &G)
where
    G: Grant + DeserializeOwned,
    O: client::CopierOperation + Serialize + DeserializeOwned,
{
    let key = SigningKey::from_bytes(&[9; 32]);
    let device_id = Uuid::from_bytes([4; 16]);
    let pinned = format!(
        "{device_id} {}\n",
        hex::encode(key.verifying_key().as_bytes())
    );
    let keys = PinnedKeys::parse(pinned.as_bytes()).unwrap();
    let json = serde_json::to_vec(operation).unwrap();
    let approval = client::CopierApproval::<O> {
        request_id: Uuid::from_bytes([1; 16]),
        nonce_hex: "02".repeat(32),
        user_id: Uuid::from_bytes([3; 16]),
        device_id,
        issued_at: 1_800_000_000,
        expires_at: 1_800_000_300,
        operation: serde_json::from_slice(&json).unwrap(),
    };
    assert_eq!(approval.canonical_payload().unwrap(), json);

    let message = approval.message().unwrap();
    let signature = hex::encode(key.sign(&message).to_bytes());
    let wire = approval.signed_request(&signature).unwrap().to_string();
    let request: SignedRequest<G> = serde_json::from_str(&wire).unwrap();
    assert_eq!(request.message().unwrap(), message);
    let now = OffsetDateTime::from_unix_timestamp(1_800_000_010).unwrap();
    assert_eq!(request.verify(&keys, now), Ok(()));
}

#[test]
fn mandate_approvals_match_the_broker() {
    let cases = [
        (
            Environment::Simulation,
            EntryMode::Split,
            TrimSome::MoveSlToEntry,
        ),
        (
            Environment::Production,
            EntryMode::BestPrice,
            TrimSome::Ignore,
        ),
        (
            Environment::Production,
            EntryMode::MarketIfInside,
            TrimSome::Ignore,
        ),
    ];
    for (environment, entry_mode, trim_some) in cases {
        // A new variant must be added to the mirror and to `cases`.
        match entry_mode {
            EntryMode::Split | EntryMode::BestPrice | EntryMode::MarketIfInside => {}
        }
        match trim_some {
            TrimSome::MoveSlToEntry | TrimSome::Ignore => {}
        }
        let mandate = mandate(environment, entry_mode, trim_some);
        mandate.validate().unwrap();
        assert_parity::<_, client::MandateOperation>(&MandateGrant {
            strategy_id: "dc-1234567890".to_string().try_into().unwrap(),
            mandate,
            expected_state_sha256: NO_STATE.into(),
        });
    }
}

#[test]
fn resume_approvals_match_the_broker() {
    for environment in [Environment::Simulation, Environment::Production] {
        // A new variant must be added to the mirror and to this list.
        match environment {
            Environment::Simulation | Environment::Production => {}
        }
        assert_parity::<_, client::ResumeOperation>(&ResumeGrant {
            environment,
            expected_state_sha256: NO_STATE.into(),
        });
    }
}
