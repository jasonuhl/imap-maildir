//! A minimal, read-only IMAP4rev1 client (RFC 3501) over TLS.
//!
//! Only the handful of commands we need are implemented: LOGIN, LIST, EXAMINE, UID SEARCH, FETCH,
//! UID FETCH and IDLE (RFC 2177). EXAMINE and BODY.PEEK guarantee that we never modify anything on the server.
//!
//! Message bodies are streamed to the caller, never held in memory.

use crate::printable;
use anyhow::{Context, Result, bail, ensure};
use rustls::crypto::aws_lc_rs;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PORT: u16 = 993;
const TIMEOUT: Duration = Duration::from_secs(300);

/// Upper bound on one server response, excluding message bodies. The only response that gets
/// large is SEARCH, at up to 11 bytes per message, so this allows for at least 6M messages per
/// folder. Beyond that we fail cleanly instead of exhausting memory.
const MAX_RESPONSE: usize = 64 << 20;

pub type TlsStream = StreamOwned<ClientConnection, TcpStream>;

pub struct Client<S: Read + Write> {
    stream: BufReader<S>,
    commands_sent: u32,
}

pub struct Folder {
    /// The name exactly as the server sent it (usually in modified UTF-7).
    pub name: String,
    /// The hierarchy delimiter, if the server has one.
    pub delimiter: Option<String>,
}

pub struct FolderStatus {
    pub uid_validity: u32,
    pub message_count: usize,
    /// All existing messages have lower UIDs than this. Servers may leave it out.
    pub uid_next: Option<u32>,
}

/// Connects and logs in. The server's certificate is verified against the system's trusted CAs.
pub fn connect(host: &str, user: &str, password: &str) -> Result<Client<TlsStream>> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    ensure!(!roots.is_empty(), "no trusted CA certificates found on this system");
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tls = ClientConnection::new(Arc::new(config), host.to_owned().try_into()?)?;

    let tcp = TcpStream::connect((host, PORT)).with_context(|| format!("connecting to {host}"))?;
    tcp.set_read_timeout(Some(TIMEOUT))?;
    tcp.set_write_timeout(Some(TIMEOUT))?;

    let mut client = Client::new(StreamOwned::new(tls, tcp));
    client.login(user, password)?;
    Ok(client)
}

impl<S: Read + Write> Client<S> {
    fn new(stream: S) -> Self {
        Client { stream: BufReader::with_capacity(64 << 10, stream), commands_sent: 0 }
    }

    fn login(&mut self, user: &str, password: &str) -> Result<()> {
        let (greeting, _) = self.read_response(&mut reject_body)?;
        ensure!(greeting.starts_with(b"* OK"), "unexpected greeting: {}", lossy(&greeting));
        self.simple_command(&format!("LOGIN {} {}", quote(user)?, quote(password)?), |_| Ok(()))
            .context("logging in")
    }

    /// Lists the selectable folders matching an IMAP pattern, in which `*` matches anything.
    pub fn list(&mut self, pattern: &str) -> Result<Vec<Folder>> {
        let mut folders = Vec::new();
        self.simple_command(&format!("LIST \"\" {}", quote(pattern)?), |mut tokens| {
            // * LIST (\HasNoChildren) "/" "Some folder"
            if !tokens.next().is_some_and(|t| t.is("LIST")) {
                return Ok(());
            }
            let attributes = tokens.value();
            let delimiter = match tokens.next() {
                Some(Token::String(d)) => Some(String::from_utf8(d)?),
                _ => None, // NIL
            };
            let name = match tokens.next() {
                Some(Token::String(name)) => name,
                Some(Token::Atom(name)) => name.to_vec(),
                _ => bail!("malformed LIST response"),
            };
            if !attributes.iter().any(|a| a.is("\\Noselect") || a.is("\\NonExistent")) {
                folders.push(Folder { name: String::from_utf8(name)?, delimiter });
            }
            Ok(())
        })?;
        Ok(folders)
    }

