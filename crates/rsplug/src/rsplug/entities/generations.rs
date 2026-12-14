//! The default entry is the only publication pointer. A generation owns
//! its plan, frozen inputs, loader and a view of its immutable packages.
use super::*;
use crate::rsplug::{
    perf::{self, PerfOp},
    util::hash::digest_hash_hex_string as digest,
};
use tokio::fs;

const RETAIN_GENERATIONS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationInfo {
    pub id: String,
    pub current: bool,
    pub packages: usize,
    pub published: Option<std::time::SystemTime>,
    pub bootable: bool,
    pub in_use: usize,
    pub aliases: Vec<String>,
}

pub(super) fn is_generation_name(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_alias(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && !name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn generation(id: &str) -> PathBuf {
    Path::new("generations").join(id)
}

fn bad(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

async fn current(root: &Path) -> io::Result<Option<String>> {
    let link = match fs::read_link(root.join("init.lua")).await {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let id = link
        .parent()
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
        .filter(|id| is_generation_name(id) && link == generation(id).join("init.lua"))
        .ok_or_else(|| bad("invalid rsplug generation pointer; rebuild the cache"))?;
    Ok(Some(id.to_owned()))
}

// The rendered entry embeds the generation ID. Keep its checksum outside
// the ID's preimage, so a newer binary can verify an older loader verbatim.
#[derive(Serialize, Deserialize)]
struct Manifest {
    #[serde(flatten)]
    plan: GenerationPlan,
    init_hash: String,
}

async fn manifest_at(root: &Path, id: &str) -> io::Result<Manifest> {
    let bytes = fs::read(root.join(generation(id)).join("manifest.json")).await?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if manifest.plan.id() != id {
        return Err(bad(format!("invalid generation manifest for {id}")));
    }
    Ok(manifest)
}

pub(crate) async fn generation_inputs(root: &Path, id: &str) -> io::Result<Vec<u8>> {
    if !is_generation_name(id) {
        return Err(bad("invalid generation id"));
    }
    let manifest = manifest_at(root, id).await?;
    verified_inputs(root, id, &manifest.plan).await
}

async fn verified_inputs(root: &Path, id: &str, plan: &GenerationPlan) -> io::Result<Vec<u8>> {
    let inputs = fs::read(root.join(generation(id)).join("inputs.json")).await?;
    if digest(&inputs) != plan.inputs_hash {
        return Err(bad(format!("invalid selection for generation {id}")));
    }
    Ok(inputs)
}

pub async fn current_inputs(root: &Path) -> io::Result<Option<Vec<u8>>> {
    match current(root).await? {
        Some(id) => Ok(Some(generation_inputs(root, &id).await?)),
        None => Ok(None),
    }
}

async fn registry(root: &Path) -> io::Result<Vec<String>> {
    let data = match fs::read(root.join("registry.json")).await {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let ids: Vec<String> = serde_json::from_slice(&data).map_err(io::Error::other)?;
    if ids.iter().any(|id| !is_generation_name(id)) {
        return Err(bad("invalid generation registry"));
    }
    Ok(ids)
}

async fn aliases(root: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut names = BTreeMap::new();
    let mut entries = match fs::read_dir(root.join("aliases")).await {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(names),
        other => other?,
    };
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_symlink() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !valid_alias(&name) {
            continue;
        }
        let link = fs::read_link(entry.path()).await?;
        let id = link
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|id| is_generation_name(id) && link == Path::new("..").join(generation(id)))
            .ok_or_else(|| bad(format!("invalid generation alias {name}")))?;
        names.insert(name, id.to_string());
    }
    Ok(names)
}

#[cfg(unix)]
use fs::symlink as link_dir;
#[cfg(windows)]
use fs::symlink_dir as link_dir;

async fn activate(root: &Path, id: &str) -> io::Result<()> {
    let mut ids = registry(root).await?;
    ids.retain(|other| other != id);
    ids.insert(0, id.to_string());
    ids.truncate(RETAIN_GENERATIONS);
    let tmp = root.join(".init.lua.swap");
    let _ = fs::remove_file(&tmp).await;
    symlink_file(generation(id).join("init.lua"), &tmp).await?;
    // Never emulate replacement by unlinking the old entry, even on Windows.
    perf::failpoint("pointer_swap_before")?;
    perf::incr(PerfOp::InitLuaSwap);
    fs::rename(&tmp, root.join("init.lua")).await?;
    perf::failpoint("pointer_swap_after")?;
    let tmp = root.join(".registry.swap");
    perf::incr(PerfOp::GenerationRegistryWrite);
    fs::write(&tmp, serde_json::to_vec(&ids).map_err(io::Error::other)?).await?;
    fs::rename(tmp, root.join("registry.json")).await
}

async fn valid_packages(root: &Path, id: &str, plan: &GenerationPlan) -> bool {
    let dir = root.join(generation(id));
    if !fs::symlink_metadata(dir.join("leases"))
        .await
        .is_ok_and(|m| m.is_dir())
    {
        return false;
    }
    let view = dir.join("pack/_gen");
    for entry in &plan.entries {
        if !fs::symlink_metadata(root.join(entry))
            .await
            .is_ok_and(|m| m.is_dir())
            || !fs::read_link(view.join(entry))
                .await
                .is_ok_and(|p| p == package_target(entry))
        {
            return false;
        }
    }
    true
}

// generations/<id>/pack/_gen/opt/<package> -> <root>/opt/<package>.
fn package_target(entry: &str) -> PathBuf {
    Path::new("../../../../..").join(entry)
}

pub(super) async fn generation_is_current(
    root: &Path,
    plan: &GenerationPlan,
    inputs: &[u8],
) -> bool {
    let id = plan.id();
    let dir = root.join(generation(&id));
    let Ok(init) = render_init(root, &id, &plan.control_ids) else {
        return false;
    };
    current(root).await.ok().flatten().as_ref() == Some(&id)
        && registry(root)
            .await
            .is_ok_and(|ids| ids.first() == Some(&id))
        && manifest_at(root, &id)
            .await
            .is_ok_and(|saved| saved.plan == *plan && digest(&init) == saved.init_hash)
        && fs::read(dir.join("inputs.json"))
            .await
            .is_ok_and(|saved| saved == inputs)
        && fs::read(dir.join("init.lua"))
            .await
            .is_ok_and(|saved| saved == init)
        && valid_packages(root, &id, plan).await
}

pub(super) async fn publish_generation(
    root: &Path,
    plan: &GenerationPlan,
    inputs: &[u8],
    staging: &Path,
) -> io::Result<()> {
    let id = plan.id();
    let staged = staging.join("generation");
    let dir = root.join(generation(&id));
    let view = staged.join("pack/_gen");
    fs::create_dir_all(view.join("opt")).await?;
    fs::create_dir(staged.join("leases")).await?;
    for entry in &plan.entries {
        if !fs::symlink_metadata(root.join(entry)).await?.is_dir() {
            return Err(bad(format!("incomplete package {entry}")));
        }
        link_dir(package_target(entry), view.join(entry)).await?;
    }

    perf::failpoint("generation_metadata_before")?;
    perf::incr(PerfOp::GenerationManifestWrite);
    let init = render_init(root, &id, &plan.control_ids)?;
    let manifest = Manifest {
        plan: plan.clone(),
        init_hash: digest(&init),
    };
    fs::write(
        staged.join("manifest.json"),
        serde_json::to_vec(&manifest).map_err(io::Error::other)?,
    )
    .await?;
    fs::write(staged.join("inputs.json"), inputs).await?;
    fs::write(staged.join("init.lua"), init).await?;
    perf::failpoint("generation_metadata_after")?;
    fs::create_dir_all(root.join("generations")).await?;
    if fs::try_exists(&dir).await? {
        // A retained generation can be selected again. Restore missing pieces
        // without ever truncating an entrypoint visible to another process.
        fs::create_dir_all(dir.join("pack/_gen/opt")).await?;
        fs::create_dir_all(dir.join("leases")).await?;
        for entry in &plan.entries {
            let dest = dir.join("pack/_gen").join(entry);
            if fs::read_link(&dest).await.ok() != Some(package_target(entry)) {
                fs::rename(view.join(entry), dest).await?;
            }
        }
        for name in ["manifest.json", "inputs.json", "init.lua"] {
            let dest = dir.join(name);
            if fs::read(&dest).await.ok() != Some(fs::read(staged.join(name)).await?) {
                fs::rename(staged.join(name), dest).await?;
            }
        }
    } else {
        fs::rename(&staged, &dir).await?;
    }
    activate(root, &id).await
}
/// 起動中の Neovim が `generations/<世代ID>/leases/<pid>.json` に置くリース。
/// 世代の loader が起動時に書き、`VimLeavePre` で消す。
#[derive(Deserialize)]
struct Lease {
    pid: i64,
    #[serde(default)]
    host: String,
}

/// 書き込み途中で読めないリースを、壊れたものとみなして消すまでの猶予。
const UNREADABLE_LEASE_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(unix)]
fn hostname() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// 別ホストのリースと `kill(pid, 0)` が `ESRCH` 以外を返す pid は生存とみなす。
/// PID の再利用では余分に保持するだけで、使用中の世代を消す方向には倒れない。
#[cfg(unix)]
fn lease_is_live(lease: &Lease, host: &str) -> bool {
    if !lease.host.is_empty() && lease.host != host {
        return true;
    }
    let Ok(pid) = libc::pid_t::try_from(lease.pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// 生きているリースを世代ごとに数える。死んだ pid のリースと空になったディレクトリは
/// ここで消す。リースは unix でのみ書かれる。
async fn live_leases(gen_root: &Path) -> io::Result<BTreeMap<String, usize>> {
    let mut live = BTreeMap::new();
    #[cfg(unix)]
    {
        let host = hostname();
        let mut generations = match fs::read_dir(gen_root.join("generations")).await {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(live),
            other => other?,
        };
        while let Some(generation) = generations.next_entry().await? {
            let Ok(id) = generation.file_name().into_string() else {
                continue;
            };
            if !is_generation_name(&id) || !generation.file_type().await?.is_dir() {
                continue;
            }
            let mut leases = match fs::read_dir(generation.path().join("leases")).await {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            let mut count = 0;
            while let Some(entry) = leases.next_entry().await? {
                let path = entry.path();
                let live = match tokio::fs::read(&path).await {
                    Ok(content) => match serde_json::from_slice::<Lease>(&content) {
                        Ok(lease) => lease_is_live(&lease, &host),
                        Err(_) => entry
                            .metadata()
                            .await
                            .ok()
                            .and_then(|metadata| metadata.modified().ok())
                            .and_then(|modified| modified.elapsed().ok())
                            .is_none_or(|age| age < UNREADABLE_LEASE_GRACE),
                    },
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                if live {
                    count += 1;
                } else {
                    tokio::fs::remove_file(&path).await.ok();
                }
            }
            if count != 0 {
                live.insert(id, count);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = gen_root;
    Ok(live)
}

#[derive(Default)]
struct Retained {
    ids: Vec<String>,
    aliases: BTreeMap<String, String>,
    leases: BTreeMap<String, usize>,
    current: Option<String>,
}

impl Retained {
    async fn read(root: &Path) -> io::Result<Self> {
        let current = current(root).await?;
        let aliases = aliases(root).await?;
        let leases = live_leases(root).await?;
        let mut ids = registry(root).await?;
        for id in current.iter().chain(aliases.values()).chain(leases.keys()) {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        Ok(Self {
            ids,
            aliases,
            leases,
            current,
        })
    }

    fn resolve(&self, query: &str) -> io::Result<String> {
        let query = query.to_ascii_lowercase();
        if let Some(id) = self.aliases.get(&query) {
            return Ok(id.clone());
        }
        if !valid_alias(&query)
            && (query.is_empty()
                || query.len() > 32
                || !query.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid generation ID or alias {query:?}"),
            ));
        }
        let mut matches = self.ids.iter().filter(|id| id.starts_with(&query));
        let first = matches.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no retained generation matches {query:?}; see --list-generations"),
            )
        })?;
        if matches.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("ambiguous generation ID {query:?}"),
            ));
        }
        Ok(first.clone())
    }

    async fn info(&self, root: &Path, id: &str) -> io::Result<GenerationInfo> {
        let entry = root.join(generation(id)).join("init.lua");
        let published = fs::metadata(&entry)
            .await
            .ok()
            .and_then(|m| m.modified().ok());
        let (packages, bootable) = match manifest_at(root, id).await {
            Ok(manifest) => {
                let intact = fs::read(entry)
                    .await
                    .is_ok_and(|bytes| digest(&bytes) == manifest.init_hash)
                    && verified_inputs(root, id, &manifest.plan).await.is_ok()
                    && valid_packages(root, id, &manifest.plan).await;
                (manifest.plan.entries.len(), intact)
            }
            Err(_) => (0, false),
        };
        Ok(GenerationInfo {
            id: id.to_owned(),
            current: self.current.as_deref() == Some(id),
            packages,
            bootable,
            published,
            in_use: self.leases.get(id).copied().unwrap_or(0),
            aliases: self
                .aliases
                .iter()
                .filter(|(_, target)| target.as_str() == id)
                .map(|(name, _)| name.clone())
                .collect(),
        })
    }
}

pub async fn list_generations(root: &Path) -> io::Result<Vec<GenerationInfo>> {
    let retained = Retained::read(root).await?;
    let mut infos = Vec::new();
    for id in &retained.ids {
        infos.push(retained.info(root, id).await?);
    }
    Ok(infos)
}

pub async fn switch_generation(root: &Path, query: &str) -> io::Result<GenerationInfo> {
    let _guard = acquire_install_lock(root).await?;
    let retained = Retained::read(root).await?;
    let id = retained.resolve(query)?;
    let mut info = retained.info(root, &id).await?;
    if !info.bootable {
        return Err(bad(format!("generation {id} cannot be booted")));
    }
    activate(root, &id).await?;
    info.current = true;
    Ok(info)
}

fn alias_path(root: &Path, name: &str) -> io::Result<PathBuf> {
    if !valid_alias(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "aliases must start with a lowercase letter, contain only a-z, 0-9, '-' or '_', be at most 64 characters, and not be all hex",
        ));
    }
    Ok(root.join("aliases").join(name))
}

