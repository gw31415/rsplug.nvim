mod log;
mod osc94;
mod rsplug;
mod scheduler;

use console::style;
use log::{Message, close, msg};
use once_cell::sync::Lazy;
use rsplug::config_walker::ConfigWalker;
use scheduler::{LoadCtx, LoadRev, RunMode, run_load_early, run_load_late};
use std::{
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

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

#[derive(usage::Cli, Debug)]
#[usage(bin = "rsplug", unknown_flags = "error", args_override_self = false)]
struct StandaloneArgs {
    #[usage(long, value_enum, value_name = "SHELL", value_optional, exclusive)]
    completion: Option<Option<CompletionShell>>,
    #[usage(long, exclusive)]
    man: bool,
    #[usage(long, exclusive)]
    list_generations: bool,
    #[usage(long, value_name = "ID", exclusive)]
    switch_generation: Option<String>,
    /// Name and retain a generation (NAME=ID, or NAME for current)
    #[usage(long, value_name = "NAME=ID", exclusive)]
    alias: Option<String>,
    /// Remove a generation alias without changing the active generation
    #[usage(long, value_name = "NAME", exclusive)]
    unalias: Option<String>,
    #[usage(arg)]
    config_files: Vec<String>,
}

#[derive(usage::ValueEnum, Debug, Clone, Copy)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Nu,
    #[usage(name = "powershell")]
    PowerShell,
}

impl From<CompletionShell> for usage::complete::Shell {
    fn from(shell: CompletionShell) -> Self {
        match shell {
            CompletionShell::Bash => Self::Bash,
            CompletionShell::Zsh => Self::Zsh,
            CompletionShell::Fish => Self::Fish,
            CompletionShell::Nu => Self::Nu,
            CompletionShell::PowerShell => Self::PowerShell,
        }
    }
}

impl CompletionShell {
    fn detect() -> Result<Self, Option<String>> {
        let shell = std::env::var_os("SHELL");
        let name = shell
            .as_deref()
            .and_then(|value| Path::new(value).file_name())
            .and_then(|value| value.to_str());

        match name {
            Some("bash") => Ok(Self::Bash),
            Some("zsh") => Ok(Self::Zsh),
            Some("fish") => Ok(Self::Fish),
            Some("nu") => Ok(Self::Nu),
            Some("pwsh" | "pwsh.exe" | "powershell" | "powershell.exe") => Ok(Self::PowerShell),
            _ => Err(shell.map(|value| value.to_string_lossy().into_owned())),
        }
    }
}

/// 設定ファイルを読まずに完結するモード（`--completion`/`--man`/世代操作）か。
/// これらは `RSPLUG_CONFIG_FILES` を無視するため、通常の引数解析より先に判定する。
fn standalone_mode_requested() -> bool {
    std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| {
            let arg = arg.to_string_lossy();
            ["--man", "--list-generations"].contains(&arg.as_ref())
                || [
                    "--completion",
                    "--switch-generation",
                    "--alias",
                    "--unalias",
                ]
                .iter()
                .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
        })
}

/// 経過時間を `--list-generations` 用に丸めて表す。
fn format_age(published: Option<std::time::SystemTime>) -> String {
    let Some(elapsed) = published.and_then(|time| time.elapsed().ok()) else {
        return "-".to_string();
    };
    let secs = elapsed.as_secs();
    match secs {
        0..60 => "just now".to_string(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

async fn list_generations() -> Result<(), Error> {
    let generations = rsplug::pack_plan::list_generations(DEFAULT_APP_DIR.as_path()).await?;
    let mut stdout = std::io::stdout().lock();
    if generations.is_empty() {
        writeln!(stdout, "no retained generations")?;
        return Ok(());
    }
    for generation in generations {
        let mut notes = Vec::new();
        if generation.current {
            notes.push("current".to_string());
        }
        if !generation.bootable {
            notes.push("incomplete or damaged generation".to_string());
        }
        if !generation.aliases.is_empty() {
            notes.push(format!("aliases: {}", generation.aliases.join(", ")));
        }
        match generation.in_use {
            0 => {}
            1 => notes.push("in use by 1 Neovim".to_string()),
            n => notes.push(format!("in use by {n} Neovims")),
        }
        writeln!(
            stdout,
            "{} {}  {:>3} packages  {:>9}{}",
            if generation.current { '*' } else { ' ' },
            generation.id,
            generation.packages,
            format_age(generation.published),
            if notes.is_empty() {
                String::new()
            } else {
                format!("  ({})", notes.join(", "))
            },
        )?;
    }
    Ok(())
}

/// `--watch` が設定ファイルを確かめる間隔。
const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// 変更を見つけてから、保存途中の連続した書き込みが落ち着くまで待つ時間。
const WATCH_SETTLE: std::time::Duration = std::time::Duration::from_millis(300);

/// 設定ファイルの一覧と各ファイルの更新時刻・大きさ。どれかが変われば再ビルドする。
type ConfigSnapshot = Result<Vec<(PathBuf, Option<std::time::SystemTime>, u64)>, String>;

async fn config_snapshot(config_files: &[String]) -> ConfigSnapshot {
    let mut walker = ConfigWalker::new(config_files.to_vec())
        .await
        .map_err(|e| e.to_string())?;
    let mut snapshot = Vec::new();
    while let Some(path) = walker.recv().await {
        let path = path.map_err(|e| e.to_string())?;
        let metadata = tokio::fs::metadata(&path).await.ok();
        snapshot.push((
            path,
            metadata.as_ref().and_then(|m| m.modified().ok()),
            metadata.map_or(0, |m| m.len()),
        ));
    }
    snapshot.sort();
    Ok(snapshot)
}

/// `.watch.lock` を取る。ほかの `--watch` が持っていれば `None`。
#[cfg(unix)]
fn try_lock_watch(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(err)
    }
}

/// `--watch`: 設定ファイルの変更を監視し、変わるたびに `--watch` を除いた同じ引数で
/// rsplug を子プロセスとして実行する。起動直後にも1回実行する。LaunchAgent や
/// systemd に登録して常駐させる想定で、フォアグラウンドで動き続け、ログは stderr に出す。
/// 同時に動く `--watch` は1つだけで、2つ目はすぐに終了する。
async fn watch_config_files(config_files: Vec<String>) -> Result<(), Error> {
    if config_files.iter().any(|pattern| pattern == "-") {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--watch cannot read the config from standard input",
        )));
    }
    let gen_root = DEFAULT_APP_DIR.to_path_buf();
    tokio::fs::create_dir_all(&gen_root).await?;
    #[cfg(unix)]
    let Some(_lock) = try_lock_watch(&gen_root.join(".watch.lock"))? else {
        eprintln!("rsplug --watch is already running");
        return Ok(());
    };

    let exe = std::env::current_exe()?;
    let args: Vec<std::ffi::OsString> = std::env::args_os()
        .skip(1)
        .filter(|arg| arg != "--watch")
        .collect();
    let mut built: Option<ConfigSnapshot> = None;
    loop {
        let snapshot = config_snapshot(&config_files).await;
        if built.as_ref() != Some(&snapshot) {
            tokio::time::sleep(WATCH_SETTLE).await;
            if config_snapshot(&config_files).await != snapshot {
                continue;
            }
            if built.is_some() {
                eprintln!("rsplug: config files changed, rebuilding");
            }
            match tokio::process::Command::new(&exe)
                .args(&args)
                .status()
                .await
            {
                Ok(status) if status.success() => {}
                Ok(status) => eprintln!("rsplug: rebuild failed ({status})"),
                Err(e) => eprintln!("rsplug: failed to start rebuild: {e}"),
            }
            // 失敗しても次の変更までは再実行しない。
            built = Some(snapshot);
        }
        tokio::time::sleep(WATCH_INTERVAL).await;
    }
}

/// EARLY 相の進行状態。EARLY 完了結果（`EarlyOutcome`）を保持する。
#[allow(clippy::large_enum_variant)]
enum EarlySlot {
    InFlight,
    Done(rsplug::EarlyOutcome),
}

/// EARLY タスクの識別子。staging 段階（pre-ParsePhaseDone）は id（文字列）、
/// promotion 後（`nodes` 構築後）はノード index。EARLY 完了の routing に使う。
enum EarlyKey {
    Node(usize),
    Staged(String),
}

/// staging 段階（pre-ParsePhaseDone）の EARLY 進行状態。
#[allow(clippy::large_enum_variant)]
enum StagedState {
    /// rev 待ち等、EARLY 未開始。
    Pending,
    /// EARLY タスク進行中。
    InFlight,
    /// EARLY 完了（成功/エラー）。promotion で `nodes` へ持ち込む。
    Done(Result<(rsplug::EarlyOutcome, Option<String>), Error>),
}

/// pre-ParsePhaseDone のプラグイン staging エントリ（id-keyed）。EARLY を到着順で
/// kick するため、`Plugin::resolve` 前の dummy Plugin を保持する。
struct StagedEarly {
    /// dummy Plugin（`Plugin::from_config`）。EARLY kick 時に take。
    plugin: Option<rsplug::Plugin>,
    state: StagedState,
    /// EARLY ゲート用の rev。`None` = GraphQL chunk 解決待ち。
    rev: Option<LoadRev>,
}

