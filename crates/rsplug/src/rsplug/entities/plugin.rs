use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use dag::{TryDag, iterator::DagIteratorMapFuncArgs};
use git2::Oid;
use once_cell::sync::Lazy;
use regex::Regex;
use sailfish::TemplateSimple;
use serde::{Serialize, Serializer};
use serde_with::DeserializeFromStr;

use super::*;

#[path = "acquisition.rs"]
mod acquisition;
#[path = "assembly.rs"]
mod assembly;
#[path = "build.rs"]
mod build;
#[path = "inventory.rs"]
mod inventory;

/// 設定を構成する基本単位
pub struct Plugin {
    /// `on_source` から参照される設定上の名前
    pub source_name: Option<String>,
    /// 取得元
    pub cache: CacheConfig,
    /// Pluginに対応する読み込みタイプ
    pub lazy_type: LazyType,
    /// セットアップスクリプト
    pub script: SetupScript,
    /// マージ設定
    pub merge: MergeConfig,
    /// `depends` で指定された依存プラグインのキャッシュ相対パス
    pub dependency_cachedirs: Vec<PathBuf>,
    /// マージを許可するかどうか（TOML の `merge` フィールドから設定）
    pub merge_enabled: bool,
    /// DAGトポロジカル順。controlled startup の順序維持に使う。
    pub order: usize,
    /// 内部 id（BFS 依存スケジューリング用）。`plugin_id`（`LoadedPlugin` の Hash）には
    /// 含まれない。`Plugin::new` で `PluginConfig.id` から移行する。`run_load_scheduler`
    /// が fan-out 完了追跡のキーとして使う。
    pub id: String,
    /// 依存先 id リスト（BFS 用）。`plugin_id` には含まれない。
    pub depends: Vec<String>,
}

/// プラグインの取得元
#[derive(DeserializeFromStr, Clone)]
pub enum RepoSource {
    /// GitHub リポジトリ
    GitHub {
        /// リポジトリの所有者
        owner: String,
        /// リポジトリ
        repo: Arc<str>,
        /// リビジョン
        rev: Option<Arc<str>>,
    },
    /// 任意の Git リポジトリ URL
    Git {
        /// リポジトリの URL
        url: Arc<str>,
        /// リビジョン
        rev: Option<Arc<str>>,
    },
}

impl Serialize for RepoSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let s = match self {
            RepoSource::GitHub { owner, repo, rev } => {
                if let Some(r) = rev {
                    format!("{}/{}@{}", owner, repo, r)
                } else {
                    format!("{}/{}", owner, repo)
                }
            }
            RepoSource::Git { url, rev } => {
                if let Some(r) = rev {
                    format!("{}@{}", url, r)
                } else {
                    url.to_string()
                }
            }
        };
        serializer.serialize_str(&s)
    }
}

impl RepoSource {
    /// git url（fetch/tarball/error 表示用の実際 URL）。
    pub fn url(&self) -> String {
        match self {
            RepoSource::GitHub { owner, repo, .. } => util::github::url(owner, repo),
            RepoSource::Git { url, .. } => url.to_string(),
        }
    }

    /// rev（branch/tag/commit/wildcard）。未指定は None（default branch）。
    pub(crate) fn rev(&self) -> Option<Arc<str>> {
        match self {
            RepoSource::GitHub { rev, .. } => rev.clone(),
            RepoSource::Git { rev, .. } => rev.clone(),
        }
    }

    /// Canonical repository identity（PLANS「Model and repository identity」）。
    /// `host[:port]/path` 形式で、host は小文字化、デフォルトポート・userinfo・scheme・
    /// 末尾 `.git` は削除される。GitHub shorthand は `github.com/owner/repo`。
    /// lock key と cache path をこの同一 identity で統一し、表記揺れによる重複を防ぐ。
    pub(crate) fn canonical(&self) -> String {
        match self {
            RepoSource::GitHub { owner, repo, .. } => {
                format!("github.com/{}/{}", owner, repo)
            }
            RepoSource::Git { url, .. } => util::repo::canonicalize_url(url),
        }
    }

    /// Relative to the `repos` cache namespace.
    /// GitHub: `github.com/owner/repo`; URL: `host[:port]/path`。[`canonical`] の PathBuf 版。
    pub(crate) fn default_cachedir(&self) -> PathBuf {
        let mut path = PathBuf::new();
        for comp in self.canonical().split('/').filter(|s| !s.is_empty()) {
            // Windows would interpret a file:///C:/... drive as a new root.
            #[cfg(windows)]
            let comp = comp
                .replace('%', "%25")
                .replace(':', "%3A")
                .replace('\\', "%5C");
            path.push(comp);
        }
        path
    }

    /// token 認証の対象となる GitHub HTTPS URL かどうか。
    /// `GitHub` バリアントは常に true（`github::url()` が HTTPS を生成）。
    /// `Git` バリアントは `https://github.com/` で始まる場合 true。
    pub fn is_github_https(&self) -> bool {
        match self {
            RepoSource::GitHub { .. } => true,
            RepoSource::Git { url, .. } => url.starts_with("https://github.com/"),
        }
    }
}

// 新しい cache layout のパスヘルパ群 (PLANS §5, §15.2)。
// `repos/<repo>/source.git`（fetch 用 object store）と
// `repos/<repo>/worktrees/<snapshot_key>/`（plugin 実体として読む固定 worktree）を基準にする。

/// repo cache の root: `<cache_dir>/<repo.default_cachedir()>`。
pub(super) fn repo_root(cache_dir: &Path, repo: &RepoSource) -> PathBuf {
    cache_dir.join(repo.default_cachedir())
}

/// fetch 対象の Git object store: `<repo_root>/source.git`。
pub(super) fn source_git_dir(repo_root: &Path) -> PathBuf {
    repo_root.join("source.git")
}

/// snapshot worktree の親 directory: `<repo_root>/worktrees`。
pub(super) fn worktrees_dir(repo_root: &Path) -> PathBuf {
    repo_root.join("worktrees")
}

/// plugin 実体として読む固定 worktree: `<repo_root>/worktrees/<snapshot_key>`。
pub(super) fn snapshot_root(repo_root: &Path, snapshot_key: &str) -> PathBuf {
    worktrees_dir(repo_root).join(snapshot_key)
}

/// per-repo latest-snapshot index のファイル名: `<repo>/latest-snapshot`。
pub(super) const LATEST_SNAPSHOT_FILE: &str = "latest-snapshot";
static LATEST_INDEX_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// === SnapshotCatalog (PLANS U1) ============================================
// 1 canonical repository の snapshot 一覧を O(1) fast path で引く catalog。
// `<repo>/latest-snapshot` index が有効なら worktrees/ を scan せずに最新 snapshot を特定
// できる。index が不在/不正/陳腐化なら worktrees/ を1回だけ scan して fallback し、原子的に
// index を修復する。1 run (scheduler scope) で canonical repo ごとに高々1回の fallback scan
// に制限する（OnceCell で解決結果を全 specs で共有）。

/// catalog の解決状態。index が有効だったか、fallback 修復したか、snapshot が無いか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexStatus {
    /// `<repo>/latest-snapshot` が有効で read_dir せずに使えた。
    ValidIndex,
    /// index が不在/不正/陳腐化で fallback scan し原子修復した。
    Repaired,
    /// worktrees/ が無い等で snapshot が1つも無い。
    Unavailable,
}

/// 最新 snapshot（catalog 解決済み）。key = worktrees 直下の相対 filename。
#[derive(Debug, Clone)]
struct LatestSnapshot {
    key: String,
    oid: Oid,
}

/// catalog の解決結果。valid fast path では `by_oid` を構築しない（read_dir しないため）。
struct CatalogResolution {
    latest: Option<LatestSnapshot>,
    /// fallback scan 時のみ構築される oid -> snapshot keys map。exact-key 判定・build
    /// variant 検査に使う。valid fast path では `None`。
    by_oid: Option<HashMap<Oid, Vec<String>>>,
    #[cfg_attr(not(test), allow(dead_code))]
    status: IndexStatus,
}

/// 1 canonical repository の snapshot catalog (PLANS U1)。
pub struct SnapshotCatalog {
    repo_root: PathBuf,
    worktrees: PathBuf,
    latest_index_path: PathBuf,
    resolved: tokio::sync::OnceCell<CatalogResolution>,
}

impl SnapshotCatalog {
    fn new(repo_root: PathBuf) -> Self {
        let worktrees = worktrees_dir(&repo_root);
        let latest_index_path = repo_root.join(LATEST_SNAPSHOT_FILE);
        Self {
            repo_root,
            worktrees,
            latest_index_path,
            resolved: tokio::sync::OnceCell::new(),
        }
    }

    /// 解決結果を取得（初回のみ解決、以降はキャッシュ）。複数 task が並行しても1回だけ解決する。
    async fn ensure(&self) -> &CatalogResolution {
        let repo_root = self.repo_root.clone();
        let worktrees = self.worktrees.clone();
        let index_path = self.latest_index_path.clone();
        self.resolved
            .get_or_init(
                || async move { Self::resolve_inner(repo_root, worktrees, index_path).await },
            )
            .await
    }

    /// index 読み取り → fallback scan の2段階解決。
    async fn resolve_inner(
        repo_root: PathBuf,
        worktrees: PathBuf,
        index_path: PathBuf,
    ) -> CatalogResolution {
        // 1. valid fast path: latest-snapshot を読んで検証。read_dir(worktrees) しない。
        if let Some(res) = try_read_valid_index(&worktrees, &index_path).await {
            return res;
        }
        // 2. fallback: worktrees を1回 scan し、最新を決定して by_oid を構築、原子修復。
        let scanned = fallback_scan(&worktrees).await;
        if let Some(latest) = &scanned.latest {
            // best-effort 原子修復（cache なので失敗は無視）。次回 run は fast path になる。
            let _ = publish_latest_snapshot(&repo_root, &latest.key).await;
        }
        let status = if scanned.latest.is_some() {
            IndexStatus::Repaired
        } else {
            IndexStatus::Unavailable
        };
        CatalogResolution {
            latest: scanned.latest,
            by_oid: Some(scanned.by_oid),
            status,
        }
    }

    /// インストール済みか（最新 snapshot があるか）。`is_installed` は GraphQL preresolve
    /// 対象選別（未インストール + --update の除外）の判定根拠。
    pub(crate) async fn is_installed(&self) -> bool {
        self.ensure().await.latest.is_some()
    }

    /// 最新 snapshot の OID（update 比較用）。
    async fn latest_oid(&self) -> Option<Oid> {
        self.ensure().await.latest.as_ref().map(|l| l.oid)
    }

    /// 最新 snapshot の絶対パス（dependency runtimepath 解決等）。
    async fn latest_dir(&self) -> Option<PathBuf> {
        let res = self.ensure().await;
        res.latest
            .as_ref()
            .map(|l| snapshot_root(&self.repo_root, &l.key))
    }

    /// exact な snapshot key が存在するか (U1 step 7)。広域 OID prefix ではなく build-variant
    /// 込みの exact key で判定する。valid fast path で最新以外の key は1回の targeted stat で
    /// 確定する（read_dir scan ではない）。
    async fn contains_exact_key(&self, key: &str) -> bool {
        let res = self.ensure().await;
        if let Some(latest) = &res.latest
            && latest.key == key
        {
            return true;
        }
        if let Some(by_oid) = &res.by_oid {
            return by_oid.values().flatten().any(|k| k == key);
        }
        // valid fast path で最新以外の key: read_dir せず1回の stat で確定（scan ではない）。
        validate_snapshot_key(key).is_some()
            && tokio::fs::symlink_metadata(self.worktrees.join(key))
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false)
    }

    /// テスト用: 解決結果の (latest key, status, fallback scan したか)。
    #[cfg(test)]
    pub(super) async fn debug_resolution(&self) -> (Option<String>, IndexStatus, bool) {
        let res = self.ensure().await;
        (
            res.latest.as_ref().map(|l| l.key.clone()),
            res.status,
            res.by_oid.is_some(),
        )
    }
}

/// scheduler-scope cache: canonical repo → Arc<SnapshotCatalog> (PLANS U1)。
/// 同一 repo の全 specs が同じ catalog を共有し、1 run で高々1回の fallback scan にする。
/// process global にはしない（test / 複数 cache root の state leak を防ぐ）。
type InventoryCell = Arc<tokio::sync::OnceCell<Option<Arc<SnapshotManifest>>>>;
type ResolutionResult = Result<(Oid, ResolutionBackend), Arc<str>>;
type ResolutionCell = Arc<tokio::sync::OnceCell<ResolutionResult>>;
type ResolutionKey = (String, Option<String>);
type AcquisitionResult = Result<bool, Arc<str>>;
type AcquisitionCell = Arc<tokio::sync::OnceCell<AcquisitionResult>>;
type AcquisitionKey = (PathBuf, String, bool);
type MaterializationResult = Result<Option<MaterializedSnapshot>, Arc<str>>;
type MaterializationCell = Arc<tokio::sync::OnceCell<MaterializationResult>>;
type BuildResult = Result<(), Arc<str>>;
type BuildCell = Arc<tokio::sync::OnceCell<BuildResult>>;

struct BuildFailureGuard {
    cell: BuildCell,
}

/// Removes an unpublished build worktree when a later build stage returns an
/// error. A successful rename disarms the guard, so immutable snapshots are
/// never removed. This deliberately uses synchronous cleanup only on failure:
/// leaving build products behind makes every retry accumulate a full worktree.
struct BuildingWorktreeGuard {
    path: Arc<Path>,
    armed: bool,
}

impl BuildingWorktreeGuard {
    fn new(path: Arc<Path>) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BuildingWorktreeGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(self.path.as_ref());
        }
    }
}

