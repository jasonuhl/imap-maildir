//! Writing to a Maildir (https://cr.yp.to/proto/maildir.html).
//!
//! The file names are our record of what has been downloaded. A message is stored as
//!
//!     <seconds>.M<microseconds>P<pid>Q<counter>.<host>,V=<UIDVALIDITY>,UID=<UID>,F=<hash>:2,<flags>
//!
//! IMAP guarantees that within a folder, UIDVALIDITY and UID together identify a message forever.
//! But two folders can have the same UIDVALIDITY, and a file can be moved to another folder without
//! changing its name. So F, a hash of the IMAP folder's name, says where the message came from.
//! Otherwise, we could take it for a different message, which we would then never download.
//! Older versions didn't write F: see `Maildir::accept_unmarked`.
//!
//! Mail readers keep everything before the colon when they change flags or move a message from
//! new/ to cur/, so we will recognize the message later.
//!
//! In addition, the file `.imap-maildir-verified` says up to which UID we have already compared the
//! server's list of messages with these files, so that we need not do it again.

use crate::mbsync::SyncState;
use crate::printable;
use anyhow::{Context, Result, bail};
use std::cell::Cell;
use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const VERIFIED_FILE: &str = ".imap-maildir-verified";

/// Records that all messages up to and including `uid` have been downloaded, and are on disk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Verified {
    pub uid_validity: u32,
    pub uid: u32,
}

pub struct Maildir {
    path: PathBuf,
    /// The directory that contains all our Maildirs.
    root: PathBuf,
    /// The part of the file names that says which IMAP folder a message came from.
    folder_mark: String,
    /// Whether to flush what we write to disk.
    fsync: bool,
    /// The last result of `accept_unmarked`, and the UIDVALIDITY it is for.
    accept_unmarked: Cell<Option<(u32, bool)>>,
}

/// A complete message in tmp/, not yet visible to mail readers. Dropping this deletes the file.
pub struct TmpMessage {
    path: PathBuf,
    name: String,
}

