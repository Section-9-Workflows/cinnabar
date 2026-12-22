//! Terminal access to Cinnabar's Microsoft sign-in and Bedrock Realm catalog.

use crate::core::{self, Core};
use anyhow::{Context, Result, bail};
use bridge::contract::{AuthState, ConnectTarget, REALM_TARGET_PREFIX};
use std::{io::Write, path::Path, time::Duration};

const HELP: &str = "Poulygon native Bedrock client

  poulygon-realms setup                Prepare and validate the real game assets
  poulygon-realms login                Sign in with Microsoft's browser code
  poulygon-realms list                 List the Realms your account can access
  poulygon-realms select \"Realm name\"  Save a Realm by exact name or realm_id/ID
  poulygon-realms play <address>       Connect using the native console client
  poulygon-realms observe [address]    Follow nearby players, or use the saved Realm
  poulygon-realms status               Show the saved selection without connecting
  poulygon-realms upload-spool         Upload sealed local spool segments and report hold state

Use a Microsoft/Xbox account with access to the Bedrock Realm.
On Linux, play needs an active console and device access. Windows opens a game window.
Set POULYGON_HEADLESS=1 to run play or observe with no display, input devices or audio.
It supports world loading and movement; full survival gameplay is still in development.
Tokens stay in your private local state directory. Ctrl+C cancels sign-in.
";

