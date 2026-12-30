# imap-maildir

Downloads mail from an IMAP server (such as Fastmail) to local Maildirs, in one direction only. It never changes anything on the server, and never deletes or overwrites a local message.

## Usage

    cargo install --path .
    mkdir ~/Mail
    imap-maildir --user me@fastmail.com --password-file ~/.fastmail-password ~/Mail

Fastmail requires an [app password](https://www.fastmail.help/hc/en-us/articles/360058752854). Keep the file private (`chmod 600`), or use a password manager: `pass fastmail | imap-maildir --password-file /dev/stdin ...`

Run the same command again to download new mail, or to resume after an interruption. **Exit status 0 means that every message in the selected folders has been downloaded**, in this run or an earlier one. Otherwise, some may be missing: look at the error messages, and run it again.

To be fast, a run only looks at messages that are newer than those already checked. So if you delete or move a local file, it normally stays gone. But it may be downloaded again if the run that downloaded it didn't finish the folder, for example because the connection was lost, or if everything has to be checked again (see [Design](#design)). To download all such messages again, use `--full`, which compares everything on the server with your local files.

By default, all folders are downloaded. To choose:

    --folder INBOX --folder 'Lists/*'     # only these
    --exclude Trash --exclude Spam        # all but these
    --list                                # only show what would be selected

`*` matches anything, and `%` anything within one level of the hierarchy. Patterns are matched by the server against its own folder names, which are the ones on the left in the output of `--list`.

## Faster downloads without flushing to disk

By default, every message is flushed to disk (`fsync`) before it counts as downloaded, which can take most of the time on slow disks. `--no-fsync` turns off all flushing, and leaves it to the operating system to write everything to disk later. This is safe as long as you don't have a system crash before the data has been written.

This option is best suited to a large first download.

## Downloading new mail immediately

With `--watch`, the program keeps running, uses IMAP IDLE, and downloads new mail in a folder as soon as it arrives:

    imap-maildir --user me@fastmail.com --password-file ~/.fastmail-password --watch INBOX ~/Mail

Repeat it to watch several folders: `--watch INBOX --watch Lists/rust`. Give the exact names, as on the left in the output of `--list`. Each one needs a permanent connection to the server, which may limit their number. All other selected folders are checked every 5 minutes, which `--interval SECONDS` changes.

After an error, it tries again. It only exits if the first connection fails, or if there have been errors for an hour without having downloaded everything in between. So start it again if it exits, and look at the error messages, as there is no exit status 0 to tell you that everything has been downloaded.

While it is running, you can't start another instance for the same directory, for example with `--full`: stop it first, which is safe at any time.

## Using a mail reader at the same time

You can read, flag, move and delete messages with a mail reader such as mutt, even while this program is running. It never touches a message again after delivering it. Nothing you do is sent to the server.

In rare cases, a message can be downloaded twice, for example if it is renamed at the very moment when we look for it. We accept that, to be sure not to miss any.

## Reusing mbsync's Maildirs

Mail which mbsync already downloaded is not downloaded again. This requires:

- the same directory layout: `SubFolders Verbatim`, and the inbox at `<root>/INBOX` (use a symlink if it is elsewhere);
- mbsync's default UID scheme, with `,U=<number>` in the file names (not `AltMap`);
- mbsync's sync state. With `SyncState *` it is found automatically. Otherwise, give its location, with `%` for the folder name. For mbsync's default, which depends on the names of your stores, that is something like

      --mbsync-state "$HOME/.local/state/isync/:fastmail-remote:%_:fastmail-local:%"

  or `$HOME/.mbsync/:...` (look at what is there).

Try it on one small folder first. Keep the state files, and use the option every time, because it is what tells us which messages mbsync downloaded. (If you forget it, you get an error, not duplicates.) mbsync's files are never modified.

**Stop using mbsync on these Maildirs afterwards.** It would see our messages as new local ones, and depending on its configuration, upload them to the server.

## Containers

To build an image with [Podman](https://podman.io/), and run it:

    podman build -t imap-maildir-local .
    podman run --rm -it --userns keep-id:uid=1000,gid=1000 \
        -v ~/Mail:/Mail -v ~/.fastmail-password:/password:ro \
        imap-maildir-local --user me@fastmail.com --password-file /password /Mail

The program runs as the unprivileged user `user` (UID 1000) in the container. With rootless Podman, `--userns` maps that user to you, so that it can read the password and the downloaded files belong to you.

There is also an image with the development tools, which works on the source code in the current directory:

    podman build -t imap-maildir-dev --target dev .
    alias dev='podman run --rm --userns keep-id:uid=1000,gid=1000 -v .:/src -v imap-maildir-cargo:/cargo imap-maildir-dev'
    dev cargo build --release       # writes target/release/imap-maildir, as on the host
    dev cargo test
    dev cargo clippy
    dev cargo fmt --check
    dev cargo audit                 # fetches the latest advisories first

The `imap-maildir-cargo` volume only caches downloads.

## Running regularly

Use a systemd timer or cron, for example every hour. Make sure that you notice if the exit status isn't 0. If you use the container image, rebuild it regularly with `podman build --pull=always --no-cache`, to get Debian's security updates.

## Design

For each folder:

1. Open the folder. If its UIDNEXT shows that there is nothing above the last verified UID (see below), we're done.
2. Ask the server for the UIDs of all newer messages (`UID FETCH <verified+1>:* (UID)`). With `--full`, or if nothing has been verified yet, ask for all UIDs (`UID SEARCH ALL`).
3. Get the UIDs of all messages we have, from the names of the local files.
4. If nothing is missing, flush the directories to disk, store the highest UID as verified, and we're done.
5. Download what is missing, 500 messages per round trip, and go back to step 1. From then on, what we have just delivered is not missing, even if the file is gone, because a mail reader or filter may already have moved it.

So success is always the result of comparing the server's list with the files that really exist, or that we have just delivered, either now or in an earlier run.

- **Verified UID.** `.imap-maildir-verified` in each Maildir contains the folder's UIDVALIDITY, and the UID up to which everything has been downloaded. It is only written after a successful comparison, and after the mail is safely on disk. If it is missing or damaged, or if UIDVALIDITY has changed, everything is checked. Deleting it never loses mail, but messages that you have deleted or moved will be downloaded again.
- **Incomplete lists.** A server that leaves out messages must not make us skip them forever. For the full list, we compare the length with the number of messages in the folder. For a list of new messages, we check that their positions in the folder have no gaps and reach to its end, and that the message before them is not new. If that fails, we check everything.
- **Identity.** The file name contains the folder's UIDVALIDITY and the message's UID, which together identify a message within its folder forever. It also contains a hash of the folder's name on the server, because folders can have the same UIDVALIDITY: if you move a file to another folder without renaming it, we must not take it for one of that folder's own messages, and skip that one. If the server renumbers a folder, UIDVALIDITY changes and everything is downloaded again: duplicates are better than lost mail. The same happens if you rename a folder on the server.
- **Files from older versions.** Their names don't contain that hash. We only accept them if every other Maildir below the root has a `.imap-maildir-verified` with a different UIDVALIDITY. Otherwise we ignore them, with a message, and may download their messages again. This only matters when everything is checked, or after an interrupted run. (We can't detect files that came from a Maildir which has since been deleted, or is somewhere else.)
- **Delivery.** A message is written to `tmp/`, flushed to disk, and then hard-linked into `new/` or `cur/`. Unlike a rename, that can't overwrite anything. A crash can at worst leave an unfinished file in `tmp/`, which is harmless.
- **Memory.** Message contents are streamed from the network to disk. Only the UIDs are held in memory: about 20 bytes per message at the peak, for one folder at a time. (Measured: 20 MB for a folder with 1M messages.)
- **TLS.** Uses [rustls](https://github.com/rustls/rustls), with the system's CA certificates. There is no option to turn off verification, or to connect without TLS.
- **Errors.** If anything goes wrong in one folder, we report it, reconnect, and carry on with the next one. The exit status will be 1.
- **Watching.** Each watched folder has a thread with its own connection, which uses `IDLE` to wait for new messages. It only wakes up the main thread, which then connects, and does the steps above for that folder. So there is only one place that downloads, and it doesn't rely on what `IDLE` reports. When a thread has (re)connected, it wakes up the main thread once, because of the messages that arrived before.
- **One root, one account.** `<root>/.imap-maildir` contains the account name, and is locked while we run.

Limitations: flags (read, flagged, ...) are stored when a message is downloaded, and not updated later. Line endings are converted from CRLF to LF, as is usual in Maildirs. The file system must support hard links. Only Linux has been tested.

| File | Purpose |
|---|---|
| `src/main.rs` | Command line, and the sync algorithm |
| `src/watch.rs` | `--watch` |
| `src/imap.rs` | IMAP client |
| `src/maildir.rs` | Reading and writing Maildirs |
| `src/folders.rs` | Folder names to paths |
| `src/mbsync.rs` | Reading mbsync's state files |

## Tests

    cargo test                                # unit tests
    cargo build --release && tests/e2e.sh     # against Dovecot and mbsync, in Podman

## License

Copyright 2026 Jason Uhlenkott

This program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 2 of the License, or (at your option) any later version. It is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See [LICENSE](LICENSE) for details.
