#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    maybe_attach_parent_console();
    std::process::exit(dcc_buddy_daemon::run_cli("dcc-buddy-daemon", true));
}

#[cfg(windows)]
fn maybe_attach_parent_console() {
    let wants_console = std::env::args().skip(1).any(|arg| {
        matches!(
            arg.as_str(),
            "-h" | "--help" | "help" | "-V" | "--version" | "manifest" | "status"
        )
    });
    if wants_console {
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        unsafe extern "system" {
            fn AttachConsole(dwProcessId: u32) -> i32;
        }
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
