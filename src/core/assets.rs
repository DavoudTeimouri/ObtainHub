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
pub fn safe_join(dest: &Path, entry_path: &Path) -> Result<PathBuf> {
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

    #[test]
    fn tar_gz_rejects_traversal_entry() {
        use flate2::read::GzDecoder;
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        // Manually craft tar bytes with a malicious entry (tar crate rejects ../ when building)
        // Tar header: 512 bytes, file name at offset 0 (100 bytes)
        let mut tar_bytes = vec![0u8; 1024]; // 2 blocks: header + content

        // Write file name "../evil.txt" into header (offset 0)
        let name = b"../evil.txt";
        tar_bytes[..name.len()].copy_from_slice(name);

        // Set file mode to regular file (offset 100, octal "0000644\0")
        tar_bytes[100..108].copy_from_slice(b"0000644\0");
        // Set owner/group to 0 (offset 108, 8 bytes)
        tar_bytes[108..116].copy_from_slice(b"0000000\0");
        // Set size to 4 (offset 124, 12 bytes, octal "00000000004\0")
        tar_bytes[124..136].copy_from_slice(b"00000000004\0");
        // Set mtime to 0 (offset 136, 12 bytes)
        tar_bytes[136..148].copy_from_slice(b"00000000000\0");
        // Set checksum to spaces (offset 148, 8 bytes) - tar crate will validate this
        tar_bytes[148..156].copy_from_slice(b"        ");
        // Set typeflag to '0' (regular file, offset 156)
        tar_bytes[156] = b'0';
        // Write "evil" into content block (offset 512)
        tar_bytes[512..516].copy_from_slice(b"evil");

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        let gz_bytes = encoder.finish().unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();

        let cursor = std::io::Cursor::new(gz_bytes);
        let decoder = GzDecoder::new(cursor);
        let mut archive = tar::Archive::new(decoder);
        let result = extract_tar_safely(&mut archive, &dest);
        assert!(result.is_err(), "tar.gz with parent traversal must be rejected");
        assert!(!tmp.path().join("evil.txt").exists(), "no file written outside dest");
    }
}
