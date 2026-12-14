// No console window on Windows for the graphical interface.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use cleanroom::core::{logging, util};
use cleanroom::{cli, ui};

fn main() {
    util::limit_malloc_arenas();
    let argv: Vec<String> = std::env::args().collect();
    let options: Vec<&str> = argv.iter().skip(1).map(String::as_str).collect();
    let gui = options.iter().all(|a| *a == "--minimized");
    if !gui {
        #[cfg(windows)]
        attach_console();
        std::process::exit(cli::main(argv));
    }
    logging::setup(&format!("Cleanroom {}", cleanroom::VERSION));
    if !ui::tray::acquire_instance_lock() {
        // Another window is already open (or starting): show it again and stop.
        for _ in 0..30 {
            if ui::tray::wake_existing_instance() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        log::info!("Already open: existing window shown again");
        return;
    }
    if let Err(error) = ui::app::run(options.contains(&"--minimized")) {
        log::error!("Interface: {error}");
        eprintln!("Cleanroom could not open its window: {error}");
        std::process::exit(1);
    }
}

/// The command line writes to the console that launched it ("windowed" binary in release builds).
#[cfg(windows)]
fn attach_console() {
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
}
