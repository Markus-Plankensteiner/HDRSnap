#![windows_subsystem = "windows"]

use hdrsnap::{app, capture, settings, shell, winutil};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    capture::init_process();
    if has("--uninstall") {
        match settings::uninstall() {
            Ok(()) => winutil::message_box("HDRSnap", "Windows' own Print Screen setting is back and HDRSnap no longer starts with Windows. You can delete the program now."),
            Err(e) => winutil::message_box("HDRSnap", &format!("Not everything could be undone: {e:#}")),
        }
        return;
    }
    if has("--quit") {
        std::process::exit(shell::quit_other());
    }
    // There is no console, so leave a trace that a bug report can include.
    std::panic::set_hook(Box::new(|info| {
        let text = format!("{} HDRSnap {}: {info}\r\n", winutil::timestamp(), env!("CARGO_PKG_VERSION"));
        let file = settings::data_dir().join("errors.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
            use std::io::Write;
            let _ = f.write_all(text.as_bytes());
        }
        if std::thread::current().name() == Some("main") {
            winutil::message_box("HDRSnap", &format!("HDRSnap has to close because of an internal error. Details are in {}", file.display()));
        }
    }));
    // Held until the program ends.
    let Some(_guard) = shell::single_instance() else {
        if !has("--background") {
            // Without a request, show the settings: a double click should visibly do something.
            shell::wake_other(!has("--capture"));
        }
        return;
    };
    if let Err(e) = app::run(has("--background"), has("--settings")) {
        winutil::message_box("HDRSnap", &format!("HDRSnap could not start: {e:#}"));
    }
}
