# tapget

`tapget` installs binaries from Homebrew formulas into `~/.local/bin` without Homebrew. It downloads the bottle or release archive, checks its sha256, and installs it so that its executables run from `~/.local/bin`.

## Install

You need a Rust toolchain.

```sh
git clone https://github.com/phyous/tapget.git
cd tapget
cargo build --release
ln -s "$PWD/target/release/tapget" ~/.local/bin/tapget
```

Make sure `~/.local/bin` is on your `PATH`.

## Usage

```sh
tapget <formula | user/tap/formula>...
```

Examples:

```sh
tapget fd gh jq
tapget goreleaser/tap/goreleaser
```

| Argument | Source |
|---|---|
| `name` | homebrew/core, through the `formulae.brew.sh` API |
| `user/tap/name` | `github.com/<user>/homebrew-<tap>`, in `Formula/`, `Casks/`, `HomebrewFormula/`, or the repo root |

## How it works

1. `tapget` finds the artifact for your OS and CPU:
   - For a core formula, it uses the newest bottle that is not newer than your macOS version. On Linux, it uses the `x86_64_linux` or `arm64_linux` bottle. A bottle tagged `all` works on every platform.
   - For a tap formula or cask, it reads the Ruby file. It uses the bottle block if the bottles are on ghcr.io. If not, it uses the `url` and `sha256` in the `on_macos`, `on_linux`, `on_arm`, `on_intel`, or `if Hardware::CPU.arm?` blocks that match your platform.
2. It downloads the artifact and checks the sha256.
3. It installs the artifact. Bottles and release archives install in different ways.

### Release archives

`tapget` unpacks tar.gz and zip archives, and also accepts a single binary. It copies the executables from the `bin/` folders into `~/.local/bin`. If the archive has no `bin/` folder, it copies all executables.

### Bottles

`tapget` installs each bottle as a complete keg in its own prefix, `~/.local/tapget`, in the same layout as Homebrew:

| Path | Contents |
|---|---|
| `~/.local/tapget/Cellar/<formula>/<version>` | The unpacked bottle, with `libexec/`, `lib/`, `share/`, and the other folders |
| `~/.local/tapget/opt/<formula>` | A link to the installed version |
| `~/.local/bin/<executable>` | A link to each file in the `bin/` and `sbin/` folders of the formula |

`tapget` replaces the Homebrew placeholders in each keg with paths in `~/.local/tapget`:

| Placeholder | Replacement |
|---|---|
| `@@HOMEBREW_PREFIX@@`, `@@HOMEBREW_REPOSITORY@@` | `~/.local/tapget` |
| `@@HOMEBREW_CELLAR@@` | `~/.local/tapget/Cellar` |
| `@@HOMEBREW_LIBRARY@@` | `~/.local/tapget/Library` |
| `@@HOMEBREW_PERL@@` | `~/.local/tapget/opt/perl/bin/perl` if the formula depends on `perl`, otherwise `/usr/bin/perl` |
| `@@HOMEBREW_JAVA@@` | `~/.local/tapget/opt/<openjdk>/libexec` if the formula depends on `openjdk` or `openjdk@<version>` |

In text files, for example script shebangs, it replaces the text and keeps the file permissions. In Mach-O files, it changes the library IDs, load paths, and rpaths with `install_name_tool`, and signs the file again with an ad-hoc signature (`codesign -s -`) that keeps the entitlements. If a placeholder stays in a file, for example in a binary file that is not Mach-O, `tapget` shows a warning.

Each bottle tells how it can move to a new prefix, in the `cellar` value of its bottle entry. `tapget` uses this value:

| `cellar` | What `tapget` does |
|---|---|
| `:any_skip_relocation` | Replaces the placeholders in text files. The Mach-O files of these bottles have no placeholders. |
| `:any` | Replaces the placeholders in text files and Mach-O files. |
| A path, for example `/opt/homebrew/Cellar` | Replaces the placeholders as for `:any`, and shows a warning: paths that are compiled into the binaries still point to that prefix. |

`tapget` installs the runtime dependencies of a bottle in the same way, before the bottle. If a dependency is `node` or `python@<version>` and its bottle cannot move (it has a path as its `cellar`), `tapget` uses the interpreter on your `PATH` instead: it links `~/.local/tapget/opt/<formula>/bin/<interpreter>` to it. For example, `tapget wrangler` uses your `node`. If you installed the interpreter with `tapget`, it uses that installation. If the interpreter is not on your `PATH`, `tapget` installs its bottle.

## Limits

- On Linux, `tapget` cannot relocate ELF files. It stops with an error for bottles whose ELF files contain Homebrew placeholders.
- For a bottle with a path as its `cellar`, paths compiled into its binaries still point to that prefix, for example the config folder of openssl. A tool that reads files from those paths can fail to find them.
- `tapget` does not run the `post_install` step of a formula, and does not install the `.bottle/etc` files of a bottle. A formula that sets up files in these steps, for example the certificates of `ca-certificates`, can miss them.
- An interpreter from your `PATH` must work with the formula. For example, wrangler needs Node.js 22.12 or later.
- The tap parser reads lines, not Ruby. It stops with an error for URLs that contain interpolations other than `#{version}`, for example `#{arch}`.
- `perl` has a bottle that cannot move, and `tapget` does not use the `perl` on your `PATH` for it. A formula that depends on `perl` can fail to find its Perl modules.
- `tapget` does not uninstall or upgrade. To upgrade, run the install again. It installs the dependencies again on each run, except a `node` or `python@<version>` that `tapget` installed: to upgrade one of these, install it again by name. To uninstall, delete the links in `~/.local/bin` and the formula folders in `~/.local/tapget/Cellar` and `~/.local/tapget/opt`.

## Development

```sh
cargo test
cargo clippy --all-targets
```
