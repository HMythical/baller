# B.A.L.L.E.R

<p align="center">
  <img src="assets/baller-logo.png" alt="B.A.L.L.E.R. Logo" />
</p>

**B**inary **A**llocation & **L**ibrary **L**aunch **E**nvironment in **R**ust

A cross-platform package manager for Linux & Windows — like Chocolatey, but with aviators.

---

## Installation

### From source

#### Linux

```bash
git clone https://github.com/HMythical/baller.git
cd baller

# Build a release binary (as yourself, not with sudo)
./build/linux/build.sh release

# Install to /usr/local/bin and your ~/.local/bin
sudo ./build/linux/build.sh install

# Uninstall
sudo ./build/linux/build.sh uninstall
```

`install` copies a stripped binary to `/usr/local/bin` and to `~/.local/bin`.
Under `sudo` (or `doas`) the `~/.local/bin` copy goes into the home of the user
who ran `sudo`, owned by that user, and `install` never builds — build first
without `sudo`. Without `sudo`, `install` writes only your `~/.local/bin` copy.
Settings for the scripts go after `sudo`, which drops them otherwise:
`sudo CARGO_TARGET_DIR=<dir> ./build/linux/install.sh`. If an earlier `sudo`
install left `/root/.local/bin/baller` behind, remove it once with
`sudo rm /root/.local/bin/baller`. Details, overrides and repairs are in
[CONTRIBUTING.md](CONTRIBUTING.md#development-setup).

#### Windows (PowerShell)

```powershell
git clone https://github.com/HMythical/baller.git
cd baller

# Build a release binary
.\build\winbuild\build.ps1 -Command release

# Install to %LOCALAPPDATA%\baller\bin
.\build\winbuild\install.ps1

# Uninstall
.\build\winbuild\uninstall.ps1
```

### From a release archive

1. Download the latest `baller-linux-*.tar.gz` or `baller-windows-*.zip` from the [Releases page](https://github.com/HMythical/baller/releases).
2. Extract the archive.
3. Move the `baller` (or `baller.exe`) binary to a directory on your `PATH`.

**Linux example:**

```bash
tar -xzf baller-linux-*.tar.gz
sudo mv baller /usr/local/bin/
```

**Windows example:**

```powershell
Expand-Archive baller-windows-*.zip -DestinationPath .
Move-Item .\baller.exe "$env:LOCALAPPDATA\baller\bin\baller.exe"
```

Verify the installation:

```bash
baller --version
```

---

## About

B.A.L.L.E.R is a general-purpose package manager for casual users and serious developers alike. Whether you want to install a JDK to play Minecraft or need specific library versions for a project, B.A.L.L.E.R's got your back.

The goal is to complement existing package managers (Chocolatey, apt, npm, NuGet, etc.) by providing access to both popular packages and more obscure ones that other managers don't distribute — all through a single, consistent CLI.

### Supported Sources

- **GitHub Releases** — download the release asset built for your OS and architecture (Rust target triples, Go-style `os_arch` names and bare arch tokens are all understood; a release with no build for your platform is an error, not a wrong download)
- **Baller Registry** — custom registry API
- **Chocolatey/NuGet** (Windows only) — install from the Chocolatey community feed (SHA-512 verified)
- **System Package Manager** (Linux only) — wraps apt, dnf, or pacman for native Linux packages
- **Cargo** — installs crates from crates.io through the local cargo toolchain

### Security

Every install is refereed. Before anything is written, **Referee** checks the
whole resolved plan — the package you asked for and every dependency — against
public vulnerability data, and after each archive is extracted it scans the
files for download-and-execute payloads, credential exfiltration, persistence
tricks and unsafe permissions. A high-severity advisory or a flagged artifact
aborts the install with nothing installed and the download discarded; a
medium-severity one prints the advisory and continues.

`baller referee` audits what you already have. `--no-referee` skips the checks
for one command, and `[referee]` in `baller.conf` sets the thresholds. See
[docs/referee.md](docs/referee.md).

---

## Building

### Linux

```bash
./build/linux/build.sh dev      # Debug build
./build/linux/build.sh release  # Release build (stripped copy in build/linux/dist/)
./build/linux/build.sh test     # Run tests + clippy + fmt check
./build/linux/build.sh dist     # Create .tar.gz archive of the stripped binary
./build/linux/build.sh clean    # Clean artifacts
```

`release`, `dist` and `install` read cargo's output from `CARGO_TARGET_DIR` when
it is set (a relative path is taken from the repository root), and everything
they ship is stripped.

Docker images for Ubuntu, Fedora and Alpine (a static musl binary that runs on
any x86_64 Linux) are in `build/linux/docker/`; see "Docker builds" in
[CONTRIBUTING.md](CONTRIBUTING.md#development-setup).

### Windows (PowerShell)

```powershell
.\build\winbuild\build.ps1 -Command dev       # Debug build
.\build\winbuild\build.ps1 -Command release    # Release build
.\build\winbuild\build.ps1 -Command test       # Run tests
.\build\winbuild\build.ps1 -Command dist       # Create distribution packages
.\build\winbuild\build.ps1 -Command clean      # Clean artifacts
```

---

## Benchmarks

```bash
cargo bench
```

Reports timing for database operations, dependency resolution, download/extraction, and full package workflows.

---

## Contributing

We welcome contributions! Please read the [contributing guide](CONTRIBUTING.md) before submitting code. For security issues, contact us via Discord (HMythical).

---

## License

Apache 2.0. B.A.L.L.E.R will always be free and open-source.

---


Sincerely,
  HMythical
