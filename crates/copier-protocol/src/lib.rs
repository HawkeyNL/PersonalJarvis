//! The requests and replies on the socket of the signal-copier broker, and
//! the types in them. Core and the broker share this crate, so Core does not
//! link the WEEX client or the risk checks.
//!
//! Framing mirrors the other Jarvis brokers: one JSON request line of at most
//! [`MAX_REQUEST_BYTES`], answered by one JSON reply line of at most
//! [`MAX_REPLY_BYTES`], then the broker closes the connection.

use jarvis_signal_template::{Action, Intent};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

mod mandate;

pub use mandate::{
    EntryMode, Environment, Mandate, MandateError, Reject, Strategy, TrimSome, MAX_INSTRUMENTS,
    MAX_MANDATE_BYTES, MAX_TP_LEVELS,
};

/// Socket directory created by the unit (setgid to Core's group).
pub const DEFAULT_SOCKET: &str = "/run/jarvis-copier-broker/broker.sock";
/// A signed mandate (at most 16 KiB of JSON) plus its envelope fits.
pub const MAX_REQUEST_BYTES: usize = 32 * 1024;
/// Fits the contract list and a Status with full ledgers.
pub const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_STRATEGY_ID_BYTES: usize = 64;

/// Owner-chosen strategy name: 1-64 of `a-z`, `0-9`, `_` and `-`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StrategyId(String);

impl StrategyId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StrategyId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if (1..=MAX_STRATEGY_ID_BYTES).contains(&value.len())
            && value
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        {
            Ok(Self(value))
        } else {
            Err("invalid strategy id")
        }
    }
}

impl From<StrategyId> for String {
    fn from(id: StrategyId) -> Self {
        id.0
    }
}

/// Id of the chat message a signal came from: 1-64 of `A-Z`, `a-z`, `0-9`,
/// `_` and `-`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MessageId(String);

impl MessageId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The id without the `-e<ms>` or `-d` that Core adds for an edit or a
    /// deletion of the message.
    pub fn base(&self) -> &str {
        match self.0.rsplit_once('-') {
            Some((base, "d")) => base,
            Some((base, end)) => match end.strip_prefix('e') {
                Some(ms) if !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()) => base,
                _ => &self.0,
            },
            None => &self.0,
        }
    }
}

impl TryFrom<String> for MessageId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if (1..=64).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            Ok(Self(value))
        } else {
            Err("invalid message id")
        }
    }
}

impl From<MessageId> for String {
    fn from(id: MessageId) -> Self {
        id.0
    }
}

/// A parsed entry signal. Core sends what the message says, never a size,
/// leverage or order: those follow from the mandate and the live account.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRequest {
    pub strategy_id: StrategyId,
    pub environment: Environment,
    pub message_id: MessageId,
    /// Unix milliseconds the message was posted. The signal's age counts
    /// from here, also after an edit: an edit never makes it fresh again.
    pub posted_at_ms: u64,
    /// Unix milliseconds of the edit this text comes from, if any.
    #[serde(default)]
    pub edited_at_ms: Option<u64>,
    /// Output of the approved template. `instrument` is the WEEX symbol of
    /// this environment.
    pub intent: Intent,
}

/// Actions for one copied trade, from a follow-up message or from a change
/// of the message the trade was opened from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowupRequest {
    pub strategy_id: StrategyId,
    pub environment: Environment,
    /// Id of this follow-up. It is carried out at most once.
    pub message_id: MessageId,
    pub posted_at_ms: u64,
    /// The message the trade was opened from. No other trade is ever used.
    pub target_message_id: MessageId,
    pub link: Link,
    /// In order; each kind of action at most once.
    pub actions: Vec<Action>,
}

/// How a follow-up came to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// It is a reply to the target.
    Reply,
    /// The target is its author's last signal. The target must then be the
    /// only open trade of the strategy.
    LastSignal,
    /// The target itself was edited: only `update_sl` is carried out, when
    /// that lowers risk, and `cancel`. Each edit has an id of its own, so an
    /// earlier edit that was handled does not make a later one a duplicate.
    Edit,
    /// The target itself was deleted: only `cancel` is carried out.
    Delete,
}

