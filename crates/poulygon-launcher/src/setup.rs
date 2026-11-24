//! First-run preparation through the existing carrier compiler and admission policy.

use anyhow::{Context, Result, bail};
use launcher::install_layout::{InstallEnvironment, InstallLayout, Platform};
use launcher_host::native_dialog::{Consent, Prompter};
use std::{
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(unix)]
use std::io::IsTerminal;

struct Cancellation(Arc<AtomicBool>);

impl Drop for Cancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Keeps setup cancellable while its compiler and prompts run outside the async executor.
pub async fn run(state: &Path, lock: std::fs::File) -> Result<()> {
    let cancel = Cancellation(Arc::new(AtomicBool::new(false)));
    let worker_cancel = Arc::clone(&cancel.0);
    let layout = layout(state)?;
    tokio::task::spawn_blocking(move || {
        // Cancellation must finish reaping the compiler before another setup can enter.
        let _lock = lock;
        let prompter = ConsolePrompter {
            cancel: &worker_cancel,
        };
        let mut previous = None;
        let outcome = first_run::ensure_console(&layout, &prompter, &worker_cancel, |update| {
            let line = format!("{} {}", update.title, update.detail);
            if previous.as_ref() != Some(&line) {
                prompter.info("Setup", &line);
                previous = Some(line);
            }
        })?;
        if outcome == first_run::Outcome::Quit {
            bail!("Setup cancelled");
        }
        writeln!(
            std::io::stdout(),
            "Assets ready: {}",
            layout.compiled_assets.display()
        )?;
        writeln!(
            std::io::stdout(),
            "This prepares resources; it does not enter a world."
        )?;
        Ok(())
    })
    .await
    .context("Asset setup worker stopped")?
}

struct ConsolePrompter<'a> {
    cancel: &'a AtomicBool,
}

impl Prompter for ConsolePrompter<'_> {
    #[cfg(unix)]
    fn confirm(&self, title: &str, body: &str) -> Consent {
        if !std::io::stdin().is_terminal() || self.cancel.load(Ordering::Relaxed) {
            return Consent::Unavailable;
        }
        self.info(title, body);
        let mut output = std::io::stderr();
        if write!(output, "Continue? [y/N] ")
            .and_then(|()| output.flush())
            .is_err()
        {
            return Consent::Unavailable;
        }
        let mut answer = Vec::new();
        let mut overflow = false;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Consent::Declined;
            }
            let mut input = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // Polling lets Ctrl+C cancel a prompt without leaving a blocked setup worker.
            let ready = unsafe { libc::poll(&mut input, 1, 100) };
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Consent::Unavailable;
            }
            if ready == 0 {
                continue;
            }
            if input.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Consent::Unavailable;
            }
            let mut byte = 0_u8;
            if unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) } != 1 {
                return Consent::Unavailable;
            }
            if byte == b'\n' {
                let yes = !overflow
                    && matches!(
                        String::from_utf8_lossy(&answer)
                            .trim()
                            .to_ascii_lowercase()
                            .as_str(),
                        "y" | "yes"
                    );
                return if yes {
                    Consent::Accepted
                } else {
                    Consent::Declined
                };
            }
            if answer.len() < 64 {
                answer.push(byte);
            } else {
                overflow = true;
            }
        }
    }

    #[cfg(windows)]
    fn confirm(&self, title: &str, body: &str) -> Consent {
        if self.cancel.load(Ordering::Relaxed) {
            return Consent::Declined;
        }
        launcher_host::native_dialog::NativePrompter.confirm(title, body)
    }

    fn info(&self, title: &str, body: &str) {
        let _ = writeln!(
            std::io::stderr(),
            "{}: {}",
            crate::app::terminal(title),
            crate::app::terminal(body)
        );
    }

    fn alert(&self, title: &str, body: &str) {
        self.info(title, body);
    }
}

pub(crate) fn layout(state: &Path) -> Result<InstallLayout> {
    InstallLayout::resolve(
        if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Linux
        },
        &InstallEnvironment {
            // The bundled ELF loader is /proc/self/exe; the wrapper supplies the client path.
            executable: executable_path()?,
            user_root: Some(
                state
                    .parent()
                    .context("Missing Poulygon state parent")?
                    .join("minecraft"),
            ),
            home: std::env::var_os("HOME").map(Into::into),
            local_app_data: None,
            xdg_config_home: None,
            xdg_data_home: None,
            xdg_runtime_dir: None,
        },
    )
    .map(InstallLayout::with_prepared_assets)
    .map_err(Into::into)
}

fn executable_path() -> Result<std::path::PathBuf> {
    #[cfg(windows)]
    return Ok(std::env::current_exe()?);
    #[cfg(unix)]
    std::env::var_os("POULYGON_LAUNCHER")
        .map(std::path::PathBuf::from)
        .context("Use the packaged poulygon-realms launcher (POULYGON_LAUNCHER is unset)")?
        .canonicalize()
        .map_err(Into::into)
}
