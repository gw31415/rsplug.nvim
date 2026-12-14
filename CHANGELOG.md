# Unreleased

- **Breaking cache layout:** rebuild into a fresh cache with your TOML and
  existing lockfile. Preserve the lockfile separately if it lives in the cache.
  No historical generations are migrated. The default `init.lua` is a symlink
  to `generations/<id>/init.lua`; each directory is a single Lua library.
  Creating file and directory symlinks is required.
- `--alias` and `--unalias` pin and unpin generations. Both
  `--switch-generation` and `RSPLUG_GENERATION` accept aliases.
- Repeat `-p` to install or update selected plugins without refreshing
  the others. Use `--overrides FILE` to try local checkouts independently
  of the shared configuration.