/// The complete set of requests the broker serves.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerRequest {
    Status {},
    /// Stop all new copier activity in one environment, or in both when
    /// `environment` is absent, and cancel the copier's resting entry
    /// orders. `flatten` also closes the copier's own positions in the
    /// background; `flatten_pending` stays set, and Resume is refused, until
    /// all of them are closed.
    Halt {
        flatten: bool,
        #[serde(default)]
        environment: Option<Environment>,
    },
    Resume {
        signed: SignedRequest<ResumeGrant>,
    },
    SetMandate {
        signed: SignedRequest<MandateGrant>,
    },
    /// Lower limits, for new entries. Resting entries on an instrument that
    /// is no longer allowed, or of a mandate that ends, are cancelled; other
    /// tighter limits do not touch what is already open or resting.
    Tighten {
        strategy_id: StrategyId,
        mandate: Mandate,
    },
    Disable {
        strategy_id: StrategyId,
        environment: Environment,
    },
    /// Copy one entry signal. Safe to repeat: a message opens at most one
    /// trade per strategy and environment. The reply may time out while the
    /// orders are still being placed; repeat the request or read the status.
    Open {
        request: Box<OpenRequest>,
    },
    /// Manage a copied trade. Safe to repeat, also after a timeout.
    Followup {
        request: Box<FollowupRequest>,
    },
    /// Read the stored mandate of a strategy, enabled or not.
    Mandate {
        strategy_id: StrategyId,
        environment: Environment,
    },
    /// Read what became of one signal, from the ledger. For after a crash or
    /// a timeout: Status lists only the latest closed trades.
    Trade {
        strategy_id: StrategyId,
        environment: Environment,
        /// The message of the `Open`.
        message_id: MessageId,
        /// Also tell whether this follow-up on it was handled.
        #[serde(default)]
        followup_id: Option<MessageId>,
    },
    /// Read which contracts can be copied and their limits, from WEEX.
    Symbols {
        environment: Environment,
    },
    /// End a stuck trade in the ledger, for root on this machine only. WEEX
    /// is read, never told anything.
    Release {
        request: Box<ReleaseRequest>,
    },
}

impl BrokerRequest {
    /// Fixed name for audit logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Status {} => "status",
            Self::Halt { .. } => "halt",
            Self::Resume { .. } => "resume",
            Self::SetMandate { .. } => "set_mandate",
            Self::Tighten { .. } => "tighten",
            Self::Disable { .. } => "disable",
            Self::Open { .. } => "open",
            Self::Followup { .. } => "followup",
            Self::Mandate { .. } => "mandate",
            Self::Trade { .. } => "trade",
            Self::Symbols { .. } => "symbols",
            Self::Release { .. } => "release",
        }
    }

    pub fn strategy_id(&self) -> Option<&StrategyId> {
        match self {
            Self::SetMandate { signed } => Some(&signed.operation.strategy_id),
            Self::Tighten { strategy_id, .. }
            | Self::Disable { strategy_id, .. }
            | Self::Mandate { strategy_id, .. }
            | Self::Trade { strategy_id, .. } => Some(strategy_id),
            Self::Open { request } => Some(&request.strategy_id),
            Self::Followup { request } => Some(&request.strategy_id),
            Self::Release { request } => Some(&request.strategy_id),
            Self::Status {} | Self::Halt { .. } | Self::Resume { .. } | Self::Symbols { .. } => {
                None
            }
        }
    }

    pub fn device_id(&self) -> Option<Uuid> {
        match self {
            Self::Resume { signed } => Some(signed.device_id),
            Self::SetMandate { signed } => Some(signed.device_id),
            _ => None,
        }
    }
}

/// Reply line: `{"ok": <data>}` or `{"error": {"code": ...}}`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply<T> {
    Ok(T),
    Error(BrokerError),
}

