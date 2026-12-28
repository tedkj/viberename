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
| `plan <folder or files...> --steps <json or @file>` (or `--preset <name>`) | Works out the new names with the app's steps and preview, saves the plan. Changes nothing. Options: `--subfolders`, `--what files\|folders\|both`, `--filter`, `--sort`, `--descending`, `--hidden`, `--exclude <path>` (repeats: leaves that item out, as unticking its row does), `--show all\|renames\|problems`, `--limit` |
| `apply <plan id>` | Renames as planned, through the undo journal |
| `undo <id>` | Undoes that batch, as the window's Undo does (the id is always given: `history` lists them) |
| `recover <id> --old-names \| --new-names \| --give-up` | Settles a rename or undo that was cut short (the exe killed, the PC off), so every item ends with its old or its new name; `--give-up` is the window's Give up: finish, and give up on the items on a drive that is gone for good |
| `history [--all] [<id>]` | The batches that can still be undone and the interrupted ones; `--all` every batch kept; with an id, that batch's items |
| `presets` | The presets saved in the window, with their steps |
| `presets save <name> --steps <json or @file>`, `presets delete <name>` | Saves or deletes a preset, as the window's Save preset and Delete preset do (a VibeRename window open now shows the change when it starts again) |
| `start apply <plan id>` | Runs `apply` in the background and answers at once with a run id: for big plans. One at a time. `--out <file.json>` puts the run file there instead of the app's runs folder |
| `status <run id or run file>` | A background apply's state, progress and, at the end, its report (a run file's path for a run started with `--out`) |
| `stop <run id>` | Stops a background apply between two items (its batch then waits as interrupted for `recover`) |
| `runs` | The background applies' run files |
| `help [<command> \| steps]` | Every command and option (or one command), every refusal word, and with `steps` every step kind, with examples |
| `version` | The app and contract version |

Every other command takes `--out <file.json>` to write the same document to a file too: a `.json`
file in a folder that exists, never inside VibeRename's own folders, and never over an existing
file unless `--overwrite` is given. Exit code 0: done; 1: not done, or done in part (`partial`:
the document says exactly what happened); 2: the command line was wrong. Every document says
whether the exe runs with administrator rights (`elevated`); it never asks for them. Long lists
are capped by `--limit`, with the full count beside them.

