use std::cell::RefCell;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroU32;
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use glib::variant::ToVariant;
use gtk::{gio, glib};
use serde::{Deserialize, Serialize};

use crate::ubuntu::Release;

const DESKTOP_BUS: &str = "org.freedesktop.DBus";
const DESKTOP_PATH: &str = "/org/freedesktop/DBus";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATION_PATH: &str = "/org/freedesktop/Notifications";
const MAX_FRAME_BYTES: usize = 4096;
const MAX_NOTICES: usize = 16;
const MAX_ACTIONS: usize = 4;
const MAX_ON_SCREEN_SECONDS: u64 = 5;
const MAX_FRESH_NOTICES: usize = 4;
const RATE_PERIOD: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(4);
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(700);
const HOST_TIMEOUT_MS: i32 = 600;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Frame {
    Ready {},
    Notify {
        id: u32,
        revision: u64,
        summary: String,
        body: String,
        actions: Vec<GuestAction>,
    },
    Close {
        id: u32,
        revision: u64,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestAction {
    default: bool,
    label: String,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum GuestEvent {
    Action {
        id: u32,
        revision: u64,
        index: usize,
    },
    Closed {
        id: u32,
        revision: u64,
        reason: u32,
    },
}

enum ReadFrame {
    Idle,
    End,
    Message(Frame),
}

pub(crate) struct NotificationRelay {
    stopping: Arc<AtomicBool>,
    child: Child,
    reader: Option<JoinHandle<()>>,
}

impl NotificationRelay {
    pub(crate) fn start(mut command: Command, release: Release) -> Result<Option<Self>> {
        let Some(host) = HostNotifications::connect()? else {
            return Ok(None);
        };
        let child = command
            .arg(if host.actions { "actions" } else { "text" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Start the private Ubuntu notification relay")?;
        let stopping = Arc::new(AtomicBool::new(false));
        let mut relay = Self {
            child,
            stopping: stopping.clone(),
            reader: None,
        };
        let output = relay
            .child
            .stdout
            .take()
            .context("Read the Ubuntu notification relay")?;
        let mut input = FrameReader::new(BufReader::new(RelayOutput(output)));
        await_ready(&mut input)?;
        let control = relay
            .child
            .stdin
            .take()
            .context("Open the Ubuntu notification control pipe")?;
        let fd = control.as_raw_fd();
        // A guest that stops reading must not delay the Arch relay or window close.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error())
                .context("Prepare the Ubuntu notification control pipe");
        }
        relay.reader = Some(
            thread::Builder::new()
                .name("ubuntu-notification-relay".into())
                .spawn(move || relay_notifications(input, control, host, release, stopping))
                .context("Read the private Ubuntu notification relay")?,
        );
        Ok(Some(relay))
    }
}

impl Drop for NotificationRelay {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        // The worker closes the pipe after withdrawing this session's popups.
        drop(self.child.stdin.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let expires = Instant::now() + Duration::from_millis(500);
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            if Instant::now() >= expires {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

struct RelayOutput(ChildStdout);

impl Read for RelayOutput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let mut descriptor = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // A timed poll lets the worker observe stop and notification-close signals.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 75) };
        match ready.cmp(&0) {
            std::cmp::Ordering::Greater => self.0.read(bytes),
            std::cmp::Ordering::Equal => Err(io::ErrorKind::WouldBlock.into()),
            std::cmp::Ordering::Less => Err(io::Error::last_os_error()),
        }
    }
}

struct FrameReader<R> {
    input: R,
    line: Vec<u8>,
}

impl<R: BufRead> FrameReader<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
        }
    }

    fn next(&mut self) -> Result<ReadFrame> {
        loop {
            let chunk = match self.input.fill_buf() {
                Ok([]) => {
                    ensure!(
                        self.line.is_empty(),
                        "Incomplete Ubuntu notification frame."
                    );
                    return Ok(ReadFrame::End);
                }
                Ok(chunk) => chunk,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(ReadFrame::Idle);
                }
                Err(error) => return Err(error).context("Read the Ubuntu notification pipe"),
            };
            let newline = chunk.iter().position(|byte| *byte == b'\n');
            let length = newline.unwrap_or(chunk.len());
            ensure!(
                self.line.len() + length <= MAX_FRAME_BYTES,
                "Oversized Ubuntu notification frame."
            );
            self.line.extend_from_slice(&chunk[..length]);
            self.input.consume(length + usize::from(newline.is_some()));
            if newline.is_some() {
                // Decoder errors can include arbitrary guest text. Keep diagnostics generic.
                let frame = serde_json::from_slice(&self.line)
                    .map_err(|_| anyhow::anyhow!("Invalid Ubuntu notification frame."))?;
                self.line.clear();
                return Ok(ReadFrame::Message(frame));
            }
        }
    }
}

fn await_ready(input: &mut FrameReader<impl BufRead>) -> Result<()> {
    let expires = Instant::now() + READY_TIMEOUT;
    while Instant::now() < expires {
        match input.next()? {
            ReadFrame::Message(Frame::Ready {}) => return Ok(()),
            ReadFrame::Idle => (),
            ReadFrame::End | ReadFrame::Message(_) => {
                bail!("The Ubuntu notification relay did not start.")
            }
        }
    }
    bail!("The Ubuntu notification relay did not become ready in time.")
}

struct HostNotifications {
    connection: gio::DBusConnection,
    owner: String,
    markup: bool,
    actions: bool,
}

impl HostNotifications {
    fn connect() -> Result<Option<Self>> {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|value| value.is_empty())
            || std::env::var_os("G_DBUS_DEBUG").is_some_and(|value| !value.is_empty())
        {
            return Ok(None);
        }
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
            .context("Connect to the Arch desktop session for Ubuntu notifications")?;
        let reply = connection.call_sync(
            Some(DESKTOP_BUS),
            DESKTOP_PATH,
            DESKTOP_BUS,
            "GetNameOwner",
            Some(&(NOTIFICATIONS,).to_variant()),
            Some(glib::VariantTy::new("(s)")?),
            gio::DBusCallFlags::NO_AUTO_START,
            HOST_TIMEOUT_MS,
            gio::Cancellable::NONE,
        );
        let owner = match reply {
            Err(error) if error.matches(gio::DBusError::NameHasNoOwner) => return Ok(None),
            Err(_) => bail!("Could not locate the Arch notification service."),
            Ok(reply) => {
                reply
                    .get::<(String,)>()
                    .context("Invalid Arch notification owner")?
                    .0
            }
        };
        ensure!(
            gio::dbus_is_unique_name(&owner),
            "Invalid Arch notification owner."
        );
        let mut host = Self {
            connection,
            owner,
            markup: true,
            actions: false,
        };
        if let Ok(capabilities) =
            host.call("GetCapabilities", &().to_variant(), "(as)", HOST_TIMEOUT_MS)
            && let Some((capabilities,)) = capabilities.get::<(Vec<String>,)>()
        {
            host.markup = capabilities
                .iter()
                .any(|capability| capability == "body-markup");
            host.actions = capabilities
                .iter()
                .any(|capability| capability == "actions");
        }
        Ok(Some(host))
    }

    fn call(
        &self,
        method: &str,
        value: &glib::Variant,
        reply: &str,
        timeout: i32,
    ) -> Result<glib::Variant> {
        self.connection
            .call_sync(
                Some(&self.owner),
                NOTIFICATION_PATH,
                NOTIFICATIONS,
                method,
                Some(value),
                Some(glib::VariantTy::new(reply)?),
                gio::DBusCallFlags::NO_AUTO_START,
                timeout,
                gio::Cancellable::NONE,
            )
            .map_err(|_| {
                anyhow::anyhow!("The Arch notification service could not complete the request.")
            })
    }

    fn notify(
        &self,
        replaces: u32,
        release: Release,
        summary: &str,
        body: &str,
        actions: &[DisplayedAction],
    ) -> Result<NonZeroU32> {
        let summary = plain_text(summary, 120, false);
        let title = if summary.is_empty() {
            format!("{release} app")
        } else {
            format!("{release} app · {summary}")
        };
        let body = plain_text(body, 500, true);
        let body = if self.markup {
            glib::markup_escape_text(&body).into()
        } else {
            body
        };
        let hints = HashMap::from([
            ("urgency", 1u8.to_variant()),
            ("transient", true.to_variant()),
        ]);
        let args = (
            "Arch DEB Installer",
            replaces,
            "dialog-information",
            title,
            body.as_str(),
            actions
                .iter()
                .flat_map(|action| [action.key.as_str(), action.label.as_str()])
                .collect::<Vec<_>>(),
            hints,
            (MAX_ON_SCREEN_SECONDS * 1000) as i32,
        );
        self.call("Notify", &args.to_variant(), "(u)", HOST_TIMEOUT_MS)?
            .get::<(u32,)>()
            .and_then(|(id,)| NonZeroU32::new(id))
            .context("The Arch notification service returned an invalid notification ID")
    }

    fn close(&self, id: NonZeroU32, timeout: i32) {
        let _ = self.call(
            "CloseNotification",
            &(id.get(),).to_variant(),
            "()",
            timeout,
        );
    }
}