/// Errors on the broker socket: fixed codes, never a key, credential,
/// signature or request content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum BrokerError {
    #[error("invalid copier broker request")]
    InvalidRequest,
    #[error("copier broker is busy")]
    Busy,
    #[error("copier broker request timed out")]
    Timeout,
    #[error("this caller may not send this request")]
    PeerNotAllowed,
    #[error("invalid approval")]
    InvalidApproval,
    #[error("approval expired")]
    ApprovalExpired,
    #[error("device not trusted for copier changes")]
    DeviceNotTrusted,
    #[error("invalid owner device signature")]
    InvalidSignature,
    #[error("approval already used")]
    ApprovalReplayed,
    #[error("broker state changed since the approval was signed")]
    StateChanged,
    #[error("environment not enabled on this host")]
    EnvironmentNotEnabled,
    #[error("invalid mandate")]
    InvalidMandate,
    #[error("change would loosen a limit")]
    NotTighter,
    #[error("unknown strategy")]
    UnknownStrategy,
    #[error("the ledger has no such trade; name its symbol and side")]
    UnknownTrade,
    #[error("too many strategies")]
    TooManyStrategies,
    #[error("broker state unavailable")]
    StateUnavailable,
    #[error("copied positions are still being closed")]
    FlattenPending,
    #[error("no exchange credentials for this environment")]
    CredentialsMissing,
    #[error("the exchange refused the API key for this environment")]
    CredentialsRefused,
    /// See [`Issue::LedgerTooNew`].
    #[error("the ledger of copied trades is from a newer broker; install that version again")]
    LedgerTooNew,
    /// See [`Issue::TrustedKeysMissing`].
    #[error("the broker has no usable list of trusted devices; nothing new is opened")]
    TrustedKeysMissing,
    #[error("strategy is disabled")]
    StrategyDisabled,
    #[error("open trades are not reconciled with the exchange yet")]
    NotReconciled,
    #[error("exchange unavailable")]
    ExchangeUnavailable,
    #[error("the local clock differs too much from the exchange")]
    ClockSkew,
    #[error("the account holds a position or order on this symbol that is not a copied trade")]
    SymbolInUse,
    #[error("the account must use combined, isolated positions on this symbol")]
    PositionMode,
}

/// Per-environment flags in [`StatusReply`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerEnvironment {
    pub simulation: bool,
    pub production: bool,
}

/// Conditions that limit what the broker can do, as fixed codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    /// No usable API key for an environment that is switched on: simulation
    /// always is, production only with the host setting. That environment is
    /// not `available` and refuses every order.
    CredentialsMissing,
    /// WEEX refused the API key at the last answer to some kind of read: the
    /// balance, which is read once a minute, or positions or orders. It only
    /// informs, and goes away when that kind of read works again.
    CredentialsRefused,
    /// No readable or no pinned device keys: signed requests are refused, and
    /// so is every new entry, because it is not known whether the signers of
    /// the mandates still count. Nothing is disabled or closed for it.
    TrustedKeysMissing,
    /// An environment's state was missing, unreadable or corrupt at start;
    /// it was set aside and that environment started halted with no
    /// mandates. A first start, with no ledger either, does not count.
    StateReset,
    /// A halt holds in memory only: its write failed, and a restart would
    /// load the last written state, which may be unhalted.
    HaltNotPersisted,
    /// An enabled production mandate exists but no production client: live
    /// was switched off or its credentials are gone. No production order may
    /// be placed until live is back, and Status shows why.
    ProductionMandatesWhileLiveDisabled,
    /// An environment's ledger was missing or corrupt at start: it starts
    /// empty and halted. Positions opened before are unknown to the broker
    /// and need the owner.
    LedgerReset,
    /// An environment's ledger was written by a newer broker and has things
    /// this one would misunderstand. The file is kept as it is. That
    /// environment is halted and not `available`: nothing is opened, followed
    /// or closed, and its trades are not listed. Open positions have only
    /// their orders on WEEX until the newer version runs again.
    LedgerTooNew,
    /// An environment's ledger had fields of a newer broker that could be
    /// left out. A copy of the file is next to it.
    LedgerNewerFields,
    /// The last ledger write failed; that environment is halted.
    LedgerNotPersisted,
    /// The broker disabled a strategy itself: see
    /// [`StrategyStatus::disabled_reason`].
    StrategyAutoDisabled,
    /// A mandate or the last resume was signed by a device that is no longer
    /// trusted, or with another key. Found at start: that strategy is
    /// disabled ([`AutoDisable::SignerNotTrusted`]) or that environment is
    /// halted. Open trades keep their stop-loss and are followed. Gone when
    /// the owner signs again, and for a halt also when halted again.
    SignerNotTrusted,
    /// An open trade carries a [`TradeIssue`], or is not watched because its
    /// environment has no exchange client or WEEX refuses the key for
    /// positions or orders.
    TradeNeedsAttention,
}

