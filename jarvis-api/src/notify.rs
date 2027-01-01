//! Owner notifications through a self-hosted ntfy server and, for approvals,
//! APNs straight to the Jarvis iOS app (docs/NOTIFICATIONS.md).
//!
//! An approval push names the device behind it (name, platform, model, IP and
//! the start of the key fingerprint): the owner's choice of 2026-11-13. The
//! text passes the ntfy and Apple servers; approving still needs the app's
//! signed flow. Handlers enqueue without waiting; one worker publishes with a
//! bounded timeout and retry, and a full queue drops the event and counts it.

pub mod apns;

use std::{
    collections::HashMap,
    fmt::Write as _,
    net::IpAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use tokio::sync::mpsc;
use url::{Host, Url};
use uuid::Uuid;

/// Environment variable naming the full publish URL including the topic.
pub const URL_ENV: &str = "JARVIS_NOTIFY_NTFY_URL";
/// Publisher access token, delivered like the other Core secrets through a
/// root-managed systemd `EnvironmentFile`.
pub const TOKEN_ENV: &str = "JARVIS_NOTIFY_NTFY_TOKEN";

const QUEUE_CAPACITY: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u32 = 3;
/// Longest one event may spend on app pushes, so an unreachable APNs never
/// holds the worker past the approval's two-minute lifetime.
const APP_PUSH_BUDGET: Duration = Duration::from_secs(30);
/// At most one push per event kind in this window; bursts collapse.
const MIN_INTERVAL: Duration = Duration::from_secs(60);
const MAX_TOKEN_BYTES: usize = 256;
const MAX_TOPIC_LEN: usize = 64;

/// Fixed ASCII (an ntfy header) with the cue a collapsed preview still shows.
const PAIRING_TITLE: &str = "New device wants to pair - verify in Jarvis";
/// Longest device name shown in a push, in characters.
const MAX_NAME_CHARS: usize = 40;
/// Longest platform and model shown in a push, in characters.
const MAX_PLATFORM_CHARS: usize = 32;
/// Longest reminder title shown in a push, in characters.
const MAX_REMINDER_CHARS: usize = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotifyEvent {
    /// Monthly LLM spend reached 90% of the hard budget.
    BudgetNinetyPercent,
    /// A new device pairing request awaits approval in the app.
    PairingRequested(DeviceInfo),
    /// Another pairing request arrived inside the coalescing window; fixed
    /// text, so it cannot leave stale device details on the phone.
    PairingAgain,
    /// A signed-in device asks another device to approve its unlock.
    UnlockRequested(DeviceInfo),
    /// A scheduled job has something for the owner.
    JobResult(JobResult),
    /// Something about a copied trade the owner has to look at.
    Copier(CopierAlert),
}

/// Fixed texts without a name, amount or message. One says for how many
/// minutes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CopierAlert {
    /// The broker does not confirm that the entry orders of a stopped channel
    /// are gone.
    StopUnconfirmed,
    /// The same after a halt, or a position is still to be closed.
    HaltUnconfirmed,
    /// A halt was asked, and the broker has not said that it halted.
    HaltUnanswered,
    /// A device was revoked while an entry was leaving.
    RevokedUnsettled,
    /// A trade is no longer in the broker's ledger.
    TradeGone,
    /// It cannot be found out what became of an entry.
    OutcomeLost,
    /// The broker has a trade that Core did not send.
    UnknownTrade,
    /// The broker does not answer while trades are open.
    BrokerSilent,
    /// A channel has an open trade, and the device that approved it was revoked.
    ApprovalRevoked,
    /// The same, and the approval itself does not verify.
    ApprovalInvalid,
    /// The limits of a channel or the last resume were signed by a device that
    /// the broker no longer trusts.
    SignerNotTrusted,
    /// The broker has limits signed by the owner and no list of devices to
    /// check them with.
    TrustedKeysMissing,
    /// The broker could not use its state at its start, and is halted.
    StateReset,
    /// The exchange shows something of a trade that the owner ended by hand.
    AppearedAfterRelease,
    /// A position that the broker has to close is still there.
    CloseFailed,
    /// The broker has not confirmed the stop-loss of open trades, or not read
    /// whether their entries were filled, for this many minutes.
    Unconfirmed(u64),
    /// It has again, for all of them.
    ConfirmedAgain,
    /// An instruction about a trade was not carried out, or not surely.
    Followup(FollowupAlert),
}

/// Why, in fixed texts like those of [`CopierAlert`]. Only a late close also
/// says how many minutes late it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FollowupAlert {
    Late,
    /// It is not known which trade it is about, or that one is not open.
    NoTrade,
    /// An entry was edited into something else, or another side or instrument.
    EditedEntry,
    /// More than the stop-loss of an entry was edited.
    EntryEdit,
    /// An entry was edited while it was sent, and opened nothing.
    EntryNotSent,
    /// An entry was edited into a cancel, which the broker took.
    EntryCancelled,
    /// The stop-loss of an entry was changed before it filled. The broker
    /// cancels such an entry.
    EntryStopChanged,
    /// The whole trade was closed, this many minutes after the message.
    LateClose(i64),
    /// The same, and not or not fully carried out.
    LateCloseFailed(i64),
    /// Two versions of the channel's settings read it differently.
    Versions,
    /// The settings its trade was opened with do not count any more.
    SettingsRefused,
    /// Not a reply, while the channel has more than one open trade.
    NotUnique,
    /// The broker left a part out.
    LeftOut,
    /// It was edited after the first text was carried out.
    EditIgnored,
    Unconfirmed,
    Failed,
    /// Not seen at all, perhaps.
    Missed,
}

/// What a scheduled job's push says (docs/SCHEDULED_JOBS.md).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobResult {
    /// A research run ended; content-free, the answer stays in Jarvis.
    Prompt,
    /// A reminder with the owner's title, cleaned like a device name. Each
    /// job's pushes stand on their own: no window, no shared collapse id.
    Reminder { job: Uuid, title: String },
    /// The Home Node disks at or above the job's threshold, with their use.
    Disk(Vec<(&'static str, u8)>),
    /// Jarvis made a research job for itself: its title, cleaned like a
    /// reminder's, and Core's description of its schedule. Like a reminder,
    /// each stands on its own.
    Created {
        job: Uuid,
        title: String,
        schedule: String,
    },
    /// The morning check newly proposed this many urgent things to fix; a
    /// count only, so the lock screen shows nothing else.
    HealthUrgent(u8),
}

/// The device behind an approval push, as Core stored it. Untrusted: a new
/// device chooses its own name, so [`NotifyEvent::alert`] cleans every field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub platform: String,
    pub model: Option<String>,
    pub ip: Option<String>,
    /// Lowercase hex SHA-256 of the device key.
    pub fingerprint: Option<String>,
}

