use anyhow::{Context, Result, bail};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Instant,
};

pub struct Core {
    child: Child,
    directory: tempfile::TempDir,
    log: PathBuf,
}

impl Core {
    pub async fn start(state: &Path, skip_resource_packs: bool) -> Result<Self> {
        let executable = std::env::var_os("POULYGON_CORE")
            .map(PathBuf::from)
            .context("Use the packaged poulygon-realms launcher (POULYGON_CORE is unset)")?;
        // A short private directory keeps the Unix sockets inside their owning directory.
        let directory = tempfile::Builder::new().prefix("poulygon-").tempdir()?;
        let log = state.join("core.log");
        let stderr = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&log)?;
        let mut command = Command::new(&executable);
        if skip_resource_packs {
            command.arg("-skip-resource-packs");
        }
        let child = command
            .arg("-socket-dir")
            .arg(directory.path())
            .arg("-auth-cache")
            .arg(state.join("auth.json"))
            .arg("-control-status")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .with_context(|| format!("Start {}", executable.display()))?;
        let mut core = Self {
            child,
            directory,
            log,
        };
        let started = Instant::now();
        while !bridge::control_endpoint_path(core.path()).exists() {
            core.check_running()?;
            if started.elapsed() >= bridge::CORE_START_TIMEOUT {
                bail!(
                    "The core did not publish its control endpoint; see {}",
                    core.log.display()
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Ok(core)
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub fn check_running(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            bail!("The core exited ({status}); see {}", self.log.display());
        }
        Ok(())
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // EOF asks the upstream lifeline to stop its services and flush credential updates.
        drop(self.child.stdin.take());
        if let Err(error) = self.child.wait() {
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!("Could not reap the Realm helper: {error}\n"),
            );
        }
    }
}

pub fn state_directory() -> Result<(PathBuf, File)> {
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        bail!("Run this launcher as your normal user, without sudo");
    }
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        Some(base) => PathBuf::from(base),
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(".local/state")
        }
    };
    if !base.is_absolute() {
        bail!("The state directory must be absolute");
    }
    let state = base.join("poulygon/realms");
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)?;
    let metadata = std::fs::symlink_metadata(&state)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        bail!(
            "{} must be a private directory owned by your user (mode 700)",
            state.display()
        );
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state.join("launcher.lock"))?;
    lock.try_lock()
        .context("Another Realm launcher is using this account")?;
    Ok((state, lock))
}
