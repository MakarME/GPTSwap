#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod billing;
mod crypto;
mod diagnostics;
mod i18n;
mod mcp;
mod mcp_pipe;
mod model;
mod native;
mod purchase;
mod session;
mod store;
mod subscription;
mod task_resume;
mod token_monitor;
mod token_pricing;
mod token_usage;
mod ui;
mod update;
mod update_install;
mod usage_history;

fn main() {
    let os_args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(command @ ("--apply-update" | "--update-launch")) =
        os_args.first().and_then(|argument| argument.to_str())
    {
        let outcome = if command == "--apply-update" {
            update_install::apply(&os_args[1..])
        } else {
            update_install::Startup::open(&os_args[1..]).and_then(|startup| run(&[], Some(startup)))
        };
        if let Err(error) = outcome {
            // The updater reports a launch failure after restoring the previous executable.
            if command == "--apply-update" {
                ui::native_error(&error.to_string());
            }
            std::process::exit(1);
        }
        return;
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    let stdio = args == ["--mcp"] || (args.is_empty() && mcp::has_stdio_transport());
    let outcome = if stdio { mcp::run() } else { run(&args, None) };
    if let Err(error) = outcome {
        if !stdio && (args.is_empty() || args.as_slice() == ["--startup"]) {
            ui::native_error(&error.to_string());
        } else {
            eprintln!("{error}");
        }
        std::process::exit(1);
    }
}

fn run(args: &[String], startup: Option<update_install::Startup>) -> std::io::Result<()> {
    let at_startup = args == ["--startup"];
    let mcp_host = args == ["--mcp-host"];
    match args.first().map(String::as_str) {
        Some("--mcp-host") if mcp_host => {}
        Some("--check-active-tasks") => {
            println!(
                "Active local Codex Desktop tasks: {}",
                task_resume::active()?.len()
            );
            return Ok(());
        }
        Some("--check-desktop") => {
            let (processes, windows) = native::desktop_inventory()?;
            println!("Desktop processes: {processes}; associated windows: {windows}");
            return Ok(());
        }
        Some("--check-edge") => {
            return session::check_edge(args.get(1).is_some_and(|arg| arg == "--window"));
        }
        Some("--check-vault") => {
            let (accounts, recovered) = store::load(&store::directory()?)?;
            println!("Accounts: {}; recovered: {recovered}", accounts.len());
            return Ok(());
        }
        Some("--check-active") => {
            let (accounts, _) = store::load(&store::directory()?)?;
            let keys: Vec<_> = accounts
                .iter()
                .filter(|a| a.eligible())
                .map(model::Account::key)
                .collect();
            let (active, data) = session::active_limits(&keys, false)?;
            let has_limits = data.is_some_and(|check| check.limits.is_ok());
            println!("Active: {}; limits: {}", active.is_some(), has_limits);
            if active.is_some() && !has_limits {
                return Err(std::io::Error::other(
                    "No quota snapshot for the registered accounts.",
                ));
            }
            return Ok(());
        }
        Some("--check-background") => {
            let (accounts, _) = store::load(&store::directory()?)?;
            let keys: Vec<_> = accounts
                .iter()
                .filter(|a| a.eligible())
                .map(model::Account::key)
                .collect();
            let (before, _) = session::active_limits(&[], false)?;
            let account = accounts
                .iter()
                .find(|a| a.eligible() && Some(a.key()) == before)
                .or_else(|| accounts.iter().find(|a| a.eligible()))
                .ok_or_else(|| std::io::Error::other("No enabled accounts."))?;
            let result = session::inactive_limits(account, &session::Cancellation::default());
            let (after, _) = session::active_limits(&keys, false)?;
            if before != after {
                return Err(std::io::Error::other("Desktop identity changed."));
            }
            let usage = result?.limits?;
            println!(
                "5-hour: {}; weekly: {}; Desktop identity preserved.",
                usage.five_hour.is_some(),
                usage.weekly.is_some()
            );
            return Ok(());
        }
        Some("--startup") if at_startup => {}
        Some(_) => return Err(std::io::Error::other("Неизвестный параметр запуска.")),
        None => {}
    }
    let instance = if startup.is_some() {
        Some(native::instance_marker()?.0)
    } else {
        native::single_instance()?
    };
    let Some(_instance) = instance else {
        if at_startup || mcp_host {
            return Ok(());
        }
        return Err(std::io::Error::other("GPTSwap уже открыт."));
    };
    let directory = store::directory()?;
    let (accounts, restored) = store::load(&directory)?;
    ui::run(directory, accounts, restored, at_startup, mcp_host, startup)
}
