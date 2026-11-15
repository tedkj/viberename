# VibeRename

Renames many files at once for Windows, with a live preview before and an undo after, safe even
through a crash.

Pick a folder (or drop files on the window), stack a few steps, watch the new names appear as you
type, press Rename. The steps: replace (with regular expressions if you like), insert, remove,
change case, number, add a date (including the date a photo was taken), clean up, set the
extension, or build the whole name from a template. Names Windows refuses and names that would
clash are marked in the preview, and nothing is renamed until the preview is clean. Every rename
can be undone, and one cut short by a crash is finished or rolled back the next
time the app starts.

It is written in Rust with a native Slint interface, with no browser engine inside.

## What it touches on your PC

- **Admin rights:** not needed.
- **Keeps:** settings in `%APPDATA%\com.tedkj.viberename` and an undo journal of the last 20
  renames in `%LOCALAPPDATA%\com.tedkj.viberename`.
- The installer adds a Start menu entry and an entry in Explorer's Send to menu, so selected files
  (or a folder) open straight in VibeRename. Uninstalling removes both.

## What it connects to

Nothing, except getvibeware.com when you press About's "Check this install". Your file names never
leave the PC: no accounts, no tracking.

## Download

Get the installer from [Releases](https://github.com/tedkj/viberename/releases) or from
[getvibeware.com](https://getvibeware.com). It installs for your user only, without admin rights.
The installer and the app are code signed by "Open Source Developer Ted Kenneth Johansen" (the
certificate's name): right-click the file, Properties › Digital Signatures. Compare the
installer's SHA-256 with the one on the release page:

```powershell
Get-FileHash .\VibeRename_0.1.0-preview_x64-setup.exe
```

## Building from source

You need a current stable Rust toolchain on Windows (the MSVC target).

```sh
cargo build --release --locked
```

The app is then at `target\release\viberename.exe` (`viberename.exe <folder or files>` opens with
them). `vendor/` holds Slint's `i-slint-core` with one small repaint fix; `vendor/README.md` says
what changed and why.

### Building the installer

`installer\build.ps1` builds the app and its installer,
`target\release\bundle\VibeRename_<version>_x64-setup.exe`. It needs the official NSIS 3.13:
download `nsis-3.13.zip` from SourceForge (SHA-256
`ba63dffc4410ee89193e1cb5a41989991bd77c61068da17e3156d136b7b0b3d8`) and unpack it to
`_tools\nsis-3.13` in the folder that holds this repository (`..\_tools\nsis-3.13`). The script
checks that whole folder against a pinned hash before it runs anything from it.
`installer\notices.ps1` writes `THIRD-PARTY-NOTICES.txt` for each build (every crate the app
links, with its licence text), and the installer puts it and `LICENSE` next to the app.

## License

[AGPL-3.0](LICENSE). Use it, change it, share it. If you hand out a changed version, or run one as
a service for other people, you share your changes under the same license. Slint is used under
its GPLv3 option.

Made in Norway by Ted K. Johansen.
