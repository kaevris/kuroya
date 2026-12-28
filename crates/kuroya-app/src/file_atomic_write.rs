use anyhow::{Context, bail};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt;

use crate::file_decode::{UTF8_BOM, floor_char_boundary, path_has_utf8_bom};
use kuroya_core::TextSnapshot;

const SAVE_TEMP_CREATE_ATTEMPTS: u32 = 32;
/// Keeps the temporary name within the 255 bytes file systems allow, however
/// long the name of the saved file is.
const SAVE_TEMP_NAME_MAX_BYTES: usize = 64;
static SAVE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Saves `text` and returns the file that was written, which differs from `path`
/// when `path` is a symlink: the link is kept and its target is replaced.
///
/// Opening a file strips its UTF-8 byte order mark, so a file that has one on
/// disk gets it back here.
pub(crate) async fn write_text_snapshot_atomic_async(
    path: &Path,
    text: TextSnapshot,
) -> anyhow::Result<PathBuf> {
    let target = resolve_save_symlink_async(path).await?;
    let path = target.as_path();
    let replaces_file = validate_save_target_async(path).await?.is_some();
    let restore_bom = replaces_file
        && !text.chunks().next().is_some_and(starts_with_bom)
        && path_has_utf8_bom_async(path).await;

    let (temp, mut file) = create_unique_temp_file_async(path, replaces_file).await?;
    let result = async {
        if restore_bom {
            file.write_all(&UTF8_BOM).await?;
        }
        for chunk in text.chunks() {
            file.write_all(chunk.as_bytes()).await?;
        }
        file.sync_all().await?;
        drop(file);
        let target_metadata = ensure_target_allows_atomic_replace_async(path).await?;
        preserve_permissions_async(target_metadata.as_ref(), &temp).await?;
        tokio::fs::rename(&temp, path).await?;
        sync_parent_dir_best_effort_async(path).await;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }

    result.map(|()| target)
}

fn starts_with_bom(text: &str) -> bool {
    text.as_bytes().starts_with(&UTF8_BOM)
}

async fn path_has_utf8_bom_async(path: &Path) -> bool {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || path_has_utf8_bom(&path))
        .await
        .unwrap_or(false)
}

async fn resolve_save_symlink_async(path: &Path) -> anyhow::Result<PathBuf> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => tokio::fs::canonicalize(path)
            .await
            .map(crate::native_paths::normalize_native_path)
            .with_context(|| format!("failed to follow save symlink {}", path.display())),
        _ => Ok(path.to_path_buf()),
    }
}

pub(crate) fn write_text_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    let replaces_file = validate_save_target(path)?.is_some();
    let restore_bom = replaces_file && !starts_with_bom(text) && path_has_utf8_bom(path);

    let (temp, mut file) = create_unique_temp_file(path, replaces_file)?;
    let result = (|| -> anyhow::Result<()> {
        if restore_bom {
            file.write_all(&UTF8_BOM)?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        let target_metadata = ensure_target_allows_atomic_replace(path)?;
        preserve_permissions(target_metadata.as_ref(), &temp)?;
        std::fs::rename(&temp, path)?;
        sync_parent_dir_best_effort(path);
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }

    result
}

/// Options for a new temporary save file. When it will replace an existing file
/// it starts out readable by the owner only, because it holds the new contents
/// before the permissions of the replaced file are copied to it.
fn temp_file_options(replaces_file: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if replaces_file {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = replaces_file;
    options
}

fn create_unique_temp_file(path: &Path, replaces_file: bool) -> anyhow::Result<(PathBuf, File)> {
    create_unique_temp_file_from_candidates(
        path,
        replaces_file,
        (0..SAVE_TEMP_CREATE_ATTEMPTS).map(|attempt| temporary_path(path, attempt)),
    )
}

fn create_unique_temp_file_from_candidates<I>(
    path: &Path,
    replaces_file: bool,
    candidates: I,
) -> anyhow::Result<(PathBuf, File)>
where
    I: IntoIterator<Item = PathBuf>,
{
    let mut collisions = 0;
    for temp in candidates {
        match temp_file_options(replaces_file).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                collisions += 1;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to create temporary save file {}", temp.display())
                });
            }
        }
    }

    bail!(
        "failed to create unique temporary save file near {} after {} collisions",
        path.display(),
        collisions
    )
}

async fn create_unique_temp_file_async(
    path: &Path,
    replaces_file: bool,
) -> anyhow::Result<(PathBuf, tokio::fs::File)> {
    let mut collisions = 0;
    for attempt in 0..SAVE_TEMP_CREATE_ATTEMPTS {
        let temp = temporary_path(path, attempt);
        match tokio::fs::OpenOptions::from(temp_file_options(replaces_file))
            .open(&temp)
            .await
        {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                collisions += 1;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to create temporary save file {}", temp.display())
                });
            }
        }
    }

    bail!(
        "failed to create unique temporary save file near {} after {} collisions",
        path.display(),
        collisions
    )
}

fn validate_save_target(path: &Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    ensure_path_names_file(path)?;
    ensure_parent_dir(path)?;
    ensure_target_allows_atomic_replace(path)
}