/// Why the broker disabled a strategy by itself. Only a newly signed mandate
/// enables it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoDisable {
    WeeklyLimit,
    /// A filled entry could not be given a confirmed stop-loss.
    StopFailed,
    /// An order's outcome stayed unknown.
    OrderUnresolved,
    /// A copied position could not be closed.
    CloseFailed,
    /// The device that signed its mandate is no longer trusted, or has another
    /// key now.
    SignerNotTrusted,
}

/// Something about one trade the owner should look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradeIssue {
    /// WEEX refused an entry order.
    EntryRejected,
    /// An entry order's outcome stayed unknown and it was never found. The
    /// result of the trade can then be an estimate, as with `PnlEstimated`.
    /// Or WEEX still lists an entry order as working long after it should
    /// have ended: then `entries_resting` is true and the trade stays open.
    OrderUnresolved,
    /// A take-profit order was refused or not confirmed. The stop-loss still
    /// covers the position.
    TakeProfitMissing,
    /// The position is larger than what the copier's known orders bought, so
    /// it holds someone else's quantity or that of an unexplained order. The
    /// broker keeps the stop-loss in place but never closes such a position;
    /// the owner must, and a flatten waits for that. A purchase and a sale by
    /// the owner between two looks also end here: the sale counts as ours,
    /// so what is left counts as theirs. Only when the exits cannot be read
    /// may a close include such a quantity unnoticed.
    ForeignQuantity,
    /// No confirmed stop-loss. The broker is closing the position, unless it
    /// also holds foreign quantity.
    StopMissing,
    /// The stop-loss could not be moved; the earlier one is still in place.
    /// Stays until a later move works.
    StopMoveFailed,
    /// A partial close was not carried out. It is not sent again.
    PartialCloseFailed,
    CloseFailed,
    /// The exits were not all found; the full budgeted risk is booked as the
    /// loss.
    PnlEstimated,
    /// The owner ended this trade by hand, but WEEX shows one of its orders
    /// or a position on its symbol and side. The broker does not manage it.
    /// Ends when WEEX shows nothing any more.
    AppearedAfterRelease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradePhase {
    Open,
    /// Being closed: entries cancelled, position closed, then its
    /// conditional orders cancelled.
    Closing,
    Closed,
}

/// The values of `jarvis_weex::PositionSide`, without that crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PositionSide {
    Long,
    Short,
}

/// One copied trade as Status and Open report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeStatus {
    pub strategy_id: StrategyId,
    pub message_id: MessageId,
    pub symbol: String,
    pub side: PositionSide,
    pub phase: TradePhase,
    /// An entry order's outcome is unknown and being looked up.
    pub reconciling: bool,
    /// An entry order can still fill on WEEX. False only when that is ruled
    /// out: every entry was read as filled or cancelled, was refused or
    /// never sent, or is lost and in no list after a last cancel. A cancel
    /// that was sent counts only once the order is read as cancelled. Also
    /// true for an open trade until it was read once since the broker
    /// started.
    pub entries_resting: bool,
    /// The whole position is covered by confirmed stop-loss orders.
    pub protected: bool,
    /// Entry quantity filled so far.
    pub filled: Decimal,
    /// Quantity still open.
    pub remaining: Decimal,
    pub entry: Decimal,
    pub stop_loss: Decimal,
    /// Set while the stop-loss is being moved there.
    pub moving_stop_to: Option<Decimal>,
    /// Take-profit levels of the signal, reached or not.
    pub take_profits: Vec<Decimal>,
    /// Isolated leverage set for the trade; `None` when it was not recorded.
    pub leverage: Option<u32>,
    /// Maintenance margin rate that WEEX gave for the contract when the
    /// leverage was chosen, in percent. The higher of it and the mandate's
    /// counted. `None`: WEEX gave none that could be used, and the higher of
    /// 10 and the mandate's counted, or the trade is older than this field.
    #[serde(default)]
    pub weex_maintenance_margin_pct: Option<Decimal>,
    pub opened_at_ms: u64,
    pub closed_at_ms: Option<u64>,
    /// Realised PnL in USDT after fees, once closed.
    pub realized_pnl: Option<Decimal>,
    pub issue: Option<TradeIssue>,
    /// The owner ended it with [`BrokerRequest::Release`]. `realized_pnl` is
    /// then an assumption: at least the full budgeted risk as a loss, or 0
    /// for a trade the ledger never had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by_owner: Option<ReleaseProof>,
    /// When the broker last read both the position and its stop-loss orders
    /// and found all of it covered at the current stop-loss. Unlike
    /// `protected` it stands still while WEEX cannot be read, and also while
    /// the trade is being closed. `None` while it was not confirmed since the
    /// broker started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_confirmed_at_ms: Option<u64>,
    /// When the broker last read the position and every entry order that can
    /// still change. `None` while that did not happen since the broker
    /// started. It stands still once the trade is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at_ms: Option<u64>,
}