fn plain_text(text: &str, limit: usize, multiline: bool) -> String {
    text.chars()
        .filter_map(|character| match character {
            '\n' if multiline => Some('\n'),
            '\t' | '\n' | '\r' | '\u{2028}' | '\u{2029}' => Some(' '),
            // Do not let text direction controls reorder the release prefix.
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => None,
            character if character.is_control() => None,
            other => Some(other),
        })
        .take(limit)
        .collect::<String>()
        .trim()
        .to_owned()
}

struct Notice {
    id: NonZeroU32,
    revision: u64,
    expires: Instant,
    actions: Vec<DisplayedAction>,
}

struct DisplayedAction {
    index: usize,
    key: String,
    label: String,
}

fn display_actions(revision: u64, actions: Vec<GuestAction>) -> Vec<DisplayedAction> {
    let mut has_default = false;
    let mut displayed = Vec::new();
    for (index, action) in actions.into_iter().take(MAX_ACTIONS).enumerate() {
        if action.default && has_default {
            continue;
        }
        let label = plain_text(&action.label, 60, false);
        if label.is_empty() {
            continue;
        }
        let key = if action.default {
            has_default = true;
            "default".into()
        } else {
            format!("archdeb-{revision}-{index}")
        };
        displayed.push(DisplayedAction { index, key, label });
    }
    displayed
}

