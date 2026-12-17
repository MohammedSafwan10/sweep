//! Fail-closed content fingerprints. These detect drift, not atomic transactions.
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotMode {
    #[default]
    Content,
    Metadata,
}

fn is_content_mode(mode: &SnapshotMode) -> bool {
    *mode == SnapshotMode::Content
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeSnapshot {
    pub sha256: String,
    pub entries: u64,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "is_content_mode")]
    pub mode: SnapshotMode,
}

/// Optional counters shared by planning/rechecking workers. Never carry approval.
#[derive(Debug, Default)]
pub struct SnapshotProgress {
    files: AtomicU64,
    bytes: AtomicU64,
}

impl SnapshotProgress {
    pub fn counts(&self) -> (u64, u64) {
        (
            self.files.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    volume: u64,
    index: u64,
}

struct Entry {
    path: PathBuf,
    is_dir: bool,
    meta_digest: [u8; 25],
    directory_identity: Option<Identity>,
}

struct Fingerprint {
    digest: [u8; 32],
    bytes: u64,
}

#[derive(Clone, Copy)]
enum OpenKind {
    Directory,
    FileContents,
    FileMetadata,
}

/// Hash every entry, including empty directories and full file contents.
/// Entry digests are folded in sorted path order, independent of worker scheduling.
pub fn capture(root: &Path) -> io::Result<TreeSnapshot> {
    capture_mode_with_progress(root, SnapshotMode::Content, None)
}

pub fn capture_with_progress(
    root: &Path,
    progress: Option<&SnapshotProgress>,
) -> io::Result<TreeSnapshot> {
    capture_mode_with_progress(root, SnapshotMode::Content, progress)
}

pub fn capture_mode(root: &Path, mode: SnapshotMode) -> io::Result<TreeSnapshot> {
    capture_mode_with_progress(root, mode, None)
}

pub fn capture_mode_with_progress(
    root: &Path,
    mode: SnapshotMode,
    progress: Option<&SnapshotProgress>,
) -> io::Result<TreeSnapshot> {
    // One shared pool caps hashing even when independent cleanup jobs are parallel.
    static POOL: OnceLock<Result<rayon::ThreadPool, String>> = OnceLock::new();
    let pool = POOL
        .get_or_init(|| {
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(16));
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .thread_name(|n| format!("sweep-snapshot-{n}"))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| io::Error::other(error.clone()))?;
    capture_in_pool_with_mode(root, mode, progress, pool)
}

#[cfg(test)]
fn capture_in_pool(
    root: &Path,
    progress: Option<&SnapshotProgress>,
    pool: &rayon::ThreadPool,
) -> io::Result<TreeSnapshot> {
    capture_in_pool_with_mode(root, SnapshotMode::Content, progress, pool)
}

fn capture_in_pool_with_mode(
    root: &Path,
    mode: SnapshotMode,
    progress: Option<&SnapshotProgress>,
    pool: &rayon::ThreadPool,
) -> io::Result<TreeSnapshot> {
    let entries = inventory_in_pool(root, pool)?;
    let mut digest = Sha256::new();
    match mode {
        SnapshotMode::Content => digest.update(b"sweep-tree-snapshot-v2\0"),
        SnapshotMode::Metadata => digest.update(b"sweep-tree-snapshot-meta-v1\0"),
    }
    let mut bytes = 0_u64;
    // Bound intermediate hashes and open handles, even for a million-entry tree.
    for batch in entries.chunks(512) {
        let hashes: Vec<io::Result<Fingerprint>> = pool.install(|| {
            batch
                .par_iter()
                .map(|entry| fingerprint(root, entry, mode, progress))
                .collect()
        });
        for hash in hashes {
            let hash = hash?;
            digest.update(hash.digest);
            bytes = bytes
                .checked_add(hash.bytes)
                .ok_or_else(|| io::Error::other("snapshot byte count overflow"))?;
        }
    }
    // Recheck every directory after the entire pass: its children may
    // have changed while another entry was being inspected.
    let checks: io::Result<()> = pool.install(|| {
        entries
            .par_iter()
            .filter(|entry| entry.directory_identity.is_some())
            .try_for_each(|entry| {
                let file = open_no_follow(&entry.path, OpenKind::Directory)?;
                let probe = probe_handle(&file)?;
                if !probe.is_dir
                    || probe.is_link_or_reparse
                    || probe.meta_digest != entry.meta_digest
                    || Some(probe.identity) != entry.directory_identity
                {
                    return Err(io::Error::other("directory changed while taking snapshot"));
                }
                Ok(())
            })
    });
    checks?;
    Ok(TreeSnapshot {
        sha256: format!("{:x}", digest.finalize()),
        entries: entries.len() as u64,
        bytes,
        mode,
    })
}

#[cfg(test)]
fn inventory(root: &Path) -> io::Result<Vec<Entry>> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .map_err(|e| io::Error::other(e.to_string()))?;
    inventory_in_pool(root, &pool)
}

fn inventory_in_pool(root: &Path, pool: &rayon::ThreadPool) -> io::Result<Vec<Entry>> {
    fn walk_dir(path: PathBuf) -> io::Result<Vec<Entry>> {
        let file = open_no_follow(&path, OpenKind::Directory)?;
        let probe = probe_handle(&file)?;
        if !probe.is_dir || probe.is_link_or_reparse {
            return Err(io::Error::other("directory changed while taking snapshot"));
        }
        let mut out = vec![Entry {
            path: path.clone(),
            is_dir: true,
            meta_digest: probe.meta_digest,
            directory_identity: Some(probe.identity),
        }];
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let child_path = entry.path();
            // On Windows, `DirEntry::metadata()` uses `WIN32_FIND_DATAW` directly
            // with zero extra syscalls and does not follow symlinks.
            #[cfg(windows)]
            let child_meta = entry.metadata()?;
            #[cfg(not(windows))]
            let child_meta = fs::symlink_metadata(&child_path)?;
            if crate::scanner::metadata_is_link_or_reparse(&child_meta) {
                return Err(io::Error::other(
                    "snapshot refuses links and reparse points",
                ));
            }
            if child_meta.is_dir() {
                subdirs.push(child_path);
            } else if child_meta.is_file() {
                out.push(Entry {
                    path: child_path,
                    is_dir: false,
                    meta_digest: metadata_digest(&child_meta)?,
                    directory_identity: None,
                });
            } else {
                return Err(io::Error::other("snapshot refuses special files"));
            }
        }
        if !subdirs.is_empty() {
            let sub_results: Vec<io::Result<Vec<Entry>>> =
                subdirs.into_par_iter().map(walk_dir).collect();
            for res in sub_results {
                out.extend(res?);
            }
        }
        Ok(out)
    }