/// EARLY 相タスクの完了結果。EARLY 完了後も plugin を戻し、LATE 相へ渡す。
struct EarlyDone {
    key: EarlyKey,
    plugin: rsplug::Plugin,
    outcome: Result<(rsplug::EarlyOutcome, Option<String>), Error>,
}

struct CatalogDone {
    id: String,
    canonical: String,
    owner: String,
    repo: String,
    rev: Option<Arc<str>>,
    installed: bool,
    install: bool,
    update: bool,
}

struct CatalogJob {
    io: Arc<tokio::sync::Semaphore>,
    catalogs: Arc<rsplug::RepoJobRegistry>,
    repo_root: PathBuf,
    id: String,
    canonical: String,
    owner: String,
    repo: String,
    rev: Option<Arc<str>>,
    install: bool,
    update: bool,
}

/// `--install` は未インストール分だけ、`--update` は既存分だけリモート解決する。
/// 両方指定時は両集合が対象になる。
fn should_resolve_graphql(install: bool, update: bool, installed: bool) -> bool {
    (update && installed) || (install && !installed)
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

async fn synchronize(
    args: Args,
    transaction: &rsplug::pack_plan::InstallLock,
) -> Result<bool, Error> {
    let Args {
        install,
        update,
        locked,
        lockfile,
        plugin: selectors,
        overrides,
        config_files,
        ..
    } = args;
    let partial = !selectors.is_empty();
    let mode = RunMode::from_flags(install, update, locked);
    let lockfile = lockfile.unwrap_or_else(|| DEFAULT_APP_DIR.join("rsplug.lock.json"));

    // パース生産者: walker → sort → 並列パース（spawn_blocking）→ SchedEvent 送信。
    // 完了順に関わらず index を添えて送り、最後に ParsePhaseDone{total} で確定通知する。
    // スケジューラ（run_load_scheduler）がこれを消費して load fan-out を統括する。
    let (parse_tx, parse_rx) = tokio::sync::mpsc::unbounded_channel::<SchedEvent>();
    let parse_prod = tokio::spawn({
        let parse_tx = parse_tx.clone();
        async move {
            let mut config_paths = Vec::new();
            let mut walker = match ConfigWalker::new(config_files).await {
                Ok(w) => w,
                Err(e) => {
                    let _ = parse_tx.send(SchedEvent::ParseError(Error::Io(e)));
                    return;
                }
            };
            while let Some(item) = walker.recv().await {
                match item {
                    Ok(path) => {
                        msg(Message::ConfigFound(path.clone()));
                        config_paths.push(path);
                    }
                    Err(e) => {
                        let _ = parse_tx.send(SchedEvent::ParseError(Error::Io(e)));
                        return;
                    }
                }
            }
            config_paths.sort();
            msg(Message::ConfigWalkFinish);
            let total = config_paths.len();
            let mut parse_tasks = tokio::task::JoinSet::new();
            for (index, path) in config_paths.into_iter().enumerate() {
                let parse_tx = parse_tx.clone();
                parse_tasks.spawn(async move {
                    let input = tokio::fs::read_to_string(&path).await.map_err(|source| {
                        Error::ConfigRead {
                            path: path.clone(),
                            source,
                        }
                    })?;
                    let parsed = tokio::task::spawn_blocking(move || {
                        toml::from_str::<rsplug::Config>(&input).map_err(|source| {
                            Box::new(ConfigParseError {
                                source,
                                path,
                                input,
                            })
                        })
                    })
                    .await
                    .map_err(|e| {
                        Error::Io(std::io::Error::other(format!(
                            "config parse task failed: {e}"
                        )))
                    })??;
                    let _ = parse_tx.send(SchedEvent::Parsed {
                        index,
                        config: parsed,
                    });
                    Ok::<_, Error>(())
                });
            }
            while let Some(res) = parse_tasks.join_next().await {
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let _ = parse_tx.send(SchedEvent::ParseError(e));
                        return;
                    }
                    Err(e) => {
                        let _ = parse_tx.send(SchedEvent::ParseError(Error::Io(
                            std::io::Error::other(format!("config parse task panicked: {e}")),
                        )));
                        return;
                    }
                }
            }
            let _ = parse_tx.send(SchedEvent::ParsePhaseDone { total });
        }
    });

    // Always read the lock file as the baseline. `--locked` uses it to pin
    // revisions; non-`--locked` runs use it as the starting point for the
    // output lock file so that entries for plugins not in the config are
    // preserved.
    let (locked_map, lockfile_is_current, raw_lock) =
        match rsplug::LockFile::read(lockfile.as_path()).await {
            Ok(lock) => {
                // 全キーを canonical identity に正規化（旧形式の生 URL キーを含む）。
                // 以降の get/insert/remove はすべて canonical キーで行う。
                let normalized = lock.clone().normalize_keys()?;
                let lockfile_is_current = lock.version == "2" && lock.locked == normalized.locked;
                let rsplug::LockFile { locked: map, .. } = normalized;
                if locked {
                    msg(Message::DetectLockFile(lockfile.clone()));
                }
                (map, lockfile_is_current, lock.locked)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (BTreeMap::new(), false, BTreeMap::new())
            }
            Err(e) => return Err(e.into()),
        };

    // Don't start speculative EARLY jobs until the complete selector and
    // overlay set is known. Ordinary full runs retain streaming resolution.
    let parse_rx = if partial || overrides.is_some() {
        let mut rx = parse_rx;
        let mut files = BTreeMap::new();
        loop {
            match rx.recv().await {
                Some(SchedEvent::Parsed { index, config }) => {
                    files.insert(index, config);
                }
                Some(SchedEvent::ParsePhaseDone { .. }) => break,
                Some(SchedEvent::ParseError(e)) => return Err(e),
                None => return Err(std::io::Error::other("config parser stopped").into()),
            }
        }
        let prior = if partial {
            rsplug::pack_plan::current_inputs(DEFAULT_APP_DIR.as_path()).await?
        } else {
            None
        };
        let config = rsplug::selection::plan(
            files.into_values().sum(),
            &selectors,
            overrides.as_deref(),
            prior.as_deref(),
            DEFAULT_REPOCACHE_DIR.as_path(),
            mode,
            &locked_map,
        )
        .await?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(SchedEvent::Parsed { index: 0, config })
            .expect("scheduler receiver alive");
        tx.send(SchedEvent::ParsePhaseDone { total: 1 })
            .expect("scheduler receiver alive");
        rx
    } else {
        parse_rx
    };

    let initial_locked_map = locked_map.clone();
    let locked_map = Arc::new(locked_map);

    // Tarball downloads are I/O-bound and use codeload's CDN. Start enough of
    // them to fill a typical broadband connection, while retaining room below
    // GitHub's documented 100-request API concurrency ceiling.
    let fetch_semaphore = adaptive_semaphore::AdaptiveSemaphore::with_limits(
        64,
        1,
        96,
        std::time::Duration::from_millis(64),
    );

    // プロセス全体で共有する HTTP クライアント（接続プール・HTTP/2 再利用）。
    let http_client = reqwest::Client::builder()
        .user_agent(concat!("rsplug/", env!("CARGO_PKG_VERSION")))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .pool_max_idle_per_host(64)
        .tcp_keepalive(std::time::Duration::from_secs(60))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "failed to build HTTP client: {e}"
            )))
        })?;

    // Keep the conservative default for API/Git hosts. codeload is a separate
    // CDN download workload, so it gets its own 64-request ceiling.
    let network = adaptive_semaphore::NetworkLimits::new(fetch_semaphore, 16)
        .with_host_cap("codeload.github.com", 64);
    let ctx = LoadCtx {
        mode,
        locked_map: Arc::clone(&locked_map),
        network,
        breaker: Arc::new(rsplug::util::github::CircuitBreaker::new()),
        http_client: http_client.clone(),
        cache_dir: DEFAULT_REPOCACHE_DIR.clone(),
        catalogs: Arc::new(rsplug::RepoJobRegistry::new()),
    };

    let token = rsplug::util::github::token();
    let do_graphql = mode.allows_remote() && token.is_some();

    // スケジューラがパースイベントを消費しつつ load fan-out を統括する。
    // ctx を消費して返るので、ここ以降 locked_map の Arc はスケジューラ内でのみ保持される。
    let (plugins, lock_infos, remove_canons, inputs) =
        run_load_scheduler(parse_rx, ctx, token.map(Arc::<str>::from), do_graphql).await?;
    // パース生産者タスクは ParsePhaseDone 送信後に終了しているはず。join して panic を拾う。
    let _ = parse_prod.await;
    if partial && !remove_canons.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "not installed: {}; include --install",
                remove_canons.join(", ")
            ),
        )
        .into());
    }
    let total_count = plugins.len();

    // Create PackPlan and load packages into it.
    // doc 盗みはマージ前に行う（doc が source 間マージの対象にならないよう）。
    let mut state = rsplug::PackPlan::new();
    state.set_inputs(inputs);
    state.load(plugins);
    msg(Message::MergeFinished {
        total: total_count,
        merged: state.len(),
    });

    // Install the packages into the packpath.
    let published = state
        .install_locked(transaction)
        .await
        .map_err(rsplug::Error::Io)?;

    // lock の更新は publication 成功の後に行う（pack と lock の一貫）。install が失敗した場合は
    // lock を更新せず、次回実行で再試行できるようにする（PLANS「tie lockfile-write timing to
    // successful publication」）。
    if !mode.locked() {
        let mut merged_locked =
            Arc::try_unwrap(locked_map).expect("No other references to locked_map");
        // Remove entries for plugins that are in the config but not installed
        // (cache missing). This keeps the lock file in sync with the cache.
        for canon in &remove_canons {
            merged_locked.remove(canon);
        }
        for (url, resolved_rev) in lock_infos {
            merged_locked.insert(
                url,
                rsplug::LockedResource {
                    kind: rsplug::LockedResourceType::Git,
                    rev: resolved_rev,
                },
            );
        }
        if partial || overrides.is_some() {
            // Preserve even legacy spellings for untouched entries.
            if merged_locked == initial_locked_map {
                return Ok(published);
            }
            let mut output = raw_lock;
            output.retain(|key, old| {
                merged_locked.get(&rsplug::util::repo::canonicalize_lock_key(key)) == Some(old)
            });
            for (key, entry) in merged_locked {
                if initial_locked_map.get(&key) != Some(&entry) {
                    output.insert(key, entry);
                }
            }
            merged_locked = output;
        }
        let desired_lock = rsplug::LockFile {
            version: "2".into(),
            locked: merged_locked,
        };
        if !lockfile_is_current || desired_lock.locked != initial_locked_map {
            desired_lock.write(lockfile.as_path()).await?;
        }
    }
    Ok(published)
}