impl Drop for BuildFailureGuard {
    fn drop(&mut self) {
        if self.cell.get().is_none() {
            let _ = self
                .cell
                .set(Err(Arc::from("build job failed or was cancelled")));
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct MaterializationKey {
    canonical: String,
    oid: String,
    use_tarball: bool,
    dotgit: bool,
    destination: PathBuf,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct BuildKey {
    canonical: String,
    oid: String,
    build: Arc<[String]>,
    lua_build: Option<Arc<str>>,
    lua_post_update: Option<Arc<str>>,
    update: bool,
    destination: PathBuf,
}

#[derive(Default)]
pub struct SnapshotCatalogCache {
    pub(super) ready: tokio::sync::Mutex<HashMap<String, selection::Snapshot>>,
    inner: tokio::sync::Mutex<HashMap<String, Arc<SnapshotCatalog>>>,
    inventories: tokio::sync::Mutex<HashMap<PathBuf, InventoryCell>>,
    resolutions: tokio::sync::Mutex<HashMap<ResolutionKey, ResolutionCell>>,
    acquisitions: tokio::sync::Mutex<HashMap<AcquisitionKey, AcquisitionCell>>,
    materializations: tokio::sync::Mutex<HashMap<MaterializationKey, MaterializationCell>>,
    builds: tokio::sync::Mutex<HashMap<BuildKey, BuildCell>>,
    source_git_locks: std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    materialize_locks: std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    build_locks: std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

/// Scheduler-owned repository job registry. The historical cache name remains
/// as the implementation type for compatibility with focused tests and the
/// catalog API; all per-run resolution, acquisition, materialization, and
/// inventory cells live in this registry rather than process-global state.
pub type RepoJobRegistry = SnapshotCatalogCache;

impl SnapshotCatalogCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// canonical で catalog を取得（無ければ作成）。解決は各 catalog が lazy (OnceCell) に行う。
    /// Mutex は map 操作のみで保持し（FS I/O 中は保持しない）。
    pub(crate) async fn get(&self, repo_root: PathBuf, canonical: String) -> Arc<SnapshotCatalog> {
        let mut inner = self.inner.lock().await;
        if let Some(c) = inner.get(&canonical) {
            return Arc::clone(c);
        }
        let cat = Arc::new(SnapshotCatalog::new(repo_root));
        inner.insert(canonical, Arc::clone(&cat));
        cat
    }

    pub(crate) async fn is_installed(&self, repo_root: PathBuf, canonical: String) -> bool {
        self.get(repo_root, canonical).await.is_installed().await
    }

    /// Run-scoped snapshot inventory cache. The OnceCell is per immutable
    /// snapshot root, so duplicate plugin specs parse its manifest once while
    /// avoiding a process-global lock/cache.
    async fn inventory(&self, root: PathBuf) -> Option<Arc<SnapshotManifest>> {
        let cell = {
            let mut inventories = self.inventories.lock().await;
            inventories
                .entry(root.clone())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                .clone()
        };
        cell.get_or_init(
            || async move { inventory::load_snapshot_manifest(&root).await.map(Arc::new) },
        )
        .await
        .clone()
    }

    async fn resolution_cell(&self, canonical: &str, rev: &Option<Arc<str>>) -> ResolutionCell {
        let mut resolutions = self.resolutions.lock().await;
        resolutions
            .entry((canonical.to_string(), rev.as_deref().map(str::to_owned)))
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    }

    async fn acquisition_cell(&self, source_git: &Path, oid: Oid, dotgit: bool) -> AcquisitionCell {
        let mut acquisitions = self.acquisitions.lock().await;
        acquisitions
            .entry((source_git.to_path_buf(), oid.to_string(), dotgit))
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    }

    async fn materialization_cell(&self, key: MaterializationKey) -> MaterializationCell {
        let mut materializations = self.materializations.lock().await;
        materializations
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    }

    async fn build_cell(&self, key: BuildKey) -> BuildCell {
        let mut builds = self.builds.lock().await;
        builds
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    }

    fn source_git_lock(&self, path: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.source_git_locks.lock().unwrap();
        locks
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn materialize_lock(&self, path: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.materialize_locks.lock().unwrap();
        locks
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn build_lock(&self, path: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.build_locks.lock().unwrap();
        locks
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

/// snapshot key の検証 (U1 step 1)。単一の相対 filename（`/`/`\`/`.`/`..` 禁止）、先頭が
/// hidden でないこと、`__` 前の prefix が 40-hex OID であること。index 経由の path traversal
/// を許さない。
fn validate_snapshot_key(key: &str) -> Option<Oid> {
    if key.is_empty() || key == "." || key == ".." || key.starts_with('.') {
        return None;
    }
    // 単一 component 強制（index 経由の path traversal 防御）。MAIN_SEPARATOR も念のため。
    if key.contains('/') || key.contains('\\') || key.contains(std::path::MAIN_SEPARATOR) {
        return None;
    }
    let commit = key.split("__").next().unwrap_or(key);
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Oid::from_str(commit).ok()
}

/// valid な latest-snapshot index を読む。候補が実在する directory であることを1回の
/// metadata で検証する（read_dir scan ではない）。不正・陳腐化なら None（呼出元が fallback）。
async fn try_read_valid_index(worktrees: &Path, index_path: &Path) -> Option<CatalogResolution> {
    if !tokio::fs::symlink_metadata(index_path)
        .await
        .ok()?
        .is_file()
    {
        return None;
    }
    let raw = tokio::fs::read_to_string(index_path).await.ok()?;
    let key = raw.strip_suffix('\n').unwrap_or(&raw);
    if key.is_empty() || key.contains('\n') || key.contains('\r') || key != raw {
        return None;
    }
    let oid = validate_snapshot_key(key)?;
    let candidate = worktrees.join(key);
    // Do not follow the final path component: an index symlink must not escape
    // the repository's worktrees directory.
    let is_dir = tokio::fs::symlink_metadata(&candidate)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !is_dir {
        return None;
    }
    Some(CatalogResolution {
        latest: Some(LatestSnapshot {
            key: key.to_string(),
            oid,
        }),
        by_oid: None,
        status: IndexStatus::ValidIndex,
    })
}

/// fallback scan の結果。
struct Scanned {
    latest: Option<LatestSnapshot>,
    by_oid: HashMap<Oid, Vec<String>>,
}

/// worktrees/ を1回 scan し、hidden/invalid を無視して mtime 最新の snapshot を選ぶ。
/// 選択基準は旧 `latest_snapshot_dir` と完全一致（deterministic に同じ結果を選ぶ）。
/// 同時に oid -> keys map を構築する。non-UTF-8 名は無視し panic しない。
async fn fallback_scan(worktrees: &Path) -> Scanned {
    crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::WorktreesScan);
    let mut by_oid: HashMap<Oid, Vec<String>> = HashMap::new();
    let mut newest: Option<(SystemTime, LatestSnapshot)> = None;
    let Ok(mut rd) = tokio::fs::read_dir(worktrees).await else {
        return Scanned {
            latest: None,
            by_oid,
        };
    };
    while let Ok(Some(entry)) = rd.next_entry().await {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue; // non-UTF-8 name は無視
        };
        if name.starts_with('.') {
            continue; // hidden (`.building-*`) は無視
        }
        let Some(commit) = name.split("__").next() else {
            continue;
        };
        let Ok(oid) = Oid::from_str(commit) else {
            continue;
        };
        if !entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        by_oid.entry(oid).or_default().push(name.clone());
        let mtime = tokio::fs::metadata(entry.path())
            .await
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        match &newest {
            Some((t, _)) if *t >= mtime => {}
            _ => newest = Some((mtime, LatestSnapshot { key: name, oid })),
        }
    }
    Scanned {
        latest: newest.map(|(_, l)| l),
        by_oid,
    }
}

/// `<repo>/latest-snapshot` へ key を原子書き込みする（unique temp + rename）。
/// temp 名は task/process ごとに一意（pid + nonce）で、同時書き込みが衝突しない。
/// 同一 fs (repo_root 配下) の temp から rename するので原子公開される。cache なので
/// 呼出元はエラーを無視（best-effort）してよい。
pub(super) async fn publish_latest_snapshot(repo_root: &Path, key: &str) -> std::io::Result<()> {
    let nonce = LATEST_INDEX_TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = repo_root.join(format!(
        ".{}-{}-{timestamp}-{nonce}.tmp",
        LATEST_SNAPSHOT_FILE,
        std::process::id()
    ));
    tokio::fs::write(&tmp, key.as_bytes()).await?;
    tokio::fs::rename(&tmp, repo_root.join(LATEST_SNAPSHOT_FILE)).await?;
    Ok(())
}

/// dependency cachedir (相対) から canonical identity 文字列へ変換。
/// `default_cachedir()` は `canonical().split('/')` から作るので、components を `/` で
/// 繋げば canonical に戻る（build_runtimepaths の dep catalog 解決用）。
fn cachedir_to_canonical(cachedir: &Path) -> String {
    let key = cachedir
        .iter()
        .map(|c| c.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    #[cfg(windows)]
    {
        let key = key
            .replace("%5C", "\\")
            .replace("%3A", ":")
            .replace("%25", "%");
        if key.as_bytes().get(1..3) == Some(b":/") {
            return format!("/{key}");
        }
        key
    }
    #[cfg(not(windows))]
    key
}

/// URL末尾の `@rev` を分離する。authority部（`://` 〜 最初の `/`）内の `@` は無視する。
fn split_url_rev(s: &str) -> (&str, Option<&str>) {
    let path_start = s
        .find("://")
        .and_then(|i| s[i + 3..].find('/').map(|j| i + 3 + j))
        .unwrap_or(s.len());
    if let Some(at_offset) = s[path_start..].rfind('@') {
        let at_pos = path_start + at_offset;
        (&s[..at_pos], Some(&s[at_pos + 1..]))
    } else {
        (s, None)
    }
}

impl FromStr for RepoSource {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.contains("://") {
            let (url, rev) = split_url_rev(s);
            return Ok(RepoSource::Git {
                url: url.into(),
                rev: rev.map(Into::into),
            });
        }
        static GITHUB_REPO_REGEX: Lazy<Regex> = Lazy::new(|| {
            Regex::new(r"^(?<owner>[a-zA-Z0-9]([a-zA-Z0-9]?|[\-]?([a-zA-Z0-9])){0,38})/(?<repo>[a-zA-Z0-9][a-zA-Z0-9_.-]{0,38})(@(?<rev>\S+))?$").unwrap()
        });
        let Some(cap) = GITHUB_REPO_REGEX.captures(s) else {
            return Err(
                "GitHub repository format must be 'owner/repo[@rev]' or a URL containing '://'",
            );
        };
        let owner = cap["owner"].to_string();
        let repo = cap["repo"].into();
        let rev = cap.name("rev").map(|rev| rev.as_str().into());
        Ok(RepoSource::GitHub { owner, repo, rev })
    }
}

/// DAG 解決の結果（PLANS.md "ResolvedGraph" モデル）。`Config`（PluginSpec 集合）
/// を `try_dag` にかけ、各ノードの `order`・`dependency_cachedirs`・依存元集約
/// `lazy_type` を確定した中間表現。この段階では fetch/ビルド（Materialization）
/// も runtime registration（LazyRegistration）も行わない。`Plugin::new` は
/// `Config → ResolvedGraph → Plugin` の2段階に分かれ、ResolvedGraph が
/// 「DAG 解決結果」を、Plugin が「マテリアライズ入力 + ライセンス登録材料」を
/// それぞれ明示的に担う。将来的に order/depends を load fan-out 後に組み立て直す
/// （per-TOML ストリーミング化）際の明示的な足場でもある。
struct ResolvedGraph {
    /// トポロジカル順 + (depth, original_index) tiebreak で並んだ解決済みノード。
    nodes: Vec<ResolvedNode>,
}

/// 1つの解決済みプラグインノード。DAG 解決由来のフィールド（`order`,
/// `dependency_cachedirs`, 集約 `lazy_type`）と、PluginConfig（PluginSpec）由来の
/// マテリアライズ材料を保持する。`From<ResolvedNode> for Plugin` で純粋に
/// フィールド移動される（計算は一切行わない）。
struct ResolvedNode {
    /// DAGトポロジカル順。`order = depth * (total + 1) + index`（旧 Plugin::new と同一式）。
    order: usize,
    /// `depends` で指定された依存先プラグインのキャッシュ相対パス。
    /// 依存先が script-only（リポジトリなし）なら除外済み（同一セマンティクス）。
    dependency_cachedirs: Vec<PathBuf>,
    /// 依存元の lazy_type を集約した結果（同一 fold）。
    lazy_type: LazyType,
    /// マテリアライズ材料（PluginSpec = PluginConfig 由来）。
    source_name: Option<String>,
    cache: CacheConfig,
    script: SetupScript,
    merge: MergeConfig,
    merge_enabled: bool,
    /// 内部 id（BFS 用）。Plugin への移行のみ。
    id: String,
    /// 依存先 id リスト（BFS 用）。
    depends: Vec<String>,
}

/// 段階2: `ResolvedNode` → `Plugin`。純粋なフィールド移動（計算なし）。
/// これにより「DAG 解決」と「マテリアライズ材料の詰め替え」が型レベルで分離される。
impl From<ResolvedNode> for Plugin {
    fn from(n: ResolvedNode) -> Self {
        Plugin {
            source_name: n.source_name,
            cache: n.cache,
            lazy_type: n.lazy_type,
            script: n.script,
            merge: n.merge,
            dependency_cachedirs: n.dependency_cachedirs,
            merge_enabled: n.merge_enabled,
            order: n.order,
            id: n.id,
            depends: n.depends,
        }
    }
}

impl Plugin {
    /// 設定ファイルから Plugin のコレクションを構築する。
    /// `Config → ResolvedGraph`（DAG 解決）→ `Plugin`（フィールド移動）の2段階。
    pub fn new(config: Config) -> Result<impl Iterator<Item = Plugin>, Error> {
        let resolved = Self::resolve(config)?;
        Ok(resolved.nodes.into_iter().map(Plugin::from))
    }

    /// Pre-resolve Plugin for EARLY-only execution（Step 4 到着順ストリーミング）。
    ///
    /// FACT 1 により `load_early` は `order`/`lazy_type`/`dependency_cachedirs`/
    /// `merge_enabled`/`depends`/`id` を一切読まないので、これらは dummy でよい。
    /// LATE（`load_late`）は `Plugin::resolve` で確定した resolved Plugin で実行され、
    /// 最終的な `order`/`lazy_type` が `plugin_id` に焼き込まれる。
    ///
    /// `id = compute_internal_id()` は resolve 後の Plugin の id と完全一致する
    /// （`try_dag` が重複 id を拒否するため、id は一意）。これが EARLY↔LATE 紐付けキー。
    /// EARLY はこの dummy Plugin、LATE は resolved Plugin だが、id で橋渡しする。
    #[allow(dead_code)] // Step 4 で run_load_scheduler が使用開始
    pub(crate) fn from_config(pc: PluginConfig) -> Plugin {
        // dep_name/compute_internal_id は &self 呼び出し。フィールド move の前に済ませる。
        let id = pc.compute_internal_id();
        let source_name = pc.dep_name().map(str::to_string);
        Plugin {
            source_name,
            cache: pc.cache,
            lazy_type: pc.lazy_type, // ユーザー指定値（aggregate 前）。load_early は無視。
            script: pc.script,
            merge: pc.merge,
            dependency_cachedirs: Vec::new(), // dummy。LATE は resolved Plugin の値を使う。
            merge_enabled: false,             // dummy。load_early は読まない。
            order: 0,                         // dummy。load_early は読まない。
            id,
            depends: pc.depends,
        }
    }

    /// 段階1: DAG 解決。`Config`（PluginSpec 集合）を `ResolvedGraph` に変換する。
    /// `order`/`dependency_cachedirs`/依存元集約 `lazy_type` をここで確定する。
    /// 重複チェック・UnknownDependency・閉路検出は dag クレートの `try_dag`
    /// （Kahn法 O(V+E)）に委譲する。計算式は旧 `Plugin::new` と完全同一。
    fn resolve(config: Config) -> Result<ResolvedGraph, Error> {
        let Config { mut plugins } = config;

        // Phase 3A: 内部的同一性 id を各プラグインに算出して格納する。
        // id = name ?? repo basename ?? script 内容ハッシュ（無名 script-only 用）。
        // ユーザーには公開しない内部表現。無名 script-only（start スクリプト等）も許す。
        for plug in &mut plugins {
            plug.id = Some(plug.compute_internal_id());
        }

        // order は (depth, config_index) の複合キー。depth と index は dag 側で
        // 計算して map 関数に渡される。tiebreak は config 出現順。
        let total = plugins.len();
        // 依存先の cachedir を（内部 id → index で）引くための表。
        // 重複チェック・UnknownDependency 検出は dag 側に委譲する。
        let mut id_to_index = hashbrown::HashMap::new();
        for (index, plug) in plugins.iter().enumerate() {
            if let Some(id) = plug.id.as_deref() {
                id_to_index.insert(id.to_string(), index);
            }
        }
        let cachedirs = plugins
            .iter()
            .map(|plug| {
                plug.cache
                    .snapshot
                    .as_ref()
                    .map(|s| s.root.clone())
                    .or_else(|| plug.cache.repo.as_ref().map(RepoSource::default_cachedir))
            })
            .collect::<Vec<_>>();

        let nodes = plugins
            .try_dag()?
            .into_map_iter(
                move |DagIteratorMapFuncArgs {
                          inner,
                          index,
                          depth,
                          dependents_iter,
                      }| {
                    let order = depth * (total + 1) + index;
                    let source_name = inner.dep_name().map(str::to_string);
                    let id = inner.id.clone().unwrap_or_default();
                    let PluginConfig {
                        cache,
                        lazy_type,
                        depends,
                        custom_name: _,
                        script,
                        merge,
                        ..
                    } = inner;
                    // 依存元の lazy_type を集約
                    let lazy_type = dependents_iter
                        .flatten()
                        .fold(lazy_type, |dep, plug| dep & &plug.lazy_type);
                    // 依存先が script-only（リポジトリなし）の場合はキャッシュディレクトリが
                    // 存在しないため除外する（runtimepath に追加すべきパスがない）。
                    let dependency_cachedirs = depends
                        .iter()
                        .filter_map(|dep_id| {
                            id_to_index
                                .get(dep_id)
                                .and_then(|&dep_index| cachedirs[dep_index].clone())
                        })
                        .collect();
                    let merge_enabled = merge.merge;
                    ResolvedNode {
                        order,
                        dependency_cachedirs,
                        lazy_type,
                        source_name,
                        cache,
                        script,
                        merge,
                        merge_enabled,
                        id,
                        depends,
                    }
                },
            )
            .collect();

        Ok(ResolvedGraph { nodes })
    }

    /// キャッシュに既存 snapshot があるか（= インストール済み）。
    /// GraphQL preresolve の対象選別（main.rs）で未インストール + --update を除外するために使う。
    /// `repo` 無し（script-only）はインストール概念がないので false。
    #[cfg(test)]
    pub(crate) async fn is_installed(&self, cache_dir: &Path) -> bool {
        let Some(repo) = self.cache.repo.as_ref() else {
            return false;
        };
        let r_root = repo_root(cache_dir, repo);
        SnapshotCatalogCache::new()
            .is_installed(r_root, repo.canonical())
            .await
    }

    #[cfg(test)]
    /// キャッシュからPluginを読み込む。オプションでインストールやアップデートも行う。
    /// インストールされていない場合は `Ok(None)` を返す。
    ///
    /// 内部は EARLY 相（rev 解決 + fetch/materialize、依存情報不要）と LATE 相
    /// （BUILD + assemble、全DAG確定後）に分割。ストリーミング（run_load_scheduler）では
    /// EARLY/LATE を別タスクで管理するが、ここでは同一タスクで直列に呼び出すため振る舞いは
    /// 従来の `Plugin::load` と同一（pack/lock/generation byte-identical）。
    pub async fn load(
        self,
        install: bool,
        update: bool,
        cache_dir: impl AsRef<Path>,
        locked_rev: Option<Arc<str>>,
        semaphore: adaptive_semaphore::AdaptiveSemaphore,
        http_client: reqwest::Client,
    ) -> Result<Option<(LoadedPlugin, Option<(String, String)>)>, Error> {
        let cache_dir = cache_dir.as_ref().to_path_buf();
        // テスト経路は run-scope cache を新規作成（scheduler は ctx 経由で共有 cache を使う）。
        let catalogs = SnapshotCatalogCache::new();
        let network = adaptive_semaphore::NetworkLimits::new(semaphore, 16);
        let breaker = util::github::CircuitBreaker::new();
        let early = self
            .load_early(
                install,
                update,
                &cache_dir,
                locked_rev.as_deref(),
                &network,
                &breaker,
                &http_client,
                &catalogs,
            )
            .await?;
        self.load_late(early, &cache_dir, update, &catalogs).await
    }

    /// EARLY 相: rev 解決 → fetch/materialize まで。`dependency_cachedirs`・`order`・集約
    /// `lazy_type` を一切使わない（FACT 1）。ストリーミングでは per-TOML 到着時・rev 解決直後
    /// から実行可能。`&self` で repo/source 情報を読み、materialize 成果物を [`EarlyOutcome`]
    /// で返す（戻りは `self` に依存しない owned データのみ）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn load_early(
        &self,
        install: bool,
        update: bool,
        cache_dir: &Path,
        locked_rev: Option<&str>,
        network: &adaptive_semaphore::NetworkLimits,
        breaker: &util::github::CircuitBreaker,
        http_client: &reqwest::Client,
        catalogs: &SnapshotCatalogCache,
    ) -> Result<EarlyOutcome, Error> {
        use super::util::git;
        use crate::rsplug::util::truncate;
        use unicode_width::UnicodeWidthStr;

        // script-only（repo 無し）は EARLY では何もしない。LATE で LoadedPlugin を構築。
        let Some(repo) = self.cache.repo.as_ref() else {
            return Ok(EarlyOutcome::ScriptOnly);
        };

        // `repo` は借りるので、論理 identity に使う相対 cachedir を先に捕捉する。
        let cachedir = repo.default_cachedir();
        let r_root = repo_root(cache_dir, repo);
        let source_git = source_git_dir(&r_root);
        let worktrees = worktrees_dir(&r_root);
        let url: Arc<str> = Arc::from(repo.url());
        // lock key 用の canonical identity（fetch/tarball/error 表示用の実 URL とは別）。
        let canonical = repo.canonical();

        // U1: run-scope catalog で snapshot 一覧を O(1) fast path で引く。同一 repo の全 specs が
        // 同じ Arc<SnapshotCatalog> を共有し、1 run で高々1回の fallback scan に制限される。
        let catalog = catalogs.get(r_root.clone(), canonical.clone()).await;

        // GitHub HTTPS URL かつ環境変数に token があれば認証フェッチする。
        let token = if repo.is_github_https() {
            util::github::token().map(Arc::<str>::from)
        } else {
            None
        };

        // バリアント固有のフィールドを抽出（ログ・エラー表示用）。repo は借りるので clone。
        let (rev, logid, repo_name): (Option<Arc<str>>, String, Arc<str>) = match repo {
            RepoSource::GitHub { owner, repo, rev } => {
                const MAX_LOGID_LEN: usize = 20;
                let repo_t = truncate(repo, MAX_LOGID_LEN);
                let len = MAX_LOGID_LEN.saturating_sub(repo_t.width_cjk() + 1);
                let logid = if len < 2 {
                    repo_t
                } else {
                    let mut o = truncate(owner, len);
                    o.push('/');
                    o.push_str(&repo_t);
                    o
                };
                (rev.clone(), logid, repo.clone())
            }
            RepoSource::Git { url, rev } => {
                const MAX_LOGID_LEN: usize = 20;
                (rev.clone(), truncate(url, MAX_LOGID_LEN), url.clone())
            }
        };

        // build/lua_build/dotgit は EARLY で materialize 戦略・has_build 判定に読む。
        // 所有権は LATE 相で self.cache を消費して取り出すので、ここでは参照。
        let build = &self.cache.build;
        let lua_build = self.cache.lua_build.as_deref();
        let dotgit = self.cache.dotgit;

        // --- ステージ1: target commit 解決（install/update/locked の分岐とリモート解決） ---
        // ResolvedRevision は oid/旧 OID/変更状態/バックエンドを一度で運ぶ (PLANS U2 step 7)。
        // EARLY で使うのは oid と was_updated/was_installed のみ（LATE/main が残りを参照可能）。
        let revision @ ResolvedRevision { oid, .. } = match resolve_target_commit(
            &catalog,
            &url,
            &rev,
            &token,
            network,
            breaker,
            http_client,
            install,
            update,
            locked_rev,
            &self.source_name,
            &logid,
            canonical.clone(),
            catalogs,
        )
        .await?
        {
            Some(o) => o,
            None => return Ok(EarlyOutcome::Skipped),
        };
        let head_rev_str = oid.to_string();
        let guard = RunningGuard::new();

        // --- フェッチ戦略の選択 (Phase 2) ---
        // token があって GitHub HTTPS URL なら TarballFetch（source.git 不要）。
        // それ以外は従来の GitFetch（source.git）パス。TarballFetch 失敗時は GitFetch にフォールバック。
        // dotgit=true は .git 複製が必要なため TarballFetch（.git を作れない）を無効化し GitFetch に強制する。
        let use_tarball = !dotgit && token.is_some() && util::github::supports_tarball(&url);
        let locked = locked_rev.is_some();

        // フェッチヘルパーへ渡すコンテキスト。GitFetch/TarballFetch で共有し、引数過多を避ける。
        let ctx = FetchCtx {
            url: &url,
            oid,
            source_git: &source_git,
            canonical: &canonical,
            token: &token,
            source_name: &self.source_name,
            network,
            http_client,
            install,
            update,
            locked,
            dotgit,
            logid: &logid,
            jobs: catalogs,
        };

        // exact snapshot key（build/lua_build 入力込み）を先に確定し、source.git 要否を exact
        // build-variant で判定する (U1 step 7)。`snapshot_key` は dirty_diff を含まないので build
        // 前に確定でき、広域 OID prefix ではなく exact key で再利用する。別 build variant の存在が
        // 誤って取得を省くことはない（欲しい variant が無ければ source.git を取得する）。
        let has_build = !build.is_empty() || lua_build.is_some();
        let pre_identity = RepoSnapshotIdentity::new(
            cachedir.clone(),
            head_rev_str.as_bytes().to_vec(),
            None,
            Arc::from(build.as_slice()),
            lua_build.map(Into::into),
        );
        let final_key = pre_identity.snapshot_key();
        let final_root: Arc<Path> = Arc::from(snapshot_root(&r_root, &final_key));

        // GitFetch（非 tarball）の場合だけ source.git を確保する。exact snapshot が無ければ取得。
        if !use_tarball
            && !catalog.contains_exact_key(&final_key).await
            && !acquisition::ensure_source_git(&ctx).await?
        {
            return Ok(EarlyOutcome::Skipped);
        }

        // --- snapshot worktree の用意 (PLANS §7, §8 step 7-14) ---
        tokio::fs::create_dir_all(&worktrees).await?;

        // EARLY 相の materialize。BUILD（lua_post_update/run_repo_build）と rename は LATE 相へ
        // 回す。has_build の場合、一時 building worktree に materialize して止める。
        let (worktree_path, repository, is_plain, needs_build): (
            Arc<Path>,
            MaterializedRepo,
            bool,
            bool,
        ) = if tokio::fs::symlink_metadata(final_root.as_ref())
            .await
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        {
            // 同一 key の snapshot が既存 → 再利用（build/lua_post_update をスキップ）。
            // Phase 7 以降の tarball snapshot は `.git` 無し → Plain、旧 snapshot は Git。
            let repo = if tokio::fs::symlink_metadata(final_root.join(".git"))
                .await
                .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
            {
                MaterializedRepo::Git(git::open(final_root.clone()).await?)
            } else {
                MaterializedRepo::Plain
            };
            (final_root.clone(), repo, false, false)
        } else if has_build {
            // build がある: 一時 worktree で materialize まで。build/dirty/rename は LATE。
            // dirty_diff を snapshot_key に含めるため、build 後でないと最終 key が確定しない。
            let building = building_worktree_dir(&worktrees, &final_key);
            let building: Arc<Path> = Arc::from(building);
            let repo = match acquisition::materialize(&ctx, building.as_ref(), use_tarball).await? {
                Some(r) => r,
                None => return Ok(EarlyOutcome::Skipped),
            };
            // tarball（Plain）かを記憶: LATE の rename 後 Git は開き直すが Plain は git::open 不要。
            let is_plain = matches!(repo, MaterializedRepo::Plain);
            (building, repo, is_plain, true)
        } else {
            // build 無し: key は確定（dirty=None）。final に materialize。
            let repo =
                match acquisition::materialize(&ctx, final_root.as_ref(), use_tarball).await? {
                    Some(r) => r,
                    None => return Ok(EarlyOutcome::Skipped),
                };
            (final_root.clone(), repo, false, false)
        };

        Ok(EarlyOutcome::Materialized {
            guard,
            outcome: MaterializeOutcome {
                revision,
                worktree_path,
                repository,
                has_build,
                needs_build,
                is_plain,
                final_root,
                cachedir,
                head_rev_str,
                logid,
                repo_name,
                canonical,
            },
        })
    }

    /// LATE 相: BUILD（`dependency_cachedirs` 使用）→ identity → manifest → assemble。
    /// 全DAG確定後（`order`/集約 `lazy_type`/`dependency_cachedirs` が resolve で確定済み）
    /// に呼ばれることが前提。`self` を消費して Plugin 由来フィールドを取り出し、`order`/集約
    /// `lazy_type` を `LoadedPlugin` の plugin_id に焼き込む（FACT 2: 構築後の上書きは不可）。
    pub(crate) async fn load_late(
        self,
        early: EarlyOutcome,
        cache_dir: &Path,
        update: bool,
        catalogs: &SnapshotCatalogCache,
    ) -> Result<Option<(LoadedPlugin, Option<(String, String)>)>, Error> {
        use super::util::git;
        use crate::{
            log::{Message, msg},
            rsplug::util::{execute, git::RSPLUG_BUILD_SUCCESS_FILE},
        };

        match early {
            EarlyOutcome::ScriptOnly if self.cache.snapshot.is_some() => {
                let snapshot = self.cache.snapshot.expect("snapshot present");
                let loaded = assembly::assemble_loaded_plugin(
                    &Arc::from(cache_dir.join(&snapshot.root)),
                    &snapshot.identity(),
                    catalogs,
                    self.cache.dotgit,
                    &self.merge,
                    self.lazy_type,
                    self.source_name,
                    self.script,
                    self.order,
                    self.merge_enabled,
                    false,
                    false,
                    &self.id,
                )
                .await?;
                Ok(Some((loaded, None)))
            }
            EarlyOutcome::ScriptOnly => {
                // script-only（repo 無し）: order/lazy_type は resolve 確定済みなので plugin_id 安定。
                let Plugin {
                    source_name,
                    lazy_type,
                    script,
                    merge_enabled,
                    order,
                    ..
                } = self;
                let loaded = LoadedPlugin {
                    source_names: source_name.into_iter().collect(),
                    files: HowToPlaceFiles::CopyEachFile(Default::default()),
                    lazy_type,
                    script,
                    order,
                    merge_enabled,
                    is_lazy_registration: false,
                    dotgit: false,
                };
                Ok(Some((loaded, None)))
            }
            EarlyOutcome::Skipped => Ok(None),
            EarlyOutcome::Materialized { guard, outcome } => {
                // RunningGuard は LATE 相の終了まで保持（従来 Plugin::load スコープと同一ライフサイクル）。
                let _guard = guard;
                let MaterializeOutcome {
                    revision,
                    worktree_path,
                    mut repository,
                    has_build,
                    needs_build,
                    is_plain,
                    final_root,
                    cachedir,
                    head_rev_str,
                    logid,
                    repo_name,
                    canonical,
                } = outcome;
                let ResolvedRevision {
                    canonical: revision_canonical,
                    backend,
                    old_oid,
                    status,
                    was_updated,
                    was_installed,
                    ..
                } = revision;
                let changed = matches!(status, ChangeStatus::Changed);
                debug_assert_eq!(revision_canonical, canonical);
                debug_assert_eq!(
                    was_updated,
                    update && changed && old_oid.is_some() && !was_installed
                );
                // Keep the resolution backend in the carried outcome even though
                // the current publisher only needs the deterministic change bit.
                let _resolution_backend = backend;

                let Plugin {
                    source_name,
                    cache,
                    lazy_type,
                    script,
                    merge,
                    dependency_cachedirs,
                    id,
                    merge_enabled,
                    order,
                    ..
                } = self;
                let CacheConfig {
                    repo: _,
                    snapshot: _,
                    dotgit,
                    build,
                    lua_build,
                    lua_post_update,
                } = cache;
                // A newly materialized build worktree is unpublished. Remove
                // it on every error path until the final atomic rename.
                let mut building_worktree =
                    needs_build.then(|| BuildingWorktreeGuard::new(worktree_path.clone()));

                // --- BUILD（has_build なら building worktree で実行 → rename → reopen） ---
                // Duplicate specs with identical build inputs may finish EARLY
                // concurrently. Serialize only the final built snapshot key;
                // the first publisher performs the build and later waiters
                // reuse its immutable result.
                let build_cell = if needs_build {
                    let cell = catalogs
                        .build_cell(BuildKey {
                            canonical: canonical.clone(),
                            oid: head_rev_str.clone(),
                            build: Arc::from(build.clone().into_boxed_slice()),
                            lua_build: lua_build.clone().map(Arc::from),
                            lua_post_update: lua_post_update.clone().map(Arc::from),
                            update,
                            destination: final_root.to_path_buf(),
                        })
                        .await;
                    if cell.get().is_some() {
                        crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::DuplicateBuildJob);
                    }
                    Some(cell)
                } else {
                    None
                };
                let _build_guard = if needs_build {
                    Some(catalogs.build_lock(final_root.as_ref()).lock_owned().await)
                } else {
                    None
                };
                let snapshot_root_path: Arc<Path> = if needs_build {
                    let _build_failure_guard = build_cell
                        .as_ref()
                        .map(|cell| BuildFailureGuard { cell: cell.clone() });
                    if let Some(cell) = &build_cell
                        && let Some(result) = cell.get()
                    {
                        result.clone().map_err(|message| {
                            Error::Io(std::io::Error::other(message.as_ref()))
                        })?;
                    }
                    let already_built =
                        tokio::fs::metadata(final_root.as_ref())
                            .await
                            .is_ok_and(|metadata| {
                                metadata.is_dir() && !metadata.file_type().is_symlink()
                            });
                    if already_built {
                        if let Some(cell) = &build_cell {
                            let _ = cell.set(Ok(()));
                        }
                        crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::DuplicateBuildJob);
                        drop(repository);
                        let _ = tokio::fs::remove_dir_all(worktree_path.as_ref()).await;
                        repository = if is_plain {
                            MaterializedRepo::Plain
                        } else {
                            MaterializedRepo::Git(git::open(final_root.clone()).await?)
                        };
                        final_root.clone()
                    } else {
                        // Both hooks consume the same dependency-completion-ordered
                        // runtimepath. Construct it once for this snapshot job.
                        let rtp = build_runtimepaths(
                            &worktree_path,
                            cache_dir,
                            &dependency_cachedirs,
                            catalogs,
                        )
                        .await;
                        // lua_post_update は update 検知時のみ building worktree で実行。
                        if update && let Some(lua_post_update) = lua_post_update.as_deref() {
                            let id = Arc::new(format!("{logid} (lua_post_update)"));
                            let result: Result<(), Error> = {
                                let id = id.clone();
                                async {
                                    let path =
                                        create_lua_build_script(lua_post_update, &rtp).await?;
                                    let _build = super::util::resources::build().await?;
                                    let code = execute(
                                        lua_build_nvim_command(path.as_os_str()),
                                        worktree_path.clone(),
                                        move |(stdtype, line)| {
                                            msg(Message::CacheBuildProgress {
                                                id: id.clone(),
                                                stdtype,
                                                line,
                                            });
                                        },
                                    )
                                    .await;
                                    let _ = tokio::fs::remove_file(&path).await;
                                    let code = code?;
                                    if code != 0 {
                                        return Err(Error::BuildLuaScriptFailed {
                                            code,
                                            repo: repo_name.clone(),
                                        });
                                    }
                                    Ok(())
                                }
                            }
                            .await;
                            msg(Message::CacheBuildFinished {
                                id,
                                success: result.is_ok(),
                            });
                            result?;
                        }

                        crate::rsplug::perf::failpoint("build_before")?;
                        build::run_repo_build(
                            &build,
                            lua_build.as_deref(),
                            worktree_path.clone(),
                            rtp,
                            &logid,
                            &repo_name,
                        )
                        .await?;
                        crate::rsplug::perf::failpoint("build_after")?;

                        // build 後 dirty を反映した最終 identity → key へ原子リネーム。
                        // 失敗しても final_root は作られない。
                        drop(repository);
                        tokio::fs::rename(worktree_path.as_ref(), final_root.as_ref()).await?;
                        if let Some(worktree) = &mut building_worktree {
                            worktree.disarm();
                        }
                        if let Some(cell) = &build_cell {
                            let _ = cell.set(Ok(()));
                        }
                        // Plain は `.git` 無しで開き直せない。Git のみ git::open する。
                        repository = if is_plain {
                            MaterializedRepo::Plain
                        } else {
                            MaterializedRepo::Git(git::open(final_root.clone()).await?)
                        };
                        final_root.clone()
                    }
                } else {
                    worktree_path.clone()
                };

                // Plain built snapshots need a content identity. Build the
                // inventory once and retain it for publication instead of
                // doing a second recursive content-hash walk.
                let mut prepared_manifest = None;
                let plain_content_digest = if is_plain && has_build {
                    let manifest_path = snapshot_root_path.join(MANIFEST_FILE);
                    let cached_digest = tokio::fs::read(&manifest_path)
                        .await
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<SnapshotManifest>(&bytes).ok())
                        .filter(|manifest| manifest.validate())
                        .and_then(|manifest| manifest.content_digest);
                    if cached_digest.is_some() {
                        cached_digest
                    } else {
                        let (manifest, digest) = SnapshotManifest::build_with_content_digest(
                            snapshot_root_path.as_ref(),
                            dotgit,
                            RSPLUG_BUILD_SUCCESS_FILE,
                            true,
                        )
                        .await?;
                        prepared_manifest = Some(manifest);
                        digest
                    }
                } else {
                    None
                };

                // --- 最終 identity と build 成功 marker (snapshot_root 単位, PLANS §11) ---
                let identity = build_repo_snapshot_identity(
                    &repository,
                    snapshot_root_path.as_ref(),
                    cachedir.clone(),
                    head_rev_str.as_bytes().to_vec(),
                    &build,
                    lua_build.as_deref(),
                    plain_content_digest,
                )
                .await?;
                if has_build {
                    tokio::fs::write(
                        snapshot_root_path.join(RSPLUG_BUILD_SUCCESS_FILE),
                        identity.plugin_id().as_str().as_bytes(),
                    )
                    .await?;
                }

                // Phase 2: snapshot が ready になったので manifest を記録する（best-effort cache）。
                // 以降の merge/copy 計画は manifest からパス集合を引ける（Part B）。欠損時は filesystem
                // fallback。既存 snapshot の再利用時は書き込みを省き、重複 walk を避ける。
                crate::rsplug::perf::failpoint("inventory_write_before")?;
                let manifest_path = snapshot_root_path.join(MANIFEST_FILE);
                if let Some(manifest) = prepared_manifest {
                    let _ = manifest.write(snapshot_root_path.as_ref()).await;
                } else if !tokio::fs::try_exists(&manifest_path).await.unwrap_or(false) {
                    let _ = SnapshotManifest::build_and_write(
                        snapshot_root_path.as_ref(),
                        dotgit,
                        RSPLUG_BUILD_SUCCESS_FILE,
                    )
                    .await;
                }
                crate::rsplug::perf::failpoint("inventory_write_after")?;
                // per-repo latest-snapshot index: `<repo>/latest-snapshot` に snapshot_key を記録する。
                // worktrees/ を scan せずに最新 snapshot を特定できる（best-effort）。
                if let (Some(worktrees), Some(key)) =
                    (snapshot_root_path.parent(), snapshot_root_path.file_name())
                    && let Some(repo_root) = worktrees.parent()
                    && let Some(key) = key.to_str()
                {
                    let _ = publish_latest_snapshot(repo_root, key).await;
                }

                // --- ステージ6: LoadedPlugin 構築（plugin_id 決定の核心） ---
                // filesource/entries/lazy_type 合成/FileItem 構築/通知は assemble_loaded_plugin 内へ
                // 抽出した。計算式・順序は旧インライン実装と完全同一（plugin_id 安定性）。
                let relative = snapshot_root_path
                    .strip_prefix(cache_dir)
                    .map_err(std::io::Error::other)?
                    .to_path_buf();
                let snapshot = selection::Snapshot::remote(relative, &identity, &canonical);
                let runtime_identity = snapshot.identity();
                catalogs.ready.lock().await.insert(id, snapshot);
                let loaded = assembly::assemble_loaded_plugin(
                    &snapshot_root_path,
                    &runtime_identity,
                    catalogs,
                    dotgit,
                    &merge,
                    lazy_type,
                    source_name,
                    script,
                    order,
                    merge_enabled,
                    was_updated,
                    was_installed,
                    &logid,
                )
                .await?;
                let lock_info = Some((canonical, head_rev_str));

                Ok(Some((loaded, lock_info)))
            }
        }
    }
}

/// リモート解決のバックエンド (PLANS U2 step 7)。
#[derive(Clone, Copy, Debug)]
enum ResolutionBackend {
    /// lockfile / preresolved OID（GraphQL・full-hash rev 含む）。リモート解決なし。
    Locked,
    /// 既存 snapshot の commit 再利用（リモート解決なし、no-change）。
    Cached,
    /// GitHub REST API で解決。
    Api,
    /// git smart HTTP / ls-remote で解決。
    Git,
}

/// リポジトリの変更状態 (PLANS U2 step 7)。`Missing`（= 未インストールでスキップ）は
/// `resolve_target_commit` の `Ok(None)` で表現する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChangeStatus {
    /// OID が変化した、または新規 install。
    Changed,
    /// 既存 snapshot と同一 OID（更新不要）。
    Unchanged,
}

/// target commit 解決の結果（ステージ1, PLANS U2 step 7）。canonical ID・OID・解決バックエンド・
/// 旧 OID・変更状態を運び、LATE/main がインストール状態を再計算せずに変更選別できるようにする。
/// `resolve_target_commit` の `Ok(None)` が `Plugin::load` のスキップ（`Ok(None)`）を表す。
struct ResolvedRevision {
    canonical: String,
    oid: Oid,
    backend: ResolutionBackend,
    old_oid: Option<Oid>,
    status: ChangeStatus,
    /// 従来通り lua_post_update 実行判定・通知に使う。
    was_updated: bool,
    /// 従来通り 新規 install 通知に使う。
    was_installed: bool,
}

/// EARLY 相（rev 解決 → fetch/materialize）の成果物。BUILD・identity 計算・assemble は
/// 未実行で LATE 相へ回す。**依存情報（`dependency_cachedirs`）・`order`・集約 `lazy_type`
/// は一切含まない**（FACT 1: fetch/materialize/identity-core は依存不要）。LATE 相がこれと
/// 確定済み `Plugin` フィールドで build/assemble を行う。
pub(crate) struct MaterializeOutcome {
    /// Resolved target and deterministic changed selection carried from EARLY.
    /// LATE does not re-read installed state or recompute the remote result.
    revision: ResolvedRevision,
    /// materialize 済み worktree。`has_build` なら一時 `building` worktree、
    /// それ以外（reuse/no-build）は `final_root` と同一。
    worktree_path: Arc<Path>,
    /// 実体化された snapshot バックエンド。BUILD 後に reopen される。
    repository: MaterializedRepo,
    /// build/lua_build があるか（build 成功 marker 書き込みの判定）。
    has_build: bool,
    /// LATE 相で実際に BUILD（lua_post_update/run_repo_build/rename）を実行するか。
    /// 新規 has-build materialize のみ true（reuse は既存 snapshot を使い build をスキップ）。
    needs_build: bool,
    /// tarball（Plain）由來か。`has_build` 時の rename 後 reopen 判定に使う。
    is_plain: bool,
    /// 最終配置先。`has_build` なら rename 先、それ以外は `worktree_path` と同一。
    final_root: Arc<Path>,
    /// repo のキャッシュ相対パス（identity 計算用）。
    cachedir: PathBuf,
    /// HEAD commit ハッシュ文字列（identity・lock_info 用）。
    head_rev_str: String,
    /// ログ/エラー表示用。
    logid: String,
    repo_name: Arc<str>,
    /// lock key 用 canonical identity。
    canonical: String,
}

/// EARLY 相の結果。LATE 相への引き継ぎを3ケースで表現する。
#[allow(clippy::large_enum_variant)]
pub(crate) enum EarlyOutcome {
    /// repo 無し（script-only）。LATE で `LoadedPlugin` を構築
    /// （`order`/`lazy_type` は resolve 確定済みなので plugin_id は安定）。
    ScriptOnly,
    /// `resolve_target_commit`/`materialize` で未インストール等によりスキップ（`Ok(None)`）。
    /// canon_to_remove 判定は main.rs の load_one が既存ロジック（repo_canon）で行うため、
    /// ここでは canonical を持たない。
    Skipped,
    /// materialize 完了。LATE で BUILD + assemble。`guard` は Loading 進捗バーの稼働区間
    /// （EARLY で確保し LATE 終了まで保持して、従来 `Plugin::load` の RunningGuard ライフサイクルを維持）。
    Materialized {
        guard: RunningGuard,
        outcome: MaterializeOutcome,
    },
}

/// ステージ1: target commit 解決。install/update/locked の分岐とリモート解決。
///
/// まずインストール状態（= 既存 snapshot worktree の有無）で分岐する。locked は lockfile
/// の rev をそのまま使い（cache 不足は後段でエラー）、update はインストール済みならリモートの
/// 最新を fetch して更新する（未インストールは対象外＝スキップ。`-u` 単独で新規 install はしない）。
/// install は未インストールならリモートから新規 fetch する。それ以外(通常起動) は既存 snapshot
/// の commit をそのまま使い、無ければスキップ。
///
/// 戻り [`ResolvedRevision`] は canonical ID・OID・バックエンド・旧 OID・変更状態を運び、
/// 以降の LATE/main がインストール状態を再計算せずに変更選別できるようにする (PLANS U2 step 7)。
/// `Ok(None)` = スキップ（未インストール等）。ネットワーク許可・サンプル計上は
/// [`resolve_remote_oid`] 内の [`NetworkLimits::run`] に一元化し、ここではpermit を保持しない。
#[allow(clippy::too_many_arguments)]
async fn resolve_shared_remote_oid(
    catalogs: &SnapshotCatalogCache,
    canonical: &str,
    rev: &Option<Arc<str>>,
    network: &adaptive_semaphore::NetworkLimits,
    breaker: &util::github::CircuitBreaker,
    http_client: &reqwest::Client,
    url: &Arc<str>,
    token: &Option<Arc<str>>,
) -> Result<(Oid, ResolutionBackend), Error> {
    let cell = catalogs.resolution_cell(canonical, rev).await;
    if cell.get().is_some() {
        crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::DuplicateResolutionJob);
    }
    let result = cell
        .get_or_init(|| async {
            resolve_remote_oid(network, breaker, http_client, url, rev, token)
                .await
                .map_err(|error| Arc::<str>::from(error.to_string()))
        })
        .await;
    match result {
        Ok(value) => Ok(*value),
        Err(error) => Err(Error::Io(std::io::Error::other(error.as_ref()))),
    }
}

