use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use crate::ubuntu_files::{PDF_HEADER_BYTES, PRINT_BYTES, valid_pdf_header};
use crate::ubuntu_release::Release;

const READY: &[u8; 5] = b"ADP1\n";
const ACCEPT: u8 = 1;
const REJECT: u8 = 0;
const READY_TIMEOUT: Duration = Duration::from_secs(4);
const HEADER_TIMEOUT: Duration = Duration::from_secs(3);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
const REVIEW_TIMEOUT: Duration = Duration::from_secs(90);
const EXIT_GRACE: Duration = Duration::from_millis(750);
const POLL_MS: i32 = 75;

static PENDING: Mutex<Option<PrintRequest>> = Mutex::new(None);
static JOB_RESERVED: AtomicBool = AtomicBool::new(false);

// Keep the slot until the private copy and any native dialog are finished.
struct Reservation;

impl Reservation {
    fn acquire() -> Option<Self> {
        JOB_RESERVED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        JOB_RESERVED.store(false, Ordering::Release);
    }
}

pub(crate) struct PrintRequest {
    release: Release,
    file: NamedTempFile,
    active: Arc<AtomicBool>,
    expires: Instant,
    _reservation: Reservation,
}

impl PrintRequest {
    pub(crate) fn release(&self) -> Release {
        self.release
    }

    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    pub(crate) fn is_live(&self) -> bool {
        self.active.load(Ordering::Acquire) && Instant::now() < self.expires
    }
}

pub(crate) fn take_request() -> Option<PrintRequest> {
    let request = PENDING.lock().ok()?.take();
    request.filter(PrintRequest::is_live)
}

fn expire_request() {
    discard_request(|request| !request.is_live());
}

fn revoke(active: &Arc<AtomicBool>) {
    active.store(false, Ordering::Release);
    discard_request(|request| Arc::ptr_eq(active, &request.active));
}

fn discard_request(discard: impl FnOnce(&PrintRequest) -> bool) {
    let request = PENDING.lock().ok().and_then(|mut pending| {
        if pending.as_ref().is_some_and(discard) {
            pending.take()
        } else {
            None
        }
    });
    drop(request);
}

pub(crate) struct PrintRelay {
    active: Arc<AtomicBool>,
    child: Option<Child>,
    worker: Option<JoinHandle<()>>,
}

impl PrintRelay {
    pub(crate) fn start(
        mut command: Command,
        release: Release,
        private_dir: &Path,
    ) -> Result<Self> {
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Start the private Ubuntu print relay")?;
        let active = Arc::new(AtomicBool::new(true));
        let mut relay = Self {
            active: active.clone(),
            child: Some(child),
            worker: None,
        };
        let child = relay
            .child
            .as_mut()
            .context("Open the Ubuntu print relay")?;
        let output = child.stdout.take().context("Read the Ubuntu print relay")?;
        let input = child.stdin.take().context("Open Ubuntu print responses")?;
        prepare_response_pipe(&input)?;

        let mut pipe = RequestPipe { output, active };
        let mut ready = [0; READY.len()];
        pipe.read_exact(&mut ready, Some(Instant::now() + READY_TIMEOUT))
            .context("Wait for the private Ubuntu print relay")?;
        ensure!(
            &ready == READY,
            "The Ubuntu print relay did not become ready."
        );
        let directory = private_dir.to_path_buf();
        relay.worker = Some(
            thread::Builder::new()
                .name("ubuntu-print-relay".into())
                .spawn(move || run_relay(pipe, input, release, directory))
                .context("Read the private Ubuntu print relay")?,
        );
        Ok(relay)
    }
}

impl Drop for PrintRelay {
    fn drop(&mut self) {
        revoke(&self.active);
        if let Some(mut child) = self.child.take() {
            // The reader sees revocation even when the guest has stopped midway
            // through writing. Dropping its control pipe sends EOF to the guest.
            drop(child.stdin.take());
            let expires = Instant::now() + EXIT_GRACE;
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < expires {
                thread::sleep(Duration::from_millis(20));
            }
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = thread::Builder::new()
                    .name("ubuntu-print-reaper".into())
                    .spawn(move || child.wait());
            }
        }
        if let Some(worker) = self.worker.take()
            && worker.is_finished()
        {
            let _ = worker.join();
        }
    }
}

fn prepare_response_pipe(input: &ChildStdin) -> Result<()> {
    let descriptor = input.as_raw_fd();
    // Each response is one byte; a guest that stops reading cannot block us.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error()).context("Prepare the Ubuntu print response pipe");
    }
    Ok(())
}

struct RequestPipe {
    output: ChildStdout,
    active: Arc<AtomicBool>,
}

