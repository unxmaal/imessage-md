use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};

pub const CHAT_DB: &str = "chat.db";
pub const ATTACHMENTS: &str = "Attachments";
pub const STICKER_CACHE: &str = "StickerCache";
pub const ADDRESS_BOOK: &str = "AddressBook";
pub const AB_FILE: &str = "AddressBook-v22.abcddb";

/// How long a backup may sit on a busy or locked source before giving up.
const BUSY_DEADLINE: Duration = Duration::from_secs(120);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CopyStats {
    pub copied: u64,
    pub skipped: u64,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct SnapshotSummary {
    pub databases: u64,
    pub files: CopyStats,
}

/// Consistent copy of a live SQLite database through the online backup API.
pub fn backup_db(src: &Path, dst: &Path) -> Result<()> {
    let source = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening {}", src.display()))?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_extension("partial");
    let _ = fs::remove_file(&tmp);
    {
        let mut dest = Connection::open(&tmp)?;
        {
            let backup = Backup::new(&source, &mut dest)?;
            let mut busy_since: Option<Instant> = None;
            loop {
                match backup.step(1024)? {
                    StepResult::Done => break,
                    StepResult::More => busy_since = None,
                    StepResult::Busy | StepResult::Locked => {
                        let since = *busy_since.get_or_insert_with(Instant::now);
                        if since.elapsed() > BUSY_DEADLINE {
                            bail!("{} stayed busy for {:?}", src.display(), BUSY_DEADLINE);
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    _ => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        }
        // A WAL-mode source leaves the copy flagged WAL; readers then need write access.
        dest.pragma_update(None, "journal_mode", "DELETE")?;
    }
    fs::rename(&tmp, dst)?;
    Ok(())
}

fn same_file(src: &fs::Metadata, dst: &Path) -> bool {
    match fs::metadata(dst) {
        Ok(d) => d.len() == src.len() && d.modified().ok() == src.modified().ok(),
        Err(_) => false,
    }
}

/// Copy `src` to `dst` unless `dst` already has the same size and mtime.
pub fn copy_if_changed(src: &Path, dst: &Path, stats: &mut CopyStats) -> Result<()> {
    let meta = fs::metadata(src)?;
    if same_file(&meta, dst) {
        stats.skipped += 1;
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dst).with_context(|| format!("copying {}", src.display()))?;
    if let Ok(mtime) = meta.modified() {
        fs::File::options()
            .write(true)
            .open(dst)?
            .set_modified(mtime)?;
    }
    stats.copied += 1;
    stats.bytes += meta.len();
    Ok(())
}

/// Mirror a directory tree, copying only new or changed regular files.
pub fn mirror_tree(src: &Path, dst: &Path, stats: &mut CopyStats) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = src.join(&rel);
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("warning: cannot read {}: {e}", dir.display());
                continue;
            }
        };
        for entry in entries {
            let entry = entry?;
            let ty = entry.file_type()?;
            let child = rel.join(entry.file_name());
            if ty.is_dir() {
                stack.push(child);
            } else if ty.is_file()
                && let Err(e) = copy_if_changed(&src.join(&child), &dst.join(&child), stats)
            {
                eprintln!("warning: {e:#}");
            }
        }
    }
    Ok(())
}

/// AddressBook databases under `ab_root`, as paths relative to it.
pub fn address_books(ab_root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if ab_root.join(AB_FILE).is_file() {
        found.push(PathBuf::from(AB_FILE));
    }
    if let Ok(entries) = fs::read_dir(ab_root.join("Sources")) {
        let mut sources: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
        sources.sort();
        for name in sources {
            let rel = Path::new("Sources").join(name).join(AB_FILE);
            if ab_root.join(&rel).is_file() {
                found.push(rel);
            }
        }
    }
    found
}

pub fn snapshot(messages: &Path, address_book: &Path, out: &Path) -> Result<SnapshotSummary> {
    let chat = messages.join(CHAT_DB);
    if !chat.is_file() {
        bail!(
            "{} not found or not readable. Grant Full Disk Access to your terminal \
             (System Settings > Privacy & Security > Full Disk Access).",
            chat.display()
        );
    }
    fs::create_dir_all(out)?;
    let mut summary = SnapshotSummary::default();
    backup_db(&chat, &out.join(CHAT_DB))?;
    summary.databases += 1;

    for rel in address_books(address_book) {
        match backup_db(&address_book.join(&rel), &out.join(ADDRESS_BOOK).join(&rel)) {
            Ok(()) => summary.databases += 1,
            Err(e) => eprintln!("warning: skipping address book {}: {e:#}", rel.display()),
        }
    }

    for dir in [ATTACHMENTS, STICKER_CACHE] {
        mirror_tree(&messages.join(dir), &out.join(dir), &mut summary.files)?;
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_copies_wal_database_and_leaves_rollback_journal() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.db");
        let conn = Connection::open(&src).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1),(2);")
            .unwrap();
        let dst = dir.path().join("out/copy.db");
        backup_db(&src, &dst).unwrap();
        drop(conn);
        let copy = Connection::open_with_flags(&dst, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let n: i64 = copy
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        let mode: String = copy
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }

    #[test]
    fn mirror_skips_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a");
        fs::create_dir_all(src.join("x/y")).unwrap();
        fs::write(src.join("x/y/f.jpg"), b"img").unwrap();
        fs::write(src.join("g.pdf"), b"doc").unwrap();
        let dst = dir.path().join("b");
        let mut s = CopyStats::default();
        mirror_tree(&src, &dst, &mut s).unwrap();
        assert_eq!((s.copied, s.skipped), (2, 0));
        let mut s = CopyStats::default();
        mirror_tree(&src, &dst, &mut s).unwrap();
        assert_eq!((s.copied, s.skipped), (0, 2));
        fs::write(src.join("g.pdf"), b"changed doc").unwrap();
        let mut s = CopyStats::default();
        mirror_tree(&src, &dst, &mut s).unwrap();
        assert_eq!((s.copied, s.skipped), (1, 1));
        assert_eq!(fs::read(dst.join("g.pdf")).unwrap(), b"changed doc");
    }

    #[test]
    fn finds_root_and_source_address_books() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(AB_FILE), b"").unwrap();
        for s in ["B", "A"] {
            fs::create_dir_all(root.join("Sources").join(s)).unwrap();
            fs::write(root.join("Sources").join(s).join(AB_FILE), b"").unwrap();
        }
        fs::create_dir_all(root.join("Sources/C")).unwrap();
        let found = address_books(root);
        assert_eq!(
            found,
            vec![
                PathBuf::from(AB_FILE),
                PathBuf::from("Sources/A").join(AB_FILE),
                PathBuf::from("Sources/B").join(AB_FILE),
            ]
        );
    }
}