struct RelayState {
    notices: BTreeMap<u32, Notice>,
    control: Option<ChildStdin>,
}

impl RelayState {
    fn send(&mut self, event: GuestEvent) {
        if let Some(control) = &mut self.control
            && let Ok(mut frame) = serde_json::to_vec(&event)
        {
            frame.push(b'\n');
            // Integer-only frames fit within one atomic write to this nonblocking pipe.
            let _ = control.write_all(&frame);
        }
    }

    fn closed(&mut self, host_id: u32, reason: u32) {
        let id = self
            .notices
            .iter()
            .find_map(|(id, notice)| (notice.id.get() == host_id).then_some(*id));
        if let Some(id) = id
            && let Some(notice) = self.notices.remove(&id)
        {
            self.send(GuestEvent::Closed {
                id,
                revision: notice.revision,
                reason: if (1..=4).contains(&reason) { reason } else { 4 },
            });
        }
    }

    fn activate(&mut self, host_id: u32, key: &str) {
        let Some((&id, notice)) = self
            .notices
            .iter_mut()
            .find(|(_, notice)| notice.id.get() == host_id && notice.expires > Instant::now())
        else {
            return;
        };
        let Some(index) = notice
            .actions
            .iter()
            .find_map(|action| (action.key == key).then_some(action.index))
        else {
            return;
        };
        let revision = notice.revision;
        notice.actions.clear();
        self.send(GuestEvent::Action {
            id,
            revision,
            index,
        });
    }
}