// Plugin::load からの抽出。引数過多は LoadCtx 構造体化（巨大化）より局所的と判断し allow する。
#[allow(clippy::too_many_arguments)]
async fn resolve_target_commit(
    catalog: &SnapshotCatalog,
    url: &Arc<str>,
    rev: &Option<Arc<str>>,
    token: &Option<Arc<str>>,
    network: &adaptive_semaphore::NetworkLimits,
    breaker: &util::github::CircuitBreaker,
    http_client: &reqwest::Client,
    install: bool,
    update: bool,
    locked_rev: Option<&str>,
    source_name: &Option<String>,
    logid: &str,
    canonical: String,
    catalogs: &SnapshotCatalogCache,
) -> Result<Option<ResolvedRevision>, Error> {
    use crate::log::{Message, msg};

    let invalid_data =
        |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, msg));

    let resolved = if let Some(locked_rev) = locked_rev {
        if !util::github::is_full_hex_hash(locked_rev) {
            return Err(invalid_data(format!(
                "Locked revision must be full hash for {}: got {}",
                url, locked_rev
            )));
        }
        let oid = Oid::from_str(locked_rev).map_err(Error::Git2)?;
        // locked_rev は --lock 由来（lock 固定）または preresolved（GraphQL、--install/--update）。
        // 未インストール時は通常経路と同じセマンティクス:
        //   - install     : 新規 fetch（was_installed=true で lua_post_update 実行）。
        //   - update 単独 : 新規 install しない（スキップ）。
        //   - --lock 単独 : キャッシュ前提なのでキャッシュ不足はエラー。
        match catalog.latest_oid().await {
            // インストール済み。update=true なら preresolved: 既存 snapshot と比較して
            // 「実際に更新された」を立て、lua_post_update を実行させる（新規 fetch 時のみ）。
            Some(existing) => {
                let was_updated = update && existing != oid;
                ResolvedRevision {
                    canonical,
                    oid,
                    backend: ResolutionBackend::Locked,
                    old_oid: Some(existing),
                    status: if was_updated {
                        ChangeStatus::Changed
                    } else {
                        ChangeStatus::Unchanged
                    },
                    was_updated,
                    was_installed: false,
                }
            }
            None if install => ResolvedRevision {
                canonical,
                oid,
                backend: ResolutionBackend::Locked,
                old_oid: None,
                status: ChangeStatus::Changed,
                was_updated: false,
                was_installed: true,
            },
            None if update => {
                // 未インストール + --update 単独: 新規 install はしない
                // （防御。通常は main.rs で GraphQL 対象外になり、この経路には来ない）。
                msg(Message::PluginNotInstalled(display_name(
                    source_name,
                    logid,
                )));
                return Ok(None);
            }
            None => {
                // 未インストール + --lock 単独: キャッシュ前提なのでエラー。
                return Err(invalid_data(format!(
                    "Missing cached repository for locked revision: {}",
                    url
                )));
            }
        }
    } else {
        match catalog.latest_oid().await {
            Some(existing) if update => {
                msg(Message::Cache("Updating", url.clone()));
                let (oid, backend) = resolve_shared_remote_oid(
                    catalogs,
                    &canonical,
                    rev,
                    network,
                    breaker,
                    http_client,
                    url,
                    token,
                )
                .await?;
                msg(Message::Cache("Updating:done", url.clone()));
                // リモートの最新 rev が既存 snapshot と異なれば「実際に更新された」。
                let was_updated = existing != oid;
                ResolvedRevision {
                    canonical,
                    oid,
                    backend,
                    old_oid: Some(existing),
                    status: if was_updated {
                        ChangeStatus::Changed
                    } else {
                        ChangeStatus::Unchanged
                    },
                    was_updated,
                    was_installed: false,
                }
            }
            Some(existing) => ResolvedRevision {
                canonical,
                oid: existing,
                backend: ResolutionBackend::Cached,
                old_oid: Some(existing),
                status: ChangeStatus::Unchanged,
                was_updated: false,
                was_installed: false,
            },
            None if install => {
                msg(Message::Cache("Updating", url.clone()));
                let (oid, backend) = resolve_shared_remote_oid(
                    catalogs,
                    &canonical,
                    rev,
                    network,
                    breaker,
                    http_client,
                    url,
                    token,
                )
                .await?;
                msg(Message::Cache("Updating:done", url.clone()));
                ResolvedRevision {
                    canonical,
                    oid,
                    backend,
                    old_oid: None,
                    status: ChangeStatus::Changed,
                    was_updated: false,
                    was_installed: true,
                }
            }
            None => {
                // 未インストール。install も update(既存更新) も対象外なのでスキップ。
                msg(Message::PluginNotInstalled(display_name(
                    source_name,
                    logid,
                )));
                return Ok(None);
            }
        }
    };
    Ok(Some(resolved))
}

