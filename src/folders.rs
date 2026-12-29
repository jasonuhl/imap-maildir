//! Mapping IMAP folder names to local paths.

use crate::imap::Folder;
use anyhow::{Result, ensure};
use std::path::PathBuf;

/// Returns the path of a folder's Maildir, relative to the root: `Lists/rust` for the IMAP folder
/// `Lists/rust` (or `Lists.rust`, if the server's delimiter is a dot).
pub fn local_path(folder: &Folder) -> Result<PathBuf> {
    // If it isn't valid UTF-7, then the server is sloppy, and the name is best used as it is.
    let name = decode_utf7(&folder.name).unwrap_or(folder.name.clone());
    let parts: Vec<&str> = match &folder.delimiter {
        Some(delimiter) if !delimiter.is_empty() => name.split(delimiter.as_str()).collect(),
        _ => vec![&name],
    };
    for part in &parts {
        // Don't let a malicious server escape from the root, or interfere with other folders.
        ensure!(
            !["", ".", "..", "tmp", "new", "cur"].contains(part) && !part.contains(['/', '\0']),
            "this folder name can't be used locally"
        );
    }
    Ok(parts.iter().collect())
}

/// Decodes IMAP's modified UTF-7 (RFC 3501, section 5.1.3), in which `&` starts a run of
/// base64-encoded UTF-16, `-` ends it, and `&-` stands for a plain `&`.
fn decode_utf7(name: &str) -> Option<String> {
    const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,";
    let mut decoded = String::new();
    let mut rest = name;
    while let Some((plain, after)) = rest.split_once('&') {
        let (encoded, after) = after.split_once('-')?;
        decoded.push_str(plain);
        if encoded.is_empty() {
            decoded.push('&');
        }
        let mut utf16 = Vec::new();
        let (mut bits, mut bit_count) = (0u32, 0);
        for byte in encoded.bytes() {
            bits = bits << 6 | BASE64.iter().position(|b| *b == byte)? as u32;
            bit_count += 6;
            if bit_count >= 16 {
                bit_count -= 16;
                utf16.push((bits >> bit_count) as u16);
            }
        }
        decoded.push_str(&String::from_utf16(&utf16).ok()?);
        rest = after;
    }
    Some(decoded + rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str, delimiter: Option<&str>) -> Option<String> {
        let folder = Folder { name: name.into(), delimiter: delimiter.map(String::from) };
        Some(local_path(&folder).ok()?.to_str()?.to_string())
    }

    #[test]
    fn paths() {
        assert_eq!(path("INBOX.a b", Some(".")).unwrap(), "INBOX/a b");
        assert_eq!(path("a.b", None).unwrap(), "a.b");
        for bad in ["../x", "/etc", "a//b", "a/cur", "", "a/.", "x/&AC8-"] {
            assert_eq!(path(bad, Some("/")), None, "{bad}");
        }
        assert_eq!(path("a/b", Some(".")), None);
    }

    #[test]
    fn utf7() {
        assert_eq!(decode_utf7("Entw&APw-rfe &- x").unwrap(), "Entwürfe & x");
        assert_eq!(decode_utf7("&U,BTFw-/&ZeVnLIqe-").unwrap(), "台北/日本語");
        assert_eq!(decode_utf7("&2D3eAA-").unwrap(), "😀");
        assert_eq!(decode_utf7("AT&T"), None);
    }
}