async fn validate_save_target_async(path: &Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    ensure_path_names_file(path)?;
    ensure_parent_dir_async(path).await?;
    ensure_target_allows_atomic_replace_async(path).await
}

fn ensure_path_names_file(path: &Path) -> anyhow::Result<()> {
    if path.file_name().is_none() {
        bail!("save path must name a file: {}", path.display());
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> anyhow::Result<()> {
    let Some(parent) = parent_dir(path) else {
        return Ok(());
    };
    match std::fs::metadata(parent) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => bail!("save parent path is not a directory: {}", parent.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create save parent directory {}",
                    parent.display()
                )
            })?;
            match std::fs::metadata(parent).with_context(|| {
                format!(
                    "failed to inspect save parent directory {}",
                    parent.display()
                )
            })? {
                metadata if metadata.is_dir() => Ok(()),
                _ => bail!("save parent path is not a directory: {}", parent.display()),
            }
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to inspect save parent directory {}",
                parent.display()
            )
        }),
    }
}

async fn ensure_parent_dir_async(path: &Path) -> anyhow::Result<()> {
    let Some(parent) = parent_dir(path) else {
        return Ok(());
    };
    match tokio::fs::metadata(parent).await {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => bail!("save parent path is not a directory: {}", parent.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tokio::fs::create_dir_all(parent).await.with_context(|| {
                format!(
                    "failed to create save parent directory {}",
                    parent.display()
                )
            })?;
            match tokio::fs::metadata(parent).await.with_context(|| {
                format!(
                    "failed to inspect save parent directory {}",
                    parent.display()
                )
            })? {
                metadata if metadata.is_dir() => Ok(()),
                _ => bail!("save parent path is not a directory: {}", parent.display()),
            }
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to inspect save parent directory {}",
                parent.display()
            )
        }),
    }
}

fn ensure_target_allows_atomic_replace(path: &Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            bail!("save target is a directory: {}", path.display())
        }
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("save target is a symlink: {}", path.display())
        }
        Ok(metadata) if !metadata.is_file() => {
            bail!("save target is not a file: {}", path.display())
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("failed to inspect save target {}", path.display()))
        }
    }
}

async fn ensure_target_allows_atomic_replace_async(
    path: &Path,
) -> anyhow::Result<Option<std::fs::Metadata>> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => {
            bail!("save target is a directory: {}", path.display())
        }
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("save target is a symlink: {}", path.display())
        }
        Ok(metadata) if !metadata.is_file() => {
            bail!("save target is not a file: {}", path.display())
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("failed to inspect save target {}", path.display()))
        }
    }
}

fn preserve_permissions(
    target_metadata: Option<&std::fs::Metadata>,
    temp: &Path,
) -> anyhow::Result<()> {
    if let Some(metadata) = target_metadata {
        std::fs::set_permissions(temp, metadata.permissions())?;
    }
    Ok(())
}

async fn preserve_permissions_async(
    target_metadata: Option<&std::fs::Metadata>,
    temp: &Path,
) -> anyhow::Result<()> {
    if let Some(metadata) = target_metadata {
        tokio::fs::set_permissions(temp, metadata.permissions()).await?;
    }
    Ok(())
}