/// How it was known that nothing of the trade is left on WEEX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseProof {
    /// The broker read it, twice.
    SeenOnWeex,
    /// Only the owner's word: the broker has no key.
    OwnerStated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRequest {
    pub environment: Environment,
    pub strategy_id: StrategyId,
    /// The message of the `Open`.
    pub message_id: MessageId,
    /// With `side`: for a trade the ledger does not have. Otherwise a check.
    pub symbol: Option<String>,
    pub side: Option<PositionSide>,
    /// The owner says he looked on WEEX himself and the symbol has no
    /// position and no orders. Asked for only when the broker has no key.
    pub stated: bool,
    /// The code of an earlier answer. Without it nothing changes.
    pub confirm: Option<String>,
}

/// Answer to [`BrokerRequest::Release`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseReply {
    /// `None` when the ledger does not have it.
    pub trade: Option<Box<TradeStatus>>,
    pub symbol: String,
    pub orders: Vec<ReleaseOrder>,
    /// `None` when WEEX was not read.
    pub seen: Option<ReleaseSeen>,
    pub proof: ReleaseProof,
    /// What is booked as a loss at least; `None` when no budget is known and
    /// nothing is booked.
    pub assumed_loss: Option<Decimal>,
    /// Empty when the trade can be, or was, ended.
    pub refusals: Vec<ReleaseRefusal>,
    /// To repeat the request with.
    pub code: Option<String>,
    pub released: bool,
}

/// An entry order or partial close of the trade, as the ledger has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseOrder {
    pub order_id: Option<u64>,
    pub client_order_id: String,
    pub reduces: bool,
    pub quantity: Decimal,
    pub filled: Decimal,
    /// `planned`, `sent`, `live`, `done` or `not_placed`.
    pub state: String,
    /// Since when its end is overdue.
    pub unresolved_since_ms: Option<u64>,
}

/// What WEEX shows on the symbol, whoever it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSeen {
    pub positions: Vec<(PositionSide, Decimal)>,
    /// Ids of open orders.
    pub orders: Vec<u64>,
    pub conditional_orders: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseRefusal {
    SimulationOnly,
    /// Or the halt is not saved.
    NotHalted,
    RequestRunning,
    OtherSymbol,
    AlreadyClosed,
    /// WEEX did not give a complete answer.
    Unreadable,
    /// There is a position on the symbol, also when it is not the copier's.
    PositionOpen,
    OrderOpen,
    /// No order of the trade is overdue for long enough.
    NotStuck,
    /// There are key files, but they do not work. Repair them, or take them
    /// away and restart the broker.
    KeyConfigured,
    /// `stated` is needed.
    NotStated,
    /// The code is unknown or too old, or something changed since.
    CodeNotValid,
    /// The second look at WEEX comes too soon after the first.
    TooSoon,
}

