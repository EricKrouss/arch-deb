use std::io::{ErrorKind, Result as IoResult};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use crate::ubuntu_display::stop_on_parent_death;
use crate::ubuntu_release::Release;

const MAX_CONNECTIONS: usize = 16;
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const CLOSE_GRACE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ServicePort {
    pub(crate) release: Release,
    pub(crate) local_port: u16,
    pub(crate) ubuntu_port: u16,
}

static FORWARDS: Mutex<Vec<Forward>> = Mutex::new(Vec::new());

pub(crate) fn open(
    release: Release,
    local_port: u16,
    ubuntu_port: u16,
    receiver: impl Fn() -> Command + Send + 'static,
) -> Result<ServicePort> {
    ensure!(
        ubuntu_port != 0,
        "Choose a TCP port from 1 to 65535 in Ubuntu."
    );
    let mut forwards = forwards();
    forwards.retain(|forward| !forward.is_finished());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, local_port))
        .context("Open a local TCP port for Ubuntu")?;
    listener.set_nonblocking(true)?;
    let port = ServicePort {
        release,
        local_port: listener.local_addr()?.port(),
        ubuntu_port,
    };
    let (stop, stopped) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("ubuntu-service-port".into())
        .spawn(move || forward_connections(listener, &receiver, &stopped))
        .context("Start the Ubuntu service port")?;
    forwards.push(Forward {
        port,
        stop,
        worker: Some(worker),
    });
    Ok(port)
}

pub(crate) fn list(release: Release) -> Vec<ServicePort> {
    let mut ports: Vec<_> = forwards()
        .iter()
        .filter(|forward| forward.port.release == release && !forward.is_finished())
        .map(|forward| forward.port)
        .collect();
    ports.sort_unstable_by_key(|port| port.local_port);
    ports
}

pub(crate) fn close(release: Release, local_port: u16) -> Result<()> {
    let forward = {
        let mut active = forwards();
        let index = active
            .iter()
            .position(|forward| {
                forward.port.release == release && forward.port.local_port == local_port
            })
            .context("This Ubuntu service port is already closed.")?;
        active.remove(index)
    };
    drop(forward);
    Ok(())
}

pub(crate) fn close_release(release: Release) {
    let closing = {
        let mut active = forwards();
        let (closing, remaining): (Vec<_>, Vec<_>) = std::mem::take(&mut *active)
            .into_iter()
            .partition(|forward| forward.port.release == release);
        *active = remaining;
        closing
    };
    stop_forwards(closing);
}

pub(crate) fn close_all() {
    let closing = std::mem::take(&mut *forwards());
    stop_forwards(closing);
}

fn forwards() -> MutexGuard<'static, Vec<Forward>> {
    FORWARDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn stop_forwards(closing: Vec<Forward>) {
    for forward in &closing {
        forward.stop();
    }
    // Signal each listener before waiting for the first one to finish.
    drop(closing);
}

struct Forward {
    port: ServicePort,
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Forward {
    fn is_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
    }

    fn stop(&self) {
        let _ = self.stop.send(());
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn forward_connections(
    listener: TcpListener,
    receiver: &impl Fn() -> Command,
    stopped: &mpsc::Receiver<()>,
) {
    let mut connections = Vec::with_capacity(MAX_CONNECTIONS);
    'listening: loop {
        reap(&mut connections);
        // Limit each accept pass so a busy port cannot prevent shutdown.
        for _ in 0..MAX_CONNECTIONS {
            if stopped.try_recv() != Err(mpsc::TryRecvError::Empty) {
                break 'listening;
            }
            match listener.accept() {
                Ok((stream, _)) if connections.len() < MAX_CONNECTIONS => {
                    if let Ok(connection) = Connection::open(stream, receiver()) {
                        connections.push(connection);
                    }
                }
                Ok((stream, _)) => drop(stream),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if stopped.recv_timeout(POLL_INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout) {
            break;
        }
    }
    drop(listener);
    for connection in &connections {
        connection.disconnect();
    }
    // Give the relay an opportunity to observe EOF on stdin and shut down its
    // guest connection before forcefully terminating the host relay process.
    let until = Instant::now() + CLOSE_GRACE;
    while !connections.is_empty() && Instant::now() < until {
        reap(&mut connections);
        if !connections.is_empty() {
            thread::sleep(POLL_INTERVAL);
        }
    }
}

fn reap(connections: &mut Vec<Connection>) {
    connections.retain_mut(|connection| matches!(connection.child.try_wait(), Ok(None)));
}

struct Connection {
    stream: TcpStream,
    child: Child,
}

impl Connection {
    fn open(stream: TcpStream, mut command: Command) -> IoResult<Self> {
        let input = OwnedFd::from(stream.try_clone()?);
        let output = OwnedFd::from(stream.try_clone()?);
        // The socket remains duplex when its peer shuts down its write half.
        // The child can finish sending the response after observing that EOF.
        stop_on_parent_death(&mut command);
        let child = command
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output))
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { stream, child })
    }