    let root_meta = fs::symlink_metadata(root)?;
    if crate::scanner::metadata_is_link_or_reparse(&root_meta) {
        return Err(io::Error::other(
            "snapshot refuses links and reparse points",
        ));
    }
    let mut entries = if root_meta.is_dir() {
        pool.install(|| walk_dir(root.to_path_buf()))?
    } else if root_meta.is_file() {
        vec![Entry {
            path: root.to_path_buf(),
            is_dir: false,
            meta_digest: metadata_digest(&root_meta)?,
            directory_identity: None,
        }]
    } else {
        return Err(io::Error::other("snapshot refuses special files"));
    };
    // Deterministic sorted path order so worker count never changes the digest.
    entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn fingerprint(
    root: &Path,
    entry: &Entry,
    mode: SnapshotMode,
    progress: Option<&SnapshotProgress>,
) -> io::Result<Fingerprint> {
    let mut digest = Sha256::new();
    let name = entry
        .path
        .strip_prefix(root)
        .map_err(io::Error::other)?
        .as_os_str()
        .as_encoded_bytes();
    digest.update((name.len() as u64).to_le_bytes());
    digest.update(name);
    digest.update([u8::from(entry.is_dir)]);
    let metadata = entry.meta_digest;
    digest.update(metadata);
    let (id, bytes) = if let Some(id) = entry.directory_identity {
        (id, 0)
    } else if mode == SnapshotMode::Metadata {
        let file = open_no_follow(&entry.path, OpenKind::FileMetadata)?;
        let probe = probe_handle(&file)?;
        if !probe.is_file || probe.is_link_or_reparse || probe.meta_digest != metadata {
            return Err(io::Error::other("file changed while taking snapshot"));
        }
        if let Some(progress) = progress {
            progress.files.fetch_add(1, Ordering::Relaxed);
            progress.bytes.fetch_add(probe.len, Ordering::Relaxed);
        }
        (probe.identity, probe.len)
    } else {
        let mut file = open_no_follow(&entry.path, OpenKind::FileContents)?;
        let probe = probe_handle(&file)?;
        if !probe.is_file || probe.is_link_or_reparse || probe.meta_digest != metadata {
            return Err(io::Error::other("file changed while taking snapshot"));
        }
        let id = probe.identity;
        let mut content = Sha256::new();
        let mut buffer = [0_u8; 256 * 1024];
        let mut bytes = 0_u64;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            content.update(&buffer[..count]);
            bytes = bytes
                .checked_add(count as u64)
                .ok_or_else(|| io::Error::other("snapshot byte count overflow"))?;
            if let Some(progress) = progress {
                progress.bytes.fetch_add(count as u64, Ordering::Relaxed);
            }
        }
        if bytes != probe.len || probe_handle(&file)?.meta_digest != metadata {
            return Err(io::Error::other("file changed while taking snapshot"));
        }
        // Handle metadata alone cannot detect an atomically replaced name.
        let after = open_no_follow(&entry.path, OpenKind::FileMetadata)?;
        let after_probe = probe_handle(&after)?;
        if !after_probe.is_file
            || after_probe.is_link_or_reparse
            || after_probe.meta_digest != metadata
            || after_probe.identity != id
        {
            return Err(io::Error::other("path changed while taking snapshot"));
        }
        digest.update(content.finalize());
        if let Some(progress) = progress {
            progress.files.fetch_add(1, Ordering::Relaxed);
        }
        (id, bytes)
    };
    digest.update(id.volume.to_le_bytes());
    digest.update(id.index.to_le_bytes());
    Ok(Fingerprint {
        digest: digest.finalize().into(),
        bytes,
    })
}

