//! Emergency halt of the signal copier, and the end of a trade that is stuck,
//! straight to its broker's socket: they need neither Core nor the database.
//! The broker allows root these requests.

use anyhow::{bail, ensure, Context, Error, Result};
use clap::{Subcommand, ValueEnum};
use jarvis_copier_protocol::{
    BrokerRequest, Environment, HaltReply, HaltState, PositionSide, ReleaseProof, ReleaseRefusal,
    ReleaseReply, ReleaseRequest, Reply, DEFAULT_SOCKET, MAX_REPLY_BYTES,
};
use serde::de::DeserializeOwned;
use std::{
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Said before the owner confirms the end of a trade.
const BOOKS_ONLY: &str = "This changes the broker's books only. It closes no position, cancels \
     no order and does not lift the halt.";

/// Above the 10 s the broker gives a halt, so it answers first.
const ANSWER_LIMIT: Duration = Duration::from_secs(15);
/// Above the 45 s the broker gives a request that reads WEEX.
const RELEASE_LIMIT: Duration = Duration::from_secs(50);

#[derive(Debug, Subcommand)]
pub enum CopierCommand {
    /// Stop all copying now: no new orders, and waiting entry orders are
    /// cancelled. Open positions keep their stop-loss. Only an owner device
    /// can resume. Works without Core and its database.
    Halt {
        /// Only this account; both when left out.
        #[arg(long)]
        environment: Option<Account>,
        /// Also close every copied position at the market price.
        #[arg(long)]
        flatten: bool,
    },
    /// End a stuck trade in the broker's books. Sends WEEX nothing. The first
    /// call only shows the trade and gives a code; repeat it with `--confirm`.
    /// Simulation only. See docs/JARVIS_ADMIN_CLI.md first.
    ReleaseTrade {
        #[arg(long)]
        environment: Account,
        /// `<strategy>:<message id>`, as the status shows them.
        trade: String,
        /// For a trade the broker does not know: its contract, such as BTCUSDT.
        #[arg(long, requires = "side")]
        symbol: Option<String>,
        #[arg(long, requires = "symbol")]
        side: Option<TradeSide>,
        /// The broker has no WEEX key, and you looked on WEEX yourself.
        #[arg(long)]
        no_key: bool,
        /// The code from the first call.
        #[arg(long)]
        confirm: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TradeSide {
    Long,
    Short,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Account {
    Simulation,
    Production,
}

impl From<Account> for Environment {
    fn from(account: Account) -> Self {
        match account {
            Account::Simulation => Self::Simulation,
            Account::Production => Self::Production,
        }
    }
}

pub fn run(command: CopierCommand, json: bool) -> Result<()> {
    if json {
        bail!("--json is not supported for the copier");
    }
    let account = unsafe { libc::getpwnam(c"jarvis-copier".as_ptr()) };
    ensure!(
        !account.is_null(),
        "the service account jarvis-copier does not exist, so the copier broker cannot run. \
         An update does not create it. To set the copier up, run \
         `sudo /opt/jarvis/current/jarvis-credentials set weex-sim`"
    );
    let uid = unsafe { (*account).pw_uid };
    let socket = Path::new(DEFAULT_SOCKET);
    let (environment, flatten) = match command {
        CopierCommand::Halt {
            environment,
            flatten,
        } => (environment.map(Environment::from), flatten),
        CopierCommand::ReleaseTrade {
            environment,
            trade,
            symbol,
            side,
            no_key,
            confirm,
        } => {
            let mut request = release_request(environment, &trade, symbol, side)?;
            request.stated = no_key;
            request.confirm = confirm;
            if request.confirm.is_some() {
                println!("{BOOKS_ONLY}");
                ask_again(&mut request, typed)?;
            }
            return report_release(&release(socket, uid, request)?, &trade);
        }
    };
    let reply = halt(socket, uid, environment, flatten).context(
        "the halt is NOT confirmed; repeat it, or stop the broker with \
         `sudo systemctl stop jarvis-copier-broker.service` (positions and orders on WEEX then stay as they are)",
    )?;
    report(&reply, environment, flatten)
}

fn halt(
    socket: &Path,
    uid: u32,
    environment: Option<Environment>,
    flatten: bool,
) -> Result<HaltReply> {
    let request = BrokerRequest::Halt {
        flatten,
        environment,
    };
    ask(socket, uid, &request, ANSWER_LIMIT)
}

/// `uid` is the broker's: a socket served by anyone else gets nothing.
fn ask<T: DeserializeOwned>(
    socket: &Path,
    uid: u32,
    request: &BrokerRequest,
    limit: Duration,
) -> Result<T> {
    let mut stream = UnixStream::connect(socket).context("the copier broker cannot be reached")?;
    ensure!(
        crate::local_devices::peer_uid(&stream)? == uid,
        "the copier socket is not served by the broker's account"
    );
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    // A busy broker may answer and close before it reads the request.
    let _ = stream.write_all(&line);
    let mut answer = Vec::new();
    BufReader::new(stream.take(MAX_REPLY_BYTES as u64))
        .read_until(b'\n', &mut answer)
        .context("the copier broker did not answer")?;
    match serde_json::from_slice(&answer).context("the copier broker gave no usable answer")? {
        Reply::Ok(reply) => Ok(reply),
        Reply::Error(error) => bail!("the copier broker refused: {error}"),
    }
}

fn release_request(
    environment: Account,
    trade: &str,
    symbol: Option<String>,
    side: Option<TradeSide>,
) -> Result<ReleaseRequest> {
    let (strategy, message) = trade
        .split_once(':')
        .context("name the trade as <strategy>:<message id>")?;
    Ok(ReleaseRequest {
        environment: environment.into(),
        strategy_id: strategy.to_string().try_into().map_err(Error::msg)?,
        message_id: message.to_string().try_into().map_err(Error::msg)?,
        symbol,
        side: side.map(|side| match side {
            TradeSide::Long => PositionSide::Long,
            TradeSide::Short => PositionSide::Short,
        }),
        stated: false,
        confirm: None,
    })
}

/// What the owner types before the trade ends. The broker checks that the
/// symbol is that of the trade.
fn ask_again(
    request: &mut ReleaseRequest,
    mut typed: impl FnMut(&str) -> Result<String>,
) -> Result<()> {
    let symbol = typed("Type the symbol of the trade, such as BTCUSDT: ")?;
    ensure!(!symbol.is_empty(), "no symbol typed; nothing changed");
    if let Some(named) = &request.symbol {
        ensure!(*named == symbol, "another symbol typed; nothing changed");
    }
    if request.stated {
        let account = name(request.environment);
        let statement =
            format!("I looked on WEEX: {symbol} has no position and no open orders in {account}");
        println!("The broker cannot check this. If it is true, type this sentence exactly:");
        let answer = typed(&format!("{statement}\n> "))?;
        ensure!(
            answer == statement,
            "not the same sentence; nothing changed"
        );
    }
    request.symbol = Some(symbol);
    Ok(())
}

fn typed(prompt: &str) -> Result<String> {
    ensure!(std::io::stdin().is_terminal(), "this needs a terminal");
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().to_string())
}

fn release(socket: &Path, uid: u32, request: ReleaseRequest) -> Result<ReleaseReply> {
    let confirmed = request.confirm.is_some();
    let request = BrokerRequest::Release {
        request: Box::new(request),
    };
    let reply = ask(socket, uid, &request, RELEASE_LIMIT);
    if !confirmed {
        return reply.context("nothing changed");
    }
    reply.context(
        "the broker did not confirm that the trade ended; repeat the command without --confirm \
         to see how it stands",
    )
}

/// Print what is known; an error when the trade cannot be ended.
fn report_release(reply: &ReleaseReply, name: &str) -> Result<()> {
    print!("{}", describe_release(reply, name));
    ensure!(reply.refusals.is_empty(), "nothing changed");
    Ok(())
}

fn describe_release(reply: &ReleaseReply, name: &str) -> String {
    let mut lines = vec![format!("{name}, {}", reply.symbol)];
    match &reply.trade {
        Some(trade) => lines.push(format!(
            "Trade: {:?}, {:?}, filled {}, still open {}, issue {:?}, opened {} min ago",
            trade.side,
            trade.phase,
            trade.filled,
            trade.remaining,
            trade.issue,
            minutes_since(trade.opened_at_ms)
        )),
        None => lines.push("Trade: the broker has none for this message".into()),
    }
    for order in &reply.orders {
        let kind = if order.reduces {
            "partial close"
        } else {
            "entry"
        };
        let id = order.order_id.map_or("no id".into(), |id| id.to_string());
        let mut line = format!(
            "Order {id} ({}): {kind}, {}, filled {} of {}",
            order.client_order_id, order.state, order.filled, order.quantity
        );
        if let Some(since) = order.unresolved_since_ms {
            line += &format!(", overdue for {} min", minutes_since(since));
        }
        lines.push(line);
    }
    match &reply.seen {
        Some(seen) => {
            let positions = seen.positions.iter();
            let positions: Vec<String> = positions
                .map(|(side, size)| format!("{side:?} {size}"))
                .collect();
            lines.push(format!(
                "On WEEX now: positions {positions:?}, open orders {:?}, conditional orders {}",
                seen.orders, seen.conditional_orders
            ));
        }
        None => lines.push("On WEEX now: NOT checked".into()),
    }
    let trade = reply.trade.as_ref();
    let ended = trade.is_some_and(|trade| trade.ended_by_owner.is_some());
    if ended && !reply.released {
        lines.push("Your release has ended this trade already".into());
    } else if !reply.released && !reply.refusals.contains(&ReleaseRefusal::AlreadyClosed) {
        lines.push(match reply.assumed_loss {
            Some(loss) => {
                format!("Ending it books a loss of at least {loss} USDT. That is assumed, not read")
            }
            None => "Ending it books no loss: the budget of this trade is not known".into(),
        });
    }
    for refusal in &reply.refusals {
        lines.push(format!("Refused: {}", reason(*refusal)));
    }
    if let Some(code) = &reply.code {
        lines.push(BOOKS_ONLY.into());
        lines.push(format!(
            "Nothing changed yet. To end it, repeat this command with --confirm {code}, after 30 \
             seconds and within 10 minutes"
        ));
    }
    if reply.released {
        lines.push(
            "Ended. The halt stays until an owner device signs the resume, and a disabled \
             strategy needs a new mandate"
                .into(),
        );
        if reply.proof == ReleaseProof::OwnerStated {
            lines.push(
                "This rests on your word only: WEEX was not checked, and while the broker has no \
                 key it does not look whether the trade shows up after all"
                    .into(),
            );
        }
    }
    lines.join("\n") + "\n"
}

fn reason(refusal: ReleaseRefusal) -> &'static str {
    match refusal {
        ReleaseRefusal::SimulationOnly => "this works for the simulation account only",
        ReleaseRefusal::NotHalted => {
            "the account is not halted, or the halt is not saved; run `sudo jarvis copier halt`"
        }
        ReleaseRefusal::RequestRunning => "a request for this trade may be running; try again",
        ReleaseRefusal::OtherSymbol => "the trade is on another symbol",
        ReleaseRefusal::AlreadyClosed => "the trade is closed already",
        ReleaseRefusal::Unreadable => "WEEX gave no complete answer",
        ReleaseRefusal::PositionOpen => {
            "there is a position on the symbol, yours or the copier's; close it first"
        }
        ReleaseRefusal::OrderOpen => {
            "there are open or conditional orders on the symbol; cancel them on WEEX first"
        }
        ReleaseRefusal::NotStuck => {
            "no order of it has been overdue for 10 minutes, so it may still end by itself"
        }
        ReleaseRefusal::KeyConfigured => {
            "there are WEEX key files that do not work; repair them, or remove them and restart \
             the broker"
        }
        ReleaseRefusal::NotStated => {
            "the broker has no WEEX key; look on WEEX yourself and add --no-key"
        }
        ReleaseRefusal::CodeNotValid => {
            "the code is wrong or too old, or something changed since; start again without --confirm"
        }
        ReleaseRefusal::TooSoon => "wait until 30 seconds after the first call",
    }
}

fn minutes_since(at_ms: u64) -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| {
        (now.as_millis() as u64).saturating_sub(at_ms) / 60_000
    })
}

