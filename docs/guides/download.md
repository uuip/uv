# Downloading dependencies into a wheelhouse

`uv download` resolves a project's `uv.lock` for a target platform and writes the selected wheel or
sdist for each dependency into an output directory, **without** creating a project virtual
environment or installing the downloaded artifacts. Use it to pre-populate an offline wheelhouse,
build a container image in multiple layers, or hand off a frozen artifact set to another environment.

## Quickstart

```console
$ uv download -o pkgs
Resolved 25 packages in 142ms
Downloaded 25 artifacts (0 already existed) to pkgs
```

The command reads `pyproject.toml` and `uv.lock` from the current project. Passing `-o/--output-dir`
is the only required flag; everything else defaults to the host environment.

## Cross-platform target

By default, downloads use the selected Python interpreter's native platform and wheel tags.
Use the same target triples as `uv sync` to select a different target:

```console
$ uv download --frozen --python 3.12 \
    --python-platform aarch64-manylinux_2_28 -o aarch64-wheels
```

The convenience flags produce the same selection for the same Python version and implementation:

```console
$ uv download --frozen --python 3.12 \
    --platform linux --machine aarch64 --glibc 2.28 -o aarch64-wheels
```

An explicit `--python-platform` takes precedence over `--platform`, `--machine`, and `--glibc`.
The convenience flags can be supplied individually:

| Flag | Meaning | Default |
| --- | --- | --- |
| `--platform` | Target OS, accepting `linux`, `windows` / `win32`, and `macos` / `darwin` / `osx` | Interpreter OS |
| `--machine` | An architecture understood by uv, including `riscv64`, `s390x`, `ppc64le`, and `loongarch64` | Interpreter architecture |
| `--glibc` | A manylinux baseline as `MAJOR.MINOR` or `MAJOR_MINOR` | Upstream default for the target architecture |
| `--implementation` | A Python implementation used with `--python` to discover an interpreter | Upstream interpreter selection |

A standalone `--glibc` implies Linux. Combining it with an explicit non-Linux `--platform` fails.
The upstream target representation determines the supported combinations and baselines.
For example, Linux defaults to glibc 2.28 for aarch64, 2.36 for loongarch64, and 2.39 for riscv64.
Architecture aliases such as `x64`, `amd64`, and `arm64` remain available.

Python implementation selection is independent of the target platform. Explicitly conflicting
`--python` and `--implementation` requests fail. The resulting wheel tags use the actual
interpreter's implementation and ABI.

The target must satisfy the lockfile's `tool.uv.environments` markers. Otherwise, the command exits
with an error identifying the unsupported target environment.

## Workspace selection

The default selection follows `uv sync`: download the current project's dependency closure.
Use `--package <name>` for specific workspace members, or `--all-packages` for the complete
workspace. A non-project workspace root uses the upstream workspace selection rules.

Standard dependency options include `--extra`, `--all-extras`, `--group`, `--only-group`,
`--no-default-groups`, and `--no-dev`. With `--frozen` and exactly one `--package` selection, uv uses
the member's default groups and Python requirements recorded in a revision 5 or later lockfile.
For other selections with manifests present, uv reads default groups from the project or workspace
manifest, as in `uv sync`. With an older lockfile, run from the member directory or explicitly
select its dependency groups. The available manifests provide group-specific Python requirements
missing from older locks.

When manifests are absent, `--frozen` uses the default groups, Python requirements, and member
paths recorded in a compatible lockfile. With a workspace manifest, uv can read dependency
credentials from the member manifests. When uv uses only the lockfile, supply credentials separately
for any private sources.

Use `--locked` to check that the project and lockfile agree. Ordinary downloads resolve and update
the lockfile when necessary. `--upgrade` and `--upgrade-package` include their upstream cache
refresh behavior.

## Interaction with Python interpreters

`uv download` uses the selected interpreter to compute markers and tags. Lockfile resolution can
also use it in an isolated build environment to prepare package metadata. If you pass
`--python 3.14` and the host does not have 3.14 installed, uv can fetch a managed Python build
automatically, as with `uv sync --python 3.14`. Pass `--no-python-downloads` to require a local
interpreter.

## Output layout

