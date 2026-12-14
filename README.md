# rsplug.nvim

> A fast, reproducible Neovim plugin manager that builds a standard Vim pack
> with an external Rust binary.

[![Crates.io](https://img.shields.io/crates/v/rsplug.svg)](https://crates.io/crates/rsplug)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)

## What it does

rsplug reads one or more TOML files, resolves plugin dependencies, fetches Git
repositories in parallel, and generates a self-contained pack under
`~/.cache/rsplug/`. Neovim loads that pack through a generated `init.lua`.
Plugin management therefore happens from the shell or a build system; Neovim
does not need to be running.

The generated output contains only the selected revisions and runtime files.
The repository cache and the generated pack are separate, so the pack can be
copied into a Nix or other reproducible build.

Highlights:

- shallow, parallel Git operations and a fast GitHub tarball path;
- JSON lockfile with exact commit revisions;
- lazy loading by event, command, filetype, function, mapping, source, or
  automatically detected Lua `require`;
- `lua_before`, `lua_after`, startup, build, and post-update hooks;
- dependency co-loading and conflict-aware merging to reduce `runtimepath`;
- configuration-only entries for startup or setup scripts.

## Installation

Neovim must load the generated bootstrap file. Add this once to `init.lua`:

```lua
dofile(vim.fn.expand '~/.cache/rsplug/init.lua')
```

Install the binary with mise:

```bash
mise use -g github:gw31415/rsplug.nvim
```

Or with Rust binstall:

```bash
cargo binstall rsplug
```

Or with Nix:

```bash
nix build github:gw31415/rsplug.nvim
```

## Quick start

Create `~/.config/nvim/rsplug.toml`:

```toml
[[plugins]]
repo = "nvim-lua/plenary.nvim"

[[plugins]]
repo = "neovim/nvim-lspconfig"
on_event = "BufReadPre"
lua_after = "require 'lspconfig'.rust_analyzer.setup {}"

[[plugins]]
repo = "nvim-telescope/telescope.nvim"
on_cmd = "Telescope"
depends = "plenary.nvim"
```

Install missing repositories and generate the pack:

```bash
rsplug --install ~/.config/nvim/rsplug.toml
```

Update existing repositories with:

```bash
rsplug --update ~/.config/nvim/rsplug.toml
```

With neither flag, rsplug reuses the cached revisions and regenerates hooks and
pack output without accessing remotes. Use `--locked` in CI or another
reproducible build:

```bash
rsplug --locked ~/.config/nvim/rsplug.toml
```

The configuration file list is part of the desired output. Keep it stable: a
run with a different list synchronizes the pack to that list and can remove
plugins that were defined only by the previous list. For convenience, use the
`RSPLUG_CONFIG_FILES` environment variable:

```bash
export RSPLUG_CONFIG_FILES="$HOME/.config/nvim/plugins/*.toml"
rsplug --install
```

Patterns can be separated by `:`. Multiple files are read in deterministic path
order.

### Install or update only selected plugins

```bash
rsplug --install -p telescope.nvim ~/.config/nvim/rsplug.toml
rsplug --update -p nvim-telescope/telescope.nvim -p plenary.nvim ~/.config/nvim/rsplug.toml
```

Repeat `-p` (`--plugin`) for each name or repository. Use a plugin's `name`
when set, otherwise its repository basename. A repository selector matches its
canonical identity, not a particular revision. Unknown or ambiguous selectors
fail before fetching.

A partial run starts from the **active generation**. Unselected plugins keep
their published configuration and snapshot, even if removed from the TOML;
uninstalled, unrelated entries stay absent. Run without `-p` to synchronize
the whole configuration. Dependencies already present stay at their current
revisions unless explicitly selected. `--install` includes missing transitive
dependencies. `--update` alone reports missing dependencies or targets;
add `--install` to also acquire them. With `--locked --install`, selected remote
plugins and new remote dependencies require lock entries and the lockfile is
not written. `--update` still conflicts with `--locked`.

### Try a local checkout

Keep the shared plugin definitions unchanged. In a separate file, for example
`dev.toml`, map names or repository selectors to absolute paths or paths
relative to that file:

```toml
[local]
"telescope.nvim" = "../src/telescope.nvim"
```

```bash
rsplug --install --overrides dev.toml ~/.config/nvim/rsplug.toml
# After editing the checkout:
rsplug --install -p telescope.nvim --overrides dev.toml ~/.config/nvim/rsplug.toml
# Return to the remote:
rsplug --install -p telescope.nvim ~/.config/nvim/rsplug.toml
```

The CLI reports the overlay and each applied override at INFO level. Only
the selected checkout is snapshotted: later edits appear on regeneration,
not in earlier generations. Normal lazy triggers, startup and load hooks
still apply. Prepare any build output yourself: rsplug skips acquisition,
build and update hooks for local sources, excludes Git metadata and leaves
the remote lock entry untouched. `--locked` does not pin local files.
`--watch` observes the overlay file, not the checkout tree.

## Repository and lock files

`repo` accepts GitHub shorthand or any URL containing `://`:

```toml
repo = "owner/plugin"                    # default branch
repo = "owner/plugin@main"               # branch
repo = "owner/plugin@v1.2.0"             # tag or commit
repo = "owner/plugin@v*"                 # matching tag
repo = "https://gitlab.com/owner/plugin"
repo = "https://codeberg.org/owner/plugin@main"
```

The optional `@revision` is taken from the URL path; `@` in URL userinfo is not
treated as a revision separator. URL repositories are cached below
`~/.cache/rsplug/repos/` under a canonical identity shared with the lockfile:
scheme and userinfo are removed, the host is lowercased, default ports
(80/443/22/9418) are dropped but non-default ports are kept, and trailing
`.git` is removed.

The default lockfile is `~/.cache/rsplug/rsplug.lock.json`. Set another path
with `--lockfile`. It records the resolved Git commit for each repository:

```json
{
  "version": "2",
  "locked": {
    "github.com/owner/plugin": {
      "type": "git",
      "rev": "40-character-commit-sha"
    }
  }
}
```

`--locked` requires every configured repository to have a lock entry and does
not contact remotes. `--update` and `--locked` cannot be combined.

## Configuration

Each `[[plugins]]` entry may represent a repository or only configuration Lua.
If `repo` is omitted, the entry is a script-only entry; its `lua_start`,
`lua_before`, or `lua_after` still participates in the generated runtime.

### Loading

Plugins are lazy by default. `start = true` makes an entry load during startup;
when both `start` and lazy triggers are present, `start` wins and the triggers
are ignored.

```toml
[[plugins]]
repo = "folke/which-key.nvim"
start = true
lua_before = "vim.g.which_key_timeout = 300"
lua_after = "require 'which-key'.setup {}"

[[plugins]]
repo = "nvim-telescope/telescope.nvim"
on_event = ["BufReadPre", "InsertEnter"]
on_cmd = "Telescope"
on_ft = ["lua", "vim"]
on_func = "TelescopeFindFiles"
on_map = { n = "<leader>ff" }
```

Supported triggers are `on_event`, `on_cmd`, `on_ft`, `on_func`, `on_map`, and
`on_source`. An `on_event` value may add an autocmd pattern after a space, such
as `"BufReadCmd goda-filer://*"`, to load only for matching buffers. A plugin's `lua/*.lua` module paths are also detected so a plain
`require 'module'` can load it automatically.

`on_map` accepts a key for all modes, a mode table, or arrays of keys. Mode
letters follow Neovim conventions, for example `{ nx = ["<leader>f", "<leader>g"] }`.

### Names and dependencies

`name` is the public name used by `depends` and `on_source`; by default it is
the repository basename. It is useful when two repositories have the same
basename. Anonymous script-only entries are allowed and receive an internal
content-derived identity, but cannot be referenced by name.

```toml
[[plugins]]
repo = "nvim-telescope/telescope.nvim"
name = "telescope.nvim"
depends = ["plenary.nvim"]
on_source = "some-host.nvim"
```

Dependencies load together with the plugin that triggered them. They must be
defined in the configuration and may be transitive, but cycles are invalid.

### Hooks and materialization

```toml
[[plugins]]
repo = "yetone/avante.nvim"
build = ["make"]
lua_build = "vim.fn.system({'make', 'docs'})"
lua_post_update = "require 'avante'.post_update()"
ignore = "tests/\n*.md\n.github/"
merge = false
```

- `lua_start` runs at startup before controlled startup loads.
- `lua_before` runs immediately before `:packadd`.
- `lua_after` runs immediately after `:packadd`.
- `build` is an argument array executed in the repository directory after
  install/update; it is not a shell command string.
- `lua_build` runs in headless Neovim after install/update.
- `lua_post_update` runs in headless Neovim only when an existing repository
  receives a new revision during `--update`.
- `ignore` contains Gitignore-style patterns.
- `merge` defaults to `true`; `false` keeps the entry separate from compatible
  user plugins in both startup and lazy output.

## How loading works

The CLI builds a generation under a private staging directory and publishes it
into `pack/_gen/opt/` only after all files, manifests, and the loader succeed,
swapping `init.lua` atomically — so a failed run leaves the previous generation
bootable. It writes a generated control package and `init.lua`, and retains
up to 64 generations (the current one and 63 previous ones). The bootstrap
prepends the generated packpath and explicitly loads the current control package. At runtime, a
trigger runs `lua_before`, loads the plugin, then runs `lua_after`.

Compatible entries with non-conflicting files can share one pack entry. Help
files are collected for a single helptags pass. Snapshot manifests make the
merge and copy decisions without repeatedly walking repository trees; their
indexed filetype paths are validated while resolving and de-duplicated in
stable manifest order. Manifests are only a cache and filesystem fallback
preserves correctness. The current and retained generation IDs are tracked in
`pack/_gen/generations/registry.json`; an identical, intact generation is a
true no-op and does not recopy packages or regenerate help files.

Each generation's bootstrap is kept as `~/.cache/rsplug/generations/<id>.lua`,
and `~/.cache/rsplug/init.lua` is a symlink to one of them. List the retained
generations and switch between them with:

```bash
rsplug --list-generations          # newest first; `*` marks the current one
rsplug --switch-generation <id>    # full ID or a unique prefix
```

Switching only repoints `init.lua`; restart Neovim to use it. The next normal
`rsplug` run publishes the generation built from your configuration again.
To boot a retained generation for a single Neovim process instead:

```bash
RSPLUG_GENERATION=<id> nvim
```

An invalid or pruned ID falls back to the current generation.

A generation that a running Neovim was started with is kept even beyond the
64 retained ones (Unix), so publishing never breaks a running Neovim.

## Watching for changes

`rsplug --watch` keeps running, and runs rsplug again with the same options
whenever a config file changes. Register it as a service, for example a
systemd user unit or a launchd LaunchAgent; only one runs at a time.

```ini
[Service]
ExecStart=%h/.local/bin/rsplug --watch -i %h/.config/nvim_rsplug/*.toml
Restart=on-failure
```

Each Neovim can notice the newly published generation with
`require('rsplug').watch()`. rsplug decides nothing on its own; the callback
is yours:

```lua
require('rsplug').watch(function(latest, current)
  vim.notify(('rsplug: generation %s is available (running %s)'):format(
    latest:sub(1, 8), current:sub(1, 8)))
end)
```

## CLI reference

```text
rsplug [OPTIONS] <CONFIG_FILES>...
rsplug --watch [OPTIONS] <CONFIG_FILES>...
rsplug --list-generations
rsplug --switch-generation <ID>
rsplug --completion [SHELL]
rsplug --man

-i, --install              Install repositories not present in the cache
-u, --update               Fetch and update repositories
-p, --plugin <NAME>        Select a plugin by name or repository (repeatable)
    --overrides <FILE>     Overlay local development checkouts
    --locked               Use exact revisions from the lockfile
    --lockfile <LOCKFILE>  Override the lockfile path
    --watch                Rebuild whenever the config files change
    --list-generations     List retained generations, newest first
    --switch-generation <ID>
                           Boot a retained generation from the next start
    --completion [SHELL]   Generate shell completion to stdout
                           [bash, zsh, fish, nu, powershell]
    --man                  Generate the rsplug(1) man page to stdout
-h, --help                 Show help
-V, --version              Show version
```

`--completion` and `--man` are generation modes and cannot be combined with
normal execution options or explicit config input. `RSPLUG_CONFIG_FILES` is
ignored in these modes. Omitting `SHELL` from `--completion` detects the current
shell from `$SHELL`. For example, `rsplug --completion zsh > _rsplug` writes a
zsh completion script and `rsplug --man > rsplug.1`
writes the section-1 man page.

Default paths below `~/.cache/rsplug/` are `init.lua`, `repos/`,
`pack/_gen/`, and `rsplug.lock.json`.

## Further documentation

- `:help rsplug` — the complete Vim help reference;
- [`example.toml`](example.toml) — a working configuration example;
- [GitHub issues](https://github.com/gw31415/rsplug.nvim/issues) — known work
  and discussions.

## Development measurements

The runtime characterization benchmark is intentionally ignored and is not a
CI performance gate. Run it with:

```bash
cargo test -p rsplug bench_runtime_hot_paths -- --ignored --nocapture
```

It writes `target/runtime_hot_paths_bench.json`. Each result retains all five
samples, reports the sorted-sample median and p95 (therefore p95 is the
maximum with five samples), and includes scale, iteration count, and
deterministic structural API counters. The require workload also records an
otherwise identical control with the rsplug searcher temporarily removed; the
reported delta is workload- and machine-dependent.

## Updates

The current release includes bounded parallel work, staged GitHub tarball
downloads with Git fallback, snapshot manifests, anonymous script-only entries,
preserved `on_source` names after merging, consistent `merge = false`
semantics for startup and lazy plugins, a canonical repository identity
shared by the lockfile and cache path so URL variants of one repository no
longer split into separate entries, atomic generation publication (each
generation is built in a staging directory and published via an atomic
`init.lua` swap, so a failed run cannot leave the pack half-written), and
batched GitHub rev resolution (`--update`/`--install` resolves GitHub repos'
revisions in one GraphQL query — including Git-backend `https://github.com/...`
URLs — instead of one REST request per repository; other repos resolve as
before). The generated bootstrap is required for
the v0.2 package layout; older configurations using only
`vim.opt.packpath:prepend '~/.cache/rsplug'` should switch to the `dofile` line
shown above.

## Maintainer release procedure

Release versions are committed before their tags are created. From a clean
branch, run `scripts/prepare-release.sh <version>`, review the manifest and
lockfile diff, run the normal checks, commit the result, and create an annotated
`v<version>` tag on that commit. The tag-triggered workflow verifies the source
without rewriting it, builds the platform archives, stages a draft GitHub
Release, publishes crates in dependency order, and only then makes the release
public. Never move or reuse a published release tag. If publication stops after
some crates are visible, rerun the same tag after the transient cause is fixed;
the workflow checks package bytes before skipping an already-published version.

## License

Apache License 2.0. See [LICENSE](LICENSE).
