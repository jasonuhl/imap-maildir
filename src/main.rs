//! Downloads mail from an IMAP server to local Maildirs. See README.md for the design.

mod folders;
mod imap;
mod maildir;
mod mbsync;
mod watch;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use maildir::{Maildir, Verified};
use mbsync::SyncState;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Number of messages to request per network round trip. The limiting factor is the length of the
/// command: 500 UIDs take up to 5500 bytes, and servers should accept 8192 (RFC 7162, section 4).
const BATCH_SIZE: usize = 500;

/// Download mail from an IMAP server to local Maildirs, without ever deleting anything.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// IMAP server, which must support TLS on port 993
    #[arg(long, default_value = "imap.fastmail.com")]
    host: String,

    /// User name to log in with
    #[arg(long)]
    user: String,

    /// File whose first line is the password (may be /dev/stdin)
    #[arg(long, value_name = "FILE")]
    password_file: PathBuf,

    /// Download only folders matching this pattern, e.g. "INBOX" or "Lists/*" (repeatable)
    #[arg(long, value_name = "PATTERN", default_value = "*")]
    folder: Vec<String>,

    /// Don't download folders matching this pattern (repeatable)
    #[arg(long, value_name = "PATTERN")]
    exclude: Vec<String>,

    /// Only list the selected folders, and where they would be stored
    #[arg(long)]
    list: bool,

    /// Check all messages, not only new ones, to replace local files that were deleted or moved
    #[arg(long)]
    full: bool,

    /// Don't flush anything to disk, which is faster. But after a power failure or system crash,
    /// messages can be missing or damaged without any error, and --full may not repair them
    #[arg(long)]
    no_fsync: bool,

    /// Keep running, and download new messages in this folder as soon as they arrive. All other
    /// selected folders are checked regularly (repeatable)
    #[arg(long, value_name = "FOLDER", conflicts_with = "list")]
    watch: Vec<String>,

    /// With --watch, how often to check all folders
    #[arg(long, value_name = "SECONDS", default_value_t = 300, requires = "watch",
          value_parser = clap::value_parser!(u64).range(1..=86400))]
    interval: u64,

    /// Location of mbsync's state files, with % in place of the folder name [default: .mbsyncstate
    /// in each Maildir]
    #[arg(long, value_name = "PATH")]
    mbsync_state: Option<String>,

    /// Existing directory in which to store the mail, with one Maildir per folder
    root: PathBuf,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {}", printable(format_args!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