/// Answer to [`BrokerRequest::Open`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum OpenReply {
    /// Orders were sent. The trade may still be filling, or already closed
    /// when nothing filled.
    Accepted { trade: Box<TradeStatus> },
    /// This message already has a trade; nothing was sent.
    Duplicate { trade: Box<TradeStatus> },
    /// The risk checks refused the signal; nothing was sent.
    Rejected { reason: Reject },
}

/// Answer to [`BrokerRequest::Status`]: states, hashes the owner signs
/// against, and booleans. Never a key, secret, signature or peer uid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReply {
    pub version: String,
    /// `JARVIS_COPIER_LIVE_ENABLED=true` on the host.
    pub live_enabled: bool,
    pub issues: Vec<Issue>,
    pub simulation: EnvironmentStatus,
    pub production: EnvironmentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentStatus {
    /// An exchange client exists for the environment.
    pub available: bool,
    /// All three API credential files are present.
    pub credentials: bool,
    pub halted: bool,
    pub flatten_pending: bool,
    pub halt_persisted: bool,
    /// This environment's state was reset at start (see [`Issue::StateReset`]),
    /// and the owner has not resumed since.
    pub reset: bool,
    /// See [`Issue::LedgerTooNew`]: `trades` and `account` are then not those
    /// of the ledger, and say nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ledger_too_new: bool,
    /// The `expected_state_sha256` a `Resume` approval for this environment
    /// must carry.
    pub halt_sha256: String,
    /// Open trades match the exchange as of the last restart; Open is
    /// refused until they do.
    pub reconciled: bool,
    pub account: AccountStatus,
    pub strategies: Vec<StrategyStatus>,
    /// Every open trade and the most recent closed ones.
    pub trades: Vec<TradeStatus>,
}

/// Account figures in USDT. PnL and use are those of the copied trades of
/// all strategies together, which is also how the limits count them. "Today"
/// is the last 24 hours, the week the last 7 days.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountStatus {
    /// Absent until the balance was read once since the start.
    pub balance: Option<AccountBalance>,
    pub pnl_24h: Decimal,
    pub pnl_7d: Decimal,
    /// Realised loss plus the risk of open trades. A mandate's limit is
    /// `daily_loss_pct` percent of `equity`.
    pub daily_used: Decimal,
    /// The same for `weekly_loss_pct`.
    pub weekly_used: Decimal,
}

/// The balance as last read; Status itself never waits for WEEX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountBalance {
    /// What the limits are taken from: an unrealised loss counts, an
    /// unrealised gain does not.
    pub equity: Decimal,
    pub available: Decimal,
    pub read_at_ms: u64,
}

/// Answer to [`BrokerRequest::Mandate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MandateReply {
    /// `None` when the strategy has none in this environment. An expired or
    /// disabled one is still returned; Status tells which it is.
    pub mandate: Option<Mandate>,
    /// The `expected_state_sha256` that the next `SetMandate` approval for
    /// this strategy must carry, from the same read as `mandate`. Without a
    /// mandate it is the SHA-256 of nothing. It also changes when the
    /// strategy is disabled, so it is not a hash of `mandate` alone.
    pub mandate_sha256: String,
}

/// Answer to [`BrokerRequest::Trade`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeReply {
    /// `None` when the ledger has no trade for this message. What that
    /// means depends on the two fields below.
    pub trade: Option<TradeStatus>,
    /// An `Open` for this message or a follow-up on it is waiting or
    /// running, also when its caller is gone, so the answer can still
    /// change. Also set while any request is still being read, as that could
    /// be one. When it is false and there is no trade, no earlier request
    /// will open one any more; whether one did depends on `ledger_since_ms`.
    pub running: bool,
    /// The ledger has every trade whose `Open` was sent after this time, on
    /// the clock of this machine. No trade means "did not open" only for
    /// those; for an earlier `Open` it means unknown, and there may be a
    /// position. It is the time at which the ledger was last started empty,
    /// or later: closed trades leave the ledger after 8 days, and this then
    /// becomes the closing time of the last one that left. The caller must
    /// store the time of sending before it connects: a later time could
    /// fall after a reset that lost the trade.
    pub ledger_since_ms: u64,
    /// `followup_id` itself is recorded on the trade and will not be carried
    /// out again. A follow-up is not recorded when its link allows none of
    /// its actions or when the trade has had too many; repeating it is safe.
    pub followup_handled: bool,
}