    /// Opens a folder read-only.
    pub fn examine(&mut self, folder: &str) -> Result<FolderStatus> {
        let mut uid_validity = None;
        let mut message_count = None;
        let mut uid_next = None;
        self.simple_command(&format!("EXAMINE {}", quote(folder)?), |mut tokens| {
            let (first, second, third) = (tokens.next(), tokens.next(), tokens.next());
            if second.as_ref().is_some_and(|t| t.is("EXISTS")) {
                message_count = first.and_then(|t| t.number()); // * 172 EXISTS
            } else if second.as_ref().is_some_and(|t| t.is("[UIDVALIDITY")) {
                uid_validity = third.and_then(|t| t.number()); // * OK [UIDVALIDITY 38505] Ok
            } else if second.is_some_and(|t| t.is("[UIDNEXT")) {
                uid_next = third.and_then(|t| t.number()); // * OK [UIDNEXT 4392] Ok
            }
            Ok(())
        })?;
        Ok(FolderStatus {
            uid_validity: uid_validity.context("server did not send a valid UIDVALIDITY")?,
            message_count: message_count.context("server did not send a message count")? as usize,
            uid_next,
        })
    }

    /// Returns the UIDs of all messages in the open folder.
    pub fn all_uids(&mut self) -> Result<Vec<u32>> {
        let mut uids = Vec::new();
        self.simple_command("UID SEARCH ALL", |mut tokens| {
            // * SEARCH 2 84 882
            if tokens.next().is_some_and(|t| t.is("SEARCH")) {
                for token in tokens {
                    uids.push(token.number().context("malformed SEARCH response")?);
                }
            }
            Ok(())
        })?;
        Ok(uids)
    }

    /// Returns the UIDs above `after` in the open folder, which has `message_count` messages.
    ///
    /// Returns None if the list may be incomplete. We can tell from the messages' positions in the
    /// folder: they must run without gaps from the first new message to the end, and the message
    /// just before them must be an old one. (This can also fail for a harmless reason, namely if
    /// messages are being deleted at the same time.)
    pub fn new_uids(&mut self, after: u32, message_count: usize) -> Result<Option<Vec<u32>>> {
        if message_count == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut new = self.positions(&format!("UID FETCH {}:* (UID)", after.saturating_add(1)))?;
        // If there are no new messages, `*` is an old one, and the server sends that.
        new.retain(|&(_, uid)| uid > after);
        new.sort_unstable();
        new.dedup();

        let first = new.first().map_or(message_count as u32 + 1, |&(position, _)| position);
        let last = new.last().map_or(message_count as u32, |&(position, _)| position);
        let mut complete = last as usize >= message_count
            && new.windows(2).all(|w| w[0].0 + 1 == w[1].0 && w[0].1 < w[1].1);
        if complete && first > 1 {
            let before = first - 1;
            complete = self
                .positions(&format!("FETCH {before} (UID)"))?
                .iter()
                .any(|&(position, uid)| position == before && uid <= after);
        }
        Ok(complete.then(|| new.into_iter().map(|(_, uid)| uid).collect()))
    }

    /// Runs a FETCH command for UIDs, and returns pairs of position in the folder and UID.
    fn positions(&mut self, command: &str) -> Result<Vec<(u32, u32)>> {
        let mut positions = Vec::new();
        self.simple_command(command, |mut tokens| {
            // * 23 FETCH (UID 4827)
            let position = tokens.next().and_then(|t| t.number());
            if !tokens.next().is_some_and(|t| t.is("FETCH")) {
                return Ok(());
            }
            ensure!(tokens.next() == Some(Token::Open), "malformed FETCH response");
            while let Some(Token::Atom(name)) = tokens.next() {
                let value = tokens.value();
                if name.eq_ignore_ascii_case(b"UID") {
                    let uid = value.first().and_then(Token::number);
                    positions.push(position.zip(uid).context("malformed FETCH response")?);
                }
            }
            Ok(())
        })?;
        Ok(positions)
    }