impl RequestPipe {
    fn read_exact(
        &mut self,
        mut bytes: &mut [u8],
        mut deadline: Option<Instant>,
    ) -> io::Result<()> {
        while !bytes.is_empty() {
            if !self.active.load(Ordering::Acquire) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if deadline.is_some_and(|until| Instant::now() >= until) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut descriptor = libc::pollfd {
                fd: self.output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut descriptor, 1, POLL_MS) };
            if ready == 0 {
                if deadline.is_none() {
                    expire_request();
                }
                continue;
            }
            let received = if ready < 0 {
                Err(io::Error::last_os_error())
            } else {
                self.output.read(bytes)
            };
            match received {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => {
                    bytes = &mut bytes[count..];
                    deadline.get_or_insert_with(|| Instant::now() + HEADER_TIMEOUT);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn run_relay(
    mut pipe: RequestPipe,
    mut response: ChildStdin,
    release: Release,
    directory: PathBuf,
) {
    let _ = receive_jobs(&mut pipe, &mut response, release, &directory);
    revoke(&pipe.active);
}

fn receive_jobs(
    pipe: &mut RequestPipe,
    response: &mut ChildStdin,
    release: Release,
    directory: &Path,
) -> Result<()> {
    // The guest sends a big-endian length. It waits for preflight before writing
    // that many bytes, then waits for a final staging result. No guest path,
    // queue name, or print settings cross this pipe.
    loop {
        let mut length = [0; 8];
        pipe.read_exact(&mut length, None)?;
        let length = u64::from_be_bytes(length);
        if !(PDF_HEADER_BYTES..=PRINT_BYTES).contains(&length) {
            response.write_all(&[REJECT])?;
            return Ok(());
        }
        expire_request();
        let Some(reservation) = Reservation::acquire() else {
            response.write_all(&[REJECT])?;
            continue;
        };
        let Ok(mut file) = tempfile::Builder::new()
            .prefix("arch-deb-print-")
            .suffix(".pdf")
            .tempfile_in(directory)
        else {
            response.write_all(&[REJECT])?;
            continue;
        };

        response.write_all(&[ACCEPT])?;
        if !read_pdf(pipe, &mut file, length)? {
            response.write_all(&[REJECT])?;
            continue;
        }
        let request = PrintRequest {
            release,
            file,
            active: pipe.active.clone(),
            expires: Instant::now() + REVIEW_TIMEOUT,
            _reservation: reservation,
        };
        let mut pending = PENDING
            .lock()
            .map_err(|_| anyhow::anyhow!("Ubuntu print queue unavailable"))?;
        if request.is_live() && pending.is_none() {
            *pending = Some(request);
            response.write_all(&[ACCEPT])?;
        } else {
            response.write_all(&[REJECT])?;
        }
    }
}

fn read_pdf(pipe: &mut RequestPipe, file: &mut NamedTempFile, length: u64) -> Result<bool> {
    let deadline = Some(Instant::now() + TRANSFER_TIMEOUT);
    let mut header = [0; PDF_HEADER_BYTES as usize];
    pipe.read_exact(&mut header, deadline)?;
    let is_pdf = valid_pdf_header(&header);
    if is_pdf {
        file.write_all(&header)?;
    }
    let mut remaining = length - PDF_HEADER_BYTES;
    let mut chunk = [0; 32 * 1024];
    while remaining > 0 {
        let count = remaining.min(chunk.len() as u64) as usize;
        pipe.read_exact(&mut chunk[..count], deadline)?;
        // Drain a rejected frame to preserve synchronization, without staging it.
        if is_pdf {
            file.write_all(&chunk[..count])?;
        }
        remaining -= count as u64;
    }
    Ok(is_pdf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const GUEST: &str = r#"
set -eu
expect() {
    reply=$(dd bs=1 count=1 status=none | od -An -tu1)
    test -n "$reply"
    test "$(( reply ))" = "$1"
}
request() { printf '\000\000\000\000\000\000\000\016'; }
printf 'ADP1\n'
case "$1" in
    valid)
        request
        expect 1
        printf 'not a document'
        expect 0
        request
        expect 1
        printf '%%PDF-1.7\ntest\n'
        expect 1
        ;;
    busy)
        request
        expect 0
        printf 'busy\n' > "$2"
        ;;
    interrupted)
        request
        expect 1
        printf '%%PDF'
        printf 'receiving\n' > "$2"
        ;;
esac
while IFS= read -r signal; do :; done
"#;

    fn guest(mode: &str, receipt: &Path) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", GUEST, "arch-deb-print-test", mode]);
        command.arg(receipt);
        command
    }

    fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(result) = check() {
                return Ok(result);
            }
            thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!("The print relay did not respond to the test.");
    }

    #[test]
    fn stages_one_private_pdf_and_revokes_it_when_the_session_ends() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let receipt = directory.path().join("receipt");
        let first = PrintRelay::start(guest("valid", &receipt), Release::Noble, directory.path())?;
        let request =
            wait_for(take_request).context("Stage a valid PDF after rejecting bad bytes")?;
        assert_eq!(request.release(), Release::Noble);
        assert_eq!(fs::read(request.path())?, b"%PDF-1.7\ntest\n");
        assert_eq!(
            fs::metadata(request.path())?.permissions().mode() & 0o777,
            0o600
        );

        let busy = PrintRelay::start(guest("busy", &receipt), Release::Jammy, directory.path())?;
        wait_for(|| (fs::read(&receipt).ok().as_deref() == Some(b"busy\n")).then_some(()))
            .context("Reject a second request while the first is retained")?;
        drop(busy);
        assert!(request.is_live());
        assert!(take_request().is_none());

        let path = request.path().to_owned();
        drop(first);
        assert!(!request.is_live());
        drop(request);
        assert!(!path.exists());

        fs::remove_file(&receipt)?;
        let interrupted = PrintRelay::start(
            guest("interrupted", &receipt),
            Release::Noble,
            directory.path(),
        )?;
        wait_for(|| (fs::read(&receipt).ok().as_deref() == Some(b"receiving\n")).then_some(()))
            .context("Start a partial transfer before cancellation")?;
        let started = Instant::now();
        drop(interrupted);
        assert!(started.elapsed() < Duration::from_secs(2));
        wait_for(|| (!JOB_RESERVED.load(Ordering::Acquire)).then_some(()))?;
        assert!(take_request().is_none());
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }
}
