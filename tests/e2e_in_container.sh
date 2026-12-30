#!/bin/bash
# Runs one part of the end-to-end test, inside a container started by e2e.sh.
set -euo pipefail

step() { echo "--- $*"; }
fail() { echo "FAILED: $*"; exit 1; }
count() { find "$1" -path "$1*/$2/*" -type f | wc -l; }
expect_error() { # expect_error <message> <command...>
    local message=$1; shift
    if "$@" >/tmp/out 2>&1; then fail "should not have succeeded: $*"; fi
    grep -q "$message" /tmp/out || { cat /tmp/out; fail "expected error: $message"; }
}

# --- Server setup ---
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost \
    -addext "subjectAltName=DNS:localhost" -addext "basicConstraints=critical,CA:FALSE" \
    -keyout /etc/key.pem -out /etc/cert.pem 2>/dev/null
useradd -m vmail
cat >/etc/dovecot/dovecot.conf <<EOF
dovecot_config_version = 2.4.0
dovecot_storage_version = 2.4.0
protocols = imap
log_path = /tmp/dovecot.log
ssl = required
ssl_server_cert_file = /etc/cert.pem
ssl_server_key_file = /etc/key.pem
mail_driver = mdbox
mail_path = /home/vmail/mail
mail_uid = vmail
mail_gid = vmail
passdb passwd-file {
  passwd_file_path = /etc/dovecot/users
}
userdb static {
  fields {
    home = /home/vmail
  }
}
namespace inbox {
  inbox = yes
  separator = /
}
EOF
echo 'secret "\ word' >/tmp/password
printf '%s:{PLAIN}secret "\\ word\n' me other >/etc/dovecot/users
dovecot

cat >/tmp/fill.py <<'EOF'
# Usage: fill.py <folder> <count>: append messages with varying flags, using MULTIAPPEND.
import imaplib, ssl, sys
folder, count = sys.argv[1], int(sys.argv[2])
c = imaplib.IMAP4_SSL("localhost", ssl_context=ssl.create_default_context(cafile="/etc/cert.pem"))
c.login("me", open("/tmp/password").read().rstrip("\n"))
c.create(f'"{folder}"')
FLAGS = ["", "\\Seen", "\\Seen \\Answered \\Flagged", "\\Deleted"]
for start in range(0, count, 1000):
    c.send(f'x{start} APPEND "{folder}"'.encode())
    for i in range(start, min(start + 1000, count)):
        body = f"Subject: {folder} {i}\r\n\r\n) a1 OK {{5}}\r\n".encode() + b"\xff\x00"[:1] * (i % 200) + b"\r\n"
        c.send(f" ({FLAGS[i % 4]}) {{{len(body)}+}}\r\n".encode() + body)
    c.send(b"\r\n")
    while not (line := c.readline()).startswith(b"x"): pass
    assert b" OK" in line, line
