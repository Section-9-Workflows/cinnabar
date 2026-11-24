use anyhow::{Context, Result, bail};
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Instant,
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

pub struct Core {
    child: Child,
    directory: tempfile::TempDir,
    log: PathBuf,
}

impl Core {
    pub async fn start(state: &Path, skip_resource_packs: bool) -> Result<Self> {
        let executable = core_executable()?;
        // A short private directory keeps the Unix sockets inside their owning directory.
        #[cfg(unix)]
        let directory = tempfile::Builder::new().prefix("poulygon-").tempdir()?;
        #[cfg(windows)]
        let directory = tempfile::Builder::new()
            .prefix("poulygon-")
            .tempdir_in(state)?;
        #[cfg(windows)]
        launcher::accounts::private_directory(directory.path())?;
        let log = state.join("core.log");
        let stderr = open_log(&log)?;
        let mut command = Command::new(&executable);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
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

#[cfg(unix)]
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

/// Opens a log without following a substituted symlink or reparse point.
pub fn open_log(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    #[cfg(windows)]
    reject_reparse(&file.metadata()?)?;
    Ok(file)
}

fn core_executable() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("POULYGON_CORE") {
        return Ok(path.into());
    }
    #[cfg(windows)]
    return Ok(std::env::current_exe()?.with_file_name("bedrock-core.exe"));
    #[cfg(unix)]
    bail!("Use the packaged poulygon-realms launcher (POULYGON_CORE is unset)");
}

#[cfg(windows)]
fn reject_reparse(metadata: &std::fs::Metadata) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    if metadata.file_attributes() & 0x400 != 0 {
        bail!("Refusing a reparse point in the account directory");
    }
    Ok(())
}

#[cfg(windows)]
pub fn state_directory() -> Result<(PathBuf, File)> {
    use std::os::windows::fs::OpenOptionsExt;
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unset")?);
    if !base.is_absolute() {
        bail!("LOCALAPPDATA must be absolute");
    }
    let state = base.join("Poulygon").join("realms");
    for path in [base.join("Poulygon"), state.clone()] {
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            reject_reparse(&metadata)?;
        }
        launcher::accounts::private_directory(&path)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(0x0020_0000)
        .open(state.join("launcher.lock"))?;
    reject_reparse(&lock.metadata()?)?;
    lock.try_lock()
        .context("Another Realm launcher is using this account")?;
    Ok((state, lock))
}
