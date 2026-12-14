//! Freeze runtime inputs, not acquisition instructions. A partial run reuses
//! the active generation's unselected entries even if the TOML has changed.
use super::{
    config::{CacheConfig, Config, MergeConfig, PluginConfig, SetupScript},
    lazy_type::LazyType,
    pack_plan::RepoSnapshotIdentity,
    plugin::{RepoJobRegistry, RepoSource},
    util,
};
use crate::scheduler::RunMode;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub(super) root: PathBuf,
    digest: [u8; 16],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock_id: Option<[u8; 16]>,
}

impl Snapshot {
    pub(super) fn remote(root: PathBuf, identity: &RepoSnapshotIdentity, canonical: &str) -> Self {
        Self {
            root,
            digest: util::hash::digest_hash(identity),
            lock_id: Some(util::hash::digest_hash(canonical)),
        }
    }

    pub(super) fn identity(&self) -> RepoSnapshotIdentity {
        // Keep build command strings and authenticated URLs out of the pack.
        RepoSnapshotIdentity::new(
            self.root.clone(),
            self.digest.to_vec(),
            None,
            Arc::from([]),
            None,
        )
    }

    fn validate(&self, cache: &Path) -> io::Result<()> {
        if self.root.as_os_str().is_empty()
            || !self
                .root
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(invalid("invalid snapshot path in active generation"));
        }
        let path = cache.join(&self.root);
        let canonical = path.canonicalize().map_err(|e| {
            invalid(format!(
                "cannot reuse snapshot {} ({e}); run a full --install",
                self.root.display()
            ))
        })?;
        if canonical != cache.canonicalize()?.join(&self.root) || !path.is_dir() {
            return Err(invalid("invalid snapshot directory in active generation"));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Input {
    name: Option<String>,
    lazy: LazyType,
    depends: Vec<String>,
    script: SetupScript,
    merge: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ignore: Option<String>,
    dotgit: bool,
    snapshot: Option<Snapshot>,
}

impl Input {
    fn id(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| util::hash::digest_hash_hex_string(&self.script))
    }

    fn thaw(self, cache: &Path) -> io::Result<PluginConfig> {
        if let Some(snapshot) = &self.snapshot {
            snapshot.validate(cache)?;
        }
        let mut merge = MergeConfig {
            merge: self.merge,
            ..Default::default()
        };
        if let Some(ignore) = self.ignore {
            merge.ignore = ignore.parse().unwrap();
        }
        Ok(PluginConfig {
            id: None,
            custom_name: self.name,
            depends: self.depends,
            lazy_type: self.lazy,
            script: self.script,
            merge,
            cache: CacheConfig {
                snapshot: self.snapshot,
                dotgit: self.dotgit,
                ..Default::default()
            },
        })
    }
}

pub(crate) async fn encode(config: Config, jobs: &RepoJobRegistry) -> io::Result<Vec<u8>> {
    let default = MergeConfig::default();
    let mut snapshots = jobs.ready.lock().await;
    let mut inputs = Vec::with_capacity(config.plugins.len());
    for plugin in config.plugins {
        let snapshot = if plugin.cache.repo.is_some() {
            let Some(ready) = snapshots.remove(&plugin.compute_internal_id()) else {
                continue;
            };
            Some(ready)
        } else {
            plugin.cache.snapshot.clone()
        };
        let ignore = plugin.merge.ignore.as_str();
        inputs.push(Input {
            name: plugin.dep_name().map(str::to_owned),
            lazy: plugin.lazy_type,
            depends: plugin.depends,
            script: plugin.script,
            merge: plugin.merge.merge,
            dotgit: plugin.cache.dotgit,
            ignore: (ignore != default.ignore.as_str()).then(|| ignore.to_owned()),
            snapshot,
        });
    }
    serde_json::to_vec(&inputs).map_err(io::Error::other)
}

fn resolve(config: &Config, selector: &str) -> io::Result<usize> {
    let repo = selector.parse::<RepoSource>().ok().map(|r| r.canonical());
    let mut matches = config.plugins.iter().enumerate().filter(|(_, p)| {
        p.dep_name() == Some(selector)
            || p.cache.repo.as_ref().is_some_and(|r| {
                let key = r.canonical();
                repo.as_ref() == Some(&key) || key == selector
            })
    });
    let Some((index, _)) = matches.next() else {
        return Err(invalid(format!("unknown plugin: {selector}")));
    };
    if matches.next().is_some() {
        return Err(invalid(format!(
            "ambiguous plugin: {selector}; use a unique name"
        )));
    }
    Ok(index)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Overrides {
    #[serde(rename = "local")]
    entries: BTreeMap<String, PathBuf>,
}

async fn overrides(config: &Config, file: &Path) -> io::Result<HashMap<usize, PathBuf>> {
    let text = tokio::fs::read_to_string(file)
        .await
        .map_err(|e| invalid(format!("{}: {e}", file.display())))?;
    let overlay: Overrides =
        toml::from_str(&text).map_err(|e| invalid(format!("{}: {e}", file.display())))?;
    let mut paths = HashMap::new();
    for (selector, path) in overlay.entries {
        let index = resolve(config, &selector)?;
        if path.as_os_str().is_empty() || config.plugins[index].cache.repo.is_none() {
            return Err(invalid(format!(
                "expected a local directory for repository {selector}"
            )));
        }
        let path = file.parent().unwrap_or(Path::new(".")).join(path);
        if paths.insert(index, path).is_some() {
            return Err(invalid(format!("duplicate override: {selector}")));
        }
    }
    eprintln!("INFO loaded overrides: {}", file.display());
    Ok(paths)
}

pub(crate) async fn plan(
    config: Config,
    selectors: &[String],
    overlay: Option<&Path>,
    prior: Option<&[u8]>,
    cache: &Path,
    mode: RunMode,
    locks: &BTreeMap<String, crate::rsplug::LockedResource>,
) -> io::Result<Config> {
    let overrides = match overlay {
        Some(path) => overrides(&config, path).await?,
        None => HashMap::new(),
    };
    let mut names = HashMap::new();
    for (idx, p) in config.plugins.iter().enumerate() {
        let id = p.compute_internal_id();
        if names.insert(id.clone(), idx).is_some() {
            return Err(invalid(format!("duplicate plugin: {id}")));
        }
    }
    let previous: Vec<Input> = match prior {
        Some(data) => serde_json::from_slice(data).map_err(io::Error::other)?,
        None => Vec::new(),
    };
    let mut plugins = Vec::new();
    let mut positions = HashMap::new();
    for (position, old) in previous.iter().enumerate() {
        let id = old.id();
        if positions.insert(id.clone(), position).is_some() {
            return Err(invalid(format!(
                "duplicate plugin in active generation: {id}"
            )));
        }
    }
    let mut selected: HashSet<usize> = if selectors.is_empty() {
        (0..config.plugins.len()).collect()
    } else {
        selectors
            .iter()
            .map(|s| resolve(&config, s))
            .collect::<io::Result<_>>()?
    };
    let mut pending: Vec<_> = selected.iter().copied().collect();
    while let Some(index) = pending.pop() {
        for dep in &config.plugins[index].depends {
            if positions.contains_key(dep) {
                continue;
            }
            let &child = names
                .get(dep)
                .ok_or_else(|| invalid(format!("unknown dependency: {dep}")))?;
            if selected.insert(child) {
                if !mode.install()
                    && config.plugins[child].cache.repo.is_some()
                    && !overrides.contains_key(&child)
                {
                    return Err(invalid(format!(
                        "missing dependency {dep}; include --install"
                    )));
                }
                pending.push(child);
            }
        }
    }
    if !mode.locked() && !selectors.is_empty() {
        validate_lock_scope(&config, &previous, &selected, &overrides, locks)?;
    }
    for old in previous {
        let replacing = names
            .get(&old.id())
            .is_some_and(|index| selected.contains(index));
        plugins.push(if replacing {
            None
        } else {
            Some(old.thaw(cache)?)
        });
    }
    for (index, mut plugin) in config.plugins.into_iter().enumerate() {
        if !selected.contains(&index) {
            continue;
        }
        let name = plugin.compute_internal_id();
        if let Some(path) = overrides.get(&index) {
            eprintln!("INFO local override: {name} -> {}", path.display());
            let snapshot = local::capture(path, cache, &plugin.merge).await?;
            plugin.custom_name = Some(name.clone());
            plugin.cache = CacheConfig {
                snapshot: Some(snapshot),
                ..Default::default()
            };
        }
        if let Some(&position) = positions.get(&name) {
            plugins[position] = Some(plugin);
        } else {
            plugins.push(Some(plugin));
        }
    }
    Ok(Config {
        plugins: plugins.into_iter().flatten().collect(),
    })
}

fn validate_lock_scope(
    config: &Config,
    previous: &[Input],
    selected: &HashSet<usize>,
    overrides: &HashMap<usize, PathBuf>,
    locks: &BTreeMap<String, crate::rsplug::LockedResource>,
) -> io::Result<()> {
    let mut changing = HashMap::new();
    let mut replacing = HashSet::new();
    for &index in selected {
        let plugin = &config.plugins[index];
        let name = plugin.compute_internal_id();
        if !overrides.contains_key(&index)
            && let Some(repo) = &plugin.cache.repo
        {
            changing.insert(
                util::hash::digest_hash(repo.canonical().as_str()),
                name.clone(),
            );
        }
        replacing.insert(name);
    }

    // Lockfiles key by repository, not plugin name. An excluded alias still
    // owns the pin even when its declaration was removed from the current TOML.
    let check = |key: &[u8; 16], excluded: &str| {
        if let Some(included) = changing.get(key) {
            return Err(invalid(format!(
                "cannot refresh {included}: it shares a lock entry with unselected plugin {excluded}; include both with -p"
            )));
        }
        Ok(())
    };
    for (index, plugin) in config.plugins.iter().enumerate() {
        if !selected.contains(&index)
            && !overrides.contains_key(&index)
            && let Some(repo) = &plugin.cache.repo
            // A never-installed alias with no existing pin has nothing to protect.
            && locks.contains_key(&repo.canonical())
        {
            check(
                &util::hash::digest_hash(repo.canonical().as_str()),
                &plugin.compute_internal_id(),
            )?;
        }
    }
    for input in previous {
        let name = input.id();
        if !replacing.contains(&name)
            && let Some(key) = input.snapshot.as_ref().and_then(|s| s.lock_id.as_ref())
        {
            check(key, &name)?;
        }
    }
    Ok(())
}

#[path = "local.rs"]
mod local;

/// Local snapshots have no lockfile or repository index. Their only owners
/// are the generations (including aliases and live leases) which use them.
pub(crate) async fn prune_snapshots(root: &Path, retained: &[String]) -> io::Result<()> {
    use tokio::fs;
    let cache = root.join("repos");
    let store = cache.join(".local");
    if !store.try_exists()? {
        return Ok(());
    }
    if !fs::symlink_metadata(&cache).await?.is_dir()
        || !fs::symlink_metadata(&store).await?.is_dir()
    {
        return Err(invalid(
            "expected real directories for the local snapshot store",
        ));
    }
    let mut keep = HashSet::new();
    for id in retained {
        let bytes = super::pack_plan::generation_inputs(root, id).await?;
        let inputs: Vec<Input> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        for snapshot in inputs.into_iter().filter_map(|i| i.snapshot) {
            if let Ok(relative) = snapshot.root.strip_prefix(".local") {
                keep.insert(relative.to_owned());
            }
        }
    }
    let mut entries = fs::read_dir(&store).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(key) = name.to_str() else { continue };
        let stale = key.strip_prefix(".capture-").is_some_and(|nonce| {
            nonce.len() == 6 && nonce.bytes().all(|b| b.is_ascii_alphanumeric())
        });
        let orphan = key.len() == 32
            && key.bytes().all(|b| b.is_ascii_hexdigit())
            && !keep.contains(Path::new(key));
        if (stale || orphan) && entry.file_type().await?.is_dir() {
            fs::remove_dir_all(entry.path()).await?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::rsplug::PackPlan;
    use tokio::fs;

    #[tokio::test]
    async fn prune_refuses_corrupted_retained_inputs_before_deleting_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = root.join("repos/.local");
        let kept = "a".repeat(32);
        let stale = "b".repeat(32);
        let local = Path::new(".local").join(&kept);
        fs::create_dir_all(store.join(&kept)).await.unwrap();
        let mut config: Config =
            toml::from_str("[[plugins]]\nname='sample'\non_map = {nx='go'}").unwrap();
        config.plugins[0].cache.snapshot = Some(Snapshot {
            root: local,
            digest: [0; 16],
            lock_id: None,
        });
        let bytes = encode(config, &RepoJobRegistry::new()).await.unwrap();
        let mut pack = PackPlan::new();
        pack.set_inputs(bytes.clone());
        pack.install(root).await.unwrap();

        for name in [stale.as_str(), "unfinished"] {
            fs::create_dir_all(store.join(name)).await.unwrap();
        }
        let init = fs::read_link(root.join("init.lua")).await.unwrap();
        let generation = init.parent().unwrap();
        let id = generation
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let inputs = root.join(generation).join("inputs.json");
        // Empty is valid JSON, but not the data named by the manifest.
        fs::write(&inputs, b"[]").await.unwrap();
        assert!(
            prune_snapshots(root, std::slice::from_ref(&id))
                .await
                .is_err()
        );
        assert!(store.join(&kept).is_dir());
        assert!(store.join(&stale).is_dir());

        fs::write(inputs, bytes).await.unwrap();
        prune_snapshots(root, &[id]).await.unwrap();
        assert!(store.join(kept).is_dir());
        assert!(!store.join(stale).exists());
        assert!(store.join("unfinished").is_dir());
    }
}