impl NotifyEvent {
    fn kind(&self) -> &'static str {
        match self {
            Self::BudgetNinetyPercent => "budget",
            Self::PairingRequested(_) | Self::PairingAgain => "pairing",
            Self::UnlockRequested(_) => "unlock",
            Self::JobResult(JobResult::Prompt) => "job",
            Self::JobResult(JobResult::Reminder { .. }) => "reminder",
            Self::JobResult(JobResult::Disk(_)) => "disk",
            Self::JobResult(JobResult::Created { .. }) => "job_created",
            Self::JobResult(JobResult::HealthUrgent(_)) => "health",
            // Each on its own, so one never hides another.
            Self::Copier(CopierAlert::StopUnconfirmed) => "copier_stop",
            Self::Copier(CopierAlert::HaltUnconfirmed) => "copier_halt",
            Self::Copier(CopierAlert::HaltUnanswered) => "copier_halt_asked",
            Self::Copier(CopierAlert::RevokedUnsettled) => "copier_revoked",
            Self::Copier(CopierAlert::TradeGone) => "copier_gone",
            Self::Copier(CopierAlert::OutcomeLost) => "copier_lost",
            Self::Copier(CopierAlert::UnknownTrade) => "copier_unknown",
            Self::Copier(CopierAlert::BrokerSilent) => "copier_silent",
            Self::Copier(CopierAlert::ApprovalRevoked) => "copier_approval_revoked",
            Self::Copier(CopierAlert::ApprovalInvalid) => "copier_approval_invalid",
            Self::Copier(CopierAlert::SignerNotTrusted) => "copier_signer",
            Self::Copier(CopierAlert::TrustedKeysMissing) => "copier_keys",
            Self::Copier(CopierAlert::StateReset) => "copier_reset",
            Self::Copier(CopierAlert::AppearedAfterRelease) => "copier_appeared",
            Self::Copier(CopierAlert::CloseFailed) => "copier_close",
            Self::Copier(CopierAlert::Unconfirmed(_)) => "copier_unconfirmed",
            Self::Copier(CopierAlert::ConfirmedAgain) => "copier_confirmed",
            Self::Copier(CopierAlert::Followup(alert)) => match alert {
                FollowupAlert::Late => "copier_followup_late",
                FollowupAlert::NoTrade => "copier_followup_no_trade",
                FollowupAlert::EditedEntry => "copier_followup_entry",
                FollowupAlert::EntryEdit => "copier_followup_entry_edit",
                FollowupAlert::EntryNotSent => "copier_followup_entry_not_sent",
                FollowupAlert::EntryCancelled => "copier_followup_entry_cancelled",
                FollowupAlert::EntryStopChanged => "copier_followup_entry_stop_changed",
                FollowupAlert::LateClose(_) => "copier_followup_late_close",
                FollowupAlert::LateCloseFailed(_) => "copier_followup_late_close_failed",
                FollowupAlert::Versions => "copier_followup_versions",
                FollowupAlert::SettingsRefused => "copier_followup_settings",
                FollowupAlert::NotUnique => "copier_followup_not_unique",
                FollowupAlert::LeftOut => "copier_followup_left_out",
                FollowupAlert::EditIgnored => "copier_followup_edit",
                FollowupAlert::Unconfirmed => "copier_followup_unconfirmed",
                FollowupAlert::Failed => "copier_followup_failed",
                FollowupAlert::Missed => "copier_followup_missed",
            },
        }
    }

    /// What a later push replaces on the phone: the kind, or one reminder.
    fn collapse_id(&self) -> String {
        match self {
            Self::JobResult(JobResult::Reminder { job, .. }) => format!("reminder-{job}"),
            Self::JobResult(JobResult::Created { job, .. }) => format!("job-created-{job}"),
            other => other.kind().to_string(),
        }
    }

    /// Title and body, the same for ntfy and APNs. Titles are fixed ASCII
    /// because ntfy takes the title as an HTTP header; device text only ever
    /// goes into the body.
    fn alert(&self) -> (&'static str, String) {
        match self {
            Self::BudgetNinetyPercent => ("Jarvis", "Budget reached 90% this month".to_string()),
            // Trusted fields first; the device-chosen name and model come
            // quoted and labelled, so they cannot pose as the IP or the key.
            Self::PairingRequested(device) => {
                let mut body = String::new();
                if let Some(ip) = device
                    .ip
                    .as_deref()
                    .and_then(|ip| ip.parse::<IpAddr>().ok())
                {
                    let _ = write!(body, "IP {ip} · ");
                }
                let _ = write!(body, "{} · {}", platform(device), named(device));
                if let Some(model) = device.model.as_deref() {
                    let model = clean(&unspoofable(model), MAX_PLATFORM_CHARS, "");
                    if !model.is_empty() {
                        let _ = write!(body, " ({model})");
                    }
                }
                match device
                    .fingerprint
                    .as_deref()
                    .filter(|key| crate::validation::is_hex_of_len(key, 64))
                {
                    Some(key) => {
                        let _ = write!(
                            body,
                            "\nKey {} {} {} {}… Compare the full fingerprint in Jarvis before approving.",
                            &key[..4],
                            &key[4..8],
                            &key[8..12],
                            &key[12..16]
                        );
                    }
                    None => {
                        body.push_str("\nCompare the key fingerprint in Jarvis before approving.")
                    }
                }
                (PAIRING_TITLE, body)
            }
            Self::PairingAgain => (
                PAIRING_TITLE,
                "Another device also asks to pair — check every request in Jarvis.".to_string(),
            ),
            Self::UnlockRequested(device) => (
                "Device asks to unlock Jarvis",
                format!(
                    "{} device {}. Open Jarvis to approve or deny.",
                    platform(device),
                    named(device)
                ),
            ),
            Self::JobResult(JobResult::Prompt) => (
                "Jarvis",
                "A scheduled job has a result — open Jarvis".to_string(),
            ),
            Self::JobResult(JobResult::Reminder { title, .. }) => (
                "Jarvis reminder",
                clean(&unspoofable(title), MAX_REMINDER_CHARS, "Reminder"),
            ),
            Self::JobResult(JobResult::Disk(full)) => (
                "Jarvis",
                full.iter()
                    .map(|(label, percent)| format!("Disk {label} at {percent}%"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Self::JobResult(JobResult::Created {
                title, schedule, ..
            }) => (
                "Jarvis added a research job",
                format!(
                    "{} — {}",
                    clean(&unspoofable(title), MAX_REMINDER_CHARS, "Research"),
                    clean(schedule, MAX_REMINDER_CHARS, "")
                ),
            ),
            Self::Copier(CopierAlert::Followup(FollowupAlert::LateClose(minutes))) => (
                "Signal copier needs you",
                format!("An instruction to close a copied trade was carried out {minutes} minutes late. Check the result on the exchange."),
            ),
            Self::Copier(CopierAlert::Followup(FollowupAlert::LateCloseFailed(minutes))) => (
                "Signal copier needs you",
                format!("An instruction to close a copied trade was {minutes} minutes late, and the trade is not surely closed. Check it on the exchange and close it there."),
            ),
            Self::Copier(CopierAlert::Unconfirmed(minutes)) => (
                "Signal copier needs you",
                format!("The broker has not been able to confirm one or more copied trades for at least {minutes} minutes. A position may have no stop-loss, or a waiting entry order may have been filled. Check them on the exchange."),
            ),
            Self::Copier(CopierAlert::ConfirmedAgain) => (
                "Signal copier",
                "The open copied trades are confirmed again, each position with its stop-loss. Trades that are being closed are not part of this message.".into(),
            ),
            Self::Copier(alert) => (
                "Signal copier needs you",
                match alert {
                    CopierAlert::StopUnconfirmed => {
                        "A channel was stopped, but it is not confirmed that all its waiting entry orders are gone. Check them on the exchange."
                    }
                    CopierAlert::HaltUnconfirmed => {
                        "The copier was halted, but it is not confirmed that all waiting entry orders are gone and all positions to be closed are closed. Check them on the exchange."
                    }
                    CopierAlert::HaltUnanswered => {
                        "A halt was asked, but the copier broker has not confirmed it. Entry orders may still be waiting. Check the exchange, and halt again."
                    }
                    CopierAlert::RevokedUnsettled => {
                        "A device was revoked, but one copied trade that was being sent may still open. Check the copier, or halt it."
                    }
                    CopierAlert::TradeGone => {
                        "The broker no longer knows one or more copied trades. Check on the exchange whether they are still open."
                    }
                    CopierAlert::OutcomeLost => {
                        "It is not known whether one or more entries were opened. Check the exchange for a position."
                    }
                    CopierAlert::UnknownTrade => {
                        "The broker has one or more copied trades that Jarvis does not know. Check them on the exchange."
                    }
                    CopierAlert::BrokerSilent => {
                        "The copier broker has not answered for 5 minutes while copied trades may be open."
                    }
                    CopierAlert::ApprovalRevoked => {
                        "The device that approved a copied channel was revoked. New signals are not copied. Instructions about its open trades still are. To copy it again, approve the channel again."
                    }
                    CopierAlert::ApprovalInvalid => {
                        "A copied channel has an open trade, but its approval does not verify. Its messages are not followed. Check the open trades and the settings of your channels."
                    }
                    CopierAlert::SignerNotTrusted => {
                        "A device that signed trading limits or a resume is no longer trusted. The copier opens nothing new on its signature. Open trades keep their stop-loss and are still followed. To go on, sign the limits again and resume."
                    }
                    CopierAlert::TrustedKeysMissing => {
                        "The copier cannot read which devices are trusted, or none is. It opens nothing new. Open trades keep their stop-loss and are still followed. Trust your device on the Home Node and restart the copier broker."
                    }
                    CopierAlert::StateReset => {
                        "The copier was reset and is halted. A request to close everything may be lost. Check the open trades. To copy again, sign the limits and resume."
                    }
                    CopierAlert::AppearedAfterRelease => {
                        "The exchange shows an order or a position of a copied trade that you ended by hand. The broker leaves it alone. Check it on the exchange and close it there."
                    }
                    CopierAlert::CloseFailed => {
                        "The broker has not been able to close a copied trade. Its position may have no stop-loss. Check it on the exchange and close it there."
                    }
                    // Above.
                    CopierAlert::Unconfirmed(_) | CopierAlert::ConfirmedAgain => "",
                    CopierAlert::Followup(alert) => match alert {
                        FollowupAlert::Late => {
                            "An instruction about a copied trade came in too late and was not carried out. Check the open trades."
                        }
                        FollowupAlert::NoTrade => {
                            "An instruction was not carried out, because it is not clear which open trade it is about. Check the open trades."
                        }
                        FollowupAlert::EditedEntry => {
                            "An entry was edited into something else. That was not followed. Check the open trades."
                        }
                        FollowupAlert::EntryEdit => {
                            "An entry was edited after it was sent. New targets and entry prices are not followed. Check the trade."
                        }
                        FollowupAlert::EntryNotSent => {
                            "An entry was edited while it was being sent. It opened no trade, and the edited entry was not sent either."
                        }
                        FollowupAlert::EntryCancelled => {
                            "An entry was edited into a cancellation. Its orders that still wait are being cancelled. A position that is already open stays, with its stop-loss."
                        }
                        FollowupAlert::EntryStopChanged => {
                            "The stop-loss of an entry was changed before it was filled. Its waiting orders are being cancelled, and no new order was placed. Check the trade."
                        }
                        // Above, with the minutes.
                        FollowupAlert::LateClose(_) | FollowupAlert::LateCloseFailed(_) => "",
                        FollowupAlert::Versions => {
                            "An instruction was not carried out, because the settings of its channel have changed since the trade was opened. Check the open trades."
                        }
                        FollowupAlert::SettingsRefused => {
                            "An instruction was not carried out, because the approval its trade was opened with no longer counts. Check the open trades."
                        }
                        FollowupAlert::NotUnique => {
                            "An instruction was not carried out, because its channel has more than one open trade. Check the open trades."
                        }
                        FollowupAlert::LeftOut => {
                            "The broker carried out an instruction about a copied trade only in part, or not at all. Check the trade."
                        }
                        FollowupAlert::EditIgnored => {
                            "An instruction was edited after it was sent. The edit was not followed. Check the trade."
                        }
                        FollowupAlert::Unconfirmed => {
                            "It is not confirmed that an instruction about a copied trade was carried out. Check the trade."
                        }
                        FollowupAlert::Failed => {
                            "An instruction about a copied trade could not be carried out. Check the trade."
                        }
                        FollowupAlert::Missed => {
                            "Messages of a copied channel may have been missed while a copied trade is open. Check the channel and the trade."
                        }
                    },
                }
                .to_string(),
            ),
            Self::JobResult(JobResult::HealthUrgent(count)) => (
                "Jarvis",
                format!(
                    "Morning check: {count} urgent {} to fix",
                    if *count == 1 { "thing" } else { "things" }
                ),
            ),
        }
    }

    fn priority(&self) -> &'static str {
        match self {
            Self::BudgetNinetyPercent
            | Self::JobResult(_)
            | Self::Copier(CopierAlert::ConfirmedAgain) => "default",
            Self::PairingRequested(_)
            | Self::PairingAgain
            | Self::UnlockRequested(_)
            | Self::Copier(_) => "high",
        }
    }

    fn tags(&self) -> &'static str {
        match self {
            Self::BudgetNinetyPercent => "moneybag",
            Self::PairingRequested(_) | Self::PairingAgain => "key",
            Self::UnlockRequested(_) => "lock",
            Self::JobResult(JobResult::Prompt | JobResult::Created { .. }) => "mag",
            Self::JobResult(JobResult::Reminder { .. }) => "bell",
            Self::JobResult(JobResult::Disk(_)) => "floppy_disk",
            Self::JobResult(JobResult::HealthUrgent(_)) | Self::Copier(_) => "warning",
        }
    }

    /// Deep link the app opens when the notification is tapped, if it has a
    /// page for it.
    fn click(&self) -> Option<&'static str> {
        Some(match self {
            Self::BudgetNinetyPercent => "jarvis://health/usage",
            Self::PairingRequested(_) | Self::PairingAgain => "jarvis://approvals/pairing",
            Self::UnlockRequested(_) => "jarvis://approvals/unlock",
            Self::JobResult(_) => "jarvis://jobs",
            // ponytail: no page yet. Point it at the copier's once the app has one.
            Self::Copier(_) => return None,
        })
    }
}

