#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    freefall_windows::desktop::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("freefall-desktop runs on Windows only");
    std::process::exit(2);
}