#[tokio::main(flavor = "current_thread")]
pub async fn main() -> std::process::ExitCode {
    #[cfg(unix)]
    let mut terminate =
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "Cannot handle termination: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
    #[cfg(unix)]
    let mut hangup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(signal) => signal,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "Cannot handle hangup: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    #[cfg(unix)]
    let result = tokio::select! {
        result = run() => result,
        signal = tokio::signal::ctrl_c() => signal.context("Handle Ctrl+C").and_then(|()| Err(anyhow::anyhow!("Cancelled"))),
        _ = terminate.recv() => Err(anyhow::anyhow!("Terminated")),
        _ = hangup.recv() => Err(anyhow::anyhow!("Terminal closed")),
    };
    #[cfg(windows)]
    let result = tokio::select! {
        result = run() => result,
        signal = tokio::signal::ctrl_c() => signal.context("Handle Ctrl+C").and_then(|()| Err(anyhow::anyhow!("Cancelled"))),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "{error:#}");
            if error
                .downcast_ref::<crate::storage::StorageHoldError>()
                .is_some()
            {
                std::process::ExitCode::from(crate::storage::STORAGE_HOLD_EXIT_CODE)
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "--help" | "-h") {
        return Ok(write!(std::io::stdout(), "{HELP}")?);
    }
    let command = args[0].as_str();
    if !matches!(
        command,
        "setup" | "login" | "list" | "select" | "status" | "play" | "observe" | "upload-spool"
    ) || (command == "observe" && args.len() > 2)
        || (command != "observe"
            && args.len()
                != if matches!(command, "select" | "play") {
                    2
                } else {
                    1
                })
    {
        bail!("Invalid arguments. Run poulygon-realms --help");
    }
    let (state, lock) = core::state_directory()?;
    if command == "setup" {
        return crate::setup::run(&state, lock).await;
    }
    if command == "status" {
        return show_selection(&state);
    }
    if command == "upload-spool" {
        let storage = crate::storage::StorageManager::open_for_drain(&state)?;
        let _lock = lock;
        let mut drain_complete = false;
        match crate::play::upload_spool_once(&storage, Duration::from_secs(180)) {
            Ok(outcome) => {
                drain_complete = outcome.complete;
                let snap = storage.snapshot();
                let _ = writeln!(
                    std::io::stdout(),
                    "Uploaded {} segments; ready={} quarantined={} used={}MiB/{}MiB avail={}MiB",
                    outcome.archived,
                    snap.ready_segments,
                    outcome.quarantined,
                    snap.used_bytes / 1_048_576,
                    snap.cap_bytes / 1_048_576,
                    snap.avail_bytes / 1_048_576
                );
            }
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "Spool upload incomplete: {err:#}");
            }
        }
        // Judge completeness before this seal: it can create a new ready file
        // after the last upload, and that file is safe on disk for next time.
        // In drain mode the seal does not touch epoch state.
        if let Err(err) = storage.final_seal() {
            drain_complete = false;
            let _ = writeln!(
                std::io::stderr(),
                "Final seal after spool drain failed: {err:#}"
            );
        }
        if storage.can_resume()? {
            return Ok(());
        }
        if drain_complete && storage.fresh_pressure()? == crate::storage::Pressure::Normal {
            return Ok(());
        }
        let snap = storage.snapshot();
        let reason = if drain_complete {
            format!(
                "drain complete but disk pressure is not normal: {} bytes in use cannot be freed by uploading (used={}MiB/{}MiB avail={}MiB reserve={}MiB)",
                snap.used_bytes,
                snap.used_bytes / 1_048_576,
                snap.cap_bytes / 1_048_576,
                snap.avail_bytes / 1_048_576,
                snap.reserve_bytes / 1_048_576
            )
        } else {
            snap.stop_reason.unwrap_or_else(|| {
                format!(
                    "above resume threshold: used={}MiB/{}MiB avail={}MiB reserve={}MiB",
                    snap.used_bytes / 1_048_576,
                    snap.cap_bytes / 1_048_576,
                    snap.avail_bytes / 1_048_576,
                    snap.reserve_bytes / 1_048_576
                )
            })
        };
        return Err(crate::storage::StorageHoldError { reason }.into());
    }
    struct StorageSealGuard(Option<std::sync::Arc<crate::storage::StorageManager>>);
    impl Drop for StorageSealGuard {
        fn drop(&mut self) {
            if let Some(mgr) = self.0.take() {
                let _ = mgr.final_seal();
            }
        }
    }
    let storage = if matches!(command, "play" | "observe") {
        let mgr = crate::storage::StorageManager::open(&state)?;
        if mgr.stop_requested() {
            let snap = mgr.snapshot();
            let _ = mgr.final_seal();
            return Err(crate::storage::StorageHoldError {
                reason: snap
                    .stop_reason
                    .unwrap_or_else(|| "disk cap or reserve reached before launch".into()),
            }
            .into());
        }
        Some(mgr)
    } else {
        None
    };
    // Declared BEFORE `core` so on any early exit before play::run, Rust drops `core`
    // (stopping bedrock-core and joining core-stderr-spool) BEFORE final `final_seal()`.
    let _storage_guard = StorageSealGuard(storage.clone());
    let mut core = Core::start(&state, command == "observe", storage.clone()).await?;
    authenticate(&mut core).await?;
    if command == "login" {
        return Ok(());
    }
    while bridge::read_status(core.path()).await?.lifecycle != bridge::contract::Lifecycle::Running
    {
        core.check_running()?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    core.check_running()?;
    if matches!(command, "play" | "observe") {
        let address = if let Some(address) = args.get(1) {
            address.clone()
        } else {
            let value: serde_json::Value = serde_json::from_slice(
                &std::fs::read(state.join("selected-realm.json"))
                    .context("No saved Realm. Run list, then select its name")?,
            )?;
            let ConnectTarget::Realm(id) = serde_json::from_value(value["target"].clone())? else {
                bail!("Saved target is not a Realm");
            };
            format!("{REALM_TARGET_PREFIX}{id}")
        };
        let target = address
            .strip_prefix(REALM_TARGET_PREFIX)
            .map(|id| ConnectTarget::Realm(id.to_owned()))
            .unwrap_or_else(|| ConnectTarget::RakNet(address.clone()));
        bridge::connect_target(core.path(), &target)
            .await
            .context("Select game server")?;
        return crate::play::run(
            core,
            state,
            lock,
            address,
            command == "observe",
            storage.context("Storage manager required for play/observe")?,
        )
        .await;
    }
    let realms = bridge::list_realms(core.path())
        .await
        .context("Read the live Bedrock Realm list")?;
    if realms.is_empty() {
        bail!(
            "No Realms are visible to this account. Check that this Xbox account has received and accepted a Realm invitation in Minecraft Bedrock."
        );
    }
    if command == "list" {
        for realm in &realms {
            writeln!(
                std::io::stdout(),
                "{}\n  Owner: {} | State: {}{} | Players: {}\n  {}",
                terminal(&realm.name),
                terminal(&realm.owner),
                terminal(&realm.state),
                if realm.expired { " (expired)" } else { "" },
                realm.online_players,
                terminal(&realm.target)
            )?;
        }
        return Ok(());
    }
    let matches: Vec<_> = realms
        .iter()
        .filter(|r| r.target == args[1] || r.name.eq_ignore_ascii_case(&args[1]))
        .collect();
    let realm = match matches.as_slice() {
        [realm] => *realm,
        [] => bail!("No Realm matches that exact name or target. Run poulygon-realms list"),
        _ => bail!("More than one Realm has that name. Select its realm_id/ID from the list"),
    };
    let id = realm
        .target
        .strip_prefix(REALM_TARGET_PREFIX)
        .filter(|id| !id.is_empty())
        .context("The Realm has no supported native join target")?;
    let selection =
        serde_json::json!({ "name": realm.name, "target": ConnectTarget::Realm(id.to_owned()) });
    let mut file = tempfile::NamedTempFile::new_in(&state)?;
    serde_json::to_writer_pretty(&mut file, &selection)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(state.join("selected-realm.json"))?;
    writeln!(
        std::io::stdout(),
        "Selected: {}. Saved locally; no game connection was started.",
        terminal(&realm.name)
    )?;
    Ok(())
}

