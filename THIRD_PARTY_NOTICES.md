# Third-Party Notices

`medal` itself is licensed under the [MIT License](LICENSE).

## Linux Sandbox Helper (`medal-bwrap`)

For Linux environments where installing `bubblewrap` via a system package manager (`apt`, `dnf`, `pacman`, etc.) is unavailable or inconvenient, `medal` distributes an optional, standalone static helper binary (`medal-bwrap-<tag>-x86_64-unknown-linux-musl`) via GitHub Releases and installs it alongside `medal` (or on demand via `medal sandbox install` / `install.sh --sandbox-only`).

- **Component**: Bubblewrap (`bwrap`)
- **Version**: `0.11.0`
- **Upstream Repository**: <https://github.com/containers/bubblewrap>
- **License**: GNU Library General Public License v2.0 or later (`LGPL-2.0-or-later`)
- **Pinned Source Archive**: `bubblewrap-0.11.0.tar.xz`
- **Pinned Source SHA-256**: `988fd6b232dafa04b8b8198723efeaccdb3c6aa9c1c7936219d5791a8b7a8646`
- **Build Script**: [`scripts/build-bwrap.sh`](scripts/build-bwrap.sh) (reproducible static musl build inside Alpine 3.21)

### Separation & LGPL Compliance

- `medal` is **not** statically or dynamically linked against Bubblewrap or `libcap`. `medal` invokes `bwrap` / `medal-bwrap` strictly as an external OS subprocess (`tokio::process::Command`).
- Every GitHub Release that distributes `medal-bwrap-<tag>-x86_64-unknown-linux-musl` also attaches the exact corresponding upstream source archive (`bubblewrap-0.11.0.tar.xz`) verified against the pinned SHA-256 above.

## macOS Sandbox

On macOS, `medal` uses the operating system's built-in Seatbelt binary (`/usr/bin/sandbox-exec`). No third-party binary download or redistribution is required on macOS.
