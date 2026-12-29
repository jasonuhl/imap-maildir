//! Reading mbsync's sync state, so that we don't download messages again that mbsync already has.
//!
//! mbsync gives each local message its own local UID, and stores it in the file name as `,U=<n>`.
//! The sync state file maps the server's ("far") UIDs to these local ("near") UIDs:
//!
//!     FarUidValidity 1686823001
//!     NearUidValidity 1686823055
//!     MaxPulledUid 2
//!     MaxPushedUid 2
//!                         <- blank line
//!     1 1 S               <- far UID, near UID, flags
//!     2 2 >S              <- `>` means that the local message is only a placeholder

use anyhow::{Context, Result, bail, ensure};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;

#[derive(Default)]
pub struct SyncState {
    far_uid_validity: u32,
    near_uid_validity: u32,
    /// Pairs of (near UID, far UID), sorted.
    uids: Vec<(u32, u32)>,
}

impl SyncState {
    /// Loads the state file for the given Maildir. Returns None if there is no such file.
    pub fn load(state_file: &Path, maildir: &Path) -> Result<Option<SyncState>> {
        let file = match File::open(state_file) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            file => file.with_context(|| format!("opening {}", state_file.display()))?,
        };
        let state = Self::parse(BufReader::new(file))
            .with_context(|| format!("reading {}", state_file.display()))?;

        // The near UIDs are only meaningful if the state belongs to this very Maildir.
        let path = maildir.join(".uidvalidity");
        let near =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        ensure!(
            near.lines().next() == Some(&state.near_uid_validity.to_string()),
            "{} does not belong to {}",
            state_file.display(),
            maildir.display()
        );
        Ok(Some(state))
    }

    fn parse(reader: impl BufRead) -> Result<SyncState> {
        let mut state = SyncState::default();
        let mut in_header = true;
        for line in reader.lines() {
            let line = line?;
            let fields: Vec<&str> = line.split(' ').collect();
            match fields[..] {
                [""] => in_header = false,
                ["FarUidValidity", n] if in_header => state.far_uid_validity = n.parse()?,
                ["NearUidValidity", n] if in_header => state.near_uid_validity = n.parse()?,
                [_, _] if in_header => {}
                [far, near, ref flags @ ..] if !in_header => {
                    let (far, near) = (far.parse()?, near.parse()?);
                    let is_placeholder = flags.first().is_some_and(|f| f.starts_with('>'));
                    // A UID of 0 means that there is no message on that side.
                    if far != 0 && near != 0 && !is_placeholder {
                        state.uids.push((near, far));
                    }
                }
                _ => bail!("unexpected line: {line:?}"),
            }
        }
        state.uids.sort_unstable();
        Ok(state)
    }

    /// Returns the server's UID for a local message, if it came from the server's folder with
    /// this UIDVALIDITY.
    pub fn server_uid(&self, uid_validity: u32, local_uid: u32) -> Option<u32> {
        if uid_validity != self.far_uid_validity {
            return None;
        }
        let index = self.uids.binary_search_by_key(&local_uid, |&(near, _)| near).ok()?;
        Some(self.uids[index].1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let text = "FarUidValidity 100\nNearUidValidity 200\nMaxPulledUid 9\nMaxPushedUid 9\n\n\
                    5 3 S\n6 1 \n7 2 >S\n8 0 \n0 4 F\n9 5\n";
        let state = SyncState::parse(text.as_bytes()).unwrap();
        assert_eq!(state.near_uid_validity, 200);
        assert_eq!(state.uids, [(1, 6), (3, 5), (5, 9)]);
        assert_eq!(state.server_uid(100, 3), Some(5));
        assert_eq!(state.server_uid(100, 2), None);
        assert_eq!(state.server_uid(101, 3), None);
        assert!(SyncState::parse("garbage\n".as_bytes()).is_err());
    }
}