fn name(environment: Environment) -> &'static str {
    match environment {
        Environment::Simulation => "simulation",
        Environment::Production => "production",
    }
}

/// Print both accounts; an error when an asked one is not halted for good.
fn report(reply: &HaltReply, environment: Option<Environment>, flatten: bool) -> Result<()> {
    let (mut confirmed, mut too_new) = (true, false);
    for (env, name, state) in [
        (Environment::Simulation, "simulation", reply.simulation),
        (Environment::Production, "production", reply.production),
    ] {
        let asked = environment.is_none_or(|asked| asked == env);
        confirmed &= !asked || (state.halted && state.persisted);
        too_new |= asked && state.ledger_too_new;
        println!("{name}: {}", describe(state, asked));
    }
    ensure!(
        confirmed,
        "the halt is NOT confirmed: it may not survive a restart of the broker. Repeat this \
         command and do not restart the broker before it succeeds"
    );
    ensure!(
        !(flatten && too_new),
        "halted, but nothing is closed: the ledger of copied trades is from a newer broker, \
         which this one cannot read. Close the positions and cancel the orders on WEEX, or \
         install the newer version again"
    );
    if flatten {
        println!(
            "The broker now closes the copied positions. Check the result in the app or on WEEX."
        );
    }
    println!("Only an owner device can resume.");
    Ok(())
}