c.logout()
EOF
fill() { python3 /tmp/fill.py "$@"; }
sync_to() { # sync_to <root> <options...>; the output also goes to /tmp/log
    local root=$1; shift
    SSL_CERT_FILE=/etc/cert.pem imap-maildir --host localhost --user "${ACCOUNT:-me}" \
        --password-file "${PASSWORD_FILE:-/tmp/password}" "$@" "$root" 2>&1 | tee /tmp/log
}
expect_downloads() { # expect_downloads <text>, or without argument: expect none
    if [ $# = 0 ]; then ! grep downloading /tmp/log || fail "unexpected download"
    else grep -q "$1" /tmp/log || fail "expected: $1"; fi
}

for _ in {1..50}; do (: </dev/tcp/localhost/993) 2>/dev/null && break; sleep 0.1; done
fill INBOX "$COUNT"
fill Lists/rust 5
fill 'Entw&APw-rfe' 3
fill Empty 0

test_basics() {
step "Full download"
mkdir /tmp/a
sync_to /tmp/a
[ "$(count /tmp/a/INBOX new)" = $((COUNT / 2)) ] || fail "wrong number in new/"
[ "$(count /tmp/a/INBOX cur)" = $((COUNT / 2)) ] || fail "wrong number in cur/"
[ "$(count /tmp/a tmp)" = 0 ] || fail "files left in tmp/"
[ "$(count /tmp/a/Lists/rust '[cn][ue][rw]')" = 5 ] || fail "wrong number in Lists/rust"
[ "$(count /tmp/a/Entwürfe '[cn][ue][rw]')" = 3 ] || fail "wrong number in Entwürfe"
[ -d /tmp/a/Empty/cur ] || fail "empty folder not created"
[ -n "$(find /tmp/a/INBOX/cur -name '*:2,FRS')" ] || fail "flags not stored"

step "Contents are identical to what the server has"
python3 - <<'EOF'
import glob, os, re
for path in glob.glob("/tmp/a/INBOX/???/*"):
    uid = int(re.search(",UID=([0-9]+)", path)[1]); i = uid - 1
    want = f"Subject: INBOX {i}\n\n) a1 OK {{5}}\n".encode() + b"\xff" * (i % 200) + b"\n"
    assert open(path, "rb").read() == want, path
    assert os.stat(path).st_mode & 0o777 == 0o600
EOF

step "--no-fsync downloads the same"
contents() { (cd "$1" && find . -path '*/[cn][ue][rw]/*' -type f -exec md5sum {} + | cut -d' ' -f1 | sort); }
mkdir /tmp/n
sync_to /tmp/n --no-fsync
cmp <(contents /tmp/a) <(contents /tmp/n) || fail "contents differ"
cmp /tmp/a/INBOX/.imap-maildir-verified /tmp/n/INBOX/.imap-maildir-verified || fail "not verified"
sync_to /tmp/n
expect_downloads
sync_to /tmp/n --no-fsync --full
expect_downloads

step "Incremental download: nothing to do, new mail, local loss, local flag change"
find /tmp/a -type f | sort >/tmp/before
sync_to /tmp/a
expect_downloads
find /tmp/a -type f | sort | cmp - /tmp/before
fill INBOX 7
rm "$(find /tmp/a/INBOX/cur -type f -print -quit)"
new=$(find /tmp/a/INBOX/new -type f -print -quit); mv "$new" "/tmp/a/INBOX/cur/$(basename "$new"):2,S"
sync_to /tmp/a
expect_downloads 'INBOX: downloading 7/7'
sync_to /tmp/a
expect_downloads
sync_to /tmp/a --full
expect_downloads 'INBOX: downloading 1/1'

step "New mail that is already gone again"
fill INBOX 1
doveadm expunge -u me mailbox INBOX uid $((COUNT + 8))
sync_to /tmp/a
expect_downloads
! grep inconsistent /tmp/log || fail "should have been consistent"

step "Damaged .imap-maildir-verified: everything is checked"
verified=$(cat /tmp/a/INBOX/.imap-maildir-verified)
[ "${verified#* }" = $((COUNT + 7)) ] || fail "wrong UID: $verified"
rm "$(find /tmp/a/INBOX/cur -type f -print -quit)"
echo garbage >/tmp/a/INBOX/.imap-maildir-verified
sync_to /tmp/a
expect_downloads 'INBOX: downloading 1/1'
[ "$(cat /tmp/a/INBOX/.imap-maildir-verified)" = "$verified" ] || fail "not repaired"

step "Mail deleted from the server stays"
before=$(find /tmp/a -type f | wc -l)
doveadm expunge -u me mailbox INBOX uid 1:100
doveadm mailbox delete -u me Lists/rust
sync_to /tmp/a
[ "$(find /tmp/a -type f | wc -l)" = "$before" ] || fail "file count changed"

step "UIDVALIDITY change: everything is downloaded again, nothing is lost"
doveadm mailbox update -u me --uid-validity 12345 'Entw&APw-rfe' 2>/dev/null ||
    doveadm mailbox update -u me --uid-validity 12345 'Entwürfe'
sync_to /tmp/a
[ "$(count /tmp/a/Entwürfe '[cn][ue][rw]')" = 6 ] || fail "expected both copies"

step "A file moved from a folder with the same UIDVALIDITY doesn't hide a message"
validity() { cut -d' ' -f1 "/tmp/v/$1/.imap-maildir-verified"; }
messages() { count "/tmp/v/$1" '[cn][ue][rw]'; }
mkdir /tmp/v
fill Same1 3
fill Same2 1
for folder in Same1 Same2; do doveadm mailbox update -u me --uid-validity 777 $folder; done
sync_to /tmp/v --folder 'Same*'
[ "$(validity Same1) $(validity Same2)" = "777 777" ] || fail "UIDVALIDITY not set"
mv "$(find /tmp/v/Same1 -name '*,UID=2[,:]*')" /tmp/v/Same2/cur/
fill Same2 1
sync_to /tmp/v --folder 'Same*'
expect_downloads 'Same2: downloading 1/1'
grep -rqx 'Subject: Same2 0' /tmp/v/Same2 || fail "message missing"
[ "$(messages Same2)" = 3 ] || fail "wrong number in Same2"
sync_to /tmp/v --folder 'Same*' --full
expect_downloads 'Same1: downloading 1/1'
! grep Same2: /tmp/log || fail "unexpected download"

step "The same with files from an older version, without the folder's hash"
find /tmp/v -name '*,F=*' | while read -r file; do mv "$file" "$(sed 's/,F=[0-9a-f]*//' <<<"$file")"; done
fill Same2 1
mv "$(find /tmp/v/Same1 -name '*,UID=3*')" /tmp/v/Same2/cur/
sync_to /tmp/v --folder 'Same*'
expect_downloads 'Same2: downloading 1/1'
grep -q 'Same2: ignoring files from an older version' /tmp/log || fail "not reported"

step "Files from an older version are accepted if the UIDVALIDITY is unique"
doveadm mailbox update -u me --uid-validity 778 Same2
sync_to /tmp/v --folder 'Same*'
expect_downloads 'Same2: downloading 3/3'
sync_to /tmp/v --folder Same1 --full
expect_downloads 'Same1: downloading 1/1' # The one that we have moved away.
! grep ignoring /tmp/log || fail "should have been accepted"
mkdir -p /tmp/v/Unknown/cur
sync_to /tmp/v --folder Same1 --full
expect_downloads 'Same1: downloading 2/2' # All but the one that was just downloaded.

step "Folder selection"
mkdir /tmp/b
sync_to /tmp/b --list --folder 'E*' --exclude Empty | tee /tmp/out
[ "$(wc -l </tmp/out)" = 1 ] || fail "wrong selection"
[ -z "$(ls -A /tmp/b)" ] || fail "--list wrote something"
expect_error "no folder matches" sync_to /tmp/b --folder Tpyo

step "Errors"
ACCOUNT=other expect_error "already used for the account" sync_to /tmp/a
expect_error "must already exist" sync_to /tmp/nonexistent
expect_error "certificate" imap-maildir --host localhost --user me --password-file /tmp/password /tmp/b
SSL_CERT_FILE=/etc/cert.pem expect_error "certificate" \
    imap-maildir --host 127.0.0.1 --user me --password-file /tmp/password /tmp/b
echo wrong >/tmp/wrong
PASSWORD_FILE=/tmp/wrong expect_error "logging in" sync_to /tmp/b
flock /tmp/a/.imap-maildir sleep 5 & sleep 0.5
expect_error "locking" sync_to /tmp/a

}

test_resume() {
step "Killed in the middle, then resumed"
mkdir /tmp/c
sync_to /tmp/c --folder INBOX >/dev/null &
while [ "$(count /tmp/c new)" -lt 50 ]; do sleep 0.01; done
pkill -9 -f 'imap-maildir .*/tmp/c' || fail "finished before it could be killed"
wait $! || true
[ "$(count /tmp/c '[cn][ue][rw]')" -lt "$COUNT" ] || fail "killed too late"
[ ! -e /tmp/c/INBOX/.imap-maildir-verified ] || fail "verified too early"
sync_to /tmp/c --folder INBOX
[ "$(count /tmp/c '[cn][ue][rw]')" = "$COUNT" ] || fail "wrong count after resuming"

step "Messages that are moved away immediately are downloaded only once"
mkdir -p /tmp/d/INBOX/{tmp,new,cur} /tmp/moved
python3 - <<'EOF' &
import os
while True:
    for subdir in ["new", "cur"]:
        for name in os.listdir(f"/tmp/d/INBOX/{subdir}"):
            os.rename(f"/tmp/d/INBOX/{subdir}/{name}", f"/tmp/moved/{name}")
EOF
mover=$!
sync_to /tmp/d --folder INBOX
kill $mover; wait $mover || true
[ "$(find /tmp/moved -type f | wc -l)" -gt 0 ] || fail "nothing was moved"
[ "$(find /tmp/moved /tmp/d/INBOX/{new,cur} -type f | wc -l)" = "$COUNT" ] || fail "wrong number of copies"
sync_to /tmp/d --folder INBOX
expect_downloads

}

test_mbsync() {
step "Reuse of mbsync's Maildirs, for both locations of the sync state"
fill Sub/dir 10
n=0
for state in '*' /tmp/state/; do
    n=$((n + 1)); root=/tmp/m$n; mkdir $root
    cat >/tmp/mbsyncrc <<EOF
IMAPStore far
Host localhost
User me
PassCmd "cat /tmp/password"
TLSType IMAPS
CertificateFile /etc/cert.pem

MaildirStore near
Path $root/
Inbox $root/INBOX
SubFolders Verbatim

Channel all
Far :far:
Near :near:
Patterns *
Create Near
Sync Pull
SyncState $state
MaxSize 100k
EOF
    mbsync -q -c /tmp/mbsyncrc -a
    option=(); [ "$state" = '*' ] || option=(--mbsync-state '/tmp/state/%')
    find $root -type f | sort >/tmp/before
    if [ "$state" != '*' ]; then
        expect_error "Use --mbsync-state" sync_to $root
    fi
    sync_to $root "${option[@]}"
    expect_downloads
    find $root -type f ! -name '.imap-maildir*' | sort | cmp - /tmp/before
    fill Sub/dir 2
    rm "$(find $root/Sub/dir/cur $root/Sub/dir/new -type f -print -quit)"
    sync_to $root "${option[@]}"
    expect_downloads 'Sub/dir: downloading 2/2'
    sync_to $root "${option[@]}" --full
    expect_downloads 'Sub/dir: downloading 1/1'
done
}

write_faulty_server() {
cat >/tmp/faulty.py <<'EOF'
# A server with messages 1, 2 and 3 in the folder INBOX, and one in OK. INBOX misbehaves.
import socket, ssl, sys, threading, time
fault = sys.argv[1]
log = open("/tmp/commands", "w")
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/etc/cert.pem", "/etc/key.pem")

messages = [1, 2, 3]
searches = 0

def serve(s):
    global searches
    f = s.makefile("rb")
    s.sendall(b"* OK hello\r\n")
    for line in f:
        tag, command = line.decode().split(" ", 1)
        print(command.strip(), file=log, flush=True)
        reply, status = "", "OK done"
        if command.startswith("IDLE"):
            if fault == "no-idle":
                s.sendall(f"{tag} BAD unknown command\r\n".encode()); continue
            if fault == "race" and len(messages) == 3:
                time.sleep(2) # Until the first download is over.
                messages.append(4); s.sendall(b"* 4 EXISTS\r\n")
            s.sendall(b"+ idling\r\n")
            if f.readline() != b"DONE\r\n": return
        elif command.startswith("LIST"):
            reply = '* LIST () "/" INBOX\r\n'
            if '"INBOX"' not in command: reply += '* LIST () "/" OK\r\n'
        elif command.startswith("EXAMINE"):
            bad, uids = "INBOX" in command, messages[:] if "INBOX" in command else [1]
            reply = f"* {len(uids)} EXISTS\r\n* OK [UIDVALIDITY 9] ok\r\n"
        elif command.startswith("UID SEARCH"):
            listed = uids[:2] if bad and fault == "search" else uids
            searches += 1
            if fault == "search-once" and searches == 1:
                messages.append(4); listed = [1, 3, 4] # As many as announced, but without 2.
            reply = f"* SEARCH {' '.join(map(str, listed))}\r\n"
        elif command.startswith("FETCH"):
            position = int(command.split()[1])
            reply = f"* {position} FETCH (UID {uids[position - 1]})\r\n"
        elif command.startswith("UID FETCH") and ":*" in command:
            first = int(command.split()[2].split(":")[0])
            for uid in [uid for uid in uids if uid >= first] or uids[-1:]:
                if bad and (fault, uid) in [("list-start", 2), ("list-end", 3)]: continue
                reply += f"* {uid} FETCH (UID {uid})\r\n"
        elif command.startswith("UID FETCH"):
            for uid in map(int, command.split()[2].split(",")):
                if bad and uid == 2:
                    if fault == "omit": continue
                    if fault == "nil": reply += "* 2 FETCH (UID 2 BODY[] NIL)\r\n"; continue
                    if fault == "quoted": reply += '* 2 FETCH (UID 2 BODY[] "")\r\n'; continue
                    if fault == "refuse": status = "NO \x1b[31mmessage 2 is corrupt"; continue
                    if fault == "disconnect":
                        s.sendall((reply + "* 2 FETCH (UID 2 BODY[] {100}\r\ntruncated").encode())
                        s.unwrap(); return
                reply += f"* {uid} FETCH (UID {uid} BODY[] {{4}}\r\nhi\r\n)\r\n"
        s.sendall(f"{reply}{tag} {status}\r\n".encode())

def handle(connection):
    try: serve(context.wrap_socket(connection, server_side=True))
    except OSError: pass

listener = socket.create_server(("localhost", 993))
while True:
    threading.Thread(target=handle, args=[listener.accept()[0]], daemon=True).start()
EOF
}
start_faulty() { # start_faulty <fault>
    python3 /tmp/faulty.py "$1" & server=$!
    for _ in {1..50}; do (: </dev/tcp/localhost/993) 2>/dev/null && break; sleep 0.1; done
}
stop_faulty() { kill $server; wait $server || true; }

test_faulty() {
doveadm stop
write_faulty_server
while read -r fault messages error; do
    step "Fault: $fault"
    mkdir "/tmp/$fault"
    start_faulty "$fault"
    expect_error "$error" sync_to "/tmp/$fault"
    grep -q "1 of 2 folders are incomplete" /tmp/log || fail "not reported"
    ! grep $'\e' /tmp/log || fail "control character not escaped"
    [ "$(count "/tmp/$fault/INBOX" new)" = "$messages" ] || fail "wrong number of messages"
    [ "$(count "/tmp/$fault/OK" new)" = 1 ] || fail "the other folder was not downloaded"
    [ "$(count "/tmp/$fault" tmp)" = 0 ] || fail "files left in tmp/"
    [ ! -e "/tmp/$fault/INBOX/.imap-maildir-verified" ] || fail "should not count as verified"
    stop_faulty
done <<'EOF'
search 0 listed only 2 of 3 messages
omit 2 did not send 1 messages, starting with UID 2
nil 2 did not send 1 messages, starting with UID 2
refuse 2 did not send 1 messages, starting with UID 2
disconnect 1 connection closed in the middle
EOF

step "A message that is only in the second list is not missed"
mkdir /tmp/search-once
start_faulty search-once
sync_to /tmp/search-once --folder INBOX
[ "$(count /tmp/search-once/INBOX new)" = 4 ] || fail "wrong number of messages"
stop_faulty

for fault in none quoted list-start list-end omit; do
    step "Only message 1 is verified, fault: $fault"
    inbox=/tmp/new-$fault/INBOX
    mkdir -p "$inbox"/{tmp,new,cur}
    touch "$inbox/new/1.x.y,V=9,UID=1"
    echo "9 1" >"$inbox/.imap-maildir-verified"
    start_faulty "$fault"
    if [ $fault = omit ]; then
        expect_error "did not send 1 messages, starting with UID 2" sync_to "/tmp/new-$fault" --folder INBOX
        [ "$(cat "$inbox/.imap-maildir-verified")" = "9 1" ] || fail "should not count as verified"
    else
        sync_to "/tmp/new-$fault" --folder INBOX
        [ "$(count "$inbox" new)" = 3 ] || fail "wrong number of messages"
        [ "$(cat "$inbox/.imap-maildir-verified")" = "9 3" ] || fail "not verified"
    fi
    case $fault in
        list-*) grep -q inconsistent /tmp/log || fail "fault not noticed" ;;
        *) ! grep "UID SEARCH" /tmp/commands || fail "all messages were listed" ;;
    esac
    stop_faulty