/// ステージ6: snapshot から `LoadedPlugin` を構築する（**plugin_id 決定の核心**）。
///
/// `read_dir` → `entries.sort()`（決定論的順序）→ `extract_unique_lua_modules_from_snapshot`
/// による lazy_type 合成 → `FileItem` 構築 → `HowToPlaceFiles` → `LoadedPlugin` 生成。
/// 計算式・フィールド値・順序は旧 `Plugin::load` インライン実装と完全同一（plugin_id 安定性）。
/// 抽出により、この plugin_id 決定経路がダミー identity/snapshot_root で単体テスト可能になった。
// Plugin::load からの抽出。引数過多は LoadCtx 構造体化（巨大化）より局所的と判断し allow する。
#[allow(clippy::too_many_arguments)]
async fn assemble_loaded_plugin(
    snapshot_root_path: &Arc<Path>,
    identity: &RepoSnapshotIdentity,
    catalogs: &SnapshotCatalogCache,
    dotgit: bool,
    merge: &MergeConfig,
    mut lazy_type: LazyType,
    source_name: Option<String>,
    script: SetupScript,
    order: usize,
    merge_enabled: bool,
    was_updated: bool,
    was_installed: bool,
    logid: &str,
) -> Result<LoadedPlugin, Error> {
    use crate::log::{Message, msg};

    crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::SnapshotWalk);

    // ls-files 列挙を廃止し、snapshot ルート直下を read_dir で1階層列挙する。
    // ディレクトリ（lua/plugin 等）も1エントリにまとめ、install で copy_tree する
    //（ファイル数分の syscall を削減）。`doc` だけは盗み集約のため個別ファイルに展開する（下記）。
    // target/ 等の build 成果物は ignore 対象外なので pack に残る。.rsplug_build_success は
    // ignore.gitignore で除外される。`.git` は通常 ignore 対象だが、dotgit=true のときは
    // 例外扱いせず通常ディレクトリと同じくエントリに含める。
    // A valid inventory is the authoritative immutable snapshot view.  It avoids
    // re-reading the root, lua/, and doc/ trees on every warm refresh; an absent or
    // invalid cache deliberately falls back to the historical filesystem path.
    let inventory = catalogs
        .inventory(snapshot_root_path.as_ref().to_path_buf())
        .await;
    let filesource = Arc::new(FileSource::Directory {
        path: snapshot_root_path.clone(),
        inventory: inventory.clone(),
        handle: inventory.clone().map(|inventory| {
            Arc::new(SnapshotHandle {
                root: snapshot_root_path.clone(),
                identity: identity.clone(),
                inventory,
            })
        }),
    });
    let (entries, mut manifest_doc_entries, lua_modules) = if let Some(manifest) = &inventory {
        let mut top = manifest
            .entries
            .iter()
            .filter(|entry| entry.path.parent() == Some(Path::new("")))
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>();
        top.sort();
        let docs = inventory::manifest_doc_entries(manifest, &filesource, identity);
        let lua = inventory::manifest_lua_modules(manifest);
        (top, Some(docs), lua)
    } else {
        let mut top = Vec::new();
        let mut rd = tokio::fs::read_dir(snapshot_root_path.as_ref()).await?;
        while let Some(entry) = rd.next_entry().await? {
            top.push(PathBuf::from(entry.file_name()));
        }
        top.sort();
        (
            top,
            None,
            inventory::extract_unique_lua_modules_from_snapshot(snapshot_root_path.as_ref()).await,
        )
    };
    for luam in lua_modules {
        lazy_type &= LoadEvent::LuaModule(LuaModule(luam.into()));
    }
    // 各トップレベルエントリを配置対象に組み立てる。`doc` だけは例外:
    // 「盗んで」`_rsplug:doc` start プラグインへ集約するため、sealed-dir 1エントリではなく
    // 個別ファイル（`doc/<rel>`）に展開する（`LazyRegistration::create` の `starts_with("doc/")` 盗みを効かせる）。
    // それ以外は sealed-dir のまま（install で copy_tree が clonefile/per-file copy で配置）。
    let mut file_entries: Vec<(PathBuf, FileItem)> = Vec::with_capacity(entries.len());
    for name in &entries {
        // Phase 2 の manifest は cache 内部ファイル。pack に含めず、全プラグインで
        // 同 path が衝突してマージを阻害する原因にもしないため、列挙から除外する。
        if name == Path::new(MANIFEST_FILE) {
            continue;
        }
        // dotgit=true なら `.git` を ignore から救出して通常エントリに含める。
        if !(dotgit && name == Path::new(".git") || !merge.ignore.matched(name)) {
            continue;
        }
        if name == Path::new("doc") {
            if let Some(docs) = manifest_doc_entries.take() {
                file_entries.extend(docs);
            } else {
                file_entries.extend(
                    inventory::doc_file_entries(snapshot_root_path.as_ref(), &filesource, identity)
                        .await,
                );
            }
        } else {
            file_entries.push((
                name.clone(),
                FileItem::new(
                    filesource.clone(),
                    FileIdentity::RepoFile(RepoFileIdentity::new(identity.clone(), name.clone())),
                    MergeType::Conflict,
                ),
            ));
        }
    }
    let files: HowToPlaceFiles = HowToPlaceFiles::CopyEachFile(file_entries.into_iter().collect());

    // ロード成功が確定したので、実際に更新/新規インストールされたプラグインを
    // サマリーへ通知する。早帰り(Ok(None))経路には到達しない＝スキップしたものは報告しない。
    if was_updated {
        msg(Message::PluginUpdated(display_name(&source_name, logid)));
    } else if was_installed {
        msg(Message::PluginInstalled(display_name(&source_name, logid)));
    }

    Ok(LoadedPlugin {
        source_names: source_name.into_iter().collect(),
        files,
        lazy_type,
        script,
        order,
        merge_enabled,
        is_lazy_registration: false,
        dotgit,
    })
}

