use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, ensure};

use crate::ubuntu_display::stop_on_parent_death;

pub(crate) const PACKAGES: &[&str] = &["pulseaudio", "pulseaudio-utils", "libasound2-plugins"];

const PIPEWIRE: &str = "/usr/bin/pw-play";
const PULSE: &str = "/usr/bin/paplay";
const PIPEWIRE_RECORD: &str = "/usr/bin/pw-record";
const PULSE_RECORD: &str = "/usr/bin/parec";
pub(crate) const MICROPHONE_SOURCE: &str = "archdeb_microphone";

// This server runs as the guest application user inside the private display
// directory. A user-approved session also gets a separate microphone source.
pub(crate) const GUEST_SERVER: &str = r#"
set -eu
umask 077
dir=$1
input=${2:-}
unset PULSE_SERVER PULSE_SINK PULSE_SOURCE
export PULSE_RUNTIME_PATH="$dir/pulse-runtime"
/usr/bin/mkdir -p -- "$PULSE_RUNTIME_PATH"
/usr/bin/cat > "$dir/alsa.conf" <<'EOF'
</usr/share/alsa/alsa.conf>
pcm.!default { type pulse }
ctl.!default { type pulse }
EOF
/usr/bin/cat > "$dir/audio.pa" <<EOF
.fail
load-module module-null-sink sink_name=archdeb format=s16le rate=48000 channels=2
load-module module-native-protocol-unix socket=$dir/pulse.sock auth-anonymous=1
set-default-sink archdeb
EOF
if [ "$input" = microphone ]; then
    /usr/bin/cat >> "$dir/audio.pa" <<'EOF'
load-module module-null-sink sink_name=archdeb_mic_feed format=s16le rate=48000 channels=1 channel_map=mono
load-module module-remap-source master=archdeb_mic_feed.monitor source_name=archdeb_microphone source_properties=device.description=Arch_Microphone channels=1 channel_map=mono master_channel_map=mono remix=no
set-default-source archdeb_microphone
EOF
fi
exec /usr/bin/pulseaudio --daemonize=no --exit-idle-time=-1 --log-target=stderr \
    --high-priority=no --realtime=no --disable-shm=yes --disallow-module-loading=yes \
    -n --file="$dir/audio.pa"
"#;

pub(crate) fn pulse_server(directory: &str) -> String {
    format!("unix:{directory}/pulse.sock")
}

pub(crate) fn alsa_config(directory: &str) -> String {
    format!("{directory}/alsa.conf")
}

pub(crate) fn capture_args(directory: &str) -> Vec<String> {
    vec![
        "/usr/bin/parec".into(),
        format!("--server={}", pulse_server(directory)),
        "--device=archdeb.monitor".into(),
        "--raw".into(),
        "--format=s16le".into(),
        "--rate=48000".into(),
        "--channels=2".into(),
        "--latency-msec=50".into(),
    ]
}

pub(crate) fn microphone_feed_args(directory: &str) -> Vec<String> {
    vec![
        "/usr/bin/pacat".into(),
        format!("--server={}", pulse_server(directory)),
        "--playback".into(),
        "--device=archdeb_mic_feed".into(),
        "--raw".into(),
        "--format=s16le".into(),
        "--rate=48000".into(),
        "--channels=1".into(),
        "--channel-map=mono".into(),
        "--latency-msec=80".into(),
    ]
}

pub(crate) enum Player {
    PipeWire,
    PulseAudio,
    #[cfg(test)]
    Recorder(PathBuf),
}

pub(crate) fn player() -> Option<Player> {
    #[cfg(test)]
    if let Some(path) = env::var_os("ARCH_DEB_TEST_UBUNTU_AUDIO_PLAYER").map(PathBuf::from)
        && path.is_absolute()
        && executable(&path)
    {
        return Some(Player::Recorder(path));
    }

    if executable(Path::new(PIPEWIRE)) && pipewire_session() {
        return Some(Player::PipeWire);
    }
    (executable(Path::new(PULSE)) && pulse_session()).then_some(Player::PulseAudio)
}

fn pipewire_session() -> bool {
    let remote = env::var_os("PIPEWIRE_REMOTE")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("pipewire-0"), PathBuf::from);
    if remote.is_absolute() {
        Some(remote)
    } else {
        runtime_directory("PIPEWIRE_RUNTIME_DIR")
            .or_else(|| runtime_directory("XDG_RUNTIME_DIR"))
            .map(|directory| directory.join(remote))
    }
    .is_some_and(is_socket)
}