pub async fn set_alias(root: &Path, name: &str, query: Option<&str>) -> io::Result<String> {
    let path = alias_path(root, name)?;
    let _guard = acquire_install_lock(root).await?;
    let retained = Retained::read(root).await?;
    let id = match query {
        Some(query) => retained.resolve(query)?,
        None => retained
            .current
            .clone()
            .ok_or_else(|| bad("no current generation"))?,
    };
    if !retained.info(root, &id).await?.bootable {
        return Err(bad(format!("generation {id} cannot be booted")));
    }
    if let Some(prev) = retained.aliases.get(name) {
        if prev == &id {
            return Ok(id);
        }
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("alias {name} already points to {prev}; remove it with --unalias first"),
        ));
    }
    fs::create_dir_all(root.join("aliases")).await?;
    link_dir(Path::new("..").join(generation(&id)), path).await?;
    Ok(id)
}

pub async fn remove_alias(root: &Path, name: &str) -> io::Result<()> {
    let path = alias_path(root, name)?;
    let _guard = acquire_install_lock(root).await?;
    if !fs::symlink_metadata(&path).await?.is_symlink() {
        return Err(bad("refusing to remove a non-link alias"));
    }
    #[cfg(unix)]
    fs::remove_file(path).await?;
    #[cfg(windows)]
    fs::remove_dir(path).await?;
    Ok(())
}

