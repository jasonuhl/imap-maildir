//! Keeps running, and downloads new messages as soon as they arrive (`--watch`).
//!
//! IMAP's IDLE command reports new messages only for the one folder that is open. So we have a
//! thread with its own connection for each watched folder. These threads never download anything:
//! they only tell the main thread that there may be new messages. It connects, and does the same
//! as a run without `--watch`, but only for those folders. From time to time, it does that for all
//! folders, including those that aren't watched.

use crate::imap::{Client, TlsStream};
use crate::{Args, printable, select_folders, sync_folders};
use anyhow::{Result, ensure};
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

/// How long to wait after an error. This doubles each time, up to the maximum.
const MIN_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(300);

/// If this long after an error we still haven't succeeded in checking all folders, we exit, so that
/// someone notices.
const GIVE_UP: Duration = Duration::from_secs(3600);

/// Downloads everything, and then new messages as they arrive. Only returns if there are errors for
/// too long.
pub fn watch(
    args: &Args,
    connect: impl Fn() -> Result<Client<TlsStream>> + Clone + Send + 'static,
) -> Result<Infallible> {
    // We keep `sender`, so that receiving can only fail because of the timeout.
    let (sender, receiver) = channel();
    for folder in args.watch.clone() {
        let (connect, sender) = (connect.clone(), sender.clone());
        thread::spawn(move || watch_folder(&folder, connect, &sender));
    }

    let mut full = args.full; // Only until it has succeeded once.
    let mut failing_since = None;
    let mut next_check = Instant::now();
    let mut retry = MIN_RETRY;
    loop {
        let timeout = next_check.saturating_duration_since(Instant::now());
        let mut changed: HashSet<String> = receiver.recv_timeout(timeout).into_iter().collect();
        changed.extend(receiver.try_iter());
        let check_all = Instant::now() >= next_check;

        let result = connect().and_then(|mut client| {
            let folders = select_folders(&mut client, &args.folder, &args.exclude)?;
            let only = if check_all { None } else { Some(&changed) };
            sync_folders(client, &folders, only, args, full && check_all, &connect)
        });
        match result {
            Ok(()) if check_all => {
                full = false;
                failing_since = None;
                next_check = Instant::now() + Duration::from_secs(args.interval);
                retry = MIN_RETRY;
            }
            Ok(()) => {}
            Err(e) => {
                let since = failing_since.get_or_insert_with(Instant::now);
                ensure!(since.elapsed() < GIVE_UP, "giving up after an hour: {e:#}");
                let e = printable(format_args!("{e:#}"));
                eprintln!("error: {e}. Trying again in {} seconds", retry.as_secs());
                next_check = Instant::now() + retry;
                retry = (retry * 2).min(MAX_RETRY);
            }
        }
    }
}

/// Sends the folder's name whenever it may have new messages. Reconnects after errors, forever:
/// meanwhile, its messages are still downloaded, only later.
fn watch_folder(
    folder: &str,
    connect: impl Fn() -> Result<Client<TlsStream>>,
    changed: &Sender<String>,
) {
    let mut retry = MIN_RETRY;
    loop {
        let start = Instant::now();
        let Err(e) = report_changes(folder, &connect, changed);
        if start.elapsed() > MAX_RETRY {
            retry = MIN_RETRY; // It was working.
        }
        let e = printable(format_args!("{folder}: {e:#}"));
        eprintln!("error: watching {e}. Trying again in {} seconds", retry.as_secs());
        thread::sleep(retry);
        retry = (retry * 2).min(MAX_RETRY);
    }
}

fn report_changes(
    folder: &str,
    connect: impl Fn() -> Result<Client<TlsStream>>,
    changed: &Sender<String>,
) -> Result<Infallible> {
    let mut client = connect()?;
    client.examine(folder)?;
    loop {
        // The first time, this is for messages that arrived before we opened the folder. The server
        // tells us about all later ones.
        changed.send(folder.to_owned())?;
        while !client.idle()? {}
    }
}