    /// Fetches a batch of messages from the open folder in one round trip.
    ///
    /// For each message, `save` is called with its contents, and then `deliver` with the value
    /// `save` returned plus the message's UID and flags. (Two steps, because the server may send
    /// the UID after the contents.)
    ///
    /// The server may omit messages, e.g. if they were just deleted. If it reports a problem, we
    /// only print a warning. We also ignore a body that is NIL. So the caller must check for itself
    /// which messages have arrived.
    pub fn fetch<T>(
        &mut self,
        uids: &[u32],
        save: impl FnMut(&mut dyn Read) -> Result<T>,
        mut deliver: impl FnMut(T, u32, &[String]) -> Result<()>,
    ) -> Result<()> {
        let set = uids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        let command = format!("UID FETCH {set} (UID FLAGS BODY.PEEK[])");
        let save = RefCell::new(save); // Because both closures below need it.
        let mut save_literal = |body: &mut dyn Read| save.borrow_mut()(body);
        let status = self.command(&command, &mut save_literal, |mut tokens, saved| {
            // * 23 FETCH (UID 4827 FLAGS (\Seen) BODY[] "")
            tokens.next();
            if !tokens.next().is_some_and(|t| t.is("FETCH")) {
                return Ok(());
            }
            ensure!(tokens.next() == Some(Token::Open), "malformed FETCH response");
            let mut uid = None;
            let mut flags = Vec::new();
            let mut quoted = None;
            let end = loop {
                let name = match tokens.next() {
                    Some(Token::Atom(name)) => name,
                    end => break end,
                };
                let value = tokens.value();
                match name.to_ascii_uppercase().as_slice() {
                    b"UID" => uid = value.first().and_then(Token::number),
                    b"FLAGS" => flags = value.iter().map(Token::text).collect(),
                    b"BODY[]" => quoted = value.into_iter().next(),
                    _ => {}
                }
            };
            let message = match (saved, quoted) {
                (Some(message), _) => Some(message),
                // Servers may also send a short body as a quoted string, e.g. if it is empty.
                (None, Some(Token::String(body))) => {
                    // Otherwise, the closing quote may be missing, and the message incomplete.
                    ensure!(end == Some(Token::Close), "malformed FETCH response");
                    Some(save.borrow_mut()(&mut body.as_slice())?)
                }
                _ => None,
            };
            if let Some(message) = message {
                deliver(message, uid.context("FETCH response without a UID")?, &flags)?;
            }
            Ok(())
        })?;
        if !is_ok(&status) {
            eprintln!("warning: server could not fetch some messages: {}", printable(status));
        }
        Ok(())
    }

    /// Waits until there may be new messages in the open folder, and returns true, or false if there
    /// were none for a while. Then just call this again: messages that arrive in between are not
    /// missed, as long as no other command is used.
    ///
    /// Returning regularly shows that the connection still works, and keeps the server from closing
    /// it for inactivity, which it may do after 30 minutes.
    pub fn idle(&mut self) -> Result<bool> {
        let start = Instant::now();
        let tag = self.send("IDLE")?;
        let mut idling = false;
        let mut done = false;
        let mut new_messages = false;
        loop {
            if idling
                && !done
                && (new_messages || start.elapsed() >= TIMEOUT || !self.wait_for_data()?)
            {
                self.write("DONE\r\n")?;
                done = true;
            }
            let (response, _) = self.read_response(&mut reject_body)?;
            if response.starts_with(b"+") {
                idling = true;
            } else if let Some(status) = response.strip_prefix(tag.as_bytes()) {
                ensure!(is_ok(&lossy(status)), "IDLE failed, server said: {}", lossy(status));
                ensure!(done, "server ended IDLE by itself");
                return Ok(new_messages);
            } else {
                // * 173 EXISTS
                new_messages |= untagged(&response)?.nth(1).is_some_and(|t| t.is("EXISTS"));
            }
        }
    }