impl Drop for TmpMessage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Maildir {
    /// Opens the Maildir at `path`, which is inside `root`, for the IMAP folder with this name.
    /// Creates it if necessary.
    pub fn open(root: &Path, path: PathBuf, folder_name: &str, fsync: bool) -> Result<Maildir> {
        for subdir in ["tmp", "new", "cur"] {
            let dir = path.join(subdir);
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok(Maildir {
            path,
            root: root.to_owned(),
            folder_mark: folder_mark(folder_name),
            fsync,
            accept_unmarked: Cell::new(None),
        })
    }

    /// Returns the sorted UIDs of the messages that we already have, i.e. those which either we
    /// or mbsync downloaded from the server's folder with this UIDVALIDITY.
    pub fn uids(&self, uid_validity: u32, mbsync: Option<&SyncState>) -> Result<Vec<u32>> {
        let mut uids = Vec::new();
        // Mail readers move messages from new/ to cur/, so this order can't miss a moved message.
        for subdir in ["new", "cur"] {
            for entry in fs::read_dir(self.path.join(subdir))? {
                let name = entry?.file_name();
                let name = name.to_string_lossy();
                if let Some(uid) = number_after(&name, ",UID=") {
                    if number_after(&name, ",V=") == Some(uid_validity)
                        && match mark_in(&name) {
                            Some(mark) => mark == self.folder_mark,
                            None => self.accept_unmarked(uid_validity),
                        }
                    {
                        uids.push(uid);
                    }
                } else if let Some(local_uid) = number_after(&name, ",U=") {
                    let Some(mbsync) = mbsync else {
                        bail!(
                            "{} contains mail from mbsync, but its sync state was not found. \
                             Use --mbsync-state, or else a different Maildir.",
                            self.path.display()
                        );
                    };
                    uids.extend(mbsync.server_uid(uid_validity, local_uid));
                }
            }
        }
        uids.sort_unstable();
        Ok(uids)
    }

    /// Whether files with this folder's UIDVALIDITY, but without a folder mark, must have come from
    /// this folder. If they could have been moved here from another one, we'd rather download some
    /// messages twice than miss any.
    fn accept_unmarked(&self, uid_validity: u32) -> bool {
        if let Some((for_validity, accept)) = self.accept_unmarked.get()
            && for_validity == uid_validity
        {
            return accept;
        }
        // If we can't find out, that is no better than knowing that there is such a folder.
        let accept = self.is_only_one_with(uid_validity).unwrap_or(false);
        if !accept {
            eprintln!(
                "{}: ignoring files from an older version, as they may belong to another folder",
                printable(self.path.display())
            );
        }
        self.accept_unmarked.set(Some((uid_validity, accept)));
        accept
    }

    /// Whether all other Maildirs below the root are known to have a different UIDVALIDITY.
    fn is_only_one_with(&self, uid_validity: u32) -> Result<bool> {
        let this = self.path.canonicalize()?;
        let mut seen = HashSet::new(); // There may be symlinks, even circular ones.
        let mut to_do = vec![self.root.canonicalize()?];
        while let Some(dir) = to_do.pop() {
            if !seen.insert(dir.clone()) {
                continue;
            }
            if dir != this
                && dir.join("cur").is_dir()
                && read_verified(&dir)?.is_none_or(|v| v.uid_validity == uid_validity)
            {
                return Ok(false);
            }
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if ["tmp", "new", "cur"].iter().any(|name| entry.file_name() == *name) {
                    continue;
                }
                match entry.path().canonicalize() {
                    Ok(path) if path.is_dir() => to_do.push(path),
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {} // A dangling symlink.
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(true)
    }

    /// Returns what `set_verified` stored. A damaged file counts as none, as it is only a shortcut.
    pub fn verified(&self) -> Result<Option<Verified>> {
        read_verified(&self.path)
    }

    /// Stores how far we have verified. Call `sync` first: this must never be ahead of the mail.
    pub fn set_verified(&self, verified: Verified) -> Result<()> {
        let path = self.path.join(VERIFIED_FILE);
        let tmp = self.path.join(format!("{VERIFIED_FILE}.tmp"));
        let write = || {
            let mut file = File::create(&tmp)?;
            writeln!(file, "{} {}", verified.uid_validity, verified.uid)?;
            if self.fsync {
                file.sync_all()?;
            }
            // If a power failure undoes this, we just have the previous state again.
            fs::rename(&tmp, &path)
        };
        write().with_context(|| format!("writing {}", path.display()))
    }

    /// Writes a message to tmp/, and makes sure that it is safely on disk.
    pub fn save(&self, message: &mut dyn Read) -> Result<TmpMessage> {
        let name = unique_name()?;
        let path = self.path.join("tmp").join(&name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        let tmp = TmpMessage { path, name };
        let mut writer = BufWriter::new(file);
        copy_with_unix_newlines(message, &mut writer)?;
        let file = writer.into_inner()?;
        if self.fsync {
            file.sync_all()?;
        }
        Ok(tmp)
    }

    /// Moves a message from tmp/ to its final place: new/ if it has no flags, otherwise cur/.
    pub fn deliver(
        &self,
        message: TmpMessage,
        uid_validity: u32,
        uid: u32,
        flags: &[String],
    ) -> Result<()> {
        let mut path = self.path.join("new");
        let mut name = format!("{},V={uid_validity},UID={uid}{}", message.name, self.folder_mark);
        let letters = maildir_flags(flags);
        if !letters.is_empty() {
            path = self.path.join("cur");
            name = format!("{name}:2,{letters}");
        }
        path.push(name);
        // Unlike a rename, creating a hard link can never overwrite an existing file. The name in
        // tmp/ is removed when `message` is dropped.
        fs::hard_link(&message.path, &path)
            .with_context(|| format!("delivering to {}", path.display()))
    }

    /// Makes sure that all delivered messages will still be there after a power failure, by
    /// flushing the directories they are in, up to and including `root`.
    pub fn sync(&self, root: &Path) -> Result<()> {
        if !self.fsync {
            return Ok(());
        }
        let parents = self.path.ancestors().take_while(|dir| dir.starts_with(root));
        for dir in [self.path.join("new"), self.path.join("cur")]
            .iter()
            .map(|d| d.as_path())
            .chain(parents)
        {
            File::open(dir)?.sync_all().with_context(|| format!("flushing {}", dir.display()))?;
        }
        Ok(())
    }
}

fn unique_name() -> Result<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or("localhost".into());
    let host = host.trim().replace('/', "\\057").replace(':', "\\072").replace(',', "\\054");
    let (seconds, micros, pid) = (now.as_secs(), now.subsec_micros(), std::process::id());
    Ok(format!("{seconds}.M{micros}P{pid}Q{count}.{host}"))
}

/// Returns the Maildir equivalents of IMAP flags, in ASCII order as the standard requires.
///
/// We leave out \Deleted, because mail readers might react to a T (trashed) by deleting the file.
fn maildir_flags(flags: &[String]) -> String {
    [("\\Draft", 'D'), ("\\Flagged", 'F'), ("\\Answered", 'R'), ("\\Seen", 'S')]
        .iter()
        .filter(|(name, _)| flags.iter().any(|flag| flag.eq_ignore_ascii_case(name)))
        .map(|(_, letter)| letter)
        .collect()
}

fn read_verified(maildir: &Path) -> Result<Option<Verified>> {
    let path = maildir.join(VERIFIED_FILE);
    match fs::read(&path) {
        Ok(contents) => Ok(parse_verified(&contents)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Returns `,F=` and a hash of the IMAP folder's name. This must never change, or else we wouldn't
/// recognize existing files. So we can't use Rust's `DefaultHasher`, but use 64-bit FNV-1a.
fn folder_mark(folder_name: &str) -> String {
    // This is the only name that is case-insensitive.
    let name = if folder_name.eq_ignore_ascii_case("INBOX") { "INBOX" } else { folder_name };
    let hash = name.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    format!(",F={hash:016x}")
}

/// Returns the part of a file name that `folder_mark` made, if there is one.
fn mark_in(name: &str) -> Option<&str> {
    let mark = &name[name.find(",F=")?..];
    let end = mark[1..].find([',', ':']).map_or(mark.len(), |i| i + 1);
    Some(&mark[..end])
}

fn parse_verified(contents: &[u8]) -> Option<Verified> {
    let line = std::str::from_utf8(contents).ok()?.strip_suffix('\n')?;
    let (uid_validity, uid) = line.split_once(' ')?;
    Some(Verified { uid_validity: uid_validity.parse().ok()?, uid: uid.parse().ok()? })
}

/// Parses the number that follows `key` in a file name.
fn number_after(name: &str, key: &str) -> Option<u32> {
    let (_, rest) = name.split_once(key)?;
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Copies a message, converting line endings from CRLF (used by IMAP) to LF (used in Maildirs).
fn copy_with_unix_newlines(from: &mut dyn Read, to: &mut impl Write) -> Result<()> {
    let mut buffer = [0; 16 << 10];
    let mut pending_cr = false; // Whether we have read a CR that we have not written yet.
    loop {
        let length = from.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        for &byte in &buffer[..length] {
            if pending_cr && byte != b'\n' {
                to.write_all(b"\r")?;
            }
            pending_cr = byte == b'\r';
            if !pending_cr {
                to.write_all(&[byte])?;
            }
        }
    }
    if pending_cr {
        to.write_all(b"\r")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newlines() {
        for (input, expected) in
            [("a\r\nb\r\n", "a\nb\n"), ("a\rb\nc\r\r\n\r", "a\rb\nc\r\n\r"), ("", "")]
        {
            // Reading one byte at a time exercises every possible split between reads.
            let mut one_by_one = OneByOne(input.as_bytes());
            for reader in [&mut input.as_bytes() as &mut dyn Read, &mut one_by_one] {
                let mut output = Vec::new();
                copy_with_unix_newlines(reader, &mut output).unwrap();
                assert_eq!(output, expected.as_bytes());
            }
        }
    }

    struct OneByOne<'a>(&'a [u8]);

    impl Read for OneByOne<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(&mut buffer[..1])
        }
    }

    #[test]
    fn file_names() {
        let name = "1.M2P3Q4.host,V=55,UID=66,U=7:2,S";
        assert_eq!(number_after(name, ",V="), Some(55));
        assert_eq!(number_after(name, ",UID="), Some(66));
        assert_eq!(number_after(name, ",U="), Some(7));
        assert_eq!(number_after("1.2.host:2,S", ",UID="), None);
    }

    #[test]
    fn folder_marks() {
        // Published test vectors of FNV-1a.
        assert_eq!(folder_mark(""), ",F=cbf29ce484222325");
        assert_eq!(folder_mark("foobar"), ",F=85944171f73967e8");
        assert_eq!(folder_mark("inbox"), folder_mark("INBOX"));
        assert_ne!(folder_mark("a"), folder_mark("A"));

        assert_eq!(mark_in("1.2.host,V=5,UID=6,F=0a:2,FS"), Some(",F=0a"));
        assert_eq!(mark_in("1.2.host,V=5,UID=6,F=0a,U=7:2,"), Some(",F=0a"));
        assert_eq!(mark_in("1.2.host,V=5,UID=6,F=0a"), Some(",F=0a"));
        assert_eq!(mark_in("1.2.host,V=5,UID=6:2,FS"), None);
    }

    #[test]
    fn verified() {
        assert_eq!(parse_verified(b"9 123\n"), Some(Verified { uid_validity: 9, uid: 123 }));
        for damaged in ["", "\n", "9\n", "9 123", "9 x\n", "9 1 2\n", "9 4294967296\n", "\0\0"] {
            assert_eq!(parse_verified(damaged.as_bytes()), None, "{damaged:?}");
        }
    }

    #[test]
    fn flags() {
        let flags = ["\\seen", "\\Deleted", "$Junk", "\\Flagged"].map(String::from);
        assert_eq!(maildir_flags(&flags), "FS");
    }
}
