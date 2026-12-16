mod cli;
mod load_scheduler;
mod log;
mod osc94;
mod rsplug;
mod scheduler;
mod sync;
mod toml_error;
mod watch;

use cli::{CompletionShell, StandaloneArgs, list_generations, standalone_mode_requested};
use log::{Message, close, msg};
// scheduler.rs still gets BTreeMap and Arc from its parent.
use std::{collections::BTreeMap, io::Write, path::PathBuf, sync::Arc};
use sync::{DEFAULT_APP_DIR, synchronize};
use toml_error::Error;
use watch::watch_config_files;

#[derive(usage::Cli, Debug)]
#[usage(
    bin = "rsplug",
    about,
    version,
    usage = "Usage: rsplug [OPTIONS] <CONFIG_FILES>...\n       rsplug --watch [OPTIONS] <CONFIG_FILES>...\n       rsplug --list-generations\n       rsplug --switch-generation <ID_OR_ALIAS>\n       rsplug --alias <NAME=ID>\n       rsplug --unalias <NAME>\n       rsplug --completion [SHELL]\n       rsplug --man",
    unknown_flags = "error",
    args_override_self = false,
    completion
)]
struct Args {
    /// Install plugins which are not installed yet
    #[usage(short, long)]
    install: bool,
    /// Access remote and update repositories
    #[usage(short, long, conflicts("--locked"))]
    update: bool,
    /// Limit install/update to this repository or name (repeatable)
    #[usage(short = 'p', long, var, value_name = "NAME")]
    plugin: Vec<String>,
    /// Read local checkout overrides from a separate TOML file
    #[usage(long, value_name = "FILE")]
    overrides: Option<PathBuf>,
    /// Fix the repo version with rev in the lockfile
    #[usage(long)]
    locked: bool,
    /// Specify the lockfile path
    #[usage(long)]
    lockfile: Option<PathBuf>,
    /// Keep running and rebuild whenever the config files change
    #[usage(long)]
    watch: bool,
    /// Generate a shell completion script to stdout
    #[usage(long, value_enum, value_name = "SHELL", value_optional, exclusive)]
    completion: Option<Option<CompletionShell>>,
    /// Generate the rsplug(1) man page to stdout
    #[usage(long, exclusive)]
    man: bool,
    /// List retained generations, newest first
    #[usage(long, exclusive)]
    list_generations: bool,
    /// Boot a retained generation (ID or unique prefix) from the next Neovim start
    #[usage(long, value_name = "ID", exclusive)]
    switch_generation: Option<String>,
    /// Name and retain a generation (NAME=ID, or NAME for current)
    #[usage(long, value_name = "NAME=ID", exclusive)]
    alias: Option<String>,
    /// Remove a generation alias without changing the active generation
    #[usage(long, value_name = "NAME", exclusive)]
    unalias: Option<String>,
    /// Glob-patterns of the config files. Split by ':' to specify multiple patterns
    #[usage(
        arg,
        required_unless = [
            "--completion",
            "--man",
            "--list-generations",
            "--switch-generation", "--alias", "--unalias"
        ],
        env = "RSPLUG_CONFIG_FILES",
        delimiter = ':',
        hide_env_values
    )]
    config_files: Vec<String>,
}

async fn app() -> Result<(), Error> {
    if standalone_mode_requested() {
        let StandaloneArgs {
            completion,
            man,
            list_generations: list,
            switch_generation,
            alias,
            unalias,
            config_files: _,
        } = StandaloneArgs::parse();

        if list {
            return list_generations().await;
        }
        if let Some(spec) = alias {
            let (name, query) = spec
                .split_once('=')
                .map_or((spec.as_str(), None), |(n, q)| (n, Some(q)));
            let id = rsplug::pack_plan::set_alias(DEFAULT_APP_DIR.as_path(), name, query).await?;
            writeln!(std::io::stdout().lock(), "{name} -> {id}")?;
            return Ok(());
        }
        if let Some(name) = unalias {
            rsplug::pack_plan::remove_alias(DEFAULT_APP_DIR.as_path(), &name).await?;
            writeln!(std::io::stdout().lock(), "removed alias {name}")?;
            return Ok(());
        }
        if let Some(query) = switch_generation {
            let generation =
                rsplug::pack_plan::switch_generation(DEFAULT_APP_DIR.as_path(), &query).await?;
            writeln!(
                std::io::stdout().lock(),
                "switched to generation {}; restart Neovim to use it",
                generation.id
            )?;
            return Ok(());
        }

        if let Some(shell) = completion {
            let shell = shell
                .map_or_else(CompletionShell::detect, Ok)
                .map_err(|shell| Error::CompletionShellDetection { shell })?;
            std::io::stdout()
                .lock()
                .write_all(Args::completion_script(shell.into()).as_bytes())?;
            return Ok(());
        }
        if man {
            let spec = Args::to_kdl().parse::<usage_docs::Spec>()?;
            let manpage = usage_docs::docs::manpage::ManpageRenderer::new(spec).render()?;
            std::io::stdout().lock().write_all(manpage.as_bytes())?;
        }
        return Ok(());
    }

    let args = Args::parse();
    if !args.plugin.is_empty() && !args.install && !args.update {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "-p requires --install or --update",
        )
        .into());
    }
    if args.watch {
        let mut watched = args.config_files;
        if let Some(file) = &args.overrides {
            watched.push(file.to_string_lossy().into_owned());
        }
        return watch_config_files(watched).await;
    }

    // Ensure the app cache dir exists up front. `Plugin::load` creates it as a
    // side effect of `--install`/`--update` (via `init_source`), but a flagless
    // run that skips every plugin (fresh cache, nothing to reuse) would never
    // touch the dir and then fail with ENOENT when writing the lockfile or the
    // packpath below.
    tokio::fs::create_dir_all(DEFAULT_APP_DIR.as_path()).await?;
    // A partial plan reads both the active generation and lockfile. Serialize
    // read-modify-publish, not just the final symlink replacement.
    let transaction = rsplug::pack_plan::acquire_install_lock(DEFAULT_APP_DIR.as_path()).await?;

    let overlay = args.overrides.is_some();
    let result = synchronize(args, &transaction).await;
    // Changed generations have already run GC. Reconcile interrupted or failed
    // captures even on a no-op, under the same lock and retention policy.
    if overlay
        && !matches!(result, Ok(true))
        && let Err(cleanup) = transaction.prune_local().await
    {
        match result {
            Err(original) => {
                return Err(std::io::Error::other(format!(
                    "{original}; cannot clean local snapshots: {cleanup}"
                ))
                .into());
            }
            Ok(_) => return Err(cleanup.into()),
        }
    }
    result.map(|_| ())
}

#[tokio::main]
async fn main() {
    if let Err(e) = app().await {
        msg(Message::Error(e.into()));
        close(1).await;
    }
    close(0).await;
}