/// 1 プラグインの LATE 相成功ペイロード（`run_load_late` の成功値）。
struct LoadPayload {
    loaded: Option<(rsplug::LoadedPlugin, Option<(String, String)>)>,
    canon_to_remove: Option<String>,
}

/// 集約用の LATE 相結果（`run_load_late` の戻り値そのもの）。`finished` に蓄積する。
type LoadOutcome = Result<
    (
        Option<(rsplug::LoadedPlugin, Option<(String, String)>)>,
        Option<String>,
    ),
    Error,
>;

/// 1 プラグインの LATE 相完了結果。BFS の依存完了追跡用にノード index を添える。
/// エラーでも index は分かるので、依存元の `pending_deps` を進められる。
struct LoadDone {
    idx: usize,
    outcome: Result<LoadPayload, Error>,
}

/// GraphQL chunk 解決タスクの結果（oid_map と chunk の canonical リスト）。
type GraphqlChunkResult = (
    Result<HashMap<(String, String), Option<String>>, rsplug::util::github::ApiError>,
    Vec<String>,
);

/// 2相 load スケジューリング用の各プラグインノード状態。
///
/// 各プラグインは EARLY 相（rev 解決 → fetch/materialize、依存不要）と LATE 相
/// （BUILD + assemble、全DAG確定後）に分かれ、それぞれ独立したゲートを通過する:
/// (1) EARLY ゲート: `rev` 確定 + `early` 未開始。rev 解決直後に fetch/materialize を開始
///     （FACT 1: 依存情報不要）。
/// (2) LATE ゲート: `finalized`(resolve 完了) + `early` Done + `pending_deps == 0`
///     （依存先の LATE 完了）。order/lazy_type が resolve で確定後にしか load_late は呼ばれない
///     （FACT 2: plugin_id 安定性）。build-runtimepath race も依存 LATE 完了待ちで排除。
struct NodeState {
    /// EARLY 前・EARLY 完了後に保持。EARLY/LATE タスクが take する。
    plugin: Option<rsplug::Plugin>,
    /// EARLY ゲート用の rev。`None` = GraphQL chunk 解決待ち。
    rev: Option<LoadRev>,
    /// EARLY 相の進行状態。`None` = 未開始、`InFlight` = 進行中、`Done` = 完了。
    early: Option<EarlySlot>,
    /// resolve() 完了（ParsePhaseDone で order/lazy_type/dependency_cachedirs 確定）。
    finalized: bool,
    /// 未完了の依存先 LATE 数。依存先 LATE 完了ごとに減る。
    pending_deps: usize,
    /// このプラグインの LATE 完了を待つ（依存している）ノード index。
    dependents: Vec<usize>,
}

/// ノードが EARLY fan-out 可能（rev 確定 + EARLY 未開始 + plugin 有り）なら load_early タスクを spawn。
fn try_schedule_early(
    nodes: &mut [NodeState],
    early_tasks: &mut tokio::task::JoinSet<EarlyDone>,
    ctx: &LoadCtx,
    idx: usize,
) {
    let Some(state) = nodes.get_mut(idx) else {
        return;
    };
    if state.rev.is_none() || state.early.is_some() || state.plugin.is_none() {
        return;
    }
    let plugin = state.plugin.take().expect("checked above");
    let rev = state.rev.take().expect("rev is Some (checked above)");
    state.early = Some(EarlySlot::InFlight);
    let ctx2 = ctx.clone();
    early_tasks.spawn(async move {
        let outcome = run_load_early(&plugin, &ctx2, rev).await;
        EarlyDone {
            key: EarlyKey::Node(idx),
            plugin,
            outcome,
        }
    });
}

/// staging エントリが EARLY fan-out 可能（rev 確定 + `Pending` + plugin 有り）なら
/// load_early タスクを spawn。EARLY 完了は `EarlyKey::Staged(id)` で識別し、
/// promotion 済みか否かで `nodes` か `staging` へ routing する。
fn try_schedule_staged_early(
    staging: &mut HashMap<String, StagedEarly>,
    early_tasks: &mut tokio::task::JoinSet<EarlyDone>,
    ctx: &LoadCtx,
    id: &str,
) {
    let Some(staged) = staging.get_mut(id) else {
        return;
    };
    if staged.rev.is_none()
        || !matches!(staged.state, StagedState::Pending)
        || staged.plugin.is_none()
    {
        return;
    }
    let plugin = staged.plugin.take().expect("checked above");
    let rev = staged.rev.take().expect("rev is Some (checked above)");
    staged.state = StagedState::InFlight;
    let id_owned = id.to_string();
    let ctx2 = ctx.clone();
    early_tasks.spawn(async move {
        let outcome = run_load_early(&plugin, &ctx2, rev).await;
        EarlyDone {
            key: EarlyKey::Staged(id_owned),
            plugin,
            outcome,
        }
    });
}

/// graphql_batch を chunk（25）に分けて chunk task を spawn する。
/// `all=false` は rolling flush（25 到達分のみ）、`all=true` は残り全て（ParsePhaseDone 用）。
fn flush_graphql_chunks(
    batch: &mut Vec<rsplug::util::github::GithubRev>,
    chunk_tasks: &mut tokio::task::JoinSet<GraphqlChunkResult>,
    network: &adaptive_semaphore::NetworkLimits,
    breaker: &Arc<rsplug::util::github::CircuitBreaker>,
    http_client: &reqwest::Client,
    token_str: &str,
    all: bool,
) {
    const FIELD_BUDGET: usize = 50;
    const MAX_IN_FLIGHT: usize = 4;
    while chunk_tasks.len() < MAX_IN_FLIGHT
        && (batch
            .iter()
            .map(|g| if g.rev.is_some() { 2 } else { 1 })
            .sum::<usize>()
            >= FIELD_BUDGET
            || (all && !batch.is_empty()))
    {
        let mut cost = 0;
        let mut take = 0;
        for item in batch.iter() {
            let item_cost = if item.rev.is_some() { 2 } else { 1 };
            if take > 0 && cost + item_cost > FIELD_BUDGET {
                break;
            }
            cost += item_cost;
            take += 1;
        }
        let take = take.max(1).min(batch.len());
        let chunk: Vec<_> = batch.drain(..take).collect();
        let chunk_canonicals: Vec<String> = chunk
            .iter()
            .map(|g| format!("github.com/{}/{}", g.owner, g.repo))
            .collect();
        let client = http_client.clone();
        let token_owned = token_str.to_string();
        let network = network.clone();
        let breaker = Arc::clone(breaker);
        chunk_tasks.spawn(async move {
            rsplug::perf::incr(rsplug::perf::PerfOp::GraphqlRequest);
            let mut attempt = 0;
            let result = loop {
                let result = network
                    .run(
                        "api.github.com",
                        rsplug::util::github::resolve_graphql_chunk(
                            client.clone(),
                            token_owned.clone(),
                            chunk.clone(),
                        ),
                    )
                    .await;
                match result {
                    Err(err) => match rsplug::util::github::api_error_policy(&err, attempt, 2) {
                        rsplug::util::github::ApiFallbackPolicy::Retry => {
                            tokio::time::sleep(rsplug::util::github::transient_backoff(attempt))
                                .await;
                            attempt += 1;
                        }
                        rsplug::util::github::ApiFallbackPolicy::RateLimited => {
                            breaker.trip();
                            break Err(err);
                        }
                        rsplug::util::github::ApiFallbackPolicy::GiveUp => break Err(err),
                    },
                    Ok(value) => break Ok(value),
                }
            };
            // A terminal GraphQL failure is a shared API decision: bounded Git
            // fallback handles all affected repositories instead of each one
            // reopening REST independently. Rate limits take this path too.
            if result.is_err() {
                breaker.trip();
            }
            (result, chunk_canonicals)
        });
    }
}