done
}

start_watching() { # start_watching <root> <options...>
    SSL_CERT_FILE=/etc/cert.pem imap-maildir --host localhost --user me \
        --password-file /tmp/password "${@:2}" "$1" >/tmp/log 2>&1 & watcher=$!
}
stop_watching() { kill $watcher; wait $watcher || true; }
wait_for() { # wait_for <seconds> <command...>
    local seconds=$1 end=$((SECONDS + $1)); shift
    until "$@"; do
        [ $SECONDS -lt $end ] || { cat /tmp/log; fail "not within $seconds seconds: $*"; }
        kill -0 $watcher || { cat /tmp/log; fail "exited"; }
        sleep 0.1
    done
}
has() { [ "$(count "$1" '[cn][ue][rw]' 2>/dev/null)" = "$2" ]; } # has <maildir> <number>
idling() { [ "$(doveadm who -1 me 2>/dev/null | grep -c imap)" = "$1" ]; } # idling <connections>

test_watch() {
step "Watch two folders"
mkdir /tmp/w
start_watching /tmp/w --watch INBOX --watch Lists/rust --interval 86400
wait_for 60 has /tmp/w/INBOX "$COUNT"
wait_for 10 has /tmp/w/Entwürfe 3
wait_for 10 idling 2
for i in 1 2 3; do
    fill INBOX 1
    wait_for 4 has /tmp/w/INBOX $((COUNT + i))
done
fill Lists/rust 2
wait_for 4 has /tmp/w/Lists/rust 7
expect_error "locking" sync_to /tmp/w

step "Other folders are not checked before the interval is over"
fill 'Entw&APw-rfe' 1
fill INBOX 1
wait_for 4 has /tmp/w/INBOX $((COUNT + 4))
has /tmp/w/Entwürfe 3 || fail "checked too early"

step "Reconnects after the server was down"
sync_error() { grep -q "watching INBOX: .*Trying again" /tmp/log; }
doveadm stop
wait_for 20 sync_error # Dovecot takes about 10 seconds to close idle connections.
dovecot
fill INBOX 1
wait_for 30 has /tmp/w/INBOX $((COUNT + 5))
wait_for 30 idling 2
fill INBOX 1
wait_for 4 has /tmp/w/INBOX $((COUNT + 6))
stop_watching

step "Folders that aren't watched, and new ones, are checked regularly"
start_watching /tmp/w --watch INBOX --interval 2
wait_for 10 has /tmp/w/Entwürfe 4
fill 'Entw&APw-rfe' 1
fill Created 2
wait_for 10 has /tmp/w/Entwürfe 5
wait_for 10 has /tmp/w/Created 2
stop_watching

step "Errors"
expect_error "can't watch" sync_to /tmp/w --watch Tpyo
expect_error "can't watch" sync_to /tmp/w --watch INBOX --exclude INBOX
expect_error "required" sync_to /tmp/w --interval 5
echo wrong >/tmp/wrong
PASSWORD_FILE=/tmp/wrong expect_error "logging in" sync_to /tmp/w --watch INBOX
}

test_watch_faulty() {
doveadm stop
write_faulty_server
step "A message that arrives just before IDLE is not missed"
mkdir /tmp/race
start_faulty race
start_watching /tmp/race --watch INBOX --interval 86400
wait_for 10 has /tmp/race/INBOX 4
stop_watching
stop_faulty

step "Without IDLE, folders are still checked regularly"
mkdir /tmp/no-idle
start_faulty no-idle
start_watching /tmp/no-idle --watch INBOX --interval 2
wait_for 10 has /tmp/no-idle/INBOX 3
wait_for 10 grep -q "watching INBOX: IDLE failed" /tmp/log
examined() { [ "$(grep -c 'EXAMINE "OK"' /tmp/commands)" -ge 3 ]; }
wait_for 15 examined
stop_watching
stop_faulty

step "Tries again if a folder is incomplete"
mkdir /tmp/omit
start_faulty omit
start_watching /tmp/omit --watch INBOX --interval 86400
wait_for 15 examined
grep -q "1 of 2 folders are incomplete. Trying again" /tmp/log || fail "not reported"
stop_watching
stop_faulty
}

"test_$1"
echo "PASSED: $1"