#[derive(Default)]
struct NoticeRate(VecDeque<Instant>);

impl NoticeRate {
    fn allow(&mut self, now: Instant) -> bool {
        while self
            .0
            .front()
            .is_some_and(|time| now.duration_since(*time) >= RATE_PERIOD)
        {
            self.0.pop_front();
        }
        if self.0.len() >= MAX_FRESH_NOTICES {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

fn relay_notifications(
    mut input: FrameReader<impl BufRead>,
    control: ChildStdin,
    host: HostNotifications,
    release: Release,
    stopping: Arc<AtomicBool>,
) {
    let context = glib::MainContext::new();
    let _ = context.with_thread_default(|| {
        let state = Rc::new(RefCell::new(RelayState {
            notices: BTreeMap::new(),
            control: Some(control),
        }));
        let observed = state.clone();
        let accepting = stopping.clone();
        let _subscription = host.connection.subscribe_to_signal(
            Some(&host.owner),
            Some(NOTIFICATIONS),
            None,
            Some(NOTIFICATION_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| match signal.signal_name {
                "NotificationClosed" => {
                    if let Some((id, reason)) = signal.parameters.get::<(u32, u32)>() {
                        observed.borrow_mut().closed(id, reason);
                    }
                }
                "ActionInvoked" if !accepting.load(Ordering::Acquire) => {
                    if let Some((id, key)) = signal.parameters.get::<(u32, String)>() {
                        observed.borrow_mut().activate(id, &key);
                    }
                }
                _ => (),
            },
        );
        let mut rate = NoticeRate::default();
        while !stopping.load(Ordering::Acquire) {
            let frame = input.next();
            flush_signals(&context);
            let now = Instant::now();
            if stopping.load(Ordering::Acquire) {
                break;
            }
            // A host daemon may ignore the requested timeout. Close our still-tracked
            // notices at the lease, limiting each iteration to one expiry call.
            let expired = state
                .borrow()
                .notices
                .iter()
                .find(|(_, notice)| notice.expires <= now)
                .map(|(guest_id, _)| *guest_id);
            if let Some(guest_id) = expired {
                let notice = state.borrow_mut().notices.remove(&guest_id);
                if let Some(notice) = notice {
                    host.close(notice.id, 150);
                }
            }
            match frame {
                Ok(ReadFrame::Idle) => (),
                Ok(ReadFrame::Message(Frame::Notify {
                    id,
                    revision,
                    summary,
                    body,
                    actions,
                })) if id != 0 && revision != 0 => {
                    let current = state.borrow();
                    let existing = current.notices.get(&id);
                    if existing.is_some_and(|notice| revision <= notice.revision)
                        || (existing.is_none() && current.notices.len() >= MAX_NOTICES)
                        || !rate.allow(now)
                    {
                        continue;
                    }
                    let replaces = existing.map_or(0, |notice| notice.id.get());
                    drop(current);
                    let actions = if host.actions {
                        display_actions(revision, actions)
                    } else {
                        Vec::new()
                    };
                    let Ok(host_id) = host.notify(replaces, release, &summary, &body, &actions)
                    else {
                        break;
                    };
                    state.borrow_mut().notices.insert(
                        id,
                        Notice {
                            id: host_id,
                            revision,
                            expires: Instant::now() + Duration::from_secs(MAX_ON_SCREEN_SECONDS),
                            actions,
                        },
                    );
                }
                Ok(ReadFrame::Message(Frame::Close { id, revision })) => {
                    let notice = match state.borrow_mut().notices.entry(id) {
                        Entry::Occupied(entry) if revision >= entry.get().revision => {
                            Some(entry.remove())
                        }
                        _ => None,
                    };
                    if let Some(notice) = notice {
                        host.close(notice.id, HOST_TIMEOUT_MS);
                    }
                }
                Ok(ReadFrame::Message(Frame::Notify { .. })) => (),
                Ok(ReadFrame::Message(Frame::Ready {}) | ReadFrame::End) | Err(_) => break,
            }
        }
        stopping.store(true, Ordering::Release);
        flush_signals(&context);
        let deadline = Instant::now() + CLEANUP_TIMEOUT;
        let remaining = std::mem::take(&mut state.borrow_mut().notices);
        for (_, notice) in remaining {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            host.close(
                notice.id,
                ((deadline - now).as_millis() as i32).clamp(1, 150),
            );
        }
        // GLib can retain signal callback state after unsubscribing. The guest
        // must receive EOF before the host waits for Podman to exit.
        drop(state.borrow_mut().control.take());
    });
}

fn flush_signals(context: &glib::MainContext) {
    for _ in 0..16 {
        if !context.iteration(false) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_split_json_lines_but_rejects_non_protocol_frames() -> Result<()> {
        let sample = br#"{"op":"ready"}
{"op":"notify","id":7,"revision":1,"summary":"a","body":"b","actions":[{"default":true,"label":"Open"}]}
{"op":"close","id":7,"revision":1}
"#;
        let mut input = FrameReader::new(BufReader::with_capacity(3, Cursor::new(sample)));
        assert!(matches!(input.next()?, ReadFrame::Message(Frame::Ready {})));
        assert!(matches!(
            input.next()?,
            ReadFrame::Message(Frame::Notify { id: 7, revision: 1, actions, .. }) if actions.len() == 1
        ));
        assert!(matches!(
            input.next()?,
            ReadFrame::Message(Frame::Close { id: 7, revision: 1 })
        ));
        assert!(matches!(input.next()?, ReadFrame::End));
        for bytes in [
            b"{\"op\":\"ready\",\"unexpected\":true}\n".as_slice(),
            b"{\"op\":\"ready\"}".as_slice(),
        ] {
            assert!(FrameReader::new(Cursor::new(bytes)).next().is_err());
        }
        let oversized = vec![b'x'; MAX_FRAME_BYTES + 1];
        assert!(FrameReader::new(Cursor::new(oversized)).next().is_err());
        Ok(())
    }

    #[test]
    fn exposes_a_single_default_and_scopes_button_keys_to_a_revision() {
        let actions = || {
            [
                (true, "Open"),
                (true, "Duplicate"),
                (false, "Re\u{202e}try\nnow"),
                (false, "\0"),
                (false, "Extra"),
            ]
            .into_iter()
            .map(|(default, label)| GuestAction {
                default,
                label: label.into(),
            })
            .collect()
        };
        let shown = display_actions(10, actions());
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].key, "default");
        assert_eq!(shown[1].key, "archdeb-10-2");
        assert_eq!(shown[1].label, "Retry now");
        assert_eq!(shown[1].index, 2);
        assert_ne!(shown[1].key, display_actions(11, actions())[1].key);
    }

    #[test]
    fn bounds_notification_rate_and_strips_text_controls() {
        let now = Instant::now();
        let mut rate = NoticeRate::default();
        for _ in 0..MAX_FRESH_NOTICES {
            assert!(rate.allow(now));
        }
        assert!(!rate.allow(now + RATE_PERIOD - Duration::from_millis(1)));
        assert!(rate.allow(now + RATE_PERIOD));
        assert_eq!(plain_text("a\u{202e}b\n🐧c", 4, false), "ab 🐧");
        assert_eq!(plain_text("a\n\tb\0", 30, true), "a\n b");
    }
}