/// The device-chosen name in fixed quotes, or `without a name`.
fn named(device: &DeviceInfo) -> String {
    match clean(&unspoofable(&device.name), MAX_NAME_CHARS, "") {
        name if name.is_empty() => "without a name".to_string(),
        name => format!("named “{name}”"),
    }
}

/// Device text that cannot fake a field or a link: separators and quotes
/// become `-`; `/` and `:` (which ntfy turns into links) are dropped.
// ponytail: a denylist of look-alikes; switch to an allowlist of letters,
// digits and plain punctuation if it keeps growing.
fn unspoofable(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, '/' | ':' | '／' | '：' | '∕'))
        .map(|c| match c {
            '·' | '\u{387}' | '•' | '‧' | '∙' | '⋅' | '⸱' | '・' | '･' | '"' | '\'' | '`' | '“'
            | '”' | '‘' | '’' | '„' | '‟' | '«' | '»' | '‹' | '›' | '「' | '」' | '＂' | '＇'
            | '❝' | '❞' | '〝' | '〞' | '״' => '-',
            c => c,
        })
        .collect()
}

fn platform(device: &DeviceInfo) -> String {
    match device.platform.as_str() {
        "ios" => "iOS".to_string(),
        "macos" => "macOS".to_string(),
        "android" => "Android".to_string(),
        "windows" => "Windows".to_string(),
        "linux" => "Linux".to_string(),
        other => clean(&unspoofable(other), MAX_PLATFORM_CHARS, "Unknown"),
    }
}

