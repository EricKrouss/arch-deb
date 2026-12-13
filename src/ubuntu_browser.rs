use std::io::{self, BufRead, BufReader, Read};
use std::net::Ipv6Addr;
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gtk::glib::{Uri, UriFlags};

use crate::ubuntu_release::Release;

// Linux guarantees non-interleaved FIFO writes up to 4096 bytes.
const MAX_URL_BYTES: usize = 4095;
pub(crate) const CODE_UPDATE_URI: &str = "arch-deb-code-update://review";

pub(crate) const GUEST_SETUP: &str = r#"
directory=$1
allow_code_update=$2
case "$directory" in
    /*) ;;
    *) exit 1 ;;
esac
case "$directory" in *[!a-zA-Z0-9._/-]*) exit 1 ;; esac
case "$allow_code_update" in 0|1) ;; *) exit 1 ;; esac

export LC_ALL=C
schemes=
for protocol in http https; do
    status=$(/usr/bin/gio mime "x-scheme-handler/$protocol")
    case "$status" in
        'Default application for '*) ;;
        'No default applications for '*) schemes="$schemes x-scheme-handler/$protocol" ;;
        *) exit 1 ;;
    esac
done
if [ -z "$schemes" ] && [ "$allow_code_update" = 0 ]; then
    printf '%s\n' disabled
    exit 0
fi

umask 077
applications=$directory/web-share/applications
/usr/bin/mkdir -p -- "$applications"
/usr/bin/mkfifo -m 0600 -- "$directory/web-links"
helper=$directory/open-web
printf '#!/bin/sh\nallow_code_update=%s\n' "$allow_code_update" >"$helper"
/usr/bin/cat >>"$helper" <<'ARCH_DEB_WEB_HELPER'
export LC_ALL=C
[ "$#" -eq 1 ] || exit 1
case "$1" in
    [Hh][Tt][Tt][Pp]://*|[Hh][Tt][Tt][Pp][Ss]://*) ;;
    arch-deb-code-update://review) [ "$allow_code_update" = 1 ] || exit 1 ;;
    *) exit 1 ;;
esac
case "$1" in *[![:graph:]]*) exit 1 ;; esac
[ "${#1}" -le 4095 ] || exit 1
fifo=${0%/*}/web-links
[ -p "$fifo" ] && [ ! -L "$fifo" ] || exit 1
# Read the entire short request before making a single write to the FIFO.
printf '%s\n' "$1" | /usr/bin/timeout 1s /usr/bin/dd bs=4096 count=1 iflag=fullblock status=none of="$fifo"
ARCH_DEB_WEB_HELPER
/usr/bin/chmod 0700 -- "$helper"
mime_types=
for mime in $schemes; do
    mime_types="$mime_types$mime;"
done
# The portal's app chooser uses registered handlers as well as MIME defaults.
for group in 'Default Applications' 'Added Associations'; do
    printf '[%s]\n' "$group"
    for mime in $schemes; do
        printf '%s=org.archdeb.OpenWeb.desktop;\n' "$mime"
    done
    if [ "$allow_code_update" = 1 ]; then
        printf '%s\n' 'x-scheme-handler/arch-deb-code-update=org.archdeb.CodeUpdate.desktop;'
    fi
    printf '\n'
done >"$applications/mimeapps.list"
if [ -n "$schemes" ]; then
    printf '%s\n' '[Desktop Entry]' 'Type=Application' 'Name=Open in Arch Browser' \
        "Exec=$helper %u" 'NoDisplay=true' "MimeType=$mime_types" \
        >"$applications/org.archdeb.OpenWeb.desktop"
fi
if [ "$allow_code_update" = 1 ]; then
    printf '%s\n' '[Desktop Entry]' 'Type=Application' 'Name=Review Visual Studio Code Update' \
        "Exec=$helper %u" 'NoDisplay=true' 'MimeType=x-scheme-handler/arch-deb-code-update;' \
        >"$applications/org.archdeb.CodeUpdate.desktop"
fi
printf '%s\n' enabled
"#;

pub(crate) const GUEST_READ: &str = r#"
fifo=$1/web-links
[ -p "$fifo" ] && [ ! -L "$fifo" ] || exit 1
exec 3<>"$fifo"
exec /usr/bin/cat <&3
"#;

struct Session {
    active: AtomicBool,
    request_pending: AtomicBool,
    code_update_armed: Option<AtomicBool>,
}

#[derive(Clone)]
pub(crate) struct CodeUpdateGate(Weak<Session>);

impl CodeUpdateGate {
    pub(crate) fn arm(&self) -> bool {
        if let Some(session) = self.0.upgrade()
            && session.active.load(Ordering::Acquire)
            && let Some(armed) = &session.code_update_armed
        {
            armed.store(true, Ordering::Release);
            return true;
        }
        false
    }
}

enum RequestKind {
    Web(String),
    CodeUpdate,
}

impl RequestKind {
    fn parse(frame: &str, allow_code_update: bool) -> Option<Self> {
        if frame == CODE_UPDATE_URI {
            return allow_code_update.then_some(Self::CodeUpdate);
        }
        valid_url(frame).then(|| Self::Web(frame.to_owned()))
    }
}

pub(crate) struct BrowserRequest {
    release: Release,
    kind: RequestKind,
    session: Arc<Session>,
}

impl BrowserRequest {
    pub(crate) fn release(&self) -> Release {
        self.release
    }

    pub(crate) fn url(&self) -> Option<&str> {
        match &self.kind {
            RequestKind::Web(url) => Some(url),
            RequestKind::CodeUpdate => None,
        }
    }

    pub(crate) fn is_code_update(&self) -> bool {
        matches!(self.kind, RequestKind::CodeUpdate)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.session.active.load(Ordering::Acquire)
    }
}

impl Drop for BrowserRequest {
    fn drop(&mut self) {
        self.session.request_pending.store(false, Ordering::Release);
    }
}

static REQUEST: Mutex<Option<BrowserRequest>> = Mutex::new(None);

pub(crate) fn take_request() -> Option<BrowserRequest> {
    REQUEST.lock().ok()?.take()
}

impl Session {
    fn offer(self: &Arc<Self>, release: Release, frame: &str) {
        let code_update_armed = self
            .code_update_armed
            .as_ref()
            .is_some_and(|armed| armed.load(Ordering::Acquire));
        let Some(kind) = RequestKind::parse(frame, code_update_armed) else {
            return;
        };
        if let Ok(mut pending) = REQUEST.lock()
            && pending.is_none()
            && self.active.load(Ordering::Acquire)
            && !self.request_pending.swap(true, Ordering::AcqRel)
        {
            *pending = Some(BrowserRequest {
                release,
                kind,
                session: self.clone(),
            });
        }
    }

    fn revoke(self: &Arc<Self>) {
        self.active.store(false, Ordering::Release);
        if let Ok(mut pending) = REQUEST.lock()
            && pending
                .as_ref()
                .is_some_and(|request| Arc::ptr_eq(self, &request.session))
        {
            *pending = None;
        }
    }
}

pub(crate) struct BrowserRelay {
    session: Arc<Session>,
    child: Child,
    reader: Option<JoinHandle<()>>,
}

impl BrowserRelay {
    pub(crate) fn start(
        mut command: Command,
        release: Release,
        enable_code_update: bool,
    ) -> Result<Self> {
        let session = Arc::new(Session {
            active: AtomicBool::new(true),
            request_pending: AtomicBool::new(false),
            code_update_armed: enable_code_update.then(|| AtomicBool::new(false)),
        });
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Start the private Ubuntu browser relay")?;
        let mut relay = Self {
            session,
            child,
            reader: None,
        };
        let output = relay
            .child
            .stdout
            .take()
            .context("Read the Ubuntu browser relay")?;
        let session = relay.session.clone();
        relay.reader = Some(
            thread::Builder::new()
                .name("ubuntu-browser-relay".into())
                .spawn(move || {
                    let reader = RelayOutput {
                        output,
                        session: session.clone(),
                    };
                    let _ = read_frames(BufReader::new(reader), |frame| {
                        session.offer(release, frame)
                    });
                    session.revoke();
                })
                .context("Read the private Ubuntu browser relay")?,
        );
        Ok(relay)
    }

    pub(crate) fn code_update_gate(&self) -> Option<CodeUpdateGate> {
        self.session.code_update_armed.as_ref()?;
        Some(CodeUpdateGate(Arc::downgrade(&self.session)))
    }
}

impl Drop for BrowserRelay {
    fn drop(&mut self) {
        self.session.revoke();
        // EOF tells the supervisor to stop its exact guest reader.
        drop(self.child.stdin.take());
        let until = Instant::now() + Duration::from_secs(1);
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            if Instant::now() >= until {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

struct RelayOutput {
    output: ChildStdout,
    session: Arc<Session>,
}

impl Read for RelayOutput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        while self.session.active.load(Ordering::Acquire) {
            let mut fd = libc::pollfd {
                fd: self.output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // A bounded poll also lets the reader stop on revocation with a quiet FIFO.
            let ready = unsafe { libc::poll(&mut fd, 1, 100) };
            if ready > 0 {
                return self.output.read(bytes);
            }
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
        Ok(0)
    }
}

fn read_frames(mut input: impl BufRead, mut receive: impl FnMut(&str)) -> io::Result<()> {
    let mut frame = Vec::with_capacity(MAX_URL_BYTES);
    let mut over_limit = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(());
        }
        let end = chunk.iter().position(|byte| *byte == b'\n');
        let length = end.unwrap_or(chunk.len());
        over_limit |= length > MAX_URL_BYTES - frame.len();
        if !over_limit {
            frame.extend_from_slice(&chunk[..length]);
        }
        if end.is_some() {
            if !over_limit && let Ok(text) = std::str::from_utf8(&frame) {
                receive(text);
            }
            over_limit = false;
            frame.clear();
        }
        input.consume(length + usize::from(end.is_some()));
    }
}

fn valid_url(url: &str) -> bool {
    if url.len() > MAX_URL_BYTES
        || !url
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&byte))
    {
        return false;
    }
    if url.bytes().enumerate().any(|(index, byte)| {
        byte == b'%'
            && url
                .get(index + 1..index + 3)
                .filter(|escape| escape.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|escape| u8::from_str_radix(escape, 16).ok())
                .is_none_or(|value| value.is_ascii_control())
    }) {
        return false;
    }
    let Ok(uri) = Uri::parse(url, UriFlags::ENCODED) else {
        return false;
    };
    matches!(uri.scheme().as_str(), "http" | "https")
        && uri.userinfo().is_none()
        && uri.port() != 0
        && uri.host().is_some_and(|host| usable_host(&host))
}

fn usable_host(host: &str) -> bool {
    if host.contains(':') {
        return host.parse::<Ipv6Addr>().is_ok();
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn accepts_only_unambiguous_http_and_https_urls() {
        for url in [
            "https://example.invalid/with%20spaces?q=one&b=two#part",
            "HTTP://127.0.0.1:8080/",
            "http://[2001:db8::1]:9090/",
            "https://xn--caf-dma.example.invalid./",
            "https://localhost/",
        ] {
            assert!(valid_url(url), "rejected fixture {url}");
        }
        for url in [
            "",
            "https:example.invalid",
            "https:///broken",
            "ftp://example.invalid/",
            "file:///etc/passwd",
            "https://@example.invalid/",
            "https://example.invalid@other.invalid/",
            "https://example.invalid\\@other.invalid/",
            "https://example.invalid/white space",
            "https://example.invalid/hidden\u{200b}",
            "https://example.invalid/%0a",
            "https://example.invalid/%00",
            "https://example.invalid/%a",
            "https://example.invalid/%xx",
            "https://example.invalid:0/",
            "https://example.invalid:65536/",
            "https://example..invalid/",
            "https://-example.invalid/",
        ] {
            assert!(!valid_url(url), "accepted invalid fixture {url}");
        }
    }

    #[test]
    fn bounds_frames_and_resynchronizes_after_invalid_data() -> io::Result<()> {
        let maximum = "a".repeat(MAX_URL_BYTES);
        let mut input = format!("{}x\n{maximum}\n", "b".repeat(MAX_URL_BYTES * 8)).into_bytes();
        input.extend_from_slice(b"\xff\nhttps://example.invalid/\nunterminated");
        let mut frames = Vec::new();
        read_frames(BufReader::with_capacity(127, &*input), |frame| {
            frames.push(frame.to_owned());
        })?;
        assert_eq!(frames, [maximum, "https://example.invalid/".into()]);
        Ok(())
    }

    #[test]
    fn code_update_frame_requires_the_exact_signal_and_permission() {
        assert!(matches!(
            RequestKind::parse(CODE_UPDATE_URI, true),
            Some(RequestKind::CodeUpdate)
        ));
        assert!(RequestKind::parse(CODE_UPDATE_URI, false).is_none());
        for frame in [
            "ARCH-DEB-CODE-UPDATE://review",
            "arch-deb-code-update://REVIEW",
            "arch-deb-code-update://review/",
            "arch-deb-code-update://review?version=1",
            "arch-deb-code-update://review#vscode",
            "arch-deb-code-update://review@other.invalid",
            "arch-deb-code-update://%72eview",
            "arch-deb-code-update://review ",
        ] {
            assert!(RequestKind::parse(frame, true).is_none(), "{frame}");
        }
    }

    #[test]
    fn relay_gates_code_update_and_revokes_outstanding_requests_on_close() -> Result<()> {
        const WEB: &str = "https://example.invalid/";
        for (enable_code_update, arm_code_update) in [(false, false), (true, false), (true, true)] {
            let mut command = Command::new("/bin/sh");
            command.args([
                "-ec",
                "read -r start; printf '%s\\n' \"$1\" \"$2\"; read -r stop || :",
                "test-relay",
                CODE_UPDATE_URI,
                WEB,
            ]);
            let mut relay = BrowserRelay::start(command, Release::Noble, enable_code_update)?;
            let gate = relay.code_update_gate();
            assert_eq!(gate.is_some(), enable_code_update);
            if arm_code_update {
                gate.as_ref().context("Missing Code update gate")?.arm();
            }
            relay
                .child
                .stdin
                .as_mut()
                .context("Start sending test requests")?
                .write_all(b"start\n")?;
            let expires = Instant::now() + Duration::from_secs(2);
            let request = loop {
                if let Some(request) = take_request() {
                    break request;
                }
                anyhow::ensure!(Instant::now() < expires, "No test request received");
                thread::sleep(Duration::from_millis(10));
            };
            assert!(request.is_active());
            assert_eq!(request.release(), Release::Noble);
            assert_eq!(request.is_code_update(), arm_code_update);
            assert_eq!(request.url(), (!arm_code_update).then_some(WEB));
            relay.session.offer(Release::Noble, WEB);
            assert!(take_request().is_none());
            let child = relay.child.id();
            // The approval reference observes revocation of its exact relay.
            drop(relay);
            assert!(!request.is_active());
            assert!(!std::path::Path::new(&format!("/proc/{child}")).exists());
            if let Some(gate) = gate {
                let session = request.session.clone();
                drop(request);
                gate.arm();
                session.offer(Release::Noble, CODE_UPDATE_URI);
                assert!(take_request().is_none());
            }
        }
        Ok(())
    }
}
