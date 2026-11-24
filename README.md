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

## From a script or an AI agent

`VibeRename-cli.exe`, installed beside `VibeRename.exe` (by default in
`%LOCALAPPDATA%\Programs\VibeRename`), is VibeRename's command line: a console
program that prints one JSON document and never opens a window, so a script or an agent can run
it and read the answer (`$x = & VibeRename-cli.exe version` in PowerShell captures it). Renaming
takes two steps: `plan` works out the new names and saves them, `apply` carries out exactly that
plan, once, and only if every file is still the one the plan saw.

| Command | What it does |
| --- | --- |
| `plan <folder or files...> --steps <json or @file>` (or `--preset <name>`) | Works out the new names with the app's steps and preview, saves the plan. Changes nothing. Options: `--subfolders`, `--what files\|folders\|both`, `--filter`, `--sort`, `--descending`, `--hidden` |
| `apply <plan id>` | Renames as planned, through the undo journal |
| `undo <id>` | Undoes that batch, as the window's Undo does (the id is always given: `history` lists them) |
| `history` | The batches that can still be undone |
| `presets` | The presets saved in the window, with their steps |
| `help [steps]` | Every command, option and step kind, with examples |
| `version` | The app and contract version |

Every command takes `--out <file>` to write the same document to a file too: in a folder that
exists, never inside VibeRename's own folders, and never over an existing file unless
`--overwrite` is given. Exit code 0: done; 1: not done (the document says
what happened); 2: the command line was wrong.

```
> VibeRename-cli.exe plan "C:\Photos\Trip" --steps "[{\"kind\":\"replace\",\"find\":\"IMG_\",\"with\":\"Trip-\"}]" --filter "*.jpg"
{
  "app": "viberename",
  "version": "0.1.0-preview",
  "contract": 1,
  "command": "plan",
  "ok": true,
  "result": {
    "plan": {
      "id": "001795448007993-36436",
      "file": "C:\\Users\\you\\AppData\\Local\\com.tedkj.viberename\\plans\\001795448007993-36436.json",
      "folder": "C:\\Photos\\Trip",
      "counts": {
        "rename": 2,
        "unchanged": 0,
        "conflict": 0,
        "invalid": 0
      },
      "ready": true,
      "items": [
        {
          "from": "C:\\Photos\\Trip\\IMG_0001.jpg",
          "to": "C:\\Photos\\Trip\\Trip-0001.jpg",
          "status": "rename",
          "note": null
        },
        {
          "from": "C:\\Photos\\Trip\\IMG_0002.jpg",
          "to": "C:\\Photos\\Trip\\Trip-0002.jpg",
          "status": "rename",
          "note": null
        }
      ],
      "unreadable": []
    }
  }
}
> VibeRename-cli.exe apply 001795448007993-36436
```

The output above is from a real run, with the folder's path shortened to `C:\Photos\Trip` and the
user folder to `C:\Users\you`.

The command line never opens a window or a dialog, never asks for admin rights, never goes online
and never changes the window's settings. A batch renamed from the command line can be undone in
the window's History, and the other way round.

## What it touches on your PC

- **Admin rights:** not needed.
- **Keeps:** settings in `%APPDATA%\com.tedkj.viberename` and an undo journal of the last 20
  renames in `%LOCALAPPDATA%\com.tedkj.viberename` (with the command line's plans, for 30 days).
- The installer puts `VibeRename.exe` and `VibeRename-cli.exe` (the command line) in
  `%LOCALAPPDATA%\Programs\VibeRename` by default, and adds a Start menu entry and an entry in Explorer's
  Send to menu, so selected files (or a folder) open straight in VibeRename. Uninstalling removes
  all of it.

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
them), its command line at `target\release\viberename-cli.exe`.
`vendor/` holds Slint's `i-slint-core` with one small repaint fix; `vendor/README.md` says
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
