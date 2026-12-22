use anyhow::Result;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::task;

/// Parallel hash computation - BLAKE3 and MD5 on two threads of one blocking task (both are
/// CPU-bound and would otherwise block the async runtime). One copy of the content, not two: an
/// upload's memory is budgeted (s3::mod.rs), and every extra copy counts.
pub async fn compute_hashes_parallel(content: &[u8]) -> (String, String) {
    let content = content.to_vec();
    task::spawn_blocking(move || {
        std::thread::scope(|s| {
            let blake3 = s.spawn(|| blake3::hash(&content).to_hex().to_string());
            let md5 = format!("{:x}", md5::compute(&content));
            (blake3.join().unwrap_or_default(), md5)
        })
    })
    .await
    .unwrap_or_default()
}

/// Buffered file writer.
async fn write_file_optimized(
    path: &std::path::Path,
    content: &[u8],
) -> Result<(), std::io::Error> {
    let file = tokio::fs::File::create(path).await?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file); // 64KB buffer

    writer.write_all(content).await?;
    writer.flush().await?;
    writer.into_inner().sync_all().await?;

    Ok(())
}

/// A temporary name next to `path` (same directory, so same filesystem: a bucket may be its own
/// btrfs subvolume, and rename can't cross one). Random, so it never lands on another object's
/// file: `path.with_extension("tmp")` did, for the object whose key is `<key>.tmp`.
fn temp_path_for(path: &std::path::Path) -> std::path::PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{}.{}.ls-tmp", name, uuid::Uuid::new_v4().simple()))
}

/// Atomic file write: write to a temp file, then rename into place, so readers never see a
/// partially-written file. The rename gives `path` a new inode: anything hard-linked to the old
/// one (deduplicated copies, see `link_or_copy_atomic`) keeps the old bytes.
pub async fn write_file_atomic_optimized(
    path: &std::path::Path,
    content: &[u8],
) -> Result<(), std::io::Error> {
    let temp_path = temp_path_for(path);
    if let Err(e) = write_file_optimized(&temp_path, content).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&temp_path, path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(e);
    }
    Ok(())
}

/// Puts the bytes of `src` at `dst` (replacing it atomically): a hard link when both are on one
/// filesystem (no second copy on disk), else a copy. Each object then has a file of its own at
/// its own path; writes only ever rename a new file into place, never change one, so no object's
/// bytes can change through another's.
pub async fn link_or_copy_atomic(src: &std::path::Path, dst: &std::path::Path) -> Result<(), std::io::Error> {
    if src == dst {
        return Ok(());
    }
    let temp_path = temp_path_for(dst);
    if tokio::fs::hard_link(src, &temp_path).await.is_err() {
        if let Err(e) = tokio::fs::copy(src, &temp_path).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(e);
        }
        if let Ok(f) = tokio::fs::File::open(&temp_path).await {
            let _ = f.sync_all().await;
        }
    }
    let renamed = tokio::fs::rename(&temp_path, dst).await;
    // Also when `dst` already was a link to the same file: POSIX rename then does nothing.
    let _ = tokio::fs::remove_file(&temp_path).await;
    renamed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn temp_file_never_lands_on_another_key() {
        let dir = std::env::temp_dir().join(format!("ls-atomic-{}", uuid::Uuid::new_v4().simple()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("x.tmp"), b"locked object").await.unwrap();
        write_file_atomic_optimized(&dir.join("x"), b"other").await.unwrap();
        assert_eq!(tokio::fs::read(dir.join("x.tmp")).await.unwrap(), b"locked object");
        assert_eq!(tokio::fs::read(dir.join("x")).await.unwrap(), b"other");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn linked_copy_keeps_its_bytes_when_the_source_is_rewritten() {
        let dir = std::env::temp_dir().join(format!("ls-link-{}", uuid::Uuid::new_v4().simple()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        write_file_atomic_optimized(&dir.join("u"), b"X").await.unwrap();
        link_or_copy_atomic(&dir.join("u"), &dir.join("k")).await.unwrap();
        write_file_atomic_optimized(&dir.join("u"), b"Y").await.unwrap();
        assert_eq!(tokio::fs::read(dir.join("k")).await.unwrap(), b"X");
        tokio::fs::remove_file(dir.join("u")).await.unwrap();
        assert_eq!(tokio::fs::read(dir.join("k")).await.unwrap(), b"X");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
