# Contributing to B.A.L.L.E.R.

Thank you for your interest in contributing to B.A.L.L.E.R. (**B**inary **A**llocation & **L**ibrary **L**aunch **E**nvironment in **R**ust), a cross-platform package manager for Linux and Windows.

This guide covers everything you need to submit a contribution: environment setup, branch and commit conventions, testing expectations, and the review process.

**Quick links**

| Resource | Location |
|---|---|
| Technical setup reference | [`docs/contributing.md`](docs/contributing.md) |
| Architecture overview | [`docs/architecture.md`](docs/architecture.md) |
| Command reference | [`docs/commands.md`](docs/commands.md) |
| Pull request template | [`.github/pull_request_template.md`](.github/pull_request_template.md) |
| License | [`LICENSE`](LICENSE) |
| Security contact | Discord: **HMythical** |

---

## Table of Contents

1. [Getting Started](#1-getting-started)
2. [Branch Strategy](#2-branch-strategy)
3. [Filing Issues: Bug Reports & Feature Requests](#3-filing-issues-bug-reports-feature-requests)
4. [Code Contributions](#4-code-contributions)
5. [Commit Style](#5-commit-style)
6. [Documentation](#6-documentation)
7. [Security Issues](#7-security-issues)
8. [Pull Request Process](#8-pull-request-process)
9. [Code of Conduct](#9-code-of-conduct)
10. [License](#10-license)
11. [Getting Help](#11-getting-help)

---

## 1. Getting Started

### Prerequisites

| Requirement | Notes |
|---|---|
| Rust (stable toolchain) | 2021 edition, installed via [rustup](https://rustup.rs) |
| Git | Any recent version |
| Linux tooling | A C toolchain and `pkg-config` for bundled dependencies |
| Windows tooling | PowerShell 5.1 or later and the MSVC build tools |

Verify your toolchain before starting:

```bash
rustc --version
cargo --version
```

### Fork and Clone

1. Fork `HMythical/baller` under your own GitHub account.
2. Clone your fork locally:

   ```bash
   git clone https://github.com/<your-username>/baller.git
   cd baller
   ```

3. Add the upstream remote so you can stay in sync:

   ```bash
   git remote add upstream https://github.com/HMythical/baller.git
   git fetch upstream
   ```

4. Confirm your commit identity is set correctly so your work is attributed to you:

   ```bash
   git config user.name "Your Name"
   git config user.email "you@example.com"
   ```

5. Create a branch off `rootdev` for your work (see [Branch Strategy](#2-branch-strategy)).

### Development Setup

**Linux**

```bash
./build/linux/build.sh dev      # Debug build
./build/linux/build.sh release  # Release build (stripped copy in build/linux/dist/)
./build/linux/build.sh test     # Tests + clippy + fmt check
./build/linux/build.sh clean    # Clean artifacts
./build/linux/build.sh install  # Install to /usr/local/bin and ~/.local/bin
```

**Windows (PowerShell)**

```powershell
.\build\winbuild\build.ps1 -Command dev      # Debug build
.\build\winbuild\build.ps1 -Command release  # Release build
.\build\winbuild\build.ps1 -Command test     # Run tests
.\build\winbuild\build.ps1 -Command clean    # Clean artifacts
.\build\winbuild\build.ps1 -Command install  # Install per-machine and per-user
```

**Where `install` puts the binary.** Both platforms install to a per-machine
directory *and* a per-user one — `/usr/local/bin` and `~/.local/bin` on Linux,
`%ProgramFiles%\baller\bin` and `%LOCALAPPDATA%\baller\bin` on Windows. Only the
per-machine directory needs elevation, so a plain `./build.sh install` writes the
per-user copy, reports which directory it could not write, and still leaves a
working `baller` on `PATH`; re-run under `sudo` (or from an elevated PowerShell)
to get both. If neither can be written the command fails rather than claiming
success; a directory is reported as needing elevated privileges only when it
(or its deepest existing parent) is in fact not writable, and any other failure
prints the tool's own error. `BALLER_INSTALL_DIR` overrides the pair and
installs to that one location instead; `BALLER_SYSTEM_INSTALL_DIR` and
`BALLER_USER_INSTALL_DIR` override one side each. `uninstall` removes from
every directory it would have installed to. `install` copies a stripped binary
(the symbol table removed, as in `release` and `dist`) with `install -m 0755`,
which replaces a running `baller` or a symlink at the destination instead of
writing through it; a directory there is left alone with an error. A user
directory that is the system directory under another name (a symlink) is
installed once.

**`sudo` and `doas` on Linux.** Run as root on behalf of another user —
`sudo ./build/linux/install.sh`, `sudo -E …`, or `doas …` — the per-user copy
goes into the home of the user who ran `sudo` (`SUDO_USER`, else `DOAS_USER`;
the home is read from the passwd database). That copy is written with the
user's own credentials (`setpriv`, else `runuser`, else `su`), so every
directory created for it and the binary are theirs and their next plain install
can still replace it — and root never writes inside their home itself, where
the user could redirect it with a symlink. `uninstall` removes that copy as the
user too. An override directory inside that user's home — as written, or once
symlinks and a relative path are resolved — is handled the same way; one
anywhere else, and the system directory, stay root's. If the user cannot be
looked up, the per-user copy is skipped with a warning and the system
directory is still installed. A root shell opened through `sudo` (`sudo -i`,
`sudo -s`, `sudo su`) keeps `SUDO_USER` and therefore also installs for the invoking user;
only a real root login, `su -` or `sudo su -` installs for root itself
(`/root/.local/bin`). `sudo -u bob` installs as bob, into bob's home. Under
`sudo` or `doas`, `install` never builds: with no release binary it stops with
`Error: no release binary at <path>` and asks you to run
`./build/linux/build.sh release` without `sudo` first, since a build as root
would leave root-owned files in `target/`. Every install prints the binary it
installs and when it was built.

The scripts that run as root are the ones in your checkout, so running them
with `sudo` trusts that checkout as much as root. Writing the per-user copy as
the user is a safeguard against mistakes, such as a symlink left in your home,
not a privilege boundary. On Fedora and other minimal systems, the user switch
needs util-linux (`setpriv`, `runuser` or `su`); without it the install stops
with an error that says so.

`sudo` resets the environment, so settings made before it never reach the
script: write `sudo CARGO_TARGET_DIR=<dir> ./build/linux/install.sh` (the
same for `BALLER_*`), not `CARGO_TARGET_DIR=<dir> sudo …`; with `doas`, use
`doas env CARGO_TARGET_DIR=<dir> ./build/linux/install.sh`. Two leftovers from
earlier versions of the scripts need a one-time repair. An earlier
`sudo install` put a copy in root's own `/root/.local/bin`; `sudo uninstall`
points it out but does not delete it — remove it once with
`sudo rm /root/.local/bin/baller`. An earlier `sudo -E install` left
`~/.local`, `~/.local/bin` and the binary owned by root, so a plain install
fails to replace it, a `sudo` install reports that directory as `Failed` and
a `sudo` uninstall says it could not remove the copy (both run as you there);
take them back with
`sudo chown -R "$USER:" ~/.local`.

On Windows the scripts are unchanged: an install from a PowerShell elevated
with *another* account's credentials (over-the-shoulder UAC) runs as that
account, so the per-user copy goes into its `%LOCALAPPDATA%`, not yours.

**Where the scripts run cargo.** Both scripts run every cargo command from the
repository root, so they behave the same whatever directory you call them from,
and stop with a non-zero exit as soon as cargo fails. On Linux, `release`,
`dist`, `install` and `clean` all honour `CARGO_TARGET_DIR`; a relative value
is taken from the repository root, where cargo runs. `clean` checks the target
directory first: a build run as root (`sudo`, or a container with the repo
mounted) leaves directories you cannot delete, and rather than failing halfway
with `Permission denied (os error 13)`, `clean` deletes nothing and prints the
`sudo chown` that gives them back.

**Testing the build scripts.** Changes to `build/linux/*.sh` are covered by a
plain-bash test that needs no root and touches neither your `target/` nor a
real install directory (CI runs it, plus a real `sudo` install):

```bash
bash build/linux/tests/test_build_scripts.sh
```

It runs stub programs from a scratch directory under `TMPDIR`; if `/tmp` is
mounted `noexec` it says so and stops — point `TMPDIR` at a directory that
allows execution.

**Docker builds.** `build/linux/docker/` has one Dockerfile per distribution —
`Dockerfile.ubuntu` (24.04), `Dockerfile.fedora` (45) and `Dockerfile.alpine`
(3.25) — each building the release binary with the stable toolchain from
`Cargo.toml`, `Cargo.lock` and `src/` (`cargo build --release --locked`). Run
from the repository root, a plain `docker build` gives a runnable image with
`baller` in `/usr/local/bin` and the CA certificates it needs, and
`--target artifact --output` exports only the stripped binary instead (this
needs BuildKit, Docker's default builder since 23.0):

```bash
docker build -f build/linux/docker/Dockerfile.ubuntu -t baller:ubuntu .
docker run --rm baller:ubuntu baller --version

docker build -f build/linux/docker/Dockerfile.alpine --target artifact \
    --output type=local,dest=build/linux/dist .
```

The Alpine binary is static (musl, static-pie) and runs on any x86_64 Linux; the
Ubuntu and Fedora ones link that distribution's glibc. `.dockerignore` keeps
`target/`, both `dist/` directories, `.claude/`, `plans/`, `PLAN.md` and
secret-looking files (`.env`, `.env.*`, `*.key`, `*.pem`, `credentials`, at any
depth) out of every build context, the Windows cross-build's `COPY . .`
included. CI (`.github/workflows/docker-linux.yml`) builds all three, and runs
both the exported binary and the image, on changes to `src/`, the Cargo files,
the Dockerfiles or `.dockerignore`, and on demand.

You can also use `cargo` directly. See [`docs/contributing.md`](docs/contributing.md) for the full project layout, configuration file format, and dependency list.

---

## 2. Branch Strategy

### Branch Naming Conventions

Branch names use a type prefix followed by a short, hyphenated description.

| Prefix | Use for | Example |
|---|---|---|
| `feature/` | New functionality | `feature/parallel-downloads` |
| `fix/` | Bug fixes | `fix/manifest-path-resolution` |
| `docs/` | Documentation changes | `docs/registry-configuration` |
| `refactor/` | Restructuring without behaviour change | `refactor/dep-solver-traits` |
| `test/` | Test additions or changes | `test/downloader-edge-cases` |
| `chore/` | Build, CI, and maintenance work | `chore/bump-clap-version` |

> **Note:** Keep descriptions lowercase and hyphen-separated. Avoid branch names that only reference an issue number.

### Workflow

| Branch | Purpose |
|---|---|
| `rootdev` | Main development branch. All contributions target this branch. |
| `deploy` | Release branch. Maintained by the project maintainer. |

The flow is:

```
your-fork/feature/<description>  ->  HMythical/baller:rootdev  ->  deploy (releases)
```

Contributors open pull requests against `rootdev`. Only the maintainer promotes `rootdev` to `deploy` for a release.

Keep your branch current before opening a pull request:

```bash
git fetch upstream
git rebase upstream/rootdev
```

### Pull Request Requirements

- CI must pass on both Linux and Windows.
- The description must explain what changed and why.
- New functionality must include test coverage.
- Changes should stay within a single platform where practical (see [Platform-Specific Rules](#platform-specific-rules)).

---

## 3. Filing Issues: Bug Reports & Feature Requests

Baller ships two checked-in issue templates, written in the high-detail
style of issue #89. Pick the template that matches what you are reporting,
invoke it with the GitHub CLI, and follow the grounding rules below.

| You want to… | Template | CLI invocation |
|---|---|---|
| Report a bug (crash, wrong exit code, corrupted DB, bad install) | `.github/ISSUE_TEMPLATE/bug.md` | `gh issue create --template bug` |
| Request a feature (new source, command, or enhancement) | `.github/ISSUE_TEMPLATE/baller-feature.md` | `gh issue create --template baller-feature` |

From the web, use the "New issue" chooser and select the matching template.
Both templates use the same seven-section anchor format as [issue #89](https://github.com/HMythical/baller/issues/89): **Summary** / **Justification**
(for features) or **Why this happens** (for bugs) / **Reproduction** /
**Expected behavior** / **Suggested direction** / **Additional context** /
**Environment**.

### Before You File

- Search open issues first; duplicates are closed. Reference a related issue
  by number in your body (e.g. *"related to #89"*).
- Use the template that matches what you are filing — do not put a feature
  request in the bug template or vice versa.
- Report security vulnerabilities privately rather than as a public issue —
  see [Security Issues](#7-security-issues).

### Grounding Rules (apply to every issue)

- **Verified references only.** Every `src/path:line` must be checked against
  the current working tree before filing. Read the file, correct stale or
  off-by-N line numbers, and never copy a reference from memory, an older
  issue, or a closed PR.
- **No fabricated output.** Never invent terminal output, exit codes, error
  strings, or timestamps in a Reproduction section. Prefer naming an existing
  unit test (`filename.rs:line`) or a precise, verifiable static walkthrough;
  otherwise state clearly what a would-be test would assert.
- **Sandboxed reproductions.** Keep reproductions offline and local
  (`HOME=$(mktemp -d)`-style). Avoid live downloads, `sudo`, or installing
  packages into the system. If a reproduction genuinely requires network or
  elevated access, say so explicitly and provide the offline or static
  alternative.
- **One issue per report.** A single issue should track a single bug or a
  single feature request so it can be labelled, triaged, and closed
  independently.

---

## 4. Code Contributions

### Language Requirements

| Language | Scope |
|---|---|
| Rust | Primary implementation language for all application code |
| PowerShell | Windows build, install, and packaging scripts |
| Bash | Linux build, install, and packaging scripts |
| Python | CI helper and validation scripts under `scripts/` |

New languages and runtimes are not accepted without prior discussion in a GitHub issue. Every dependency added to the project increases the surface area a package manager must be trusted with, so additions need justification.

### Code Style and Conventions

Formatting is enforced by `rustfmt` and linting by `clippy`. Run both before committing:

```bash
cargo fmt
cargo clippy -- -D warnings
```

Naming and structural conventions:

- Non-OS structs use PascalCase with context included: `BallerConfig`, not `Config`.
- Variables use snake_case with explicit types where inference is not obvious.
- OS-specific structs are prefixed with the OS: `LinuxPackageInfo`, `WindowsPackageInfo`.
- OS-specific variables are prefixed with `os_`.
- Configuration structs are suffixed with `Config`; builders with `Builder`; data transfer objects with `DTO`.
- Booleans are prefixed with `is_`, `has_`, `can_`, or `should_`.
- Collections and tuples use plural names.
- Errors are propagated with the `?` operator up to `main()`. Avoid `unwrap()` and `expect()` outside tests.
- Names must be unambiguous and must not collide with names from external crates.

The full convention list, including the project structure and config file format, is in [`docs/contributing.md`](docs/contributing.md).

### Testing Requirements

Every behavioural change needs a test that would fail without it.

```bash
cargo test                  # Run all tests
cargo test -- --nocapture   # Run with output
cargo test test_name        # Run a specific test
```

- Cover the normal path and the edge cases, including malformed input and failure modes.
- Tests must not depend on network access, a specific machine, or a pre-existing package database.
- Record what you tested, what you expected, and what you observed in the pull request description.

> **Warning:** B.A.L.L.E.R. installs and removes software on a user's machine. Code paths that write to the filesystem, elevate privileges, execute hooks, or verify checksums receive additional scrutiny. Do not submit changes to these paths without tests.

### Platform-Specific Rules

- All OS-specific code lives behind `#[cfg(target_os = "...")]` guards, with implementations under `src/platform/`.
- Shared behaviour is defined by the `PlatformManager` trait in `src/platform/common.rs`. Add to the trait rather than branching on the OS at call sites.
- Prefer keeping a single pull request to a single platform. A change that touches both Linux and Windows is harder to review and harder to test, and may be sent back to be split.
- Cross-platform changes to shared modules (OS detection, dependency resolution, the CLI layer) are expected to touch both and are exempt from the rule above.

---

## 5. Commit Style

### Format

```
(<type>) <description>

<body>

<footer>
```

### Types

| Type | Use for |
|---|---|
| `feat` | New feature |
| `fix` | Bug fix |
| `docs` | Documentation only |
| `style` | Formatting, no behaviour change |
| `refactor` | Restructuring without behaviour change |
| `test` | Tests |
| `chore` | Build, CI, and maintenance |

### Rules

- Use the imperative mood: "Add resolver", not "Added resolver".
- Keep the subject line under 72 characters.
- Leave a blank line between the subject, body, and footer.
- Explain *what* changed and *why* in the body. The diff already shows *how*.
- Reference related issues in the footer with `Closes #<n>` or `Refs #<n>`.
- Note test coverage and any limitations or trade-offs.

### Examples

A feature commit:

```
(feat) Add topological dependency resolver

Replace the naive recursive walk in dep_solver.rs with a topological
sort that detects cycles before installation begins. The previous
implementation could recurse indefinitely on a circular dependency
graph and left the package database in a partially written state.

Tested with a three-package cycle, a diamond dependency, and a
1,000-node synthetic graph. Cycle detection reports the full path
rather than only the repeated node.

Closes #42
```

A fix commit:

```
(fix) Reject archive entries that escape the extraction root

Archive extraction did not validate entry paths, so an archive
containing "../" components could write outside the cache directory.
Entries are now canonicalised and rejected if they resolve outside
the target root.

Refs #58
```

### Common Mistakes

| Avoid | Use instead |
|---|---|
| `fixed stuff` | `(fix) Correct cache path on Windows` |
| `(feat): Add resolver` | `(feat) Add resolver` |
| `Update main.rs` | A subject describing the behaviour that changed |
| A subject line with no body | A body explaining the motivation and testing |
| Bundling unrelated changes | One logical change per commit |

---

## 6. Documentation

### Code Documentation

- Document every public item with `///` doc comments, including what it returns and the conditions under which it errors.
- Use module-level `//!` comments to explain a module's responsibility.
- Add inline comments only where the reasoning is not obvious from the code. Explain why, not what.
- Update existing comments when you change the behaviour they describe. A stale comment is worse than none.
- Add a doc example for public APIs where a caller would benefit from seeing usage.

### Project Documentation

- User-facing changes require an update to the relevant file under `docs/`.
- New commands or flags require an update to [`docs/commands.md`](docs/commands.md).
- Changes to the manifest, registry, or hook systems require updates to their respective documents in `docs/`.
- Update [`README.md`](README.md) only when installation or build instructions change.

### Pull Request Documentation

Your pull request should stand on its own for a reviewer who has not seen the code before:

- A clear description of the change and the problem it solves.
- Test results, including what you ran and on which platform.
- Terminal output, screenshots, or a recording for changes to user-visible behaviour.
- Any breaking changes, called out explicitly.
- Known limitations or follow-up work.

---

## 7. Security Issues

### Reporting Process

> **Warning:** Do not open a public GitHub issue for a security vulnerability. Public disclosure before a fix is available puts users at risk.

Report vulnerabilities privately via Discord to **HMythical**.

Include the following in your report:

| Field | Description |
|---|---|
| Description | What the vulnerability is and which component is affected |
| Steps to reproduce | A minimal, reliable reproduction |
| Impact | What an attacker could achieve, and under what preconditions |
| Affected versions | Commit, tag, or release where you observed the issue |
| Suggested fix | Optional, but appreciated |

Please give the maintainer a reasonable opportunity to release a fix before disclosing the issue publicly.

### What Not to Report Here

| Type | Where it belongs |
|---|---|
| General bugs and crashes | GitHub Issues |
| Feature requests | GitHub Issues |
| Usage questions | GitHub Discussions |
| Build or setup problems | GitHub Discussions |

### Response Timeline

| Stage | Target |
|---|---|
| Initial acknowledgment | Within 48 hours |
| Assessment and severity triage | Within 1 week |
| Fix and release | Depends on severity and complexity |

---

## 8. Pull Request Process

### Before Submitting

Run the full local check suite and confirm every item passes:

```bash
cargo fmt --check
cargo clippy -- -D warnings
cargo test
```

Then confirm the following:

- [ ] Your branch is rebased on the latest `upstream/rootdev`.
- [ ] New functionality has tests, and all tests pass.
- [ ] Documentation is updated for any public API or user-facing change.
- [ ] Commit messages follow the format in [Commit Style](#5-commit-style).
- [ ] The change contains no unrelated edits, commented-out code, or debug output.
- [ ] No secrets, credentials, or absolute local paths are committed.

### Opening the Pull Request

Open the pull request against `rootdev`. The [pull request template](.github/pull_request_template.md) is applied automatically. Fill in every section, including:

- Description
- Type of change
- Platform tested
- Testing performed
- Checklist
- Related issues
- Screenshots or recordings, where applicable

Mark the pull request as a draft if you want early feedback on work that is not finished.

### Review Process

| Stage | Detail |
|---|---|
| CI | Linux and Windows workflows must pass before review begins |
| Approval | At least one maintainer approval is required to merge |
| Changes requested | Push additional commits to the same branch; do not force-push mid-review unless asked |
| Merge | Squash and merge, so `rootdev` keeps a linear history |

If a pull request or commit message is unclear, the maintainer will ask you to explain the change rather than guess at it. The goal is that the next contributor can read the history and understand why the code is the way it is.

### Code Provenance

Do not copy code from other projects into this repository, including from Chocolatey or any other package manager. Contribute code you wrote or that you have an unambiguous right to relicense under Apache 2.0. If a change is derived from another project, say so explicitly in the pull request so the license can be reviewed.

---

## 9. Code of Conduct

This project adopts the [Contributor Covenant Code of Conduct, version 2.1](https://www.contributor-covenant.org/version/2/1/code_of_conduct/).

### Our Pledge

We as members, contributors, and leaders pledge to make participation in our community a harassment-free experience for everyone, regardless of age, body size, visible or invisible disability, ethnicity, sex characteristics, gender identity and expression, level of experience, education, socio-economic status, nationality, personal appearance, race, caste, color, religion, or sexual identity and orientation.

We pledge to act and interact in ways that contribute to an open, welcoming, diverse, inclusive, and healthy community.

### Our Standards

Examples of behavior that contributes to a positive environment:

- Demonstrating empathy and kindness toward other people
- Being respectful of differing opinions, viewpoints, and experiences
- Giving and gracefully accepting constructive feedback
- Accepting responsibility, apologizing to those affected by our mistakes, and learning from the experience
- Focusing on what is best for the overall community, not just for us as individuals

Examples of unacceptable behavior:

- The use of sexualized language or imagery, and sexual attention or advances of any kind
- Trolling, insulting or derogatory comments, and personal or political attacks
- Public or private harassment
- Publishing others' private information, such as a physical or email address, without their explicit permission
- Other conduct which could reasonably be considered inappropriate in a professional setting

### Enforcement Responsibilities

Project maintainers are responsible for clarifying and enforcing these standards of acceptable behavior and will take appropriate and fair corrective action in response to any behavior they deem inappropriate, threatening, offensive, or harmful.

Maintainers have the right and responsibility to remove, edit, or reject comments, commits, code, issues, and other contributions that are not aligned with this Code of Conduct, and will communicate reasons for moderation decisions when appropriate.

### Scope

This Code of Conduct applies within all community spaces, including the GitHub repository, issues, discussions, pull requests, and the project Discord. It also applies when an individual is officially representing the project in public spaces.

### Enforcement

Instances of abusive, harassing, or otherwise unacceptable behavior may be reported to the project maintainer via Discord to **HMythical**. All complaints will be reviewed and investigated promptly and fairly.

Maintainers are obligated to respect the privacy and security of the reporter of any incident. Consequences for violations follow the enforcement guidelines described in the [Contributor Covenant v2.1](https://www.contributor-covenant.org/version/2/1/code_of_conduct/), ranging from a private warning to a permanent ban from the community.

### Attribution

This Code of Conduct is adapted from the [Contributor Covenant](https://www.contributor-covenant.org), version 2.1, available at https://www.contributor-covenant.org/version/2/1/code_of_conduct.html.

---

## 10. License

All contributions to B.A.L.L.E.R. are licensed under the **Apache License 2.0**.

By submitting a pull request, you agree that your contributions will be licensed under the same terms as the project, and you confirm that you have the right to license them that way.

> **Note:** No Contributor License Agreement is required. The CLA that previously applied to this project has been removed. Contributing requires nothing beyond opening a pull request.

For the full terms, see the [LICENSE](LICENSE) file.

---

## 11. Getting Help

| Need | Where to go |
|---|---|
| Report a bug | Open the [bug template](.github/ISSUE_TEMPLATE/bug.md) — see [Filing Issues](#3-filing-issues-bug-reports-feature-requests) |
| Request a feature | Open the [feature template](.github/ISSUE_TEMPLATE/baller-feature.md) — see [Filing Issues](#3-filing-issues-bug-reports-feature-requests) |
| Ask a usage or design question | GitHub Discussions |
| Report a security vulnerability | Discord: **HMythical** |
| Report a Code of Conduct violation | Discord: **HMythical** |
| Read technical documentation | The [`docs/`](docs/) directory |

Before opening an issue, search existing issues to see whether it has already been reported.

---

B.A.L.L.E.R. is early in its life and there is a great deal still to build. Thank you for taking the time to contribute.