Wheels and sdists land directly under `--output-dir`. For a registry wheel, uv uses the download
URL's basename if it is a valid filename for the selected wheel, or the filename recorded in the
lockfile if the URL has no usable filename. Dependencies sharing one locked archive produce
one artifact. The summary counts artifact files. Re-running against the same directory skips files
that already exist:

```console
$ uv download -o pkgs
Downloaded 25 artifacts (0 already existed) to pkgs
$ uv download -o pkgs
Downloaded 0 artifacts (25 already existed) to pkgs
```

## Skipped dependencies

Dependencies that cannot be materialized into a portable artifact are omitted from the wheelhouse:

- The current project (or the member selected by a single `--package`) and virtual workspace
  members are skipped silently.
- Other local directories, including editable dependencies, are skipped with a warning.
- Local `path` source archives are skipped with a warning.
- `git` sources — skipped with a warning.

The download summary counts materialized artifacts. Resolution counts packages, including skipped
projects and dependencies sharing one archive, so these totals can differ.

Registry and direct-URL wheels and source archives retain their original format and bytes. When
`uv.lock` records a digest, uv verifies it before saving a new artifact. Local `path` wheels are
copied and verified when the lockfile records a hash. Without a recorded hash, uv copies or
hard-links the file from disk.

## Downloading through a proxy index

Configure a [proxy index](../concepts/indexes.md#proxy-indexes) to download locked registry
artifacts through a mirror while retaining the original index and file URLs in `uv.lock`.

For a lockfile that uses PyPI, the following settings configure the proxy's Simple API endpoint,
upstream, and artifact prefix.

```bash
export UV_PROXY_INDEX='mirror=https://proxy.example.com/simple/'
export UV_PROXY_INDEX_MIRROR_PROXY_FOR='https://pypi.org/simple/'
export UV_PROXY_INDEX_MIRROR_ARTIFACT_BASE_URL='https://proxy.example.com/packages/'

uv download --frozen -o pkgs
```

`--frozen` selects the versions and files from the existing lockfile for the requested target.
Changing the proxy leaves the lockfile unchanged. For files missing from the output directory,
uv sends the initial request to the proxy and verifies any hashes recorded in the lockfile.
An unavailable file, an unmapped URL, or a hash mismatch fails the download. uv follows HTTP
redirects returned by the proxy, including redirects to another host.

A named custom index also needs its original artifact prefix. An existing index in
`pyproject.toml` can declare it as follows.

```toml
[[tool.uv.index]]
name = "upstream"
url = "https://packages.example.com/simple/"
artifact-base-url = "https://packages.example.com/packages/"
default = true
```

Use `UV_PROXY_INDEX_MIRROR_PROXY_FOR=upstream` to proxy that index. The original artifact prefix can
also be supplied with
`UV_INDEX_UPSTREAM_ARTIFACT_BASE_URL=https://packages.example.com/packages/`.
PyPI has a built-in original artifact prefix. Files must have the same relative path after the
original and proxy prefixes.

Proxy declarations can also be provided in TOML, using the same configuration as `uv sync`.
Proxy indexes are a preview feature. Set `UV_PREVIEW_FEATURES=proxy-index` to silence the preview
warning. Credentials for the proxy named `mirror` use `UV_INDEX_MIRROR_USERNAME` and
`UV_INDEX_MIRROR_PASSWORD`.

Use `--locked` to check that the project and lockfile agree before downloading. `--default-index`
selects the ordinary resolution index. Its URL follows the upstream lock validation rules,
including trailing-slash differences. To migrate scripts that used `--default-index` as a
download-time mirror override, configure a proxy for the index already recorded in the lockfile.

Without `--locked` or `--frozen`, `uv download` follows the same lock behavior as `uv sync`:
it resolves dependencies when needed and writes the resulting lockfile. Direct URL dependencies
use their recorded URLs.

## See also

- [`uv sync`](../concepts/projects/sync.md) — creates or updates a `.venv`.
- [`uv lock`](../concepts/projects/sync.md#checking-the-lockfile) — updates the
  lockfile without installing or downloading.
- [`tool.uv.environments` and `required-environments`](../concepts/projects/config.md) — tell uv
  which platforms a lockfile must cover.