fn pulse_session() -> bool {
    let pulse = runtime_directory("XDG_RUNTIME_DIR")
        .is_some_and(|directory| is_socket(directory.join("pulse/native")));
    let server = env::var_os("PULSE_SERVER").is_some_and(|value| !value.is_empty());
    pulse || server
}

pub(crate) fn microphone_command() -> Option<Command> {
    if executable(Path::new(PULSE_RECORD)) && pulse_session() {
        let mut command = Command::new(PULSE_RECORD);
        command.args([
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=1",
            "--channel-map=mono",
            "--latency-msec=80",
            "--client-name=Arch DEB Installer",
            "--stream-name=Ubuntu app microphone",
        ]);
        return Some(command);
    }
    if executable(Path::new(PIPEWIRE_RECORD)) && pipewire_session() {
        let mut command = Command::new(PIPEWIRE_RECORD);
        command.args([
            "--raw",
            "--format=s16",
            "--rate=48000",
            "--channels=1",
            "--channel-map=MONO",
            "--latency=80ms",
            "--media-category=Capture",
            "--media-role=Communication",
            "--properties={\"media.name\":\"Ubuntu app microphone\",\"node.dont-reconnect\":true}",
            "-",
        ]);
        return Some(command);
    }
    None
}

fn runtime_directory(variable: &str) -> Option<PathBuf> {
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|directory| directory.is_absolute())
}

fn is_socket(path: PathBuf) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

fn executable(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

impl Player {
    fn command(self) -> Command {
        match self {
            Self::PipeWire => {
                let mut output = Command::new(PIPEWIRE);
                output.args([
                    "--raw",
                    "--format=s16",
                    "--rate=48000",
                    "--channels=2",
                    "--latency=80ms",
                    "--properties={\"media.name\":\"Ubuntu app audio\"}",
                    "-",
                ]);
                output
            }
            Self::PulseAudio => {
                let mut output = Command::new(PULSE);
                output.args([
                    "--raw",
                    "--format=s16le",
                    "--rate=48000",
                    "--channels=2",
                    "--latency-msec=80",
                    "--client-name=Arch DEB Installer",
                    "--stream-name=Ubuntu app audio",
                ]);
                output
            }
            #[cfg(test)]
            Self::Recorder(path) => Command::new(path),
        }
    }
}

struct PcmRelay {
    recording: Child,
    output: Child,
}

impl PcmRelay {
    fn connect(mut capture: Command, mut consumer: Command) -> Result<Self> {
        let mut recording = capture
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Start audio capture")?;
        let Some(stream) = recording.stdout.take() else {
            stop(&mut recording);
            anyhow::bail!("Audio capture did not open its output stream.");
        };
        let output = consumer
            .stdin(Stdio::from(stream))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match output {
            Ok(output) => {
                let mut relay = Self { recording, output };
                thread::sleep(Duration::from_millis(75));
                ensure!(
                    relay.is_running()?,
                    "Audio capture or playback ended before the stream started."
                );
                Ok(relay)
            }
            Err(error) => {
                stop(&mut recording);
                Err(error).context("Start the receiving audio stream")
            }
        }
    }

    fn is_running(&mut self) -> io::Result<bool> {
        Ok(self.recording.try_wait()?.is_none() && self.output.try_wait()?.is_none())
    }
}

impl Drop for PcmRelay {
    fn drop(&mut self) {
        stop(&mut self.recording);
        stop(&mut self.output);
    }
}

pub(crate) struct Playback {
    _relay: PcmRelay,
}

impl Playback {
    pub(crate) fn open(player: Player, capture: Command) -> Result<Self> {
        Ok(Self {
            _relay: PcmRelay::connect(capture, player.command())?,
        })
    }
}

pub(crate) struct Microphone {
    end: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Microphone {
    pub(crate) fn open(mut capture: Command, mut receiver: Command) -> Result<Self> {
        let (end, window_open) = mpsc::channel();
        let (ready, startup) = mpsc::sync_channel(0);
        let thread = thread::Builder::new()
            .name("ubuntu-microphone".into())
            .spawn(move || {
                // This thread outlives both child processes. Linux delivers the
                // parent-death signal even if the installer exits without Drop.
                stop_on_parent_death(&mut capture);
                stop_on_parent_death(&mut receiver);
                let mut relay = match PcmRelay::connect(capture, receiver) {
                    Ok(relay) => relay,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return;
                }
                while window_open.recv_timeout(Duration::from_millis(50))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    if !relay.is_running().unwrap_or(false) {
                        break;
                    }
                }
            })
            .context("Start the private Ubuntu microphone relay")?;
        let microphone = Self {
            end,
            thread: Some(thread),
        };
        startup.recv().context("Read microphone relay startup")??;
        Ok(microphone)
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = self.end.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}
