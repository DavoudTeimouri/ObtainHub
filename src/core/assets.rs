use anyhow::Result;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tempfile;

/// Calculate SHA256 of bytes
pub fn calculate_sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Join dest with a path component, rejecting traversal (../, absolute, etc.)
fn safe_join(dest: &Path, entry_path: &Path) -> Result<PathBuf> {
    let mut normalized = PathBuf::new();
    let mut depth = 0;
    for c in entry_path.components() {
        match c {
            std::path::Component::ParentDir => {
                if depth == 0 {
                    anyhow::bail!("Refusing parent traversal escaping install directory: {}", entry_path.display());
                }
                depth -= 1;
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::RootDir => { anyhow::bail!("Refusing absolute path: {}", entry_path.display()); }
            std::path::Component::Prefix(_) => { anyhow::bail!("Refusing prefixed path: {}", entry_path.display()); }
            other => {
                depth += 1;
                normalized.push(other.as_os_str());
            }
        }
    }
    // Build final path and verify it stays under dest
    let final_path = dest.join(&normalized);
    if !final_path.starts_with(dest) {
        anyhow::bail!("Refusing path escaping install directory: {}", entry_path.display());
    }
    Ok(final_path)
}

/// Extract archive bytes to destination directory with zip-slip/tar-slip protection
pub fn extract_archive(name: &str, bytes: &[u8], dest: &Path) -> Result<()> {
    let name_lower = name.to_lowercase();

    if name_lower.ends_with(".zip") {
        extract_zip(bytes, dest)
    } else if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tgz") {
        extract_tar_gz(bytes, dest)
    } else if name_lower.ends_with(".tar.xz") || name_lower.ends_with(".txz") {
        extract_tar_xz(bytes, dest)
    } else {
        // Single binary or unknown - just copy
        let dest_path = dest.join(name);
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest_path, bytes)?;
        Ok(())
    }
}

fn extract_zip(bytes: &[u8], dest: &Path) -> Result<()> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let outpath = safe_join(dest, Path::new(file.name()))?;

        if file.name().ends_with('/') {
            std::fs::create_dir_all(&outpath)?;
        } else {
            if let Some(parent) = outpath.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut outfile = std::fs::File::create(&outpath)?;
            std::io::copy(&mut file, &mut outfile)?;
        }
    }
    Ok(())
}

fn extract_tar_gz(bytes: &[u8], dest: &Path) -> Result<()> {
    let cursor = std::io::Cursor::new(bytes);
    let decoder = flate2::read::GzDecoder::new(cursor);
    let mut archive = tar::Archive::new(decoder);
    extract_tar_safely(&mut archive, dest)
}

fn extract_tar_xz(bytes: &[u8], dest: &Path) -> Result<()> {
    use std::io::{BufWriter, Write};

    // Decompress to a temp file first
    let temp_dir = tempfile::tempdir()?;
    let temp_tar = temp_dir.path().join("archive.tar");
    let mut writer = BufWriter::new(std::fs::File::create(&temp_tar)?);

    lzma_rs::xz_decompress(&mut std::io::Cursor::new(bytes), &mut writer)?;
    writer.flush()?;
    drop(writer);

    // Now extract the tar file with path validation
    let tar_file = std::fs::File::open(&temp_tar)?;
    let mut archive = tar::Archive::new(tar_file);
    extract_tar_safely(&mut archive, dest)
}

/// Extract tar entries with path traversal protection
fn extract_tar_safely(archive: &mut tar::Archive<impl std::io::Read>, dest: &Path) -> Result<()> {
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        let outpath = safe_join(dest, &path)?;

        if entry.header().entry_type().is_dir() {
            std::fs::create_dir_all(&outpath)?;
        } else {
            if let Some(parent) = outpath.parent() {
                std::fs::create_dir_all(parent)?;
            }
            entry.unpack(outpath)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tar::{Builder, Header};
    use flate2::write::GzEncoder;
    use flate2::Compression;

    #[test]
    fn safe_join_rejects_absolute_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        let result = safe_join(dest, Path::new("/etc/passwd"));
        assert!(result.is_err(), "absolute path must be rejected");
    }

    #[test]
    fn safe_join_rejects_parent_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        let result = safe_join(dest, Path::new("../evil.txt"));
        assert!(result.is_err(), "parent traversal must be rejected");
    }

    #[test]
    fn safe_join_allows_normal_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        let result = safe_join(dest, Path::new("normal.txt"));
        assert!(result.is_ok(), "normal path should be allowed");
    }
}
