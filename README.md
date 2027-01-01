> **Pre-release.** Plexi is pre-v1; settings and behavior may still change.

<p align="center">
  <img src="assets/icon.svg" width="80" alt="Plexi" />
</p>

<h1 align="center">plexi</h1>

<p align="center">A terminal that keeps your work where you left it.</p>

- **Splits and tabs** in one window, all from the keyboard.
- **Contexts**: a page of terminals per project, listed in the sidebar.
- **It comes back.** Quit, update or restart, and every context, split, tab and folder is there again, with a fresh shell in each.
- **Command palette** (`Cmd+P`) for every command, context and pane.
- **One settings file**, applied the moment you save it. `plexi config list` explains every key.
- **Scriptable.** Anything the window does, `plexi` does from a shell:

```bash
id=$(plexi pane new --down)
plexi pane send "$id" "cargo test" --submit
plexi pane capture "$id"
```

Any program running as you can do the same, including read and type into your panes, as with tmux.

---

## Contact

If you run into any issues, don't hesitate to reach out directly: adhdisntreal@gmail.com

---

## Install

### macOS (Apple Silicon; Intel when published)

Downloads the matching current macOS stable release. Requires `bash`, `curl`,
`tar`, and `shasum`, not Git, Rust, a package manager, or administrator access.

```bash
curl -fsSL https://plexiapp.com/install | bash
```

The installer selects the matching macOS archive. If the selected channel has
no Intel archive, it stops with a clear missing-asset error; from a checkout,
build with Rust, just, uv and Python 3.11 using `scripts/install.sh --from-source alpha`.
It verifies the release archive's SHA-256 checksum before installing it.

### Linux (x86_64, X11)

Downloads the current Linux x64 stable release. Requires `bash`, `curl`, `tar`,
and `sha256sum` (or `shasum`); it installs into user-owned directories.

```bash
curl -fsSL https://plexiapp.com/install | bash
```

It verifies the release archive's SHA-256 checksum before installing it.

Linux support is X11-only; Wayland is not supported. This is not an apt, yay,
AUR, Flatpak, AppImage, `.deb`, or `.rpm` package.

### Windows (x64)

Run this in Windows PowerShell 5.1 or later. It downloads the current Windows
x64 stable release and verifies its SHA-256 checksum; it does not build from
source.

```powershell
irm https://plexiapp.com/install.ps1 | iex
```

The Unix `curl | bash` command is not a Windows installer. Windows has no
equivalent source-install script. The installer records package ownership separately from your profile, adds its
per-user launcher directory to PATH and starts that installation.

### Unsigned builds

Stable, alpha and beta builds are unsigned and not notarized. Follow [Opening an unsigned Plexi
build](docs/unsigned-install.md) before bypassing a macOS Gatekeeper or Windows
SmartScreen warning. Linux users who unpack an archive manually may need
`chmod +x plexi`.

To install a pre-release channel, pass `--channel`:

```bash
curl -fsSL https://plexiapp.com/install | bash -s -- --channel beta
curl -fsSL https://plexiapp.com/install | bash -s -- --channel alpha
```

---

## Build it

Needs Rust (the version in `rust-toolchain.toml` installs itself).

```bash
cargo run -- --profile dev
cargo test
```

`--profile dev` keeps its settings and saved workspace apart from an installed Plexi.
