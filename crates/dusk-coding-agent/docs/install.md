# Install

## Install script

These installers require a release with `dusk-*` archives. Until one is published, [build from source](#build-from-source).

Linux and macOS:

```sh
sh ./install.sh
```

Windows (PowerShell):

```powershell
.\install.ps1
```

The script does these steps:

1. It downloads the latest release for your platform.
2. It compares the archive with `SHA256SUMS`.
3. It installs `dusk` in `~/.local/bin`. On Windows, it installs `dusk` in `%LOCALAPPDATA%\Programs\dusk` and adds that folder to your user `Path`.

The scripts do not use sudo and do not send telemetry. `dusk update --self` updates an installation from these scripts.

### Script options

To change the installation, set these environment variables:

| Variable | Effect |
| --- | --- |
| `PI_VERSION` | Install this release, for example `X.Y.Z`, in place of the latest release. |
| `PI_INSTALL_DIR` | Install `dusk` in this directory. |
| `PI_RELEASES_URL` | Download from a mirror of `https://github.com/yannelli/pi-rust/releases`. |

Do not set `PI_INSTALL_DIR` to `~/.cargo/bin`. `dusk update --self` treats a binary there as a cargo installation.

The mirror in `PI_RELEASES_URL` must serve `latest/download/SHA256SUMS` and `download/<tag>/<file>`.

Example:

```sh
PI_VERSION=X.Y.Z sh ./install.sh
```

In PowerShell, set `$env:PI_VERSION = "X.Y.Z"` before running `install.ps1`.

## Homebrew

On macOS and Linux (x86_64 and arm64):

```sh
brew install yannelli/tap/dusk
```

The formula installs the release archive for your platform. To update, run `brew upgrade yannelli/tap/dusk`. `dusk update --self` does not replace a Homebrew installation.

## Manual install

Each [release](https://github.com/yannelli/pi-rust/releases) has one archive for each platform and a `SHA256SUMS` file. Each archive contains a `dusk-vX.Y.Z-<target>/` folder with these files:

- `dusk` or `dusk.exe`
- `README.md` and `CHANGELOG.md`
- The license files

| Platform | Target |
| --- | --- |
| Linux x86_64 | `x86_64-unknown-linux-musl` |
| Linux arm64 | `aarch64-unknown-linux-musl` |
| Linux armv7 (32-bit) | `armv7-unknown-linux-musleabihf` |
| macOS Apple silicon | `aarch64-apple-darwin` |
| macOS Intel | `x86_64-apple-darwin` |
| Windows x86_64 | `x86_64-pc-windows-msvc` |
| Windows arm64 | `aarch64-pc-windows-msvc` |

### Linux and macOS

The Linux binaries are static, so they run on all distributions, including Termux.

```sh
# Pick your target from the table.
target=x86_64-unknown-linux-musl
api=https://api.github.com/repos/yannelli/pi-rust/releases/latest
base=https://github.com/yannelli/pi-rust/releases/download

# Get the tag of the latest release.
tag=$(curl -fsSL "$api" \
  | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p')
file="dusk-$tag-$target.tar.gz"

curl -fsSLO "$base/$tag/$file"
curl -fsSLO "$base/$tag/SHA256SUMS"

# On macOS, use shasum -a 256 -c - in place of sha256sum -c -.
grep " $file$" SHA256SUMS | sha256sum -c -

tar -xzf "$file"

# ~/.local/bin must be on PATH.
mkdir -p ~/.local/bin \
  && install -m 755 "dusk-$tag-$target/dusk" ~/.local/bin/dusk
dusk --version
```

If macOS stops `dusk` after a browser download, run `xattr -d com.apple.quarantine dusk`.

### Windows

```powershell
# For Windows arm64, use aarch64-pc-windows-msvc.
$target = "x86_64-pc-windows-msvc"
$api = "https://api.github.com/repos/yannelli/pi-rust/releases/latest"
$base = "https://github.com/yannelli/pi-rust/releases/download"

# Get the tag of the latest release.
$tag = (Invoke-RestMethod $api).tag_name
Invoke-WebRequest "$base/$tag/dusk-$tag-$target.zip" -OutFile dusk.zip
Expand-Archive dusk.zip -DestinationPath "$env:LOCALAPPDATA\dusk" -Force
$bin = "$env:LOCALAPPDATA\dusk\dusk-$tag-$target"
[Environment]::SetEnvironmentVariable(
  "Path",
  "$([Environment]::GetEnvironmentVariable('Path', 'User'));$bin",
  "User"
)
```

Then open a new terminal. The `Path` change applies only to new terminals.

### GitHub CLI

To download the latest archive with the GitHub CLI, run this command:

```sh
gh release download --repo yannelli/pi-rust --pattern 'dusk-*<target>*'
```

### Verify the build provenance

Each release file has a signed build provenance attestation. To make sure that a file came from the Release workflow of this repository, run this command:

```sh
gh attestation verify dusk-$tag-$target.tar.gz --repo yannelli/pi-rust
```

On Windows, use the `.zip` file name.

## Update

- `dusk update --self` replaces a release installation with the latest release.
- `brew upgrade yannelli/tap/dusk` updates a Homebrew installation.
- `dusk update --models` updates the model catalogs.

## Build from source

You need Rust 1.97 or newer.

```sh
cargo install --locked --path crates/dusk-coding-agent --bin dusk
```

The release archives and this install command use the standard profile. To build the local native
profile with its embedded defaults and subagents, add `--features onx-native`.