/// ノードが LATE fan-out 可能（finalized + EARLY 完了 + 依存 LATE 完了）なら load_late タスクを spawn。
fn try_schedule_late(
    nodes: &mut [NodeState],
    load_tasks: &mut tokio::task::JoinSet<LoadDone>,
    ctx: &LoadCtx,
    idx: usize,
) {
    let Some(state) = nodes.get_mut(idx) else {
        return;
    };
    // FACT 2 の核心: finalized（resolve 確定）でなければ LATE しない。
    if !state.finalized || state.pending_deps != 0 || state.plugin.is_none() {
        return;
    }
    let Some(EarlySlot::Done(early)) = state.early.take() else {
        return;
    };
    let plugin = state.plugin.take().expect("checked above");
    let ctx2 = ctx.clone();
    load_tasks.spawn(async move {
        let outcome = run_load_late(plugin, early, &ctx2)
            .await
            .map(|(loaded, canon_to_remove)| LoadPayload {
                loaded,
                canon_to_remove,
            });
        LoadDone { idx, outcome }
    });
}

/// ノードを EARLY で終了させ、依存元の LATE ゲートを進める。
///
/// `Skipped` と EARLY エラーはどちらもこのノードに LATE が無い終端状態である。resolved
/// Plugin や EARLY slot を残すと、タスクが全て終わった後に scheduler が未処理ノードとして
/// 誤認する。promotion 前に EARLY が完了した場合にも同じ処理を使う。
fn finish_node_early(
    nodes: &mut [NodeState],
    load_tasks: &mut tokio::task::JoinSet<LoadDone>,
    ctx: &LoadCtx,
    finished: &mut Vec<(usize, LoadOutcome)>,
    idx: usize,
    outcome: LoadOutcome,
) {
    finished.push((idx, outcome));
    nodes[idx].plugin = None;
    nodes[idx].early = None;
    let dependents = std::mem::take(&mut nodes[idx].dependents);
    for dep_idx in dependents {
        if nodes[dep_idx].pending_deps > 0 {
            nodes[dep_idx].pending_deps -= 1;
        }
        try_schedule_late(nodes, load_tasks, ctx, dep_idx);
    }
}

/// per-TOML パース結果をスケジューラへ流すイベント。
enum SchedEvent {
    /// TOML 1 ファイルのパース完了。`index` は `config_paths.sort()` 後の位置。
    Parsed {
        index: usize,
        config: rsplug::Config,
    },
    /// パースフェーズ全体の完了（全TOML揃い = `total`/order 確定）。
    ParsePhaseDone { total: usize },
    /// パース中のエラー（ConfigRead/Parse）。即時終了する。
    ParseError(Error),
}

/// load fan-out を統括するスケジューラ（2相 EARLY/LATE + BFS 依存スケジューリング）。
///
/// EARLY 相（fetch/materialize）は rev 解決直後に開始し、LATE 相（BUILD/assemble）は
/// resolve() 完了（`finalized`）+ 依存 LATE 完了後に実行する。これにより:
/// - FACT 1: fetch/materialize は依存情報不要なので EARLY で並列実行。
/// - FACT 2: order/lazy_type は resolve() で確定後にしか load_late に渡らない（plugin_id 安定性）。
/// - build-runtimepath race: LATE(build) は依存先の LATE 完了を待つ（`pending_deps`）。
///
/// 本段階では GraphQL 衝突解決・conflict 検出は ParsePhaseDone に留める（per-TOML ストリーミングは
/// 次段階）。最終出力（pack/lock）は LoadedPlugin の Ord と merge() の決定的ソートが
/// fan-out 順序に依存しないため byte-identical。
struct LoadScheduler {
    parse_rx: tokio::sync::mpsc::UnboundedReceiver<SchedEvent>,
    ctx: LoadCtx,
    token: Option<Arc<str>>,
    do_graphql: bool,
}

async fn run_load_scheduler(
    parse_rx: tokio::sync::mpsc::UnboundedReceiver<SchedEvent>,
    ctx: LoadCtx,
    token: Option<Arc<str>>,
    do_graphql: bool,
) -> Result<
    (
        BinaryHeap<rsplug::LoadedPlugin>,
        Vec<(String, String)>,
        Vec<String>,
        Vec<u8>,
    ),
    Error,
> {
    LoadScheduler {
        parse_rx,
        ctx,
        token,
        do_graphql,
    }
    .run()
    .await
}

impl LoadScheduler {
    /// Catalog phase: inspect the run-scoped repository catalog under a small
    /// local-I/O budget before deciding whether GraphQL resolution is needed.
    async fn catalog(job: CatalogJob) -> CatalogDone {
        let CatalogJob {
            io,
            catalogs,
            repo_root,
            id,
            canonical,
            owner,
            repo,
            rev,
            install,
            update,
        } = job;
        let _permit = io.acquire_owned().await.expect("catalog semaphore");
        let installed = catalogs.is_installed(repo_root, canonical.clone()).await;
        CatalogDone {
            id,
            canonical,
            owner,
            repo,
            rev,
            installed,
            install,
            update,
        }
    }

    /// EARLY phase boundary: resolution has supplied a revision, so repository
    /// acquisition/materialization can fan out independently of the DAG.
    fn early(
        nodes: &mut [NodeState],
        early_tasks: &mut tokio::task::JoinSet<EarlyDone>,
        ctx: &LoadCtx,
        idx: usize,
    ) {
        try_schedule_early(nodes, early_tasks, ctx, idx);
    }

    /// EARLY phase boundary for entries that are still awaiting promotion.
    fn early_staged(
        staging: &mut HashMap<String, StagedEarly>,
        early_tasks: &mut tokio::task::JoinSet<EarlyDone>,
        ctx: &LoadCtx,
        id: &str,
    ) {
        try_schedule_staged_early(staging, early_tasks, ctx, id);
    }

    /// LATE phase boundary: build/assembly is released only after dependency
    /// completion and resolved plugin metadata are available.
    fn late(
        nodes: &mut [NodeState],
        load_tasks: &mut tokio::task::JoinSet<LoadDone>,
        ctx: &LoadCtx,
        idx: usize,
    ) {
        try_schedule_late(nodes, load_tasks, ctx, idx);
    }

    /// GraphQL phase boundary. The implementation owns chunk sizing and the
    /// bounded in-flight window; callers only request a rolling or final flush.
    fn graphql(
        batch: &mut Vec<rsplug::util::github::GithubRev>,
        chunk_tasks: &mut tokio::task::JoinSet<GraphqlChunkResult>,
        network: &adaptive_semaphore::NetworkLimits,
        breaker: &Arc<rsplug::util::github::CircuitBreaker>,
        http_client: &reqwest::Client,
        token: &str,
        all: bool,
    ) {
        flush_graphql_chunks(
            batch,
            chunk_tasks,
            network,
            breaker,
            http_client,
            token,
            all,
        );
    }

