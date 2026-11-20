//! Console launcher for the Linux Poulygon port.
#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod core;
#[cfg(target_os = "linux")]
mod play;
#[cfg(target_os = "linux")]
mod setup;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    app::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "The Poulygon Realm launcher requires Linux."
    );
    std::process::ExitCode::FAILURE
}