A rename cut short (an agent's timeout killing `apply`, say) blocks only plans over its own
items: `apply` names it, `history` lists it, and `recover` settles it without the window.

A share works as in the window's folder field: `plan "\\nas\photos"` opens it, and `apply`,
`undo` and `recover` of that plan take `--share \\nas\photos` to say so again (not needed for a
server with a drive letter mapped to it). A plan or journal file never makes a server known by
itself. With a roaming or redirected profile, only what needs the folder kept on the server is
refused (`profile_off_pc`): the presets when the settings are there (`plan`, `apply`, `undo` and
`recover` then do without the window's last folder and say `"settings": "not_read"`, a refusal
too), everything
but the presets when the local data is.

```
> VibeRename-cli.exe plan "C:\Photos\Trip" --steps "[{\"kind\":\"replace\",\"find\":\"IMG_\",\"with\":\"Trip-\"}]" --filter "*.jpg"
{
  "app": "viberename",
  "version": "0.8.0",
  "contract": 2,
  "elevated": false,
  "command": "plan",
  "ok": true,
  "result": {
    "summary": "2 will be renamed, 0 keep their names, 0 clash with another name, 0 have a name Windows refuses or are not renamed here. Ready to apply; nothing was renamed yet.",
    "plan": {
      "id": "001795487602144-35036",
      "file": "C:\\Users\\you\\AppData\\Local\\com.tedkj.viberename\\plans\\001795487602144-35036.json",
      "folder": "C:\\Photos\\Trip",
      "counts": {
        "rename": 2,
        "unchanged": 0,
        "left_out": 0,
        "conflict": 0,
        "invalid": 0
      },
      "ready": true,
      "show": "all",
      "items": [
        {
          "from": "C:\\Photos\\Trip\\IMG_0001.jpg",
          "to": "C:\\Photos\\Trip\\Trip-0001.jpg",
          "status": "rename",
          "flag": null,
          "note": null
        },
        {
          "from": "C:\\Photos\\Trip\\IMG_0002.jpg",
          "to": "C:\\Photos\\Trip\\Trip-0002.jpg",
          "status": "rename",
          "flag": null,
          "note": null
        }
      ],
      "items_total": 2,
      "unreadable": [],
      "unreadable_total": 0,
      "more": false
    }
  }
}
> VibeRename-cli.exe apply 001795487602144-35036
```

The output above is from a real run, with the folder's path shortened to `C:\Photos\Trip` and the
user folder to `C:\Users\you`.

The command line never opens a window or a dialog, never asks for admin rights and never goes
online. Of the window's settings it changes only the presets, when you ask it to with
`presets save` or `presets delete`. A batch renamed from the command line can be undone in the
window's History, and the other way round.

A background run (`start apply`) leaves the terminal's job when the job allows it, so it keeps
running after the terminal closes. `stop <run id>` ends it. With `--out <file> --overwrite`, the
old file is gone once the run starts.

The command line's shared plumbing (`cli_guard`, `cli_core` and `cli_runs`) is the
[`vibeware-cli`](https://github.com/tedkj/vibeware-cli) library, the same for every VibeWare app. Not every app uses every part of it.

## What it touches on your PC

- **Admin rights:** not needed.
- **Keeps:** settings in `%APPDATA%\com.tedkj.viberename` and an undo journal of the last 20
  renames in `%LOCALAPPDATA%\com.tedkj.viberename` (with the command line's plans, for 30 days,
  and its background runs). Run from a USB stick (or with a file named `portable` next to the
  exe) it keeps all of that in `VibeRename-data` beside the exe instead, and a last folder on the
  stick follows the stick to another drive letter. A copy on the drive that holds Windows or your
  AppData folder is never taken for a stick: only a file named `portable` makes it portable.
  VibeRename itself then writes nothing to the PC's
  profile or registry, but Windows still records that a program ran (Prefetch, recent-programs
  lists). Undo stops safely, renaming nothing, when the renamed files are not where it left them
  (on another PC, or on the stick under another letter).
  On a stick that cannot be written, nothing can be renamed, because Undo needs its journal there.
- The installer puts `VibeRename.exe` and `VibeRename-cli.exe` (the command line) in
  `%LOCALAPPDATA%\Programs\VibeRename` by default, and adds a Start menu entry and an entry in Explorer's
  Send to menu, so selected files (or a folder) open straight in VibeRename. Uninstalling removes
  both exes, the uninstaller, the licence files, both shortcuts, the install folder when nothing
  else is left in it, and the Installed apps entry
  (`HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\VibeRename`). It leaves the settings
  and presets in `%APPDATA%\com.tedkj.viberename`, and the undo journal, plans and runs in
  `%LOCALAPPDATA%\com.tedkj.viberename`, so a reinstall finds them. Delete those
  folders yourself to remove everything. A `VibeRename-data` folder beside the exe stays too, and the
  uninstaller says where it is.

## What it connects to

Nothing, except getvibeware.com when you press About's "Check this install". Your file names never
leave the PC: no accounts, no tracking.

"Check this install" fetches only the signed release list. Its check of the files' signatures
stays offline, so it does not ask whether the signing certificate was revoked. It compares each
file with the signed release list instead. An old copy of that list can hide that a newer version
exists. It cannot make a changed file pass.

## Download

Get the installer from [Releases](https://github.com/tedkj/viberename/releases) or from
[getvibeware.com](https://getvibeware.com). It installs for your user only, without admin rights.
The installer, the uninstaller, `VibeRename.exe` and `VibeRename-cli.exe` are code signed by
"Open Source Developer Ted Kenneth Johansen" (the
certificate's name): right-click the file, Properties › Digital Signatures. Compare the
installer's SHA-256 with the one on the release page:

```powershell
Get-FileHash .\VibeRename_0.8.0_x64-setup.exe
```

There is a portable copy too, `VibeRename_<version>_x64-portable.zip`, on the same release page:
the same two signed exes with a file named `portable` beside them, and no installer. Unzip it
anywhere and start `VibeRename.exe`; it keeps what it saves in `VibeRename-data` next to the exe.
It adds no Start menu or Send to entry. Its SHA-256 is in `SHA256SUMS.txt` as well.

Builds are not reproducible yet. The hash and the signature show that your download is the
published file. They do not show that it was built from this source.

## Building from source

You need Rust on Windows (the MSVC target). `rust-toolchain.toml` pins Rust 1.99.1, and rustup
picks it up by itself.

```sh
cargo build --release --locked
```

The app is then at `target\release\viberename.exe` (`viberename.exe <folder or files>` opens with
them), its command line at `target\release\viberename-cli.exe`.

The test suites are kept out of this repository. Comments in the code that name a file under
`tests/` refer to them. Mentions of SPEC or DECISIONS in comments
point to the author's own notes, which are not published.

`cargo audit` reports 0 vulnerabilities, and a handful of "unmaintained" notices for crates that
the UI toolkit (Slint) pulls in. Those have no fixed version upstream yet.
One advisory is set aside in `.cargo/audit.toml`: RUSTSEC-2026-0724 in `zbus`, a crate for
Linux desktops that is not part of the Windows app.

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