    async fn run(
        self,
    ) -> Result<
        (
            BinaryHeap<rsplug::LoadedPlugin>,
            Vec<(String, String)>,
            Vec<String>,
            Vec<u8>,
        ),
        Error,
    > {
        let Self {
            mut parse_rx,
            ctx,
            token,
            do_graphql,
        } = self;
        use tokio::task::JoinSet;

        let token_str = token.as_deref().unwrap_or("").to_string();
        let mut configs: HashMap<usize, rsplug::Config> = HashMap::new();
        let mut parse_done = false;
        let mut inputs = None;
        let mut early_tasks: JoinSet<EarlyDone> = JoinSet::new();
        let mut load_tasks: JoinSet<LoadDone> = JoinSet::new();
        let mut chunk_tasks: JoinSet<GraphqlChunkResult> = JoinSet::new();
        let mut catalog_tasks: JoinSet<CatalogDone> = JoinSet::new();
        // Catalog resolution is local filesystem I/O. Bound it without blocking
        // the scheduler's parse and GraphQL event loop.
        let catalog_io = Arc::new(tokio::sync::Semaphore::new(8));
        let mut finished: Vec<(usize, LoadOutcome)> = Vec::new();
        // ノード index → 依存先ノード index（#84: Lua モジュールのトリガーを依存先へ伝える）。
        let mut node_depends: Vec<Vec<usize>> = Vec::new();
        let mut nodes: Vec<NodeState> = Vec::new();
        // pre-ParsePhaseDone の staging（id-keyed）と conflict 検出表。両方 loop scope。
        let mut staging: HashMap<String, StagedEarly> = HashMap::new();
        let mut seen_rev: HashMap<String, Option<Arc<str>>> = HashMap::new();
        // canonical → EARLY キー群（GraphQL chunk 完了で routing）。pre/post promotion 両対応。
        let mut canonical_to_keys: HashMap<String, Vec<EarlyKey>> = HashMap::new();
        // rolling GraphQL batch（25 到達ごとに flush、残りは ParsePhaseDone で）。
        let mut graphql_batch: Vec<rsplug::util::github::GithubRev> = Vec::new();
        let mut graphql_seen: HashSet<(String, Option<String>)> = HashSet::new();
        // promotion（ParsePhaseDone）で id → node index を記録。in-flight EARLY の再 routing 用。
        let mut staged_id_to_node_idx: HashMap<String, usize> = HashMap::new();
        let mut graphql_total = 0usize;
        let mut graphql_resolved = 0usize;
        let mut graphql_progress_sent = false;

        loop {
            tokio::select! {
                ev = parse_rx.recv(), if !parse_done => match ev {
                    Some(SchedEvent::Parsed { index, config }) => {
                        // config.plugins を到着順で staging に積み、EARLY を即時 kick する。
                        // config 自体は merge 用に保持（Plugin::new(merged) のため）。
                        for pc in &config.plugins {
                            let id = pc.compute_internal_id();
                            // conflict 検出（同一 canonical・異 rev）→ 即エラー。
                            if let Some(repo) = pc.cache.repo.as_ref() {
                                let canonical = repo.canonical();
                                let rev = repo.rev();
                                match seen_rev.get(&canonical) {
                                    Some(existing) if *existing != rev => {
                                        return Err(Error::ConflictingRevisions {
                                            canonical,
                                            rev_a: existing.clone(),
                                            rev_b: rev,
                                        });
                                    }
                                    None => {
                                        seen_rev.insert(canonical, rev);
                                    }
                                    _ => {}
                                }
                            }
                            let dummy = rsplug::Plugin::from_config(pc.clone());
                            // rev 決定（conflict は存在し得ない）。決定木は旧 ParsePhaseDone と同一。
                            let rev = match pc.cache.repo.as_ref() {
                                None => Some(LoadRev::Auto),
                                Some(repo) => {
                                    let canonical = repo.canonical();
                                    let repo_rev = repo.rev();
                                    if ctx.mode.locked() || !do_graphql {
                                        Some(LoadRev::Auto)
                                    } else if repo_rev
                                        .as_deref()
                                        .is_some_and(rsplug::util::github::is_full_hex_hash)
                                    {
                                        Some(LoadRev::Resolved(repo_rev))
                                    } else if repo.is_github_https()
                                        && !repo_rev.as_deref().is_some_and(|r| r.contains('*'))
                                        && let Some((owner, rname)) =
                                            rsplug::util::github::parse_github_url(&repo.url())
                                    {
                                        if ctx.mode.update() || ctx.mode.install() {
                                            catalog_tasks.spawn(Self::catalog(CatalogJob {
                                                io: Arc::clone(&catalog_io),
                                                catalogs: Arc::clone(&ctx.catalogs),
                                                repo_root: ctx.cache_dir.join(repo.default_cachedir()),
                                                id: id.clone(),
                                                canonical: canonical.clone(),
                                                owner: owner.to_string(),
                                                repo: rname.to_string(),
                                                rev: repo_rev.clone(),
                                                install: ctx.mode.install(),
                                                update: ctx.mode.update(),
                                            }));
                                            None
                                        } else {
                                            let request_key = (
                                                canonical.clone(),
                                                repo_rev.as_deref().map(ToString::to_string),
                                            );
                                            if graphql_seen.insert(request_key) {
                                                graphql_batch.push(rsplug::util::github::GithubRev {
                                                    owner,
                                                    repo: rname,
                                                    rev: repo_rev.as_deref().map(ToString::to_string),
                                                });
                                            }
                                            graphql_total += 1;
                                            canonical_to_keys
                                                .entry(canonical)
                                                .or_default()
                                                .push(EarlyKey::Staged(id.clone()));
                                            Self::graphql(
                                                &mut graphql_batch,
                                                &mut chunk_tasks,
                                                &ctx.network,
                                                &ctx.breaker,
                                                &ctx.http_client,
                                                &token_str,
                                                false,
                                            );
                                            None
                                        }
                                    } else {
                                        Some(LoadRev::Resolved(None))
                                    }
                                }
                            };
                            let should_schedule = rev.is_some();
                            staging.insert(
                                id.clone(),
                                StagedEarly {
                                    plugin: Some(dummy),
                                    state: StagedState::Pending,
                                    rev,
                                },
                            );
                            if should_schedule {
                                Self::early_staged(&mut staging, &mut early_tasks, &ctx, &id);
                            }
                        }
                        configs.insert(index, config);
                    }
                    Some(SchedEvent::ParsePhaseDone { total: t }) => {
                        parse_done = true;
                        let merged: rsplug::Config = (0..t)
                            .map(|i| configs.remove(&i).expect("parsed config"))
                            .collect::<Vec<_>>()
                            .into_iter()
                            .sum();
                        inputs = Some(merged.clone());
                        let plugins: Vec<rsplug::Plugin> = rsplug::Plugin::new(merged)?.collect();
                        msg(Message::LoadBegin {
                            total: plugins.len(),
                        });

                        // BFS ノード表を構築。finalized=true（resolve 完了済み = order/lazy_type 確定）。
                        nodes = (0..plugins.len())
                            .map(|_| NodeState {
                                plugin: None,
                                rev: None,
                                early: None,
                                finalized: true,
                                pending_deps: 0,
                                dependents: Vec::new(),
                            })
                            .collect();
                        let mut id_to_index: HashMap<String, usize> = HashMap::new();
                        for (idx, p) in plugins.iter().enumerate() {
                            id_to_index.insert(p.id.clone(), idx);
                        }
                        for (idx, p) in plugins.iter().enumerate() {
                            let mut dep_indices: Vec<usize> = p
                                .depends
                                .iter()
                                .filter_map(|d| id_to_index.get(d).copied())
                                .filter(|&di| di != idx)
                                .collect();
                            dep_indices.sort_unstable();
                            dep_indices.dedup();
                            nodes[idx].pending_deps = dep_indices.len();
                            for di in &dep_indices {
                                nodes[*di].dependents.push(idx);
                            }
                            node_depends.push(dep_indices);
                        }

                        // promotion: staging（dummy Plugin + EARLY 状態）を resolved Plugin の
                        // ノードへ持ち込む。EARLY が Done なら nodes[idx].early へ、InFlight なら
                        // staged_id_to_node_idx に記録（EARLY-done で routing）、Pending（rev 待ち）
                        // は rev=None のまま（GraphQL chunk 完了で try_schedule_early）。
                        for (idx, p) in plugins.into_iter().enumerate() {
                            let id = p.id.clone();
                            nodes[idx].plugin = Some(p);
                            if let Some(mut staged) = staging.remove(&id) {
                                staged_id_to_node_idx.insert(id, idx);
                                nodes[idx].rev = staged.rev.take();
                                match staged.state {
                                    StagedState::Done(Ok((early, repo_canon))) => match early {
                                        rsplug::EarlyOutcome::Skipped => {
                                            finish_node_early(
                                                &mut nodes,
                                                &mut load_tasks,
                                                &ctx,
                                                &mut finished,
                                                idx,
                                                Ok((None, repo_canon)),
                                            );
                                        }
                                        early => {
                                            nodes[idx].early = Some(EarlySlot::Done(early));
                                        }
                                    },
                                    StagedState::Done(Err(e)) => {
                                        finish_node_early(
                                            &mut nodes,
                                            &mut load_tasks,
                                            &ctx,
                                            &mut finished,
                                            idx,
                                            Err(e),
                                        );
                                    }
                                    StagedState::InFlight => {
                                        // EARLY-done で nodes[idx] へ routing（staged_id_to_node_idx 経由）。
                                    }
                                    StagedState::Pending => {
                                        // rev 待ち（GraphQL pending）。try_schedule_early で処理（rev 設定後）。
                                    }
                                }
                                // staged.plugin（dummy）が残れば破棄（LATE は resolved Plugin を使う）。
                            }
                        }

                        // 残り GraphQL batch を flush（25 未満の端数）。
                        Self::graphql(
                            &mut graphql_batch,
                            &mut chunk_tasks,
                            &ctx.network,
                            &ctx.breaker,
                            &ctx.http_client,
                            &token_str,
                            true,
                        );
                        if graphql_total > 0 && !graphql_progress_sent {
                            msg(Message::GraphQLResolveProgress {
                                resolved: graphql_resolved,
                                total: graphql_total,
                            });
                            graphql_progress_sent = true;
                        }

                        // rev 確定済みノードを EARLY fan-out し、LATE gate を評価。
                        for idx in 0..nodes.len() {
                            Self::early(&mut nodes, &mut early_tasks, &ctx, idx);
                            Self::late(&mut nodes, &mut load_tasks, &ctx, idx);
                        }
                    }
                    Some(SchedEvent::ParseError(e)) => return Err(e),
                    None => {
                        // parse 生産者が ParsePhaseDone を送る前にチャネルを閉じた（異常）。
                        if !parse_done {
                            return Err(Error::Io(std::io::Error::other(
                                "parse producer closed before ParsePhaseDone",
                            )));
                        }
                    }
                },
                Some(jr) = early_tasks.join_next(), if !early_tasks.is_empty() => {
                    let EarlyDone {
                        key,
                        plugin,
                        outcome,
                    } = jr.map_err(|e| {
                        Error::Io(std::io::Error::other(format!("early load task panicked: {e}")))
                    })?;
                    match key {
                        EarlyKey::Node(idx) => {
                            // 既存ロジック。plugin（resolved）を nodes[idx] に戻す。
                            match outcome {
                                // EARLY エラー: finished へ。依存の pending_deps を進める。
                                Err(e) => {
                                    finish_node_early(
                                        &mut nodes,
                                        &mut load_tasks,
                                        &ctx,
                                        &mut finished,
                                        idx,
                                        Err(e),
                                    );
                                }
                                // Skipped（未インストール等）: finished へ Ok(None) + canon_to_remove。
                                Ok((rsplug::EarlyOutcome::Skipped, repo_canon)) => {
                                    finish_node_early(
                                        &mut nodes,
                                        &mut load_tasks,
                                        &ctx,
                                        &mut finished,
                                        idx,
                                        Ok((None, repo_canon)),
                                    );
                                }
                                // ScriptOnly / Materialized: LATE 相へ。plugin と early を nodes へ戻す。
                                Ok((early, _repo_canon)) => {
                                    nodes[idx].plugin = Some(plugin);
                                    nodes[idx].early = Some(EarlySlot::Done(early));
                                    Self::late(&mut nodes, &mut load_tasks, &ctx, idx);
                                }
                            }
                        }
                        EarlyKey::Staged(id) => {
                            // promotion 済み（in-flight だった）なら nodes[idx] へ routing。
                            // まだ promotion 前なら staging に Done を格納（promotion で nodes へ）。
                            if let Some(&idx) = staged_id_to_node_idx.get(&id) {
                                match outcome {
                                    Err(e) => {
                                        finish_node_early(
                                            &mut nodes,
                                            &mut load_tasks,
                                            &ctx,
                                            &mut finished,
                                            idx,
                                            Err(e),
                                        );
                                    }
                                    Ok((rsplug::EarlyOutcome::Skipped, repo_canon)) => {
                                        finish_node_early(
                                            &mut nodes,
                                            &mut load_tasks,
                                            &ctx,
                                            &mut finished,
                                            idx,
                                            Ok((None, repo_canon)),
                                        );
                                    }
                                    Ok((early, _)) => {
                                        // nodes[idx].plugin は resolved（promotion 済み）。dummy は破棄。
                                        nodes[idx].early = Some(EarlySlot::Done(early));
                                        Self::late(&mut nodes, &mut load_tasks, &ctx, idx);
                                    }
                                }
                                drop(plugin);
                            } else if let Some(staged) = staging.get_mut(&id) {
                                staged.state = StagedState::Done(outcome);
                                drop(plugin);
                            } else {
                                drop(plugin);
                            }
                        }
                    }
                }
                Some(jr) = load_tasks.join_next(), if !load_tasks.is_empty() => {
                    let LoadDone { idx, outcome } = jr.map_err(|e| {
                        Error::Io(std::io::Error::other(format!("load task panicked: {e}")))
                    })?;
                    // LATE 完了（成功/エラー問わず）を格納し、依存元の pending_deps を進める。
                    finished.push((idx, outcome.map(|p| (p.loaded, p.canon_to_remove))));
                    let dependents = std::mem::take(&mut nodes[idx].dependents);
                    for dep_idx in dependents {
                        if nodes[dep_idx].pending_deps > 0 {
                            nodes[dep_idx].pending_deps -= 1;
                        }
                        Self::late(&mut nodes, &mut load_tasks, &ctx, dep_idx);
                    }
                }
                Some(jr) = chunk_tasks.join_next(), if !chunk_tasks.is_empty() => {
                    let (result, chunk_canonicals) = match jr {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!(
                                "[rsplug] GraphQL chunk join error: {e}; affected plugins fall back to per-repo"
                            );
                            // A task panic must not strand the staged keys forever.  The
                            // normal task cannot panic, but route this defensively as a
                            // transient shared failure if JoinSet reports one.
                            (Err(rsplug::util::github::ApiError::Transient), Vec::new())
                        }
                    };
                    let err_reason = match &result {
                        Ok(_) => None,
                        Err(rsplug::util::github::ApiError::RateLimited) => {
                            Some("rate-limited".to_string())
                        }
                        Err(err) => Some(format!("{err:?}")),
                    };
                    let oid_map = result.unwrap_or_default();
                    let chunk_size = chunk_canonicals.len();
                    for canon in &chunk_canonicals {
                        let oid = if err_reason.is_some() {
                            None
                        } else {
                            let rest = canon.strip_prefix("github.com/").unwrap_or(canon);
                            let mut parts = rest.split('/');
                            let owner = parts.next().unwrap_or("");
                            let repo = parts.next().unwrap_or("");
                            oid_map
                                .get(&(owner.to_string(), repo.to_string()))
                                .cloned()
                                .flatten()
                                .map(Arc::<str>::from)
                        };
                        // 該当キー（Node/Staged）の rev を確定し、EARLY fan-out。
                        if let Some(keys) = canonical_to_keys.remove(canon) {
                            for key in keys {
                                match key {
                                    EarlyKey::Node(idx) => {
                                        nodes[idx].rev = Some(LoadRev::Resolved(oid.clone()));
                                        Self::early(&mut nodes, &mut early_tasks, &ctx, idx);
                                    }
                                    EarlyKey::Staged(id) => {
                                        if let Some(&idx) = staged_id_to_node_idx.get(&id) {
                                            // promotion 済み。nodes へ。
                                            nodes[idx].rev = Some(LoadRev::Resolved(oid.clone()));
                                            Self::early(
                                                &mut nodes,
                                                &mut early_tasks,
                                                &ctx,
                                                idx,
                                            );
                                        } else if let Some(staged) = staging.get_mut(&id) {
                                            // promotion 前。staging へ。
                                            staged.rev = Some(LoadRev::Resolved(oid.clone()));
                                            Self::early_staged(
                                                &mut staging,
                                                &mut early_tasks,
                                                &ctx,
                                                &id,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // ParsePhaseDone may have filled a final chunk while the bounded
                    // task window was full.  Refill the window whenever one task
                    // completes, otherwise those queued requests would never run.
                    if parse_done {
                        Self::graphql(
                            &mut graphql_batch,
                            &mut chunk_tasks,
                            &ctx.network,
                            &ctx.breaker,
                            &ctx.http_client,
                            &token_str,
                            true,
                        );
                    }
                    if let Some(reason) = err_reason {
                        msg(Message::GraphQLBatchFailed { reason });
                    }
                    graphql_resolved += chunk_size;
                    if graphql_total > 0 && graphql_progress_sent {
                        msg(Message::GraphQLResolveProgress {
                            resolved: graphql_resolved,
                            total: graphql_total,
                        });
                    }
                }
                Some(jr) = catalog_tasks.join_next(), if !catalog_tasks.is_empty() => {
                    let done = jr.map_err(|e| {
                        Error::Io(std::io::Error::other(format!("catalog task panicked: {e}")))
                    })?;
                    if should_resolve_graphql(done.install, done.update, done.installed) {
                        graphql_batch.push(rsplug::util::github::GithubRev {
                            owner: done.owner,
                            repo: done.repo,
                            rev: done.rev.as_deref().map(ToString::to_string),
                        });
                        graphql_total += 1;
                        canonical_to_keys
                            .entry(done.canonical)
                            .or_default()
                            .push(EarlyKey::Staged(done.id));
                        Self::graphql(
                            &mut graphql_batch,
                            &mut chunk_tasks,
                            &ctx.network,
                            &ctx.breaker,
                            &ctx.http_client,
                            &token_str,
                            false,
                        );
                    } else if let Some(staged) = staging.get_mut(&done.id) {
                        staged.rev = Some(LoadRev::Auto);
                        Self::early_staged(&mut staging, &mut early_tasks, &ctx, &done.id);
                    } else if let Some(&idx) = staged_id_to_node_idx.get(&done.id) {
                        nodes[idx].rev = Some(LoadRev::Auto);
                        Self::early(&mut nodes, &mut early_tasks, &ctx, idx);
                    }
                }
                else => {
                    // parse 完了 + 全 chunk/EARLY/LATE 完了。
                    // staging が残っていれば promotion 忘れ（論理バグ）。
                    if !staging.is_empty() {
                        return Err(Error::Io(std::io::Error::other(
                            "scheduler shutdown with unpromoted staging entries",
                        )));
                    }
                    // rev 未確定（chunk panic 等）のノードを救済: per-repo fallback で EARLY。
                    let mut rescued = false;
                    for idx in 0..nodes.len() {
                        if nodes[idx].rev.is_none()
                            && nodes[idx].plugin.is_some()
                            && nodes[idx].early.is_none()
                        {
                            nodes[idx].rev = Some(LoadRev::Resolved(None));
                            Self::early(&mut nodes, &mut early_tasks, &ctx, idx);
                            rescued = true;
                        }
                    }
                    if !rescued {
                        // 依存グラフは DAG（try_dag で循環検出済み）なので、全 chunk/EARLY/LATE
                        // 完了後に未処理が残ることは理論上ない。残っていればデッドロック。
                        for state in &nodes {
                            if state.plugin.is_some() || state.early.is_some() {
                                return Err(Error::Io(std::io::Error::other(
                                    "scheduler deadlock: plugin never became ready",
                                )));
                            }
                        }
                        break;
                    }
                }
            }
        }
        msg(Message::LoadDone);
        let (mut loaded, lock_infos, remove_canons) = finished
            .into_iter()
            .try_fold(
                (Vec::new(), Vec::new(), Vec::new()),
                |(mut plugins, mut locks, mut remove_canons), (idx, res)| {
                    let (result, canon_to_remove) = res?;
                    if let Some((loaded, lock_info)) = result {
                        plugins.push((idx, loaded));
                        if let Some(lock_info) = lock_info {
                            locks.push(lock_info);
                        }
                    }
                    if let Some(canon) = canon_to_remove {
                        remove_canons.push(canon);
                    }
                    Ok::<_, Box<Error>>((plugins, locks, remove_canons))
                },
            )
            .map_err(|e| *e)?;
        rsplug::propagate_lua_module_triggers(&mut loaded, &node_depends);
        let plugins: BinaryHeap<rsplug::LoadedPlugin> =
            loaded.into_iter().map(|(_, plugin)| plugin).collect();
        let inputs =
            rsplug::selection::encode(inputs.expect("complete parse"), &ctx.catalogs).await?;
        Ok((plugins, lock_infos, remove_canons, inputs))
    }
}

static DEFAULT_APP_DIR: Lazy<PathBuf> = Lazy::new(|| {
    let homedir = std::env::home_dir().expect("Failed to get home directory");
    let cachedir = homedir.join(".cache");
    cachedir.join("rsplug")
});

static DEFAULT_REPOCACHE_DIR: Lazy<PathBuf> = Lazy::new(|| DEFAULT_APP_DIR.join("repos"));

#[derive(Debug, thiserror::Error)]
#[error("{}", format_toml_parse_error(path, input, source))]
struct ConfigParseError {
    source: toml::de::Error,
    path: PathBuf,
    input: String,
}

#[derive(Debug, thiserror::Error)]
enum Error {
    // The blocking parser already boxes this diagnostic. Keep it boxed so
    // unrelated scheduler results do not carry space for the whole payload.
    #[error(transparent)]
    Parse(#[from] Box<ConfigParseError>),
    #[error("failed to read config {}: {source}", path.display())]
    ConfigRead {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Usage(#[from] usage_docs::error::UsageErr),
    #[error(
        "could not detect a supported shell from $SHELL{}; pass one explicitly: bash, zsh, fish, nu, or powershell",
        shell.as_deref().map(|value| format!("={value}")).unwrap_or_default()
    )]
    CompletionShellDetection { shell: Option<String> },
    #[error(transparent)]
    Rsplug(#[from] rsplug::Error),
    /// 同一 canonical リポジトリに複数の異なる rev が指定された（設定ミス）。
    /// conflict は存在し得ないことが、到着順ストリーミングで rev を確定できる根拠（Step 4）。
    #[error("Conflicting revisions for {canonical}: {rev_a:?} vs {rev_b:?}")]
    ConflictingRevisions {
        canonical: String,
        rev_a: Option<Arc<str>>,
        rev_b: Option<Arc<str>>,
    },
}

fn format_toml_parse_error(
    path: &std::path::Path,
    input: &str,
    source: &toml::de::Error,
) -> String {
    let Some(orig_span) = source.span() else {
        return format!(
            "failed to parse config {}: {}",
            path.display(),
            source.message()
        );
    };
    // ponytail: `toml` reports the enclosing table-header span for any error
    // inside a table. Narrow to the actual offending field where possible.
    let span = refine_parse_error_span(input, orig_span.clone()).unwrap_or(orig_span);
    let (line_no, col_no, line_start, line_end) = line_info(input, span.start);
    let line = &input[line_start..line_end];
    let span_start_col = span.start.saturating_sub(line_start) + 1;
    let span_end_col = span
        .end
        .min(line_end)
        .saturating_sub(line_start)
        .max(span_start_col);
    let caret_len = span_end_col.saturating_sub(span_start_col).max(1);
    let gutter = style("|").blue();
    let line_no_styled = style(format!("{line_no:>2}")).blue();
    let caret_msg = format!(
        "{} {}",
        style("^".repeat(caret_len)).red().bold(),
        source.message()
    );
    format!(
        "failed to parse config\n {} {}:{}:{}\n   {}\n{} {} {}\n   {} {}{}",
        style("-->").blue(),
        path.display(),
        line_no,
        col_no,
        gutter,
        line_no_styled,
        gutter,
        highlight_toml_line(line, span_start_col, span_end_col),
        gutter,
        " ".repeat(span_start_col.saturating_sub(1)),
        caret_msg,
    )
}

/// The `toml` crate reports the enclosing table-header span (e.g. `[[plugins]]`)
/// for *any* error inside that table, so the caret points at the header instead
/// of the bad value. Re-parse with `toml_edit` (which keeps per-value spans) and
/// isolate which field actually fails.
///
/// `repo` is the only required field of a plugin entry. We test it alone first;
/// if it parses, we probe every other value-typed field against a known-valid
/// repo. Works for both serde type errors and custom `RepoSource` errors.
fn refine_parse_error_span(
    input: &str,
    header_span: std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    let doc = toml_edit::Document::parse(input).ok()?;
    let plugins = doc.get("plugins")?.as_array_of_tables()?;
    let entry = plugins
        .iter()
        .find(|t| t.span() == Some(header_span.clone()))?;

    // (key, raw value text, value span) for each value-typed field.
    let fields: Vec<(&str, &str, std::ops::Range<usize>)> = entry
        .iter()
        .filter_map(|(key, item)| {
            let span = item.as_value()?.span()?;
            Some((key, &input[span.start..span.end], span))
        })
        .collect();

    let (_, repo_text, repo_span) = fields.iter().find(|(k, _, _)| *k == "repo")?;
    let base = format!("[[plugins]]\nrepo = {}\n", repo_text);

    if toml::from_str::<rsplug::Config>(&base).is_err() {
        return Some(repo_span.clone());
    }
    for (key, text, span) in &fields {
        if *key == "repo" {
            continue;
        }
        let probe = format!("{}{} = {}\n", base, key, text);
        if toml::from_str::<rsplug::Config>(&probe).is_err() {
            return Some(span.clone());
        }
    }
    None
}

fn line_info(input: &str, offset: usize) -> (usize, usize, usize, usize) {
    let mut line_no = 1;
    let mut line_start = 0;
    for (idx, ch) in input.char_indices() {
        if idx >= offset {
            break;
        }
        if ch == '\n' {
            line_no += 1;
            line_start = idx + 1;
        }
    }
    let line_end = input[line_start..]
        .find('\n')
        .map(|idx| line_start + idx)
        .unwrap_or(input.len());
    (
        line_no,
        offset.saturating_sub(line_start) + 1,
        line_start,
        line_end,
    )
}

fn highlight_toml_line(line: &str, span_start_col: usize, span_end_col: usize) -> String {
    let span_start = span_start_col.saturating_sub(1).min(line.len());
    let span_end = span_end_col.min(line.len());
    let mut rendered = String::new();
    rendered.push_str(&line[..span_start]);
    rendered.push_str(&style(&line[span_start..span_end]).red().bold().to_string());
    rendered.push_str(&line[span_end..]);
    rendered
}

#[tokio::main]
async fn main() {
    if let Err(e) = app().await {
        msg(Message::Error(e.into()));
        close(1).await;
    }
    close(0).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_example_toml_parses() {
        let config = toml::from_str::<rsplug::Config>(include_str!("../../../example.toml"))
            .expect("example.toml must remain valid configuration");
        assert!(!config.plugins.is_empty());
    }

    #[test]
    fn parse_error_span_points_at_offending_value_not_header() {
        let cases: &[(&str, &str, &str)] = &[
            // input, expected snippet line, exact offending token
            ("[[plugins]]\nrepo = 1 #\"x\"\n", "repo = 1", "1"),
            (
                "[[plugins]]\nrepo = \"badformat\"\n",
                "\"badformat\"",
                "\"badformat\"",
            ),
            (
                "[[plugins]]\nrepo = \"owner/x\"\non_ft = 7\n",
                "on_ft = 7",
                "7",
            ),
        ];
        for (input, want_line, want_token) in cases {
            let err = match toml::from_str::<rsplug::Config>(input) {
                Ok(_) => panic!("expected parse error for {input:?}"),
                Err(e) => e,
            };
            let refined = refine_parse_error_span(input, err.span().unwrap());
            let span = refined.expect("span should be refined");
            let bad = &input[span.start..span.end];
            assert_eq!(bad, *want_token, "for {input:?}");
            let rendered = format_toml_parse_error(std::path::Path::new("x"), input, &err);
            // Colorization is TTY-dependent (console emits ANSI under a terminal or
            // CLICOLOR_FORCE); assert against the plain-text structure only.
            let rendered = console::strip_ansi_codes(&rendered);
            assert!(
                rendered.contains(want_line),
                "missing line {want_line:?} in:\n{rendered}"
            );
            // Header line must NOT be the one carrying the code snippet anymore.
            assert!(
                !rendered.contains(" 1 | [[plugins]]"),
                "still pointing at header:\n{rendered}"
            );
        }
    }

    #[test]
    fn toml_parse_error_format_includes_source_snippet() {
        let input = "[[plugins]]\nrepo = \"owner/plugin\"\nstart = tru\n";
        let err = match toml::from_str::<rsplug::Config>(input) {
            Ok(_) => panic!("expected parse error"),
            Err(err) => err,
        };
        let rendered = format_toml_parse_error(std::path::Path::new("bad.toml"), input, &err);
        // Colorization is TTY-dependent (console emits ANSI under a terminal or
        // CLICOLOR_FORCE); assert against the plain-text structure only.
        let rendered = console::strip_ansi_codes(&rendered);

        assert!(rendered.contains("failed to parse config"));
        assert!(rendered.contains("bad.toml:3:9"));
        assert!(rendered.contains("start = tru"));
        assert!(rendered.contains("^"));
        assert!(rendered.contains("invalid boolean"));

        // ponytail: gutter `|` must align across all lines (lock indent fix).
        for line in rendered.lines() {
            if let Some(pos) = line.find('|') {
                assert_eq!(pos, 3, "gutter pipe misaligned: {line:?}");
            }
        }
    }

    #[test]
    fn graphql_resolution_only_targets_repositories_selected_by_mode() {
        assert!(should_resolve_graphql(true, false, false));
        assert!(!should_resolve_graphql(true, false, true));
        assert!(!should_resolve_graphql(false, true, false));
        assert!(should_resolve_graphql(false, true, true));
        assert!(should_resolve_graphql(true, true, false));
        assert!(should_resolve_graphql(true, true, true));
    }

    /// Step 4: `run_load_scheduler` が Parsed 到着順で EARLY を kick し、ParsePhaseDone
    /// 後に LATE を実行して、正しい LoadedPlugin を生成することを検証する。
    /// script-only プラグイン（repo なし）でネットワーク・キャッシュ不要。
    #[tokio::test]
    async fn run_load_scheduler_streams_script_only_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = LoadCtx {
            mode: RunMode::Refresh,
            locked_map: Arc::new(BTreeMap::new()),
            network: adaptive_semaphore::NetworkLimits::new(
                adaptive_semaphore::AdaptiveSemaphore::new(),
                16,
            ),
            breaker: Arc::new(rsplug::util::github::CircuitBreaker::new()),
            http_client: reqwest::Client::new(),
            cache_dir: tmp.path().to_path_buf(),
            catalogs: Arc::new(rsplug::RepoJobRegistry::new()),
        };
        let (parse_tx, parse_rx) = tokio::sync::mpsc::unbounded_channel::<SchedEvent>();
        let c1: rsplug::Config =
            toml::from_str("[[plugins]]\nlua_start = \"vim.g.a = 1\"").unwrap();
        let c2: rsplug::Config =
            toml::from_str("[[plugins]]\nlua_start = \"vim.g.b = 2\"").unwrap();
        parse_tx
            .send(SchedEvent::Parsed {
                index: 0,
                config: c1,
            })
            .unwrap();
        parse_tx
            .send(SchedEvent::Parsed {
                index: 1,
                config: c2,
            })
            .unwrap();
        parse_tx
            .send(SchedEvent::ParsePhaseDone { total: 2 })
            .unwrap();
        drop(parse_tx);

        let (plugins, _locks, _remove, _) = run_load_scheduler(parse_rx, ctx, None, false)
            .await
            .unwrap();

        // script-only 2個 → 2つの LoadedPlugin（異なる plugin_id）。
        // EARLY（ScriptOnly）→ LATE（assemble）が Parsed 到着順 + ParsePhaseDone promotion
        // で正しく完了した証拠。
        assert_eq!(plugins.len(), 2, "expected 2 loaded plugins");
        let ids: Vec<_> = plugins.iter().map(|p| p.plugin_id()).collect();
        assert_ne!(ids[0], ids[1], "plugin_ids must differ");
    }

    /// Step 4 × Step 2: 依存（depends）のあるプラグインが、streaming と BFS の協調で
    /// デッドロックなく正しくロードされること。child は base に依存し、到着順は逆
    /// （child 先、base 後）。promotion 後の `pending_deps` ゲートが正しく働く証拠。
    #[tokio::test]
    async fn run_load_scheduler_resolves_dependency_with_streaming() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = LoadCtx {
            mode: RunMode::Refresh,
            locked_map: Arc::new(BTreeMap::new()),
            network: adaptive_semaphore::NetworkLimits::new(
                adaptive_semaphore::AdaptiveSemaphore::new(),
                16,
            ),
            breaker: Arc::new(rsplug::util::github::CircuitBreaker::new()),
            http_client: reqwest::Client::new(),
            cache_dir: tmp.path().to_path_buf(),
            catalogs: Arc::new(rsplug::RepoJobRegistry::new()),
        };
        let (parse_tx, parse_rx) = tokio::sync::mpsc::unbounded_channel::<SchedEvent>();
        // 到着順は依存逆順（child → base）。Plugin::resolve が topo 順に並べ直す。
        let child: rsplug::Config = toml::from_str(
            "[[plugins]]\nname = \"child\"\nlua_start = \"vim.g.child = true\"\ndepends = [\"base\"]",
        )
        .unwrap();
        let base: rsplug::Config =
            toml::from_str("[[plugins]]\nname = \"base\"\nlua_start = \"vim.g.base = true\"")
                .unwrap();
        parse_tx
            .send(SchedEvent::Parsed {
                index: 0,
                config: child,
            })
            .unwrap();
        parse_tx
            .send(SchedEvent::Parsed {
                index: 1,
                config: base,
            })
            .unwrap();
        parse_tx
            .send(SchedEvent::ParsePhaseDone { total: 2 })
            .unwrap();
        drop(parse_tx);

        let (plugins, _locks, _remove, _) = run_load_scheduler(parse_rx, ctx, None, false)
            .await
            .unwrap();

        // base と child の2つがデッドロックなくロードされる（依存 LATE 完了ゲート正常）。
        assert_eq!(plugins.len(), 2, "dependency did not resolve cleanly");
        let ids: Vec<_> = plugins.iter().map(|p| p.plugin_id()).collect();
        assert_ne!(ids[0], ids[1], "plugin_ids must differ");
    }

    #[tokio::test]
    async fn run_load_scheduler_skips_all_missing_cached_plugins_without_deadlock() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = LoadCtx {
            mode: RunMode::Refresh,
            locked_map: Arc::new(BTreeMap::new()),
            network: adaptive_semaphore::NetworkLimits::new(
                adaptive_semaphore::AdaptiveSemaphore::new(),
                16,
            ),
            breaker: Arc::new(rsplug::util::github::CircuitBreaker::new()),
            http_client: reqwest::Client::new(),
            cache_dir: tmp.path().to_path_buf(),
            catalogs: Arc::new(rsplug::RepoJobRegistry::new()),
        };
        let (parse_tx, parse_rx) = tokio::sync::mpsc::unbounded_channel::<SchedEvent>();
        let config: rsplug::Config = toml::from_str(
            r#"
            [[plugins]]
            repo = "owner/missing-one"

            [[plugins]]
            repo = "owner/missing-two"

            [[plugins]]
            repo = "owner/missing-three"
            "#,
        )
        .unwrap();
        parse_tx
            .send(SchedEvent::Parsed { index: 0, config })
            .unwrap();
        parse_tx
            .send(SchedEvent::ParsePhaseDone { total: 1 })
            .unwrap();
        drop(parse_tx);

        let (plugins, _locks, mut remove_canons, _) =
            run_load_scheduler(parse_rx, ctx, None, false)
                .await
                .unwrap();

        assert!(plugins.is_empty());
        remove_canons.sort();
        assert_eq!(
            remove_canons,
            vec![
                "github.com/owner/missing-one",
                "github.com/owner/missing-three",
                "github.com/owner/missing-two",
            ]
        );
    }
}
