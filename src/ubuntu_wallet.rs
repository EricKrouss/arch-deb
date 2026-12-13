use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use gtk::gio::prelude::DBusProxyExt;
use gtk::glib::variant::{FromVariant, ToVariant};
use gtk::{gio, glib};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{Release, State, keyring_unlock::MAX_PASSPHRASE_BYTES, saved_container_id};

const BINDING: &str = "desktop-wallet.json";
const APP: &str = "Arch DEB Installer";
const SERVICE: &str = "org.archdeb.UbuntuKeyring";

pub(crate) struct WalletPassword(String);

impl WalletPassword {
    pub(crate) fn new(password: String) -> Result<Self> {
        let password = Self(password);
        ensure!(
            (1..=MAX_PASSPHRASE_BYTES).contains(&password.0.len())
                && !password.0.contains(['\0', '\n', '\r']),
            "Enter the Ubuntu keyring password using one line of text."
        );
        Ok(password)
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl Drop for WalletPassword {
    fn drop(&mut self) {
        let size = self.0.len();
        // Zero bytes are valid UTF-8 and the allocation is still owned here.
        unsafe { libc::explicit_bzero(self.0.as_mut_vec().as_mut_ptr().cast(), size) };
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Provider {
    KWallet,
    SecretService,
}

impl Provider {
    fn available(self) -> bool {
        Path::new(match self {
            Self::KWallet => "/usr/bin/kwalletd6",
            Self::SecretService => "/usr/bin/secret-tool",
        })
        .is_file()
    }

    fn current() -> Option<Self> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("KDE"))
            && Self::KWallet.available()
        {
            Some(Self::KWallet)
        } else {
            Self::SecretService
                .available()
                .then_some(Self::SecretService)
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Binding {
    provider: Provider,
    id: String,
}

pub(crate) fn wallet_available() -> bool {
    Provider::current().is_some()
}

pub(crate) fn remember_wallet(release: Release, password: WalletPassword) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    ensure!(
        saved_container_id(&state.directory().join("container"))?.is_some(),
        "This Ubuntu environment has not been installed."
    );
    let original = read_binding(&state)?;
    match original {
        Some(binding) => binding.store(release, &password)?,
        None => {
            let provider = Provider::current().context("No desktop wallet is available.")?;
            let mut random = [0; 16];
            File::open("/dev/urandom")?.read_exact(&mut random)?;
            let id = random.iter().map(|byte| format!("{byte:02x}")).collect();
            let binding = Binding { provider, id };
            binding.store(release, &password)?;
            if let Err(error) = save_binding(&state, &binding) {
                if binding.clear().is_err() {
                    return Err(error.context(
                        "The wallet item was saved, but Arch DEB could not record or remove it.",
                    ));
                }
                return Err(error);
            }
        }
    }
    Ok(format!(
        "Saved the {release} keyring password in your desktop wallet. Arch DEB will try it when you open a new Ubuntu window."
    ))
}

pub(crate) fn forget_wallet(release: Release) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    let Some(binding) = read_binding(&state)? else {
        return Ok(format!("No saved desktop wallet unlock for {release}."));
    };
    binding.clear()?;
    fs::remove_file(state.directory().join(BINDING))?;
    File::open(state.directory())?.sync_all()?;
    Ok(format!("Forgot the desktop wallet unlock for {release}."))
}

pub(super) fn read_binding(state: &State) -> Result<Option<Binding>> {
    let file = match File::open(state.directory().join(BINDING)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Read the Ubuntu desktop wallet link"),
    };
    let mut contents = Vec::new();
    file.take(513).read_to_end(&mut contents)?;
    ensure!(contents.len() <= 512, "Invalid Ubuntu desktop wallet link.");
    let binding: Binding =
        serde_json::from_slice(&contents).context("Read the Ubuntu desktop wallet link")?;
    ensure!(
        binding.id.len() == 32
            && binding
                .id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "Invalid Ubuntu desktop wallet identifier."
    );
    Ok(Some(binding))
}

fn save_binding(state: &State, binding: &Binding) -> Result<()> {
    let mut file = NamedTempFile::new_in(state.directory())?;
    serde_json::to_writer(&mut file, binding)?;
    file.as_file().sync_all()?;
    file.persist(state.directory().join(BINDING))?;
    File::open(state.directory())?.sync_all()?;
    Ok(())
}

impl Binding {
    pub(super) fn read(&self) -> Result<Option<WalletPassword>> {
        self.require_provider()?;
        let value = match self.provider {
            Provider::KWallet => {
                let wallet = KWallet::new()?;
                if wallet.missing(&self.id)? {
                    return Ok(None);
                }
                wallet
                    .open(false)?
                    .call("readPassword", Some(&(APP, &self.id, APP)))?
            }
            Provider::SecretService => {
                let mut result = self.secret_tool("lookup", None, None)?;
                if secret_tool_item_missing(&result) {
                    return Ok(None);
                }
                ensure!(
                    result.status.success(),
                    "Could not read the desktop wallet item."
                );
                if result.stdout.last() == Some(&b'\n') {
                    result.stdout.pop();
                }
                String::from_utf8(result.stdout)
                    .map_err(|_| anyhow::anyhow!("Invalid desktop wallet password encoding."))?
            }
        };
        Ok(Some(WalletPassword::new(value)?))
    }

    fn store(&self, release: Release, password: &WalletPassword) -> Result<()> {
        self.require_provider()?;
        match self.provider {
            Provider::KWallet => {
                let label = format!("{release} unlock");
                let window = format!("{APP} · {label}");
                let wallet = KWallet::new()?.open(true)?;
                let exists: bool = wallet.call("hasFolder", Some(&(APP, APP)))?;
                if !exists {
                    let created: bool = wallet.call("createFolder", Some(&(APP, APP)))?;
                    ensure!(created, "Could not create the Arch DEB folder in KWallet.");
                }
                let result: i32 =
                    wallet.call("writePassword", Some(&(APP, &self.id, &password.0, APP)))?;
                ensure!(
                    result == 0,
                    "Could not save the {window} password in KWallet."
                );
            }
            Provider::SecretService => {
                let label = format!("{APP} · {release} unlock");
                let result = self.secret_tool("store", Some(&label), Some(password))?;
                ensure!(
                    result.status.success(),
                    "Could not save the desktop wallet item."
                );
            }
        }
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        self.require_provider()?;
        match self.provider {
            Provider::KWallet => {
                let wallet = KWallet::new()?;
                if !wallet.missing(&self.id)? {
                    let result: i32 = wallet
                        .open(false)?
                        .call("removeEntry", Some(&(APP, &self.id, APP)))?;
                    ensure!(
                        result == 0,
                        "Could not remove the Arch DEB item from KWallet."
                    );
                }
            }
            Provider::SecretService => {
                let result = self.secret_tool("clear", None, None)?;
                ensure!(
                    result.status.success() || secret_tool_item_missing(&result),
                    "Could not remove the desktop wallet item."
                );
            }
        }
        Ok(())
    }

    fn require_provider(&self) -> Result<()> {
        ensure!(
            self.provider.available(),
            "The saved desktop wallet provider is unavailable."
        );
        Ok(())
    }

    fn secret_tool(
        &self,
        action: &str,
        label: Option<&str>,
        password: Option<&WalletPassword>,
    ) -> Result<Output> {
        let mut command = Command::new("/usr/bin/timeout");
        command.env_remove("G_DBUS_DEBUG");
        command.env_remove("G_MESSAGES_DEBUG");
        command.args(["--kill-after=2s", "60s", "/usr/bin/secret-tool", action]);
        if let Some(label) = label {
            command.arg("--label").arg(label);
        }
        let mut child = command
            .args(["application", SERVICE, "workspace", &self.id])
            .stdin(if password.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(if action == "lookup" {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped())
            .spawn()
            .context("Open the desktop wallet helper")?;
        let written = if let Some(password) = password {
            child
                .stdin
                .take()
                .context("Open the password pipe")?
                .write_all(password.as_bytes())
        } else {
            Ok(())
        };
        let result = child
            .wait_with_output()
            .context("Read the desktop wallet response")?;
        written.context("Send the Ubuntu keyring password to the desktop wallet")?;
        Ok(result)
    }
}

fn secret_tool_item_missing(result: &Output) -> bool {
    result.status.code() == Some(1) && result.stdout.is_empty() && result.stderr.is_empty()
}

struct KWallet {
    proxy: gio::DBusProxy,
    wallet: String,
}

impl KWallet {
    fn new() -> Result<Self> {
        ensure!(
            std::env::var_os("G_DBUS_DEBUG").is_none_or(|value| value.is_empty()),
            "Close D-Bus debugging before using KWallet."
        );
        let proxy = gio::DBusProxy::for_bus_sync(
            gio::BusType::Session,
            gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES,
            None::<&gio::DBusInterfaceInfo>,
            "org.kde.kwalletd6",
            "/modules/kwalletd6",
            "org.kde.KWallet",
            gio::Cancellable::NONE,
        )
        .map_err(|_| anyhow::anyhow!("Could not connect to KWallet."))?;
        let wallet: String = kwallet_call(&proxy, "localWallet", None, 2_000)?;
        ensure!(!wallet.is_empty(), "KWallet did not report a local wallet.");
        Ok(Self { proxy, wallet })
    }

    fn missing(&self, id: &str) -> Result<bool> {
        kwallet_call(
            &self.proxy,
            "keyDoesNotExist",
            Some(&(&self.wallet, APP, id).to_variant()),
            2_000,
        )
    }

    fn open(self, retry_new_wallet: bool) -> Result<OpenWallet> {
        let creating = retry_new_wallet && self.is_listed().is_ok_and(|listed| !listed);
        let mut handle = self.request_access()?;
        if handle < 0 && creating {
            // KWallet can create a wallet before its collection list refreshes.
            // Retry once only after it reports the wallet that was just created.
            let deadline = Instant::now() + Duration::from_secs(7);
            while Instant::now() < deadline {
                match self.is_listed() {
                    Ok(true) => {
                        handle = self.request_access()?;
                        break;
                    }
                    Ok(false) => thread::sleep(Duration::from_millis(200)),
                    Err(_) => break,
                }
            }
        }
        ensure!(
            handle >= 0,
            "KWallet did not grant access. If you just set up KWallet, choose Remember keyring unlock again."
        );
        Ok(OpenWallet {
            proxy: self.proxy,
            handle,
        })
    }

    fn is_listed(&self) -> Result<bool> {
        let wallets: Vec<String> = kwallet_call(&self.proxy, "wallets", None, 2_000)?;
        Ok(wallets.contains(&self.wallet))
    }

    fn request_access(&self) -> Result<i32> {
        kwallet_call(
            &self.proxy,
            "open",
            Some(&(&self.wallet, 0_i64, APP).to_variant()),
            60_000,
        )
    }
}

struct OpenWallet {
    proxy: gio::DBusProxy,
    handle: i32,
}

impl OpenWallet {
    fn call<T: FromVariant>(&self, method: &str, args: Option<&impl ToVariant>) -> Result<T> {
        let mut tuple = vec![self.handle.to_variant()];
        if let Some(args) = args {
            tuple.extend(args.to_variant().iter());
        }
        kwallet_call(
            &self.proxy,
            method,
            Some(&glib::Variant::tuple_from_iter(tuple)),
            4_000,
        )
    }
}

impl Drop for OpenWallet {
    fn drop(&mut self) {
        let _ = kwallet_call::<i32>(
            &self.proxy,
            "close",
            Some(&(self.handle, false, APP).to_variant()),
            1_000,
        );
    }
}

fn kwallet_call<T: FromVariant>(
    proxy: &gio::DBusProxy,
    method: &str,
    args: Option<&glib::Variant>,
    timeout: i32,
) -> Result<T> {
    proxy
        .call_sync(
            method,
            args,
            gio::DBusCallFlags::NONE,
            timeout,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|value| value.get::<(T,)>().map(|(result,)| result))
        .with_context(|| format!("KWallet could not complete the {method} request."))
}
