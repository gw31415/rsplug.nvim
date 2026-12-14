//! Local checkouts are inputs only. Snapshot bytes into a private tree before
//! publishing so a subsequent edit cannot mutate a retained generation.
use super::{MergeConfig, Snapshot, invalid};
use std::{
    fs,
    hash::{Hash, Hasher},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use xxhash_rust::xxh3::Xxh3;

pub(super) async fn capture(
    path: &Path,
    cache: &Path,
    merge: &MergeConfig,
) -> io::Result<Snapshot> {
    let root = path
        .canonicalize()
        .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    if !root.is_dir() {
        return Err(invalid(format!(
            "not a local directory: {}",
            path.display()
        )));
    }
    let store = cache.join(".local");
    fs::create_dir_all(&store)?;
    if !fs::symlink_metadata(cache)?.is_dir() || !fs::symlink_metadata(&store)?.is_dir() {
        return Err(invalid(
            "expected real directories for the local snapshot store",
        ));
    }
    let store = store.canonicalize()?;
    if store.starts_with(&root) || root.starts_with(&store) {
        return Err(invalid(
            "the local checkout and snapshot store must not overlap",
        ));
    }
    let ignore = merge.ignore.clone();
    tokio::task::spawn_blocking(move || {
        let temp = tempfile::Builder::new()
            .prefix(".capture-")
            .tempdir_in(&store)?;
        let mut digest = Xxh3::new();
        let mut stack = vec![PathBuf::new()];
        let mut buf = [0; 64 * 1024];
        while let Some(dir) = stack.pop() {
            let mut entries = fs::read_dir(root.join(&dir))?
                .map(|entry| entry.map(|e| dir.join(e.file_name())))
                .collect::<io::Result<Vec<_>>>()?;
            entries.sort();
            for relative in entries {
                let name = relative.file_name().unwrap();
                if name == ".git"
                    || name == ".rsplug-manifest-v1.json"
                    || name == ".rsplug_build_success"
                    || ignore.matched(&relative)
                {
                    continue;
                }
                let src = root.join(&relative);
                let dst = temp.path().join(&relative);
                let metadata = fs::symlink_metadata(&src)?;
                relative.hash(&mut digest);
                if metadata.is_dir() {
                    digest.write_u8(0);
                    fs::create_dir(&dst)?;
                    stack.push(relative);
                } else if metadata.is_file() {
                    digest.write_u8(1);
                    digest.write_u64(metadata.len());
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        digest.write_u32(metadata.permissions().mode());
                    }
                    let mut input = fs::File::open(&src)?;
                    let mut output = fs::File::create(&dst)?;
                    loop {
                        let n = input.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        output.write_all(&buf[..n])?;
                        digest.write(&buf[..n]);
                    }
                    fs::set_permissions(dst, metadata.permissions())?;
                } else if metadata.is_symlink() {
                    let target = fs::read_link(&src)?;
                    if target.is_absolute() || !src.canonicalize()?.starts_with(&root) {
                        return Err(invalid(format!(
                            "local symlink leaves the checkout: {}",
                            src.display()
                        )));
                    }
                    digest.write_u8(2);
                    target.hash(&mut digest);
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(target, dst)?;
                    #[cfg(not(unix))]
                    return Err(invalid("local symlinks require Unix"));
                } else {
                    return Err(invalid(format!("not a regular file: {}", src.display())));
                }
            }
        }
        let digest = digest.digest128();
        let key = format!("{digest:032x}");
        let destination = store.join(&key);
        if !destination.try_exists()? {
            fs::rename(temp.path(), destination)?;
        } else if !fs::symlink_metadata(&destination)?.is_dir() {
            return Err(invalid("invalid local snapshot directory"));
        }
        Ok(Snapshot {
            root: Path::new(".local").join(key),
            digest: digest.to_le_bytes(),
            lock_id: None,
        })
    })
    .await
    .map_err(io::Error::other)?
}
