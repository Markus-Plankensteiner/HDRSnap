# HDRSnap

Screenshots and GIF recordings for Windows 11 that look right on HDR screens. Press Print Screen, pick an
area, and the picture is in your clipboard.

Normal (SDR) content on an HDR screen is captured with exactly the colors it has. If the area contains something
brighter than normal white, such as an HDR video, the brightest tones are compressed to fit into a normal picture.
Normal white then becomes slightly darker to leave room for the highlights. The setting "Bright highlights"
decides how much: "Crisp whites" keeps white brightest, "More detail" keeps the most highlight detail.

## Keys

| Key | What it does |
| --- | --- |
| Print Screen | Open the selection |
| Ctrl + Print Screen | Open the selection for a GIF |
| Shift + Print Screen | Capture the last area again |
| Print Screen while recording | Stop the recording |

Alt + Print Screen and Win + Print Screen stay with Windows. So does Win + Shift + S.

**In the selection:** drag for an area, or click a window. Enter captures what is highlighted, F the whole screen, R
the last area. G switches between picture and GIF, T between picture and text, C copies the color under the pointer,
the arrow keys move the pointer by one pixel (with Shift by ten), Esc closes. The zoomed view next to the pointer
can be turned off in the settings, or set to appear only while you hold Ctrl.

**Text:** press T in the selection, or choose "Text" at the top, and pick an area. HDRSnap copies the text in it
instead of a picture. Rows stay rows, and the columns of a table are separated by tabs, so they can be pasted into a
spreadsheet. Two columns of running text are read across, so select them one at a time. Characters that look alike,
such as l and 1 or O and 0, can be mixed up, so check numbers and codes. The recognition is part of Windows and reads
the first of your Windows languages that it supports. You can add languages in the Windows settings under Time &
language. HDRSnap lets it read up to nine cleaned-up versions of the area and takes the text most of them agree on, so
outlined or colored text on a busy background is usually read correctly too.

**In the editor:** V select, A arrow, L line, B box, E ellipse, P pen, H highlighter, T text, N numbered step, U
blur, X pixelate, R solid bar, C crop. Hold Ctrl and drag to move something without changing the tool. Double
click a text to edit it. Text can have a filled background or an outline. Shift keeps shapes even. Ctrl+Z and
Ctrl+Y undo and redo, Ctrl+D duplicates, Ctrl+C copies, Ctrl+S saves, Ctrl+Shift+S saves under a new name, Space
plays a GIF. The mouse wheel zooms, the right or middle button moves the picture. Tools you do not need can be
switched off in the settings. They disappear from the editor, and their keys do nothing.

**On a pinned picture:** drag to move, wheel to resize, Ctrl + wheel for transparency, double click to edit,
right click or Esc to close.

Blur and pixelate are fine for looks. For passwords and other secrets use the solid bar, because blurred text can
sometimes be reconstructed.

## Get the program

This repository contains only the source code. Building it creates the program at `target\release\hdrsnap.exe`.
You need [Rust](https://rustup.rs) and the Visual Studio C++ build tools. In the project folder, run:

```powershell
cargo build --release
```

`hdrsnap.exe` is a single file and needs no installation, on other computers with Windows 11 as well. Copy it
out of `target`, which is only a build folder, to a place where it can stay, then start it. If you want it to
start with Windows, turn that on in the settings afterwards, because Windows remembers where the file was. The
icon sits next to the clock.

## Options and removal

| Option | What it does |
| --- | --- |
| `--background` | Start without a window |
| `--capture` | Open the selection in the copy that is already running |
| `--settings` | Open the settings |
| `--quit` | Quit the copy that is running, after asking about unsaved work. Exit code 0: closed, 1: still running, 2: was not running |
| `--uninstall` | Put back the Windows Print Screen setting and remove the automatic start |

To remove HDRSnap, quit it, run `hdrsnap.exe --uninstall`, then delete the file. Settings are in
`%LOCALAPPDATA%\HDRSnap`, pictures in `Pictures\HDRSnap` unless you chose another folder.

HDRSnap makes no network connections.

## How Print Screen is taken over

Windows 11 opens Snipping Tool even when another program has registered Print Screen as its hotkey. HDRSnap
therefore uses a keyboard hook that reacts to Print Screen, and to Esc while the selection is open. All other keys
pass through untouched and are not stored. Windows does not run such hooks while a program with administrator
rights is in front, so there Snipping Tool may still open. The setting "Turn off Snipping Tool's Print Screen
shortcut" prevents that.

## Tests

`cargo test` runs the unit tests. The programs in `examples/` check the parts that need a real screen:

| Example | What it checks |
| --- | --- |
| `hdr_roundtrip` | Colors on the real screen against known values |
| `overlay_snapshot`, `ui_snapshots` | Pictures of every window, and the editor driven by simulated input |
| `clipboard_check` | Clipboard contents, on a private clipboard |
| `text_check` | Text recognition on the sample picture and on busy backgrounds. Needs English among the Windows languages |
| `printscreen_e2e`, `app_e2e` | Real key presses and mouse input. They wait until the computer is idle |
| `record_bench` | Recording and GIF speed for a full screen |

## Source overview

| File | Content |
| --- | --- |
| `capture.rs`, `tonemap.rs` | Screen capture and conversion from HDR |
| `shell.rs`, `overlay.rs` | Keys, tray icon and the selection |
| `recorder.rs`, `frames.rs`, `gifio.rs`, `export.rs` | Recording, storage and GIF files |
| `ocr.rs` | Text recognition |
| `annotate.rs`, `render.rs`, `editor.rs` | Editing |
| `app.rs`, `ui/` | Windows, preview, pins, history and settings |

## License

HDRSnap is under the [MIT license](LICENSE): do with it what you like, as long as the license text stays with it.

## Third-party software

The interface uses [Slint](https://slint.dev) under its royalty-free license, which asks for the "Made with Slint"
badge in the settings to stay. All other libraries are listed in `Cargo.toml` and are under permissive licenses.