fn sync_parent_dir_best_effort(path: &Path) {
    if let Some(parent) = parent_dir(path) {
        let _ = sync_dir(parent);
    }
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> anyhow::Result<()> {
    let dir = File::open(path)?;
    dir.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

async fn sync_parent_dir_best_effort_async(path: &Path) {
    if let Some(parent) = parent_dir(path) {
        let _ = sync_dir_async(parent).await;
    }
}

#[cfg(unix)]
async fn sync_dir_async(path: &Path) -> anyhow::Result<()> {
    let dir = tokio::fs::File::open(path).await?;
    dir.sync_all().await?;
    Ok(())
}

#[cfg(not(unix))]
async fn sync_dir_async(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

fn parent_dir(path: &Path) -> Option<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

fn temporary_path(path: &Path, attempt: u32) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = SAVE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    temporary_path_with_unique(path, unique, sequence, attempt)
}

fn temporary_path_with_unique(path: &Path, unique: u128, sequence: u64, attempt: u32) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("kuroya-save");
    let file_name = &file_name[..floor_char_boundary(file_name, SAVE_TEMP_NAME_MAX_BYTES)];
    path.with_file_name(format!(
        ".{file_name}.tmp.{}.{}.{}.{}",
        std::process::id(),
        unique,
        sequence,
        attempt
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        create_unique_temp_file_from_candidates, ensure_target_allows_atomic_replace,
        ensure_target_allows_atomic_replace_async, temporary_path_with_unique,
        validate_save_target,
    };
    use kuroya_core::TextBuffer;
    use std::{
        fs,
        io::Write,
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "kuroya-atomic-write-{name}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .join("src")
            .join("main.rs")
    }

    fn remove_root(path: &Path) {
        let root = path.parent().and_then(Path::parent).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn atomic_temp_creation_skips_existing_candidate_without_truncating_it() {
        let path = temp_file("collision");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let stale = temporary_path_with_unique(&path, 17, 23, 0);
        let next = temporary_path_with_unique(&path, 17, 23, 1);
        fs::write(&stale, b"stale crash temp").unwrap();

        let (temp, mut file) =
            create_unique_temp_file_from_candidates(&path, true, [stale.clone(), next.clone()])
                .unwrap();
        file.write_all(b"new save temp").unwrap();
        drop(file);

        assert_eq!(temp, next);
        assert_eq!(fs::read(&stale).unwrap(), b"stale crash temp");
        assert_eq!(fs::read(&next).unwrap(), b"new save temp");

        remove_root(&path);
    }

    #[test]
    fn save_target_validation_allows_missing_and_existing_file_targets() {
        let path = temp_file("regular-target");
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        validate_save_target(&path).unwrap();

        fs::write(&path, b"existing").unwrap();
        validate_save_target(&path).unwrap();

        remove_root(&path);
    }

    #[test]
    fn target_replace_validation_returns_metadata_for_existing_targets_only() {
        let path = temp_file("target-metadata");
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        assert!(
            ensure_target_allows_atomic_replace(&path)
                .unwrap()
                .is_none()
        );

        fs::write(&path, b"existing").unwrap();
        let metadata = ensure_target_allows_atomic_replace(&path)
            .unwrap()
            .expect("existing file metadata");

        assert!(metadata.is_file());

        remove_root(&path);
    }

    #[tokio::test]
    async fn async_target_replace_validation_returns_metadata_for_existing_targets_only() {
        let path = temp_file("async-target-metadata");
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        assert!(
            ensure_target_allows_atomic_replace_async(&path)
                .await
                .unwrap()
                .is_none()
        );

        fs::write(&path, b"existing").unwrap();
        let metadata = ensure_target_allows_atomic_replace_async(&path)
            .await
            .unwrap()
            .expect("existing file metadata");

        assert!(metadata.is_file());

        remove_root(&path);
    }

    #[test]
    fn save_target_validation_rejects_non_file_targets() {
        let path = temp_file("directory-target");
        fs::create_dir_all(&path).unwrap();

        let error = validate_save_target(&path).unwrap_err().to_string();

        assert!(error.contains("save target is a directory"));
        assert!(error.contains(&path.display().to_string()));

        remove_root(&path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_save_writes_through_a_symlink_and_keeps_the_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let link = temp_file("symlink-save");
        let root = link.parent().unwrap().to_path_buf();
        let target = root.join("dotfiles").join("real.rs");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink("dotfiles/real.rs", &link).unwrap();
        let buffer = TextBuffer::from_text(1, None, "new".to_owned());

        let written = super::write_text_snapshot_atomic_async(&link, buffer.text_snapshot())
            .await
            .unwrap();

        assert_eq!(written, target.canonicalize().unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        fs::remove_file(&target).unwrap();
        let error = super::write_text_snapshot_atomic_async(&link, buffer.text_snapshot())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("failed to follow save symlink"));

        remove_root(&link);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_rejects_file_symlink_target_without_replacing_link() {
        use std::os::unix::fs::symlink;

        let path = temp_file("symlink-target");
        let linked = path.with_file_name("linked.rs");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&linked, b"linked").unwrap();
        symlink(&linked, &path).unwrap();

        let error = super::write_text_atomic(&path, "replacement")
            .unwrap_err()
            .to_string();

        assert!(error.contains("save target is a symlink"));
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&linked).unwrap(), b"linked");

        remove_root(&path);
    }

    #[tokio::test]
    async fn saves_keep_the_byte_order_mark_of_the_file() {
        let path = temp_file("bom");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "\u{feff}old").unwrap();
        let buffer = TextBuffer::from_text(1, None, "new".to_owned());

        super::write_text_snapshot_atomic_async(&path, buffer.text_snapshot())
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}new");

        super::write_text_atomic(&path, "newer").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}newer");

        super::write_text_atomic(&path, "\u{feff}own mark").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}own mark");

        let plain = path.with_file_name("plain.rs");
        fs::write(&plain, "old").unwrap();
        super::write_text_snapshot_atomic_async(&plain, buffer.text_snapshot())
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&plain).unwrap(), "new");

        remove_root(&path);
    }

    #[tokio::test]
    async fn saves_files_with_the_longest_allowed_name() {
        let root = temp_file("long-name");
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        let path = root.with_file_name(format!("{}.rs", "é".repeat(126)));
        let buffer = TextBuffer::from_text(1, None, "async".to_owned());

        super::write_text_snapshot_atomic_async(&path, buffer.text_snapshot())
            .await
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"async");
        super::write_text_atomic(&path, "sync").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"sync");

        remove_root(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn temporary_save_file_for_an_existing_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_file("private-temp");
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        let (sync_temp, _) = super::create_unique_temp_file(&path, true).unwrap();
        let (async_temp, _) = super::create_unique_temp_file_async(&path, true)
            .await
            .unwrap();
        for temp in [sync_temp, async_temp] {
            let mode = fs::metadata(&temp).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }

        remove_root(&path);
    }
}
