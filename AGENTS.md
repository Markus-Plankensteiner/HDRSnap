# HDRSnap

Screenshot and GIF recorder for Windows 11 with correct colors on HDR screens. Written in Rust, with Direct3D 11 and
Direct2D for capture, selection and drawing, and Slint for the windows.

Start with [README.md](README.md). It has the keys, the command line options, how Print Screen is taken over, and
which source file does what. This file covers what you need on top of that to work on the code.

## Close, build, reopen

Windows locks a program file while it runs, so `cargo build --release` fails while HDRSnap is open from
`target\release`. You may close it for a build without asking. Afterwards, put things back the way they were: reopen
it if it was running, and leave it closed if it was closed.

Commands for Git Bash, run in the project folder:

1. See whether it runs, and from where. If the path is not this project's `target\release`, it does not block the
   build. Leave it alone and skip steps 2 and 4.

   ```bash
   powershell -NoProfile -Command "(Get-Process hdrsnap -ErrorAction SilentlyContinue).Path"
   ```

2. Close it. Exit code 0 means closed, 2 means it was not running, 1 means it is still open.

   ```bash
   target/release/hdrsnap.exe --quit; echo $?
   ```

   After a 1, HDRSnap is usually asking about a recording or unsaved edits. Stop there and tell the user. Do not use
   `taskkill` or `Stop-Process` instead: without `/F`, `taskkill` reports success but HDRSnap keeps running, and a
   forced stop loses unsaved work.

3. Build.

   ```bash
   cargo build --release
   ```

4. If step 1 found it running, reopen it, even if the build failed. Go through Explorer:

   ```bash
   explorer.exe "$(cygpath -w "$PWD/target/release/hdrsnap.exe")"
   ```

   Explorer always returns 1 here, and HDRSnap opens no window, only its icon next to the clock. Run step 1 again
   after two seconds to see that it is back.

   Never start the user's copy directly from an agent's shell. The Claude desktop app gives programs started that way a
   private copy of AppData and of the user's registry, so settings changed in that copy are lost at the next normal
   start.

`cargo check`, `cargo test` and the examples build into `target\debug`. They work while HDRSnap is open.

## Checks

| Command | When | Notes |
| --- | --- | --- |
| `cargo test --lib` | After every change | About a second once built |
| `cargo run --example ui_snapshots -- examples/sample.png target/checks/ui` | After changes to the editor or any window | Works off screen and does not disturb the user. Look at the pictures too, not only at the `ok` lines |
| `cargo run --example overlay_snapshot -- target/checks/overlay` | After changes to the selection | Draws it into picture files, nothing appears on screen |
| `cargo run --example clipboard_check` | After changes to copying | Uses a clipboard of its own |
| `cargo run --example text_check` | After changes to text recognition | Needs English among the Windows languages. With a picture as argument it prints the text in it |
| `cargo run --example hdr_roundtrip` | After changes to capture or colors | Shows two small windows for a moment. Needs an HDR screen for the highlights |
| `cargo run --example record_bench` | After changes to recording | Speed for a full screen |
| `target/debug/examples/app_e2e.exe target/release/hdrsnap.exe target/checks/e2e 5000 120` | Before a release, or after changes to keys, preview or quitting | Real key presses and mouse input. Build it first with `cargo build --example app_e2e` |

`app_e2e` waits until the computer was idle for 5 seconds, for at most 120 seconds, and stops when somebody uses the
mouse or keyboard. `SKIPPED` or `STOPPED` means the check did not happen, so say so. It needs HDRSnap closed, which
makes the time between steps 3 and 4 above the right moment.

Rules for new tests:

- Stay away from the user's clipboard, settings and pictures. `HDRSNAP_DATA` moves the settings to another folder.
- Take over Print Screen only after the idle wait. A test that waits with the key taken swallows the user's screenshots.
- Two `ui_snapshots` at the same time each need a `TMP` folder of their own.

## How it runs

- **Main thread:** Slint and everything in `app.rs` and `editor.rs`. Other threads reach it through `on_ui` in `app.rs`.
- **Thread "shell":** tray icon, commands, and the selection, which is plain Win32 and Direct2D. It blocks while the
  selection is open.
- **Thread "keys":** only the keyboard hook. Windows silently drops hooks that answer slowly, so nothing else belongs
  there.
- **Recording, saving, reading text and GIF export** each use threads of their own. `JOBS` in `app.rs` counts unfinished
  saves so that quitting can ask first.
- **Editing:** `annotate.rs` holds the document, tools and undo without any window code, so put logic there and test it
  there. `editor.rs` connects it to the window, `render.rs` draws it for the screen and for the exported file.

## Easy to break

- **Colors of normal content are exact, bit for bit.** Only pictures with something brighter than normal white are
  compressed. The tests in `tonemap.rs` and `hdr_roundtrip` guard this.
- **Print Screen needs the keyboard hook.** `RegisterHotKey` reports success, yet Snipping Tool still opens. It is only
  the fallback for when a program with administrator rights is in front.
- **The Snipping Tool setting belongs to the user.** Change it only through the switch in the settings, which keeps a
  backup of the old value, and make sure `--uninstall` still restores it.
- **Redacted areas must be gone in every output:** saved, copied and pinned, for pictures and GIFs.
- **Edits never overwrite the original file.** New names come from `free_name`, which also counts files that are still
  being written.
- **Graphics devices have to be released before the program ends.** The driver crashes otherwise. See the end of
  `app::run` and `render::release`.
- **`hdrsnap.exe` has to run without the Visual C++ runtime installed.** `.cargo/config.toml` builds it in. A
  `RUSTFLAGS` environment variable replaces that setting without a warning, so leave it unset for a build.
- **The "Made with Slint" badge in the settings has to stay.** The Slint license asks for it. Check the license of every
  new library as well, the project is MIT.
- **Slint updates later than you expect.** `changed` callbacks and redraws run after the current event. Focus a field
  that just became visible from a zero-length timer, and take test pictures in a later step than the input.

## Scope

Set aside for now, so ask before building any of it: MP4, saving the original HDR data, scrolling
capture, showing clicks and keys in recordings, spotlight and background styling. Win + Shift + S stays with Snipping
Tool on purpose.

Not tested yet: several screens, rotated screens, screens with different scaling, screens without HDR, HDR games, and
an administrator window in front.

## Git

- The repository is public. Keep personal paths, names, email addresses and real screenshots out of it.
- Commit and push only when the user asks. Look at `git config user.email` first: commits use the owner's GitHub
  no-reply address.
- Update README.md in the same commit when keys, options or behavior change, and this file when something here stops
  being true.