/// フェッチに必要なコンテキスト（GitFetch / TarballFetch 共通）。
/// `Plugin::load` で組み立ててヘルパーに渡すことで引数過多を避ける。
struct FetchCtx<'a> {
    url: &'a Arc<str>,
    oid: Oid,
    source_git: &'a Path,
    canonical: &'a str,
    token: &'a Option<Arc<str>>,
    source_name: &'a Option<String>,
    network: &'a adaptive_semaphore::NetworkLimits,
    http_client: &'a reqwest::Client,
    install: bool,
    update: bool,
    locked: bool,
    dotgit: bool,
    logid: &'a str,
    jobs: &'a SnapshotCatalogCache,
}

/// リモートの最新コミットハッシュを解決する (PLANS U2 step 5)。
///
/// GitHub HTTPS + token かつサーキットブレーカーが閉じていれば REST API（軽量・1リクエスト）
/// を試行する。一時エラー（5xx・ネットワーク）は少額の決定的再試行予算内で再試行し、
/// レートリミットはブレーカーを開いて Git フォールバックへ、認証/404/無効 ref は即フォールバック
/// する（盲目的再試行しない）。ワイルドカード ref・ブレーカー開放時は Git に直行する。
/// いずれの経路も最終的に git protocol (`ls_remote`) で解決する。戻り値は OID と使用バックエンド。
///
/// 各ネットワーク操作（API 解決・ls-remote）は [`NetworkLimits::run`] を通過し、
/// global 上限 + per-host 上限の許可を 1 つずつ消費して適応サンプルを正確に 1 つ寄与する。
async fn resolve_remote_oid(
    network: &adaptive_semaphore::NetworkLimits,
    breaker: &util::github::CircuitBreaker,
    http_client: &reqwest::Client,
    url: &Arc<str>,
    rev: &Option<Arc<str>>,
    token: &Option<Arc<str>>,
) -> Result<(Oid, ResolutionBackend), Error> {
    use super::util::{git, github};

    const API_HOST: &str = "api.github.com";
    const MAX_TRANSIENT_RETRIES: usize = 2;

    // GitHub HTTPS + token かつブレーカー閉鎖時のみ REST API を試行。
    if github::supports_tarball(url) && token.is_some() && !breaker.is_open() {
        // ワイルドカード ref（`*` を含む）は REST API で解決できない → git protocol。
        let is_wildcard = rev.as_deref().is_some_and(|r| r.contains('*'));
        if !is_wildcard {
            let mut attempt = 0usize;
            loop {
                crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::RestResolveRequest);
                let result = network
                    .run(API_HOST, async {
                        github::resolve_rev_via_api(
                            http_client,
                            url,
                            rev.as_deref(),
                            token.as_deref(),
                        )
                        .await
                    })
                    .await;
                match result {
                    Ok(oid_str) => {
                        let oid = Oid::from_str(&oid_str).map_err(Error::Git2)?;
                        return Ok((oid, ResolutionBackend::Api));
                    }
                    Err(err) => {
                        match github::api_error_policy(&err, attempt, MAX_TRANSIENT_RETRIES) {
                            github::ApiFallbackPolicy::Retry => {
                                tokio::time::sleep(github::transient_backoff(attempt)).await;
                                attempt += 1;
                            }
                            github::ApiFallbackPolicy::RateLimited => {
                                // レートリミット → ブレーカーを開き、以降は Git フォールバックへ直行。
                                breaker.trip();
                                break;
                            }
                            github::ApiFallbackPolicy::GiveUp => {
                                // 認証/404/その他、または一時エラー予算切れ → Git フォールバック。
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::LsRemoteRequest);
    // フォールバック: git smart HTTP protocol (ls_remote)。ホスト別上限の下で実行。
    let host = util::repo::host_of(url);
    let oid = network
        .run(&host, async {
            git::ls_remote(url.clone(), rev.clone(), token.clone()).await
        })
        .await?;
    Ok((oid, ResolutionBackend::Git))
}

/// 戻り値 `Ok(true)` = source.git に oid を fetch 済み、`Ok(false)` = 未インストールなのでスキップ。
/// `Err` = locked で cache 不足、または fetch 失敗。
#[cfg(test)]
#[allow(dead_code)]
async fn ensure_source_git(ctx: &FetchCtx<'_>) -> Result<bool, Error> {
    let cell = ctx
        .jobs
        .acquisition_cell(ctx.source_git, ctx.oid, ctx.dotgit)
        .await;
    let result = cell
        .get_or_init(|| async {
            ensure_source_git_inner(ctx)
                .await
                .map_err(|error| Arc::from(error.to_string()))
        })
        .await;
    result
        .clone()
        .map_err(|message| Error::Io(std::io::Error::other(message.as_ref())))
}

#[cfg(test)]
#[allow(dead_code)]
async fn ensure_source_git_inner(ctx: &FetchCtx<'_>) -> Result<bool, Error> {
    use super::util::git;
    use crate::log::{Message, msg};

    let source_lock = ctx.jobs.source_git_lock(ctx.source_git);
    let _source_guard = source_lock.lock().await;

    let mut repo = match git::open_source(ctx.source_git).await {
        Ok(r) => r,
        Err(_) if ctx.install || ctx.update => {
            let _git = super::util::resources::git().await?;
            msg(Message::Cache("Initializing", ctx.url.clone()));
            git::init_source(ctx.source_git, ctx.url).await?
        }
        Err(_) if ctx.locked => {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Missing cached repository for locked revision: {}", ctx.url),
            )));
        }
        Err(_) => {
            msg(Message::PluginNotInstalled(display_name(
                ctx.source_name,
                ctx.logid,
            )));
            return Ok(false);
        }
    };
    if repo.contains_oid(ctx.oid).await? {
        return Ok(true);
    }
    {
        let _git = super::util::resources::git().await?;
        msg(Message::Cache("Fetching", ctx.url.clone()));
        crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::GitFetch);
        let host = util::repo::host_of(ctx.url);
        ctx.network
            .run(&host, repo.fetch_oid(ctx.oid, ctx.token.clone()))
            .await?;
        msg(Message::Cache("Fetching:done", ctx.url.clone()));
    }
    Ok(true)
}

/// 実体化された snapshot のバックエンド。
/// `Git` = source.git 経由の worktree（`.git` 有り）。`Plain` = tarball 展開のみ（`.git` 無し、Phase 7）。
/// identity/dirty の計算が異なる: `Git` は git diff、`Plain` はファイル内容ハッシュ。
enum MaterializedRepo {
    Git(util::git::Repository),
    Plain,
}

#[derive(Clone, Debug)]
struct MaterializedSnapshot {
    root: Arc<Path>,
    plain: bool,
}

/// snapshot worktree を `dest` に実体化し、そのバックエンド [`MaterializedRepo`] を返す。
/// `use_tarball` なら TarballFetch を試行（成功すれば `.git` を作らない `Plain`）、
/// 失敗時は GitFetch（source.git）にフォールバック（`Git`）。
/// `use_tarball` でない場合は source.git 経由で init_snapshot する（呼出元で source.git 確保済みが前提、`Git`）。
/// 戻り値 `Ok(None)` = 未インストールスキップ。
#[cfg(test)]
#[allow(dead_code)]
async fn materialize(
    ctx: &FetchCtx<'_>,
    dest: &Path,
    use_tarball: bool,
) -> Result<Option<MaterializedRepo>, Error> {
    use super::util::git;

    let key = MaterializationKey {
        canonical: ctx.canonical.to_owned(),
        oid: ctx.oid.to_string(),
        use_tarball,
        dotgit: ctx.dotgit,
        destination: dest.to_path_buf(),
    };
    let cell = ctx.jobs.materialization_cell(key).await;
    if cell.get().is_some() {
        crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::DuplicateMaterializeJob);
    }
    let result = cell
        .get_or_init(|| async {
            materialize_inner(ctx, dest, use_tarball)
                .await
                .map_err(|error| Arc::<str>::from(error.to_string()))
        })
        .await;
    let snapshot = result
        .clone()
        .map_err(|message| Error::Io(std::io::Error::other(message.as_ref())))?;
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    if snapshot.plain {
        Ok(Some(MaterializedRepo::Plain))
    } else {
        Ok(Some(MaterializedRepo::Git(git::open(snapshot.root).await?)))
    }
}