    /// Waits until there is something to read. Returns false if there is nothing within TIMEOUT.
    /// Unlike a timeout in `read_response`, that can't lose the first part of a response.
    fn wait_for_data(&mut self) -> Result<bool> {
        match self.stream.fill_buf() {
            Ok(_) => Ok(true),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Runs a command that must succeed and does not return message bodies.
    fn simple_command(
        &mut self,
        command: &str,
        mut on_response: impl FnMut(Lexer) -> Result<()>,
    ) -> Result<()> {
        let status = self.command(command, &mut reject_body, |tokens, _| on_response(tokens))?;
        ensure!(is_ok(&status), "server said: {status}");
        Ok(())
    }

    /// Sends a command, passes each untagged response (without the leading `*`) to `on_response`,
    /// and returns the final status, such as "OK done" or "NO such folder".
    fn command<T>(
        &mut self,
        command: &str,
        save_body: &mut impl FnMut(&mut dyn Read) -> Result<T>,
        mut on_response: impl FnMut(Lexer, Option<T>) -> Result<()>,
    ) -> Result<String> {
        let tag = self.send(command)?;
        loop {
            let (response, saved) = self.read_response(save_body)?;
            if let Some(status) = response.strip_prefix(tag.as_bytes()) {
                return Ok(lossy(status));
            }
            on_response(untagged(&response)?, saved)?;
        }
    }

    /// Sends a command, and returns the tag that its final status will start with.
    fn send(&mut self, command: &str) -> Result<String> {
        self.commands_sent += 1;
        let tag = format!("a{} ", self.commands_sent);
        self.write(&format!("{tag}{command}\r\n"))?;
        Ok(tag)
    }

    fn write(&mut self, data: &str) -> Result<()> {
        let stream = self.stream.get_mut();
        stream.write_all(data.as_bytes())?;
        Ok(stream.flush()?)
    }

    /// Reads one complete response, without its final line break.
    ///
    /// Strings may be sent as "literals": `{5}`, a line break, 5 raw bytes, and then the response
    /// carries on. A literal message body is passed to `save_body`, whose result is returned, and
    /// is replaced by `""` in the response. All other literals are left in place for the Lexer.
    fn read_response<T>(
        &mut self,
        save_body: &mut impl FnMut(&mut dyn Read) -> Result<T>,
    ) -> Result<(Vec<u8>, Option<T>)> {
        let mut response = Vec::new();
        let mut saved = None;
        loop {
            let line_start = response.len();
            let limit = MAX_RESPONSE.saturating_sub(line_start);
            self.stream.by_ref().take(limit as u64).read_until(b'\n', &mut response)?;
            ensure!(response.ends_with(b"\n"), "connection closed, or response too long");
            response.pop();
            response.pop_if(|byte| *byte == b'\r');

            // Look only at this line, as the contents of an earlier literal could look like a marker.
            let Some((start, length)) = trailing_literal(&response[line_start..]) else {
                return Ok((response, saved));
            };
            let start = line_start + start;
            let mut literal = self.stream.by_ref().take(length);
            if response[..start].to_ascii_uppercase().ends_with(b"BODY[] ") {
                saved = Some(save_body(&mut literal)?);
                response.truncate(start);
                response.extend(b"\"\"");
            } else {
                ensure!(length < MAX_RESPONSE as u64, "response too long");
                response.extend(b"\r\n");
                literal.read_to_end(&mut response)?;
            }
            ensure!(literal.limit() == 0, "connection closed in the middle of a response");
        }
    }
}

fn reject_body(_: &mut dyn Read) -> Result<()> {
    bail!("server sent a message we did not ask for")
}

/// Returns the tokens of an untagged response, without the leading `*`.
fn untagged(response: &[u8]) -> Result<Lexer<'_>> {
    let Some(untagged) = response.strip_prefix(b"* ") else {
        bail!("unexpected response: {}", lossy(response));
    };
    ensure!(!untagged.starts_with(b"BYE"), "server hung up: {}", lossy(untagged));
    Ok(Lexer(untagged))
}

fn is_ok(status: &str) -> bool {
    status.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("OK"))
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Formats an IMAP quoted string.
fn quote(s: &str) -> Result<String> {
    ensure!(!s.contains(['\r', '\n', '\0']), "line breaks and NULs are not allowed in {s:?}");
    Ok(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// If the line ends with a literal marker such as `{42}`, returns its position and the number.
fn trailing_literal(line: &[u8]) -> Option<(usize, u64)> {
    let start = line.iter().rposition(|byte| *byte == b'{')?;
    let number = line[start + 1..].strip_suffix(b"}")?;
    Some((start, std::str::from_utf8(number).ok()?.parse().ok()?))
}

#[derive(Debug, PartialEq)]
enum Token<'a> {
    Open,
    Close,
    Atom(&'a [u8]),
    String(Vec<u8>),
}

impl Token<'_> {
    fn is(&self, atom: &str) -> bool {
        matches!(self, Token::Atom(a) if a.eq_ignore_ascii_case(atom.as_bytes()))
    }

    fn text(&self) -> String {
        match self {
            Token::Atom(a) => lossy(a),
            Token::String(s) => lossy(s),
            Token::Open | Token::Close => String::new(),
        }
    }

    /// Parses a number, which may be followed by the `]` that ends a response code.
    fn number(&self) -> Option<u32> {
        let Token::Atom(atom) = self else { return None };
        std::str::from_utf8(atom.strip_suffix(b"]").unwrap_or(atom)).ok()?.parse().ok()
    }
}

/// Splits a response into tokens. Holds the part that has not been read yet.
struct Lexer<'a>(&'a [u8]);

impl<'a> Lexer<'a> {
    /// Returns the tokens of the next value: either a single token, or the contents of a
    /// parenthesized list.
    fn value(&mut self) -> Vec<Token<'a>> {
        let mut tokens = Vec::new();
        let mut depth = 0;
        for token in self.by_ref() {
            match token {
                Token::Open => depth += 1,
                Token::Close => depth -= 1,
                other => tokens.push(other),
            }
            if depth <= 0 {
                break;
            }
        }
        tokens
    }