/// Device-chosen text made safe to show: control, bidi and other hidden
/// characters dropped, whitespace runs (line breaks included) collapsed to one
/// space, at most `max` characters; `fallback` when nothing visible is left.
fn clean(value: &str, max: usize, fallback: &str) -> String {
    let visible: String = value
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !crate::validation::is_hidden_char(*c))
        .collect();
    let words = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.is_empty() {
        fallback.to_string()
    } else if words.chars().count() <= max {
        words
    } else {
        words.chars().take(max - 1).chain(['…']).collect()
    }
}

/// Whose devices an approval push goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Audience {
    pub user: Uuid,
    /// The device that asked; it never receives its own approval push.
    pub except: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Job {
    event: NotifyEvent,
    /// Only approvals have one; they also go to the user's app push targets.
    audience: Option<Audience>,
}

/// The validated ntfy publish URL and bearer token.
pub struct Ntfy {
    url: Url,
    token: HeaderValue,
}

impl Ntfy {
    pub fn parse(raw_url: &str, token: &str) -> Result<Self, &'static str> {
        Ok(Self {
            url: parse_url(raw_url)?,
            token: parse_token(token.as_bytes())?,
        })
    }
}

/// Cheap to clone. The default value is disabled and ignores every event.
#[derive(Clone, Default)]
pub struct Notifier {
    inner: Option<Arc<Inner>>,
}