    fn disconnect(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            self.disconnect();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::Path;

    use super::*;

    fn client(port: ServicePort) -> IoResult<TcpStream> {
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, port.local_port))?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        client.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(client)
    }

    #[test]
    fn forwards_parallel_loopback_streams_and_closes_owned_children() -> Result<()> {
        let port = open(Release::Noble, 0, 8080, || {
            let mut command = Command::new("/bin/sh");
            command.args(["-ec", "printf '%s\\n' \"$$\"; exec /usr/bin/cat"]);
            command
        })?;
        assert_ne!(port.local_port, 0);
        assert_eq!(list(Release::Noble), [port]);
        assert!(list(Release::Jammy).is_empty());
        assert!(close(Release::Jammy, port.local_port).is_err());
        let same_number = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 2), port.local_port))?;
        drop(same_number);

        let mut first = BufReader::new(client(port)?);
        let mut second = BufReader::new(client(port)?);
        let mut first_pid = String::new();
        let mut second_pid = String::new();
        first.read_line(&mut first_pid)?;
        second.read_line(&mut second_pid)?;
        let first_pid: u32 = first_pid.trim().parse()?;
        let second_pid: u32 = second_pid.trim().parse()?;
        assert_ne!(first_pid, second_pid);
        first.get_mut().write_all(b"first client\n")?;
        second.get_mut().write_all(b"second client\n")?;
        for (stream, expected) in [
            (&mut first, "first client\n"),
            (&mut second, "second client\n"),
        ] {
            let mut line = String::new();
            stream.read_line(&mut line)?;
            assert_eq!(line, expected);
        }

        // The server can still respond after a client completes its write half.
        first.get_mut().write_all(b"before EOF\n")?;
        first.get_ref().shutdown(Shutdown::Write)?;
        let mut rest = String::new();
        first.read_to_string(&mut rest)?;
        assert_eq!(rest, "before EOF\n");

        close(Release::Noble, port.local_port)?;
        assert!(list(Release::Noble).is_empty());
        assert!(client(port).is_err());
        assert_eq!(second.read(&mut [0])?, 0);
        for pid in [first_pid, second_pid] {
            assert!(!Path::new(&format!("/proc/{pid}")).exists());
        }
        Ok(())
    }

    #[test]
    fn receives_a_reply_written_only_after_the_client_eof() -> Result<()> {
        let port = open(Release::Resolute, 0, 9090, || {
            let mut command = Command::new("/bin/sh");
            command.args([
                "-ec",
                "request=$(/usr/bin/cat); printf 'reply: %s\\n' \"$request\"",
            ]);
            command
        })?;
        let stubborn = open(Release::Resolute, 0, 9091, || {
            let mut command = Command::new("/bin/sh");
            command.args(["-ec", "printf '%s\\n' \"$$\"; exec /usr/bin/sleep 30"]);
            command
        })?;
        let idle = open(Release::Resolute, 0, 9092, || {
            Command::new("/usr/bin/false")
        })?;
        let mut waiting = BufReader::new(client(stubborn)?);
        let mut stubborn_pid = String::new();
        waiting.read_line(&mut stubborn_pid)?;
        let stubborn_pid: u32 = stubborn_pid.trim().parse()?;

        let reply = (|| -> Result<()> {
            let mut stream = client(port)?;
            stream.write_all(b"complete request")?;
            stream.shutdown(Shutdown::Write)?;
            let mut reply = String::new();
            stream.read_to_string(&mut reply)?;
            assert_eq!(reply, "reply: complete request\n");
            Ok(())
        })();
        close_release(Release::Resolute);
        assert!(list(Release::Resolute).is_empty());
        for port in [port, stubborn, idle] {
            assert!(client(port).is_err());
        }
        assert_eq!(waiting.read(&mut [0])?, 0);
        assert!(!Path::new(&format!("/proc/{stubborn_pid}")).exists());
        reply
    }
}