// No reader ever creates the leases directory. Claim it with rmdir so a
// reader starting *after* the retention scan either pins the view or fails
// before loading any package. A missing directory also covers interrupted GC.
async fn claim_unused(dir: &Path) -> io::Result<bool> {
    match fs::remove_dir(dir.join("leases")).await {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(e) => Err(e),
    }
}

impl InstallLock {
    pub(crate) async fn prune_local(&self) -> io::Result<()> {
        let kept = Retained::read(&self.root).await?;
        crate::rsplug::selection::prune_snapshots(&self.root, &kept.ids).await
    }
}

/// If a protected manifest cannot be read, do not guess which packages to delete.
pub(super) async fn collect_generations(root: &Path) -> io::Result<()> {
    let mut kept = Retained::read(root).await?;
    let mut packages = HashSet::new();
    for id in &kept.ids {
        let plan = manifest_at(root, id).await?.plan;
        perf::incr(PerfOp::RetentionManifestRead);
        packages.extend(plan.entries);
    }
    let mut dirs = fs::read_dir(root.join("generations")).await?;
    while let Some(dir) = dirs.next_entry().await? {
        let Ok(id) = dir.file_name().into_string() else {
            continue;
        };
        if is_generation_name(&id) && !kept.ids.contains(&id) && dir.file_type().await?.is_dir() {
            if !claim_unused(&dir.path()).await? {
                packages.extend(manifest_at(root, &id).await?.plan.entries);
                kept.ids.push(id);
                continue;
            }
            fs::remove_dir_all(dir.path()).await?;
        }
    }
    let mut store = fs::read_dir(root.join("opt")).await?;
    let mut jobs: JoinSet<io::Result<()>> = JoinSet::new();
    while let Some(entry) = store.next_entry().await? {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_generation_name(&name)
            || packages.contains(&format!("opt/{name}"))
            || !entry.file_type().await?.is_dir()
        {
            continue;
        }
        perf::incr(PerfOp::GcCandidate);
        perf::failpoint("gc_before")?;
        if jobs.len() == 8 {
            jobs.join_next()
                .await
                .unwrap()
                .map_err(io::Error::other)??;
        }
        jobs.spawn(fs::remove_dir_all(entry.path()));
        perf::incr(PerfOp::GcDelete);
    }
    while let Some(result) = jobs.join_next().await {
        result.map_err(io::Error::other)??;
    }
    crate::rsplug::selection::prune_snapshots(root, &kept.ids).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn publish(root: &Path, package: &str, inputs: &[u8]) -> String {
        let entry = format!("opt/{package}");
        fs::create_dir_all(root.join(&entry)).await.unwrap();
        let plan = GenerationPlan::new(vec![entry], &[], RuntimeManifest::default(), inputs);
        let stage = tempfile::tempdir_in(root).unwrap();
        publish_generation(root, &plan, inputs, stage.path())
            .await
            .unwrap();
        plan.id()
    }

    #[tokio::test]
    async fn late_reader_and_gc_cannot_both_claim_a_generation() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let leases = dir.join("leases");
        fs::create_dir(&leases).await.unwrap();
        let lease = leases.join("late.json");
        fs::write(&lease, b"").await.unwrap();
        assert!(!claim_unused(dir).await.unwrap());
        fs::remove_file(&lease).await.unwrap();
        assert!(claim_unused(dir).await.unwrap());
        assert_eq!(
            fs::write(&lease, b"").await.unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(claim_unused(dir).await.unwrap());
    }

    #[tokio::test]
    async fn damaged_views_are_reported_but_never_pinned_or_activated() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let old = publish(root, &"a".repeat(32), b"[1]").await;
        let new = publish(root, &"b".repeat(32), b"[2]").await;
        for (file, stale) in [
            ("inputs.json", "[]"),
            ("init.lua", "return true"),
            ("manifest.json", "{}"),
        ] {
            let path = root.join(generation(&old)).join(file);
            let intact = fs::read(&path).await.unwrap();
            fs::write(&path, stale).await.unwrap();
            let listed = list_generations(root).await.unwrap();
            assert!(listed[0].bootable && !listed[1].bootable, "{file}");
            assert!(set_alias(root, "broken", Some(&old)).await.is_err());
            assert!(switch_generation(root, &old).await.is_err());
            assert_eq!(current(root).await.unwrap().as_ref(), Some(&new));
            fs::write(path, intact).await.unwrap();
        }
        assert!(switch_generation(root, &old).await.unwrap().current);
    }

    #[tokio::test]
    async fn names_and_leases_protect_both_views_and_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let old = publish(root, &a, b"[1]").await;
        let new = publish(root, &b, b"[2]").await;
        let view = root.join(generation(&old));
        assert!(view.join("pack/_gen/opt").join(&a).is_dir());
        assert!(!view.join("pack/_gen/opt").join(&b).exists());
        assert_eq!(
            fs::read_link(root.join("init.lua")).await.unwrap(),
            generation(&new).join("init.lua")
        );
        fs::create_dir_all(root.join("aliases")).await.unwrap();
        fs::write(root.join("aliases/.DS_Store"), b"")
            .await
            .unwrap();
        assert_eq!(set_alias(root, "stable", Some(&old)).await.unwrap(), old);
        assert_eq!(set_alias(root, "stable", Some(&old)).await.unwrap(), old);
        assert!(set_alias(root, "stable", None).await.is_err());
        for name in ["..", "a/b", "DEMO", "face", ""] {
            assert!(set_alias(root, name, None).await.is_err());
        }
        assert_eq!(current(root).await.unwrap().as_ref(), Some(&new));
        // Model a generation aging out of the rolling history.
        let truncate = || {
            fs::write(
                root.join("registry.json"),
                serde_json::to_vec(&[&new]).unwrap(),
            )
        };
        truncate().await.unwrap();
        collect_generations(root).await.unwrap();
        assert_eq!(list_generations(root).await.unwrap()[1].aliases, ["stable"]);
        assert_eq!(switch_generation(root, "stable").await.unwrap().id, old);
        assert_eq!(current_inputs(root).await.unwrap().unwrap(), b"[1]");
        switch_generation(root, &new[..16]).await.unwrap();
        remove_alias(root, "stable").await.unwrap();
        truncate().await.unwrap();
        let lease = root
            .join(generation(&old))
            .join("leases")
            .join("active.json");
        fs::create_dir_all(lease.parent().unwrap()).await.unwrap();
        fs::write(&lease, format!(r#"{{"pid":{}}}"#, std::process::id()))
            .await
            .unwrap();
        collect_generations(root).await.unwrap();
        assert!(view.join("pack/_gen/opt").join(&a).is_dir());
        assert_eq!(list_generations(root).await.unwrap()[1].in_use, 1);
        fs::remove_file(&lease).await.unwrap();
        collect_generations(root).await.unwrap();
        assert!(!view.exists() && !root.join("opt").join(&a).exists());
        assert!(root.join("init.lua").is_file() && root.join("opt").join(&b).is_dir());
    }

    #[tokio::test]
    async fn input_only_changes_are_generations_and_ambiguous_switch_is_non_destructive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let package = "b".repeat(32);
        let first = publish(root, &package, b"[1]").await;
        let second = publish(root, &package, b"[2]").await;
        assert_ne!(first, second);
        let mut retained = Retained::read(root).await.unwrap();
        retained.ids.push(format!("{}0", &first[..31]));
        assert!(
            retained
                .resolve(&first[..16])
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert!(switch_generation(root, "../").await.is_err());
        fs::remove_file(
            root.join(generation(&first))
                .join("pack/_gen/opt")
                .join(&package),
        )
        .await
        .unwrap();
        assert!(switch_generation(root, &first).await.is_err());
        assert_eq!(current(root).await.unwrap(), Some(second));
        assert_eq!(current_inputs(root).await.unwrap().unwrap(), b"[2]");
    }

    #[tokio::test]
    async fn foreign_and_recent_unreadable_leases_survive_but_dead_process_is_reaped() {
        let temp = tempfile::tempdir().unwrap();
        let id = "a".repeat(32);
        let leases = temp.path().join(generation(&id)).join("leases");
        fs::create_dir_all(&leases).await.unwrap();
        fs::write(
            leases.join("foreign"),
            br#"{"pid":11111,"host":"other-host"}"#,
        )
        .await
        .unwrap();
        fs::write(leases.join("new"), b"").await.unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        fs::write(leases.join("dead"), format!(r#"{{"pid":{pid}}}"#))
            .await
            .unwrap();
        assert_eq!(live_leases(temp.path()).await.unwrap()[&id], 2);
        assert!(!leases.join("dead").exists());
    }
}
