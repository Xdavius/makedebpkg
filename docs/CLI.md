# Command-line reference

Run `makedebpkg --help` to display the available modes and options. Running
`makedebpkg` without arguments also displays help.

```text
makedebpkg [OPTIONS] [--] RECIPE...
makedebpkg --validate [--] RECIPE...
makedebpkg --plan [OPTIONS] [--] RECIPE...
makedebpkg --check-chroots [OPTIONS] [--] RECIPE...
makedebpkg --prepare-bases [OPTIONS] [--] RECIPE...
makedebpkg --metadata RECIPE
makedebpkg --shell-metadata RECIPE
makedebpkg --candidate-row RECIPE
makedebpkg --git-sha256 REPOSITORY [COMMIT_OR_REF]
makedebpkg --git-sha512 REPOSITORY [COMMIT_OR_REF]
makedebpkg --recipe-sha256 RECIPE.debscript
makedebpkg --resolve [OPTIONS] RECIPE.debscript
makedebpkg --lock [--resolution FILE] [OPTIONS] RECIPE.debscript
makedebpkg --help
makedebpkg --version
```

The default mode builds the supplied local `.debscript` recipes and recipe
formats supported by installed translators.

| Option                                    | Purpose                                                                           |
| ----------------------------------------- | --------------------------------------------------------------------------------- |
| `--validate`                              | Validate recipes and local files without executing them.                          |
| `--plan`                                  | Show ordered local prerequisites, compatible groups and cache settings.           |
| `--check-chroots`                         | Create, check and remove temporary Debian build environments.                     |
| `--prepare-bases`                         | Create or refresh the reusable Debian bases for the recipe targets.              |
| `--metadata RECIPE`                       | Print the parsed recipe as JSON.                                                  |
| `--shell-metadata RECIPE`                 | Print recipe metadata as shell-escaped assignments.                               |
| `--candidate-row RECIPE`                  | Print one pipe-delimited candidate record for the recipe catalog.                 |
| `--help`, `-h`                            | Display command-line help and the status of the Pacstall component.               |
| `--version`, `-V`                         | Display the engine version.                                                       |
| `--suite SUITE`                           | Select the target Debian suite.                                                   |
| `--arch ARCH`                             | Select an architecture. Repeat for multiple targets.                              |
| `--backports`                             | Enable Backports in the build environments.                                       |
| `--output-dir PATH`                       | Publish below this directory (default `packages`).                                |
| `--print0`                                | Separate published package paths with NUL bytes.                                  |
| `--lintian`                               | Check the built packages and fail on Lintian errors before publication.           |
| `--package NAME`                          | Publish the selected binary and its built runtime dependencies. Repeat as needed. |
| `--optional RECIPE:GROUP`                 | Add a named optional package group to the publication. Repeat as needed. |
| `--config FILE`                           | Read an explicit TOML configuration file.                                         |
| `--cache-dir PATH`                        | Override the persistent cache directory.                                          |
| `--cache-ttl-hours N`                     | Set metadata validity in hours (default 24, 0 always refreshes).                  |
| `--refresh`                               | Refresh metadata even when the cached metadata is fresh.                          |
| `--git-sha256 REPOSITORY [COMMIT_OR_REF]` | Calculate the canonical Git source SHA256 digest (default HEAD).                  |
| `--git-sha512 REPOSITORY [COMMIT_OR_REF]` | Calculate the canonical Git source SHA512 digest (default HEAD).                  |
| `--recipe-sha256 RECIPE.debscript`       | Calculate the fingerprint of a Debscript and its declared local inputs.           |
| `--resolve`                              | Print a TOML resolution for one Debscript without creating a chroot.               |
| `--lock`                                 | Build one Debscript and atomically replace its adjacent lock after success.       |
| `--resolution FILE`                      | Reuse a resolution created by `--resolve` with `--lock`.                            |
| `--locked`                               | Require a valid published lock for each Debscript and build target.                |
| `--no-lock`                              | Resolve sources dynamically and bypass adjacent locks.                            |
| `--`                                      | Treat all subsequent arguments as recipe paths.                                   |

`--validate` and `--plan` perform no downloads and create no chroots.
When a Debscript has an adjacent `.lock` file, `--validate` checks the
schema 1 metadata, verified target entries and local recipe fingerprint.
`--recipe-sha256` hashes the Debscript contents and, for each distinct declared
local path, its contents and the owner execute bit tracked by Git. Its
result is independent of the location of the clone.
`--check-chroots` downloads the Debian packages needed for its temporary
checks, without building recipes or installing their build dependencies.
`--prepare-bases` prints one base root per Debian bootstrap profile. It uses
the recipe targets and Backports settings and prepares the Debian base before
recipe-specific repositories or build dependencies are added. See the [base
cache documentation](ENGINE.md#persistent-debian-bases).
Metadata modes inspect exactly one local recipe and do not execute its phases.
The Git checksum modes operate on a local Git repository.

`--output-dir` and `--print0` apply to builds. `--package` and `--optional` apply to builds and
planning. Other declared outputs are still built and checked. Target,
configuration and cache options apply to builds, planning and chroot checks.
Verified downloads can be reused after a metadata refresh.

## Resolve sources and publish a lock

Use the same suite and architectures for both commands.

```sh
makedebpkg --resolve --suite trixie --arch amd64 example.debscript > example.resolution.toml
makedebpkg --lock --resolution example.resolution.toml --suite trixie --arch amd64 example.debscript
makedebpkg --locked --suite trixie --arch amd64 example.debscript
```

An ordinary build uses `example.lock` if it exists. If it is absent, sources
are resolved dynamically. A stale lock or a target missing from a published
lock produces an error. Specify `--no-lock` for a dynamic build. The engine
selects the suite from `--suite`, the Debscript's `target`, the config file,
then the host in that order. Commands that acquire sources or prepare chroots
resolve Debian aliases such as `stable` to codenames.

The resolution file holds the recipe fingerprint and resolved versions, URLs,
commits or checksums as applicable. A verified lock records successful
`(suite, architecture)` targets. Fields inherit from the root, root package,
suite and suite package in that order. Within each scope an exact architecture
overrides the `all` entry. If a target is partly selected, the engine requires
the other build jobs before recording verification for that target.

For `from = "url"`, the current download is used even with `--locked`. The
version and checksum in a published lock describe the download actually used
by `--lock`. Resolving a named Debian source outside a chroot requires native
APT and the Debian archive keyring. Reading a floating `.deb` version requires
`dpkg-deb`, and an AppImage version requires `unsquashfs` and `prlimit`.