type WindowKey = (&'static str, Option<Uuid>);

struct Inner {
    queue: mpsc::Sender<Job>,
    /// Per kind and requesting device, so one device's request never hides
    /// another's: the window start, and whether its one `PairingAgain` went
    /// out.
    last_sent: Mutex<HashMap<WindowKey, (Instant, bool)>>,
    /// (year, month) in UTC of the last budget notification, matching the
    /// calendar month `jarvis_usage::month_total_eur` sums over.
    budget_month: Mutex<Option<(i32, u8)>>,
    dropped: AtomicU64,
    /// ntfy pushes that failed after their retries, counted by the worker.
    failed: Arc<AtomicU64>,
}

impl Notifier {
    /// Spawn the publish worker for the configured channels; with neither,
    /// notifications stay off. `Err` is a stable, non-sensitive reason.
    pub fn start(
        ntfy: Option<Ntfy>,
        apns: Option<(apns::Config, jarvis_store::Database)>,
    ) -> Result<Self, &'static str> {
        let apns = apns
            .map(|(config, db)| apns::Apns::new(config, db, REQUEST_TIMEOUT))
            .transpose()?;
        if ntfy.is_none() && apns.is_none() {
            return Ok(Self::default());
        }
        start_with(ntfy, apns, REQUEST_TIMEOUT, FIRST_BACKOFF)
    }

    fn with_queue(queue: mpsc::Sender<Job>, failed: Arc<AtomicU64>) -> Self {
        Self {
            inner: Some(Arc::new(Inner {
                queue,
                last_sent: Mutex::new(HashMap::new()),
                budget_month: Mutex::new(None),
                dropped: AtomicU64::new(0),
                failed,
            })),
        }
    }

    /// Pushes dropped on a full queue or failed after their retries since
    /// the last call that took them (`take`), for the morning check.
    // ponytail: in memory, resets on restart; app pushes (APNs) are not
    // counted. Persist or widen it if the check needs more.
    pub fn delivery_failures(&self, take: bool) -> u64 {
        let read = |counter: &AtomicU64| {
            if take {
                counter.swap(0, Ordering::Relaxed)
            } else {
                counter.load(Ordering::Relaxed)
            }
        };
        self.inner.as_ref().map_or(0, |inner| {
            read(&inner.dropped).saturating_add(read(&inner.failed))
        })
    }

    /// Enqueue without waiting. Repeats within `MIN_INTERVAL` are coalesced;
    /// a full queue drops the event and counts it. Returns whether it was not
    /// dropped; when notifications are off there is nothing to drop.
    pub fn notify(&self, event: NotifyEvent) -> bool {
        self.enqueue(Job {
            event,
            audience: None,
        })
    }

    /// Like `notify`, and also push to all of `user`'s app push targets.
    pub fn notify_user(&self, event: NotifyEvent, user: Uuid) -> bool {
        self.enqueue(Job {
            event,
            audience: Some(Audience { user, except: None }),
        })
    }

    /// Like `notify`, and also push to `user`'s app push targets except the
    /// requesting device.
    pub fn notify_approval(&self, event: NotifyEvent, user: Uuid, except: Option<Uuid>) {
        self.enqueue(Job {
            event,
            audience: Some(Audience { user, except }),
        });
    }

    /// The first event in a window wins. The first later pairing request in
    /// the window sends one `PairingAgain` (fixed text, same collapse id);
    /// anything after that sends nothing until the window ends.
    fn enqueue(&self, mut job: Job) -> bool {
        let kind = job.event.kind();
        let key = (kind, job.audience.and_then(|audience| audience.except));
        let Some(inner) = &self.inner else {
            return true;
        };
        let now = Instant::now();
        // A reminder is its job's whole point, and the owner always hears of
        // a job Jarvis made; the jobs' own limits bound both.
        if !matches!(
            job.event,
            NotifyEvent::JobResult(JobResult::Reminder { .. } | JobResult::Created { .. })
        ) {
            let mut last = inner
                .last_sent
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            match last.get_mut(&key) {
                Some((at, again)) if now.duration_since(*at) < MIN_INTERVAL => {
                    if *again || !matches!(job.event, NotifyEvent::PairingRequested(_)) {
                        return false;
                    }
                    *again = true;
                    job.event = NotifyEvent::PairingAgain;
                }
                _ => {
                    last.insert(key, (now, false));
                }
            }
        }
        let queued = inner.queue.try_send(job).is_ok();
        if !queued {
            let dropped = inner.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::warn!(kind, dropped, "owner notification queue full; dropped");
        }
        queued
    }

    /// Call after every refresh of this month's spend.
    // ponytail: the month is read here, not with the spend total; a refresh
    // racing the UTC month boundary can attribute last month's total to the
    // new month. Pass the month in from the usage query if that matters.
    pub fn budget_spend(&self, spent_cents: u64, budget_cents: u64) {
        if self.budget_crossed(spent_cents, budget_cents, current_month()) {
            self.notify(NotifyEvent::BudgetNinetyPercent);
        }
    }

    /// Startup: a month already at or above 90% counts as notified, so a
    /// restart does not repeat the push.
    pub fn seed_budget(&self, spent_cents: u64, budget_cents: u64) {
        self.budget_crossed(spent_cents, budget_cents, current_month());
    }

    /// True the first time in `month` that spend reaches 90% of the budget.
    // ponytail: in-memory marker, so a crash between crossing and delivery
    // loses that month's push; persist it if that ever matters.
    fn budget_crossed(&self, spent_cents: u64, budget_cents: u64, month: (i32, u8)) -> bool {
        let Some(inner) = &self.inner else {
            return false;
        };
        if budget_cents == 0 || u128::from(spent_cents) * 10 < u128::from(budget_cents) * 9 {
            return false;
        }
        let mut marker = inner
            .budget_month
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if *marker == Some(month) {
            return false;
        }
        *marker = Some(month);
        true
    }
}

fn current_month() -> (i32, u8) {
    let now = time::OffsetDateTime::now_utc();
    (now.year(), u8::from(now.month()))
}

fn start_with(
    ntfy: Option<Ntfy>,
    apns: Option<apns::Apns>,
    timeout: Duration,
    backoff: Duration,
) -> Result<Notifier, &'static str> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        // Never forward the token to another origin or a proxy.
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| "notification client unavailable")?;
    let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
    let failed = Arc::new(AtomicU64::new(0));
    tokio::spawn(run(client, ntfy, apns, receiver, backoff, failed.clone()));
    Ok(Notifier::with_queue(queue, failed))
}

