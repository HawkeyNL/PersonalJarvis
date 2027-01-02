//! Local WEEX signal-copier broker: the only process that will hold the WEEX
//! API keys. It keeps the owner-signed copier mandates, the halt switch and
//! the single-use approval markers in its own state directory, and answers a
//! closed set of typed requests over a Unix socket, only for peers whose
//! kernel-reported uid is allowlisted.
//!
//! The requests and replies are in [`jarvis_copier_protocol`].
//!
//! [`BrokerRequest::Open`] turns a parsed signal into orders ([`exec`]):
//! the broker sizes and checks it against the mandate and the live account
//! itself, and records every trade in its own [`ledger`].
//! [`BrokerRequest::Followup`] manages such a trade and can only lower its
//! risk.
//!
//! Stopping the service is not a halt: positions keep their stop-loss and
//! resting entry orders stay on the exchange, where they can fill unwatched.
//! Halt first: the watchdog then cancels them.
//!
//! Who may change what:
//! - `Halt` needs no signature and is always accepted.
//! - `Resume` and `SetMandate` (enable or loosen) need an approval signed on a
//!   pinned owner device ([`signed`]).
//! - `Tighten` and `Disable` need no signature: they can only reduce risk.
//! - Simulation and production run side by side, each with its own
//!   credentials, mandates and halt switch ([`state`]). A production
//!   mandate is accepted only when live trading is enabled on the host and
//!   live credentials are present ([`creds`]); simulation never needs live
//!   to be enabled or configured.

use jarvis_weex::math::SymbolRules;

pub use jarvis_copier_protocol::{
    AccountBalance, AccountStatus, AutoDisable, BrokerError, BrokerRequest, EnvironmentStatus,
    FollowupReply, FollowupRequest, HaltReply, HaltState, Issue, Link, MandateReply, MessageId,
    OpenReply, OpenRequest, PerEnvironment, ReleaseOrder, ReleaseProof, ReleaseRefusal,
    ReleaseReply, ReleaseRequest, ReleaseSeen, Reply, SkipReason, Skipped, StatusReply, StrategyId,
    StrategyStatus, SymbolLimits, SymbolsReply, TradeIssue, TradePhase, TradeReply, TradeStatus,
    DEFAULT_SOCKET, MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};

pub mod creds;
pub mod exec;
pub mod ledger;
pub mod server;
pub mod signed;
pub mod state;

/// systemd `StateDirectory=jarvis-copier-broker`.
pub const DEFAULT_STATE_DIR: &str = "/var/lib/jarvis-copier-broker";
/// Most strategies (one mandate each) the broker keeps.
pub const MAX_STRATEGIES: usize = 32;

/// `SymbolLimits` from the rules WEEX gave.
fn symbol_limits(rules: SymbolRules) -> SymbolLimits {
    SymbolLimits {
        symbol: rules.symbol.to_string(),
        price_precision: rules.price_precision,
        quantity_precision: rules.quantity_precision,
        min_order_size: rules.min_order_size,
        max_order_size: rules.max_order_size,
        max_position_size: rules.max_position_size,
        max_leverage: rules.max_leverage,
        taker_fee: rules.taker_fee,
    }
}

/// The side as the protocol names it.
fn position_side(side: jarvis_weex::PositionSide) -> jarvis_copier_protocol::PositionSide {
    match side {
        jarvis_weex::PositionSide::Long => jarvis_copier_protocol::PositionSide::Long,
        jarvis_weex::PositionSide::Short => jarvis_copier_protocol::PositionSide::Short,
    }
}

/// Last three characters, for audit lines only.
fn mask(id: &str) -> String {
    let start = id.len().saturating_sub(3);
    match id.get(start..) {
        Some(tail) if id.len() > 3 => format!("***{tail}"),
        _ => "***".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_ids_for_audit_lines() {
        assert_eq!(mask("alpha-strategy"), "***egy");
        assert_eq!(mask("abc"), "***");
        assert_eq!(mask(""), "***");
    }
}
