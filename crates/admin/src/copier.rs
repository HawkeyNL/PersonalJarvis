//! Emergency halt of the signal copier, straight to its broker's socket: it
//! needs neither Core nor the database. The broker allows root this request.

use anyhow::{bail, ensure, Context, Result};
use clap::{Subcommand, ValueEnum};
use jarvis_copier_protocol::{
    BrokerRequest, Environment, HaltReply, HaltState, Reply, DEFAULT_SOCKET, MAX_REPLY_BYTES,
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

/// Above the 10 s the broker gives a halt, so it answers first.
const ANSWER_LIMIT: Duration = Duration::from_secs(15);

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Account {
    Simulation,
    Production,
}

pub fn run(command: CopierCommand, json: bool) -> Result<()> {
    if json {
        bail!("--json is not supported for the copier");
    }
    let CopierCommand::Halt {
        environment,
        flatten,
    } = command;
    let environment = environment.map(|account| match account {
        Account::Simulation => Environment::Simulation,
        Account::Production => Environment::Production,
    });
    let account = unsafe { libc::getpwnam(c"jarvis-copier".as_ptr()) };
    ensure!(
        !account.is_null(),
        "the copier broker's service account does not exist; the broker is not installed"
    );
    let uid = unsafe { (*account).pw_uid };
    let reply = halt(Path::new(DEFAULT_SOCKET), uid, environment, flatten).context(
        "the halt is NOT confirmed; repeat it, or stop the broker with \
         `sudo systemctl stop jarvis-copier-broker.service` (positions and orders on WEEX then stay as they are)",
    )?;
    report(&reply, environment, flatten)
}

/// `uid` is the broker's: a socket served by anyone else gets nothing.
fn halt(
    socket: &Path,
    uid: u32,
    environment: Option<Environment>,
    flatten: bool,
) -> Result<HaltReply> {
    let mut stream = UnixStream::connect(socket).context("the copier broker cannot be reached")?;
    ensure!(
        crate::local_devices::peer_uid(&stream)? == uid,
        "the copier socket is not served by the broker's account"
    );
    stream.set_read_timeout(Some(ANSWER_LIMIT))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = serde_json::to_vec(&BrokerRequest::Halt {
        flatten,
        environment,
    })?;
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
}