async fn run(
    client: reqwest::Client,
    ntfy: Option<Ntfy>,
    mut apns: Option<apns::Apns>,
    mut receiver: mpsc::Receiver<Job>,
    backoff: Duration,
    failed: Arc<AtomicU64>,
) {
    while let Some(job) = receiver.recv().await {
        // The app push first: an approval expires within minutes, and a slow
        // ntfy must not hold it back.
        if let (Some(apns), Some(audience)) = (apns.as_mut(), job.audience) {
            apns.send(&job.event, audience, backoff).await;
        }
        if let Some(ntfy) = &ntfy {
            if !publish_with_retry(&client, ntfy, &job.event, backoff).await {
                failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Whether the push went out.
async fn publish_with_retry(
    client: &reqwest::Client,
    ntfy: &Ntfy,
    event: &NotifyEvent,
    backoff: Duration,
) -> bool {
    let mut delay = backoff;
    for attempt in 1..=MAX_ATTEMPTS {
        match publish(client, &ntfy.url, &ntfy.token, event).await {
            Ok(()) => {
                tracing::info!(kind = event.kind(), "owner notification sent");
                return true;
            }
            Err(retry) if retry && attempt < MAX_ATTEMPTS => {
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            Err(_) => {
                tracing::warn!(kind = event.kind(), attempt, "owner notification failed");
                break;
            }
        }
    }
    false
}

/// `Err(true)` is worth retrying (transport error, 429, 5xx).
async fn publish(
    client: &reqwest::Client,
    url: &Url,
    token: &HeaderValue,
    event: &NotifyEvent,
) -> Result<(), bool> {
    let (title, body) = event.alert();
    let mut request = client
        .post(url.clone())
        .header(AUTHORIZATION, token.clone())
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header("Title", title)
        .header("Priority", event.priority())
        .header("Tags", event.tags())
        .body(body);
    if let Some(link) = event.click() {
        request = request.header("Click", link);
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => Ok(()),
        Ok(response) => {
            let status = response.status();
            tracing::warn!(
                kind = event.kind(),
                status = status.as_u16(),
                "ntfy refused owner notification"
            );
            Err(status.as_u16() == 429 || status.is_server_error())
        }
        Err(error) => {
            // `without_url`: the topic is part of the URL and stays out of logs.
            tracing::warn!(kind = event.kind(), error = %error.without_url(), "ntfy unreachable");
            Err(true)
        }
    }
}

/// `http` only to a loopback address, otherwise `https`; no credentials,
/// query or fragment; the path is exactly one ntfy topic name.
pub fn parse_url(raw: &str) -> Result<Url, &'static str> {
    let url = Url::parse(raw.trim()).map_err(|_| "notification URL is invalid")?;
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => false,
    };
    let scheme_ok = match url.scheme() {
        "https" => url.host().is_some(),
        "http" => loopback,
        _ => false,
    };
    if !scheme_ok {
        return Err("notification URL must be https or loopback http");
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("notification URL must not carry credentials, query or fragment");
    }
    let topic = url.path().strip_prefix('/').unwrap_or_default();
    if topic.is_empty()
        || topic.len() > MAX_TOPIC_LEN
        || !topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("notification URL path must be a single ntfy topic");
    }
    Ok(url)
}

fn parse_token(raw: &[u8]) -> Result<HeaderValue, &'static str> {
    let token = std::str::from_utf8(raw)
        .map_err(|_| "notification token is invalid")?
        .trim();
    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err("notification token is invalid");
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "notification token is invalid")?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_pushes_say_little_and_clean_the_title() {
        let (title, body) = NotifyEvent::JobResult(JobResult::Prompt).alert();
        assert_eq!(
            (title, body.as_str()),
            ("Jarvis", "A scheduled job has a result — open Jarvis")
        );
        let job = Uuid::now_v7();
        let reminder = NotifyEvent::JobResult(JobResult::Reminder {
            job,
            title: format!(
                "Call\u{202E} the\nbank: https://x \"now\" {}",
                "a".repeat(80)
            ),
        });
        assert_eq!(reminder.collapse_id(), format!("reminder-{job}"));
        let (title, body) = reminder.alert();
        assert_eq!(title, "Jarvis reminder");
        assert!(body.starts_with("Call the bank httpsx -now- aaa"), "{body}");
        assert_eq!(body.chars().count(), MAX_REMINDER_CHARS);
        assert_eq!(
            NotifyEvent::JobResult(JobResult::Reminder {
                job,
                title: " ".into()
            })
            .alert()
            .1,
            "Reminder"
        );
        let disk = NotifyEvent::JobResult(JobResult::Disk(vec![("system", 85), ("data", 91)]));
        assert_eq!(disk.alert().1, "Disk system at 85%, Disk data at 91%");
        assert_eq!(disk.collapse_id(), "disk");
        assert_eq!(disk.click(), Some("jarvis://jobs"));
        let created = NotifyEvent::JobResult(JobResult::Created {
            job,
            title: "Rust\u{202E} releases: https://x".into(),
            schedule: "weekly on Monday at 08:00".into(),
        });
        assert_eq!(
            created.alert(),
            (
                "Jarvis added a research job",
                "Rust releases httpsx — weekly on Monday at 08:00".to_string()
            )
        );
        assert_eq!(created.collapse_id(), format!("job-created-{job}"));
        assert_eq!(created.click(), Some("jarvis://jobs"));
        let health = NotifyEvent::JobResult(JobResult::HealthUrgent(2));
        assert_eq!(
            health.alert(),
            (
                "Jarvis",
                "Morning check: 2 urgent things to fix".to_string()
            )
        );
        assert_eq!(
            NotifyEvent::JobResult(JobResult::HealthUrgent(1)).alert().1,
            "Morning check: 1 urgent thing to fix"
        );
        assert_eq!(health.collapse_id(), "health");
        assert_eq!(health.click(), Some("jarvis://jobs"));
        for event in [
            reminder,
            disk,
            created,
            health,
            NotifyEvent::JobResult(JobResult::Prompt),
        ] {
            assert!(event.alert().0.is_ascii());
        }
    }
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::mpsc::UnboundedReceiver,
        time::timeout,
    };

    /// Loopback-only ntfy stand-in. `status: None` accepts and never answers.
    async fn mock(status: Option<u16>) -> (String, UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/jarvis-test", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let sender = sender.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    loop {
                        let read = socket.read(&mut chunk).await.unwrap_or(0);
                        raw.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&raw).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length: "))
                                .and_then(|value| value.parse::<usize>().ok())
                                .unwrap_or(0);
                            if body.len() >= length {
                                break;
                            }
                        }
                        if read == 0 {
                            break;
                        }
                    }
                    let _ = sender.send(String::from_utf8_lossy(&raw).to_string());
                    match status {
                        Some(code) => {
                            let reply = format!(
                                "HTTP/1.1 {code} Fixture\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(reply.as_bytes()).await;
                        }
                        None => tokio::time::sleep(Duration::from_secs(30)).await,
                    }
                });
            }
        });
        (url, receiver)
    }

    fn fast(url: &str) -> Notifier {
        start_with(
            Some(Ntfy::parse(url, "tk_fixture\n").unwrap()),
            None,
            Duration::from_millis(200),
            Duration::from_millis(10),
        )
        .unwrap()
    }

    async fn next(receiver: &mut UnboundedReceiver<String>) -> String {
        timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("request within 5s")
            .unwrap()
    }

    async fn nothing_more(receiver: &mut UnboundedReceiver<String>) {
        assert!(timeout(Duration::from_millis(300), receiver.recv())
            .await
            .is_err());
    }

    fn pairing() -> NotifyEvent {
        NotifyEvent::PairingRequested(DeviceInfo {
            name: "Gus’s iPad".into(),
            platform: "ios".into(),
            model: Some("iPad14,1".into()),
            ip: Some("192.0.2.7".into()),
            fingerprint: Some("a1b2c3d4e5f60718".repeat(4)),
        })
    }

    fn unlock() -> NotifyEvent {
        NotifyEvent::UnlockRequested(DeviceInfo {
            name: "Work laptop".into(),
            platform: "linux".into(),
            ..DeviceInfo::default()
        })
    }

    #[tokio::test]
    async fn publishes_the_alert_with_the_bearer_token() {
        let (url, mut requests) = mock(Some(200)).await;
        fast(&url).notify(pairing());
        let request = next(&mut requests).await;
        assert!(request.starts_with("POST /jarvis-test HTTP/1.1\r\n"));
        for header in [
            "authorization: Bearer tk_fixture\r\n",
            "title: New device wants to pair - verify in Jarvis\r\n",
            "priority: high\r\n",
            "tags: key\r\n",
            "click: jarvis://approvals/pairing\r\n",
        ] {
            assert!(request.contains(header), "missing {header:?}");
        }
        assert!(request.ends_with(
            "\r\n\r\nIP 192.0.2.7 · iOS · named “Gus-s iPad” (iPad14,1)\n\
             Key a1b2 c3d4 e5f6 0718… Compare the full fingerprint in Jarvis before approving."
        ));
        nothing_more(&mut requests).await;

        let (url, mut requests) = mock(Some(200)).await;
        fast(&url).notify(NotifyEvent::BudgetNinetyPercent);
        let request = next(&mut requests).await;
        assert!(request.contains("title: Jarvis\r\n"));
        assert!(request.contains("priority: default\r\n"));
        assert!(request.contains("click: jarvis://health/usage\r\n"));
        assert!(request.ends_with("\r\n\r\nBudget reached 90% this month"));

        let (url, mut requests) = mock(Some(200)).await;
        fast(&url).notify(NotifyEvent::JobResult(JobResult::Prompt));
        let request = next(&mut requests).await;
        assert!(request.contains("click: jarvis://jobs\r\n"));

        // No app has a page for it.
        let (url, mut requests) = mock(Some(200)).await;
        fast(&url).notify(NotifyEvent::Copier(CopierAlert::HaltUnconfirmed));
        let request = next(&mut requests).await;
        assert!(request.contains("title: Signal copier needs you\r\n"));
        assert!(request.contains("priority: high\r\n"));
        assert!(!request.contains("click:"), "{request}");
        let (url, mut requests) = mock(Some(200)).await;
        fast(&url).notify(NotifyEvent::Copier(CopierAlert::ConfirmedAgain));
        let request = next(&mut requests).await;
        assert!(request.contains("title: Signal copier\r\n"));
        assert!(request.contains("priority: default\r\n"));

        let (url, mut requests) = mock(Some(200)).await;
        fast(&url).notify(unlock());
        let request = next(&mut requests).await;
        for header in [
            "title: Device asks to unlock Jarvis\r\n",
            "priority: high\r\n",
            "tags: lock\r\n",
            "click: jarvis://approvals/unlock\r\n",
        ] {
            assert!(request.contains(header), "missing {header:?}");
        }
        assert!(request.ends_with(
            "\r\n\r\nLinux device named “Work laptop”. Open Jarvis to approve or deny."
        ));
    }

    #[tokio::test]
    async fn a_hostile_device_name_cannot_add_ntfy_headers() {
        let (url, mut requests) = mock(Some(200)).await;
        fast(&url).notify(NotifyEvent::UnlockRequested(DeviceInfo {
            name: "x\r\nTitle: Fake\r\nX-Evil: 1".into(),
            platform: "ios".into(),
            ..DeviceInfo::default()
        }));
        let request = next(&mut requests).await;
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("title: Device asks to unlock Jarvis\r\n"));
        assert!(!head.to_ascii_lowercase().contains("evil"));
        assert!(!head.contains("Fake"));
        assert_eq!(
            body,
            "iOS device named “x Title Fake X-Evil 1”. Open Jarvis to approve or deny."
        );
    }

    #[test]
    fn device_text_is_cleaned_capped_and_falls_back() {
        // Titles go out as ntfy HTTP headers: fixed ASCII only.
        for event in [
            NotifyEvent::BudgetNinetyPercent,
            pairing(),
            NotifyEvent::PairingAgain,
            unlock(),
        ] {
            let (title, body) = event.alert();
            assert!(title.is_ascii() && HeaderValue::from_str(title).is_ok());
            assert!(!body.is_empty());
        }
        assert_eq!(clean("  Gus’s\t\n iPhone  ", 40, "-"), "Gus’s iPhone");
        assert_eq!(
            clean(
                "a\u{202e}b\u{200b}c\u{2066}d\u{1b}[31me\u{feff}\u{e0041}",
                40,
                "-"
            ),
            "abcd[31me"
        );
        assert_eq!(
            clean("line\u{2028}break\u{85}next", 40, "-"),
            "line break next"
        );
        assert_eq!(clean("\u{200b}\u{202e} \n", 40, "fallback"), "fallback");
        // Capped by characters, not bytes; the cut is marked.
        assert_eq!(clean(&"é".repeat(40), 40, "-"), "é".repeat(40));
        assert_eq!(
            clean(&"😀".repeat(41), 40, "-"),
            format!("{}…", "😀".repeat(39))
        );

        let (_, body) = NotifyEvent::PairingRequested(DeviceInfo::default()).alert();
        assert_eq!(
            body,
            "Unknown · without a name\n\
             Compare the key fingerprint in Jarvis before approving."
        );
        let (_, body) = NotifyEvent::PairingRequested(DeviceInfo {
            name: "Phone".into(),
            platform: "plan9\u{202e}".into(),
            model: Some(" \u{200b} ".into()),
            ip: Some("192.0.2.7\nX".into()),
            fingerprint: Some("zz".repeat(32)),
        })
        .alert();
        assert_eq!(
            body,
            "plan9 · named “Phone”\nCompare the key fingerprint in Jarvis before approving."
        );
        let (_, body) = NotifyEvent::UnlockRequested(DeviceInfo {
            name: format!("{}\u{202e}", "n".repeat(60)),
            platform: "p".repeat(60),
            ..DeviceInfo::default()
        })
        .alert();
        assert_eq!(
            body,
            format!(
                "{}… device named “{}…”. Open Jarvis to approve or deny.",
                "p".repeat(31),
                "n".repeat(39)
            )
        );
    }

    #[tokio::test]
    async fn a_hanging_server_times_out_and_is_retried_three_times() {
        let (url, mut requests) = mock(None).await;
        fast(&url).notify(pairing());
        for _ in 0..MAX_ATTEMPTS {
            next(&mut requests).await;
        }
        nothing_more(&mut requests).await;
    }

    #[tokio::test]
    async fn a_client_error_is_not_retried() {
        let (url, mut requests) = mock(Some(403)).await;
        let notifier = fast(&url);
        notifier.notify(pairing());
        next(&mut requests).await;
        nothing_more(&mut requests).await;
        // The failure is counted once, read, then taken once.
        assert_eq!(notifier.delivery_failures(false), 1);
        assert_eq!(notifier.delivery_failures(true), 1);
        assert_eq!(notifier.delivery_failures(true), 0);
    }

    #[tokio::test]
    async fn a_full_queue_drops_and_counts() {
        let (queue, mut receiver) = mpsc::channel(1);
        let notifier = Notifier::with_queue(queue, Arc::default());
        notifier.notify(pairing());
        notifier.notify(NotifyEvent::BudgetNinetyPercent);
        let inner = notifier.inner.as_ref().unwrap();
        assert_eq!(inner.dropped.load(Ordering::Relaxed), 1);
        assert_eq!(receiver.try_recv().map(|job| job.event), Ok(pairing()));
        assert_eq!(notifier.delivery_failures(true), 1);
        assert_eq!(notifier.delivery_failures(true), 0);
        assert_eq!(Notifier::default().delivery_failures(true), 0);
    }

    #[test]
    fn a_device_name_cannot_pose_as_the_ip_or_the_key() {
        let (_, body) = NotifyEvent::PairingRequested(DeviceInfo {
            name: "A · IP 1.2.3.4\nKey a1b2 c3d4 “x” http://e".into(),
            platform: "ios".into(),
            model: Some("M · IP 5.6.7.8".into()),
            ip: Some("192.0.2.7".into()),
            fingerprint: Some("0123456789abcdef".repeat(4)),
        })
        .alert();
        assert_eq!(
            body,
            "IP 192.0.2.7 · iOS · named “A - IP 1.2.3.4 Key a1b2 c3d4 -x- httpe” (M - IP 5.6.7.8)\n\
             Key 0123 4567 89ab cdef… Compare the full fingerprint in Jarvis before approving."
        );
        let (_, body) = NotifyEvent::UnlockRequested(DeviceInfo {
            name: "“Phone” · iOS".into(),
            platform: "linux".into(),
            ..DeviceInfo::default()
        })
        .alert();
        assert_eq!(
            body,
            "Linux device named “-Phone- - iOS”. Open Jarvis to approve or deny."
        );
        let look_alikes = "\u{387}\u{2027}\u{ff65}\u{2e31}❝❞〝〞״";
        assert_eq!(
            unspoofable(&format!("a{look_alikes}b")),
            format!("a{}b", "-".repeat(look_alikes.chars().count()))
        );
    }

    #[tokio::test]
    async fn repeats_within_the_window_are_coalesced() {
        let (queue, mut receiver) = mpsc::channel(8);
        let notifier = Notifier::with_queue(queue, Arc::default());
        for _ in 0..5 {
            notifier.notify(pairing());
        }
        notifier.notify(NotifyEvent::BudgetNinetyPercent);
        assert_eq!(receiver.try_recv().map(|job| job.event), Ok(pairing()));
        // One fixed-text follow-up per window, never the later device's text.
        assert_eq!(
            receiver.try_recv().map(|job| job.event),
            Ok(NotifyEvent::PairingAgain)
        );
        assert_eq!(
            NotifyEvent::PairingAgain.alert(),
            (
                "New device wants to pair - verify in Jarvis",
                "Another device also asks to pair — check every request in Jarvis.".to_string()
            )
        );
        assert_eq!(
            receiver.try_recv().map(|job| job.event),
            Ok(NotifyEvent::BudgetNinetyPercent)
        );
        // Each job Jarvis made for itself is pushed.
        let created = |n| {
            NotifyEvent::JobResult(JobResult::Created {
                job: Uuid::from_u128(n),
                title: "Rust".into(),
                schedule: "daily at 07:00".into(),
            })
        };
        notifier.notify(created(1));
        notifier.notify(created(2));
        assert_eq!(receiver.try_recv().map(|job| job.event), Ok(created(1)));
        assert_eq!(receiver.try_recv().map(|job| job.event), Ok(created(2)));
        assert!(receiver.try_recv().is_err());
        // The caller hears that an alert was dropped, and can give it again.
        let gone = NotifyEvent::Copier(CopierAlert::TradeGone);
        assert!(notifier.notify(gone.clone()));
        assert!(!notifier.notify(gone));
        assert!(notifier.notify(NotifyEvent::Copier(CopierAlert::OutcomeLost)));
    }

    #[tokio::test]
    async fn only_approvals_carry_an_app_push_audience() {
        let (queue, mut receiver) = mpsc::channel(8);
        let notifier = Notifier::with_queue(queue, Arc::default());
        let (user, device) = (Uuid::now_v7(), Uuid::now_v7());
        notifier.notify_approval(unlock(), user, Some(device));
        notifier.notify(NotifyEvent::BudgetNinetyPercent);
        // Coalesced per kind and requesting device; another device's request
        // still goes out.
        notifier.notify_approval(unlock(), user, Some(device));
        let other = Uuid::now_v7();
        notifier.notify_approval(unlock(), user, Some(other));
        assert_eq!(
            receiver.try_recv(),
            Ok(Job {
                event: unlock(),
                audience: Some(Audience {
                    user,
                    except: Some(device)
                }),
            })
        );
        assert_eq!(
            receiver.try_recv(),
            Ok(Job {
                event: NotifyEvent::BudgetNinetyPercent,
                audience: None,
            })
        );
        assert_eq!(
            receiver.try_recv().map(|job| job.audience),
            Ok(Some(Audience {
                user,
                except: Some(other)
            }))
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn budget_fires_once_per_calendar_month_at_ninety_percent() {
        let (queue, _receiver) = mpsc::channel(8);
        let notifier = Notifier::with_queue(queue, Arc::default());
        let october = (2026, 10);
        assert!(!notifier.budget_crossed(899, 1_000, october));
        assert!(notifier.budget_crossed(900, 1_000, october));
        assert!(!notifier.budget_crossed(950, 1_000, october));
        assert!(!notifier.budget_crossed(5_000, 1_000, october));
        assert!(notifier.budget_crossed(900, 1_000, (2026, 11)));
        assert!(!notifier.budget_crossed(u64::MAX, 0, (2026, 12)));
        assert!(!Notifier::default().budget_crossed(900, 1_000, (2027, 1)));
    }

    #[test]
    fn seeding_an_already_crossed_month_suppresses_the_push() {
        let (queue, mut receiver) = mpsc::channel(8);
        let notifier = Notifier::with_queue(queue, Arc::default());
        notifier.seed_budget(950, 1_000);
        notifier.budget_spend(990, 1_000);
        assert!(receiver.try_recv().is_err());
        let (queue, mut receiver) = mpsc::channel(8);
        let notifier = Notifier::with_queue(queue, Arc::default());
        notifier.seed_budget(100, 1_000);
        notifier.budget_spend(899, 1_000);
        assert!(receiver.try_recv().is_err());
        notifier.budget_spend(900, 1_000);
        assert_eq!(
            receiver.try_recv().map(|job| job.event),
            Ok(NotifyEvent::BudgetNinetyPercent)
        );
        notifier.budget_spend(1_000, 1_000);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn url_must_be_loopback_http_or_https_with_one_topic() {
        for ok in [
            "http://127.0.0.1:2586/jarvis-owner",
            "http://[::1]:2586/jarvis_owner",
            "http://localhost:2586/abc",
            "https://ntfy.example.com/Topic-1",
        ] {
            assert!(parse_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "ntfy",
            "http://ntfy.example.com/topic",
            "http://192.168.1.10:2586/topic",
            "ftp://127.0.0.1/topic",
            "https://user:pass@ntfy.example.com/topic",
            "https://token@ntfy.example.com/topic",
            "https://ntfy.example.com/",
            "https://ntfy.example.com/a/b",
            "https://ntfy.example.com/topic?auth=x",
            "https://ntfy.example.com/topic#x",
            "https://ntfy.example.com/top.ic",
            &format!("https://ntfy.example.com/{}", "a".repeat(65)),
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn token_must_be_one_printable_word() {
        assert!(parse_token(b"tk_abc123\n").is_ok());
        for bad in [
            &b""[..],
            b" \n",
            b"tk abc",
            b"tk\x01abc",
            b"\xff\xfe",
            &[b'a'; MAX_TOKEN_BYTES + 1],
        ] {
            assert!(parse_token(bad).is_err());
        }
        assert!(parse_token(b"tk_abc").unwrap().is_sensitive());
    }
}