/// Escapes control characters. Everything we print that may contain text from the server, such as
/// folder names and errors, must go through this, so that it can't send commands to the terminal.
fn printable(text: impl Display) -> String {
    let mut escaped = String::new();
    for c in text.to_string().chars() {
        if c.is_control() {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    escaped
}

fn run() -> Result<()> {
    let args = Args::parse();
    let password = std::fs::read_to_string(&args.password_file)
        .with_context(|| format!("reading {}", args.password_file.display()))?;
    let password = password.lines().next().context("the password file is empty")?;
    let (host, user, password) = (args.host.clone(), args.user.clone(), password.to_owned());
    let connect = move || imap::connect(&host, &user, &password);

    let mut client = connect()?;
    let folders = select_folders(&mut client, &args.folder, &args.exclude)?;
    if args.list {
        for folder in folders.values() {
            let path = match folders::local_path(folder) {
                Ok(path) => args.root.join(path).display().to_string(),
                Err(e) => format!("error: {e}"),
            };
            println!("{} -> {}", printable(&folder.name), printable(path));
        }
        return Ok(());
    }

    let _lock = lock_root(&args.root, &format!("{}@{}\n", args.user, args.host), !args.no_fsync)?;
    if args.watch.is_empty() {
        return sync_folders(client, &folders, None, &args, args.full, connect);
    }
    for name in &args.watch {
        ensure!(
            folders.contains_key(name),
            "can't watch {name:?}: not one of the selected folders"
        );
    }
    drop(client);
    match watch::watch(&args, connect)? {}
}

/// Downloads all messages that we don't have yet from these folders, or if `only` is given, from
/// those which it contains. An error in one folder doesn't stop us from trying the others.
fn sync_folders(
    mut client: imap::Client<imap::TlsStream>,
    folders: &BTreeMap<String, imap::Folder>,
    only: Option<&HashSet<String>>,
    args: &Args,
    full: bool,
    connect: impl Fn() -> Result<imap::Client<imap::TlsStream>>,
) -> Result<()> {
    let mut paths = HashSet::new();
    let mut failures = 0;
    for folder in folders.values() {
        let result = folders::local_path(folder).and_then(|path| {
            ensure!(paths.insert(path.clone()), "another folder is also stored in {path:?}");
            if only.is_some_and(|only| !only.contains(&folder.name)) {
                return Ok(());
            }
            sync_folder(&mut client, &folder.name, &path, args, full)
        });
        if let Err(e) = result {
            eprintln!("error: {}", printable(format_args!("{}: {e:#}", folder.name)));
            failures += 1;
            // We may have stopped in the middle of a response, so this connection is unusable.
            client = connect()?;
        }
    }
    ensure!(failures == 0, "{failures} of {} folders are incomplete", folders.len());
    Ok(())
}

/// Returns the folders, by name, that match any of the `include` and none of the `exclude`
/// patterns.
fn select_folders(
    client: &mut imap::Client<imap::TlsStream>,
    include: &[String],
    exclude: &[String],
) -> Result<BTreeMap<String, imap::Folder>> {
    let mut selected = BTreeMap::new();
    for pattern in include {
        let folders = client.list(pattern)?;
        ensure!(!folders.is_empty(), "no folder matches {pattern:?}");
        selected.extend(folders.into_iter().map(|folder| (folder.name.clone(), folder)));
    }
    for pattern in exclude {
        for folder in client.list(pattern)? {
            selected.remove(&folder.name);
        }
    }
    Ok(selected)
}

/// Makes sure that we are the only instance writing to this directory (until the returned file is
/// closed), and that it is only ever used for one account. Otherwise, we could mistake one
/// account's messages for another's, as their UIDs may coincide.
fn lock_root(root: &Path, account: &str, fsync: bool) -> Result<File> {
    let path = root.join(".imap-maildir");
    let mut file =
        OpenOptions::new().read(true).append(true).create(true).open(&path).with_context(|| {
            format!("opening {} (the directory must already exist)", path.display())
        })?;
    file.try_lock().with_context(|| format!("locking {}", path.display()))?;
    let mut owner = String::new();
    file.read_to_string(&mut owner)?;
    if owner.is_empty() {
        file.write_all(account.as_bytes())?;
        if fsync {
            file.sync_all()?;
        }
    } else if owner != account {
        bail!("{} is already used for the account {}", root.display(), owner.trim_end());
    }
    Ok(file)
}

/// Downloads all messages that we don't have yet.
///
/// This only returns successfully after comparing the server's list of messages with the files that
/// are really there, plus those that we have just delivered, and finding nothing missing. Messages
/// for which an earlier run has already done that are left out, unless `full` is set.
fn sync_folder(
    client: &mut imap::Client<imap::TlsStream>,
    name: &str,
    path: &Path,
    args: &Args,
    full: bool,
) -> Result<()> {
    let maildir_path = args.root.join(path);
    let maildir = Maildir::open(&args.root, maildir_path.clone(), name, !args.no_fsync)?;
    let state_file = match &args.mbsync_state {
        Some(pattern) => pattern.replace('%', &path.to_string_lossy().replace('/', "!")).into(),
        None => maildir_path.join(".mbsyncstate"),
    };

    let mut verified = if full { None } else { maildir.verified()? };
    let mut made_progress = true;
    // The sorted UIDs of what we have delivered in this run, and the UIDVALIDITY they belong to. A
    // mail reader may already have moved these messages to another folder, so if we don't find
    // their files, that doesn't mean that they are missing.
    let mut delivered = Vec::new();
    let mut delivered_validity = None;
    let now_verified = loop {
        let status = client.examine(name)?;
        let uid_validity = status.uid_validity;
        if delivered_validity != Some(uid_validity) {
            delivered.clear();
            delivered_validity = Some(uid_validity);
        }
        let after = verified.filter(|v| v.uid_validity == uid_validity).map(|v| v.uid);
        let mut missing = if let Some(after) = after {
            if status.uid_next.is_some_and(|next| next <= after.saturating_add(1)) {
                return Ok(()); // No new messages.
            }
            let Some(uids) = client.new_uids(after, status.message_count)? else {
                eprintln!(
                    "{}: the list of new messages is inconsistent, so checking all",
                    printable(name)
                );
                verified = None;
                continue;
            };
            uids
        } else {
            let uids = client.all_uids()?;
            ensure!(
                uids.len() >= status.message_count,
                "server listed only {} of {} messages",
                uids.len(),
                status.message_count
            );
            uids
        };
        // Not UIDNEXT - 1, so that we only rely on UIDs that we have really seen.
        let highest = missing.iter().copied().max().or(after).unwrap_or(0);

        if !missing.is_empty() {
            let mbsync = SyncState::load(&state_file, &maildir_path)?;
            let present = maildir.uids(uid_validity, mbsync.as_ref())?;
            missing.retain(|uid| {
                present.binary_search(uid).is_err() && delivered.binary_search(uid).is_err()
            });
        }
        if missing.is_empty() {
            break Verified { uid_validity, uid: highest };
        }
        ensure!(
            made_progress,
            "server did not send {} messages, starting with UID {}",
            missing.len(),
            missing[0]
        );

        let delivered_before = delivered.len();
        let mut requested = 0;
        for batch in missing.chunks(BATCH_SIZE) {
            requested += batch.len();
            eprintln!("{}: downloading {requested}/{}", printable(name), missing.len());
            client.fetch(
                batch,
                |body| maildir.save(body),
                |message, uid, flags| {
                    maildir.deliver(message, uid_validity, uid, flags)?;
                    delivered.push(uid);
                    Ok(())
                },
            )?;
        }
        delivered.sort_unstable();
        delivered.dedup();
        made_progress = delivered.len() > delivered_before;
    };
    maildir.sync(&args.root)?;
    if verified != Some(now_verified) {
        maildir.set_verified(now_verified)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_text() {
        assert_eq!(printable("Entwürfe 😀 \\ \"x\""), "Entwürfe 😀 \\ \"x\"");
        assert_eq!(printable("a\x1b[31m\r\n\u{9b}2J\x7f"), "a\\u{1b}[31m\\r\\n\\u{9b}2J\\u{7f}");
    }
}
