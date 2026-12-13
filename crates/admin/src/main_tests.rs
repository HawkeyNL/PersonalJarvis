use super::*;
use clap::Parser;

#[test]
fn release_tags_are_strict() {
    assert!(valid_release_tag("v0.0.11"));
    assert!(!valid_release_tag("v1.2"));
    assert!(!valid_release_tag("v1.2.3;id"));
}
#[test]
fn clap_rejects_unknown_root_command() {
    assert!(Cli::try_parse_from(["jarvis", "shell"]).is_err());
}
#[test]
fn bare_cli_and_bare_json_have_no_implicit_command() {
    let bare = Cli::try_parse_from(["jarvis"]).unwrap();
    assert!(bare.command.is_none());
    assert!(!bare.json);

    let json = Cli::try_parse_from(["jarvis", "--json"]).unwrap();
    assert!(json.command.is_none());
    assert!(json.json);
}
#[test]
fn clap_bounds_log_lines() {
    assert!(Cli::try_parse_from(["jarvis", "logs", "core", "--lines", "0"]).is_err());
}
#[test]
fn update_modes_cannot_be_combined() {
    assert!(Cli::try_parse_from(["jarvis", "update", "--latest", "--check"]).is_err());
}

#[test]
fn bare_update_is_a_center_but_explicit_modes_are_not() {
    let bare = Cli::try_parse_from(["jarvis", "update"]).unwrap();
    let Some(Commands::Update(bare)) = bare.command else {
        panic!("expected update command");
    };
    assert_eq!(UpdateInvocation::from_args(&bare), UpdateInvocation::Center);

    let check = Cli::try_parse_from(["jarvis", "update", "--check"]).unwrap();
    let Some(Commands::Update(check)) = check.command else {
        panic!("expected update command");
    };
    assert_eq!(UpdateInvocation::from_args(&check), UpdateInvocation::Check);

    let latest = Cli::try_parse_from(["jarvis", "update", "--latest"]).unwrap();
    let Some(Commands::Update(latest)) = latest.command else {
        panic!("expected update command");
    };
    assert_eq!(
        UpdateInvocation::from_args(&latest),
        UpdateInvocation::Latest
    );
}
#[test]
fn housekeeping_defaults_to_a_dry_run_and_takes_no_paths() {
    let arguments = |argv: &[&str]| {
        let cli = Cli::try_parse_from(argv).unwrap();
        let Some(Commands::Housekeeping { command }) = cli.command else {
            panic!("expected housekeeping command");
        };
        housekeeping_arguments(&command, cli.json)
    };
    assert_eq!(arguments(&["jarvis", "housekeeping", "status"]), ["status"]);
    assert_eq!(
        arguments(&["jarvis", "housekeeping", "status", "--json"]),
        ["status", "--json"]
    );
    assert_eq!(arguments(&["jarvis", "housekeeping", "run"]), ["status"]);
    assert_eq!(
        arguments(&["jarvis", "--json", "housekeeping", "run", "--apply"]),
        ["apply", "--json"]
    );
    assert!(Cli::try_parse_from(["jarvis", "housekeeping", "run", "/opt"]).is_err());
    assert!(Cli::try_parse_from(["jarvis", "housekeeping", "prune"]).is_err());
}
#[test]
fn memecoin_init_profile_takes_only_force() {
    let force = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().command {
        Some(Commands::Memecoin {
            command: memecoin_profile::MemecoinCommand::InitProfile { force },
        }) => force,
        _ => panic!("expected memecoin init-profile"),
    };
    assert!(!force(&["jarvis", "memecoin", "init-profile"]));
    assert!(force(&["jarvis", "memecoin", "init-profile", "--force"]));
    assert!(Cli::try_parse_from(["jarvis", "memecoin", "init-profile", "/tmp/x"]).is_err());
    assert!(Cli::try_parse_from(["jarvis", "memecoin", "enable"]).is_err());
}
#[test]
fn log_target_is_allowlisted() {
    assert!(Cli::try_parse_from(["jarvis", "logs", "arbitrary.service"]).is_err());
}
#[test]
fn no_color_disables_interactive_rendering() {
    assert!(!terminal_supports_rich_output_for(
        true,
        false,
        Some("xterm-256color")
    ));
    assert!(!terminal_supports_rich_output_for(true, true, Some("dumb")));
    assert!(!terminal_supports_rich_output_for(
        false,
        true,
        Some("xterm-256color")
    ));
    assert!(terminal_supports_rich_output_for(
        true,
        true,
        Some("xterm-256color")
    ));
    assert!(!Presentation::new(true, true).interactive);
}