fn describe(state: HaltState, asked: bool) -> String {
    let mut text = match (state.halted, state.persisted) {
        (true, true) => "halted",
        (true, false) => "halted, NOT saved yet",
        // For the account that was not asked, an unsaved halt elsewhere or a
        // busy broker says nothing.
        (false, _) if !asked => "not asked, not halted",
        (false, _) => "NOT halted",
    }
    .to_string();
    if state.ledger_too_new {
        text += ", positions and orders NOT touched";
    } else if state.flatten_pending {
        text += ", closing copied positions";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::os::unix::net::UnixListener;

    fn own_uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    fn state(halted: bool, persisted: bool) -> HaltState {
        HaltState {
            halted,
            flatten_pending: false,
            persisted,
            ledger_too_new: false,
        }
    }

    /// Answers one connection with `answer`; returns what it was sent.
    fn broker(socket: &Path, answer: &str) -> std::thread::JoinHandle<String> {
        let listener = UnixListener::bind(socket).unwrap();
        let answer = answer.to_string();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let _ = stream.write_all(answer.as_bytes());
            line
        })
    }

    #[test]
    fn halts_both_accounts_and_flattens_only_when_asked() {
        let parse = |args: &[&str]| {
            let args = ["jarvis", "copier", "halt"].iter().chain(args);
            match crate::Cli::try_parse_from(args).unwrap().command {
                Some(crate::Commands::Copier {
                    command:
                        CopierCommand::Halt {
                            environment,
                            flatten,
                        },
                }) => (environment, flatten),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(parse(&[]), (None, false));
        assert_eq!(
            parse(&["--environment", "production", "--flatten"]),
            (Some(Account::Production), true)
        );
        assert!(run(
            CopierCommand::Halt {
                environment: None,
                flatten: false
            },
            true
        )
        .is_err());
    }

    #[test]
    fn sends_one_halt_to_the_broker_only() {
        let dir = tempfile::tempdir().unwrap();
        let reply = HaltReply {
            simulation: state(true, true),
            production: state(false, true),
        };
        let line = serde_json::to_string(&Reply::Ok(reply)).unwrap() + "\n";
        let socket = dir.path().join("a");
        let served = broker(&socket, &line);
        let simulation = Some(Environment::Simulation);
        let answer = halt(&socket, own_uid(), simulation, true).unwrap();
        assert_eq!(answer, reply);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&served.join().unwrap()).unwrap(),
            serde_json::json!({"kind": "halt", "flatten": true, "environment": "simulation"})
        );

        let socket = dir.path().join("b");
        let served = broker(&socket, &line);
        assert!(halt(&socket, own_uid() + 1, None, false).is_err());
        assert_eq!(served.join().unwrap(), "");

        for (name, answer) in [
            ("c", "{\"error\":{\"code\":\"busy\"}}\n"),
            ("d", ""),
            ("e", "{\"ok\":{}}\n"),
        ] {
            let socket = dir.path().join(name);
            let served = broker(&socket, answer);
            assert!(halt(&socket, own_uid(), None, false).is_err(), "{answer}");
            served.join().unwrap();
        }
        assert!(halt(&dir.path().join("none"), own_uid(), None, false).is_err());
    }

    #[test]
    fn only_a_saved_halt_of_every_asked_account_is_confirmed() {
        let (simulation, production) = (Environment::Simulation, Environment::Production);
        for (sim, live, asked, confirmed) in [
            (state(true, true), state(true, true), None, true),
            (state(true, true), state(true, false), None, false),
            (state(false, true), state(true, true), None, false),
            (
                state(true, true),
                state(false, false),
                Some(simulation),
                true,
            ),
            (
                state(true, true),
                state(false, true),
                Some(production),
                false,
            ),
            (
                state(true, false),
                state(true, true),
                Some(simulation),
                false,
            ),
        ] {
            let reply = HaltReply {
                simulation: sim,
                production: live,
            };
            assert_eq!(report(&reply, asked, false).is_ok(), confirmed, "{reply:?}");
        }
        let kept = HaltState {
            ledger_too_new: true,
            ..state(true, true)
        };
        let reply = HaltReply {
            simulation: kept,
            production: state(true, true),
        };
        assert!(report(&reply, None, false).is_ok());
        assert!(report(&reply, None, true).is_err());
        assert!(report(&reply, Some(production), true).is_ok());
        assert_eq!(
            describe(kept, true),
            "halted, positions and orders NOT touched"
        );
        assert_eq!(describe(state(true, false), true), "halted, NOT saved yet");
        assert_eq!(describe(state(false, true), true), "NOT halted");
    }

    #[test]
    fn a_release_needs_a_trade_and_a_symbol_goes_with_a_side() {
        let parse = |args: &[&str]| {
            let start = ["jarvis", "copier", "release-trade", "--environment"];
            crate::Cli::try_parse_from(start.iter().chain(args))
        };
        assert!(parse(&["simulation", "alpha:1"]).is_ok());
        assert!(parse(&["simulation", "alpha:1", "--confirm", "0a1b2c3d"]).is_ok());
        assert!(parse(&["simulation", "alpha:1", "--symbol", "BTCUSDT"]).is_err());
        assert!(parse(&["simulation", "alpha:1", "alpha:2"]).is_err());
        assert!(parse(&["simulation"]).is_err());
        assert!(release_request(Account::Simulation, "alpha", None, None).is_err());
        assert!(release_request(Account::Simulation, "alpha:*", None, None).is_err());
        let request = release_request(Account::Simulation, "alpha:12-e5", None, None).unwrap();
        assert_eq!(request.message_id.as_str(), "12-e5");
    }

    #[test]
    fn a_release_is_sent_only_with_what_the_owner_typed() {
        let statement =
            "I looked on WEEX: BTCUSDT has no position and no open orders in simulation";
        let ask = |no_key, named: Option<&str>, answers: [&str; 2]| {
            let mut request =
                release_request(Account::Simulation, "alpha:1", named.map(Into::into), None)?;
            request.stated = no_key;
            let mut answers = answers.into_iter();
            ask_again(&mut request, |_| Ok(answers.next().unwrap().into()))?;
            anyhow::Ok((request.symbol.unwrap(), answers.count()))
        };
        let symbol = "BTCUSDT".to_string();
        assert_eq!(
            ask(false, None, ["BTCUSDT", ""]).unwrap(),
            (symbol.clone(), 1)
        );
        assert_eq!(
            ask(true, None, ["BTCUSDT", statement]).unwrap(),
            (symbol, 0)
        );
        assert!(ask(true, None, ["BTCUSDT", "yes"]).is_err());
        assert!(ask(true, None, ["ETHUSDT", statement]).is_err());
        assert!(ask(false, Some("ETHUSDT"), ["BTCUSDT", ""]).is_err());
        assert!(ask(false, None, ["", ""]).is_err());
    }

    #[test]
    fn a_release_says_what_is_known_and_fails_when_refused() {
        let reply = |changes: serde_json::Value| -> ReleaseReply {
            let mut reply = serde_json::json!({
                "trade": null, "symbol": "BTCUSDT", "orders": [{"order_id": 7,
                "client_order_id": "jc1", "reduces": false, "quantity": "2", "filled": "1",
                "state": "live", "unresolved_since_ms": 1}], "seen": null,
                "proof": "owner_stated", "assumed_loss": "10", "refusals": [], "code": null,
                "released": false});
            for (key, value) in changes.as_object().unwrap() {
                reply[key] = value.clone();
            }
            serde_json::from_value(reply).unwrap()
        };
        let offer = reply(serde_json::json!({"code": "0a1b2c3d"}));
        let text = describe_release(&offer, "alpha:1");
        for part in [
            "filled 1 of 2",
            "NOT checked",
            "at least 10 USDT",
            "--confirm 0a1b2c3d",
            BOOKS_ONLY,
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(report_release(&offer, "alpha:1").is_ok());

        let refused = reply(serde_json::json!({
            "refusals": ["position_open"],
            "seen": {"positions": [["LONG", "1"]], "orders": [], "conditional_orders": 0}}));
        let text = describe_release(&refused, "alpha:1");
        assert!(
            text.contains("Long 1") && text.contains("close it first"),
            "{text}"
        );
        assert!(report_release(&refused, "alpha:1").is_err());

        let done = describe_release(&reply(serde_json::json!({"released": true})), "alpha:1");
        assert!(
            done.contains("Ended.")
                && done.contains("your word only")
                && done.contains("does not look"),
            "{done}"
        );

        // After a lost answer the owner asks again.
        let again = reply(serde_json::json!({
            "refusals": ["already_closed"],
            "trade": {"strategy_id": "alpha", "message_id": "1", "symbol": "BTCUSDT",
                "side": "LONG", "phase": "closed", "reconciling": false,
                "entries_resting": false, "protected": false, "filled": "1", "remaining": "0",
                "entry": "50000", "stop_loss": "49000", "moving_stop_to": null,
                "take_profits": [], "leverage": 5, "opened_at_ms": 1, "closed_at_ms": 2,
                "realized_pnl": "-10", "issue": null, "ended_by_owner": "seen_on_weex"}}));
        let text = describe_release(&again, "alpha:1");
        assert!(
            text.contains("Your release has ended") && !text.contains("books"),
            "{text}"
        );
    }

    #[test]
    fn only_a_confirmed_release_can_be_in_doubt() {
        let dir = tempfile::tempdir().unwrap();
        for (confirm, doubt) in [(None, false), (Some("0a1b2c3d"), true)] {
            let mut request = release_request(Account::Simulation, "alpha:1", None, None).unwrap();
            request.confirm = confirm.map(Into::into);
            let error = release(&dir.path().join("none"), own_uid(), request).unwrap_err();
            let text = format!("{error:#}");
            assert_eq!(text.contains("did not confirm"), doubt, "{text}");
            assert_eq!(text.starts_with("nothing changed"), !doubt, "{text}");
        }
    }
}