fn open_no_follow(path: &Path, kind: OpenKind) -> io::Result<File> {
    let directory = matches!(kind, OpenKind::Directory);
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        // Identity/metadata probes need no content access. Asking for GENERIC_READ
        // unnecessarily engages content filters and fails more access checks.
        if !matches!(kind, OpenKind::FileContents) {
            options.access_mode(FILE_READ_ATTRIBUTES);
        }
        options.custom_flags(
            FILE_FLAG_OPEN_REPARSE_POINT
                | if directory {
                    FILE_FLAG_BACKUP_SEMANTICS
                } else {
                    0
                },
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            libc::O_NOFOLLOW
                | if directory {
                    libc::O_DIRECTORY
                } else {
                    libc::O_NONBLOCK
                },
        );
    }
    options.open(path)
}

struct HandleProbe {
    is_dir: bool,
    is_file: bool,
    is_link_or_reparse: bool,
    len: u64,
    meta_digest: [u8; 25],
    identity: Identity,
}

/// Single-syscall handle probe on Windows (`GetFileInformationByHandle` once
/// instead of `file.metadata()` + `identity()` calling it twice).
#[cfg(windows)]
fn probe_handle(file: &File) -> io::Result<HandleProbe> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed File keeps this handle live; info is valid writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let attrs = info.dwFileAttributes;
    let is_link_or_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    let is_dir = !is_link_or_reparse && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    let is_file = !is_link_or_reparse && !is_dir;
    let len = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    let readonly = (attrs & FILE_ATTRIBUTE_READONLY) != 0;
    let modified = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
        | u64::from(info.ftLastWriteTime.dwLowDateTime);
    let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    Ok(HandleProbe {
        is_dir,
        is_file,
        is_link_or_reparse,
        len,
        meta_digest: pack_metadata_digest(len, readonly, modified, created),
        identity: Identity {
            volume: u64::from(info.dwVolumeSerialNumber),
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        },
    })
}

#[cfg(unix)]
fn probe_handle(file: &File) -> io::Result<HandleProbe> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    let is_link_or_reparse = crate::scanner::metadata_is_link_or_reparse(&meta);
    Ok(HandleProbe {
        is_dir: meta.is_dir(),
        is_file: meta.is_file(),
        is_link_or_reparse,
        len: meta.len(),
        meta_digest: metadata_digest(&meta)?,
        identity: Identity {
            volume: meta.dev(),
            index: meta.ino(),
        },
    })
}

fn pack_metadata_digest(len: u64, readonly: bool, modified: u64, created: u64) -> [u8; 25] {
    let mut data = [0u8; 25];
    data[0..8].copy_from_slice(&len.to_le_bytes());
    data[8] = u8::from(readonly);
    data[9..17].copy_from_slice(&modified.to_le_bytes());
    data[17..25].copy_from_slice(&created.to_le_bytes());
    data
}