/// Answer to [`BrokerRequest::Symbols`]: only contracts the broker accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolsReply {
    pub symbols: Vec<SymbolLimits>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolLimits {
    pub symbol: String,
    /// Decimal places of a price and of a quantity.
    pub price_precision: u32,
    pub quantity_precision: u32,
    pub min_order_size: Decimal,
    pub max_order_size: Decimal,
    pub max_position_size: Option<Decimal>,
    pub max_leverage: u32,
    /// Per side, as a fraction.
    pub taker_fee: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyStatus {
    pub id: StrategyId,
    pub enabled: bool,
    pub environment: Environment,
    pub expires_at_ms: u64,
    /// The `expected_state_sha256` a `SetMandate` approval for this strategy
    /// must carry.
    pub mandate_sha256: String,
    /// Set when the broker disabled the strategy itself.
    pub disabled_reason: Option<AutoDisable>,
}

/// Answer to `Halt` and `Resume`: both environments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltReply {
    pub simulation: HaltState,
    pub production: HaltState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltState {
    pub halted: bool,
    pub flatten_pending: bool,
    /// False when the halt holds in memory only: the state write failed or is
    /// still waiting, and a restart would load the last written state, which
    /// may be unhalted. While it waits, a flatten that was already pending
    /// before this halt may be missing from `flatten_pending`.
    pub persisted: bool,
    /// See [`Issue::LedgerTooNew`]: a flatten closes and cancels nothing until
    /// the newer broker runs again. The owner has to do it on WEEX.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ledger_too_new: bool,
}

/// Answer to [`BrokerRequest::Followup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum FollowupReply {
    /// The follow-up is recorded and will not be carried out again. `trade`
    /// shows how far it is; `skipped` lists the actions left out.
    Applied {
        trade: Box<TradeStatus>,
        skipped: Vec<Skipped>,
    },
    /// This follow-up, or an earlier version of its text, was handled before.
    Duplicate,
    /// The target has no copied trade here, or it is closed or closing.
    NoOpenTrade,
    /// Not a reply, and the strategy has other open trades too.
    NotUnique,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    pub action: Action,
    pub reason: SkipReason,
}

/// Why an action was not carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// An edit or deletion may not cause this action.
    NotAllowedForLink,
    /// Nothing has filled yet, so there is nothing to protect or close.
    NoPosition,
    /// `update_sl` asked for another stop before anything filled. The entry
    /// orders that waited with the old one are cancelled instead.
    EntryCancelled,
    /// The position also holds quantity that is not the copier's.
    ForeignQuantity,
    /// The trade has had too many follow-ups for another partial close.
    TooManyFollowups,
    /// The same message closes the whole trade.
    ClosingAll,
    /// A code of the risk checks, such as `risk_increasing`.
    #[serde(untagged)]
    Risk(Reject),
}

/// Enable a strategy or replace its mandate (which may loosen limits).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MandateGrant {
    pub strategy_id: StrategyId,
    pub mandate: Mandate,
    /// The strategy's `mandate_sha256` from Status or [`MandateReply`], or
    /// SHA-256 of nothing for a new strategy.
    pub expected_state_sha256: String,
}

/// Lift the halt of one environment that the owner saw, and no later one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeGrant {
    pub environment: Environment,
    /// That environment's `halt_sha256` from Status.
    pub expected_state_sha256: String,
}