async fn authenticate(core: &mut Core) -> Result<()> {
    writeln!(std::io::stdout(), "Checking your Microsoft/Xbox account...")?;
    let mut previous = None;
    loop {
        core.check_running()?;
        let account = bridge::account_status(core.path())
            .await
            .context("Read the core's sign-in status")?;
        if previous.as_ref() != Some(&account) {
            match account.state {
                AuthState::AwaitingCode => {
                    let uri = account
                        .verification_uri
                        .as_deref()
                        .context("Sign-in has no verification URL")?;
                    let code = account
                        .user_code
                        .as_deref()
                        .context("Sign-in has no browser code")?;
                    writeln!(
                        std::io::stdout(),
                        "Open {} on your phone or another computer and enter {}.\nWaiting for Microsoft to finish sign-in...",
                        terminal(uri),
                        terminal(code)
                    )?;
                }
                AuthState::SignedIn => {
                    writeln!(
                        std::io::stdout(),
                        "Signed in{}.",
                        account
                            .gamertag
                            .as_ref()
                            .map(|tag| format!(" as {}", terminal(tag)))
                            .unwrap_or_default()
                    )?;
                    return Ok(());
                }
                AuthState::Failed => bail!(
                    "Sign-in failed: {}",
                    terminal(
                        account
                            .reason
                            .as_deref()
                            .unwrap_or("the core returned no reason")
                    )
                ),
                AuthState::Offline | AuthState::SignedOut => {}
            }
            previous = Some(account);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn show_selection(state: &Path) -> Result<()> {
    let path = state.join("selected-realm.json");
    let value: serde_json::Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Read saved Realm selection")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            writeln!(
                std::io::stdout(),
                "No Realm selected. Run poulygon-realms list, then select its name."
            )?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let target: ConnectTarget = serde_json::from_value(value["target"].clone())?;
    let ConnectTarget::Realm(id) = target else {
        bail!("Saved target is not a Realm");
    };
    writeln!(
        std::io::stdout(),
        "Selected: {}\n{}{}\nSelection only; no live game connection.",
        terminal(
            value["name"]
                .as_str()
                .context("Saved selection has no Realm name")?
        ),
        REALM_TARGET_PREFIX,
        terminal(&id)
    )?;
    Ok(())
}

pub(crate) fn terminal(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