    /// Splits off and returns the first `n` bytes.
    fn advance(&mut self, n: usize) -> &'a [u8] {
        let (head, tail) = self.0.split_at(n.min(self.0.len()));
        self.0 = tail;
        head
    }

    fn quoted_string(&mut self) -> Vec<u8> {
        let mut string = Vec::new();
        self.advance(1);
        loop {
            match self.advance(1) {
                b"" | b"\"" => return string,
                b"\\" => string.extend(self.advance(1)),
                byte => string.extend(byte),
            }
        }
    }
}

impl<'a> Iterator for Lexer<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        self.0 = self.0.trim_ascii_start();
        Some(match self.0.first()? {
            b'(' => {
                self.advance(1);
                Token::Open
            }
            b')' => {
                self.advance(1);
                Token::Close
            }
            b'"' => Token::String(self.quoted_string()),
            _ => {
                let is_end = |byte: &u8| b" ()\r".contains(byte);
                let atom = self.advance(self.0.iter().position(is_end).unwrap_or(self.0.len()));
                match trailing_literal(atom) {
                    Some((0, length)) if self.0.starts_with(b"\r\n") => {
                        self.advance(2);
                        Token::String(self.advance(length as usize).to_vec())
                    }
                    _ => Token::Atom(atom),
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A fake connection, which plays back a script and records what we send. A NUL in the script
    /// is a timeout.
    struct Script {
        script: Cursor<&'static [u8]>,
        sent: Vec<u8>,
    }

    impl Read for Script {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let rest = &self.script.get_ref()[self.script.position() as usize..];
            match rest.iter().position(|byte| *byte == 0) {
                Some(0) => {
                    self.script.read_exact(&mut [0])?;
                    Err(ErrorKind::WouldBlock.into())
                }
                Some(length) => self.script.by_ref().take(length as u64).read(buf),
                None => self.script.read(buf),
            }
        }
    }

    impl Write for Script {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.sent.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn client(script: &'static str) -> Client<Script> {
        Client::new(Script { script: Cursor::new(script.as_bytes()), sent: Vec::new() })
    }

    type Fetched = Vec<(String, u32, Vec<String>)>;

    fn fetch(script: &'static str) -> (Result<()>, Fetched) {
        let mut fetched = Vec::new();
        let save = |body: &mut dyn Read| {
            let mut text = String::new();
            body.read_to_string(&mut text)?;
            Ok(text)
        };
        let result = client(script).fetch(&[1], save, |text, uid, flags| {
            fetched.push((text, uid, flags.to_vec()));
            Ok(())
        });
        (result, fetched)
    }

    #[test]
    fn list() {
        let folders = client(
            "* LIST (\\HasNoChildren) \"/\" INBOX\r\n\
             * LIST (\\Noselect) \"/\" \"parent\"\r\n\
             * LIST () \"/\" \"a \\\"b\\\" \\\\ (c)\"\r\n\
             * LIST () NIL {6}\r\nx \"{1}\r\n\
             a1 OK done\r\n",
        )
        .list("*")
        .unwrap();
        let names: Vec<_> = folders.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["INBOX", "a \"b\" \\ (c)", "x \"{1}"]);
        assert_eq!(folders[0].delimiter.as_deref(), Some("/"));
        assert_eq!(folders[2].delimiter, None);
    }

    #[test]
    fn examine_and_search() {
        let mut client = client(
            "* 3 EXISTS\r\n* OK [UNSEEN 1] it's \"odd\r\n* OK [UIDVALIDITY 4294967295] ok\r\n\
             a1 OK [READ-ONLY] done\r\n* SEARCH 1 2\r\n* SEARCH 4294967295\r\n* SEARCH\r\n\
             a2 OK done\r\na3 NO such luck\r\n",
        );
        let status = client.examine("x").unwrap();
        assert_eq!((status.uid_validity, status.message_count), (u32::MAX, 3));
        assert_eq!(status.uid_next, None);
        assert_eq!(client.all_uids().unwrap(), [1, 2, u32::MAX]);
        assert!(client.all_uids().is_err());
    }

    #[test]
    fn uid_next() {
        let script = "* 0 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n* OK [UIDNEXT 42] ok\r\n\
                      a1 OK done\r\n";
        assert_eq!(client(script).examine("x").unwrap().uid_next, Some(42));
    }

    #[test]
    fn new_uids() {
        // In all cases, we have verified up to UID 20, and the server announced 4 messages.
        let new_uids = |script| client(script).new_uids(20, 4).unwrap();
        let ok = |uids: &[u32]| Some(uids.to_vec());

        // Two new messages, and unrelated responses in between.
        let script = "* 3 FETCH (UID 21)\r\n* 1 FETCH (FLAGS (\\Seen))\r\n\
                      * 4 FETCH (FLAGS () UID 25)\r\n* 4 EXISTS\r\na1 OK done\r\n\
                      * 2 FETCH (UID 20)\r\na2 OK done\r\n";
        assert_eq!(new_uids(script), ok(&[21, 25]));
        // A fifth message arrived in the meantime.
        let script = "* 4 FETCH (UID 21)\r\n* 5 FETCH (UID 22)\r\na1 OK done\r\n\
                      * 3 FETCH (UID 9)\r\na2 OK done\r\n";
        assert_eq!(new_uids(script), ok(&[21, 22]));
        // Nothing new: `21:*` matches the last message.
        let script = "* 4 FETCH (UID 20)\r\na1 OK done\r\n* 4 FETCH (UID 20)\r\na2 OK done\r\n";
        assert_eq!(new_uids(script), ok(&[]));
        // All messages are new, so there is no older one to check.
        let script = "* 1 FETCH (UID 21)\r\n* 2 FETCH (UID 22)\r\n* 3 FETCH (UID 23)\r\n\
                      * 4 FETCH (UID 24)\r\na1 OK done\r\n";
        assert_eq!(new_uids(script), ok(&[21, 22, 23, 24]));
        // An empty folder needs no commands.
        assert_eq!(client("").new_uids(20, 0).unwrap(), ok(&[]));

        // Incomplete at the end, in the middle, at the start, and entirely.
        let script = "* 3 FETCH (UID 21)\r\na1 OK done\r\n";
        assert_eq!(new_uids(script), None);
        let script = "* 2 FETCH (UID 21)\r\n* 4 FETCH (UID 25)\r\na1 OK done\r\n";
        assert_eq!(new_uids(script), None);
        let script = "* 4 FETCH (UID 25)\r\na1 OK done\r\n* 3 FETCH (UID 21)\r\na2 OK done\r\n";
        assert_eq!(new_uids(script), None);
        let script = "a1 OK done\r\n* 4 FETCH (UID 25)\r\na2 OK done\r\n";
        assert_eq!(new_uids(script), None);
    }

    #[test]
    fn idle() {
        let idle = |script| {
            let mut client = client(script);
            let result = client.idle();
            (result.ok(), String::from_utf8(client.stream.get_ref().sent.clone()).unwrap())
        };
        let done = "a1 IDLE\r\nDONE\r\n".to_string();
        let not_done = "a1 IDLE\r\n".to_string();

        let script = "+ idling\r\n* OK Still here\r\n* 4 EXISTS\r\na1 OK done\r\n";
        assert_eq!(idle(script), (Some(true), done.clone()));
        // Nothing until the timeout.
        let script = "+ idling\r\n* 2 EXPUNGE\r\n\0a1 OK done\r\n";
        assert_eq!(idle(script), (Some(false), done.clone()));
        // New messages just before and just after we were idling.
        let script = "* 4 EXISTS\r\n+ idling\r\na1 OK done\r\n";
        assert_eq!(idle(script), (Some(true), done.clone()));
        let script = "+ idling\r\n\0* 4 EXISTS\r\na1 OK done\r\n";
        assert_eq!(idle(script), (Some(true), done.clone()));

        assert_eq!(idle("a1 BAD what?\r\n"), (None, not_done.clone()));
        assert_eq!(idle("+ idling\r\na1 OK done\r\n"), (None, not_done.clone()));
        assert_eq!(idle("+ idling\r\n* BYE\r\n"), (None, not_done.clone()));
        assert_eq!(idle("+ idling\r\n"), (None, not_done));
        // The connection is dead: no reply to DONE either.
        assert_eq!(idle("+ idling\r\n\0\0"), (None, done));
    }

    #[test]
    fn fetch_in_any_item_order() {
        let (result, fetched) = fetch(
            "* 1 FETCH (UID 7 FLAGS (\\Seen $x) BODY[] {8}\r\na)\r\n* b\n)\r\n\
             * 2 FETCH (BODY[] {0}\r\n MODSEQ (5) FLAGS () UID 8)\r\n\
             * 3 FETCH (FLAGS (\\Seen))\r\n* 9 EXISTS\r\na1 OK done\r\n",
        );
        result.unwrap();
        assert_eq!(
            fetched,
            [
                ("a)\r\n* b\n".into(), 7, vec!["\\Seen".into(), "$x".into()]),
                (String::new(), 8, vec![])
            ]
        );
    }

    #[test]
    fn fetch_quoted_body() {
        let (result, fetched) = fetch(
            "* 1 FETCH (UID 7 FLAGS (\\Seen) BODY[] \"\")\r\n\
             * 2 FETCH (BODY[] \"a \\\"b\\\" (c)\" UID 8)\r\n\
             * 3 FETCH (UID 9 BODY[] NIL)\r\na1 OK done\r\n",
        );
        result.unwrap();
        assert_eq!(
            fetched,
            [(String::new(), 7, vec!["\\Seen".into()]), ("a \"b\" (c)".into(), 8, vec![])]
        );

        // A line break is not allowed in a quoted string, so this message is incomplete.
        let (result, fetched) = fetch("* 1 FETCH (UID 7 BODY[] \"a\r\nb\")\r\na1 OK done\r\n");
        assert!(result.is_err());
        assert!(fetched.is_empty());
    }

    #[test]
    fn truncated_message_is_an_error_and_not_delivered() {
        let (result, fetched) = fetch("* 1 FETCH (UID 7 BODY[] {100}\r\nabc");
        assert!(result.is_err());
        assert!(fetched.is_empty());
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("a\"b\\c").unwrap(), "\"a\\\"b\\\\c\"");
        assert!(quote("a\r\nb").is_err());
    }
}