#[test]
fn tui_exit_reason_requires_documented_pressed_keys() {
    use crossterm::event::{KeyEvent, KeyEventState};

    let pressed = |code, modifiers| {
        Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    };
    assert_eq!(
        close_exit_reason(&pressed(KeyCode::Char('q'), KeyModifiers::NONE)),
        Some(TuiExitReason::Quit)
    );
    assert_eq!(
        close_exit_reason(&pressed(KeyCode::Esc, KeyModifiers::NONE)),
        Some(TuiExitReason::Escape)
    );
    assert_eq!(
        close_exit_reason(&pressed(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(TuiExitReason::CtrlC)
    );
    assert_eq!(
        close_exit_reason(&pressed(KeyCode::Char('c'), KeyModifiers::NONE)),
        None
    );
    assert_eq!(
        close_exit_reason(&Event::Key(KeyEvent {
            code: KeyCode::Char('q'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        })),
        None
    );
}

#[test]
fn tui_trace_never_records_pasted_contents() {
    let mut trace = TuiTrace::new(true);
    trace.record_event(&Event::Paste("fixture-secret-must-not-appear".to_owned()));
    let rendered = trace.entries.into_iter().collect::<Vec<_>>().join("\n");
    assert!(rendered.contains("contents omitted"));
    assert!(!rendered.contains("fixture-secret-must-not-appear"));
}

#[test]
fn typed_model_input_rejects_newline_injection() {
    assert!(Cli::try_parse_from(["jarvis", "models", "enable", "openai-api", "x\ny"]).is_err());
}

#[test]
fn huggingface_route_cli_is_typed_and_rejects_shell_or_url_input() {
    assert!(Cli::try_parse_from([
        "jarvis",
        "models",
        "set-route",
        "huggingface",
        "openai/gpt-oss-20b",
        "groq",
    ])
    .is_ok());
    for route in ["https://evil", "groq;sh", "a/b", "line\nbreak"] {
        assert!(Cli::try_parse_from([
            "jarvis",
            "models",
            "set-route",
            "huggingface",
            "openai/gpt-oss-20b",
            route,
        ])
        .is_err());
    }
}

fn route_helper_arguments(argv: &[&str]) -> Result<Vec<String>> {
    let cli = Cli::try_parse_from(["jarvis", "models", "route"].iter().chain(argv))?;
    let Some(Commands::Models(ModelsArgs {
        command: ModelsCommand::Route { command },
    })) = cli.command
    else {
        bail!("not a route command");
    };
    route_arguments(command)
}

#[test]
fn model_route_cli_is_typed_and_maps_to_the_helper() {
    assert_eq!(
        route_helper_arguments(&[
            "set",
            "cheap",
            "zai-api",
            "glm-5.3-flash",
            "claude-cli",
            "claude-haiku-4-5",
            "--metered-after-subscription",
        ])
        .unwrap(),
        [
            "route",
            "set",
            "cheap",
            "zai-api",
            "glm-5.3-flash",
            "claude-cli",
            "claude-haiku-4-5",
            "--metered-after-subscription",
        ]
    );
    assert_eq!(
        route_helper_arguments(&["paid-api", "off"]).unwrap(),
        ["route", "paid-api", "off"]
    );
    assert_eq!(
        route_helper_arguments(&["research-web-search", "on"]).unwrap(),
        ["route", "research-web-search", "on"]
    );
    assert_eq!(
        route_helper_arguments(&["research-web-search", "off"]).unwrap(),
        ["route", "research-web-search", "off"]
    );
    assert_eq!(
        route_helper_arguments(&["research-web-search", "auto"]).unwrap(),
        ["route", "research-web-search", "auto"]
    );
    assert_eq!(
        route_helper_arguments(&["reset", "hard"]).unwrap(),
        ["route", "reset", "hard"]
    );
    assert_eq!(
        route_helper_arguments(&["list"]).unwrap(),
        ["route", "list"]
    );
    for argv in [
        &["set", "turbo", "ollama", "a"][..],
        &["set", "default", "ollama"],
        &["set", "default", "ollama", "a", "ollama"],
        &["set", "default", "jev", "a"],
        &["set", "default", "ollama", "x\ny"],
        &["paid-api", "maybe"],
        &["research-web-search", "live"],
        &["research-web-search", "AUTO"],
        &["research-web-search"],
        &["show"],
    ] {
        assert!(route_helper_arguments(argv).is_err(), "{argv:?}");
    }
}

fn register_helper_arguments(argv: &[&str]) -> Result<Vec<String>> {
    let cli = Cli::try_parse_from(["jarvis", "models", "register"].iter().chain(argv))?;
    let Some(Commands::Models(ModelsArgs {
        command: ModelsCommand::Register { provider, model },
    })) = cli.command
    else {
        bail!("not a register command");
    };
    register_arguments(provider, model)
}

#[test]
fn model_register_is_only_for_exact_subscription_pairs() {
    assert_eq!(
        register_helper_arguments(&["codex-cli", "gpt-6-luna"]).unwrap(),
        ["register", "codex-cli", "gpt-6-luna"]
    );
    assert_eq!(
        register_helper_arguments(&["claude-cli", "claude-opus-5"]).unwrap(),
        ["register", "claude-cli", "claude-opus-5"]
    );
    let long = "m".repeat(81);
    for argv in [
        &["openai-api", "gpt-6-luna"][..],
        &["ollama", "llama3.2"],
        &["jev", "a"],
        &["codex-cli", "--", "-c"],
        &["codex-cli", "a b"],
        &["codex-cli", "org/model"],
        &["codex-cli", "x;sh"],
        &["codex-cli", "modèl"],
        &["codex-cli", ""],
        &["codex-cli", &long],
        &["codex-cli"],
    ] {
        assert!(register_helper_arguments(argv).is_err(), "{argv:?}");
    }
}

#[test]
fn routing_json_report_uses_core_reason_codes_and_never_echoes_content() {
    assert_eq!(
        routing_report_from(Ok(None)),
        serde_json::json!({"routing": null, "routing_unavailable_reason": null})
    );
    let valid = routing_report_from(Ok(Some(
        br#"{"version":1,"tiers":{"cheap":{"chain":[{"provider":"ollama","model":"llama3.2"}]}}}"#
            .to_vec(),
    )));
    assert_eq!(valid["routing"]["paid_api"], "allowed");
    assert!(valid["routing"].get("research_web_search").is_none());
    let research = routing_report_from(Ok(Some(
        br#"{"version":1,"research_web_search":"on"}"#.to_vec(),
    )));
    assert_eq!(research["routing"]["research_web_search"], "on");
    let auto = routing_report_from(Ok(Some(
        br#"{"version":1,"research_web_search":"auto"}"#.to_vec(),
    )));
    assert_eq!(auto["routing"]["research_web_search"], "auto");
    assert_eq!(
        valid["routing"]["tiers"]["cheap"]["chain"][0]["model"],
        "llama3.2"
    );
    let invalid = routing_report_from(Ok(Some(br#"{"version":1,"secret":"canary"}"#.to_vec())));
    assert_eq!(invalid["routing_unavailable_reason"], "routing_invalid");
    assert!(!invalid.to_string().contains("canary"));
    assert_eq!(
        routing_report_from(Err("routing_unsafe"))["routing_unavailable_reason"],
        "routing_unsafe"
    );

    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("routing.json");
    assert_eq!(read_routing_file(&file), Ok(None));
    fs::write(&file, "{}").unwrap();
    // Owned by the unprivileged test user, not root.
    assert_eq!(read_routing_file(&file), Err("routing_unsafe"));
    let link = directory.path().join("link.json");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert_eq!(read_routing_file(&link), Err("routing_unsafe"));
}

#[test]
fn json_is_refused_for_route_changes() {
    let cli =
        Cli::try_parse_from(["jarvis", "--json", "models", "route", "paid-api", "off"]).unwrap();
    let Some(Commands::Models(args)) = cli.command else {
        panic!("not a models command");
    };
    let presentation = Presentation::new(true, false);
    let error = models(args, &presentation, false).unwrap_err();
    assert!(error.to_string().contains("--json is supported only"));
}

fn admin_helper_layout(
    admin_helpers: bool,
) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, u32, u32) {
    let directory = tempfile::tempdir().unwrap();
    let owner = fs::metadata(directory.path()).unwrap();
    let releases = directory.path().join("releases");
    let tag = if admin_helpers { "v0.0.20" } else { "v0.0.19" };
    let release = releases.join(tag);
    let current = directory.path().join("current");
    let legacy = directory.path().join("legacy-sbin");
    fs::create_dir_all(&release).unwrap();
    fs::create_dir_all(&legacy).unwrap();
    fs::set_permissions(&releases, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&release, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = if admin_helpers {
        r#"{"tag":"v0.0.20","tooling":{"admin_helpers":1}}"#
    } else {
        r#"{"tag":"v0.0.19","tooling":{"private_agents":1}}"#
    };
    fs::write(release.join("release.json"), manifest).unwrap();
    fs::set_permissions(
        release.join("release.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    for name in ["jarvis-models", "jarvis-credentials"] {
        fs::write(release.join(name), format!("versioned {name}\n")).unwrap();
        fs::set_permissions(release.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(legacy.join(name), format!("legacy {name}\n")).unwrap();
        fs::set_permissions(legacy.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::os::unix::fs::symlink(&release, &current).unwrap();
    (
        directory,
        current,
        releases,
        legacy,
        owner.uid(),
        owner.gid(),
    )
}

#[test]
fn versioned_admin_helpers_come_from_the_active_release() {
    let (_directory, current, releases, legacy, uid, gid) = admin_helper_layout(true);
    let models =
        resolve_admin_helper(&current, &releases, &legacy, AdminHelper::Models, uid, gid).unwrap();
    let credentials = resolve_admin_helper(
        &current,
        &releases,
        &legacy,
        AdminHelper::Credentials,
        uid,
        gid,
    )
    .unwrap();
    assert_eq!(models, releases.join("v0.0.20/jarvis-models"));
    assert_eq!(credentials, releases.join("v0.0.20/jarvis-credentials"));
    assert!(fs::read_to_string(models).unwrap().starts_with("versioned"));
    assert!(fs::read_to_string(credentials)
        .unwrap()
        .starts_with("versioned"));
}

#[test]
fn model_policy_location_follows_active_capability_not_cli_version() {
    let (_directory, current, releases, legacy, uid, gid) = admin_helper_layout(true);
    let resolve =
        || admin_helpers::resolve_model_policy_path(&current, &releases, &legacy, uid, gid);
    assert_eq!(
        resolve().unwrap(),
        PathBuf::from("/etc/jarvis/model-policy.json")
    );
    let manifest = releases.join("v0.0.20/release.json");
    fs::write(
        &manifest,
        r#"{"tag":"v0.0.20","tooling":{"admin_helpers":1,"model_policy_directory":1}}"#,
    )
    .unwrap();
    assert_eq!(
        resolve().unwrap(),
        PathBuf::from("/etc/jarvis/model-policy/policy.json")
    );
    fs::write(
        &manifest,
        r#"{"tag":"v0.0.20","tooling":{"admin_helpers":1,"model_policy_directory":2}}"#,
    )
    .unwrap();
    assert!(resolve().is_err());
}

#[test]
fn model_policy_legacy_helper_layout_remains_readable() {
    let (_directory, current, releases, legacy, uid, gid) = admin_helper_layout(false);
    assert_eq!(
        admin_helpers::resolve_model_policy_path(&current, &releases, &legacy, uid, gid).unwrap(),
        PathBuf::from("/etc/jarvis/model-policy.json")
    );
}

#[test]
fn legacy_release_without_capability_uses_fixed_compatibility_paths() {
    let (_directory, current, releases, legacy, uid, gid) = admin_helper_layout(false);
    let helper =
        resolve_admin_helper(&current, &releases, &legacy, AdminHelper::Models, uid, gid).unwrap();
    assert_eq!(helper, legacy.join("jarvis-models"));
}

#[test]
fn health_verifier_follows_the_managed_systemd_capability() {
    let (_directory, current, releases, legacy, uid, gid) = admin_helper_layout(true);
    let active = releases.join("v0.0.20");
    fs::write(
        active.join("release.json"),
        r#"{"tag":"v0.0.20","tooling":{"admin_helpers":1,"systemd_units":1}}"#,
    )
    .unwrap();
    fs::set_permissions(
        active.join("release.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let versioned = active.join("verify-home-node");
    let legacy_verifier = legacy.join("verify-home-node");
    fs::write(&versioned, "versioned verifier\n").unwrap();
    fs::write(&legacy_verifier, "legacy verifier\n").unwrap();
    fs::set_permissions(&versioned, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&legacy_verifier, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        resolve_health_verifier(&current, &releases, &legacy_verifier, uid, gid,).unwrap(),
        versioned
    );

    fs::remove_file(&versioned).unwrap();
    std::os::unix::fs::symlink(&legacy_verifier, &versioned).unwrap();
    assert!(resolve_health_verifier(&current, &releases, &legacy_verifier, uid, gid,).is_err());
}

#[test]
fn legacy_release_uses_fixed_health_verifier() {
    let (_directory, current, releases, legacy, uid, gid) = admin_helper_layout(false);
    let legacy_verifier = legacy.join("verify-home-node");
    fs::write(&legacy_verifier, "legacy verifier\n").unwrap();
    fs::set_permissions(&legacy_verifier, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        resolve_health_verifier(&current, &releases, &legacy_verifier, uid, gid,).unwrap(),
        legacy_verifier
    );
}

#[test]
fn admin_helper_resolution_rejects_escape_symlink_and_unsafe_mode() {
    let (directory, current, releases, legacy, uid, gid) = admin_helper_layout(true);
    let active = releases.join("v0.0.20");
    let helper = active.join("jarvis-models");

    fs::remove_file(&helper).unwrap();
    std::os::unix::fs::symlink(legacy.join("jarvis-models"), &helper).unwrap();
    assert!(
        resolve_admin_helper(&current, &releases, &legacy, AdminHelper::Models, uid, gid).is_err()
    );

    fs::remove_file(&helper).unwrap();
    fs::write(&helper, "unsafe\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        resolve_admin_helper(&current, &releases, &legacy, AdminHelper::Models, uid, gid).is_err()
    );

    let outside = directory.path().join("v0.0.20-outside");
    fs::create_dir(&outside).unwrap();
    fs::remove_file(&current).unwrap();
    std::os::unix::fs::symlink(outside, &current).unwrap();
    assert!(resolve_admin_helper(
        &current,
        &releases,
        &legacy,
        AdminHelper::Credentials,
        uid,
        gid
    )
    .is_err());
}

#[test]
fn arbitrary_admin_helper_name_is_rejected() {
    assert_eq!(
        AdminHelper::from_name("jarvis-models").unwrap(),
        AdminHelper::Models
    );
    assert!(AdminHelper::from_name("../../bin/sh").is_err());
    assert!(AdminHelper::from_name("arbitrary-helper").is_err());
}

#[test]
fn explicit_credential_and_model_helpers_use_normal_terminal_output() {
    assert_eq!(
        explicit_helper_subprocess_mode(false),
        SubprocessMode::InheritedInteractive
    );
    assert_eq!(
        explicit_helper_subprocess_mode(true),
        SubprocessMode::Streamed
    );
}

#[test]
fn mutation_lock_is_exclusive() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("admin.lock");
    let _first = mutation_lock(&path).unwrap();
    assert!(mutation_lock(&path).is_err());
}

#[test]
fn child_environment_is_minimal() {
    let command = trusted_command("true");
    let environment: BTreeMap<_, _> = command
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned())))
        .collect();
    assert_eq!(environment.get(OsStr::new("HOME")), Some(&"/root".into()));
    assert!(!environment.contains_key(OsStr::new("JARVIS_LLM_OPENAI_API_KEY")));
}

#[test]
fn repository_allowlist_rejects_shell_syntax() {
    assert!(valid_repository("HawkeyNL/PersonalJarvis"));
    assert!(!valid_repository("HawkeyNL/PersonalJarvis;id"));
    assert!(!valid_repository("../../etc/passwd"));
}

#[test]
fn trusted_updater_config_is_strict_and_never_shell_parsed() {
    let config = parse_updater_config(
        "JARVIS_UPDATE_REPOSITORY=HawkeyNL/PersonalJarvis\nJARVIS_UPDATE_CHANNEL=stable\n",
    )
    .unwrap();
    assert_eq!(config.repository, "HawkeyNL/PersonalJarvis");
    assert!(parse_updater_config("JARVIS_UPDATE_REPOSITORY=bad;id\n").is_err());
    assert!(parse_updater_config("JARVIS_UPDATE_REPOSITORY=a/b\nUNKNOWN=x\n").is_err());
    assert!(
        parse_updater_config("JARVIS_UPDATE_REPOSITORY=a/b\nJARVIS_UPDATE_REPOSITORY=c/d\n")
            .is_err()
    );
    assert!(parse_updater_config(
        "JARVIS_UPDATE_REPOSITORY=a/b\nJARVIS_GITHUB_CURL_NETRC=relative\n"
    )
    .is_err());
}

#[test]
fn device_trust_needs_one_target_and_never_auto_confirms_bulk_or_replacement() {
    use local_devices::DeviceCommand;
    let id = "0192abcd-0000-7000-8000-0000000000ef";
    let trust = |args: &[&str]| {
        Cli::try_parse_from(["jarvis", "devices", "trust"].iter().chain(args)).map(|cli| match cli
            .command
        {
            Some(Commands::Devices {
                command:
                    DeviceCommand::Trust {
                        device_id,
                        all_active,
                        replace,
                        yes,
                    },
            }) => (device_id.map(|id| id.to_string()), all_active, replace, yes),
            _ => panic!("expected devices trust"),
        })
    };
    let one = Some(id.to_string());
    assert_eq!(trust(&[id]).unwrap(), (one.clone(), false, false, false));
    assert_eq!(
        trust(&[id, "--yes"]).unwrap(),
        (one.clone(), false, false, true)
    );
    assert_eq!(
        trust(&[id, "--replace"]).unwrap(),
        (one, false, true, false)
    );
    assert_eq!(
        trust(&["--all-active"]).unwrap(),
        (None, true, false, false)
    );
    assert!(trust(&[]).is_err());
    assert!(trust(&[id, "--all-active"]).is_err());
    assert!(trust(&["--all-active", "--yes"]).is_err());
    assert!(trust(&["--all-active", "--replace"]).is_err());
    assert!(trust(&[id, "--replace", "--yes"]).is_err());
    assert!(trust(&["not-a-uuid"]).is_err());
}

#[test]
fn account_recovery_commands_take_one_typed_request_id() {
    use account_activation::{AccountCommand, RecoveryCommand};
    let id = "0192abcd-0000-7000-8000-0000000000ef";
    let parse = |args: &[&str]| {
        Cli::try_parse_from(["jarvis", "account", "recovery"].iter().chain(args)).map(|cli| {
            match cli.command {
                Some(Commands::Account {
                    command: AccountCommand::Recovery { command },
                }) => command,
                _ => panic!("expected account recovery"),
            }
        })
    };
    assert!(matches!(
        parse(&["status"]).unwrap(),
        RecoveryCommand::Status
    ));
    assert!(matches!(
        parse(&["confirm", id, "--yes"]).unwrap(),
        RecoveryCommand::Confirm { yes: true, .. }
    ));
    assert!(matches!(
        parse(&["confirm", id]).unwrap(),
        RecoveryCommand::Confirm { yes: false, .. }
    ));
    assert!(matches!(
        parse(&["deny", id]).unwrap(),
        RecoveryCommand::Deny { .. }
    ));
    assert!(parse(&["confirm"]).is_err());
    assert!(parse(&["confirm", "not-a-uuid", "--yes"]).is_err());
    assert!(parse(&["deny", id, "--yes"]).is_err());
}

#[test]
fn confirmation_is_explicit_and_non_secret() {
    assert!(confirmation_answer("yes\n"));
    assert!(confirmation_answer("Y"));
    assert!(!confirmation_answer(""));
    assert!(!confirmation_answer("yes; id"));
}

#[test]
fn dashboard_renders_compactly_on_narrow_terminals() {
    use ratatui::{backend::TestBackend, Terminal};

    let report = StatusReport {
        release: Some("v0.0.13".to_owned()),
        services: BTreeMap::from([("Core", "active".to_owned())]),
        updater_enabled: "enabled".to_owned(),
        agent_bundle: None,
    };
    let backend = TestBackend::new(32, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render_status_dashboard(frame, &report))
        .unwrap();
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Release:"));
    assert!(rendered.contains("Core:"));
}

#[test]
fn dashboard_includes_codex_broker_state() {
    use ratatui::{backend::TestBackend, Terminal};

    let report = StatusReport {
        release: Some("v0.0.14".to_owned()),
        services: BTreeMap::from([
            ("Core", "active".to_owned()),
            ("Codex broker", "active".to_owned()),
        ]),
        updater_enabled: "enabled".to_owned(),
        agent_bundle: None,
    };
    let backend = TestBackend::new(80, 18);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render_status_dashboard(frame, &report))
        .unwrap();
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Codex broker"));
}

#[test]
fn updater_plain_status_has_strict_json_conversion() {
    let values = parse_key_value_output(
        "Current:  v0.0.13\nPrevious: v0.0.12\nLatest: v0.0.14\nCore current: 0.1.0\nCore latest: 0.1.1\nCLI current: 0.1.0\nCLI latest: 0.1.0\nCore app current: 0.1.0\nCore app latest: 0.2.0\nUpdater: enabled\n",
    )
    .unwrap();
    assert_eq!(values.get("current").map(String::as_str), Some("v0.0.13"));
    assert_eq!(values.get("previous").map(String::as_str), Some("v0.0.12"));
    assert_eq!(
        values.get("core_app_latest").map(String::as_str),
        Some("0.2.0")
    );
    assert!(parse_key_value_output("not structured\n").is_err());
    assert!(parse_key_value_output("Current: one\nCurrent: two\n").is_err());
}

#[test]
fn update_summary_merges_status_and_check_without_ui_side_effects() {
    let mut summary = UpdateSummary::default();
    summary
        .merge_helper_output(
            "jarvis updater: resolved stable release v0.0.16\nCurrent: v0.0.15\nPrevious: v0.0.14\nLatest: v0.0.16\nUpdater: enabled\n",
        )
        .unwrap();
    assert_eq!(summary.current.as_deref(), Some("v0.0.15"));
    assert_eq!(summary.previous.as_deref(), Some("v0.0.14"));
    assert_eq!(summary.update_available, Some(true));
    summary
        .merge_helper_output(
            "Current: v0.0.15\nLatest: v0.0.16\nCore current: 0.1.0\nCore latest: 0.1.0\nCLI current: 0.1.0\nCLI latest: 0.1.0\nCore app current: 0.1.0\nCore app latest: 0.2.0\nUpdate: available\n",
        )
        .unwrap();
    assert_eq!(summary.core_app_current.as_deref(), Some("0.1.0"));
    assert_eq!(summary.core_app_latest.as_deref(), Some("0.2.0"));
    summary
        .merge_helper_output("Current: v0.0.16\nLatest: v0.0.16\nUpdate: not available\n")
        .unwrap();
    assert_eq!(summary.update_available, Some(false));
    assert_eq!(summary.updater.as_deref(), Some("enabled"));
    summary
        .merge_helper_output(
            "Current: v0.0.16\nLatest: v0.0.16\nSystemd units: repair-required\nUpdate: repair required\n",
        )
        .unwrap();
    assert_eq!(summary.update_available, Some(true));
}

#[test]
fn release_version_comparison_is_strict() {
    assert!(valid_component_version("0.1.0"));
    assert!(!valid_component_version("v0.1.0"));
    assert!(!valid_component_version("0.1.0;id"));
    assert!(release_is_newer("v0.0.16", "v0.0.15"));
    assert!(release_is_newer("v1.0.0", "v0.99.99"));
    assert!(!release_is_newer("v0.0.15", "v0.0.15"));
    assert!(!release_is_newer("not-a-tag", "v0.0.15"));
}

#[test]
fn update_center_renders_narrow_fixture_and_unavailable_history() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut center = UpdateCenter::base(Some(FixtureUpdateMode {
        fail_mutations: false,
    }));
    center.summary.current = Some("v0.0.15".to_owned());
    center.summary.latest = Some("v0.0.16".to_owned());
    center.candidates = vec![RollbackCandidate {
        version: "v0.0.10".to_owned(),
        current: false,
        verified: false,
        rollback_capable: false,
        reason: "verification marker is missing or invalid".to_owned(),
    }];
    center.screen = UpdateScreen::RollbackSelection;
    let backend = TestBackend::new(44, 14);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            frame.render_widget(Paragraph::new(update_screen_lines(&center)), frame.area());
        })
        .unwrap();
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Rollback candidates"));
    assert!(rendered.contains("v0.0.10"));
    assert!(!rendered.contains("credential"));
    assert!(!rendered.contains("api_key"));
}

#[test]
fn update_progress_is_bounded_and_strips_terminal_controls() {
    let mut messages = VecDeque::new();
    for index in 0..40 {
        push_bounded(&mut messages, format!("line {index}"), 18);
    }
    assert_eq!(messages.len(), 18);
    assert_eq!(
        sanitize_terminal_line("safe\u{1b}[31msecret"),
        "safe[31msecret"
    );
}

#[test]
fn successful_live_mutation_requires_the_old_tui_to_exit() {
    use std::os::unix::process::ExitStatusExt;

    let mut center = UpdateCenter::base(None);
    center
        .complete(ChildOutcome {
            operation: UpdateOperation::Version("v9.8.7".to_owned()),
            status: ExitStatus::from_raw(0),
            stdout: String::new(),
            stderr: String::new(),
        })
        .unwrap();
    assert_eq!(
        center.take_client_replacement().as_deref(),
        Some("Updated successfully to v9.8.7")
    );
    assert!(center.take_client_replacement().is_none());

    center
        .complete(ChildOutcome {
            operation: UpdateOperation::Check,
            status: ExitStatus::from_raw(0),
            stdout: "Current: v9.8.7\nLatest: v9.8.7\nUpdate: not available\n".to_owned(),
            stderr: String::new(),
        })
        .unwrap();
    assert!(center.take_client_replacement().is_none());

    center
        .complete(ChildOutcome {
            operation: UpdateOperation::Latest,
            status: ExitStatus::from_raw(256),
            stdout: String::new(),
            stderr: "activation failed; restored".to_owned(),
        })
        .unwrap();
    assert!(center.take_client_replacement().is_none());
}

#[test]
fn rollback_selection_requires_eligible_target_and_explicit_confirmation() {
    let mut center = UpdateCenter::base(Some(FixtureUpdateMode {
        fail_mutations: false,
    }));
    center.screen = UpdateScreen::RollbackSelection;
    center.candidates = vec![
        RollbackCandidate {
            version: "v0.0.10".to_owned(),
            current: false,
            verified: false,
            rollback_capable: false,
            reason: "invalid legacy release".to_owned(),
        },
        RollbackCandidate {
            version: "v0.0.14".to_owned(),
            current: false,
            verified: true,
            rollback_capable: true,
            reason: "eligible".to_owned(),
        },
    ];

    center.activate_selection().unwrap();
    assert_eq!(center.screen, UpdateScreen::RollbackSelection);
    assert!(center.confirmation.is_none());

    center.selected = 1;
    center.activate_selection().unwrap();
    assert_eq!(center.screen, UpdateScreen::RollbackConfirm);
    assert_eq!(center.selected, 0, "confirmation must default to Cancel");
    center.activate_selection().unwrap();
    assert_eq!(center.screen, UpdateScreen::RollbackSelection);

    center.selected = 1;
    center.activate_selection().unwrap();
    center.selected = 1;
    center.activate_selection().unwrap();
    assert_eq!(center.screen, UpdateScreen::Running);
    assert!(matches!(
        center.operation,
        Some(UpdateOperation::Rollback(ref version)) if version == "v0.0.14"
    ));
}

#[test]
fn model_policy_json_round_trips_without_credentials() {
    let policy: ModelPolicy = serde_json::from_str(
        r#"{"version":1,"models":[{"provider":"openai-api","model":"gpt-test","enabled":false,"source":"fixture"}]}"#,
    )
    .unwrap();
    assert_eq!(policy.models.len(), 1);
    let output = serde_json::to_string(&policy).unwrap();
    assert!(!output.contains("credential"));
    assert!(!output.contains("api_key"));
}

#[test]
fn agent_tree_manifest_projection_ignores_private_or_unknown_fields() {
    let manifest = br#"{
        "version":1,
        "bundle_id":"bundle-fixture",
        "agents":[{
            "id":"research",
            "path":"agents/research.json",
            "sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "name":"Research",
            "group":"Development",
            "model_policy":"research",
            "profile_lines":142,
            "source_updated_at":"2026-08-29T14:32:00+02:00",
            "instructions":"fixture-must-never-render",
            "api_key":"fixture-secret"
        }]
    }"#;
    let tree = parse_safe_agent_manifest(manifest, "bundle-fixture").unwrap();
    assert_eq!(tree.agents[0].group.as_deref(), Some("Development"));
    assert_eq!(tree.agents[0].name, "Research");
    assert_eq!(tree.agents[0].profile_lines, Some(142));
    assert_eq!(
        tree.agents[0].source_updated_at.as_deref(),
        Some("2026-08-29T14:32:00+02:00")
    );
    let retained = format!("{tree:?}");
    assert!(!retained.contains("fixture-must-never-render"));
    assert!(!retained.contains("fixture-secret"));
    let projected = serde_json::to_string(&tree.agents).unwrap();
    assert!(!projected.contains("instructions"));
    assert!(!projected.contains("api_key"));
    assert!(!projected.contains("path"));
    assert!(!projected.contains("sha256"));

    let legacy = br#"{
        "version":1,
        "bundle_id":"bundle-fixture",
        "agents":[{
            "id":"research",
            "path":"agents/research.json",
            "sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }]
    }"#;
    let legacy_tree = parse_safe_agent_manifest(legacy, "bundle-fixture").unwrap();
    assert_eq!(legacy_tree.agents[0].name, "research");
    assert_eq!(legacy_tree.agents[0].group, None);
    assert_eq!(legacy_tree.agents[0].profile_lines, None);
    assert_eq!(legacy_tree.agents[0].source_updated_at, None);
}

#[test]
fn agent_tree_manifest_rejects_unsafe_safe_metadata() {
    let invalid = br#"{
        "version":1,
        "bundle_id":"bundle-fixture",
        "agents":[{
            "id":"research",
            "path":"agents/research.json",
            "sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "profile_lines":0,
            "source_updated_at":"2026-08-29T14:32:00Z\nsecret"
        }]
    }"#;
    assert!(parse_safe_agent_manifest(invalid, "bundle-fixture").is_err());
}

#[test]
fn tooling_pair_replaces_both_completed_files() {
    let directory = tempfile::tempdir().unwrap();
    let admin_source = directory.path().join("admin-source");
    let updater_source = directory.path().join("updater-source");
    let admin_destination = directory.path().join("jarvis");
    let updater_destination = directory.path().join("updater");
    fs::write(&admin_source, "verified admin").unwrap();
    fs::write(&updater_source, "verified updater").unwrap();
    fs::write(&admin_destination, "old admin").unwrap();
    fs::write(&updater_destination, "old updater").unwrap();
    install_tooling_pair(
        &admin_source,
        &admin_destination,
        &updater_source,
        &updater_destination,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&admin_destination).unwrap(),
        "verified admin"
    );
    assert_eq!(
        fs::read_to_string(&updater_destination).unwrap(),
        "verified updater"
    );
    assert_eq!(
        fs::metadata(admin_destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
}

#[test]
fn tooling_pair_preflight_failure_keeps_both_installed_tools() {
    let directory = tempfile::tempdir().unwrap();
    let admin_source = directory.path().join("admin-source");
    let updater_source = directory.path().join("updater-source");
    let admin_destination = directory.path().join("jarvis");
    let updater_destination = directory.path().join("updater");
    fs::write(&admin_source, "verified admin").unwrap();
    fs::write(&updater_source, "verified updater").unwrap();
    fs::create_dir(&admin_destination).unwrap();
    fs::write(&updater_destination, "old updater").unwrap();
    assert!(install_tooling_pair(
        &admin_source,
        &admin_destination,
        &updater_source,
        &updater_destination,
    )
    .is_err());
    assert!(admin_destination.is_dir());
    assert_eq!(
        fs::read_to_string(updater_destination).unwrap(),
        "old updater"
    );
}

#[test]
fn failed_legacy_migration_rolls_back_only_new_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let created = directory.path().join("created.env");
    let existing = directory.path().join("existing.env");
    fs::write(&created, "new").unwrap();
    fs::write(&existing, "existing").unwrap();
    rollback_new_updater_config(true, &created).unwrap();
    rollback_new_updater_config(false, &existing).unwrap();
    assert!(!created.exists());
    assert_eq!(fs::read_to_string(existing).unwrap(), "existing");
}

fn update_args<const N: usize>(extra: [&str; N]) -> UpdateArgs {
    let cli = Cli::try_parse_from(["jarvis", "update"].into_iter().chain(extra)).unwrap();
    let Some(Commands::Update(args)) = cli.command else {
        panic!("expected update command");
    };
    args
}

#[test]
fn migrate_is_exclusive_and_takes_only_a_strict_tag() {
    for other in [
        &["--latest"][..],
        &["--check"],
        &["--status"],
        &["--rollback"],
        &["--version", "v1.2.3"],
    ] {
        let args = ["jarvis", "update", "--migrate", "v1.2.4"]
            .into_iter()
            .chain(other.iter().copied());
        assert!(Cli::try_parse_from(args).is_err(), "{other:?}");
    }
    for tag in ["v1.2", "1.2.3", "v1.2.3;id"] {
        assert!(Cli::try_parse_from(["jarvis", "update", "--migrate", tag]).is_err());
    }
    assert_eq!(
        UpdateInvocation::from_args(&update_args(["--migrate", "v1.2.3"])),
        UpdateInvocation::Migrate(Some("v1.2.3".to_owned()))
    );
    assert_eq!(
        UpdateInvocation::from_args(&update_args(["--migrate"])),
        UpdateInvocation::Migrate(None)
    );
}

#[test]
fn yes_skips_confirmation_only_for_an_explicit_target() {
    assert!(validate_update_confirmation(&update_args(["--migrate", "v1.2.3", "--yes"])).is_ok());
    assert!(validate_update_confirmation(&update_args(["--rollback", "--yes"])).is_ok());
    assert!(validate_update_confirmation(&update_args(["--migrate", "--yes"])).is_err());
    assert!(validate_update_confirmation(&update_args(["--latest", "--yes"])).is_err());
    assert!(validate_update_confirmation(&update_args(["--yes"])).is_err());
    assert!(validate_update_confirmation(&update_args(["--migrate"])).is_ok());
}

#[test]
fn typed_confirmation_requires_the_exact_tag() {
    assert!(typed_confirmation_matches("v1.2.3\n", "v1.2.3"));
    assert!(typed_confirmation_matches("v1.2.3\r\n", "v1.2.3"));
    for answer in [
        "",
        "\n",
        "y\n",
        "yes\n",
        " v1.2.3\n",
        "v1.2.30\n",
        "v1.2.3 \n",
    ] {
        assert!(!typed_confirmation_matches(answer, "v1.2.3"), "{answer:?}");
    }
}

#[test]
fn engine_switch_notice_names_only_a_pinned_official_image() {
    let release = tempfile::tempdir().unwrap();
    let image = format!("surrealdb/surrealdb@sha256:{}", "e".repeat(64));
    let write = |migration: serde_json::Value| {
        fs::write(
            release.path().join("release.json"),
            serde_json::json!({"schema_migration": migration}).to_string(),
        )
        .unwrap();
    };
    assert!(staged_engine_switch(release.path()).is_err());
    write(serde_json::json!({"version": 1, "target": 26}));
    assert_eq!(staged_engine_switch(release.path()).unwrap(), None);
    write(serde_json::json!({"version": 2, "target": 27, "engine": {"to_image": image}}));
    assert_eq!(
        staged_engine_switch(release.path()).unwrap(),
        Some(image.clone())
    );
    for unsafe_image in [
        "surrealdb/surrealdb:v4.1.0".to_owned(),
        format!("other/surrealdb@sha256:{}", "e".repeat(64)),
        format!("surrealdb/surrealdb@sha256:{}\x1b[2J", "e".repeat(64)),
    ] {
        write(serde_json::json!({"version": 2, "engine": {"to_image": unsafe_image}}));
        assert!(staged_engine_switch(release.path()).is_err());
    }
    for version in [
        serde_json::json!(2.0),
        serde_json::json!(3),
        serde_json::json!(null),
    ] {
        write(serde_json::json!({"version": version, "engine": {"to_image": image}}));
        assert!(staged_engine_switch(release.path()).is_err());
    }

    let engine = migration_notice("v1.2.3", Some(&image));
    assert!(engine.contains("new SurrealDB engine") && engine.contains(&image));
    assert!(engine
        .contains("restore the snapshot, the previous SurrealDB image and the previous release"));
    assert!(!migration_notice("v1.2.3", None).contains("engine"));
}

#[test]
fn candidate_updater_must_be_the_exact_owned_staged_file() {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let owner = fs::metadata(&root).unwrap().uid();
    let release = root.join("v1.2.3");
    fs::create_dir(&release).unwrap();
    fs::set_permissions(&release, fs::Permissions::from_mode(0o755)).unwrap();
    let updater = release.join("update-core-release");
    fs::write(&updater, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&updater, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(candidate_updater(&root, "v1.2.3", owner).unwrap(), updater);
    assert!(candidate_updater(&root, "v1.2.3", owner + 1).is_err());
    assert!(candidate_updater(&root, "../v1.2.3", owner).is_err());
    assert!(candidate_updater(&root, "v9.9.9", owner).is_err());

    fs::set_permissions(&updater, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(candidate_updater(&root, "v1.2.3", owner).is_err());
    fs::set_permissions(&updater, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(candidate_updater(&root, "v1.2.3", owner).is_err());
    fs::set_permissions(&updater, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&release, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(candidate_updater(&root, "v1.2.3", owner).is_err());
    fs::set_permissions(&release, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(candidate_updater(&root, "v1.2.3", owner).is_err());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

    // A symlinked updater or release directory never resolves to the
    // expected path, even when its target is otherwise acceptable.
    let linked = root.join("v1.2.4");
    fs::create_dir(&linked).unwrap();
    std::os::unix::fs::symlink(&updater, linked.join("update-core-release")).unwrap();
    assert!(candidate_updater(&root, "v1.2.4", owner).is_err());
    std::os::unix::fs::symlink(&release, root.join("v1.2.5")).unwrap();
    assert!(candidate_updater(&root, "v1.2.5", owner).is_err());
}

#[test]
fn migration_without_yes_requires_a_terminal_before_staging() {
    assert!(require_confirmation_terminal(false, false).is_err());
    assert!(require_confirmation_terminal(false, true).is_ok());
    assert!(require_confirmation_terminal(true, false).is_ok());
}

#[test]
fn migration_ignores_interrupts_once_services_may_stop() {
    ignore_interrupts().unwrap();
    for signal in [libc::SIGINT, libc::SIGHUP] {
        // Restoring the default reports the previously installed disposition.
        let previous = unsafe { libc::signal(signal, libc::SIG_DFL) };
        assert_eq!(previous, libc::SIG_IGN);
    }
}

#[test]
fn update_summary_parses_schema_and_derives_the_migration_target() {
    let mut summary = UpdateSummary::default();
    summary
        .merge_helper_output(
            "Current: v0.0.15\nLatest: v0.0.16\nSchema:   migration required\nUpdate: available\n",
        )
        .unwrap();
    assert_eq!(summary.schema.as_deref(), Some("migration required"));
    assert_eq!(migration_target(&summary).unwrap(), "v0.0.16");
    for schema in ["unchanged", "unsupported transition", "unknown"] {
        summary
            .merge_helper_output(&format!(
                "Current: v0.0.15\nLatest: v0.0.16\nSchema: {schema}\nUpdate: available\n"
            ))
            .unwrap();
        assert!(migration_target(&summary).is_err(), "{schema}");
    }
    assert!(migration_target(&UpdateSummary::default()).is_err());
}

#[test]
fn laya_cli_accepts_only_fixed_modes_and_no_paths() {
    for args in [
        &["jarvis", "laya", "status"][..],
        &["jarvis", "laya", "install"],
        &["jarvis", "laya", "enable"],
        &["jarvis", "laya", "disable"],
        &["jarvis", "laya", "mode", "off"],
        &["jarvis", "laya", "mode", "shadow"],
        &["jarvis", "laya", "mode", "primary"],
    ] {
        assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
    }
    for args in [
        &["jarvis", "laya", "mode", "on"][..],
        &["jarvis", "laya", "mode"],
        &["jarvis", "laya", "install", "/tmp/wheels"],
        &["jarvis", "laya", "install", "--url", "https://example.com"],
        &["jarvis", "laya", "uninstall"],
    ] {
        assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
    }
}

#[test]
fn env_cli_offers_merge_and_tidy_only() {
    for args in [
        &["jarvis", "env", "merge"][..],
        &[
            "jarvis",
            "env",
            "merge",
            "--template",
            "/opt/jarvis/releases/v1.2.3/core.env.template",
        ],
        &["jarvis", "env", "tidy"],
        &["jarvis", "env", "tidy", "--check"],
    ] {
        assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
    }
    for args in [
        &["jarvis", "env"][..],
        &["jarvis", "env", "set", "JARVIS_A=1"],
        &["jarvis", "env", "merge", "--yes"],
        &["jarvis", "env", "tidy", "--yes"],
    ] {
        assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
    }
}

#[test]
fn persona_cli_accepts_only_hashes_and_no_paths() {
    let hash = "0123456789abcdef".repeat(4);
    for args in [
        vec!["jarvis", "persona", "status"],
        vec!["jarvis", "persona", "install"],
        vec!["jarvis", "persona", "install", "--expect-sha256", &hash],
        vec![
            "jarvis",
            "persona",
            "install",
            "--expect-sha256",
            &hash,
            "--yes",
        ],
        vec!["jarvis", "persona", "rollback", "--to", &hash],
        vec!["jarvis", "persona", "rollback", "--to", &hash, "--yes"],
    ] {
        assert!(Cli::try_parse_from(&args).is_ok(), "{args:?}");
    }
    let upper = hash.to_uppercase();
    for args in [
        // --yes without an explicit target hash.
        vec!["jarvis", "persona", "install", "--yes"],
        vec!["jarvis", "persona", "install", "--source", "/tmp/checkout"],
        vec![
            "jarvis",
            "persona",
            "install",
            "--expect-sha256",
            &hash[..12],
        ],
        vec!["jarvis", "persona", "rollback"],
        vec!["jarvis", "persona", "rollback", "--to", &hash[..12]],
        vec!["jarvis", "persona", "rollback", "--to", &upper],
        vec!["jarvis", "persona", "rollback", "--to", "../../etc/shadow"],
        vec!["jarvis", "persona", "edit"],
    ] {
        assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
    }
}