#[cfg(test)]
#[allow(dead_code)]
async fn materialize_inner(
    ctx: &FetchCtx<'_>,
    dest: &Path,
    use_tarball: bool,
) -> Result<Option<MaterializedSnapshot>, Error> {
    use super::util::{fetch::TarballFetch, git};
    use crate::log::{Message, msg};

    let _materialize_guard = ctx.jobs.materialize_lock(dest).lock_owned().await;
    // Duplicate specs can arrive at this boundary concurrently. Once the first
    // waiter has published the immutable destination, reuse it instead of
    // downloading/extracting the same revision again.
    if tokio::fs::try_exists(dest).await.unwrap_or(false) {
        crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::DuplicateMaterializeJob);
        let plain = !tokio::fs::try_exists(dest.join(".git"))
            .await
            .unwrap_or(false);
        return Ok(Some(MaterializedSnapshot {
            root: Arc::from(dest.to_path_buf()),
            plain,
        }));
    }

    if use_tarball {
        crate::rsplug::perf::failpoint("materialize_before")?;
        let tarball_ok = {
            msg(Message::Cache("Fetching", ctx.url.clone()));
            let head_rev = ctx.oid.to_string();
            crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::TarballFetch);
            // The network permit covers only the file-backed HTTP download.
            // Extraction is CPU/disk bound and runs afterwards under the
            // tarball extractor's independent bounded semaphore.
            let download = ctx
                .network
                .run(
                    "codeload.github.com",
                    TarballFetch.download(
                        ctx.http_client,
                        ctx.url.as_ref(),
                        &head_rev,
                        dest,
                        ctx.token.as_deref(),
                    ),
                )
                .await;
            let tarball_ok = match download {
                Ok(archive) => archive.extract_to_snapshot(dest).await.is_ok(),
                Err(_) => false,
            };
            if tarball_ok {
                msg(Message::Cache("Fetching:done", ctx.url.clone()));
            }
            crate::rsplug::perf::incr(if tarball_ok {
                crate::rsplug::perf::PerfOp::PermitSuccess
            } else {
                crate::rsplug::perf::PerfOp::PermitError
            });
            tarball_ok
        };
        if tarball_ok {
            // Phase 7: tarball は `.git` を作らない。identity/dirty は内容ハッシュで計算。
            return Ok(Some(MaterializedSnapshot {
                root: Arc::from(dest.to_path_buf()),
                plain: true,
            }));
        }
        // TarballFetch 失敗 → GitFetch（source.git）にフォールバック
        if !ensure_source_git(ctx).await? {
            return Ok(None);
        }
    }

    let _git = super::util::resources::git().await?;
    crate::rsplug::perf::failpoint("materialize_after")?;
    git::init_snapshot(dest.to_path_buf(), ctx.source_git, ctx.oid).await?;
    Ok(Some(MaterializedSnapshot {
        root: Arc::from(dest.to_path_buf()),
        plain: false,
    }))
}

/// 未インストール警告の表示名。`source_name`（`dep_name` 由来）を優先し、
/// script-only プラグインなどで `None` の場合は logid にフォールバックする。
fn display_name(source_name: &Option<String>, logid: &str) -> Arc<str> {
    match source_name {
        Some(name) => Arc::from(name.as_str()),
        None => Arc::from(logid),
    }
}

/// Loading 全体進捗バーの「稼働中」区間を +1 / -1 する RAII ガード。
///
/// fetch 許可を取得してネットワーク実作業に入った時点で `new()` が +1 し
/// （`LoadPluginRunning`）、`load()` の戻りとともに `Drop` が -1 する
/// （`LoadPluginRunningDone`）。成功・エラー全経路で対になる。
pub(crate) struct RunningGuard;

impl RunningGuard {
    fn new() -> Self {
        crate::log::msg(crate::log::Message::LoadPluginRunning);
        RunningGuard
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        crate::log::msg(crate::log::Message::LoadPluginRunningDone);
    }
}

/// build 中の一時 worktree: `worktrees/.building-<pid>-<nonce>` (PLANS §7)。
/// `worktrees/` 内の hidden directory なので scan 対象にならない（先頭 `.`）。
fn building_worktree_dir(worktrees: &Path, snapshot_key: &str) -> PathBuf {
    // Keep the path process-private for cross-process safety, but stable for
    // duplicate specs in one scheduler run. The materialize job lock then
    // coalesces the checkout/extraction before the build lock coalesces the
    // mutable build and final publication.
    let key = util::hash::digest_hash_hex_string(&snapshot_key);
    worktrees.join(format!(".building-{}-{}", std::process::id(), key))
}

/// repo の `build`(sh) と `lua_build` を `workdir` で実行する。
/// `runtimepaths` は lua_build 実行時に nvim の runtimepath に追加する（依存先 snapshot 含む）。
#[cfg(test)]
#[allow(dead_code)]
async fn run_repo_build(
    build: &[String],
    lua_build: Option<&str>,
    workdir: Arc<Path>,
    runtimepaths: Vec<PathBuf>,
    logid: &str,
    repo_name: &Arc<str>,
) -> Result<(), Error> {
    use crate::{
        log::{Message, msg},
        rsplug::util::execute,
    };
    // build プロセスは CPU+IO 重めなので CPU の半分（最低1）に制限する（Phase 1）。
    // run_repo_build は build(sh) と lua_build を順に実行するので、関数先頭で1つ取得する。
    let _build = super::util::resources::build().await?;

    if !build.is_empty() {
        let id = Arc::new(format!("{logid} (sh)"));
        let result: Result<(), Error> = {
            let id = id.clone();
            let build = build.to_vec();
            async {
                let code = execute(build.iter(), workdir.clone(), move |(stdtype, line)| {
                    msg(Message::CacheBuildProgress {
                        id: id.clone(),
                        stdtype,
                        line,
                    });
                })
                .await?;
                if code != 0 {
                    return Err(Error::BuildScriptFailed {
                        code,
                        build,
                        repo: repo_name.clone(),
                        output: "(test-only legacy build runner does not retain output)"
                            .to_string(),
                    });
                }
                Ok(())
            }
        }
        .await;
        msg(Message::CacheBuildFinished {
            id,
            success: result.is_ok(),
        });
        result?;
    }

    if let Some(lua_build) = lua_build {
        let id = Arc::new(format!("{logid} (lua)"));
        let result: Result<(), Error> = {
            let id = id.clone();
            async {
                let lua_build_path = create_lua_build_script(lua_build, &runtimepaths).await?;
                let code = execute(
                    lua_build_nvim_command(lua_build_path.as_os_str()),
                    workdir.clone(),
                    move |(stdtype, line)| {
                        msg(Message::CacheBuildProgress {
                            id: id.clone(),
                            stdtype,
                            line,
                        });
                    },
                )
                .await;
                let _ = tokio::fs::remove_file(&lua_build_path).await;
                let code = code?;
                if code != 0 {
                    return Err(Error::BuildLuaScriptFailed {
                        code,
                        repo: repo_name.clone(),
                    });
                }
                Ok(())
            }
        }
        .await;
        msg(Message::CacheBuildFinished {
            id,
            success: result.is_ok(),
        });
        result?;
    }

    Ok(())
}

/// build 用 runtimepath を組み立てる: 自 snapshot を先頭に、依存先 snapshot を重複なしで追加。
/// 依存先 snapshot は best-effort で各依存先 repo の `worktrees/` から最新を探す
/// （DAG は build 順序を表さないため、ロード順に依存しない）。
async fn build_runtimepaths(
    own: &Path,
    cache_dir: &Path,
    dependency_cachedirs: &[PathBuf],
    catalogs: &SnapshotCatalogCache,
) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    seen.insert(own.to_path_buf());
    out.push(own.to_path_buf());
    for dep_cachedir in dependency_cachedirs {
        let dep_root = cache_dir.join(dep_cachedir);
        if dep_cachedir.starts_with(".local")
            || dep_cachedir
                .parent()
                .is_some_and(|parent| parent.ends_with("worktrees"))
        {
            if seen.insert(dep_root.clone()) {
                out.push(dep_root);
            }
            continue;
        }
        let canonical = cachedir_to_canonical(dep_cachedir);
        let catalog = catalogs.get(dep_root, canonical).await;
        if let Some(dep_snap) = catalog.latest_dir().await
            && seen.insert(dep_snap.clone())
        {
            out.push(dep_snap);
        }
    }
    out
}

/// snapshot の `lua/` 直下から Lua module 名を抽出する。
/// `lua/<name>`（ディレクトリ）or `lua/<name>.lua`（ファイル）の stem を取る。
/// ls-files 廃止に伴い read_dir で取得する（`lua/` が無ければ空）。
/// `doc/` を再帰走査し、個別ファイルエントリ（key = `doc/<rel>`）を返す。
/// `LazyRegistration::create` が `doc/**` を盗んで `_rsplug:doc` start プラグインへ集約できるよう、
/// `doc` を sealed-dir 1エントリではなく個別ファイルとして列挙する
///（origin/main `collect_doc_files_from_root` 相当。同期 IO を避けるため async で走査）。
/// doc_root が無い/ディレクトリでなければ空。エラーは寛容に skip し得た分だけ返す。
async fn build_repo_snapshot_identity(
    repo: &MaterializedRepo,
    snapshot_root: &Path,
    repo_cache_dir: PathBuf,
    head_rev: Vec<u8>,
    build: &[String],
    lua_build: Option<&str>,
    plain_content_digest: Option<[u8; 16]>,
) -> Result<RepoSnapshotIdentity, Error> {
    let has_build = !build.is_empty() || lua_build.is_some();
    // Git は git diff、tarball（Plain）は build があればファイル内容ハッシュ（Phase 7）。
    let dirty_diff = match repo {
        MaterializedRepo::Git(g) => g.dirty_diff_hash().await?,
        MaterializedRepo::Plain if has_build => Some(match plain_content_digest {
            Some(digest) => digest,
            None => util::dirty_diff_from_content(snapshot_root).await?,
        }),
        MaterializedRepo::Plain => None,
    };

    Ok(RepoSnapshotIdentity::new(
        repo_cache_dir,
        head_rev,
        dirty_diff,
        Arc::<[String]>::from(build),
        lua_build.map(Into::into),
    ))
}

fn lua_build_nvim_command(lua_script_path: &OsStr) -> [Cow<'_, OsStr>; 8] {
    [
        Cow::Borrowed(OsStr::new("nvim")),
        Cow::Borrowed(OsStr::new("--headless")),
        Cow::Borrowed(OsStr::new("-u")),
        Cow::Borrowed(OsStr::new("NONE")),
        // ShaDa 無効化: 並列 build で複数 nvim が main.shada を奪い合い E138 が出るのを防ぐ。
        Cow::Borrowed(OsStr::new("-i")),
        Cow::Borrowed(OsStr::new("NONE")),
        Cow::Borrowed(OsStr::new("-l")),
        Cow::Borrowed(lua_script_path),
    ]
}

#[derive(TemplateSimple)]
#[template(path = "lua_build.stpl")]
#[template(escape = false)]
struct LuaBuildTemplate<'a> {
    runtimepaths: Vec<String>,
    lua_script: &'a str,
}

fn lua_build_wrapper(lua_script: &str, runtimepaths: &[PathBuf]) -> String {
    let quoted: Vec<String> = runtimepaths
        .iter()
        .map(|p| super::lazy_registration::lua_string(p.to_string_lossy()).to_string())
        .collect();
    LuaBuildTemplate {
        runtimepaths: quoted,
        lua_script,
    }
    .render_once()
    .unwrap_or_default()
}

