use clap::Parser;

// Library exposes everything; the binary is a thin entrypoint.
use roadboard::cli::{Cli, execute};

fn main() {
    // Match herdr-projects: make sure ~/.local/bin is on PATH so spawned
    // `obsidian` / `herdr` resolves even from a minimal plugin environment.
    prepend_local_bin();

    let cli = Cli::parse();
    if let Err(e) = execute(cli) {
        eprintln!("roadboard: {e}");
        std::process::exit(1);
    }
}

fn prepend_local_bin() {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let Some(home) = home else { return };
    let bin = std::env::var_os("XDG_BIN_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("bin"));
    if let Some(cur) = std::env::var_os("PATH") {
        let mut paths = vec![bin];
        for p in std::env::split_paths(&cur) {
            paths.push(p);
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            // Runs before any thread is spawned; mutating PATH here is safe.
            unsafe { std::env::set_var("PATH", joined) };
        }
    }
}
