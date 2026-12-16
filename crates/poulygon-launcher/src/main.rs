//! Console launcher for the Linux Poulygon port.
#[cfg(any(target_os = "linux", windows))]
mod app;
#[cfg(any(target_os = "linux", windows))]
mod core;
#[cfg(any(target_os = "linux", windows))]
mod play;
#[cfg(any(target_os = "linux", windows))]
mod setup;
#[cfg(any(target_os = "linux", windows))]
mod storage;

#[cfg(any(target_os = "linux", windows))]
fn main() -> std::process::ExitCode {
    app::main()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn main() -> std::process::ExitCode {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "The Poulygon Realm launcher requires Linux or Windows."
    );
    std::process::ExitCode::FAILURE
}