#[cfg(windows)]
fn metadata_digest(meta: &Metadata) -> io::Result<[u8; 25]> {
    use std::os::windows::fs::MetadataExt;
    Ok(pack_metadata_digest(
        meta.len(),
        meta.permissions().readonly(),
        meta.last_write_time(),
        meta.creation_time(),
    ))
}

#[cfg(not(windows))]
fn metadata_digest(meta: &Metadata) -> io::Result<[u8; 25]> {
    fn unix_nanos(time: std::time::SystemTime) -> u64 {
        time.duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0)
    }
    let modified = unix_nanos(meta.modified()?);
    let created = meta.created().map(unix_nanos).unwrap_or(0);
    Ok(pack_metadata_digest(
        meta.len(),
        meta.permissions().readonly(),
        modified,
        created,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_counts_produce_identical_snapshots_and_exact_progress() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("empty")).unwrap();
        fs::create_dir(root.path().join("nested")).unwrap();
        for index in 0..600 {
            fs::write(
                root.path().join("nested").join(format!("{index}.bin")),
                [index as u8; 128],
            )
            .unwrap();
        }
        fs::write(root.path().join("large.bin"), vec![42; 150_000]).unwrap();
        let mut expected = None;
        for workers in [1, 2, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            let counters = SnapshotProgress::default();
            let snapshot = capture_in_pool(root.path(), Some(&counters), &pool).unwrap();
            assert_eq!(snapshot.entries, 604);
            assert_eq!(snapshot.bytes, 600 * 128 + 150_000);
            assert_eq!(counters.counts(), (601, snapshot.bytes));
            if let Some(expected) = &expected {
                assert_eq!(&snapshot, expected);
            }
            expected = Some(snapshot);
        }
    }

    #[test]
    fn empty_directories_and_zero_byte_files_are_distinct() {
        let root = tempfile::tempdir().unwrap();
        let empty = capture(root.path()).unwrap();
        assert_eq!((empty.entries, empty.bytes), (1, 0));
        fs::create_dir(root.path().join("empty")).unwrap();
        let directory = capture(root.path()).unwrap();
        assert_ne!(directory, empty);
        fs::write(root.path().join("zero"), []).unwrap();
        let file = capture(root.path()).unwrap();
        assert_ne!(file, directory);
        assert_eq!((file.entries, file.bytes), (3, 0));
    }

    #[test]
    fn inventory_to_open_changes_fail_closed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        fs::write(&path, b"old").unwrap();
        let entries = inventory(&path).unwrap();
        fs::write(&path, b"longer replacement").unwrap();
        assert!(fingerprint(&path, &entries[0], SnapshotMode::Content, None).is_err());
        fs::remove_file(&path).unwrap();
        assert!(fingerprint(&path, &entries[0], SnapshotMode::Content, None).is_err());
    }

    #[test]
    fn metadata_mode_is_deterministic_and_detects_structural_and_size_changes() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        fs::write(root.path().join("sub/a.bin"), b"hello").unwrap();
        let mut expected = None;
        for workers in [1, 2, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            let snap = capture_in_pool_with_mode(root.path(), SnapshotMode::Metadata, None, &pool)
                .unwrap();
            assert_eq!(snap.mode, SnapshotMode::Metadata);
            assert_eq!((snap.entries, snap.bytes), (3, 5));
            if let Some(prev) = &expected {
                assert_eq!(&snap, prev);
            }
            expected = Some(snap);
        }
        let before = expected.unwrap();
        // Size change must change metadata digest.
        fs::write(root.path().join("sub/a.bin"), b"hello world").unwrap();
        let after_size = capture_mode(root.path(), SnapshotMode::Metadata).unwrap();
        assert_ne!(after_size, before);
        // Added file must change metadata digest.
        fs::write(root.path().join("sub/b.bin"), b"x").unwrap();
        let after_add = capture_mode(root.path(), SnapshotMode::Metadata).unwrap();
        assert_ne!(after_add, after_size);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_special_files_are_refused_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), b"protected").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        assert!(capture(root.path()).is_err());
        assert!(open_no_follow(&root.path().join("link"), OpenKind::Directory).is_err());
        fs::remove_file(root.path().join("link")).unwrap();
        let socket = std::os::unix::net::UnixListener::bind(root.path().join("socket")).unwrap();
        assert!(capture(root.path()).is_err());
        drop(socket);
        assert!(outside.path().join("keep").exists());
    }
}