async fn create_lua_build_script(
    lua_script: &str,
    runtimepaths: &[PathBuf],
) -> Result<PathBuf, std::io::Error> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let filename = format!("rsplug-build-lua-{}-{}.lua", std::process::id(), nonce);
    let path = std::env::temp_dir().join(filename);
    tokio::fs::write(&path, lua_build_wrapper(lua_script, runtimepaths)).await?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_url_default_cachedir_is_relative_to_repos_namespace() {
        let repo = RepoSource::from_str("https://gitlab.com/owner/plugin").unwrap();

        assert_eq!(
            repo.default_cachedir(),
            PathBuf::from("gitlab.com/owner/plugin")
        );
    }

    #[test]
    fn canonical_normalizes_repo_identity() {
        // GitHub shorthand（owner/repo のケースは保持）
        assert_eq!(
            RepoSource::from_str("owner/repo").unwrap().canonical(),
            "github.com/owner/repo"
        );
        // HTTPS + 末尾 .git 削除
        assert_eq!(
            RepoSource::from_str("https://github.com/o/r.git")
                .unwrap()
                .canonical(),
            "github.com/o/r"
        );
        // SSH + userinfo + .git → 同一 identity
        assert_eq!(
            RepoSource::from_str("ssh://git@github.com/o/r.git")
                .unwrap()
                .canonical(),
            "github.com/o/r"
        );
        // host 小文字化
        assert_eq!(
            RepoSource::from_str("https://GitHub.COM/o/r")
                .unwrap()
                .canonical(),
            "github.com/o/r"
        );
        // デフォルトポート削除
        assert_eq!(
            RepoSource::from_str("https://gitlab.com:443/o/r")
                .unwrap()
                .canonical(),
            "gitlab.com/o/r"
        );
        // 非デフォルトポート保持
        assert_eq!(
            RepoSource::from_str("https://gitlab.com:2222/o/r")
                .unwrap()
                .canonical(),
            "gitlab.com:2222/o/r"
        );
    }

    #[test]
    fn default_cachedir_matches_canonical_components() {
        // canonical() の `/` 区切り == default_cachedir() のコンポーネント。
        for s in [
            "owner/repo",
            "https://github.com/o/r.git",
            "https://gitlab.com:2222/o/r",
            "ssh://git@GitHub.COM/o/r.git",
        ] {
            let repo = RepoSource::from_str(s).unwrap();
            let path = repo.default_cachedir();
            assert!(path.is_relative());
            assert_eq!(
                cachedir_to_canonical(&path),
                repo.canonical(),
                "mismatch for {:?}",
                s
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn drive_letters_do_not_replace_the_cache_root() {
        let repo = RepoSource::from_str("file:///C:/source/plugin").unwrap();
        let path = repo.default_cachedir();
        assert!(
            path.components()
                .all(|item| matches!(item, std::path::Component::Normal(_)))
        );
        assert_eq!(cachedir_to_canonical(&path), repo.canonical());
    }

    #[test]
    fn is_github_https_classifies_correctly() {
        // GitHub shorthand — always HTTPS
        assert!(
            RepoSource::from_str("owner/repo")
                .unwrap()
                .is_github_https()
        );
        assert!(
            RepoSource::from_str("owner/repo@v1.0")
                .unwrap()
                .is_github_https()
        );

        // Git variant — HTTPS GitHub URL
        assert!(
            RepoSource::from_str("https://github.com/owner/repo.git")
                .unwrap()
                .is_github_https()
        );

        // Git variant — non-GitHub HTTPS
        assert!(
            !RepoSource::from_str("https://gitlab.com/owner/repo.git")
                .unwrap()
                .is_github_https()
        );

        // Git variant — SSH (not HTTPS, even if GitHub)
        assert!(
            !RepoSource::from_str("ssh://git@github.com/owner/repo.git")
                .unwrap()
                .is_github_https()
        );
    }

    #[test]
    fn path_helpers_lay_out_source_git_and_worktrees() {
        let repo = RepoSource::from_str("owner/repo").unwrap();
        let cache_dir = Path::new("cache");
        let root = repo_root(cache_dir, &repo);
        assert_eq!(root, PathBuf::from("cache/github.com/owner/repo"));
        assert_eq!(
            source_git_dir(&root),
            PathBuf::from("cache/github.com/owner/repo/source.git")
        );
        assert_eq!(
            worktrees_dir(&root),
            PathBuf::from("cache/github.com/owner/repo/worktrees")
        );
        assert_eq!(
            snapshot_root(&root, "deadbeef"),
            PathBuf::from("cache/github.com/owner/repo/worktrees/deadbeef")
        );
    }

    #[test]
    fn snapshot_key_validation_rejects_traversal_and_non_oid_prefixes() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert!(validate_snapshot_key(oid).is_some());
        assert!(validate_snapshot_key(&format!("{oid}__build-v1")).is_some());
        for key in [
            "",
            ".building",
            "../outside",
            "oid/child",
            "oid\\child",
            "0123456789abcdef0123456789abcdef0123456z",
        ] {
            assert!(validate_snapshot_key(key).is_none(), "accepted {key:?}");
        }
    }

    #[test]
    fn build_staging_path_coalesces_equal_snapshot_inputs_per_process() {
        let root = Path::new("/tmp/worktrees");
        let first = building_worktree_dir(root, "0123456789abcdef");
        let second = building_worktree_dir(root, "0123456789abcdef");
        let different = building_worktree_dir(root, "fedcba9876543210");
        assert_eq!(first, second);
        assert_ne!(first, different);
        assert!(
            first
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!(".building-{}-", std::process::id()))
        );
    }

    #[tokio::test]
    async fn snapshot_catalog_fast_path_and_fallback_repair_are_invariant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let worktrees = worktrees_dir(&root);
        tokio::fs::create_dir_all(&worktrees).await.unwrap();
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let key = format!("{oid}__build-v1");
        tokio::fs::create_dir(worktrees.join(&key)).await.unwrap();
        let other_key = format!("{oid}__build-v2");
        tokio::fs::create_dir(worktrees.join(&other_key))
            .await
            .unwrap();
        // fallback の選択規則（mtime、同値時は走査順）を実装そのものから取得する。
        // filesystem の mtime 分解能に依存して期待値を固定しない。
        let expected_fallback_latest = fallback_scan(&worktrees).await.latest.unwrap().key;
        tokio::fs::write(root.join(LATEST_SNAPSHOT_FILE), &key)
            .await
            .unwrap();

        let fast = SnapshotCatalog::new(root.clone());
        assert_eq!(
            fast.debug_resolution().await,
            (Some(key.clone()), IndexStatus::ValidIndex, false)
        );
        assert!(fast.contains_exact_key(&key).await);
        assert!(fast.contains_exact_key(&other_key).await);
        assert!(!fast.contains_exact_key(&format!("{oid}__missing")).await);

        tokio::fs::write(root.join(LATEST_SNAPSHOT_FILE), b"../outside")
            .await
            .unwrap();
        let fallback = SnapshotCatalog::new(root.clone());
        let (latest, status, scanned) = fallback.debug_resolution().await;
        assert_eq!(latest, Some(expected_fallback_latest.clone()));
        assert_eq!(status, IndexStatus::Repaired);
        assert!(scanned, "fallback must build the exact-key index");
        assert_eq!(
            tokio::fs::read_to_string(root.join(LATEST_SNAPSHOT_FILE))
                .await
                .unwrap(),
            expected_fallback_latest
        );
    }

    #[tokio::test]
    async fn snapshot_catalog_rejects_symlink_escape_and_shares_run_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        let oid = "fedcba9876543210fedcba9876543210fedcba98";
        let key = format!("{oid}__variant");
        tokio::fs::create_dir_all(worktrees_dir(&root))
            .await
            .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, worktrees_dir(&root).join(&key)).unwrap();
        tokio::fs::write(root.join(LATEST_SNAPSHOT_FILE), &key)
            .await
            .unwrap();

        let cache = SnapshotCatalogCache::new();
        let first = cache.get(root.clone(), "host/repo".to_string()).await;
        let second = cache.get(root, "host/repo".to_string()).await;
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!first.is_installed().await);
        assert_eq!(first.debug_resolution().await.1, IndexStatus::Unavailable);
        #[cfg(unix)]
        assert!(!first.contains_exact_key(&key).await);
    }

    #[tokio::test]
    async fn materialization_jobs_share_typed_once_cell_results() {
        let cache = SnapshotCatalogCache::new();
        let key = MaterializationKey {
            canonical: "github.com/example/plugin".into(),
            oid: "0123456789abcdef0123456789abcdef01234567".into(),
            use_tarball: false,
            dotgit: false,
            destination: PathBuf::from("/tmp/rsplug-materialization"),
        };
        let first = cache.materialization_cell(key.clone()).await;
        let second = cache.materialization_cell(key).await;
        assert!(Arc::ptr_eq(&first, &second));
        first
            .set(Ok(Some(MaterializedSnapshot {
                root: Arc::from(PathBuf::from("/tmp/rsplug-materialization")),
                plain: false,
            })))
            .unwrap();
        assert!(second.get().unwrap().as_ref().unwrap().is_some());
    }

    #[tokio::test]
    async fn build_jobs_share_typed_once_cell_errors_and_results() {
        let cache = SnapshotCatalogCache::new();
        let key = BuildKey {
            canonical: "github.com/example/build".into(),
            oid: "0123456789012345678901234567890123456789".into(),
            build: Arc::from(vec!["make".to_string()].into_boxed_slice()),
            lua_build: Some(Arc::from("return true")),
            lua_post_update: None,
            update: true,
            destination: PathBuf::from("worktrees/build"),
        };
        let first = cache.build_cell(key.clone()).await;
        let second = cache.build_cell(key).await;
        assert!(Arc::ptr_eq(&first, &second));
        first.set(Err(Arc::from("stable build failure"))).unwrap();
        assert_eq!(
            second.get().unwrap().as_ref().unwrap_err().as_ref(),
            "stable build failure"
        );
    }

    #[test]
    fn lua_build_wrapper_wraps_script_and_runtimepaths() {
        let script = "vim.cmd('echo hi')";
        let rtp = vec![PathBuf::from("/path/with'quote"), PathBuf::from("/normal")];
        let out = lua_build_wrapper(script, &rtp);

        // Locks in the xpcall/ipairs wrapper shape and Lua literal escaping.
        assert!(out.starts_with("local ok, err = xpcall(function()\n"));
        assert!(out.contains("for _, rtp in ipairs({"));
        assert!(out.contains("\t\"/path/with'quote\",\n"));
        assert!(out.contains("\t\"/normal\",\n"));
        // the user script body is embedded verbatim
        assert!(out.contains("vim.cmd('echo hi')"));
        assert!(out.contains("end, debug.traceback)"));
        assert!(out.contains("os.exit(1)"));
    }

    #[test]
    fn lua_build_wrapper_omits_runtimepath_block_when_empty() {
        let out = lua_build_wrapper("do return end", &[]);
        // no ipairs block when there are no runtimepaths
        assert!(!out.contains("ipairs"));
        assert!(out.contains("local ok, err = xpcall(function()"));
        assert!(out.contains("do return end"));
    }

    #[test]
    fn script_only_plugin_with_id_is_source_addressable_and_resolves_deps() {
        let config: Config = toml::from_str(
            r#"
            [[plugins]]
            name = "dep"
            repo = "owner/plugin"

            [[plugins]]
            name = "scriptdep"
            depends = ["dep"]
            lua_start = "vim.g.script_only = true"
            "#,
        )
        .unwrap();

        let plugins = Plugin::new(config).unwrap().collect::<Vec<_>>();

        let script_only = plugins
            .iter()
            .find(|plugin| plugin.cache.repo.is_none())
            .unwrap();
        // name を持つ script-only は source addressable。
        assert_eq!(script_only.source_name.as_deref(), Some("scriptdep"));
        assert_eq!(script_only.dependency_cachedirs.len(), 1);
    }

    #[test]
    fn unnamed_script_only_plugin_is_allowed() {
        // Phase 3A: 無名 script-only（start スクリプト等、参照されないもの）は許容。
        // 内部 id は内容ハッシュから生成され、Plugin::new は成功する。
        let config: Config = toml::from_str(
            r#"
            [[plugins]]
            lua_start = "vim.g.anonymous = true"
            "#,
        )
        .unwrap();
        let plugins = Plugin::new(config).unwrap().collect::<Vec<_>>();
        assert_eq!(plugins.len(), 1);
        // dep_name 無し → source_name は None（on_source で参照されない）。
        assert_eq!(plugins[0].source_name, None);
    }

    #[tokio::test]
    async fn script_only_plugin_load_derives_id_from_hash_input() {
        async fn make_loaded(lua_start: &str) -> LoadedPlugin {
            let config: Config = toml::from_str(&format!(
                r#"
                [[plugins]]
                name = "script_only"
                lua_start = {lua_start:?}
                "#
            ))
            .unwrap();
            let plugin = Plugin::new(config).unwrap().next().unwrap();

            plugin
                .load(
                    false,
                    false,
                    std::env::temp_dir(),
                    None,
                    adaptive_semaphore::AdaptiveSemaphore::new(),
                    reqwest::Client::new(),
                )
                .await
                .unwrap()
                .unwrap()
                .0
        }

        let first = make_loaded("vim.g.script_only = true").await;
        let same = make_loaded("vim.g.script_only = true").await;
        let different_script = make_loaded("vim.g.script_only = false").await;

        assert_eq!(first.plugin_id(), same.plugin_id());
        assert_ne!(first.plugin_id(), different_script.plugin_id());
    }

    #[tokio::test]
    async fn load_creates_snapshot_worktree_and_reuses_it() {
        // 実 git で install → source.git + worktrees/<key> を作り、RepoSnapshotLink target が
        // snapshot を指し、再実行で同じ snapshot を再利用することを検証する (PLANS §15.11)。
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("rsplug-load-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        let cache = dir.join("cache");
        std::fs::create_dir_all(remote.join("plugin")).unwrap();
        std::fs::write(remote.join("plugin/init.vim"), "\"x\n").unwrap();
        let git = |args: &[&str]| {
            let s = Command::new("git")
                .current_dir(&remote)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success(), "git {:?} failed", args);
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let commit = Command::new("git")
            .current_dir(&remote)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()
            .unwrap();
        assert!(commit.success());
        let oid = String::from_utf8(
            Command::new("git")
                .current_dir(&remote)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let oid = oid.trim().to_string();
        let url = format!("file://{}", remote.display());

        let config: Config = toml::from_str(&format!(
            r#"
            [[plugins]]
            repo = "{url}"
            sym = true
            "#
        ))
        .unwrap();
        let plugin = Plugin::new(config).unwrap().next().unwrap();
        let cachedir = plugin.cache.repo.as_ref().unwrap().default_cachedir();
        let repo_root = cache.join(&cachedir);
        let (loaded, lock_info) = plugin
            .load(
                true,
                false,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .unwrap();

        // source.git と worktrees/<key> が作られる
        assert!(
            repo_root.join("source.git").is_dir(),
            "source.git missing at {}",
            repo_root.join("source.git").display()
        );
        // to_sym なので RepoSnapshotLink。target は worktrees/ 配下の固定 snapshot。
        let target = loaded
            .snapshot_root()
            .expect("repo plugin has snapshot_root");
        assert!(
            target.starts_with(repo_root.join("worktrees")),
            "target {} not under worktrees",
            target.display()
        );
        assert!(target.join("plugin/init.vim").is_file());
        // lock_info に full commit SHA
        assert_eq!(lock_info.expect("lock_info").1, oid);

        // 同じ入力で再 load すると同じ snapshot を再利用する（key が一致）
        let config2: Config = toml::from_str(&format!(
            r#"
            [[plugins]]
            repo = "{url}"
            sym = true
            "#
        ))
        .unwrap();
        let plugin2 = Plugin::new(config2).unwrap().next().unwrap();
        let (loaded2, _) = plugin2
            .load(
                true,
                false,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded2.snapshot_root(),
            Some(target),
            "re-load should reuse the same snapshot"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn update_creates_new_snapshot_without_moving_old_one() {
        // install して commit A の snapshot を作り、remote を commit B に進めて --update すると:
        // 古い snapshot (A) は別 commit に動かず、新しい snapshot (B) が別途作られる。
        // これが本設計の主目的 (PLANS §15.11 item 4, §16.1)。
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("rsplug-load-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        let cache = dir.join("cache");
        std::fs::create_dir_all(remote.join("plugin")).unwrap();
        std::fs::write(remote.join("plugin/a.vim"), "\"A\n").unwrap();
        let git = |args: &[&str]| {
            let s = Command::new("git")
                .current_dir(&remote)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success(), "git {:?} failed", args);
        };
        let commit = || {
            let s = Command::new("git")
                .current_dir(&remote)
                .args([
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "x",
                ])
                .status()
                .unwrap();
            assert!(s.success());
        };
        let head = || {
            String::from_utf8(
                Command::new("git")
                    .current_dir(&remote)
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_string()
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        commit();
        let oid_a = head();
        let url = format!("file://{}", remote.display());

        // install → snapshot A
        let config: Config = toml::from_str(&format!(
            r#"
            [[plugins]]
            repo = "{url}"
            sym = true
            "#
        ))
        .unwrap();
        let plugin = Plugin::new(config).unwrap().next().unwrap();
        let (loaded_a, _) = plugin
            .load(
                true,
                false,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let snap_a = loaded_a.snapshot_root().expect("snapshot_root");
        assert_eq!(
            std::fs::read_to_string(snap_a.join("plugin/a.vim")).unwrap(),
            "\"A\n"
        );

        // remote を commit B に進める
        std::fs::write(remote.join("plugin/a.vim"), "\"B\n").unwrap();
        git(&["add", "-A"]);
        commit();
        let oid_b = head();
        assert_ne!(oid_a, oid_b);

        // update → snapshot B（A とは別）
        let config2: Config = toml::from_str(&format!(
            r#"
            [[plugins]]
            repo = "{url}"
            sym = true
            "#
        ))
        .unwrap();
        let plugin2 = Plugin::new(config2).unwrap().next().unwrap();
        let (loaded_b, lock_b) = plugin2
            .load(
                false,
                true,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let snap_b = loaded_b.snapshot_root().expect("snapshot_root");
        assert_ne!(snap_b, snap_a, "update should produce a different snapshot");
        assert_eq!(lock_b.expect("lock_info").1, oid_b);
        assert_eq!(
            std::fs::read_to_string(snap_b.join("plugin/a.vim")).unwrap(),
            "\"B\n"
        );

        // 古い generation の snapshot (A) は別 commit に動いていない — 本設計の主目的
        assert!(
            snap_a.join("plugin/a.vim").is_file(),
            "old generation snapshot must survive the update"
        );
        assert_eq!(
            std::fs::read_to_string(snap_a.join("plugin/a.vim")).unwrap(),
            "\"A\n",
            "old snapshot content must not move on update"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn update_alone_does_not_install_uninstalled_repo() {
        // 未インストールの repo に対し install=false, update=true で load すると:
        // 新規 install せず Ok(None) を返し、source.git も snapshot も作らない。
        // `-u` は既存(インストール済み)対象の更新のみで、新規 install は `-i` の役割。
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("rsplug-update-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        let cache = dir.join("cache");
        std::fs::create_dir_all(remote.join("plugin")).unwrap();
        std::fs::write(remote.join("plugin/init.vim"), "\"x\n").unwrap();
        let git = |args: &[&str]| {
            let s = Command::new("git")
                .current_dir(&remote)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success(), "git {:?} failed", args);
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let commit = Command::new("git")
            .current_dir(&remote)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()
            .unwrap();
        assert!(commit.success());
        let url = format!("file://{}", remote.display());

        let mk_cfg = || {
            toml::from_str::<Config>(&format!(
                r#"
            [[plugins]]
            repo = "{url}"
            sym = true
            "#
            ))
            .unwrap()
        };

        // repo_root は load ごとに変化しないので先に算出（Config は Clone できない）。
        let repo_root = {
            let p = Plugin::new(mk_cfg()).unwrap().next().unwrap();
            cache.join(p.cache.repo.as_ref().unwrap().default_cachedir())
        };

        // (1) 未インストール + update 単独 → スキップ。キャッシュは一切作らない。
        let plugin = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let result = plugin
            .load(
                false,
                true,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap();
        assert!(
            result.is_none(),
            "update alone must skip an uninstalled repo, got {result:?}"
        );
        assert!(
            !repo_root.join("source.git").exists(),
            "update alone must not create source.git"
        );
        assert!(
            !repo_root.join("worktrees").exists(),
            "update alone must not create any snapshot"
        );

        // (2) 念のため `-u -i`（install+update）なら未インストールでも install する。
        let plugin2 = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let (loaded, _) = plugin2
            .load(
                true,
                true,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .expect("install+update should install an uninstalled repo");
        assert!(
            loaded.snapshot_root().is_some(),
            "install+update should produce a snapshot"
        );
        assert!(repo_root.join("source.git").is_dir());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn is_installed_reflects_snapshot_existence() {
        // is_installed: install 前 false、install 後 true。file:// Git リポジトリで検証。
        // これは main.rs の GraphQL preresolve 対象選別（未インストール + --update の除外）の判定根拠。
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("rsplug-is-installed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        let cache = dir.join("cache");
        std::fs::create_dir_all(remote.join("plugin")).unwrap();
        std::fs::write(remote.join("plugin/init.vim"), "\"x\n").unwrap();
        let git = |args: &[&str]| {
            let s = Command::new("git")
                .current_dir(&remote)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success(), "git {:?} failed", args);
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let c = Command::new("git")
            .current_dir(&remote)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()
            .unwrap();
        assert!(c.success());
        let url = format!("file://{}", remote.display());

        let mk_cfg = || {
            toml::from_str::<Config>(&format!(
                r#"
            [[plugins]]
            repo = "{url}"
            sym = true
            "#
            ))
            .unwrap()
        };

        // (1) install 前: 未インストール。
        let p0 = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        assert!(
            !p0.is_installed(&cache).await,
            "must report not-installed before load"
        );

        // (2) install 実行。
        let p1 = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let _ = p1
            .load(
                true,
                false,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap();

        // (3) install 後: インストール済み。Config は Clone できないので新プラグインで再判定。
        let p2 = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        assert!(
            p2.is_installed(&cache).await,
            "must report installed after load"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn locked_rev_path_skips_installs_or_errors_for_uninstalled() {
        // locked_rev=Some（GraphQL preresolved / --lock 由来）+ 未インストールの分岐。
        //   - update 単独 → Ok(None) スキップ（本バグの核心: -u 単独は新規 install しない）
        //   - install    → 新規 install（preresolved rev で）
        //   - lock 単独(install=update=false) → キャッシュ不足エラー（Git 経路と整合）
        use std::{process::Command, sync::Arc};
        let dir = std::env::temp_dir().join(format!(
            "rsplug-lockedrev-uninstalled-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        let cache = dir.join("cache");
        std::fs::create_dir_all(remote.join("plugin")).unwrap();
        std::fs::write(remote.join("plugin/init.vim"), "\"x\n").unwrap();
        let git = |args: &[&str]| {
            let s = Command::new("git")
                .current_dir(&remote)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success(), "git {:?} failed", args);
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let c = Command::new("git")
            .current_dir(&remote)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()
            .unwrap();
        assert!(c.success());
        let oid = String::from_utf8(
            Command::new("git")
                .current_dir(&remote)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let oid: Arc<str> = Arc::from(oid.trim());
        let url = format!("file://{}", remote.display());

        let mk_cfg = || {
            toml::from_str::<Config>(&format!(
                r#"
            [[plugins]]
            repo = "{url}"
            sym = true
            "#
            ))
            .unwrap()
        };

        // repo_root は load ごとに不変（キャッシュ未作成の確認用）。
        let repo_root = {
            let p = Plugin::new(mk_cfg()).unwrap().next().unwrap();
            cache.join(p.cache.repo.as_ref().unwrap().default_cachedir())
        };

        // (1) 未インストール + update 単独 (locked_rev=Some) → スキップ。何も作らない。
        let p = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let r = p
            .load(
                false,
                true,
                &cache,
                Some(oid.clone()),
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap();
        assert!(
            r.is_none(),
            "update alone must skip an uninstalled repo even with preresolved rev"
        );
        assert!(
            !repo_root.join("source.git").exists(),
            "update alone must not create source.git"
        );
        assert!(
            !repo_root.join("worktrees").exists(),
            "update alone must not create any snapshot"
        );

        // (2) 未インストール + install (locked_rev=Some) → 新規 install。
        let p = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let (loaded, _) = p
            .load(
                true,
                false,
                &cache,
                Some(oid.clone()),
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .expect("install with preresolved rev must install an uninstalled repo");
        assert!(
            loaded.snapshot_root().is_some(),
            "install must produce a snapshot"
        );

        // (3) のためキャッシュを削除して未インストールに戻す。
        let _ = std::fs::remove_dir_all(&repo_root);

        // (3) 未インストール + lock 単独 (install=false, update=false) → キャッシュ不足エラー。
        let p = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let err = p
            .load(
                false,
                false,
                &cache,
                Some(oid.clone()),
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("Missing cached repository"),
            "lock alone must fail with cache-missing, got: {msg}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn build_plugin_reuses_snapshot_and_skips_rebuild() {
        // build 付き plugin を install し、再度 load すると snapshot を再利用して build を
        // 再実行しないことを検証する（build 再利用の最適化）。
        // build は監査用 log に行を追記するので、再利用なら log 行数は 1 のままになる。
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("rsplug-build-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        let cache = dir.join("cache");
        let log = dir.join("build.log");
        std::fs::create_dir_all(remote.join("plugin")).unwrap();
        std::fs::write(remote.join("plugin/init.vim"), "\"x\n").unwrap();
        let git = |args: &[&str]| {
            let s = Command::new("git")
                .current_dir(&remote)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success(), "git {:?} failed", args);
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let commit = Command::new("git")
            .current_dir(&remote)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()
            .unwrap();
        assert!(commit.success());
        let url = format!("file://{}", remote.display());
        let log_url = log.display();

        let mk_cfg = || {
            toml::from_str::<Config>(&format!(
                r#"
            [[plugins]]
            repo = "{url}"
            build = ["sh", "-c", "echo ran >> {log_url}"]
            "#
            ))
            .unwrap()
        };

        // 1 回目: install → build 実行 → log に 1 行
        let plugin = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let _ = plugin
            .load(
                true,
                false,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let lines_after_first = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(
            lines_after_first, 1,
            "build should run once on first install"
        );

        // 2 回目: 同じ入力で再 load → snapshot 再利用 → build スキップ → log 行数は 1 のまま
        let plugin2 = Plugin::new(mk_cfg()).unwrap().next().unwrap();
        let _ = plugin2
            .load(
                true,
                false,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let lines_after_second = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(
            lines_after_second, 1,
            "re-load must reuse the snapshot and skip build"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_build_retains_stderr_and_removes_staging_worktree() {
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!("rsplug-build-failure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        let cache = dir.join("cache");
        std::fs::create_dir_all(remote.join("plugin")).unwrap();
        std::fs::write(remote.join("plugin/init.vim"), "\"x\n").unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(&remote)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let commit = Command::new("git")
            .current_dir(&remote)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .status()
            .unwrap();
        assert!(commit.success());

        let config: Config = toml::from_str(&format!(
            r#"
            [[plugins]]
            repo = "file://{}"
            build = ["sh", "-c", "printf 'RSPLUG_BUILD_STDERR_MARKER\\n' >&2; exit 23"]
            "#,
            remote.display()
        ))
        .unwrap();
        let plugin = Plugin::new(config).unwrap().next().unwrap();
        let repo_root = cache.join(plugin.cache.repo.as_ref().unwrap().default_cachedir());

        let error = plugin
            .load(
                true,
                false,
                &cache,
                None,
                adaptive_semaphore::AdaptiveSemaphore::new(),
                reqwest::Client::new(),
            )
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("exit code 23"), "got: {message}");
        assert!(
            message.contains("RSPLUG_BUILD_STDERR_MARKER"),
            "failed build stderr must be retained, got: {message}"
        );

        let worktrees = repo_root.join("worktrees");
        let entries = std::fs::read_dir(&worktrees).unwrap();
        assert!(entries.into_iter().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".building-")
        }));
        assert!(
            std::fs::read_dir(&worktrees).unwrap().next().is_none(),
            "a failed build must not publish a snapshot"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn depending_on_named_script_only_plugin_is_excluded_from_cachedirs() {
        // 依存先が名前付きの script-only（リポジトリなし）の場合、キャッシュディレクトリが
        // 存在しない。依存元の dependency_cachedirs からは除外され、panic しない。
        let config: Config = toml::from_str(
            r#"
            [[plugins]]
            name = "script_only"
            lua_start = "vim.g.script_only = true"

            [[plugins]]
            repo = "owner/repo"
            depends = ["script_only"]
            "#,
        )
        .unwrap();

        let plugins = Plugin::new(config).unwrap().collect::<Vec<_>>();

        let with_repo = plugins
            .iter()
            .find(|plugin| plugin.cache.repo.is_some())
            .unwrap();
        assert!(
            with_repo.dependency_cachedirs.is_empty(),
            "script-only dependency must not contribute a cache dir"
        );
    }

    #[tokio::test]
    async fn doc_file_entries_walks_doc_into_individual_keys() {
        // doc を sealed-dir ではなく個別ファイル（doc/<rel>）に展開する（doc 盗みの前提）。
        // ネスト・doc 外の除外・doc 無しの空 を検証する。
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        tokio::fs::create_dir_all(root.join("doc/sub"))
            .await
            .unwrap();
        tokio::fs::write(root.join("doc/foo.txt"), b"foo")
            .await
            .unwrap();
        tokio::fs::write(root.join("doc/sub/bar.txt"), b"bar")
            .await
            .unwrap();
        // doc 外は含まれない。
        tokio::fs::write(root.join("plugin.vim"), b"x")
            .await
            .unwrap();

        let filesource = Arc::new(FileSource::Directory {
            path: Arc::from(root.to_path_buf()),
            inventory: None,
            handle: None,
        });
        let identity = RepoSnapshotIdentity::new(
            PathBuf::from("github.com/o/r"),
            b"deadbeef".to_vec(),
            None,
            Arc::<[String]>::from(Vec::<String>::new()),
            None,
        );

        let mut entries = inventory::doc_file_entries(root, &filesource, &identity).await;
        entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        let keys: Vec<&Path> = entries.iter().map(|(k, _)| k.as_path()).collect();
        assert_eq!(
            keys,
            vec![Path::new("doc/foo.txt"), Path::new("doc/sub/bar.txt")],
        );
        // 各 identity の relative_path がキーと一致（配置先の正確性）。
        for (k, item) in &entries {
            assert_eq!(item.identity.relative_path(), k.as_path());
        }

        // doc 無し snapshot は空。
        let nodoc = tempfile::tempdir().unwrap();
        assert!(
            inventory::doc_file_entries(nodoc.path(), &filesource, &identity)
                .await
                .is_empty()
        );
    }

    /// Step 4: `Plugin::from_config`（EARLY 用 dummy Plugin）の id が、`Plugin::new` 経由の
    /// resolved Plugin の id と一致すること。EARLY（dummy）↔ LATE（resolved）を id で
    /// 橋渡しする根拠。`compute_internal_id` は単独 PluginConfig から計算可能で、resolve
    /// 前後で不変（`try_dag` が重複 id を拒否するため id は一意）。
    #[test]
    fn from_config_id_matches_resolved() {
        fn check(toml_src: &str) {
            let early: PluginConfig = toml::from_str(toml_src).unwrap();
            let resolved: PluginConfig = toml::from_str(toml_src).unwrap();
            let early_id = Plugin::from_config(early).id;
            let resolved_id = Plugin::new(Config {
                plugins: vec![resolved],
            })
            .unwrap()
            .next()
            .unwrap()
            .id;
            assert_eq!(early_id, resolved_id, "id mismatch for TOML:\n{toml_src}");
        }
        // GitHub 省略形（basename "plugin" が id）。
        check(r#"repo = "owner/plugin""#);
        // Git URL（basename "plugin.nvim" が id）。
        check(r#"repo = "https://gitlab.com/owner/plugin.nvim.git""#);
        // 無名 script-only（script 内容ハッシュが id）。
        check(r#"lua_start = "vim.g.x = true""#);
        // custom name が basename に勝つ。
        check(
            r#"
            repo = "owner/plugin"
            name = "my-plugin"
            "#,
        );
    }
}