/// An owner approval: the operation and the signature of an owner device.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedRequest<G> {
    pub request_id: Uuid,
    pub nonce_hex: String,
    pub user_id: Uuid,
    pub device_id: Uuid,
    /// RFC 3339 in whole seconds, like `expires_at`: the signature covers
    /// seconds only, so a fraction is refused.
    #[serde(with = "time::serde::rfc3339")]
    pub issued_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    pub operation: G,
    pub signature_hex: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<BrokerRequest, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn an_edited_message_keeps_its_base_id() {
        let base = |id: &str| {
            let id = MessageId::try_from(id.to_string()).unwrap();
            id.base().to_string()
        };
        assert_eq!(base("1200"), "1200");
        assert_eq!(base("1200-e1700000000000"), "1200");
        assert_eq!(base("1200-d"), "1200");
        for other in ["1200-e", "1200-ex", "1200-7", "a-b"] {
            assert_eq!(base(other), other);
        }
    }

    #[test]
    fn parses_the_closed_request_set() {
        assert!(matches!(
            parse(r#"{"kind":"status"}"#),
            Ok(BrokerRequest::Status {})
        ));
        assert!(matches!(
            parse(r#"{"kind":"halt","flatten":true}"#),
            Ok(BrokerRequest::Halt {
                flatten: true,
                environment: None
            })
        ));
        assert!(matches!(
            parse(r#"{"kind":"halt","flatten":false,"environment":"production"}"#),
            Ok(BrokerRequest::Halt {
                flatten: false,
                environment: Some(Environment::Production)
            })
        ));
        assert!(matches!(
            parse(r#"{"kind":"disable","strategy_id":"alpha-1","environment":"simulation"}"#),
            Ok(BrokerRequest::Disable { .. })
        ));
        let open = |intent: &str| {
            parse(&format!(
                r#"{{"kind":"open","request":{{"strategy_id":"alpha","environment":"simulation",
                "message_id":"1200","posted_at_ms":1,"intent":{intent}}}}}"#
            ))
        };
        let intent = r#"{"instrument":"BTCUSDT","side":"buy","entry":{"market_and_limit":"61200"},"sl":"59800","tps":["64000"]}"#;
        assert!(matches!(open(intent), Ok(BrokerRequest::Open { .. })));
        assert!(open(&intent.replace("\"sl\"", "\"leverage\":\"5\",\"sl\"")).is_err());
        assert!(open(&intent.replace("\"59800\"", "null")).is_err());
        let followup = |link: &str, actions: &str| {
            parse(&format!(
                r#"{{"kind":"followup","request":{{"strategy_id":"alpha","environment":"simulation",
                "message_id":"1201","posted_at_ms":1,"target_message_id":"1200","link":"{link}",
                "actions":{actions}}}}}"#
            ))
        };
        let actions = r#"["tp1_hit",{"close_partial":"50"},{"update_sl":"60000"}]"#;
        for link in ["reply", "last_signal", "edit", "delete"] {
            assert!(matches!(
                followup(link, actions),
                Ok(BrokerRequest::Followup { .. })
            ));
        }
        assert!(followup("guess", actions).is_err());
        assert!(followup("reply", r#"[{"close_partial":"50","of":"all"}]"#).is_err());
    }

    #[test]
    fn refuses_unknown_kinds_fields_and_missing_fields() {
        for json in [
            r#"{"kind":"place_order"}"#,
            r#"{"kind":"withdraw","amount":"1"}"#,
            r#"{"kind":"status","extra":1}"#,
            r#"{"kind":"halt"}"#,
            r#"{"kind":"halt","flatten":"yes"}"#,
            r#"{"kind":"disable","strategy_id":"a","environment":"simulation","force":true}"#,
            r#"{"kind":"disable","strategy_id":"a"}"#,
            r#"{"kind":"halt","flatten":false,"environment":"live"}"#,
            r#"{"kind":"tighten","strategy_id":"a"}"#,
            r#"{"kind":"resume","signed":{}}"#,
            r#"{"flatten":false}"#,
            r#"[]"#,
        ] {
            assert!(parse(json).is_err(), "{json}");
        }
    }

    #[test]
    fn strategy_ids_are_bounded_and_plain() {
        let ok = "a".repeat(MAX_STRATEGY_ID_BYTES);
        assert!(StrategyId::try_from(ok).is_ok());
        for bad in [
            String::new(),
            "a".repeat(MAX_STRATEGY_ID_BYTES + 1),
            "Alpha".into(),
            "a b".into(),
            "a/../b".into(),
            "a\n".into(),
            "ä".into(),
        ] {
            assert!(StrategyId::try_from(bad.clone()).is_err(), "{bad:?}");
            let json = serde_json::json!({"kind": "disable", "strategy_id": bad, "environment": "simulation"})
                .to_string();
            assert!(parse(&json).is_err(), "{json}");
        }
    }
}
