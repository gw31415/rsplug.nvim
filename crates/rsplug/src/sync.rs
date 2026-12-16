use crate::{
    Args,
    load_scheduler::{SchedEvent, run_load_scheduler},
    log::{Message, msg},
    rsplug::{self, config_walker::ConfigWalker},
    scheduler::{LoadCtx, LoadRev, RunMode},
    toml_error::Error,
};
use once_cell::sync::Lazy;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

pub(super) static DEFAULT_APP_DIR: Lazy<PathBuf> = Lazy::new(|| {
    let homedir = std::env::home_dir().expect("Failed to get home directory");
    let cachedir = homedir.join(".cache");
    cachedir.join("rsplug")
});

static DEFAULT_REPOCACHE_DIR: Lazy<PathBuf> = Lazy::new(|| DEFAULT_APP_DIR.join("repos"));

/// EARLY タスクの識別子。staging 段階（pre-ParsePhaseDone）は id（文字列）、
/// promotion 後（`nodes` 構築後）はノード index。EARLY 完了の routing に使う。
pub(super) enum EarlyKey {
    Node(usize),
    Staged(String),
}

/// staging 段階（pre-ParsePhaseDone）の EARLY 進行状態。
#[allow(clippy::large_enum_variant)]
pub(super) enum StagedState {
    /// rev 待ち等、EARLY 未開始。
    Pending,
    /// EARLY タスク進行中。
    InFlight,
    /// EARLY 完了（成功/エラー）。promotion で `nodes` へ持ち込む。
    Done(Result<(rsplug::EarlyOutcome, Option<String>), Error>),
}

/// pre-ParsePhaseDone のプラグイン staging エントリ（id-keyed）。EARLY を到着順で
/// kick するため、`Plugin::resolve` 前の dummy Plugin を保持する。
pub(super) struct StagedEarly {
    /// dummy Plugin（`Plugin::from_config`）。EARLY kick 時に take。
    pub(super) plugin: Option<rsplug::Plugin>,
    pub(super) state: StagedState,
    /// EARLY ゲート用の rev。`None` = GraphQL chunk 解決待ち。
    pub(super) rev: Option<LoadRev>,
}

/// EARLY 相タスクの完了結果。EARLY 完了後も plugin を戻し、LATE 相へ渡す。
pub(super) struct EarlyDone {
    pub(super) key: EarlyKey,
    pub(super) plugin: rsplug::Plugin,
    pub(super) outcome: Result<(rsplug::EarlyOutcome, Option<String>), Error>,
}

pub(super) struct CatalogDone {
    pub(super) id: String,
    pub(super) canonical: String,
    pub(super) owner: String,
    pub(super) repo: String,
    pub(super) rev: Option<Arc<str>>,
    pub(super) installed: bool,
    pub(super) install: bool,
    pub(super) update: bool,
}

pub(super) struct CatalogJob {
    pub(super) io: Arc<tokio::sync::Semaphore>,
    pub(super) catalogs: Arc<rsplug::RepoJobRegistry>,
    pub(super) repo_root: PathBuf,
    pub(super) id: String,
    pub(super) canonical: String,
    pub(super) owner: String,
    pub(super) repo: String,
    pub(super) rev: Option<Arc<str>>,
    pub(super) install: bool,
    pub(super) update: bool,
}

/// `--install` は未インストール分だけ、`--update` は既存分だけリモート解決する。
/// 両方指定時は両集合が対象になる。
pub(super) fn should_resolve_graphql(install: bool, update: bool, installed: bool) -> bool {
    (update && installed) || (install && !installed)
}

pub(super) async fn synchronize(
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
                    // Error::Parse が大きいので Box に詰める（clippy::result_large_err 回避）。
                    let parsed = tokio::task::spawn_blocking(move || {
                        toml::from_str::<rsplug::Config>(&input).map_err(|source| {
                            Box::new(Error::Parse {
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
                    })?
                    .map_err(|boxed| *boxed)?;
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
    fn graphql_resolution_only_targets_repositories_selected_by_mode() {
        assert!(should_resolve_graphql(true, false, false));
        assert!(!should_resolve_graphql(true, false, true));
        assert!(!should_resolve_graphql(false, true, false));
        assert!(should_resolve_graphql(false, true, true));
        assert!(should_resolve_graphql(true, true, false));
        assert!(should_resolve_graphql(true, true, true));
    }
}
