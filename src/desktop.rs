use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    Arc,
    mpsc::{self, TryRecvError},
};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gtk::prelude::*;
use gtk::{gio, glib};

use crate::local_deb::{
    self, DiscoveredFeed, FeedDiscovery, Identity, InstalledApps, Review, UbuntuPayloadFallback,
    Update, UpdateCheck,
};
use crate::native_menu;
use crate::publisher_catalog::MozillaApp;
use crate::publisher_feed::{self, Source};
use crate::publisher_updates::{self, InstalledPublisher};
use crate::ubuntu::{
    self, Configuration, InstallOptions, PublisherDependencies, PublisherSourceApproval,
};
use crate::ubuntu_apt_plan::{Downgrade, DowngradeCancelled, Removal, RemovalCancelled};
use crate::ubuntu_browser::{self, BrowserRequest};
use crate::ubuntu_display::{SessionKind, SessionPreference};
use crate::ubuntu_files::{Document, DocumentKind};
use crate::ubuntu_menu::{self, AppLink, Target as UbuntuMenuTarget};
use crate::ubuntu_ports::{self, ServicePort};
use crate::ubuntu_print_relay::{self, PrintRequest};
use crate::ubuntu_release::{Architecture, Release, ReleaseHint};
use crate::ubuntu_repository_hints::RepositoryHint;
use crate::update_overview::{self, Entry as UpdateEntry, ResultStatus, Target as UpdateTarget};
use crate::vscode::{self, DesktopAction, DesktopReview, DesktopStatus};

const APP_ID: &str = "org.archdeb.Installer";
const MAX_QUEUED_UBUNTU_LAUNCHES: usize = 32;

pub(crate) fn run_files(root: Option<PathBuf>, files: Vec<PathBuf>) -> Result<()> {
    ensure!(
        root.is_none() || files.len() <= 1,
        "Choose a single file when using an alternate Arch root."
    );
    run_request(root, file_request(files))
}

pub(crate) fn run_update(root: Option<PathBuf>) -> Result<()> {
    run_request(root, Some(Request::CheckUpdates))
}

pub(crate) fn run_native_uninstall(target: native_menu::Target) -> Result<()> {
    run_request(None, Some(Request::RemoveFromNativeMenu(target)))
}

pub(crate) fn run_ubuntu_launcher(target: UbuntuMenuTarget, files: Vec<PathBuf>) -> Result<()> {
    run_request(
        None,
        Some(Request::LaunchFromUbuntuMenu(
            target,
            UbuntuMenuInput::Files(files),
        )),
    )
}

pub(crate) fn run_ubuntu_link(target: UbuntuMenuTarget, link: AppLink) -> Result<()> {
    run_request(
        None,
        Some(Request::LaunchFromUbuntuMenu(
            target,
            UbuntuMenuInput::Link(link),
        )),
    )
}

pub(crate) fn run_ubuntu_action(target: UbuntuMenuTarget, action: String) -> Result<()> {
    run_request(
        None,
        Some(Request::LaunchFromUbuntuMenu(
            target,
            UbuntuMenuInput::Action(action),
        )),
    )
}

pub(crate) fn run_ubuntu_uninstall(target: UbuntuMenuTarget) -> Result<()> {
    run_request(None, Some(Request::RemoveFromUbuntuMenu(target)))
}

pub(crate) fn run_ubuntu_code_update(release: Release) -> Result<()> {
    run_request(None, Some(Request::CheckUbuntuCodeUpdate(release)))
}

fn run_request(root: Option<PathBuf>, request: Option<Request>) -> Result<()> {
    let mut flags = gio::ApplicationFlags::HANDLES_OPEN;
    if root.is_some() {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }

    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(flags)
        .build();
    let view = Rc::new(RefCell::new(None::<Rc<View>>));

    {
        let view = view.clone();
        let root = root.clone();
        app.connect_activate(move |app| {
            present(app, &view, root.as_deref(), None);
        });
    }
    {
        let view = view.clone();
        app.connect_open(move |app, files, _| {
            if root.is_none()
                && let [file] = files
                && let Some(release) = ubuntu::vscode_arch_update_release(&file.uri())
            {
                present(
                    app,
                    &view,
                    None,
                    Some(Request::CheckUbuntuCodeUpdate(release)),
                );
                return;
            }
            let request = match files {
                [file] if file.uri().as_str() == vscode::UPDATE_URI => Some(Request::CheckUpdates),
                [launcher, remaining @ ..]
                    if launcher.uri().starts_with(native_menu::URI_PREFIX) =>
                {
                    let target = if root.is_none() && remaining.is_empty() {
                        native_menu::Target::from_uri(&launcher.uri()).ok()
                    } else {
                        None
                    };
                    Some(target.map_or_else(
                        || {
                            Request::NativeMenuError(
                                "Could not read the native app uninstall request.".into(),
                            )
                        },
                        Request::RemoveFromNativeMenu,
                    ))
                }
                [launcher, remaining @ ..]
                    if launcher
                        .uri()
                        .starts_with(ubuntu_menu::UNINSTALL_URI_PREFIX) =>
                {
                    let target = if root.is_none() && remaining.is_empty() {
                        UbuntuMenuTarget::from_uninstall_uri(&launcher.uri()).ok()
                    } else {
                        None
                    };
                    Some(target.map_or_else(
                        || {
                            Request::UbuntuMenuError(
                                "Could not read the Ubuntu uninstall request.".into(),
                            )
                        },
                        Request::RemoveFromUbuntuMenu,
                    ))
                }
                [launcher, remaining @ ..]
                    if launcher.uri().starts_with(ubuntu_menu::ACTION_URI_PREFIX) =>
                {
                    let request = if root.is_none() && remaining.is_empty() {
                        UbuntuMenuTarget::from_action_uri(&launcher.uri())
                            .map(|(target, action)| {
                                Request::LaunchFromUbuntuMenu(
                                    target,
                                    UbuntuMenuInput::Action(action),
                                )
                            })
                            .ok()
                    } else {
                        None
                    };
                    Some(request.unwrap_or_else(|| {
                        Request::UbuntuMenuError("Could not read the Ubuntu menu action.".into())
                    }))
                }
                [launcher, remaining @ ..]
                    if launcher.uri().starts_with(ubuntu_menu::LINK_URI_PREFIX) =>
                {
                    let request = if root.is_none() && remaining.is_empty() {
                        UbuntuMenuTarget::from_link_uri(&launcher.uri())
                            .map(|(target, link)| {
                                Request::LaunchFromUbuntuMenu(target, UbuntuMenuInput::Link(link))
                            })
                            .ok()
                    } else {
                        None
                    };
                    Some(request.unwrap_or_else(|| {
                        Request::UbuntuMenuError(
                            "Could not read the Ubuntu application link.".into(),
                        )
                    }))
                }
                [launcher, files @ ..] if launcher.uri().starts_with(ubuntu_menu::URI_PREFIX) => {
                    let request: Result<Request> = (|| {
                        ensure!(
                            root.is_none(),
                            "Ubuntu launchers require the normal desktop installer."
                        );
                        let target = UbuntuMenuTarget::from_uri(&launcher.uri())?;
                        let files = files
                            .iter()
                            .map(|file| {
                                file.path()
                                    .filter(|path| file.is_native() && path.is_absolute())
                                    .context("Ubuntu applications can open only local Arch files.")
                            })
                            .collect::<Result<Vec<_>>>()?;
                        Ok(Request::LaunchFromUbuntuMenu(
                            target,
                            UbuntuMenuInput::Files(files),
                        ))
                    })();
                    Some(match request {
                        Ok(request) => request,
                        Err(error) => Request::UbuntuMenuError(format!("{error:#}")),
                    })
                }
                [file] => file.path().map(Request::OpenFile),
                _ if root.is_none() => files
                    .iter()
                    .map(gio::File::path)
                    .collect::<Option<Vec<_>>>()
                    .and_then(file_request),
                _ => None,
            };
            if let Some(request) = request {
                present(app, &view, root.as_deref(), Some(request));
            } else {
                let current = present(app, &view, root.as_deref(), None);
                current.show_message("Choose a local .deb file.", true);
            }
        });
    }
    app.connect_shutdown(move |_| {
        if let Some(view) = view.borrow_mut().take() {
            let prompt = view.ubuntu_browser_prompt.borrow_mut().take();
            if let Some(prompt) = prompt {
                prompt.cancel.cancel();
            }
            if let Some(dialog) = view.respond_to_ubuntu_transaction(false) {
                dialog.destroy();
            }
        }
    });

    let mut arguments = vec!["arch-deb".to_owned()];
    if let Some(request) = request {
        // GApplication forwards URIs to an existing window. Local file URIs
        // preserve paths containing spaces or non-UTF-8 bytes.
        match request {
            Request::OpenFile(path) => arguments.push(gio::File::for_path(path).uri().to_string()),
            Request::OpenUbuntu(paths) => arguments.extend(
                paths
                    .into_iter()
                    .map(|path| gio::File::for_path(path).uri().to_string()),
            ),
            Request::CheckUpdates => arguments.push(vscode::UPDATE_URI.to_owned()),
            Request::CheckUbuntuCodeUpdate(release) => {
                arguments.push(ubuntu::vscode_arch_update_uri(release));
            }
            Request::LaunchFromUbuntuMenu(target, UbuntuMenuInput::Files(files)) => {
                arguments.push(target.uri());
                arguments.extend(
                    files
                        .into_iter()
                        .map(|path| gio::File::for_path(path).uri().to_string()),
                );
            }
            Request::LaunchFromUbuntuMenu(target, UbuntuMenuInput::Link(link)) => {
                arguments.push(target.link_uri(&link));
            }
            Request::LaunchFromUbuntuMenu(target, UbuntuMenuInput::Action(action)) => {
                arguments.push(target.action_uri(&action));
            }
            Request::RemoveFromUbuntuMenu(target) => arguments.push(target.uninstall_uri()),
            Request::RemoveFromNativeMenu(target) => arguments.push(target.uri()),
            Request::UbuntuMenuError(_) | Request::NativeMenuError(_) => {
                unreachable!("only forwarded launchers need this error")
            }
            Request::Refresh | Request::CheckPublisher(_) => {
                unreachable!("these requests start in the installer")
            }
        }
    }
    let status = app.run_with_args(&arguments);
    ubuntu_ports::close_all();
    ensure!(
        status == glib::ExitCode::SUCCESS,
        "desktop installer exited with status {}",
        status.get()
    );
    Ok(())
}

fn present(
    app: &gtk::Application,
    slot: &RefCell<Option<Rc<View>>>,
    root: Option<&Path>,
    request: Option<Request>,
) -> Rc<View> {
    let mut slot = slot.borrow_mut();
    let view = slot
        .get_or_insert_with(|| View::new(app, root.map(Path::to_path_buf)))
        .clone();
    drop(slot);

    if !matches!(&request, Some(Request::LaunchFromUbuntuMenu(..))) {
        view.menu_auto_hide.set(false);
        view.window.present();
    }
    if let Some(request) = request {
        view.handle_request(request);
    } else if view.initial_refresh_needed.get() {
        view.handle_request(Request::Refresh);
    }
    view
}

struct View {
    root: Option<PathBuf>,
    window: gtk::ApplicationWindow,
    state: RefCell<State>,
    product: gtk::Label,
    edition: gtk::Label,
    managed: gtk::DropDown,
    syncing_managed: Cell<bool>,
    watching_displays: Cell<bool>,
    menu_auto_hide: Cell<bool>,
    initial_refresh_needed: Cell<bool>,
    documents_dialog: RefCell<Option<Rc<DocumentsDialog>>>,
    app_links_dialog: RefCell<Option<Rc<AppLinksDialog>>>,
    service_ports_dialog: RefCell<Option<Rc<ServicePortsDialog>>>,
    user_services_dialog: RefCell<Option<Rc<UserServicesDialog>>>,
    updates_dialog: RefCell<Option<gtk::Window>>,
    ubuntu_browser_prompt: RefCell<Option<UbuntuBrowserPrompt>>,
    ubuntu_print_prompt: RefCell<Option<UbuntuPrintPrompt>>,
    ubuntu_transaction_dialog: RefCell<Option<UbuntuTransactionDialog>>,
    ubuntu_transaction_review_lifetime: Arc<()>,
    close_after_ubuntu_transaction_review: Cell<bool>,
    installed: gtk::Label,
    selected: gtk::Label,
    publisher: gtk::Label,
    source_caption: gtk::Label,
    source: gtk::Label,
    destination_caption: gtk::Label,
    destination: gtk::Label,
    notice: gtk::Label,
    spinner: gtk::Spinner,
    open: gtk::Button,
    check_updates: gtk::Button,
    backup_options: gtk::MenuButton,
    export_ubuntu_backup: gtk::Button,
    restore_ubuntu_backup: gtk::Button,
    launch: gtk::Button,
    launch_options: gtk::MenuButton,
    arch_desktop: gtk::Button,
    launch_microphone: gtk::Button,
    launch_clipboard: gtk::Button,
    launch_hardware_graphics: gtk::Button,
    remember_ubuntu_wallet: gtk::Button,
    forget_ubuntu_wallet: gtk::Button,
    ubuntu_terminal: gtk::Button,
    documents_group: gtk::Box,
    documents: gtk::Button,
    document_options: gtk::MenuButton,
    app_links: gtk::Button,
    install: gtk::Button,
    install_options: gtk::MenuButton,
    install_ubuntu: gtk::Button,
    resume_ubuntu: gtk::Button,
    services: gtk::Button,
    service_ports: gtk::Button,
    user_services: gtk::Button,
    ubuntu_publisher: gtk::Button,
    ubuntu_feed_options: gtk::MenuButton,
    add_ubuntu_feed: gtk::Button,
    reinstall_ubuntu: gtk::Button,
    reconfigure_ubuntu: gtk::Button,
    update: gtk::Button,
    native_feed_options: gtk::MenuButton,
    manage_native_feed: gtk::Button,
    remove: gtk::Button,
    remove_unused: gtk::Button,
    cleanup_options: gtk::MenuButton,
    remove_saved_configuration: gtk::Button,
}

#[derive(Default)]
struct State {
    busy: bool,
    confirming: bool,
    update_review_active: bool,
    status: Option<DesktopStatus>,
    local_installed: Vec<Identity>,
    local_publishers: BTreeMap<String, InstalledPublisher>,
    ubuntu_installed: Vec<Arc<ubuntu::Package>>,
    ubuntu_inventory_observed: bool,
    ubuntu_reinstallable: Vec<ReinstallableUbuntuPackage>,
    ubuntu_environments: Vec<Release>,
    ubuntu_service_environments: Option<Vec<ubuntu::ServiceEnvironment>>,
    ubuntu_recovery: Vec<Release>,
    last_resume_scope: Option<Release>,
    ubuntu_restart_recoveries: Vec<ubuntu::RestartRecovery>,
    selection: Selection,
    file: Option<PathBuf>,
    reviewed_code: Option<ReviewedCode>,
    reviewed_local: Option<ReviewedLocal>,
    file_feed: FileFeed,
    queued: Option<Request>,
    queued_ubuntu_launches: VecDeque<Request>,
}

#[derive(Default)]
enum FileFeed {
    #[default]
    Idle,
    Checking,
    Unknown,
    Unmatched,
    Unavailable,
    Verified(Box<DiscoveredFeed>),
    UbuntuVerified {
        publisher: String,
        repository: String,
    },
}

#[derive(Clone, Default)]
enum Selection {
    #[default]
    Overview,
    Loading,
    Code,
    Local(Identity),
    Ubuntu(Arc<ubuntu::Package>),
    UbuntuEnvironment(Release),
}

struct ReinstallableUbuntuPackage {
    release: Release,
    name: String,
    version: String,
    architecture: String,
}

impl Selection {
    fn ubuntu_release(&self) -> Option<Release> {
        match self {
            Self::Ubuntu(package) => Some(package.release),
            Self::UbuntuEnvironment(scope) => Some(*scope),
            _ => None,
        }
    }
}

fn ubuntu_package_details(package: &ubuntu::Package) -> String {
    format!("{} · {}", package.release, package.architecture)
}

fn default_ubuntu_entry_uses_terminal(package: &ubuntu::Package) -> bool {
    package
        .menu_entries
        .first()
        .is_some_and(|entry| entry.terminal)
}

#[derive(Clone, Copy)]
enum ArchDocumentKind {
    File,
    Folder,
}

impl ArchDocumentKind {
    fn accepts(self, entry: &ubuntu_menu::Entry) -> bool {
        !entry.terminal
            && entry
                .documents
                .as_ref()
                .is_some_and(|documents| match self {
                    Self::File => documents.accepts_files(),
                    Self::Folder => documents.accepts_folders(),
                })
    }

    fn entries(self, package: &ubuntu::Package) -> impl Iterator<Item = &ubuntu_menu::Entry> {
        package
            .menu_entries
            .iter()
            .filter(move |entry| self.accepts(entry))
    }
}

fn add_terminal_requirement(setup: &mut Vec<String>, package: &ubuntu::Package, terminal: bool) {
    if terminal {
        setup.push(format!(
            "This app runs in an Ubuntu terminal. APT may install the terminal package from the signed {} repositories.",
            package.release
        ));
    }
}

impl State {
    fn code_rollback_from(&self) -> Option<&str> {
        let from = self.reviewed_code.as_ref()?.native.rollback_from()?;
        (self.status.as_ref()?.version.as_deref() == Some(from)).then_some(from)
    }

    fn can_reinstall_ubuntu(&self, package: &ubuntu::Package) -> bool {
        self.ubuntu_reinstallable.iter().any(|available| {
            available.release == package.release
                && available.name == package.name
                && available.version == package.version
                && available.architecture == package.architecture
        })
    }

    fn installed_choices(&self) -> impl Iterator<Item = Selection> + '_ {
        self.status
            .as_ref()
            .filter(|status| status.version.is_some() || status.existing_provider.is_some())
            .map(|_| Selection::Code)
            .into_iter()
            .chain(self.local_installed.iter().cloned().map(Selection::Local))
            .chain(self.ubuntu_installed.iter().cloned().map(Selection::Ubuntu))
            .chain(
                self.ubuntu_environments
                    .iter()
                    .copied()
                    .map(Selection::UbuntuEnvironment),
            )
    }

    fn set_ubuntu_packages(&mut self, packages: Vec<ubuntu::Package>) {
        self.ubuntu_installed = packages.into_iter().map(Arc::new).collect();
        let Selection::Ubuntu(selected) = &self.selection else {
            return;
        };
        let release = selected.release;
        self.selection = self
            .ubuntu_installed
            .iter()
            .find(|package| {
                package.release == release
                    && package.name == selected.name
                    && package.tracking_key() == selected.tracking_key()
            })
            .cloned()
            .map(Selection::Ubuntu)
            .unwrap_or_else(|| {
                if self.ubuntu_environments.contains(&release) {
                    Selection::UbuntuEnvironment(release)
                } else {
                    Selection::Overview
                }
            });
    }

    fn mark_graphics_ready(&mut self, release: Release) {
        if !ubuntu::private_display_open(release) {
            return;
        }
        for package in self
            .ubuntu_installed
            .iter_mut()
            .filter(|package| package.release == release)
        {
            Arc::make_mut(package).graphics_ready = true;
        }
    }

    fn reviewed_ubuntu_install(&self) -> Option<&UbuntuInstallReview> {
        self.file.as_ref()?;
        match &self.selection {
            Selection::Local(identity) if managed_local(self, identity).is_none() => {
                self.reviewed_local.as_ref()?.ubuntu.as_ref()
            }
            Selection::Code
                if self.status.as_ref().is_some_and(|status| {
                    status.version.is_none() && status.existing_provider.is_none()
                }) =>
            {
                self.reviewed_code.as_ref()?.ubuntu.as_ref()
            }
            _ => None,
        }
    }

    fn reviewed_ubuntu_installation_details(&self) -> Option<String> {
        let review = self.reviewed_ubuntu_install()?;
        if review.application_releases.is_empty() {
            return None;
        }
        let key = review.review.identities.first()?.tracking_key();
        Some(
            review
                .application_releases
                .iter()
                .map(|release| {
                    let installed = self
                        .ubuntu_inventory_observed
                        .then(|| {
                            self.ubuntu_installed.iter().find(|package| {
                                package.release == *release && package.tracking_key() == key
                            })
                        })
                        .flatten();
                    match installed {
                        Some(package) => {
                            format!("{} · {release} · {}", package.version, package.architecture)
                        }
                        None => format!("Tracked in {release}"),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    fn pending_configuration(&self) -> impl Iterator<Item = Release> + '_ {
        self.ubuntu_recovery
            .iter()
            .copied()
            .filter(|release| self.restart_recovery(*release).is_none())
    }

    fn restart_recovery(&self, release: Release) -> Option<&ubuntu::RestartRecovery> {
        self.ubuntu_restart_recoveries
            .iter()
            .find(|plan| plan.release == release)
    }

    fn container_ready(&self, release: Release) -> bool {
        self.ubuntu_environments.contains(&release)
            && !self.ubuntu_recovery.contains(&release)
            && self.restart_recovery(release).is_none()
    }

    fn service_action(&self, release: Release) -> Option<UbuntuServiceAction> {
        if !self.container_ready(release) {
            return None;
        }
        self.ubuntu_service_environments.as_ref()?;
        Some(match self.services_running(release) {
            Some(true) => UbuntuServiceAction::Stop,
            Some(false) => UbuntuServiceAction::Start,
            None => UbuntuServiceAction::Enable,
        })
    }

    fn services_running(&self, release: Release) -> Option<bool> {
        self.ubuntu_service_environments
            .as_ref()?
            .iter()
            .find(|environment| environment.release == release)
            .map(|environment| environment.running)
    }

    fn service_ports_available(&self, release: Release) -> bool {
        self.container_ready(release) && self.services_running(release) == Some(true)
    }

    fn record_restart_failure(&mut self, plan: &ubuntu::RestartRecovery) {
        let release = plan.release;
        self.ubuntu_restart_recoveries
            .retain(|current| current.release != release);
        self.ubuntu_restart_recoveries.push(plan.clone());
        if !self.ubuntu_environments.contains(&release) {
            self.ubuntu_environments.push(release);
        }
        self.ubuntu_installed
            .retain(|package| package.release != release);
        if self.selection.ubuntu_release() == Some(release)
            || (self.file.is_none() && matches!(self.selection, Selection::Overview))
        {
            self.selection = Selection::UbuntuEnvironment(release);
        }
    }
}

enum Request {
    Refresh,
    OpenFile(PathBuf),
    OpenUbuntu(Vec<PathBuf>),
    CheckUpdates,
    CheckUbuntuCodeUpdate(Release),
    CheckPublisher(String),
    LaunchFromUbuntuMenu(UbuntuMenuTarget, UbuntuMenuInput),
    RemoveFromUbuntuMenu(UbuntuMenuTarget),
    UbuntuMenuError(String),
    RemoveFromNativeMenu(native_menu::Target),
    NativeMenuError(String),
}

enum Task {
    Refresh,
    Review(PathBuf),
    ReviewUbuntu(Vec<PathBuf>),
    ReviewMozillaApp(MozillaApp),
    ReadUbuntuInstallBundle(UbuntuInstallReview),
    CheckUpdate,
    CheckAllUpdates,
    CheckPublisher(String),
    CheckUbuntuPublisher(Arc<ubuntu::Package>),
    CheckUbuntuCodeUpdate(BrowserRequest),
    CheckArchDesktopCodeUpdate(Release),
    CheckUbuntuApt(Arc<ubuntu::Package>),
    ReadNativeFeed(String),
    ReadUbuntuFeed(Arc<ubuntu::Package>),
    ReadUbuntuBackup(PathBuf),
    ReadSavedUbuntuConfiguration(Release),
    ConfigureFeed(FeedTarget, Box<Source>),
    ResolveUbuntuMenu(UbuntuMenuTarget, UbuntuMenuInput),
    ResolveUbuntuMenuRemoval(UbuntuMenuTarget),
    ResolveNativeMenuRemoval(native_menu::Target),
    Documents(Release, DocumentAction),
    AppLinks(AppLinksTask),
    ServicePorts(Release, ServicePortAction),
    UserServices(Arc<ubuntu::Package>, UserServicesOperation),
    Apply(Action),
}

impl Task {
    fn refreshes_ubuntu(&self) -> bool {
        matches!(
            self,
            Self::ConfigureFeed(FeedTarget::Ubuntu(_), _)
                | Self::Apply(
                    Action::InstallUbuntu(..)
                        | Action::LaunchUbuntu(..)
                        | Action::UpdateUbuntu(..)
                        | Action::UpdateUbuntuPublisher(..)
                        | Action::ResumeUbuntu(..)
                        | Action::RemoveUbuntu(_)
                        | Action::UpdateUbuntuApt(..)
                        | Action::ReinstallUbuntu(..)
                        | Action::ReconfigureUbuntu(_)
                        | Action::RepairUbuntuRestart(_)
                        | Action::RestoreUbuntuBackup(_)
                        | Action::LaunchUbuntuWithMicrophone(_)
                        | Action::LaunchUbuntuWithClipboard(..)
                        | Action::LaunchUbuntuWithHardwareGraphics(_)
                        | Action::LaunchUbuntuTerminal(_)
                        | Action::UbuntuServices(..)
                        | Action::RemoveUnusedUbuntu(_)
                        | Action::RemoveSavedUbuntuConfiguration(..),
                )
        )
    }
}

#[derive(Clone)]
enum FeedTarget {
    Native(String),
    Ubuntu(Arc<ubuntu::Package>),
}

impl FeedTarget {
    fn package(&self) -> &str {
        match self {
            Self::Native(name) => name,
            Self::Ubuntu(package) => &package.name,
        }
    }
}

#[derive(Clone)]
struct PublisherSourceForm {
    widget: gtk::Box,
    entries: [gtk::Entry; 5],
    issue: gtk::Label,
}

impl PublisherSourceForm {
    fn new(hint: Option<&RepositoryHint>) -> Self {
        let contents = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let repository = hint.map_or("", |hint| hint.repository.as_str());
        let suite = hint.map_or("stable", |hint| hint.suite.as_str());
        let component = hint.map_or("main", |hint| hint.component.as_str());
        let fields = [
            (
                "Repository URL",
                "https://packages.example.org/deb",
                repository,
            ),
            ("Suite", "", suite),
            ("Component", "", component),
            (
                "Signing key URL",
                "https://packages.example.org/signing-key.asc",
                "",
            ),
            ("Signing key fingerprint", "Primary OpenPGP fingerprint", ""),
        ];
        let entries = std::array::from_fn(|row| {
            let (caption, placeholder, initial) = fields[row];
            let entry = gtk::Entry::builder()
                .hexpand(true)
                .placeholder_text(placeholder)
                .text(initial)
                .build();
            let caption = label(caption);
            caption.set_mnemonic_widget(Some(&entry));
            grid.attach(&caption, 0, row as i32, 1, 1);
            grid.attach(&entry, 1, row as i32, 1, 1);
            entry
        });
        contents.append(&grid);
        let issue = label("");
        issue.set_max_width_chars(62);
        issue.add_css_class("installer-error");
        issue.set_visible(false);
        contents.append(&issue);
        Self {
            widget: contents,
            entries,
            issue,
        }
    }

    fn scrollable(&self) -> gtk::ScrolledWindow {
        gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(260)
            .propagate_natural_height(true)
            .child(&self.widget)
            .build()
    }

    fn reset(&self) {
        for (entry, initial) in self.entries.iter().zip(["", "stable", "main", "", ""]) {
            entry.set_text(initial);
        }
        self.issue.set_visible(false);
    }

    fn read(&self, package: &str) -> Option<Source> {
        let [repository, suite, component, key, fingerprint] =
            self.entries.each_ref().map(|entry| entry.text());
        match Source::new(package, &repository, &suite, &component, &key, &fingerprint) {
            Ok(source) => {
                self.issue.set_visible(false);
                Some(source)
            }
            Err(error) => {
                self.issue.set_text(&format!("{error:#}"));
                self.issue.set_visible(true);
                None
            }
        }
    }
}

struct InstallPublisherApproval {
    package: String,
    enabled: gtk::CheckButton,
    form: Option<PublisherSourceForm>,
    linked_releases: Vec<Release>,
}

impl InstallPublisherApproval {
    fn append(
        parent: &gtk::Box,
        package: &ubuntu::Package,
        installed: &[Arc<ubuntu::Package>],
        picker: &gtk::DropDown,
        release_options: &[Option<Release>],
        batch: bool,
    ) -> Self {
        let enabled = if batch {
            let identity = format!("{} · {}", package.name, package.architecture);
            let button = gtk::CheckButton::new();
            button.set_child(Some(&label(&identity)));
            button.update_property(&[gtk::accessible::Property::Label(&identity)]);
            button
        } else {
            publisher_dependencies_option()
        };
        parent.append(&enabled);
        let linked_releases: Vec<_> = installed
            .iter()
            .filter(|installed| {
                installed.name == package.name
                    && installed.architecture == package.architecture
                    && installed.publisher.is_some()
            })
            .map(|installed| installed.release)
            .collect();
        let form = publisher_feed::builtin(&package.name)
            .is_none()
            .then(|| PublisherSourceForm::new(None));
        if let Some(form) = &form {
            let details = gtk::Box::new(gtk::Orientation::Vertical, 12);
            if batch {
                details.append(&form.widget);
                details.set_margin_start(22);
                details.set_margin_bottom(8);
            } else {
                let instructions = label(
                    "Enter the repository and signing key details from the publisher’s documentation. Arch DEB verifies the feed before using it.",
                );
                instructions.set_max_width_chars(62);
                details.append(&instructions);
                details.append(&form.scrollable());
            }
            details.set_visible(false);
            parent.append(&details);
            let update_visibility = {
                let release_options = release_options.to_vec();
                let linked_releases = linked_releases.clone();
                move |enabled: bool, index: u32| {
                    let needs_source = release_options
                        .get(index as usize)
                        .copied()
                        .flatten()
                        .is_some_and(|release| !linked_releases.contains(&release));
                    details.set_visible(enabled && needs_source);
                }
            };
            let release_picker = picker.clone();
            let update_for_toggle = update_visibility.clone();
            enabled.connect_toggled(move |toggle| {
                update_for_toggle(toggle.is_active(), release_picker.selected());
            });
            let toggle = enabled.downgrade();
            picker.connect_selected_notify(move |picker| {
                if let Some(toggle) = toggle.upgrade() {
                    update_visibility(toggle.is_active(), picker.selected());
                }
            });
        }
        if batch {
            let toggle = enabled.downgrade();
            let form = form.clone();
            picker.connect_selected_notify(move |_| {
                if let Some(toggle) = toggle.upgrade() {
                    toggle.set_active(false);
                }
                if let Some(form) = &form {
                    form.reset();
                }
            });
        }
        Self {
            package: package.name.clone(),
            enabled,
            form,
            linked_releases,
        }
    }

    fn read(&self, release: Release) -> Option<PublisherSourceApproval> {
        match &self.form {
            Some(form) if !self.linked_releases.contains(&release) => form
                .read(&self.package)
                .map(|source| PublisherSourceApproval::Explicit(Box::new(source))),
            _ => Some(PublisherSourceApproval::Linked),
        }
    }
}

struct InstallPublisherApprovals {
    roots: Vec<InstallPublisherApproval>,
    batch: Option<gtk::Expander>,
}

impl InstallPublisherApprovals {
    fn read(&self, release: Release) -> Option<PublisherDependencies> {
        let mut approved = Vec::new();
        for (index, root) in self
            .roots
            .iter()
            .enumerate()
            .filter(|(_, root)| root.enabled.is_active())
        {
            let Some(approval) = root.read(release) else {
                if let Some(expander) = &self.batch {
                    expander.set_expanded(true);
                }
                if let Some(form) = &root.form {
                    form.entries[0].grab_focus();
                }
                return None;
            };
            approved.push((index, approval));
        }
        if approved.is_empty() {
            return Some(PublisherDependencies::Disabled);
        }
        if self.batch.is_some() {
            return Some(PublisherDependencies::Batch(approved));
        }
        match approved.pop()?.1 {
            PublisherSourceApproval::Linked => Some(PublisherDependencies::ApproveLinked),
            PublisherSourceApproval::Explicit(source) => {
                Some(PublisherDependencies::Explicit(source))
            }
        }
    }
}

fn publisher_dependencies_option() -> gtk::CheckButton {
    let option =
        gtk::CheckButton::with_mnemonic("Use the _publisher’s signed repository for dependencies");
    option.set_tooltip_text(Some(
        "Allow packages required by this transaction to come from the signed publisher feed.",
    ));
    option
}

enum Action {
    Code(DesktopAction),
    InstallLocal(PathBuf, Arc<Review>, Option<Box<DiscoveredFeed>>),
    UpdateLocal(Arc<Update>),
    RemoveLocal(String),
    RemoveNativeFromMenu(native_menu::Removal),
    RemoveLocalProvider(PathBuf, Arc<Review>),
    InstallUbuntu(
        Arc<ubuntu::Review>,
        Release,
        Configuration,
        InstallOptions,
        bool,
    ),
    LaunchUbuntu(Arc<ubuntu::Package>, SessionPreference),
    ConfigureArchDesktop(Arc<ubuntu::Package>, bool),
    LaunchUbuntuWithMicrophone(Arc<ubuntu::Package>),
    LaunchUbuntuWithClipboard(Arc<ubuntu::Package>, bool),
    LaunchUbuntuWithHardwareGraphics(Arc<ubuntu::Package>),
    RememberUbuntuWallet(Release, ubuntu::WalletPassword),
    ForgetUbuntuWallet(Release),
    LaunchUbuntuTerminal(Release),
    LaunchUbuntuEntry(Box<UbuntuMenuLaunch>),
    UpdateUbuntu(Release, Configuration),
    UpdateUbuntuApt(Arc<ubuntu::Package>, String, Configuration),
    ReinstallUbuntu(Arc<ubuntu::Package>, Configuration),
    ReconfigureUbuntu(Arc<ubuntu::Package>),
    UpdateUbuntuPublisher(
        Arc<ubuntu::Package>,
        Arc<ubuntu::PublisherUpdate>,
        Configuration,
        bool,
    ),
    ResumeUbuntu(Release, Configuration, Vec<PathBuf>),
    RepairUbuntuRestart(ubuntu::RestartRecovery),
    ExportUbuntuBackup(Release, PathBuf),
    RestoreUbuntuBackup(Box<ubuntu::BackupReview>),
    UbuntuServices(Release, UbuntuServiceAction),
    RemoveUbuntu(Arc<ubuntu::Package>),
    RemoveUnusedUbuntu(Release),
    RemoveSavedUbuntuConfiguration(Release, Vec<Removal>),
}

#[derive(Clone, Copy)]
enum UbuntuServiceAction {
    Enable,
    Start,
    Stop,
}

enum UbuntuConfirmation {
    Install(UbuntuInstallReview),
    Update(Release),
    AptUpdate(Arc<ubuntu::Package>, String),
    Reinstall(Arc<ubuntu::Package>),
    Publisher(Arc<ubuntu::Package>, Arc<ubuntu::PublisherUpdate>),
    Resume(Vec<Release>),
}

enum DocumentAction {
    List,
    Import(PathBuf),
    ImportFolder(PathBuf),
    Export(Document, PathBuf),
    PreparePrint(String),
    Open(Arc<ubuntu::Package>, Document, SessionPreference),
}

#[derive(Clone, Copy)]
enum DocumentChooser {
    ImportFile,
    ImportFolder,
    Export,
}

enum ServicePortAction {
    List,
    Forward { local_port: u16, ubuntu_port: u16 },
    Stop(u16),
}

impl ServicePortAction {
    fn run(self, release: Release, progress: impl Fn(&str)) -> CompletedServicePorts {
        let message = match self {
            Self::List => Ok(String::new()),
            Self::Forward {
                local_port,
                ubuntu_port,
            } => ubuntu::forward_service_port(release, local_port, ubuntu_port, progress).map(
                |port| {
                    format!(
                        "Available at 127.0.0.1:{} for Ubuntu TCP port {}.",
                        port.local_port, port.ubuntu_port
                    )
                },
            ),
            Self::Stop(local_port) => ubuntu_ports::close(release, local_port)
                .map(|()| format!("Stopped forwarding 127.0.0.1:{local_port}.")),
        };
        CompletedServicePorts {
            release,
            mappings: ubuntu_ports::list(release),
            message,
        }
    }
}

struct CompletedServicePorts {
    release: Release,
    mappings: Vec<ServicePort>,
    message: Result<String>,
}

enum UserServicesOperation {
    List,
    Change(ubuntu::UserService, ubuntu::UserServiceAction),
}

type UserServicesResult = Result<(Vec<ubuntu::UserService>, Option<String>)>;

struct UserServicesDialog {
    package: Arc<ubuntu::Package>,
    window: gtk::Window,
    rows: gtk::Box,
    notice: gtk::Label,
    spinner: gtk::Spinner,
    refresh: gtk::Button,
    close: gtk::Button,
    reviewing: Cell<bool>,
}

impl UserServicesDialog {
    fn render(&self, busy: bool) {
        let available = !busy && !self.reviewing.get();
        self.rows.set_sensitive(available);
        self.refresh.set_sensitive(available);
        self.close.set_sensitive(available);
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
    }

    fn show_message(&self, message: &str, error: bool) {
        self.notice.set_text(message);
        if error {
            self.notice.add_css_class("installer-error");
        } else {
            self.notice.remove_css_class("installer-error");
        }
    }
}

struct ServicePortsDialog {
    release: Release,
    window: gtk::Window,
    mappings: gtk::Box,
    fields: gtk::Grid,
    ubuntu_port: gtk::Entry,
    local_port: gtk::Entry,
    notice: gtk::Label,
    spinner: gtk::Spinner,
    forward: gtk::Button,
    close: gtk::Button,
}

impl ServicePortsDialog {
    fn requested_ports(&self) -> Option<(u16, u16)> {
        let ubuntu = self.ubuntu_port.text();
        let arch = self.local_port.text();
        let ubuntu = parse_service_port(ubuntu.trim()).filter(|port| *port != 0)?;
        let arch = if arch.trim().is_empty() {
            0
        } else {
            parse_service_port(arch.trim())?
        };
        Some((arch, ubuntu))
    }

    fn render(&self, busy: bool) {
        self.mappings.set_sensitive(!busy);
        self.fields.set_sensitive(!busy);
        self.forward
            .set_sensitive(!busy && self.requested_ports().is_some());
        self.close.set_sensitive(!busy);
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
    }

    fn show_message(&self, message: &str, error: bool) {
        self.notice.set_text(message);
        if error {
            self.notice.add_css_class("installer-error");
        } else {
            self.notice.remove_css_class("installer-error");
        }
    }
}

fn parse_service_port(text: &str) -> Option<u16> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

enum DocumentResult {
    Listed(Vec<Document>),
    Imported(Document),
    Exported(PathBuf),
    PrintReady(String, tempfile::NamedTempFile),
    Opened(String),
}

struct CompletedDocuments {
    scope: Release,
    result: Result<DocumentResult>,
}

impl DocumentAction {
    fn run(&self, release: Release, progress: impl Fn(&str)) -> Result<DocumentResult> {
        match self {
            Self::List => ubuntu::list_documents(release, progress).map(DocumentResult::Listed),
            Self::Import(path) => {
                ubuntu::import_document(release, path, progress).map(DocumentResult::Imported)
            }
            Self::ImportFolder(path) => {
                ubuntu::import_folder(release, path, progress).map(DocumentResult::Imported)
            }
            Self::Export(document, path) => {
                if document.is_folder() {
                    ubuntu::export_folder(release, &document.name, path, progress)
                        .map(DocumentResult::Exported)
                } else {
                    ubuntu::export_document(release, &document.name, path, progress)
                        .map(|()| DocumentResult::Exported(path.clone()))
                }
            }
            Self::PreparePrint(name) => ubuntu::prepare_print_document(release, name, progress)
                .map(|snapshot| DocumentResult::PrintReady(name.clone(), snapshot)),
            Self::Open(package, document, mode) => if document.is_folder() {
                ubuntu::launch_folder_in(package, &document.name, *mode, progress)
            } else {
                ubuntu::launch_document_in(package, &document.name, *mode, progress)
            }
            .map(DocumentResult::Opened),
        }
    }
}

struct DocumentsDialog {
    scope: Release,
    package: Option<Arc<ubuntu::Package>>,
    window: gtk::Window,
    list: gtk::ListBox,
    files: RefCell<Vec<Document>>,
    refresh: gtk::Button,
    import: gtk::Button,
    import_options: gtk::MenuButton,
    export: gtk::Button,
    print: gtk::Button,
    open: gtk::Button,
    open_options: gtk::MenuButton,
    close: gtk::Button,
    notice: gtk::Label,
    spinner: gtk::Spinner,
    subdialog_open: Cell<bool>,
}

#[derive(Clone)]
struct AppLinkChoice {
    target: UbuntuMenuTarget,
    scheme: String,
}

impl AppLinkChoice {
    fn link_type(&self) -> &str {
        if self.scheme == "mailto" {
            "email"
        } else {
            &self.scheme
        }
    }
}

struct AppLinkRow {
    choice: AppLinkChoice,
    enabled: Cell<Option<bool>>,
    status: gtk::Label,
    button: gtk::Button,
}

struct AppLinksDialog {
    package: Arc<ubuntu::Package>,
    window: gtk::Window,
    rows: Vec<AppLinkRow>,
    notice: gtk::Label,
    spinner: gtk::Spinner,
    close: gtk::Button,
}

impl AppLinksDialog {
    fn render(&self, busy: bool) {
        for row in &self.rows {
            let enabled = row.enabled.get();
            row.button.set_sensitive(!busy && enabled.is_some());
            row.button.set_label(&format!(
                "{} {} links",
                if enabled == Some(true) {
                    "Disable"
                } else {
                    "Enable"
                },
                row.choice.link_type(),
            ));
            row.status.set_text(match enabled {
                Some(true) => "Enabled",
                Some(false) => "Disabled",
                None if busy => "Checking…",
                None => "Unavailable",
            });
        }
        self.close.set_sensitive(!busy);
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
    }
}

struct AppLinksTask {
    package: Arc<ubuntu::Package>,
    choices: Vec<AppLinkChoice>,
    change: Option<(AppLinkChoice, bool)>,
}

struct CompletedAppLinks {
    enabled: Vec<Result<bool>>,
    change: Result<Option<String>>,
}

impl AppLinksTask {
    fn run(self) -> CompletedAppLinks {
        let change = self.change.map_or(Ok(None), |(choice, enabled)| {
            let result = if enabled {
                ubuntu_menu::enable_app_link(&self.package, &choice.target.entry, &choice.scheme)
            } else {
                ubuntu_menu::disable_app_link(&self.package, &choice.target.entry, &choice.scheme)
            };
            result.map(|()| {
                let action = if enabled { "Enabled" } else { "Disabled" };
                Some(format!("{action} {} links.", choice.link_type()))
            })
        });
        let enabled = self
            .choices
            .iter()
            .map(|choice| ubuntu_menu::link_enabled(&choice.target, &choice.scheme))
            .collect();
        CompletedAppLinks { enabled, change }
    }
}

impl DocumentsDialog {
    fn selected(&self) -> Option<Document> {
        let index = self.list.selected_row()?.index() as usize;
        self.files.borrow().get(index).cloned()
    }

    fn set_files(&self, mut files: Vec<Document>, selected: Option<&str>) {
        files.sort_by(|left, right| left.name.cmp(&right.name));
        self.files.replace(files);
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        for (index, file) in self.files.borrow().iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_top(8);
            row.set_margin_bottom(8);
            row.set_margin_start(8);
            row.set_margin_end(8);
            let name = gtk::Label::new(Some(&file.name));
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            name.set_tooltip_text(Some(&file.name));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            row.append(&name);
            let description = match file.kind {
                DocumentKind::File(size) => glib::format_size(size),
                DocumentKind::Folder => "Folder".into(),
            };
            let size = gtk::Label::new(Some(&description));
            size.add_css_class("dim-label");
            row.append(&size);
            self.list.append(&row);
            if selected == Some(file.name.as_str()) {
                self.list
                    .select_row(self.list.row_at_index(index as i32).as_ref());
            }
        }
    }

    fn show_message(&self, message: &str, error: bool) {
        self.notice.set_text(message);
        if error {
            self.notice.add_css_class("installer-error");
        } else {
            self.notice.remove_css_class("installer-error");
        }
    }

    fn render(&self, state: &State) {
        let busy = state.busy || self.subdialog_open.get();
        let restart_needed = state.restart_recovery(self.scope).is_some();
        let available = !restart_needed && !self.subdialog_open.get() && !state.busy;
        let selected = self.list.selected_row().is_some();
        self.list.set_sensitive(!busy);
        self.refresh.set_sensitive(available);
        self.import.set_sensitive(available);
        self.import_options.set_sensitive(available);
        self.export.set_sensitive(available && selected);
        self.print
            .set_sensitive(available && self.selected().is_some_and(|file| file.can_print()));
        self.open.set_sensitive(available && selected);
        self.open_options.set_sensitive(available && selected);
        self.close.set_sensitive(!busy);
        self.spinner.set_visible(state.busy);
        self.spinner.set_spinning(state.busy);
    }
}

enum Reviewed {
    Code(ReviewedCode),
    Local(ReviewedLocal),
}

#[derive(Clone)]
struct ReviewedCode {
    native: DesktopReview,
    ubuntu: Option<UbuntuInstallReview>,
}

struct ReviewedLocal {
    native: Arc<Review>,
    ubuntu: Option<UbuntuInstallReview>,
    ubuntu_blocked: Option<&'static str>,
}

impl ReviewedLocal {
    fn mozilla_replacement(&self, root: Option<&Path>) -> Option<MozillaApp> {
        self.native.mozilla_snap_transition.filter(|_| {
            root.is_none()
                && !self.native.has_arch_installation()
                && Architecture::native()
                    .is_ok_and(|native| self.native.identity.architecture == native.as_str())
        })
    }
}

#[derive(Clone)]
struct UbuntuInstallReview {
    review: Arc<ubuntu::Review>,
    application_releases: Vec<Release>,
    bundled_review_pending: bool,
    bundled_update: Option<Arc<Source>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UbuntuInstallDestination {
    Ready(Release),
    Choose(&'static str),
}

impl UbuntuInstallDestination {
    fn recommend(
        installed: &[Release],
        hint: ReleaseHint,
        existing: &[Release],
        batch: bool,
    ) -> Self {
        match installed {
            [release] => Self::Ready(*release),
            [] => match hint {
                ReleaseHint::Suggested(release) => Self::Ready(release),
                ReleaseHint::Conflicting => Self::Choose(
                    "These packages target different Ubuntu releases. Choose the compatibility environment to use.",
                ),
                ReleaseHint::Unspecified => {
                    let default = Release::default();
                    let release = if existing.contains(&default) {
                        default
                    } else {
                        Release::ALL
                            .into_iter()
                            .rev()
                            .find(|release| existing.contains(release))
                            .unwrap_or(default)
                    };
                    Self::Ready(release)
                }
            },
            _ => Self::Choose(if batch {
                "These apps are installed in several compatibility environments. Choose which one to use."
            } else {
                "This app is installed in several compatibility environments. Choose which one to use."
            }),
        }
    }
}

#[test]
fn compatibility_install_prefers_the_apps_release_and_reuses_a_ready_environment() {
    use Release::{Jammy, Noble, Resolute};
    use ReleaseHint::{Conflicting, Suggested, Unspecified};
    use UbuntuInstallDestination::{Choose, Ready};
    let recommend = UbuntuInstallDestination::recommend;

    assert_eq!(recommend(&[], Unspecified, &[], false), Ready(Noble));
    assert_eq!(
        recommend(&[], Unspecified, &[Resolute], false),
        Ready(Resolute)
    );
    assert_eq!(
        recommend(&[], Unspecified, &[Noble, Resolute], false),
        Ready(Noble)
    );
    assert_eq!(
        recommend(&[], Suggested(Jammy), &[Resolute], false),
        Ready(Jammy)
    );
    assert_eq!(
        recommend(&[Noble], Suggested(Resolute), &[Resolute], false),
        Ready(Noble)
    );
    assert!(matches!(
        recommend(&[], Conflicting, &[Noble], true),
        Choose(_)
    ));
    assert!(matches!(
        recommend(&[Jammy, Noble], Suggested(Noble), &[Noble], false),
        Choose(_)
    ));
}

struct ObservedUbuntuInventory {
    packages: Vec<Arc<ubuntu::Package>>,
    unavailable: Vec<Release>,
}

struct KnownUpdateApps {
    code: Option<String>,
    native: Vec<Identity>,
    ubuntu: Vec<Arc<ubuntu::Package>>,
    blocked: Vec<Release>,
}

impl From<&State> for KnownUpdateApps {
    fn from(state: &State) -> Self {
        Self {
            code: state
                .status
                .as_ref()
                .and_then(|status| status.version.clone()),
            native: state.local_installed.clone(),
            ubuntu: state.ubuntu_installed.clone(),
            blocked: state
                .ubuntu_recovery
                .iter()
                .copied()
                .chain(
                    state
                        .ubuntu_restart_recoveries
                        .iter()
                        .map(|item| item.release),
                )
                .collect(),
        }
    }
}

struct UpdateReport {
    entries: Vec<UpdateEntry>,
    warnings: Vec<String>,
}

impl UbuntuInstallReview {
    fn destination(&self, state: &State) -> UbuntuInstallDestination {
        let installed = self
            .review
            .installed_releases(state.ubuntu_installed.iter().map(Arc::as_ref));
        let releases: Vec<_> = Release::ALL
            .into_iter()
            .filter(|release| {
                installed.contains(release) || self.application_releases.contains(release)
            })
            .collect();
        let existing: Vec<_> = state
            .ubuntu_environments
            .iter()
            .copied()
            .filter(|release| state.container_ready(*release))
            .collect();
        UbuntuInstallDestination::recommend(
            &releases,
            self.review.release_hint(),
            &existing,
            self.review.identities.len() > 1,
        )
    }

    fn new(
        review: ubuntu::Review,
        application_releases: Vec<Release>,
        inspect_bundle: bool,
    ) -> Self {
        let bundled_review_pending = matches!(review.identities.as_slice(), [package] if publisher_feed::builtin(&package.name).is_none());
        let mut result = Self {
            review: Arc::new(review),
            application_releases,
            bundled_review_pending,
            bundled_update: None,
        };
        if inspect_bundle {
            result.read_bundled_update();
        }
        result
    }

    fn read_bundled_update(&mut self) {
        if self.bundled_review_pending {
            self.bundled_update = self.review.bundled_update_source().map(Arc::new);
            self.bundled_review_pending = false;
        }
    }

    fn for_file(
        path: &Path,
        requires_ubuntu: bool,
        observed: Option<&ObservedUbuntuInventory>,
    ) -> Option<Self> {
        let review = ubuntu::review_files(&[path.to_path_buf()]).ok()?;
        let releases = Self::application_releases_for(&review, observed);
        (requires_ubuntu || !releases.is_empty()).then(|| Self::new(review, releases, false))
    }

    fn application_releases_for(
        review: &ubuntu::Review,
        observed: Option<&ObservedUbuntuInventory>,
    ) -> Vec<Release> {
        let recorded = review.tracked_container_releases().unwrap_or_default();
        match observed {
            Some(inventory) => {
                let installed =
                    review.installed_releases(inventory.packages.iter().map(Arc::as_ref));
                Release::ALL
                    .into_iter()
                    .filter(|release| {
                        installed.contains(release)
                            || (inventory.unavailable.contains(release)
                                && recorded.contains(release))
                    })
                    .collect()
            }
            None => recorded,
        }
    }
}

struct FileReview {
    identity: Identity,
    result: Result<Reviewed>,
}

struct UbuntuPayloadReview {
    path: PathBuf,
    native: Arc<Review>,
    ubuntu: UbuntuInstallReview,
    reason: String,
}

impl UbuntuPayloadReview {
    fn for_file(
        path: PathBuf,
        native: Arc<Review>,
        observed: Option<&ObservedUbuntuInventory>,
        reason: String,
    ) -> Result<Self> {
        native.verify_source(&path)?;
        let review = ubuntu::review_files(std::slice::from_ref(&path))?;
        native.verify_source(&path)?;
        ensure!(
            matches!(review.identities.as_slice(), [package]
                if package.name == native.identity.name && package.version == native.identity.version
                && package.architecture == native.identity.architecture),
            "The selected .deb changed during review. Open it again before installing."
        );
        let releases = UbuntuInstallReview::application_releases_for(&review, observed);
        Ok(Self {
            path,
            native,
            ubuntu: UbuntuInstallReview::new(review, releases, false),
            reason,
        })
    }
}

enum Outcome {
    Refreshed,
    Reviewed(Box<FileReview>),
    UbuntuReviewed(UbuntuInstallReview),
    UbuntuPayloadReviewed(Box<UbuntuPayloadReview>),
    UbuntuApplied {
        message: String,
        focus: Option<(Release, String, String)>,
    },
    UbuntuBackupReviewed(Box<ubuntu::BackupReview>),
    UbuntuBackupRestored(Release, String),
    UpdateChecked(Option<String>),
    UpdatesChecked(UpdateReport),
    PublisherChecked(String, Box<UpdateCheck>),
    UbuntuPublisherChecked(Arc<ubuntu::Package>, ubuntu::PublisherCheck),
    UbuntuCodeUpdateChecked {
        request: BrowserRequest,
        package: Arc<ubuntu::Package>,
        check: ubuntu::PublisherCheck,
    },
    UbuntuAptChecked(Arc<ubuntu::Package>, Option<String>),
    SavedUbuntuConfiguration(Release, Vec<Removal>),
    NativeFeed(String, PublisherFeedSettings),
    UbuntuFeed {
        package: Arc<ubuntu::Package>,
        settings: PublisherFeedSettings,
    },
    Applied {
        message: String,
        clear_file: bool,
    },
}

enum UbuntuMenuInput {
    Files(Vec<PathBuf>),
    Link(AppLink),
    Action(String),
}

struct UbuntuMenuLaunch {
    target: UbuntuMenuTarget,
    input: UbuntuMenuInput,
    package: ubuntu::Package,
    title: String,
    terminal: bool,
}

impl UbuntuMenuLaunch {
    fn resolve(target: UbuntuMenuTarget, input: UbuntuMenuInput) -> Result<Self> {
        if let UbuntuMenuInput::Link(link) = &input {
            ensure!(
                target.mode == SessionPreference::X11,
                "App links require a standard Ubuntu container launcher."
            );
            ensure!(
                ubuntu_menu::link_enabled(&target, link.scheme())?,
                "Enable this link type in App links before opening it in Ubuntu."
            );
        }
        let package =
            ubuntu::installed_package(target.release, &target.package, &target.architecture)?;
        let (title, terminal) = match &input {
            UbuntuMenuInput::Files(_) | UbuntuMenuInput::Action(_) => {
                let entry = package
                    .menu_entries
                    .iter()
                    .find(|entry| entry.file == target.entry)
                    .context(
                        "The installed Ubuntu package no longer offers this application entry.",
                    )?;
                let title = match &input {
                    UbuntuMenuInput::Files(files) => {
                        ensure!(
                            files.is_empty()
                                || entry
                                    .documents
                                    .as_ref()
                                    .is_some_and(|documents| documents.accepts(files.len())),
                            "The installed Ubuntu application entry cannot open the selected number of files."
                        );
                        entry.name.clone()
                    }
                    UbuntuMenuInput::Action(action) => {
                        let action = entry.actions.iter().find(|item| &item.id == action)
                            .context("The installed Ubuntu application no longer offers this menu action.")?;
                        format!("{} ({})", entry.name, action.name)
                    }
                    UbuntuMenuInput::Link(_) => unreachable!(),
                };
                (title, entry.terminal)
            }
            UbuntuMenuInput::Link(link) => package
                .link_handlers
                .iter()
                .find(|handler| {
                    handler.entry == target.entry
                        && handler.schemes.iter().any(|scheme| scheme == link.scheme())
                })
                .map(|handler| (handler.name.clone(), false))
                .context("The installed Ubuntu package no longer offers this link handler.")?,
        };
        Ok(Self {
            target,
            input,
            package,
            title,
            terminal,
        })
    }

    fn launch(&self, progress: impl Fn(&str)) -> Result<String> {
        let UbuntuMenuTarget { entry, mode, .. } = &self.target;
        let files = match &self.input {
            UbuntuMenuInput::Files(files) => files,
            UbuntuMenuInput::Action(action) => {
                return ubuntu::launch_entry_action(&self.package, entry, action, *mode, progress);
            }
            UbuntuMenuInput::Link(link) => {
                ensure!(
                    ubuntu_menu::link_enabled(&self.target, link.scheme())?,
                    "Enable this link type in App links before opening it in Ubuntu."
                );
                return ubuntu::launch_entry_link(&self.package, entry, link, |_| {})
                    .map(|_| format!("Opened an application link in {}.", self.title))
                    .map_err(|error| {
                        if error.is::<ubuntu::RestartRecovery>() {
                            error
                        } else {
                            anyhow::anyhow!("Could not open the link in {}.", self.title)
                        }
                    });
            }
        };
        if files.is_empty() {
            ubuntu::launch_entry(&self.package, entry, *mode, progress)
        } else {
            ubuntu::launch_entry_files(&self.package, entry, *mode, files, progress)
        }
    }
}

enum UbuntuMenuOutcome {
    Resolved(Box<UbuntuMenuLaunch>),
    ReviewRemoval(Arc<ubuntu::Package>, Option<String>),
    Launched {
        graphics_prepared: Option<Release>,
        message: String,
    },
}

enum PublisherPrompt {
    Configure {
        target: FeedTarget,
        title: String,
        settings: PublisherFeedSettings,
    },
    Confirm {
        title: String,
        update: Box<Update>,
    },
    Ubuntu(Arc<ubuntu::Package>, Arc<ubuntu::PublisherUpdate>),
}

enum PublisherFeedSettings {
    Add {
        hint: Option<Box<RepositoryHint>>,
        bundled: Option<Box<Source>>,
    },
    Change(Box<Source>),
}

enum Event {
    Identified(Identity),
    Progress(String),
    ReviewUbuntuTransaction {
        changes: UbuntuTransactionReview,
        decision: mpsc::Sender<bool>,
    },
    DocumentsComplete(CompletedDocuments),
    AppLinksComplete(CompletedAppLinks),
    ServicePortsComplete(CompletedServicePorts),
    UserServicesComplete(Arc<ubuntu::Package>, UserServicesResult),
    UbuntuMenuComplete(Result<UbuntuMenuOutcome>),
    NativeMenuRemoval(Result<native_menu::Removal>),
    Complete {
        code: Result<DesktopStatus>,
        local: Result<InstalledApps>,
        guests: GuestStatus,
        result: Result<Outcome>,
    },
}

#[derive(Clone, Copy)]
enum RemovalReview {
    Changes,
    Unused(Release),
}

enum UbuntuTransactionReview {
    Removals(RemovalReview, Vec<Removal>),
    Downgrades(Release, Vec<Downgrade>),
}

struct UbuntuTransactionDialog {
    window: gtk::Window,
    decision: mpsc::Sender<bool>,
}

struct UbuntuBrowserPrompt {
    request: BrowserRequest,
    cancel: gio::Cancellable,
}

struct UbuntuPrintPrompt {
    request: Rc<PrintRequest>,
    cancel: gio::Cancellable,
}

struct UbuntuStatus {
    installed: Result<Vec<ubuntu::Package>>,
    reinstallable: Vec<ReinstallableUbuntuPackage>,
    environments: Result<Vec<Release>>,
    services: Result<Vec<ubuntu::ServiceEnvironment>>,
    recovery: Result<Vec<Release>>,
    restart_recoveries: Result<Vec<ubuntu::RestartRecovery>>,
    menu_warning: Option<Box<str>>,
}

#[derive(Default)]
struct GuestStatus {
    container: Option<Box<UbuntuStatus>>,
    environment_releases_on_preview: Option<Vec<Release>>,
    container_recovery_on_preview: Option<Vec<Release>>,
}

impl View {
    fn new(app: &gtk::Application, root: Option<PathBuf>) -> Rc<Self> {
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Arch DEB Installer")
            .default_width(620)
            .default_height(548)
            .build();
        let header = gtk::HeaderBar::new();
        let title = gtk::Label::new(Some("Arch DEB Installer"));
        title.add_css_class("title");
        header.set_title_widget(Some(&title));
        let check_updates = gtk::Button::with_label("Check for updates…");
        header.pack_start(&check_updates);
        let (backup_options, [export_ubuntu_backup, restore_ubuntu_backup]) = options_menu(
            "document-save-symbolic",
            "Ubuntu backups",
            ["Export backup…", "Restore Ubuntu backup…"],
        );
        header.pack_end(&backup_options);
        let ubuntu_terminal = gtk::Button::with_mnemonic("Open Ubuntu _Terminal…");
        header.pack_start(&ubuntu_terminal);
        let resume_ubuntu = gtk::Button::with_mnemonic("_Resume configuration…");
        header.pack_end(&resume_ubuntu);
        let app_links = gtk::Button::with_mnemonic("App _links…");
        header.pack_end(&app_links);
        let services = gtk::Button::with_mnemonic("Enable _services…");
        header.pack_end(&services);
        let service_ports = gtk::Button::with_mnemonic("_Local access…");
        header.pack_end(&service_ports);
        let user_services = gtk::Button::with_mnemonic("_User services…");
        header.pack_end(&user_services);
        window.set_titlebar(Some(&header));

        let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
        body.set_margin_top(24);
        body.set_margin_bottom(24);
        body.set_margin_start(24);
        body.set_margin_end(24);

        let masthead = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        masthead.add_css_class("installer-masthead");
        let icon = gtk::Image::from_icon_name("system-software-install-symbolic");
        icon.set_pixel_size(30);
        icon.add_css_class("installer-icon");
        icon.set_valign(gtk::Align::Center);
        let identity = gtk::Box::new(gtk::Orientation::Vertical, 4);
        identity.set_valign(gtk::Align::Center);
        let product = label("Debian packages");
        product.add_css_class("installer-product");
        let edition = label("Install and manage packages through pacman");
        edition.add_css_class("dim-label");
        identity.append(&product);
        identity.append(&edition);
        masthead.append(&icon);
        masthead.append(&identity);
        body.append(&masthead);

        let managed = gtk::DropDown::from_strings(&[]);
        managed.set_enable_search(true);
        managed.set_hexpand(true);
        managed.set_tooltip_text(Some("Choose an installed package to manage"));
        body.append(&managed);

        let details = gtk::Grid::builder()
            .column_spacing(20)
            .row_spacing(12)
            .build();
        details.add_css_class("installer-details");
        let installed = detail(&details, 0, "Installed version");
        let selected = detail(&details, 1, "Selected package");
        let publisher = detail(&details, 2, "Publisher");
        let (source_caption, source) = detail_row(&details, 3, "Update feed");
        let (destination_caption, destination) = detail_row(&details, 4, "Install destination");
        body.append(&details);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let open = gtk::Button::with_mnemonic("_Open .deb…");
        let launch = gtk::Button::with_mnemonic("_Launch");
        let (
            launch_group,
            launch_options,
            [
                launch_x11,
                launch_wayland,
                arch_desktop,
                launch_microphone,
                launch_clipboard,
                launch_hardware_graphics,
                remember_ubuntu_wallet,
                forget_ubuntu_wallet,
            ],
        ) = button_with_options(
            &launch,
            "Launch options",
            [
                "Launch in private X11 window",
                "Launch in private Wayland window",
                "Use Arch desktop and keychain…",
                "Launch with microphone…",
                "Launch with clipboard sharing…",
                "Launch with hardware graphics…",
                "Remember keyring unlock…",
                "Forget keyring unlock…",
            ],
        );
        let documents = gtk::Button::with_mnemonic("_Files…");
        let (documents_group, document_options, [open_folder]) =
            button_with_options(&documents, "Open options", ["Open folder…"]);
        let install = gtk::Button::with_mnemonic("_Install");
        install.add_css_class("suggested-action");
        let (install_group, install_options, [install_ubuntu]) =
            button_with_options(&install, "Install options", ["Compatibility options…"]);
        let update = gtk::Button::with_mnemonic("_Update");
        update.add_css_class("suggested-action");
        let (native_update, native_feed_options, [manage_native_feed]) =
            button_with_options(&update, "Update options", ["Manage update feed…"]);
        let ubuntu_publisher = gtk::Button::with_mnemonic("Update _app…");
        let (
            ubuntu_app_update,
            ubuntu_feed_options,
            [add_ubuntu_feed, reinstall_ubuntu, reconfigure_ubuntu],
        ) = button_with_options(
            &ubuntu_publisher,
            "App update options",
            [
                "Add update feed…",
                "Reinstall this version…",
                "Reconfigure package…",
            ],
        );
        let remove = gtk::Button::with_mnemonic("_Uninstall");
        let remove_unused = gtk::Button::with_mnemonic("_Remove unused packages…");
        let (cleanup, cleanup_options, [remove_saved_configuration]) = button_with_options(
            &remove_unused,
            "Package cleanup options",
            ["Remove saved package configuration…"],
        );
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        for widget in [
            open.upcast_ref::<gtk::Widget>(),
            spacer.upcast_ref(),
            launch_group.upcast_ref(),
            documents_group.upcast_ref(),
            cleanup.upcast_ref(),
            remove.upcast_ref(),
            install_group.upcast_ref(),
            native_update.upcast_ref(),
            ubuntu_app_update.upcast_ref(),
        ] {
            actions.append(widget);
        }
        body.append(&actions);

        let status = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let spinner = gtk::Spinner::new();
        spinner.set_valign(gtk::Align::Start);
        let notice = label("");
        notice.add_css_class("dim-label");
        notice.set_selectable(true);
        notice.set_hexpand(true);
        status.append(&spinner);
        status.append(&notice);
        body.append(&status);

        let page = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&body)
            .build();
        window.set_child(Some(&page));
        style(&window);

        let view = Rc::new(Self {
            root,
            window,
            state: RefCell::new(State::default()),
            product,
            edition,
            managed,
            syncing_managed: Cell::new(false),
            watching_displays: Cell::new(false),
            menu_auto_hide: Cell::new(false),
            initial_refresh_needed: Cell::new(true),
            documents_dialog: RefCell::new(None),
            app_links_dialog: RefCell::new(None),
            service_ports_dialog: RefCell::new(None),
            user_services_dialog: RefCell::new(None),
            updates_dialog: RefCell::new(None),
            ubuntu_browser_prompt: RefCell::new(None),
            ubuntu_print_prompt: RefCell::new(None),
            ubuntu_transaction_dialog: RefCell::new(None),
            ubuntu_transaction_review_lifetime: Arc::new(()),
            close_after_ubuntu_transaction_review: Cell::new(false),
            installed,
            selected,
            publisher,
            source_caption,
            source,
            destination_caption,
            destination,
            notice,
            spinner,
            open,
            check_updates,
            backup_options,
            export_ubuntu_backup,
            restore_ubuntu_backup,
            launch,
            launch_options,
            arch_desktop,
            launch_microphone,
            launch_clipboard,
            launch_hardware_graphics,
            remember_ubuntu_wallet,
            forget_ubuntu_wallet,
            ubuntu_terminal,
            documents_group,
            documents,
            document_options,
            app_links,
            install,
            install_options,
            install_ubuntu,
            resume_ubuntu,
            services,
            service_ports,
            user_services,
            ubuntu_publisher,
            ubuntu_feed_options,
            add_ubuntu_feed,
            reinstall_ubuntu,
            reconfigure_ubuntu,
            update,
            native_feed_options,
            manage_native_feed,
            remove,
            remove_unused,
            cleanup_options,
            remove_saved_configuration,
        });
        view.connect();
        if view.root.is_none() {
            view.watch_ubuntu_desktop_requests();
        }
        let weak = Rc::downgrade(&view);
        view.manage_native_feed.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let name = {
                let state = view.state.borrow();
                let Selection::Local(identity) = &state.selection else {
                    return;
                };
                if state.busy || state.confirming {
                    return;
                }
                let Some(app) = managed_local(&state, identity) else {
                    return;
                };
                if app.name == crate::native_chatgpt::NAME {
                    return;
                }
                app.name.clone()
            };
            view.start(Task::ReadNativeFeed(name));
        });
        let weak = Rc::downgrade(&view);
        view.add_ubuntu_feed.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let package = {
                let state = view.state.borrow();
                let Selection::Ubuntu(package) = &state.selection else {
                    return;
                };
                if state.busy || state.confirming {
                    return;
                }
                package.clone()
            };
            view.start(Task::ReadUbuntuFeed(package));
        });
        let weak = Rc::downgrade(&view);
        view.reinstall_ubuntu.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let package = {
                let state = view.state.borrow();
                let Selection::Ubuntu(package) = &state.selection else {
                    return;
                };
                if view.root.is_some()
                    || state.busy
                    || state.confirming
                    || !state.can_reinstall_ubuntu(package)
                {
                    return;
                }
                package.clone()
            };
            view.confirm_ubuntu_operation(UbuntuConfirmation::Reinstall(package));
        });
        let weak = Rc::downgrade(&view);
        view.reconfigure_ubuntu.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let package = {
                let state = view.state.borrow();
                let Selection::Ubuntu(package) = &state.selection else {
                    return;
                };
                if view.root.is_some() || state.busy || state.confirming
                    || !state.container_ready(package.release)
                {
                    return;
                }
                package.clone()
            };
            let mut details = format!(
                "{} · {} · {}\n\nUbuntu will reopen package setup so you can change its settings. Its setup scripts may restart services in this Ubuntu environment. Ubuntu may install graphical configuration tools from its signed repositories.",
                package.version, package.architecture, package.release,
            );
            if !ubuntu::viewer_available() {
                details.push_str(" Arch DEB will ask for administrator approval to install TigerVNC Viewer from Arch Extra.");
            }
            view.confirm(
                &format!("Reconfigure {}?", package.name),
                &details,
                "Reconfigure package",
                Action::ReconfigureUbuntu(package),
            );
        });
        for (button, mode) in [
            (&view.launch, SessionPreference::Automatic),
            (&launch_x11, SessionPreference::X11),
            (&launch_wayland, SessionPreference::Wayland),
        ] {
            let weak = Rc::downgrade(&view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade()
                    && let Err(error) = view.launch_selected(mode)
                {
                    view.show_message(&format!("{error:#}"), true);
                }
            });
        }
        let weak = Rc::downgrade(&view);
        view.arch_desktop.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.confirm_arch_desktop();
            }
        });
        let weak = Rc::downgrade(&view);
        open_folder.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_selected_documents(Some(ArchDocumentKind::Folder));
            }
        });
        let weak = Rc::downgrade(&view);
        view.launch_microphone.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Err(error) = view.confirm_ubuntu_microphone_launch()
            {
                view.show_message(&format!("{error:#}"), true);
            }
        });
        let weak = Rc::downgrade(&view);
        view.launch_clipboard.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.confirm_ubuntu_clipboard_launch();
            }
        });
        let weak = Rc::downgrade(&view);
        view.launch_hardware_graphics.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Err(error) = view.confirm_ubuntu_hardware_graphics_launch()
            {
                view.show_message(&format!("{error:#}"), true);
            }
        });
        let weak = Rc::downgrade(&view);
        view.remember_ubuntu_wallet.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.remember_ubuntu_wallet();
            }
        });
        let weak = Rc::downgrade(&view);
        view.forget_ubuntu_wallet.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.forget_ubuntu_wallet();
            }
        });
        view.render();
        view
    }

    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.check_updates.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.check_all_updates();
            }
        });
        let weak = Rc::downgrade(self);
        self.export_ubuntu_backup.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(release) = view.selected_ready_ubuntu_environment()
            {
                view.choose_ubuntu_backup(Some(release));
            }
        });
        let weak = Rc::downgrade(self);
        self.restore_ubuntu_backup.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.choose_ubuntu_backup(None);
            }
        });
        let weak = Rc::downgrade(self);
        self.app_links.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.show_app_links();
            }
        });
        let weak = Rc::downgrade(self);
        self.managed.connect_selected_notify(move |menu| {
            if let Some(view) = weak.upgrade()
                && !view.syncing_managed.get()
            {
                view.select_installed(menu.selected());
            }
        });
        let weak = Rc::downgrade(self);
        self.open.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_file();
            }
        });
        let weak = Rc::downgrade(self);
        self.documents.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_selected_documents(None);
            }
        });
        let weak = Rc::downgrade(self);
        self.ubuntu_terminal.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Err(error) = view.open_ubuntu_terminal()
            {
                view.show_message(&format!("{error:#}"), true);
            }
        });
        let weak = Rc::downgrade(self);
        self.install.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.install_selected();
            }
        });
        let weak = Rc::downgrade(self);
        self.install_ubuntu.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_install_options();
            }
        });
        let weak = Rc::downgrade(self);
        self.resume_ubuntu.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                let pending = view.state.borrow().pending_configuration().collect();
                view.confirm_ubuntu_operation(UbuntuConfirmation::Resume(pending));
            }
        });
        let weak = Rc::downgrade(self);
        self.user_services.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.show_user_services();
            }
        });
        let weak = Rc::downgrade(self);
        self.services.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let (release, operation) = {
                let state = view.state.borrow();
                let Selection::UbuntuEnvironment(release) = state.selection
                else {
                    return;
                };
                if view.root.is_some() || state.confirming || state.busy {
                    return;
                }
                let Some(operation) = state.service_action(release) else {
                    return;
                };
                (release, operation)
            };
            let action = Action::UbuntuServices(release, operation);
            match operation {
                UbuntuServiceAction::Enable => view.confirm(
                    &format!("Enable services in {release}?"),
                    "Arch DEB will prepare systemd from Ubuntu’s signed repositories and preserve this environment’s packages and files. Enabled services can keep running after you close the installer.",
                    "Enable services",
                    action,
                ),
                UbuntuServiceAction::Start => view.start(Task::Apply(action)),
                UbuntuServiceAction::Stop => view.confirm(
                    &format!("Stop services in {release}?"),
                    "Ubuntu will stop the running services in this environment.",
                    "Stop services",
                    action,
                ),
            }
        });
        let weak = Rc::downgrade(self);
        self.service_ports.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.show_service_ports();
            }
        });
        let weak = Rc::downgrade(self);
        self.ubuntu_publisher.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let package = {
                let state = view.state.borrow();
                let Selection::Ubuntu(package) = &state.selection else {
                    return;
                };
                if state.busy || state.confirming {
                    return;
                }
                package.clone()
            };
            if package.publisher.is_some() {
                view.start(Task::CheckUbuntuPublisher(package));
            } else {
                view.start(Task::CheckUbuntuApt(package));
            }
        });
        let weak = Rc::downgrade(self);
        self.update.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                let request = {
                    let state = view.state.borrow();
                    if let Some(scope) = state.selection.ubuntu_release() {
                        let repair = state.restart_recovery(scope).cloned();
                        drop(state);
                        if let Some(plan) = repair {
                            view.confirm(
                                &format!("Repair {}?", plan.release),
                                "Arch DEB will create a local copy of this Ubuntu environment, check that it starts, and keep the original. The copy includes installed packages, settings, and files.",
                                "Repair Ubuntu",
                                Action::RepairUbuntuRestart(plan),
                            );
                        } else {
                            view.confirm_ubuntu_operation(UbuntuConfirmation::Update(scope));
                        }
                        return;
                    }
                    match &state.selection {
                        Selection::Code => Some(Request::CheckUpdates),
                        Selection::Local(identity) => managed_local(&state, identity)
                            .map(|app| Request::CheckPublisher(app.name.clone())),
                        _ => None,
                    }
                };
                if let Some(request) = request {
                    view.handle_request(request);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.remove.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.confirm_remove();
            }
        });
        let weak = Rc::downgrade(self);
        self.remove_unused.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(release) = view.selected_ready_ubuntu_environment()
            {
                view.start(Task::Apply(Action::RemoveUnusedUbuntu(release)));
            }
        });
        let weak = Rc::downgrade(self);
        self.remove_saved_configuration.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(release) = view.selected_ready_ubuntu_environment()
            {
                view.start(Task::ReadSavedUbuntuConfiguration(release));
            }
        });
        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if view.state.borrow().busy {
                if let Some(dialog) = view.respond_to_ubuntu_transaction(false) {
                    view.close_after_ubuntu_transaction_review.set(true);
                    dialog.destroy();
                }
                return glib::Propagation::Stop;
            }
            let updates_dialog = view.updates_dialog.borrow_mut().take();
            if let Some(dialog) = updates_dialog {
                dialog.destroy();
            }
            if view.root.is_none() {
                ubuntu_ports::close_all();
                if let Some(dialog) = view.service_ports_dialog.borrow_mut().take() {
                    view.state.borrow_mut().confirming = false;
                    dialog.window.destroy();
                }
                if let Some(dialog) = view.user_services_dialog.borrow_mut().take() {
                    view.state.borrow_mut().confirming = false;
                    dialog.window.destroy();
                }
            }
            if ubuntu::displays_open() {
                view.hide_until_displays_close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    fn hide_until_displays_close(self: &Rc<Self>) {
        self.window.set_visible(false);
        if self.watching_displays.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(250), move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if view.window.is_visible() {
                view.watching_displays.set(false);
                return glib::ControlFlow::Break;
            }
            if view.state.borrow().busy
                || view.ubuntu_browser_prompt.borrow().is_some()
                || view.ubuntu_print_prompt.borrow().is_some()
                || ubuntu::displays_open()
            {
                return glib::ControlFlow::Continue;
            }
            view.watching_displays.set(false);
            // A launcher can own a window that was never presented. A close
            // request there may leave it registered with the application.
            view.window.destroy();
            glib::ControlFlow::Break
        });
    }

    fn watch_ubuntu_desktop_requests(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(200), move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            view.check_ubuntu_browser_requests();
            view.check_ubuntu_print_requests();
            glib::ControlFlow::Continue
        });
    }

    fn check_ubuntu_browser_requests(self: &Rc<Self>) {
        let prompt = self.ubuntu_browser_prompt.borrow();
        if let Some(current) = prompt.as_ref() {
            let expired = (!current.request.is_active()).then(|| current.cancel.clone());
            drop(prompt);
            if let Some(cancel) = expired {
                cancel.cancel();
            }
            return;
        }
        drop(prompt);
        let mut state = self.state.borrow_mut();
        if state.busy || state.confirming {
            return;
        }
        let Some(request) = ubuntu_browser::take_request().filter(BrowserRequest::is_active) else {
            return;
        };
        if request.is_code_update() {
            drop(state);
            if self.root.is_none() {
                self.window.present();
                self.start(Task::CheckUbuntuCodeUpdate(request));
            }
            return;
        }
        let Some(url) = request.url() else {
            return;
        };
        state.confirming = true;
        drop(state);

        let dialog = gtk::AlertDialog::builder()
            .message("Open this link in your Arch browser?")
            .detail(format!(
                "An app in {} wants to open this address.\n\n{url}",
                request.release()
            ))
            .modal(true)
            .build();
        dialog.set_buttons(&["Cancel", "Open in Browser"]);
        dialog.set_cancel_button(0);
        dialog.set_default_button(0);

        let cancel = gio::Cancellable::new();
        *self.ubuntu_browser_prompt.borrow_mut() = Some(UbuntuBrowserPrompt {
            request,
            cancel: cancel.clone(),
        });
        // A shortcut can start an Ubuntu viewer with the installer hidden.
        let parent = self.window.is_visible().then_some(&self.window);
        let hold = self.window.application().map(|app| app.hold());
        let weak = Rc::downgrade(self);
        dialog.choose(parent, Some(&cancel), move |decision| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let Some(prompt) = view.ubuntu_browser_prompt.borrow_mut().take() else {
                return;
            };
            view.state.borrow_mut().confirming = false;
            if decision == Ok(1)
                && prompt.request.is_active()
                && let Some(url) = prompt.request.url()
            {
                let launch_context =
                    gtk::prelude::WidgetExt::display(&view.window).app_launch_context();
                let weak = Rc::downgrade(&view);
                gio::AppInfo::launch_default_for_uri_async(
                    url,
                    Some(&launch_context),
                    gio::Cancellable::NONE,
                    move |result| {
                        let _hold = hold;
                        if result.is_err()
                            && let Some(view) = weak.upgrade()
                        {
                            view.window.present();
                            view.show_message("Arch could not open the default browser.", true);
                        }
                    },
                );
            }
            view.handle_queued_request();
        });
    }

    fn check_ubuntu_print_requests(self: &Rc<Self>) {
        let prompt = self.ubuntu_print_prompt.borrow();
        if let Some(current) = prompt.as_ref() {
            let cancel = (!current.request.is_live()).then(|| current.cancel.clone());
            drop(prompt);
            if let Some(cancel) = cancel {
                cancel.cancel();
            }
            return;
        }
        drop(prompt);

        let mut state = self.state.borrow_mut();
        if state.busy || state.confirming {
            return;
        }
        let Some(request) = ubuntu_print_relay::take_request().filter(PrintRequest::is_live) else {
            return;
        };
        state.confirming = true;
        drop(state);

        let request = Rc::new(request);
        let cancel = gio::Cancellable::new();
        *self.ubuntu_print_prompt.borrow_mut() = Some(UbuntuPrintPrompt {
            request: request.clone(),
            cancel: cancel.clone(),
        });
        let printer = gtk::PrintDialog::builder()
            .title(format!("Print from {} on Arch", request.release()))
            .modal(true)
            .build();
        let file = gio::File::for_path(request.path());
        let parent = self.window.is_visible().then_some(&self.window);
        let hold = self.window.application().map(|app| app.hold());
        let view = Rc::downgrade(self);
        // Keeping the request alive keeps the private PDF available until the
        // native dialog has canceled or submitted the job.
        printer.print_file(parent, None, &file, Some(&cancel), move |result| {
            let _hold = hold;
            if let Some(view) = view.upgrade() {
                view.ubuntu_print_prompt.borrow_mut().take();
                view.state.borrow_mut().confirming = false;
                match result {
                    Ok(()) => view.show_message("Print job submitted on Arch.", false),
                    Err(error)
                        if request.is_live()
                            && !error.matches(gtk::DialogError::Cancelled)
                            && !error.matches(gtk::DialogError::Dismissed) =>
                    {
                        view.window.present();
                        view.show_message(
                            &format!("Could not print the Ubuntu document. {error}"),
                            true,
                        );
                    }
                    Err(_) => (),
                }
                view.render();
                view.handle_queued_request();
            }
        });
    }

    fn render(&self) {
        let state = self.state.borrow();
        let filename = state
            .file
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy());
        self.selected
            .set_text(filename.as_deref().unwrap_or("No file selected"));
        self.installed.set_text("—");
        self.publisher.set_text("—");
        self.publisher.remove_css_class("installer-verified");
        self.set_source(None);
        self.launch.set_visible(false);
        self.launch_options.set_visible(false);
        self.launch_microphone.set_visible(false);
        self.launch_clipboard.set_visible(false);
        self.launch_hardware_graphics.set_visible(false);
        self.remember_ubuntu_wallet.set_visible(false);
        self.forget_ubuntu_wallet.set_visible(false);
        self.ubuntu_terminal.set_visible(false);
        self.documents_group.set_visible(false);
        self.document_options.set_visible(false);
        self.documents.set_label("_Files…");
        self.app_links.set_visible(false);
        self.install.set_label("_Install");
        self.install.set_use_underline(true);
        self.install.add_css_class("suggested-action");
        self.install.set_visible(false);
        self.install_options.set_visible(false);
        self.destination_caption.set_visible(false);
        self.destination.set_visible(false);
        self.resume_ubuntu.set_visible(
            self.root.is_none() && state.pending_configuration().next().is_some() && !state.busy,
        );
        self.services.set_visible(false);
        self.service_ports.set_visible(false);
        self.user_services.set_visible(false);
        self.update.set_label("_Update");
        self.update.set_use_underline(true);
        self.update.add_css_class("suggested-action");
        self.update.set_visible(false);
        self.native_feed_options.set_visible(false);
        self.ubuntu_publisher.set_visible(false);
        self.ubuntu_feed_options.set_visible(false);
        self.add_ubuntu_feed.set_visible(false);
        self.reinstall_ubuntu.set_visible(false);
        self.reconfigure_ubuntu.set_visible(false);
        self.remove.set_label("_Uninstall");
        self.remove.set_use_underline(true);
        self.remove.set_visible(false);
        self.remove_unused.set_visible(false);
        self.cleanup_options.set_visible(false);
        self.backup_options.set_visible(self.root.is_none());
        self.backup_options
            .set_sensitive(!state.busy && !state.confirming);
        self.export_ubuntu_backup.set_visible(
            matches!(state.selection, Selection::UbuntuEnvironment(release)
                if state.container_ready(release)),
        );
        match &state.selection {
            Selection::Overview | Selection::Loading => {
                self.product.set_text("Debian packages");
                self.edition
                    .set_text(if state.busy && state.file.is_some() {
                        "Reading package information…"
                    } else {
                        "Install and manage packages in Arch or Ubuntu"
                    });
            }
            Selection::Code => self.render_code(&state),
            Selection::Local(identity) => self.render_local(&state, identity),
            Selection::Ubuntu(package) => self.render_ubuntu(&state, package),
            Selection::UbuntuEnvironment(scope) => self.render_ubuntu_environment(&state, *scope),
        }
        self.render_install_destination(&state);
        self.spinner.set_visible(state.busy);
        self.spinner.set_spinning(state.busy);
        self.open.set_sensitive(!state.busy);
        self.check_updates
            .set_sensitive(!state.busy && !state.confirming);
        self.managed.set_sensitive(!state.busy);
        if let Some(dialog) = self.documents_dialog.borrow().as_ref() {
            dialog.render(&state);
        }
        if let Some(dialog) = self.app_links_dialog.borrow().as_ref() {
            dialog.render(state.busy);
        }
        if let Some(dialog) = self.service_ports_dialog.borrow().as_ref() {
            dialog.render(state.busy);
        }
        if let Some(dialog) = self.user_services_dialog.borrow().as_ref() {
            dialog.render(state.busy);
        }
        drop(state);
        self.render_installed_choices();
    }

    fn render_install_destination(&self, state: &State) {
        if state.file.is_none() {
            return;
        }
        let compatibility = state.reviewed_ubuntu_install();
        self.install_options.set_visible(
            self.root.is_none()
                && (compatibility.is_some()
                    || match &state.selection {
                        Selection::Code => state.reviewed_code.is_some(),
                        Selection::Local(_) => {
                            state.reviewed_local.as_ref().is_some_and(|review| {
                                review.ubuntu_blocked.is_none()
                                    && review.native.mozilla_snap_transition.is_none()
                            })
                        }
                        _ => false,
                    }),
        );
        self.install_options
            .set_sensitive(!state.busy && !state.confirming);
        if !self.install.is_visible() {
            return;
        }
        let route = if let Some(review) = compatibility {
            match review.destination(state) {
                UbuntuInstallDestination::Ready(release) => {
                    let mut route = format!("{release} compatibility");
                    if !state.ubuntu_environments.contains(&release) {
                        route.push_str(" · One-time setup");
                    }
                    route
                }
                UbuntuInstallDestination::Choose(_) => "Choose a compatibility environment".into(),
            }
        } else {
            let native = match &state.selection {
                Selection::Code => state.reviewed_code.is_some(),
                Selection::Local(_) => state.reviewed_local.as_ref().is_some_and(|review| {
                    review.native.blocked.is_none()
                        && review.native.existing.is_none()
                        && review.native.mozilla_snap_transition.is_none()
                }),
                _ => false,
            };
            if !native {
                return;
            }
            "Arch Linux (pacman)".into()
        };
        self.destination.set_text(&route);
        self.destination_caption.set_visible(true);
        self.destination.set_visible(true);
    }

    fn render_ubuntu(&self, state: &State, package: &ubuntu::Package) {
        self.product.set_text(&package.name);
        let details = ubuntu_package_details(package);
        self.edition.set_text(&details);
        let available = !state.busy;
        let linked = package.publisher.is_some();
        self.installed.set_text(&package.version);
        if let Some(publisher) = &package.publisher {
            if package.publisher_verified {
                self.publisher.set_text("Matches signed feed");
                self.publisher.add_css_class("installer-verified");
            } else {
                self.publisher.set_text("Signed publisher feed");
            }
            self.set_source(Some(publisher));
        } else {
            self.set_source(Some("Ubuntu APT sources"));
        }
        self.update.remove_css_class("suggested-action");
        self.ubuntu_publisher.set_label("Update _app…");
        self.ubuntu_publisher.add_css_class("suggested-action");
        self.ubuntu_publisher.set_tooltip_text(Some(if linked {
            "Check this app’s signed publisher feed"
        } else {
            "Check this app in Ubuntu’s configured signed APT sources"
        }));
        self.launch.set_visible(package.launchable);
        self.launch.set_sensitive(available);
        self.launch_options.set_visible(package.launchable);
        self.launch_options.set_sensitive(available);
        let container_launch = self.root.is_none() && package.launchable;
        self.arch_desktop
            .set_visible(container_launch && ubuntu::arch_desktop_supported(package));
        self.arch_desktop
            .set_label(if ubuntu::arch_desktop_enabled(package) {
                "Use Ubuntu session…"
            } else {
                "Use Arch desktop and keychain…"
            });
        self.arch_desktop
            .set_sensitive(available && !state.confirming);
        self.launch_microphone.set_visible(container_launch);
        self.launch_clipboard.set_visible(container_launch);
        self.launch_hardware_graphics
            .set_visible(container_launch && ubuntu::hardware_graphics_available(package.release));
        let keyring = container_launch
            && state.container_ready(package.release)
            && ubuntu::wallet_available();
        self.remember_ubuntu_wallet.set_visible(keyring);
        self.forget_ubuntu_wallet.set_visible(keyring);
        self.remember_ubuntu_wallet
            .set_sensitive(available && !state.confirming);
        self.forget_ubuntu_wallet
            .set_sensitive(available && !state.confirming);
        self.documents_group.set_visible(self.root.is_none());
        self.documents.set_sensitive(available);
        if self.root.is_none() && ubuntu::arch_desktop_enabled(package) {
            let mut files = ArchDocumentKind::File.entries(package).peekable();
            let folders = ArchDocumentKind::Folder.entries(package).next().is_some();
            if files.peek().is_some() {
                let multiple =
                    files.any(|entry| entry.documents.as_ref().is_some_and(|files| files.multiple));
                self.documents.set_label(if multiple {
                    "_Open files…"
                } else {
                    "_Open file…"
                });
                self.document_options.set_visible(folders);
                self.document_options
                    .set_sensitive(available && !state.confirming);
            } else if folders {
                self.documents.set_label("_Open folder…");
            }
        }
        self.app_links
            .set_visible(self.root.is_none() && !package.link_handlers.is_empty());
        self.app_links.set_sensitive(available && !state.confirming);
        self.user_services.set_visible(
            self.root.is_none()
                && state.container_ready(package.release)
                && state.services_running(package.release).is_some(),
        );
        self.user_services
            .set_sensitive(available && !state.confirming);
        self.update.set_label("Update Ubu_ntu");
        self.update.set_visible(true);
        self.update.set_sensitive(available);
        self.ubuntu_publisher.set_visible(true);
        self.ubuntu_publisher.set_sensitive(available);
        let container = self.root.is_none();
        let configure_feed = container;
        let reinstall = container && state.can_reinstall_ubuntu(package);
        let reconfigure = container && state.container_ready(package.release);
        self.add_ubuntu_feed.set_label(if linked {
            "Change update feed…"
        } else {
            "Add update feed…"
        });
        self.add_ubuntu_feed.set_visible(configure_feed);
        self.reinstall_ubuntu.set_visible(reinstall);
        self.reconfigure_ubuntu.set_visible(reconfigure);
        self.ubuntu_feed_options
            .set_visible(configure_feed || reinstall || reconfigure);
        self.ubuntu_feed_options.set_sensitive(available);
        self.remove.set_visible(true);
        self.remove.set_sensitive(available);
    }

    fn render_ubuntu_environment(&self, state: &State, release: Release) {
        self.product.set_text(&release.to_string());
        if state.restart_recovery(release).is_some() {
            self.edition.set_text("Container · Restart repair needed");
            self.update.set_label("_Repair Ubuntu…");
            self.update.set_visible(true);
            self.update.set_sensitive(!state.busy);
            return;
        }
        let mut details = Architecture::native().map_or_else(
            |_| "Container".to_owned(),
            |architecture| format!("Container · {architecture}"),
        );
        let available = !state.busy;
        if self.root.is_none() {
            self.ubuntu_terminal.set_visible(true);
            self.ubuntu_terminal
                .set_sensitive(available && !state.confirming && state.container_ready(release));
            if let Some(running) = state.services_running(release) {
                details.push_str(if running {
                    " · Services running"
                } else {
                    " · Services stopped"
                });
            }
            if let Some(operation) = state.service_action(release) {
                let button = match operation {
                    UbuntuServiceAction::Enable => "Enable _services…",
                    UbuntuServiceAction::Start => "Start _services",
                    UbuntuServiceAction::Stop => "Stop _services…",
                };
                self.services.set_label(button);
                self.services.set_visible(true);
                self.services.set_sensitive(available && !state.confirming);
            }
            self.service_ports
                .set_visible(state.service_ports_available(release));
            self.service_ports
                .set_sensitive(available && !state.confirming);
        }
        self.edition.set_text(&details);
        self.set_source(Some("Ubuntu APT sources"));
        self.update.set_label("Update Ubu_ntu");
        self.update.set_visible(true);
        self.update.set_sensitive(available);
        self.documents_group.set_visible(self.root.is_none());
        self.documents.set_sensitive(available);
        let cleanup = self.root.is_none() && state.container_ready(release);
        self.remove_unused.set_visible(cleanup);
        self.remove_unused.set_sensitive(available);
        self.cleanup_options.set_visible(cleanup);
        self.cleanup_options.set_sensitive(available);
    }

    fn render_code(&self, state: &State) {
        self.product.set_text("Visual Studio Code");
        self.edition.set_text("Stable · amd64");
        let managed = state
            .status
            .as_ref()
            .and_then(|status| status.version.as_deref());
        let existing = state
            .status
            .as_ref()
            .and_then(|status| status.existing_provider.as_deref());
        match (managed, existing) {
            (Some(version), _) => self.installed.set_text(version),
            (None, Some(provider)) => self
                .installed
                .set_text(&format!("Managed by another package ({provider})")),
            _ if state.status.is_some() => self.installed.set_text("Not installed"),
            _ if state.busy => self.installed.set_text("Checking…"),
            _ => self.installed.set_text("Unavailable"),
        }
        if let Some(details) = state.reviewed_ubuntu_installation_details() {
            self.installed.set_text(&details);
        }
        if let Some(review) = &state.reviewed_code {
            self.selected.set_text(&review.native.version);
            self.publisher.set_text("Microsoft · signature verified");
            self.publisher.add_css_class("installer-verified");
            self.set_source(Some(crate::vscode_feed::REPOSITORY));
        } else if state.file.is_some() {
            self.publisher.set_text("Verification required");
        } else if managed.is_some() {
            self.publisher.set_text("Microsoft · signed feed");
            self.set_source(Some(crate::vscode_feed::REPOSITORY));
        }
        let rollback = state.code_rollback_from().is_some();
        let ubuntu = state.reviewed_ubuntu_install().is_some();
        self.install.set_visible(managed.is_none() || rollback);
        if rollback {
            self.install.set_label("Install _Older Version…");
            self.install.remove_css_class("suggested-action");
        }
        self.install.set_sensitive(
            !state.busy
                && !state.confirming
                && state.file.is_some()
                && state.status.is_some()
                && existing.is_none()
                && (ubuntu
                    || rollback
                    || managed.is_none()
                        && state
                            .reviewed_code
                            .as_ref()
                            .is_some_and(|review| review.native.rollback_from().is_none())),
        );
        self.update.set_visible(managed.is_some());
        self.update.set_sensitive(!state.busy);
        let replacing = managed.is_none() && existing.is_some_and(can_remove_existing);
        self.remove.set_visible(managed.is_some() || replacing);
        self.remove.set_label(if replacing {
            "_Remove existing installation"
        } else {
            "_Uninstall"
        });
        self.remove.set_sensitive(!state.busy);
    }

    fn render_local(&self, state: &State, identity: &Identity) {
        self.product.set_text(&identity.title);
        self.edition
            .set_text(&format!("{} · {}", identity.name, identity.architecture));
        let installed = installed_local(state, identity);
        let reviewed = state
            .reviewed_local
            .as_ref()
            .map(|review| review.native.as_ref());
        let existing = reviewed.and_then(|review| review.existing.as_deref());
        self.installed.set_text(&match (installed, existing) {
            (Some(version), _) => version.to_owned(),
            (None, Some(owner)) => format!("Managed by another package ({owner})"),
            (None, None) if state.busy && state.status.is_none() => "Checking…".to_owned(),
            _ => "Not installed".to_owned(),
        });
        if let Some(details) = state.reviewed_ubuntu_installation_details() {
            self.installed.set_text(&details);
        }
        let managed = managed_local(state, identity);
        let native = managed.is_some_and(|app| app.name == "chatgpt-bin");
        let installed_publisher = state
            .file
            .is_none()
            .then(|| state.local_publishers.get(&identity.name))
            .flatten();
        if state.file.is_some() && !native {
            self.selected.set_text(&identity.version);
        }
        match identity.publisher.as_deref() {
            Some(publisher) if identity.name == "chatgpt-bin" => self.publisher.set_text(publisher),
            Some(publisher) => self
                .publisher
                .set_text(&format!("{publisher} · unverified")),
            None => self.publisher.set_text("Unverified local package"),
        }
        if let Some(publisher) = installed_publisher {
            if let Some(name) = publisher.name {
                self.publisher.set_text(&format!("{name} · verified"));
            } else {
                self.publisher.set_text("Matched signed feed");
            }
            self.publisher.add_css_class("installer-verified");
        }
        let source = match &state.file_feed {
            FileFeed::Idle => installed_publisher.map(|publisher| publisher.repository.as_str()),
            FileFeed::Checking => Some("Looking for a signed publisher feed…"),
            FileFeed::Unknown => Some("No known signed feed"),
            FileFeed::Unmatched => Some("This file has no match in the signed feed"),
            FileFeed::Unavailable => Some("Could not check the signed feed"),
            FileFeed::Verified(feed) => {
                self.publisher
                    .set_text(&format!("{} · verified", feed.publisher));
                self.publisher.add_css_class("installer-verified");
                Some(feed.repository.as_str())
            }
            FileFeed::UbuntuVerified {
                publisher,
                repository,
            } => {
                self.publisher
                    .set_text(&format!("{publisher} · matches signed feed"));
                self.publisher.add_css_class("installer-verified");
                Some(repository.as_str())
            }
        };
        self.set_source(if native {
            Some("OpenAI’s signed Arch repository")
        } else {
            source
        });

        if state.file.is_some() && !native {
            let ubuntu = state.reviewed_ubuntu_install().is_some();
            let mozilla_replacement = state
                .reviewed_local
                .as_ref()
                .and_then(|review| review.mozilla_replacement(self.root.as_deref()));
            self.install.set_visible(true);
            if let Some(app) = mozilla_replacement {
                self.install
                    .set_label(&format!("Get {} from _Mozilla…", app.title()));
            } else {
                self.install.set_label(if installed.is_some() && !ubuntu {
                    "_Update from file"
                } else {
                    "_Install"
                });
            }
            if managed.is_some() {
                self.install.remove_css_class("suggested-action");
            }
            self.install.set_sensitive(
                !state.busy
                    && !state.confirming
                    && !native_publisher_check_pending(state, identity)
                    && (mozilla_replacement.is_some()
                        || ubuntu
                        || reviewed.is_some_and(|review| {
                            review.mozilla_snap_transition.is_none()
                                && review.blocked.is_none()
                                && review.existing.is_none()
                        })),
            );
        }
        self.update.set_visible(managed.is_some());
        self.update.set_sensitive(!state.busy);
        self.native_feed_options
            .set_visible(managed.is_some() && !native);
        self.native_feed_options.set_sensitive(!state.busy);
        self.launch.set_visible(
            self.root.is_none()
                && managed.is_some_and(|app| crate::vendor_profile::get(&app.name).is_some()),
        );
        self.launch.set_sensitive(!state.busy);
        let replacing = reviewed.and_then(local_deb::removable_provider).is_some();
        self.remove
            .set_visible((managed.is_some() && !native) || replacing);
        if replacing {
            self.remove.set_label("_Remove existing installation");
        }
        self.remove.set_sensitive(!state.busy);
    }

    fn launch_selected(self: &Rc<Self>, mode: SessionPreference) -> Result<()> {
        let state = self.state.borrow();
        if state.busy || state.confirming || self.root.is_some() {
            return Ok(());
        }
        if let Selection::Ubuntu(package) = &state.selection {
            let package = package.clone();
            drop(state);
            if package.launchable {
                return self.launch_ubuntu(package, mode);
            }
            return Ok(());
        }
        if mode != SessionPreference::Automatic {
            return Ok(());
        }
        let Selection::Local(identity) = &state.selection else {
            return Ok(());
        };
        let Some(profile) =
            managed_local(&state, identity).and_then(|app| crate::vendor_profile::get(&app.name))
        else {
            return Ok(());
        };
        let path = Path::new("/").join(profile.layout.desktop_entry);
        let launcher = gio::DesktopAppInfo::from_filename(path).with_context(|| {
            format!(
                "Could not open the installed launcher for {}.",
                identity.title
            )
        })?;
        let context = gtk::prelude::WidgetExt::display(&self.window).app_launch_context();
        launcher
            .launch(&[], Some(&context))
            .with_context(|| format!("Could not launch {}.", identity.title))?;
        Ok(())
    }

    fn launch_ubuntu(
        self: &Rc<Self>,
        package: Arc<ubuntu::Package>,
        mode: SessionPreference,
    ) -> Result<()> {
        if self.state.borrow().busy {
            return Ok(());
        }
        if package
            .menu_entries
            .iter()
            .filter(|entry| entry.from_dependency)
            .nth(1)
            .is_some()
        {
            self.choose_ubuntu_app(&package, mode, None);
            return Ok(());
        }
        let setup = self.ubuntu_display_setup(
            &package,
            mode,
            default_ubuntu_entry_uses_terminal(&package),
        )?;
        let release = package.release;
        let title = format!("Launch {} in {release}?", package.name);
        let action = Action::LaunchUbuntu(package, mode);
        if setup.is_empty() {
            self.start(Task::Apply(action));
        } else {
            self.confirm(&title, &setup.join("\n\n"), "Set up and launch", action);
        }
        Ok(())
    }

    fn choose_ubuntu_app(
        self: &Rc<Self>,
        package: &ubuntu::Package,
        mode: SessionPreference,
        document: Option<ArchDocumentKind>,
    ) {
        self.state.borrow_mut().confirming = true;
        let title = match document {
            Some(ArchDocumentKind::File) => "Choose an app to open files",
            Some(ArchDocumentKind::Folder) => "Choose an app to open a folder",
            None if mode == SessionPreference::Wayland => "Choose an Ubuntu app for Wayland",
            None => "Choose an Ubuntu app",
        };
        let window = gtk::Window::builder()
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .modal(true)
            .title(title)
            .default_width(420)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&label(&format!("{} · {}", package.name, package.release)));
        let choices = gtk::Box::new(gtk::Orientation::Vertical, 6);
        for entry in package
            .menu_entries
            .iter()
            .filter(|entry| document.is_none_or(|kind| kind.accepts(entry)))
        {
            let button = gtk::Button::with_label(&entry.name);
            let target = UbuntuMenuTarget {
                release: package.release,
                package: package.name.clone(),
                architecture: package.architecture.clone(),
                entry: entry.file.clone(),
                mode,
            };
            let entry = entry.clone();
            let view = Rc::downgrade(self);
            let window = window.downgrade();
            button.connect_clicked(move |_| {
                if let (Some(view), Some(window)) = (view.upgrade(), window.upgrade()) {
                    window.destroy();
                    view.state.borrow_mut().confirming = false;
                    if let Some(kind) = document {
                        view.choose_arch_documents(target.clone(), &entry, kind);
                    } else {
                        view.start(Task::ResolveUbuntuMenu(
                            target.clone(),
                            UbuntuMenuInput::Files(Vec::new()),
                        ));
                    }
                }
            });
            choices.append(&button);
        }
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(320)
            .child(&choices)
            .build();
        body.append(&scroll);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.set_halign(gtk::Align::End);
        let weak_window = window.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        body.append(&cancel);
        let view = Rc::downgrade(self);
        window.connect_close_request(move |_| {
            if let Some(view) = view.upgrade() {
                view.state.borrow_mut().confirming = false;
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        window.set_child(Some(&body));
        window.set_default_widget(Some(&cancel));
        window.present();
    }

    fn open_ubuntu_terminal(self: &Rc<Self>) -> Result<()> {
        let Some(release) = self.selected_ready_ubuntu_environment() else {
            return Ok(());
        };
        let active = ubuntu::terminal_display(release)?;
        let warm = active.is_some();
        let host_window = active.unwrap_or_else(|| SessionPreference::Automatic.cold())
            == SessionKind::HostWayland;
        let mut detail = vec![if host_window {
            "The terminal uses this Ubuntu compatibility environment.".to_owned()
        } else if warm {
            "The terminal opens in this environment’s existing private window.".to_owned()
        } else {
            "The terminal opens in a private window for this Ubuntu release.".to_owned()
        }];
        if !warm && !host_window && !ubuntu::viewer_available() {
            detail.push("Arch DEB will ask for administrator approval to install TigerVNC Viewer from Arch Extra.".to_owned());
        }
        let packages = if warm {
            "terminal package"
        } else {
            "terminal and graphical session packages"
        };
        detail.push(format!(
            "APT may install the {packages} from the signed {release} repositories."
        ));
        self.confirm(
            &format!("Open Ubuntu Terminal in {release}?"),
            &detail.join("\n\n"),
            "Open terminal",
            Action::LaunchUbuntuTerminal(release),
        );
        Ok(())
    }

    fn container_launch_selection(&self) -> Option<Arc<ubuntu::Package>> {
        let state = self.state.borrow();
        let Selection::Ubuntu(package) = &state.selection else {
            return None;
        };
        (self.root.is_none() && !state.confirming && !state.busy && package.launchable)
            .then(|| package.clone())
    }

    fn ubuntu_wallet_release(&self) -> Option<Release> {
        let package = self.container_launch_selection()?;
        (self.state.borrow().container_ready(package.release) && ubuntu::wallet_available())
            .then_some(package.release)
    }

    fn confirm_arch_desktop(self: &Rc<Self>) {
        let Some(package) = self.container_launch_selection() else {
            return;
        };
        if !ubuntu::arch_desktop_supported(&package) {
            return;
        }
        if ubuntu::arch_desktop_enabled(&package) {
            self.confirm(
                &format!("Use the Ubuntu session for {}?", package.name),
                "New launches will use this app’s Ubuntu profile and keyring. Close any Arch session windows first.",
                "Use Ubuntu session",
                Action::ConfigureArchDesktop(package, false),
            );
            return;
        }
        let mut details = format!(
            "{} will use your Arch home folder, browser profiles, and desktop keychain on every launch. Close any Ubuntu session windows for this app before switching.\n\nOnly enable this for software you trust with your Arch account. This app runs with libraries shared by the packages installed in {}.",
            package.name, package.release,
        );
        if !ubuntu::arch_desktop_runtime_available() {
            details.push_str("\n\nArch DEB will ask for administrator approval to install Bubblewrap from Arch Extra.");
        }
        self.confirm(
            &format!("Use the Arch desktop and keychain for {}?", package.name),
            &details,
            "Use Arch desktop",
            Action::ConfigureArchDesktop(package, true),
        );
    }

    fn remember_ubuntu_wallet(self: &Rc<Self>) {
        let Some(release) = self.ubuntu_wallet_release() else {
            return;
        };
        let dialog = gtk::Window::builder()
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .modal(true)
            .title(format!("Remember keyring unlock for {release}?"))
            .default_width(470)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&label(&format!(
            "Enter the password you already use for the Ubuntu keyring. Arch DEB saves one password for {release} in your desktop wallet and tries it when you open a new private Ubuntu window. On another computer, enter the original password to unlock the restored Ubuntu keyring."
        )));
        let password = gtk::PasswordEntry::builder().show_peek_icon(false).build();
        let caption = gtk::Label::with_mnemonic("_Ubuntu keyring password");
        caption.set_xalign(0.0);
        caption.set_mnemonic_widget(Some(&password));
        body.append(&caption);
        body.append(&password);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let remember = gtk::Button::with_label("Remember unlock");
        remember.add_css_class("suggested-action");
        remember.set_sensitive(false);
        actions.append(&cancel);
        actions.append(&remember);
        body.append(&actions);
        dialog.set_child(Some(&body));
        dialog.set_default_widget(Some(&cancel));
        self.state.borrow_mut().confirming = true;
        self.render();

        let remember_button = remember.downgrade();
        password.connect_changed(move |entry| {
            if let Some(button) = remember_button.upgrade() {
                button.set_sensitive((1..=1024).contains(&entry.text().len()));
            }
        });
        let weak = Rc::downgrade(self);
        let close_password = password.clone();
        dialog.connect_close_request(move |_| {
            close_password.set_text("");
            if let Some(view) = weak.upgrade() {
                view.state.borrow_mut().confirming = false;
                view.render();
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak_window.upgrade() {
                dialog.close();
            }
        });
        let weak_window = dialog.downgrade();
        let weak = Rc::downgrade(self);
        remember.connect_clicked(move |_| {
            let (Some(view), Some(dialog)) = (weak.upgrade(), weak_window.upgrade()) else {
                password.set_text("");
                return;
            };
            let credential = ubuntu::WalletPassword::new(password.text().into());
            password.set_text("");
            let Ok(credential) = credential else {
                return;
            };
            view.state.borrow_mut().confirming = false;
            dialog.destroy();
            if view.ubuntu_wallet_release() == Some(release) {
                view.start(Task::Apply(Action::RememberUbuntuWallet(
                    release, credential,
                )));
            } else {
                view.show_message(
                    "Select the Ubuntu app again to remember its keyring password.",
                    true,
                );
                view.render();
                view.handle_queued_request();
            }
        });
        dialog.present();
    }

    fn forget_ubuntu_wallet(self: &Rc<Self>) {
        let Some(release) = self.ubuntu_wallet_release() else {
            return;
        };
        self.confirm(
            &format!("Forget keyring unlock for {release}?"),
            "Arch DEB will remove the saved Ubuntu keyring password from your desktop wallet. Future private Ubuntu windows may ask for the original Ubuntu keyring password.",
            "Forget unlock",
            Action::ForgetUbuntuWallet(release),
        );
    }

    fn confirm_ubuntu_microphone_launch(self: &Rc<Self>) -> Result<()> {
        let Some(package) = self.container_launch_selection() else {
            return Ok(());
        };
        let mut detail = vec![
            "Your default Arch microphone input will be shared with apps in this private Ubuntu window until you close the window.".to_owned(),
        ];
        if !ubuntu::reuse_microphone_display(package.release)? {
            detail.extend(self.ubuntu_display_requirements(&package, SessionKind::X11));
        }
        add_terminal_requirement(
            &mut detail,
            &package,
            default_ubuntu_entry_uses_terminal(&package),
        );
        self.confirm(
            &format!("Launch {} with microphone?", package.name),
            &detail.join("\n\n"),
            "Launch with microphone",
            Action::LaunchUbuntuWithMicrophone(package),
        );
        Ok(())
    }

    fn confirm_ubuntu_clipboard_launch(self: &Rc<Self>) {
        let Some(package) = self.container_launch_selection() else {
            return;
        };
        let dialog = gtk::Window::builder()
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .modal(true)
            .title(format!("Launch {} with clipboard sharing?", package.name))
            .default_width(460)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&label(
            "Text you copy on Arch or in the private Ubuntu window is shared both ways until you close the window. To share text you already copied, copy it again after launch.",
        ));
        let microphone = gtk::CheckButton::with_mnemonic("Share _microphone too");
        let microphone_detail = label(
            "Your default Arch microphone input will also be shared with apps in this private Ubuntu window until you close the window.",
        );
        body.append(&microphone);
        body.append(&microphone_detail);
        let status = label("");
        body.append(&status);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let launch = gtk::Button::with_label("Launch with clipboard sharing");
        launch.add_css_class("suggested-action");
        actions.append(&cancel);
        actions.append(&launch);
        body.append(&actions);
        dialog.set_child(Some(&body));
        dialog.set_default_widget(Some(&cancel));
        self.state.borrow_mut().confirming = true;

        let weak = Rc::downgrade(self);
        let reviewed = package.clone();
        let launch_button = launch.clone();
        let update_options = move |microphone: &gtk::CheckButton| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let microphone = microphone.is_active();
            microphone_detail.set_visible(microphone);
            let readiness = ubuntu::reuse_clipboard_display(reviewed.release, microphone);
            launch_button.set_sensitive(readiness.is_ok());
            if readiness.is_err() {
                status.add_css_class("error");
            } else {
                status.remove_css_class("error");
            }
            let message = match readiness {
                Ok(warm) => {
                    let mut requirements = if warm {
                        Vec::new()
                    } else {
                        view.ubuntu_display_requirements(&reviewed, SessionKind::X11)
                    };
                    add_terminal_requirement(
                        &mut requirements,
                        &reviewed,
                        default_ubuntu_entry_uses_terminal(&reviewed),
                    );
                    requirements.join("\n\n")
                }
                Err(error) => format!("{error:#}"),
            };
            status.set_visible(!message.is_empty());
            status.set_text(&message);
        };
        update_options(&microphone);
        let choice = microphone.downgrade();
        let refresh_options = update_options.clone();
        dialog.connect_is_active_notify(move |dialog| {
            if dialog.is_active()
                && let Some(choice) = choice.upgrade()
            {
                refresh_options(&choice);
            }
        });
        microphone.connect_toggled(update_options);

        let weak = Rc::downgrade(self);
        dialog.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                view.state.borrow_mut().confirming = false;
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak_window.upgrade() {
                dialog.close();
            }
        });
        let escape = gtk::EventControllerKey::new();
        let cancel_on_escape = cancel.downgrade();
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(cancel) = cancel_on_escape.upgrade()
            {
                cancel.emit_clicked();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        dialog.add_controller(escape);

        let weak = Rc::downgrade(self);
        let weak_window = dialog.downgrade();
        launch.connect_clicked(move |launch| {
            let (Some(view), Some(dialog)) = (weak.upgrade(), weak_window.upgrade()) else {
                return;
            };
            let mut state = view.state.borrow_mut();
            if !launch.is_sensitive() || !state.confirming || state.busy {
                return;
            }
            state.confirming = false;
            drop(state);
            dialog.destroy();
            view.start(Task::Apply(Action::LaunchUbuntuWithClipboard(
                package.clone(),
                microphone.is_active(),
            )));
        });
        dialog.present();
        cancel.grab_focus();
    }

    fn confirm_ubuntu_hardware_graphics_launch(self: &Rc<Self>) -> Result<()> {
        let Some(package) = self.container_launch_selection() else {
            return Ok(());
        };
        ensure!(
            ubuntu::hardware_graphics_available(package.release),
            "Hardware graphics are unavailable in {}.",
            package.release
        );
        let warm = ubuntu::reuse_hardware_graphics_display(package.release)?;
        let mut detail = vec![if warm {
            "The app will open in the existing private X11 window. Apps in this Ubuntu environment can access its shared AMD graphics render device.".to_owned()
        } else {
            "This private X11 session will share one AMD graphics render device with apps in this Ubuntu environment.".to_owned()
        }];
        if !warm {
            detail.extend(self.ubuntu_display_requirements(&package, SessionKind::X11));
            detail.push(format!(
                "APT may install AMD graphics support from the signed {} repositories.",
                package.release
            ));
        }
        add_terminal_requirement(
            &mut detail,
            &package,
            default_ubuntu_entry_uses_terminal(&package),
        );
        self.confirm(
            &format!("Launch {} with hardware graphics?", package.name),
            &detail.join("\n\n"),
            "Launch with hardware graphics",
            Action::LaunchUbuntuWithHardwareGraphics(package),
        );
        Ok(())
    }

    fn ubuntu_display_setup(
        &self,
        package: &ubuntu::Package,
        mode: SessionPreference,
        terminal: bool,
    ) -> Result<Vec<String>> {
        if mode == SessionPreference::Automatic
            && !terminal
            && ubuntu::arch_desktop_enabled(package)
        {
            return Ok(Vec::new());
        }
        let mut setup = if ubuntu::reuse_display(package.release, mode)? {
            Vec::new()
        } else {
            self.ubuntu_display_requirements(package, mode.cold())
        };
        add_terminal_requirement(&mut setup, package, terminal);
        Ok(setup)
    }

    fn ubuntu_display_requirements(
        &self,
        package: &ubuntu::Package,
        mode: SessionKind,
    ) -> Vec<String> {
        if mode == SessionKind::HostWayland {
            return Vec::new();
        }
        let mut setup = Vec::new();
        let state = self.state.borrow();
        if !ubuntu::viewer_available() {
            setup.push("Arch DEB will ask for administrator approval to install TigerVNC Viewer from Arch Extra.".to_owned());
        }
        let graphics_ready = package.graphics_ready
            || state.ubuntu_installed.iter().any(|current| {
                current.release == package.release
                    && current.name == package.name
                    && current.architecture == package.architecture
                    && current.graphics_ready
            });
        if !graphics_ready {
            let packages = if crate::ubuntu_audio::player().is_some() {
                "graphical session and audio playback packages"
            } else {
                "graphical session packages"
            };
            setup.push(format!(
                "APT will install the {packages} from the signed {} repositories.",
                package.release
            ));
        }
        if mode == SessionKind::Wayland {
            setup.push(format!(
                "On first use, APT may install Weston from the signed {} repositories.",
                package.release
            ));
        }
        setup
    }

    fn show_app_links(self: &Rc<Self>) {
        let package = {
            let mut state = self.state.borrow_mut();
            let Selection::Ubuntu(package) = &state.selection else {
                return;
            };
            if self.root.is_some()
                || state.busy
                || state.confirming
                || package.link_handlers.is_empty()
            {
                return;
            }
            let package = package.clone();
            state.confirming = true;
            package
        };
        let window = gtk::Window::builder()
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .modal(true)
            .title(format!("App links for {}", package.name))
            .default_width(510)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&label(&format!(
            "Enable a link type to offer this app to Arch. Your desktop chooses which handler opens the link. This app opens its links in {}.",
            package.release,
        )));
        let choices = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let mut rows = Vec::new();
        for handler in &package.link_handlers {
            for scheme in &handler.schemes {
                let choice = AppLinkChoice {
                    target: UbuntuMenuTarget {
                        release: package.release,
                        package: package.name.clone(),
                        architecture: package.architecture.clone(),
                        entry: handler.entry.clone(),
                        mode: SessionPreference::X11,
                    },
                    scheme: scheme.clone(),
                };
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                let description = gtk::Box::new(gtk::Orientation::Vertical, 3);
                description.set_hexpand(true);
                let protocol = if scheme == "mailto" {
                    "Email links (mailto:)".to_owned()
                } else {
                    format!("{scheme}://")
                };
                description.append(&label(&protocol));
                let name = label(&handler.name);
                name.add_css_class("dim-label");
                description.append(&name);
                row.append(&description);
                let status = label("Checking…");
                row.append(&status);
                let button =
                    gtk::Button::with_label(&format!("Enable {} links", choice.link_type()));
                button.set_tooltip_text(Some(&handler.name));
                row.append(&button);
                choices.append(&row);
                let index = rows.len();
                let weak = Rc::downgrade(self);
                button.connect_clicked(move |_| {
                    if let Some(view) = weak.upgrade() {
                        view.change_app_link(index);
                    }
                });
                rows.push(AppLinkRow {
                    choice,
                    enabled: Cell::new(None),
                    status,
                    button,
                });
            }
        }
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(320)
            .propagate_natural_height(true)
            .child(&choices)
            .build();
        body.append(&scroll);

        let status = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spinner = gtk::Spinner::new();
        let notice = label("");
        notice.set_hexpand(true);
        let close = gtk::Button::with_label("Close");
        status.append(&spinner);
        status.append(&notice);
        status.append(&close);
        body.append(&status);
        window.set_child(Some(&body));
        window.set_default_widget(Some(&close));
        let dialog = Rc::new(AppLinksDialog {
            package,
            window,
            rows,
            notice,
            spinner,
            close,
        });
        *self.app_links_dialog.borrow_mut() = Some(dialog.clone());

        let weak = Rc::downgrade(self);
        dialog.window.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                if view.state.borrow().busy {
                    return glib::Propagation::Stop;
                }
                view.app_links_dialog.borrow_mut().take();
                view.state.borrow_mut().confirming = false;
                view.render();
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = dialog.window.downgrade();
        dialog.close.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        dialog.window.present();
        self.start_app_links(&dialog, None);
    }

    fn change_app_link(self: &Rc<Self>, index: usize) {
        let Some(dialog) = self.app_links_dialog.borrow().clone() else {
            return;
        };
        if self.state.borrow().busy {
            return;
        }
        let row = &dialog.rows[index];
        if let Some(enabled) = row.enabled.get() {
            self.start_app_links(&dialog, Some((row.choice.clone(), !enabled)));
        }
    }

    fn start_app_links(
        self: &Rc<Self>,
        dialog: &AppLinksDialog,
        change: Option<(AppLinkChoice, bool)>,
    ) {
        dialog.notice.set_text("");
        dialog.notice.remove_css_class("installer-error");
        self.start(Task::AppLinks(AppLinksTask {
            package: dialog.package.clone(),
            choices: dialog.rows.iter().map(|row| row.choice.clone()).collect(),
            change,
        }));
    }

    fn finish_app_links(self: &Rc<Self>, result: CompletedAppLinks) {
        self.state.borrow_mut().busy = false;
        if let Some(dialog) = self.app_links_dialog.borrow().as_ref() {
            let mut unreadable = None;
            let mut current = result.enabled.into_iter();
            for row in &dialog.rows {
                match current.next() {
                    Some(Ok(enabled)) => row.enabled.set(Some(enabled)),
                    Some(Err(error)) => {
                        row.enabled.set(None);
                        unreadable.get_or_insert(error);
                    }
                    None => row.enabled.set(None),
                }
            }
            let message = result
                .change
                .and_then(|message| unreadable.map_or(Ok(message), Err));
            match message {
                Ok(message) => {
                    let message = message.as_deref().unwrap_or_default();
                    dialog.notice.set_text(message);
                    self.show_message(message, false);
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    dialog.notice.set_text(&message);
                    dialog.notice.add_css_class("installer-error");
                    self.show_message(&message, true);
                }
            }
        }
        self.render();
    }

    fn show_service_ports(self: &Rc<Self>) {
        let release = {
            let mut state = self.state.borrow_mut();
            let Selection::UbuntuEnvironment(release) = state.selection else {
                return;
            };
            if self.root.is_some()
                || state.busy
                || state.confirming
                || !state.service_ports_available(release)
            {
                return;
            }
            state.confirming = true;
            release
        };

        let window = gtk::Window::builder()
            .transient_for(&self.window)
            .modal(true)
            .destroy_with_parent(true)
            .title(format!("Local access to {release}"))
            .default_width(500)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&label("Forward an Ubuntu TCP port to 127.0.0.1 on Arch. Only local processes can connect. Closing Arch DEB Installer or stopping Ubuntu services here ends forwarding."));

        let mappings = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let list = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(250)
            .propagate_natural_height(true)
            .child(&mappings)
            .build();
        body.append(&list);

        let fields = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(8)
            .build();
        let ubuntu_port = gtk::Entry::builder()
            .input_purpose(gtk::InputPurpose::Digits)
            .hexpand(true)
            .placeholder_text("1–65535")
            .build();
        let local_port = gtk::Entry::builder()
            .input_purpose(gtk::InputPurpose::Digits)
            .hexpand(true)
            .placeholder_text("Automatic")
            .build();
        local_port.set_tooltip_text(Some(
            "Leave blank or enter 0 to choose an available Arch port.",
        ));
        for (row, (caption, entry)) in [
            ("_Ubuntu TCP port", &ubuntu_port),
            ("_Arch port", &local_port),
        ]
        .into_iter()
        .enumerate()
        {
            let field_label = gtk::Label::with_mnemonic(caption);
            field_label.set_xalign(0.0);
            field_label.set_mnemonic_widget(Some(entry));
            fields.attach(&field_label, 0, row as i32, 1, 1);
            fields.attach(entry, 1, row as i32, 1, 1);
        }
        body.append(&fields);

        let status = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spinner = gtk::Spinner::new();
        let notice = label("");
        notice.set_hexpand(true);
        let close = gtk::Button::with_label("Close");
        let forward = gtk::Button::with_label("Forward port");
        forward.add_css_class("suggested-action");
        for widget in [
            spinner.upcast_ref::<gtk::Widget>(),
            notice.upcast_ref(),
            close.upcast_ref(),
            forward.upcast_ref(),
        ] {
            status.append(widget);
        }
        body.append(&status);
        window.set_child(Some(&body));
        window.set_default_widget(Some(&close));

        let dialog = Rc::new(ServicePortsDialog {
            release,
            window,
            mappings,
            fields,
            ubuntu_port,
            local_port,
            notice,
            spinner,
            forward,
            close,
        });
        *self.service_ports_dialog.borrow_mut() = Some(dialog.clone());
        for entry in [&dialog.ubuntu_port, &dialog.local_port] {
            let weak = Rc::downgrade(self);
            entry.connect_changed(move |_| {
                if let Some(view) = weak.upgrade()
                    && let Some(dialog) = view.service_ports_dialog.borrow().as_ref()
                {
                    dialog.render(view.state.borrow().busy);
                }
            });
        }
        let weak = Rc::downgrade(self);
        dialog.forward.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let ports = view
                .service_ports_dialog
                .borrow()
                .as_ref()
                .and_then(|dialog| dialog.requested_ports());
            if let Some((local_port, ubuntu_port)) = ports {
                view.change_service_port(
                    release,
                    ServicePortAction::Forward {
                        local_port,
                        ubuntu_port,
                    },
                );
            }
        });
        let weak = Rc::downgrade(self);
        dialog.window.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                if view.state.borrow().busy {
                    return glib::Propagation::Stop;
                }
                view.service_ports_dialog.borrow_mut().take();
                view.state.borrow_mut().confirming = false;
                view.render();
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = dialog.window.downgrade();
        dialog.close.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        dialog.window.present();
        self.start(Task::ServicePorts(release, ServicePortAction::List));
    }

    fn change_service_port(self: &Rc<Self>, release: Release, action: ServicePortAction) {
        let state = self.state.borrow();
        let active_dialog = self
            .service_ports_dialog
            .borrow()
            .as_ref()
            .is_some_and(|dialog| dialog.release == release);
        if !active_dialog || state.busy || !state.service_ports_available(release) {
            return;
        }
        drop(state);
        self.start(Task::ServicePorts(release, action));
    }

    fn finish_service_ports(self: &Rc<Self>, completed: CompletedServicePorts) {
        self.state.borrow_mut().busy = false;
        if let Some(dialog) = self
            .service_ports_dialog
            .borrow()
            .as_ref()
            .filter(|dialog| dialog.release == completed.release)
        {
            while let Some(child) = dialog.mappings.first_child() {
                dialog.mappings.remove(&child);
            }
            if completed.mappings.is_empty() {
                dialog
                    .mappings
                    .append(&label("No ports are being forwarded."));
            }
            for port in completed.mappings {
                let release = port.release;
                let local_port = port.local_port;
                let address = format!("127.0.0.1:{local_port}");
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                let endpoint = label(&address);
                endpoint.set_selectable(true);
                row.append(&endpoint);
                let guest = label(&format!("Ubuntu TCP {}", port.ubuntu_port));
                guest.set_hexpand(true);
                row.append(&guest);
                let stop = gtk::Button::with_label("Stop forwarding");
                stop.update_property(&[gtk::accessible::Property::Label(&format!(
                    "Stop forwarding {address}"
                ))]);
                let weak = Rc::downgrade(self);
                stop.connect_clicked(move |_| {
                    if let Some(view) = weak.upgrade() {
                        view.change_service_port(release, ServicePortAction::Stop(local_port));
                    }
                });
                row.append(&stop);
                dialog.mappings.append(&row);
            }
            match completed.message {
                Ok(message) => dialog.show_message(&message, false),
                Err(error) => dialog.show_message(&format!("{error:#}"), true),
            }
        }
        self.render();
        self.handle_queued_request();
    }

    fn show_user_services(self: &Rc<Self>) {
        let (package, running) = {
            let mut state = self.state.borrow_mut();
            let Selection::Ubuntu(package) = &state.selection else {
                return;
            };
            if self.root.is_some()
                || state.busy
                || state.confirming
                || !state.container_ready(package.release)
            {
                return;
            }
            let Some(running) = state.services_running(package.release) else {
                return;
            };
            let package = package.clone();
            state.confirming = true;
            (package, running)
        };
        let window = gtk::Window::builder()
            .title(format!("User services for {}", package.name))
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .modal(true)
            .default_width(510)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&label(&ubuntu_package_details(&package)));
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 10);
        body.append(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .max_content_height(290)
                .propagate_natural_height(true)
                .child(&rows)
                .build(),
        );
        let status = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spinner = gtk::Spinner::new();
        spinner.set_visible(false);
        status.append(&spinner);
        let notice = label("");
        notice.set_hexpand(true);
        status.append(&notice);
        body.append(&status);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let refresh = gtk::Button::with_label("Refresh");
        refresh.set_visible(running);
        let close = gtk::Button::with_label("Close");
        actions.append(&refresh);
        actions.append(&close);
        body.append(&actions);
        window.set_child(Some(&body));
        window.set_default_widget(Some(&close));

        let dialog = Rc::new(UserServicesDialog {
            package,
            window,
            rows,
            notice,
            spinner,
            refresh,
            close,
            reviewing: Cell::new(false),
        });
        *self.user_services_dialog.borrow_mut() = Some(dialog.clone());
        let weak = Rc::downgrade(self);
        let weak_dialog = Rc::downgrade(&dialog);
        dialog.refresh.connect_clicked(move |_| {
            if let (Some(view), Some(dialog)) = (weak.upgrade(), weak_dialog.upgrade()) {
                view.run_user_services(&dialog, UserServicesOperation::List);
            }
        });
        let weak = Rc::downgrade(self);
        let weak_dialog = Rc::downgrade(&dialog);
        dialog.window.connect_close_request(move |_| {
            if let (Some(view), Some(dialog)) = (weak.upgrade(), weak_dialog.upgrade()) {
                if view.state.borrow().busy || dialog.reviewing.get() {
                    return glib::Propagation::Stop;
                }
                view.user_services_dialog.borrow_mut().take();
                view.state.borrow_mut().confirming = false;
                view.render();
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = dialog.window.downgrade();
        dialog.close.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        dialog.window.present();
        if running {
            self.run_user_services(&dialog, UserServicesOperation::List);
        } else {
            dialog.show_message(
                &format!(
                    "Services are stopped in {}. Select that Ubuntu environment and choose Start services, then reopen User services.",
                    dialog.package.release,
                ),
                false,
            );
            self.render();
        }
    }

    fn can_run_user_services(&self, dialog: &UserServicesDialog) -> bool {
        let state = self.state.borrow();
        let package = &dialog.package;
        !state.busy
            && !dialog.reviewing.get()
            && state.container_ready(package.release)
            && state.services_running(package.release) == Some(true)
            && matches!(&state.selection, Selection::Ubuntu(selected)
                if selected.release == package.release && selected.matches_payload(package))
            && self
                .user_services_dialog
                .borrow()
                .as_ref()
                .is_some_and(|current| std::ptr::eq(current.as_ref(), dialog))
    }

    fn run_user_services(
        self: &Rc<Self>,
        dialog: &UserServicesDialog,
        operation: UserServicesOperation,
    ) {
        if self.can_run_user_services(dialog) {
            self.start(Task::UserServices(dialog.package.clone(), operation));
        }
    }

    fn confirm_user_service(
        self: &Rc<Self>,
        dialog: &Rc<UserServicesDialog>,
        service: ubuntu::UserService,
        action: ubuntu::UserServiceAction,
    ) {
        if !self.can_run_user_services(dialog) {
            return;
        }
        let (verb, explanation) = match action {
            ubuntu::UserServiceAction::Start => (
                "Start",
                "Ubuntu will start this user service and enable automatic startup when the unit supports it. Ubuntu may install user session support from its signed repositories.",
            ),
            ubuntu::UserServiceAction::Stop => (
                "Stop",
                "Ubuntu will stop this user service and disable automatic startup if it is enabled.",
            ),
        };
        dialog.reviewing.set(true);
        dialog.render(false);
        let confirmation = gtk::AlertDialog::builder()
            .message(format!("{verb} {}?", service.name))
            .detail(format!(
                "{} · {}\n\n{explanation}",
                dialog.package.name, dialog.package.release,
            ))
            .modal(true)
            .build();
        confirmation.set_buttons(&["Cancel", verb]);
        confirmation.set_cancel_button(0);
        confirmation.set_default_button(0);
        let weak = Rc::downgrade(self);
        let weak_dialog = Rc::downgrade(dialog);
        confirmation.choose(
            Some(&dialog.window),
            gio::Cancellable::NONE,
            move |result| {
                if let (Some(view), Some(dialog)) = (weak.upgrade(), weak_dialog.upgrade()) {
                    dialog.reviewing.set(false);
                    if result == Ok(1) {
                        view.run_user_services(
                            &dialog,
                            UserServicesOperation::Change(service, action),
                        );
                    }
                    view.render();
                }
            },
        );
    }

    fn finish_user_services(
        self: &Rc<Self>,
        package: Option<&Arc<ubuntu::Package>>,
        result: UserServicesResult,
    ) {
        self.state.borrow_mut().busy = false;
        if let Some(dialog) = self
            .user_services_dialog
            .borrow()
            .as_ref()
            .filter(|dialog| package.is_none_or(|package| Arc::ptr_eq(&dialog.package, package)))
        {
            while let Some(child) = dialog.rows.first_child() {
                dialog.rows.remove(&child);
            }
            match result {
                Ok((services, message)) => {
                    if services.is_empty() {
                        dialog
                            .rows
                            .append(&label("This package has no user services."));
                    }
                    for service in services {
                        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                        let details = gtk::Box::new(gtk::Orientation::Vertical, 3);
                        details.set_hexpand(true);
                        let name = label(&service.name);
                        name.set_selectable(true);
                        details.append(&name);
                        let status = if service.active { "Running" } else { "Stopped" };
                        let enabled = if service.enabled {
                            "Enabled"
                        } else {
                            "Not enabled"
                        };
                        let state = label(&format!("{status} · {enabled}"));
                        state.add_css_class("dim-label");
                        details.append(&state);
                        row.append(&details);
                        for (visible, verb, action) in [
                            (!service.active, "Start", ubuntu::UserServiceAction::Start),
                            (
                                service.active || service.enabled,
                                "Stop",
                                ubuntu::UserServiceAction::Stop,
                            ),
                        ] {
                            if visible {
                                let button = gtk::Button::with_label(&format!("{verb}…"));
                                button.set_valign(gtk::Align::Center);
                                button.set_tooltip_text(Some(&format!("{verb} {}", service.name)));
                                let weak = Rc::downgrade(self);
                                let weak_dialog = Rc::downgrade(dialog);
                                let service = service.clone();
                                button.connect_clicked(move |_| {
                                    if let (Some(view), Some(dialog)) =
                                        (weak.upgrade(), weak_dialog.upgrade())
                                    {
                                        view.confirm_user_service(&dialog, service.clone(), action);
                                    }
                                });
                                row.append(&button);
                            }
                        }
                        dialog.rows.append(&row);
                    }
                    dialog.show_message(message.as_deref().unwrap_or(""), false);
                }
                Err(error) => dialog.show_message(&format!("{error:#}"), true),
            }
        }
        self.render();
        self.handle_queued_request();
    }

    fn open_selected_documents(self: &Rc<Self>, requested: Option<ArchDocumentKind>) {
        if let Some(package) = self.container_launch_selection()
            && ubuntu::arch_desktop_enabled(&package)
        {
            let kind = requested.unwrap_or_else(|| {
                if ArchDocumentKind::File.entries(&package).next().is_some() {
                    ArchDocumentKind::File
                } else {
                    ArchDocumentKind::Folder
                }
            });
            let mut entries = kind.entries(&package);
            if let Some(entry) = entries.next() {
                let mode = SessionPreference::Automatic;
                if entries.next().is_some() {
                    self.choose_ubuntu_app(&package, mode, Some(kind));
                } else {
                    let target = UbuntuMenuTarget {
                        release: package.release,
                        package: package.name.clone(),
                        architecture: package.architecture.clone(),
                        entry: entry.file.clone(),
                        mode,
                    };
                    self.choose_arch_documents(target, entry, kind);
                }
                return;
            }
        }
        if requested.is_none() {
            self.show_documents();
        }
    }

    fn choose_arch_documents(
        self: &Rc<Self>,
        target: UbuntuMenuTarget,
        entry: &ubuntu_menu::Entry,
        kind: ArchDocumentKind,
    ) {
        let Some(documents) = &entry.documents else {
            return;
        };
        let title = match kind {
            ArchDocumentKind::Folder => format!("Open an Arch folder in {}", entry.name),
            ArchDocumentKind::File if documents.multiple => {
                format!("Open Arch files in {}", entry.name)
            }
            ArchDocumentKind::File => format!("Open an Arch file in {}", entry.name),
        };
        let chooser = gtk::FileDialog::builder()
            .title(title)
            .initial_folder(&gio::File::for_path(glib::home_dir()))
            .accept_label("Open")
            .modal(true)
            .build();
        if matches!(kind, ArchDocumentKind::File) {
            let filter = gtk::FileFilter::new();
            filter.set_name(Some(&format!("Files for {}", entry.name)));
            for mime in documents
                .mime_types
                .iter()
                .filter(|mime| *mime != "inode/directory")
            {
                filter.add_mime_type(mime);
            }
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            chooser.set_filters(Some(&filters));
            chooser.set_default_filter(Some(&filter));
        }
        self.state.borrow_mut().confirming = true;
        self.render();
        let weak = Rc::downgrade(self);
        let finish = move |result: Result<Option<Vec<PathBuf>>, glib::Error>| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.state.borrow_mut().confirming = false;
            match result {
                Ok(Some(paths)) if !paths.is_empty() => {
                    view.start(Task::ResolveUbuntuMenu(
                        target,
                        UbuntuMenuInput::Files(paths),
                    ));
                    return;
                }
                Ok(_) => view.show_message("Choose a local file or folder on Arch.", true),
                Err(error) => view.show_file_dialog_error(&error),
            }
            view.render();
            view.handle_queued_request();
        };
        let single_path = |file: gio::File| {
            file.path()
                .filter(|path| path.is_absolute())
                .map(|path| vec![path])
        };
        match kind {
            ArchDocumentKind::Folder => {
                chooser.select_folder(Some(&self.window), gio::Cancellable::NONE, move |result| {
                    finish(result.map(single_path));
                });
            }
            ArchDocumentKind::File if documents.multiple => {
                chooser.open_multiple(Some(&self.window), gio::Cancellable::NONE, move |result| {
                    finish(result.map(|files| {
                        (0..files.n_items())
                            .map(|index| {
                                files
                                    .item(index)?
                                    .downcast::<gio::File>()
                                    .ok()?
                                    .path()
                                    .filter(|path| path.is_absolute())
                            })
                            .collect::<Option<Vec<_>>>()
                    }));
                });
            }
            ArchDocumentKind::File => {
                chooser.open(Some(&self.window), gio::Cancellable::NONE, move |result| {
                    finish(result.map(single_path));
                });
            }
        }
    }

    fn show_documents(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        if self.root.is_some() || state.busy || state.confirming {
            return;
        }
        let Some(scope) = state.selection.ubuntu_release() else {
            return;
        };
        let package = match &state.selection {
            Selection::Ubuntu(package) => Some(package.clone()),
            _ => None,
        };
        if state.busy {
            return;
        }
        state.confirming = true;
        drop(state);

        let window = gtk::Window::builder()
            .transient_for(&self.window)
            .modal(true)
            .title(format!("Files in {}", scope))
            .default_width(520)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        let folder = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let location =
            label("Imported files and folders appear as copies in ~/Host files in Ubuntu.");
        location.set_hexpand(true);
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("Refresh files"));
        refresh.update_property(&[gtk::accessible::Property::Label("Refresh files")]);
        folder.append(&location);
        folder.append(&refresh);
        body.append(&folder);

        let list = gtk::ListBox::new();
        list.set_show_separators(true);
        list.set_selection_mode(gtk::SelectionMode::Single);
        let files = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .min_content_height(140)
            .max_content_height(320)
            .propagate_natural_height(true)
            .has_frame(true)
            .child(&list)
            .build();
        body.append(&files);

        let status = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spinner = gtk::Spinner::new();
        let notice = label("");
        notice.set_selectable(true);
        notice.set_hexpand(true);
        status.append(&spinner);
        status.append(&notice);
        body.append(&status);

        let import = gtk::Button::with_mnemonic("_Import…");
        let (import_group, import_options, [import_folder]) =
            button_with_options(&import, "Import options", ["Import Folder…"]);
        let export = gtk::Button::with_mnemonic("_Save to Arch…");
        let print = gtk::Button::with_mnemonic("_Print PDF…");
        print.set_tooltip_text(Some("Print a PDF up to 128 MiB on Arch"));
        let open = gtk::Button::with_mnemonic("_Open in App");
        let close = gtk::Button::with_mnemonic("_Close");
        let can_open = package.as_ref().is_some_and(|package| package.launchable);
        let (open_group, open_options, [open_x11, open_wayland]) = button_with_options(
            &open,
            "Open in App options",
            [
                "Open in private X11 window",
                "Open in private Wayland window",
            ],
        );
        open_group.set_visible(can_open);
        open.set_visible(can_open);
        open_options.set_visible(can_open);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        actions.append(&import_group);
        actions.append(&export);
        actions.append(&print);
        actions.append(&open_group);
        actions.append(&close);
        body.append(&actions);
        window.set_child(Some(&body));
        window.set_default_widget(Some(&close));

        let dialog = Rc::new(DocumentsDialog {
            scope,
            package,
            window,
            list,
            files: RefCell::new(Vec::new()),
            refresh,
            import,
            import_options,
            export,
            print,
            open,
            open_options,
            close,
            notice,
            spinner,
            subdialog_open: Cell::new(false),
        });
        *self.documents_dialog.borrow_mut() = Some(dialog.clone());

        let weak = Rc::downgrade(self);
        dialog.window.connect_close_request(move |_| {
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if view.state.borrow().busy
                || view
                    .documents_dialog
                    .borrow()
                    .as_ref()
                    .is_some_and(|dialog| dialog.subdialog_open.get())
            {
                return glib::Propagation::Stop;
            }
            view.documents_dialog.borrow_mut().take();
            view.state.borrow_mut().confirming = false;
            view.handle_queued_request();
            glib::Propagation::Proceed
        });
        let weak_window = dialog.window.downgrade();
        dialog.close.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        let weak = Rc::downgrade(self);
        dialog.list.connect_row_selected(move |_, _| {
            if let Some(view) = weak.upgrade()
                && let Some(dialog) = view.documents_dialog.borrow().as_ref()
            {
                dialog.render(&view.state.borrow());
            }
        });
        let weak = Rc::downgrade(self);
        dialog.refresh.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.start(Task::Documents(scope, DocumentAction::List));
            }
        });
        let weak = Rc::downgrade(self);
        dialog.import.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.choose_document_path(DocumentChooser::ImportFile);
            }
        });
        let weak = Rc::downgrade(self);
        import_folder.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.choose_document_path(DocumentChooser::ImportFolder);
            }
        });
        let weak = Rc::downgrade(self);
        dialog.export.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.choose_document_path(DocumentChooser::Export);
            }
        });
        let weak = Rc::downgrade(self);
        let weak_dialog = Rc::downgrade(&dialog);
        dialog.print.connect_clicked(move |_| {
            let (Some(view), Some(dialog)) = (weak.upgrade(), weak_dialog.upgrade()) else {
                return;
            };
            if view.state.borrow().busy || dialog.subdialog_open.get() {
                return;
            }
            if let Some(file) = dialog.selected().filter(Document::can_print) {
                view.start(Task::Documents(
                    scope,
                    DocumentAction::PreparePrint(file.name),
                ));
            }
        });
        for (button, mode) in [
            (&dialog.open, SessionPreference::Automatic),
            (&open_x11, SessionPreference::X11),
            (&open_wayland, SessionPreference::Wayland),
        ] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.open_selected_document(mode);
                }
            });
        }
        dialog.window.present();
        self.start(Task::Documents(scope, DocumentAction::List));
    }

    fn choose_document_path(self: &Rc<Self>, action: DocumentChooser) {
        let Some(dialog) = self.documents_dialog.borrow().clone() else {
            return;
        };
        let export = if matches!(action, DocumentChooser::Export) {
            let Some(document) = dialog.selected() else {
                return;
            };
            Some(document)
        } else {
            None
        };
        if self.state.borrow().busy || dialog.subdialog_open.replace(true) {
            return;
        }
        dialog.render(&self.state.borrow());
        let chooser = gtk::FileDialog::builder().modal(true);
        let chooser = match &export {
            Some(document) if document.is_folder() => chooser
                .title("Choose where to save the folder copy")
                .accept_label("Save Folder Here"),
            Some(document) => chooser
                .title("Save a copy to Arch")
                .accept_label("Save to Arch")
                .initial_name(&document.name),
            None if matches!(action, DocumentChooser::ImportFolder) => chooser
                .title("Import a folder into Ubuntu")
                .accept_label("Import Folder"),
            None => chooser
                .title("Import a file into Ubuntu")
                .accept_label("Import"),
        }
        .build();
        let choose_folder = matches!(action, DocumentChooser::ImportFolder)
            || export.as_ref().is_some_and(Document::is_folder);
        let weak = Rc::downgrade(self);
        let result = move |result: Result<gio::File, glib::Error>| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.document_path_chosen(action, export, result);
        };
        if choose_folder {
            chooser.select_folder(Some(&dialog.window), gio::Cancellable::NONE, result);
        } else if matches!(action, DocumentChooser::Export) {
            chooser.save(Some(&dialog.window), gio::Cancellable::NONE, result);
        } else {
            chooser.open(Some(&dialog.window), gio::Cancellable::NONE, result);
        }
    }

    fn document_path_chosen(
        self: &Rc<Self>,
        chooser: DocumentChooser,
        export: Option<Document>,
        result: Result<gio::File, glib::Error>,
    ) {
        let Some(dialog) = self.documents_dialog.borrow().clone() else {
            return;
        };
        dialog.subdialog_open.set(false);
        dialog.render(&self.state.borrow());
        let file = match result {
            Ok(file) => file,
            Err(error) => {
                if !error.matches(gtk::DialogError::Cancelled)
                    && !error.matches(gtk::DialogError::Dismissed)
                {
                    dialog.show_message(&format!("Could not open the picker. {error}"), true);
                }
                return;
            }
        };
        let Some(path) = file
            .path()
            .filter(|path| file.is_native() && path.is_absolute())
        else {
            dialog.show_message("Choose a local path on Arch.", true);
            return;
        };
        let action = match export {
            Some(document) => DocumentAction::Export(document, path),
            None if matches!(chooser, DocumentChooser::ImportFolder) => {
                DocumentAction::ImportFolder(path)
            }
            None => DocumentAction::Import(path),
        };
        self.start(Task::Documents(dialog.scope, action));
    }

    fn show_document_print_dialog(
        self: &Rc<Self>,
        dialog: &Rc<DocumentsDialog>,
        name: String,
        snapshot: tempfile::NamedTempFile,
    ) {
        dialog.subdialog_open.set(true);
        dialog.show_message("", false);
        let printer = gtk::PrintDialog::builder()
            .title(format!("Print {name} on Arch"))
            .modal(true)
            .build();
        let file = gio::File::for_path(snapshot.path());
        let view = Rc::downgrade(self);
        let parent = Rc::downgrade(dialog);
        // Submit only through the native print dialog. The PDF stays available
        // to the selected print backend until the asynchronous job returns.
        printer.print_file(
            Some(&dialog.window),
            None,
            &file,
            gio::Cancellable::NONE,
            move |result| {
                drop(snapshot);
                let (Some(view), Some(dialog)) = (view.upgrade(), parent.upgrade()) else {
                    return;
                };
                dialog.subdialog_open.set(false);
                match result {
                    Ok(()) => {
                        dialog.show_message(&format!("Print job submitted for {name}."), false)
                    }
                    Err(error)
                        if error.matches(gtk::DialogError::Cancelled)
                            || error.matches(gtk::DialogError::Dismissed) =>
                    {
                        dialog.show_message("Print canceled.", false);
                    }
                    Err(error) => dialog
                        .show_message(&format!("Could not print the PDF on Arch. {error}"), true),
                }
                view.render();
            },
        );
    }

    fn open_selected_document(self: &Rc<Self>, mode: SessionPreference) {
        let Some(dialog) = self.documents_dialog.borrow().clone() else {
            return;
        };
        let Some(package) = dialog.package.as_ref().filter(|package| package.launchable) else {
            return;
        };
        let Some(document) = dialog.selected() else {
            return;
        };
        let state = self.state.borrow();
        if dialog.subdialog_open.get() || state.busy {
            return;
        }
        drop(state);
        let setup = match self.ubuntu_display_setup(
            package,
            mode,
            default_ubuntu_entry_uses_terminal(package),
        ) {
            Ok(setup) => setup,
            Err(error) => {
                dialog.show_message(&format!("{error:#}"), true);
                return;
            }
        };
        let item = if document.is_folder() {
            "folder"
        } else {
            "file"
        };
        let (title, accept) = if mode == SessionPreference::Wayland {
            (
                format!("Open the {item} in {} with Wayland?", package.name),
                "Open with Wayland",
            )
        } else {
            (
                format!("Open the {item} in {}?", package.name),
                "Set up and open",
            )
        };
        let task = Task::Documents(
            dialog.scope,
            DocumentAction::Open(package.clone(), document, mode),
        );
        if setup.is_empty() {
            self.start(task);
            return;
        }
        dialog.subdialog_open.set(true);
        dialog.render(&self.state.borrow());
        let confirm = gtk::AlertDialog::builder()
            .message(title)
            .detail(setup.join("\n\n"))
            .modal(true)
            .build();
        confirm.set_buttons(&["Cancel", accept]);
        confirm.set_cancel_button(0);
        confirm.set_default_button(0);
        let weak = Rc::downgrade(self);
        let weak_dialog = Rc::downgrade(&dialog);
        confirm.choose(
            Some(&dialog.window),
            gio::Cancellable::NONE,
            move |result| {
                if let (Some(view), Some(dialog)) = (weak.upgrade(), weak_dialog.upgrade()) {
                    dialog.subdialog_open.set(false);
                    dialog.render(&view.state.borrow());
                    if result == Ok(1) {
                        view.start(task);
                    }
                }
            },
        );
    }

    fn set_source(&self, source: Option<&str>) {
        self.source_caption.set_visible(source.is_some());
        self.source.set_visible(source.is_some());
        if let Some(source) = source {
            self.source.set_text(source);
        }
    }

    fn discover_feed(
        self: &Rc<Self>,
        path: PathBuf,
        review: Arc<Review>,
        ubuntu_review: Option<Arc<ubuntu::Review>>,
    ) {
        let root = self.root.clone();
        let input = review.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let outcome = if let Some(review) = ubuntu_review {
                ubuntu::discover_feed(&review).map(|preview| match preview {
                    ubuntu::FeedPreview::Unknown => FileFeed::Unknown,
                    ubuntu::FeedPreview::Unmatched => FileFeed::Unmatched,
                    ubuntu::FeedPreview::Verified {
                        publisher,
                        repository,
                    } => FileFeed::UbuntuVerified {
                        publisher,
                        repository,
                    },
                })
            } else {
                local_deb::discover_feed(root.as_deref(), &path, &input).map(
                    |preview| match preview {
                        FeedDiscovery::Unknown => FileFeed::Unknown,
                        FeedDiscovery::Unmatched => FileFeed::Unmatched,
                        FeedDiscovery::Verified(feed) => FileFeed::Verified(feed),
                    },
                )
            };
            let _ = sender.send(outcome);
        });

        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(65), move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let mut state = view.state.borrow_mut();
            if !state
                .reviewed_local
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.native, &review))
            {
                return glib::ControlFlow::Break;
            }
            state.file_feed = match receiver.try_recv() {
                Ok(Ok(feed)) => feed,
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => FileFeed::Unavailable,
                Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
            };
            drop(state);
            view.render();
            glib::ControlFlow::Break
        });
    }

    fn render_installed_choices(&self) {
        let state = self.state.borrow();
        let choices: Vec<Selection> = state.installed_choices().collect();
        self.managed.set_visible(!choices.is_empty());
        let placeholder = if state.ubuntu_environments.is_empty() {
            "Choose an installed package"
        } else {
            "Choose a package or Ubuntu environment"
        };
        let items = gtk::StringList::new(&[placeholder]);
        let mut selected = 0;
        for (index, choice) in choices.iter().enumerate() {
            match choice {
                Selection::Code => items.append("Visual Studio Code"),
                Selection::Local(identity) if identity.name == "chatgpt-bin" => {
                    items.append(&format!("{} · OpenAI repository", identity.title));
                }
                Selection::Local(identity) => items.append(&identity.title),
                Selection::Ubuntu(package) => items.append(&format!(
                    "{} · {}",
                    package.name,
                    ubuntu_package_details(package),
                )),
                Selection::UbuntuEnvironment(release) => {
                    let status = if state.restart_recovery(*release).is_some() {
                        " · Repair needed"
                    } else {
                        ""
                    };
                    items.append(&format!("{release} · Container{status}"));
                }
                _ => unreachable!("installed choices have a package"),
            }
            let matches = match (choice, &state.selection) {
                (Selection::Code, Selection::Code) => true,
                (Selection::Local(choice), Selection::Local(identity)) => {
                    managed_local(&state, identity).is_some_and(|app| app.name == choice.name)
                }
                (Selection::Ubuntu(choice), Selection::Ubuntu(package)) => {
                    choice.release == package.release
                        && choice.name == package.name
                        && choice.architecture == package.architecture
                }
                (
                    Selection::UbuntuEnvironment(choice),
                    Selection::UbuntuEnvironment(environment),
                ) => choice == environment,
                _ => false,
            };
            if matches {
                selected = index as u32 + 1;
            }
        }
        drop(state);
        // A selection change renders synchronously from notify::selected. Keep
        // the model in place when its choices are unchanged to avoid reentry.
        let model_matches = self
            .managed
            .model()
            .and_downcast::<gtk::StringList>()
            .is_some_and(|current| {
                current.n_items() == items.n_items()
                    && (0..items.n_items())
                        .all(|index| current.string(index) == items.string(index))
            });
        self.syncing_managed.set(true);
        if !model_matches {
            self.managed.set_model(Some(&items));
        }
        if self.managed.selected() != selected {
            self.managed.set_selected(selected);
        }
        self.syncing_managed.set(false);
    }

    fn select_installed(&self, index: u32) {
        let mut state = self.state.borrow_mut();
        if state.busy || state.confirming {
            return;
        }
        let choice = index
            .checked_sub(1)
            .and_then(|index| state.installed_choices().nth(index as usize))
            .unwrap_or_default();
        let message = match choice {
            Selection::Code => "Updates are checked against Microsoft’s signed feed.",
            Selection::Local(ref identity) if identity.name == "chatgpt-bin" => {
                "Updates are checked against OpenAI’s signed Arch repository."
            }
            Selection::Local(_) => {
                "Check for updates from the publisher’s feed, or open a newer .deb."
            }
            Selection::Ubuntu(_) => "APT manages this package in the Ubuntu environment.",
            Selection::UbuntuEnvironment(release) if state.restart_recovery(release).is_some() => {
                "Repair the Ubuntu environment to access its apps and files."
            }
            Selection::UbuntuEnvironment(_) => "",
            _ => "Open a .deb file to review it before installation.",
        };
        state.selection = choice;
        state.file = None;
        state.reviewed_code = None;
        state.reviewed_local = None;
        state.file_feed = FileFeed::Idle;
        drop(state);
        self.show_message(message, false);
        self.render();
    }

    fn show_message(&self, message: &str, error: bool) {
        self.notice.set_text(message);
        if error {
            self.notice.remove_css_class("dim-label");
            self.notice.add_css_class("installer-error");
        } else {
            self.notice.remove_css_class("installer-error");
            self.notice.add_css_class("dim-label");
        }
    }

    fn open_file(self: &Rc<Self>) {
        let dialog = deb_file_dialog("Open Debian packages", "Review");
        if self.root.is_none() {
            let weak = Rc::downgrade(self);
            dialog.open_multiple(Some(&self.window), gio::Cancellable::NONE, move |result| {
                if let Some(view) = weak.upgrade() {
                    match result {
                        Ok(files) => {
                            let paths = (0..files.n_items())
                                .map(|index| {
                                    files.item(index)?.downcast::<gio::File>().ok()?.path()
                                })
                                .collect::<Option<Vec<_>>>();
                            let request = paths.and_then(file_request);
                            if let Some(request) = request {
                                view.handle_request(request);
                            } else {
                                view.show_message("Choose local .deb files.", true);
                            }
                        }
                        Err(error) => view.show_file_dialog_error(&error),
                    }
                }
            });
            return;
        }
        let weak = Rc::downgrade(self);
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |result| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(file) => match file.path() {
                    Some(path) => view.handle_request(Request::OpenFile(path)),
                    None => view.show_message("Choose a local .deb file.", true),
                },
                Err(error) => view.show_file_dialog_error(&error),
            }
        });
    }

    fn choose_ubuntu_backup(self: &Rc<Self>, export: Option<Release>) {
        let mut state = self.state.borrow_mut();
        if self.root.is_some() || state.busy || state.confirming {
            return;
        }
        let chooser = gtk::FileDialog::builder().modal(true);
        let chooser = if let Some(release) = export {
            let architecture = match Architecture::native() {
                Ok(architecture) => architecture,
                Err(error) => {
                    drop(state);
                    self.show_message(&format!("{error:#}"), true);
                    return;
                }
            };
            chooser
                .title(format!("Export {release} backup"))
                .accept_label("Export backup")
                .initial_name(format!(
                    "ubuntu-{}-{}.archdeb-backup",
                    release.as_str(),
                    architecture.as_str()
                ))
        } else {
            let backup = gtk::FileFilter::new();
            backup.set_name(Some("Arch DEB Ubuntu backups"));
            backup.add_pattern("*.archdeb-backup");
            let all = gtk::FileFilter::new();
            all.set_name(Some("All files"));
            all.add_pattern("*");
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&backup);
            filters.append(&all);
            chooser
                .title("Open Ubuntu backup")
                .accept_label("Review backup")
                .filters(&filters)
                .default_filter(&backup)
        }
        .build();
        state.confirming = true;
        drop(state);
        self.render();

        let weak = Rc::downgrade(self);
        let on_chosen = move |result: Result<gio::File, glib::Error>| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.state.borrow_mut().confirming = false;
            match result {
                Ok(file) => {
                    if let Some(path) = file
                        .path()
                        .filter(|path| file.is_native() && path.is_absolute())
                    {
                        let task = match export {
                            Some(release) => Task::Apply(Action::ExportUbuntuBackup(release, path)),
                            None => Task::ReadUbuntuBackup(path),
                        };
                        view.start(task);
                        return;
                    }
                    view.show_message("Choose a local backup file on Arch.", true);
                }
                Err(error) => view.show_file_dialog_error(&error),
            }
            view.render();
            view.handle_queued_request();
        };
        if export.is_some() {
            chooser.save(Some(&self.window), gio::Cancellable::NONE, on_chosen);
        } else {
            chooser.open(Some(&self.window), gio::Cancellable::NONE, on_chosen);
        }
    }

    fn confirm_ubuntu_backup(self: &Rc<Self>, review: Box<ubuntu::BackupReview>) {
        let release = review.release;
        if self.state.borrow().ubuntu_environments.contains(&release) {
            self.show_message(
                &format!("{release} already has an Ubuntu environment. Restore requires an unused release."),
                true,
            );
            self.handle_queued_request();
            return;
        }
        let filename = review.path.file_name().map_or_else(
            || review.path.to_string_lossy(),
            |name| name.to_string_lossy(),
        );
        let mut details = format!("{filename}\n{release} · {}", review.architecture.as_str());
        if review.includes_services {
            details.push_str("\nIncludes Ubuntu system service configuration.");
        }
        details.push_str("\n\nThe backup may include app settings and documents. Restoring brings back its package files, setup scripts and saved publisher approvals. Only restore a backup you trust.");
        if !ubuntu::runtime_available() {
            details.push_str("\n\nArch DEB will ask for administrator approval to install Podman from Arch’s official Extra repository.");
        }
        self.confirm(
            &format!("Restore {release} backup?"),
            &details,
            "Restore backup",
            Action::RestoreUbuntuBackup(review),
        );
    }

    fn show_file_dialog_error(&self, error: &glib::Error) {
        if !error.matches(gtk::DialogError::Cancelled)
            && !error.matches(gtk::DialogError::Dismissed)
        {
            self.show_message(&format!("Could not open the file picker. {error}"), true);
        }
    }

    fn handle_request(self: &Rc<Self>, request: Request) {
        let mut state = self.state.borrow_mut();
        let matching_update = match (&request, &state.selection) {
            (Request::CheckUpdates, Selection::Code) => true,
            (Request::CheckPublisher(name), Selection::Local(identity)) => *name == identity.name,
            _ => false,
        };
        if state.update_review_active && matching_update {
            return;
        }
        if state.busy || state.confirming {
            let uninstall = matches!(&request, Request::RemoveFromUbuntuMenu(_));
            if matches!(
                &request,
                Request::LaunchFromUbuntuMenu(..) | Request::RemoveFromUbuntuMenu(_)
            ) {
                if state.queued_ubuntu_launches.len() == MAX_QUEUED_UBUNTU_LAUNCHES {
                    drop(state);
                    self.finish_ubuntu_menu_error(anyhow::anyhow!(
                        "Too many Ubuntu application requests are waiting. Try again after the current requests finish."
                    ));
                } else {
                    state.queued_ubuntu_launches.push_back(request);
                    if uninstall {
                        drop(state);
                        self.show_message(
                            "Uninstall review is queued until the current operation finishes.",
                            false,
                        );
                    }
                }
            } else if !matches!(&request, Request::Refresh) || state.queued.is_none() {
                state.queued = Some(request);
            }
            return;
        }
        let task = match request {
            Request::Refresh => {
                self.initial_refresh_needed.set(false);
                Task::Refresh
            }
            Request::OpenFile(path) => {
                state.file = Some(path.clone());
                state.selection = Selection::Loading;
                state.reviewed_code = None;
                state.reviewed_local = None;
                state.file_feed = FileFeed::Idle;
                Task::Review(path)
            }
            Request::OpenUbuntu(paths) => {
                if self.root.is_some() {
                    return;
                }
                if paths.len() > 1 {
                    state.file = None;
                    state.selection = Selection::Loading;
                    state.reviewed_code = None;
                    state.reviewed_local = None;
                    state.file_feed = FileFeed::Idle;
                }
                Task::ReviewUbuntu(paths)
            }
            Request::CheckUpdates => {
                if !vscode::native_desktop_profile_available(self.root.as_deref()) {
                    drop(state);
                    self.show_message(
                        "For Visual Studio Code installed in Ubuntu, select it and choose Update app.",
                        false,
                    );
                    return;
                }
                state.update_review_active = true;
                state.selection = Selection::Code;
                state.file = None;
                state.reviewed_code = None;
                state.reviewed_local = None;
                state.file_feed = FileFeed::Idle;
                Task::CheckUpdate
            }
            Request::CheckUbuntuCodeUpdate(release) => Task::CheckArchDesktopCodeUpdate(release),
            Request::CheckPublisher(name) => {
                let Some(identity) = state
                    .local_installed
                    .iter()
                    .find(|identity| identity.name == name)
                    .cloned()
                else {
                    return;
                };
                state.update_review_active = true;
                if !matching_update {
                    state.file = None;
                    state.reviewed_code = None;
                    state.reviewed_local = None;
                    state.file_feed = FileFeed::Idle;
                }
                state.selection = Selection::Local(identity);
                Task::CheckPublisher(name)
            }
            Request::LaunchFromUbuntuMenu(target, input) => {
                self.menu_auto_hide.set(!self.window.is_visible());
                Task::ResolveUbuntuMenu(target, input)
            }
            Request::RemoveFromUbuntuMenu(target) => Task::ResolveUbuntuMenuRemoval(target),
            Request::RemoveFromNativeMenu(target) => Task::ResolveNativeMenuRemoval(target),
            Request::UbuntuMenuError(message) | Request::NativeMenuError(message) => {
                drop(state);
                self.show_message(&message, true);
                return;
            }
        };
        drop(state);
        self.start(task);
    }

    fn handle_queued_request(self: &Rc<Self>) {
        loop {
            let request = {
                let mut state = self.state.borrow_mut();
                if state.busy || state.confirming {
                    return;
                }
                state
                    .queued
                    .take()
                    .or_else(|| state.queued_ubuntu_launches.pop_front())
            };
            let Some(request) = request else {
                return;
            };
            self.handle_request(request);
        }
    }

    fn check_all_updates(self: &Rc<Self>) {
        let state = self.state.borrow();
        if state.busy || state.confirming {
            return;
        }
        drop(state);
        let previous = self.updates_dialog.borrow_mut().take();
        if let Some(dialog) = previous {
            dialog.destroy();
        }
        self.window.present();
        self.start(Task::CheckAllUpdates);
    }

    fn show_update_report(self: &Rc<Self>, report: UpdateReport) {
        let dialog = gtk::Window::builder()
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .title("App updates")
            .default_width(540)
            .default_height(400)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);

        let rows = gtk::Box::new(gtk::Orientation::Vertical, 12);
        for warning in &report.warnings {
            let notice = label(warning);
            notice.add_css_class("installer-error");
            rows.append(&notice);
        }
        if report.entries.is_empty() && report.warnings.is_empty() {
            rows.append(&label("No apps are managed by Arch DEB."));
        }
        let review_notice = label("");
        review_notice.add_css_class("installer-error");
        review_notice.set_visible(false);
        for entry in report.entries {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let info = gtk::Box::new(gtk::Orientation::Vertical, 4);
            info.set_hexpand(true);
            let title = label(entry.target.title());
            title.add_css_class("heading");
            info.append(&title);
            let installed = label(&format!(
                "{} · Installed {}",
                entry.target.location(),
                entry.target.current_version()
            ));
            installed.add_css_class("dim-label");
            info.append(&installed);
            let status = if let Some(version) = entry.status.available_version() {
                format!("Version {version} is available")
            } else {
                match &entry.status {
                    ResultStatus::Current => "No newer eligible version".into(),
                    ResultStatus::NeedsFeed => "Needs a signed update feed".into(),
                    ResultStatus::RecoveryRequired => {
                        "Ubuntu needs recovery before updating".into()
                    }
                    ResultStatus::Unavailable(error) => {
                        format!("Update check unavailable. {error}")
                    }
                    _ => unreachable!("available updates carry a version"),
                }
            };
            info.append(&label(&status));
            row.append(&info);
            if entry.status.available_version().is_some() {
                let review = gtk::Button::with_label("Review update");
                review.set_valign(gtk::Align::Center);
                let description = format!(
                    "Review update for {} · {}",
                    entry.target.title(),
                    entry.target.location()
                );
                review.set_tooltip_text(Some(&description));
                review.update_property(&[gtk::accessible::Property::Label(&description)]);
                let weak = Rc::downgrade(self);
                let notice = review_notice.clone();
                review.connect_clicked(move |_| {
                    if let Some(view) = weak.upgrade() {
                        let error = view.review_report_update(&entry).err();
                        notice.set_visible(error.is_some());
                        if let Some(error) = error {
                            notice.set_text(&error.to_string());
                        }
                    }
                });
                row.append(&review);
            }
            rows.append(&row);
            rows.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&rows)
            .build();
        body.append(&scroll);
        body.append(&review_notice);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let recheck = gtk::Button::with_label("Check again");
        let weak = Rc::downgrade(self);
        recheck.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.check_all_updates();
            }
        });
        actions.append(&recheck);
        let close = gtk::Button::with_label("Close");
        let weak_window = dialog.downgrade();
        close.connect_clicked(move |_| {
            if let Some(dialog) = weak_window.upgrade() {
                dialog.close();
            }
        });
        actions.append(&close);
        body.append(&actions);
        dialog.set_child(Some(&body));
        let weak = Rc::downgrade(self);
        dialog.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                view.updates_dialog.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        *self.updates_dialog.borrow_mut() = Some(dialog.clone());
        dialog.present();
    }

    fn review_report_update(self: &Rc<Self>, entry: &UpdateEntry) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if state.busy || state.confirming {
            return Ok(());
        }
        let current = match &entry.target {
            UpdateTarget::Code(version) => state
                .status
                .as_ref()
                .filter(|status| status.version.as_ref() == Some(version))
                .map(|_| Selection::Code),
            UpdateTarget::Native(target) => state
                .local_installed
                .iter()
                .find(|identity| {
                    identity.name == target.name
                        && identity.architecture == target.architecture
                        && identity.version == target.version
                        && identity.publisher == target.publisher
                })
                .cloned()
                .map(Selection::Local),
            UpdateTarget::Ubuntu(target) => state
                .ubuntu_installed
                .iter()
                .find(|package| {
                    state.ubuntu_inventory_observed
                        && state.container_ready(target.release)
                        && package.release == target.release
                        && package.name == target.name
                        && package.architecture == target.architecture
                        && package.version == target.version
                        && package.publisher == target.publisher
                })
                .cloned()
                .map(Selection::Ubuntu),
        };
        state.selection = current.context("The installed app changed. Check for updates again.")?;
        state.file = None;
        state.reviewed_code = None;
        state.reviewed_local = None;
        state.file_feed = FileFeed::Idle;
        state.update_review_active = matches!(
            &entry.status,
            ResultStatus::CodeUpdate(_) | ResultStatus::NativeUpdate(_)
        );
        drop(state);

        self.render();
        self.window.present();
        match (&entry.target, &entry.status) {
            (UpdateTarget::Code(_), ResultStatus::CodeUpdate(version)) => {
                self.confirm_update(version.clone());
            }
            (UpdateTarget::Native(target), ResultStatus::NativeUpdate(update)) => {
                self.confirm_publisher_update(&target.title, update.clone());
            }
            (UpdateTarget::Ubuntu(package), ResultStatus::UbuntuPublisherUpdate(update)) => {
                self.confirm_ubuntu_operation(UbuntuConfirmation::Publisher(
                    package.clone(),
                    update.clone(),
                ));
            }
            (UpdateTarget::Ubuntu(package), ResultStatus::UbuntuAptUpdate(version)) => {
                self.confirm_ubuntu_operation(UbuntuConfirmation::AptUpdate(
                    package.clone(),
                    version.clone(),
                ));
            }
            _ => unreachable!("each available update has a matching package target"),
        }
        Ok(())
    }

    fn install_selected(self: &Rc<Self>) {
        let state = self.state.borrow();
        if state.busy || state.confirming {
            return;
        }
        if state.file.is_some()
            && let Some(app) = state
                .reviewed_local
                .as_ref()
                .and_then(|review| review.mozilla_replacement(self.root.as_deref()))
        {
            drop(state);
            self.start(Task::ReviewMozillaApp(app));
            return;
        }
        if let Some(review) = state.reviewed_ubuntu_install().cloned() {
            let destination = review.destination(&state);
            drop(state);
            if let UbuntuInstallDestination::Ready(release) = destination {
                self.start(Task::Apply(Action::InstallUbuntu(
                    review.review,
                    release,
                    Configuration::Defaults,
                    InstallOptions::default(),
                    false,
                )));
            } else {
                self.review_install_options(review);
            }
            return;
        }
        let Some(path) = state.file.clone() else {
            return;
        };
        match &state.selection {
            Selection::Code => {
                let Some(review) = state
                    .reviewed_code
                    .as_ref()
                    .map(|review| review.native.clone())
                else {
                    return;
                };
                if let Some(installed) = state.code_rollback_from() {
                    let details = format!(
                        "Pacman will replace installed version {installed} with the selected version {}. The selected file matches Microsoft’s signed feed. Older versions may be unable to read settings or data saved by newer versions.",
                        review.version
                    );
                    drop(state);
                    self.confirm(
                        "Install an older version of Visual Studio Code?",
                        &details,
                        "Install Older Version",
                        Action::Code(DesktopAction::Rollback(path, review)),
                    );
                } else if review.rollback_from().is_none()
                    && state.status.as_ref().is_some_and(|status| {
                        status.version.is_none() && status.existing_provider.is_none()
                    })
                {
                    drop(state);
                    self.start(Task::Apply(Action::Code(DesktopAction::Install(
                        path,
                        review.version,
                    ))));
                }
            }
            Selection::Local(identity) => {
                let Some(review) = state
                    .reviewed_local
                    .as_ref()
                    .map(|review| review.native.clone())
                else {
                    return;
                };
                if review.blocked.is_some()
                    || review.existing.is_some()
                    || native_publisher_check_pending(&state, identity)
                {
                    return;
                }
                let update = installed_local(&state, identity).is_some();
                let title = format!("Update {} to {}?", identity.title, identity.version);
                let feed = match &state.file_feed {
                    FileFeed::Verified(feed) => Some(feed.clone()),
                    _ => None,
                };
                let detail = if feed.is_some() {
                    "Pacman will install the verified file. Future updates will use the publisher’s signed feed."
                } else {
                    "This local package has an unverified publisher. Pacman will manage its installed files."
                };
                drop(state);
                let action = Action::InstallLocal(path, review, feed);
                if update {
                    self.confirm(&title, detail, "Update", action);
                } else {
                    self.start(Task::Apply(action));
                }
            }
            _ => {}
        }
    }

    fn open_install_options(self: &Rc<Self>) {
        let state = self.state.borrow();
        if self.root.is_some() || state.busy || state.confirming {
            return;
        }
        if let Some(review) = state.reviewed_ubuntu_install().cloned() {
            drop(state);
            self.review_install_options(review);
        } else if let Some(path) = state.file.clone() {
            drop(state);
            self.handle_request(Request::OpenUbuntu(vec![path]));
        }
    }

    fn review_install_options(self: &Rc<Self>, review: UbuntuInstallReview) {
        if review.bundled_review_pending {
            self.start(Task::ReadUbuntuInstallBundle(review));
        } else {
            self.confirm_ubuntu_operation(UbuntuConfirmation::Install(review));
        }
    }

    fn confirm_update(self: &Rc<Self>, version: String) {
        self.confirm(
            &format!("Update Visual Studio Code to {version}?"),
            "Pacman will apply the package verified against Microsoft’s signed feed.",
            "Update",
            Action::Code(DesktopAction::UpdateTo(version)),
        );
    }

    fn selected_ready_ubuntu_environment(&self) -> Option<Release> {
        let state = self.state.borrow();
        let Selection::UbuntuEnvironment(release) = state.selection else {
            return None;
        };
        (self.root.is_none() && !state.confirming && !state.busy && state.container_ready(release))
            .then_some(release)
    }

    fn review_saved_configuration(self: &Rc<Self>, release: Release, removals: Vec<Removal>) {
        if self.selected_ready_ubuntu_environment() != Some(release) {
            self.handle_queued_request();
            return;
        }
        let window = gtk::Window::builder()
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .modal(true)
            .title("Remove saved package configuration")
            .default_width(500)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        let explanation = label(&format!(
            "Choose saved system configuration to remove from {release}. Package cleanup scripts can also remove system data in this Ubuntu environment."
        ));
        body.append(&explanation);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let review = gtk::Button::with_label("Review removal…");
        review.set_sensitive(false);
        let remove = gtk::Button::with_label("Remove configuration");
        remove.add_css_class("destructive-action");
        remove.set_visible(false);
        actions.append(&cancel);
        actions.append(&review);
        actions.append(&remove);

        let options = gtk::Box::new(gtk::Orientation::Vertical, 7);
        let selected_count = Rc::new(Cell::new(0usize));
        let row_title = |removal: &Removal| {
            format!(
                "{}:{} · {}",
                removal.name, removal.architecture, removal.version
            )
        };
        let choices: Vec<_> = removals
            .into_iter()
            .map(|removal| {
                let checkbox = gtk::CheckButton::with_label(&row_title(&removal));
                let review = review.downgrade();
                let selected_count = selected_count.clone();
                checkbox.connect_toggled(move |checkbox| {
                    let count = if checkbox.is_active() {
                        selected_count.get() + 1
                    } else {
                        selected_count.get() - 1
                    };
                    selected_count.set(count);
                    if let Some(review) = review.upgrade() {
                        review.set_sensitive(count > 0);
                    }
                });
                options.append(&checkbox);
                (removal, checkbox)
            })
            .collect();
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(280)
            .propagate_natural_height(true)
            .child(&options)
            .build();
        body.append(&scroll);
        body.append(&actions);
        window.set_child(Some(&body));
        window.set_default_widget(Some(&cancel));
        self.state.borrow_mut().confirming = true;

        let weak = Rc::downgrade(self);
        window.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                view.state.borrow_mut().confirming = false;
                view.show_message("Saved configuration removal canceled.", false);
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = window.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak_window = window.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(window) = weak_window.upgrade()
            {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);

        let weak = Rc::downgrade(self);
        let weak_window = window.downgrade();
        let focus_cancel = cancel.clone();
        review.connect_clicked(move |review| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            if !review.is_visible() {
                return;
            }
            let approved: Vec<_> = choices
                .iter()
                .filter(|(_, checkbox)| checkbox.is_active())
                .map(|(removal, _)| removal.clone())
                .collect();
            if approved.is_empty() {
                return;
            }
            let packages = label(&approved.iter().map(row_title).collect::<Vec<_>>().join("\n"));
            packages.set_selectable(true);
            scroll.set_child(Some(&packages));
            window.set_title(Some("Remove selected package configuration?"));
            explanation.set_text(&format!(
                "Ubuntu will permanently remove the selected packages’ saved system configuration in {release}. Their cleanup scripts can also remove system data."
            ));
            review.set_visible(false);
            remove.set_visible(true);
            focus_cancel.grab_focus();

            let weak = weak.clone();
            let weak_window = weak_window.clone();
            remove.connect_clicked(move |_| {
                let (Some(view), Some(window)) = (weak.upgrade(), weak_window.upgrade()) else {
                    return;
                };
                let mut state = view.state.borrow_mut();
                if !state.confirming || state.busy {
                    return;
                }
                state.confirming = false;
                drop(state);
                window.destroy();
                view.start(Task::Apply(Action::RemoveSavedUbuntuConfiguration(
                    release,
                    approved.clone(),
                )));
            });
        });
        window.present();
        cancel.grab_focus();
    }

    fn confirm_ubuntu_transaction(
        self: &Rc<Self>,
        changes: UbuntuTransactionReview,
        decision: mpsc::Sender<bool>,
    ) {
        if !self.state.borrow().busy || self.ubuntu_transaction_dialog.borrow().is_some() {
            let _ = decision.send(false);
            return;
        }

        let (title, explanation, accept, packages, notice) = match changes {
            UbuntuTransactionReview::Removals(review, removals) => {
                let (title, explanation, accept) = match review {
                    RemovalReview::Changes => (
                        "Review Ubuntu package removals",
                        "APT would remove these installed Ubuntu packages as part of the requested change."
                            .to_owned(),
                        "Remove and continue",
                    ),
                    RemovalReview::Unused(release) => (
                        "Review unused Ubuntu packages",
                        format!(
                            "APT proposes removing these automatically installed packages because they’re no longer needed in {release}. Their configuration files will be kept."
                        ),
                        "Remove packages",
                    ),
                };
                let packages = removals
                    .iter()
                    .map(|removal| {
                        format!(
                            "{}:{} · {}",
                            removal.name, removal.architecture, removal.version
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (
                    title,
                    explanation,
                    accept,
                    packages,
                    "Review the Ubuntu package removals to continue.",
                )
            }
            UbuntuTransactionReview::Downgrades(release, downgrades) => {
                let packages = downgrades
                    .iter()
                    .map(|downgrade| {
                        format!(
                            "{}:{} · {} → {}",
                            downgrade.name,
                            downgrade.architecture,
                            downgrade.installed_version,
                            downgrade.selected_version
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (
                    "Review Ubuntu package downgrades",
                    format!(
                        "APT would replace the installed versions below with the older versions you selected in {release}. Older versions may be unable to read settings or data saved by newer versions."
                    ),
                    "Install older versions",
                    packages,
                    "Review the Ubuntu package downgrades to continue.",
                )
            }
        };
        let window = gtk::Window::builder()
            .transient_for(&self.window)
            .modal(true)
            .title(title)
            .default_width(500)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&label(&explanation));
        let packages = label(&packages);
        packages.set_selectable(true);
        let list = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(280)
            .propagate_natural_height(true)
            .child(&packages)
            .build();
        body.append(&list);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let accept = gtk::Button::with_label(accept);
        accept.add_css_class("destructive-action");
        actions.append(&cancel);
        actions.append(&accept);
        body.append(&actions);
        window.set_child(Some(&body));
        window.set_default_widget(Some(&cancel));
        *self.ubuntu_transaction_dialog.borrow_mut() = Some(UbuntuTransactionDialog {
            window: window.clone(),
            decision,
        });

        let weak = Rc::downgrade(self);
        window.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                let _ = view.respond_to_ubuntu_transaction(false);
            }
            glib::Propagation::Proceed
        });
        let weak_window = window.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        let weak = Rc::downgrade(self);
        accept.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(window) = view.respond_to_ubuntu_transaction(true)
            {
                window.destroy();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak_window = window.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(window) = weak_window.upgrade()
            {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
        self.show_message(notice, false);
        window.present();
        cancel.grab_focus();
    }

    fn respond_to_ubuntu_transaction(&self, accepted: bool) -> Option<gtk::Window> {
        let pending = self.ubuntu_transaction_dialog.borrow_mut().take()?;
        let _ = pending.decision.send(accepted);
        Some(pending.window)
    }

    fn confirm_ubuntu_operation(self: &Rc<Self>, operation: UbuntuConfirmation) {
        let (title, description, label_text, canceled, targets) = match &operation {
            UbuntuConfirmation::Install(review) => (
                if review.review.identities.len() == 1 {
                    "Install options".to_owned()
                } else {
                    "Install packages".to_owned()
                },
                "Choose where to install the selected packages. Package setup runs inside the compatibility environment.",
                "Install",
                "Installation canceled.",
                Release::ALL.to_vec(),
            ),
            UbuntuConfirmation::Update(release) => (
                format!("Update {release}?"),
                "APT will apply available upgrades from the configured signed repositories. You’ll review any required removals before the update continues.",
                "Update Ubuntu",
                "Update canceled.",
                vec![*release],
            ),
            UbuntuConfirmation::AptUpdate(package, version) => (
                format!("Update {} to {version}?", package.name),
                "APT will install this version from the signed repositories configured for the Ubuntu environment. You’ll review any required removals before the update continues.",
                "Update package",
                "Update canceled.",
                vec![package.release],
            ),
            UbuntuConfirmation::Reinstall(package) => (
                format!("Reinstall {} {}?", package.name, package.version),
                "APT will restore the package files from the exact installed version. Existing configuration files with your changes are kept by default.",
                "Reinstall package",
                "Reinstallation canceled.",
                vec![package.release],
            ),
            UbuntuConfirmation::Publisher(package, update) => (
                format!("Update {} to {}?", package.name, update.version),
                if update.links_feed {
                    "APT will install the approved signed package and resolve its dependencies in Ubuntu. This update matches the installed release to the publisher’s feed."
                } else {
                    "Arch DEB will download the approved package from the signed publisher feed. APT will install it and resolve its dependencies inside Ubuntu."
                },
                "Update package",
                "Update canceled.",
                vec![package.release],
            ),
            UbuntuConfirmation::Resume(pending) => (
                "Resume Ubuntu configuration".to_owned(),
                "Finish configuring packages from the interrupted Ubuntu transaction.",
                "Resume configuration",
                "Configuration resume canceled.",
                pending.clone(),
            ),
        };
        let mut state = self.state.borrow_mut();
        if state.busy || state.confirming || targets.is_empty() {
            return;
        }
        let preferred_recovery = if matches!(operation, UbuntuConfirmation::Resume(_)) {
            [state.selection.ubuntu_release(), state.last_resume_scope]
                .into_iter()
                .flatten()
                .find_map(|scope| targets.iter().position(|target| *target == scope))
        } else {
            None
        };
        let (preferred_install, release_choice_notice) = match &operation {
            UbuntuConfirmation::Install(review) => match review.destination(&state) {
                UbuntuInstallDestination::Ready(release) => (Some(release), None),
                UbuntuInstallDestination::Choose(notice) => (None, Some(notice)),
            },
            _ => (None, None),
        };
        let require_release_choice = release_choice_notice.is_some();
        let existing_releases = state.ubuntu_environments.clone();
        state.confirming = true;
        drop(state);

        let dialog = gtk::Window::builder()
            .transient_for(&self.window)
            .modal(true)
            .title(title)
            .default_width(540)
            .build();

        let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);

        body.append(&label(description));
        if matches!(operation, UbuntuConfirmation::Install(_)) && !ubuntu::runtime_available() {
            body.append(&label(
                "Arch DEB will ask for administrator approval to install Podman and its dependencies from Arch’s official repositories.",
            ));
        }

        let release_options: Vec<_> = require_release_choice
            .then_some(None)
            .into_iter()
            .chain(targets.iter().copied().map(Some))
            .collect();
        let release_labels: Vec<_> = release_options
            .iter()
            .map(|release| match release {
                Some(release) => release.to_string(),
                None => "Choose an Ubuntu release".to_owned(),
            })
            .collect();
        let release_names: Vec<&str> = release_labels.iter().map(String::as_str).collect();
        let release_picker = gtk::DropDown::from_strings(&release_names);
        let initial_target = preferred_install
            .and_then(|release| targets.iter().position(|candidate| *candidate == release))
            .or_else(|| {
                targets
                    .iter()
                    .position(|release| *release == Release::default())
            })
            .unwrap_or_default();
        let initial_target = if require_release_choice {
            0
        } else {
            preferred_recovery.unwrap_or(initial_target) as u32
        };
        release_picker.set_selected(initial_target);
        if targets.len() > 1 {
            let release_caption = gtk::Label::with_mnemonic("Install _destination");
            release_caption.set_mnemonic_widget(Some(&release_picker));
            let chooser = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            chooser.append(&release_caption);
            chooser.append(&release_picker);
            body.append(&chooser);
            if let Some(notice) = release_choice_notice {
                body.append(&label(notice));
            }
        } else if matches!(
            operation,
            UbuntuConfirmation::Resume(_) | UbuntuConfirmation::Update(..)
        ) {
            body.append(&label(&release_labels[0]));
        }

        if let UbuntuConfirmation::Install(review) = &operation {
            let packages = review
                .review
                .identities
                .iter()
                .map(|package| {
                    format!(
                        "{} {} · {}",
                        package.name, package.version, package.architecture
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let package_list = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .max_content_height(200)
                .propagate_natural_height(true)
                .child(&label(&packages))
                .build();
            body.append(&package_list);
            if review.review.downloaded_publisher() {
                body.append(&label("Verified publisher: Mozilla · packages.mozilla.org"));
            }
        }
        if let UbuntuConfirmation::Publisher(package, update) = &operation {
            body.append(&label(&format!(
                "{} {} · {} · {}\n{}\n{}",
                package.name,
                update.version,
                package.release,
                update.architecture,
                update.publisher,
                update.repository,
            )));
            if package.architecture != update.architecture {
                body.append(&label(&format!(
                    "Package architecture changes from {} to {}.",
                    package.architecture, update.architecture,
                )));
            }
        }
        if let UbuntuConfirmation::AptUpdate(package, version) = &operation {
            body.append(&label(&format!(
                "{} {version}\n{} · Installed architecture {}",
                package.name, package.release, package.architecture,
            )));
        }
        if let UbuntuConfirmation::Reinstall(package) = &operation {
            body.append(&label(&format!(
                "{} · {}",
                package.release, package.architecture,
            )));
        }
        let run_services = matches!(
            operation,
            UbuntuConfirmation::Install(_)
        )
        .then(|| {
            let option = gtk::CheckButton::with_mnemonic("Run Ubuntu _system services");
            let help = label(
                "Arch DEB prepares systemd from Ubuntu’s signed repositories. Enabled services can keep running until you stop them.",
            );
            help.set_visible(false);
            body.append(&option);
            body.append(&help);
            option.connect_toggled(move |option| help.set_visible(option.is_active()));
            option
        });

        let configure = gtk::CheckButton::with_mnemonic("Show package _configuration");
        let resuming = matches!(operation, UbuntuConfirmation::Resume(_));
        let mut configuration_help = "Package questions and configuration file choices appear in a private Ubuntu window. Closing it interrupts package setup. Use Resume configuration to finish pending setup.".to_owned();
        if matches!(operation, UbuntuConfirmation::Reinstall(_)) {
            configuration_help.push_str(
                " TigerVNC and Ubuntu’s graphical configuration tools must already be installed.",
            );
        } else if !ubuntu::viewer_available() {
            configuration_help.push_str(" Arch DEB will ask for administrator approval to install TigerVNC Viewer from Arch Extra.");
        }
        let help = label(&configuration_help);
        body.append(&configure);
        body.append(&help);
        if resuming {
            help.set_text("Automatic repair keeps your existing configuration files and uses default answers. To show package configuration, TigerVNC and Ubuntu’s graphical configuration tools must already be installed.");
            let configure = configure.clone();
            release_picker.connect_selected_notify(move |_| configure.set_active(false));
        } else {
            help.set_visible(false);
            configure.connect_toggled(move |configure| help.set_visible(configure.is_active()));
        }
        let resume_archives = resuming.then(|| {
            let (controls, archives) = resume_archive_picker(&dialog, &release_picker);
            body.append(&controls);
            archives
        });
        let bundled_update = if let UbuntuConfirmation::Install(review) = &operation
            && let Some(source) = &review.bundled_update
        {
            let option = gtk::CheckButton::with_mnemonic("Use the bundled key for _updates");
            body.append(&option);
            body.append(&label(
                "The selected package supplies this key. Confirm the publisher’s identity and fingerprint separately before letting this feed supply updates.",
            ));
            body.append(&publisher_source_details(source));
            let toggle = option.downgrade();
            release_picker.connect_selected_notify(move |_| {
                if let Some(option) = toggle.upgrade() {
                    option.set_active(false);
                }
            });
            Some((option, source.clone()))
        } else {
            None
        };

        let use_publisher = publisher_dependencies_option();
        let publisher_approvals = if let UbuntuConfirmation::Install(review) = &operation {
            let batch = review.review.identities.len() > 1;
            let (choices, expander) = if batch {
                let expander = gtk::Expander::new(Some("Publisher repositories for dependencies"));
                let choices = gtk::Box::new(gtk::Orientation::Vertical, 8);
                choices.set_margin_top(10);
                let instructions = label(
                    "The signed repositories for checked packages can supply shared dependencies for this installation. Enter new feed details from the publisher’s documentation.",
                );
                instructions.set_max_width_chars(62);
                choices.append(&instructions);
                expander.set_child(Some(&choices));
                body.append(&expander);
                (choices, Some(expander))
            } else {
                (body.clone(), None)
            };
            let state = self.state.borrow();
            let installed = &state.ubuntu_installed;
            let roots = review
                .review
                .identities
                .iter()
                .map(|package| {
                    InstallPublisherApproval::append(
                        &choices,
                        package,
                        installed,
                        &release_picker,
                        &release_options,
                        batch,
                    )
                })
                .collect();
            Some(InstallPublisherApprovals {
                roots,
                batch: expander,
            })
        } else {
            if matches!(&operation, UbuntuConfirmation::Publisher(_, update) if update.apt_source().is_some())
            {
                body.append(&use_publisher);
            }
            None
        };

        let (enable_compat_architecture, offline_install) = if let UbuntuConfirmation::Install(
            review,
        ) = &operation
        {
            let options = gtk::Box::new(gtk::Orientation::Vertical, 8);
            options.set_margin_top(8);
            let enable_compat_architecture = review.review.optional_compat_architecture().map(|architecture| {
                let option = gtk::CheckButton::with_label("Enable 32-bit Ubuntu packages");
                let architecture = match architecture {
                    "armhf" => "32-bit ARM (armhf)",
                    "i386" => "32-bit x86 (i386)",
                    architecture => architecture,
                };
                let description = label(&format!(
                    "Enable {architecture} packages for apps that need 32-bit dependencies indirectly."
                ));
                options.append(&option);
                options.append(&description);
                option
            });
            let offline_install = (!review.review.downloaded_publisher()
                && targets.iter().any(|release| existing_releases.contains(release))).then(|| {
                let option = gtk::CheckButton::with_mnemonic("Install without _downloads");
                let description = label("Use files you selected, installed dependencies, and Ubuntu’s cached packages. This requires an existing Ubuntu environment.");
                options.append(&option);
                options.append(&description);
                let mut network_options = Vec::new();
                network_options.extend(run_services.iter().cloned());
                if let Some((toggle, _)) = &bundled_update {
                    network_options.push(toggle.clone());
                }
                if let Some(approvals) = &publisher_approvals {
                    network_options.extend(approvals.roots.iter().map(|root| root.enabled.clone()));
                }
                option.connect_toggled(move |option| {
                    for toggle in &network_options {
                        if option.is_active() {
                            toggle.set_active(false);
                        }
                        toggle.set_sensitive(!option.is_active());
                    }
                });
                let supported = {
                    let release_options = release_options.clone();
                    move |index| release_options.get(index as usize)
                        .copied()
                        .flatten()
                        .is_some_and(|release| existing_releases.contains(&release))
                };
                option.set_sensitive(supported(release_picker.selected()));
                let toggle = option.clone();
                release_picker.connect_selected_notify(move |picker| {
                    let available = supported(picker.selected());
                    if !available {
                        toggle.set_active(false);
                    }
                    toggle.set_sensitive(available);
                });
                option
            });
            if enable_compat_architecture.is_some() || offline_install.is_some() {
                let advanced = gtk::Expander::new(Some("Advanced options"));
                advanced.set_child(Some(&options));
                body.append(&advanced);
            }
            (enable_compat_architecture, offline_install)
        } else {
            (None, None)
        };

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let accept = gtk::Button::with_label(label_text);
        accept.add_css_class("suggested-action");
        if require_release_choice {
            accept.set_sensitive(false);
            let accept = accept.clone();
            let release_options = release_options.clone();
            release_picker.connect_selected_notify(move |picker| {
                accept.set_sensitive(
                    release_options
                        .get(picker.selected() as usize)
                        .is_some_and(Option::is_some),
                );
            });
        }
        actions.append(&cancel);
        actions.append(&accept);
        if bundled_update.is_some()
            || publisher_approvals
                .as_ref()
                .is_some_and(|approvals| approvals.batch.is_some())
        {
            let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let scroll = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .max_content_height(440)
                .propagate_natural_height(true)
                .vexpand(true)
                .child(&body)
                .build();
            actions.set_margin_top(8);
            actions.set_margin_bottom(18);
            actions.set_margin_end(18);
            layout.append(&scroll);
            layout.append(&actions);
            dialog.set_child(Some(&layout));
        } else {
            body.append(&actions);
            dialog.set_child(Some(&body));
        }
        dialog.set_default_widget(Some(&cancel));

        let weak = Rc::downgrade(self);
        dialog.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                view.state.borrow_mut().confirming = false;
                view.show_message(canceled, false);
                view.render();
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak_window.upgrade() {
                dialog.close();
            }
        });
        let weak = Rc::downgrade(self);
        let weak_window = dialog.downgrade();
        accept.connect_clicked(move |_| {
            let (Some(dialog), Some(view), Some(release)) = (
                weak_window.upgrade(),
                weak.upgrade(),
                release_options
                    .get(release_picker.selected() as usize)
                    .copied()
                    .flatten(),
            ) else {
                return;
            };
            let configuration = if configure.is_active() {
                Configuration::Interactive
            } else {
                Configuration::Defaults
            };
            let action = match &operation {
                UbuntuConfirmation::Install(review) => {
                    let dependencies = if let Some(approvals) = &publisher_approvals {
                        let Some(dependencies) = approvals.read(release) else {
                            return;
                        };
                        dependencies
                    } else {
                        PublisherDependencies::Disabled
                    };
                    let bundled_update = bundled_update
                        .as_ref()
                        .filter(|(option, _)| option.is_active())
                        .map(|(_, source)| Box::new(source.as_ref().clone()));
                    let mut review = review.review.clone();
                    if enable_compat_architecture
                        .as_ref()
                        .is_some_and(gtk::CheckButton::is_active)
                    {
                        Arc::make_mut(&mut review).request_compat_architecture();
                    }
                    Action::InstallUbuntu(
                        review,
                        release,
                        configuration,
                        InstallOptions {
                            dependencies,
                            bundled_update,
                            offline: offline_install
                                .as_ref()
                                .is_some_and(gtk::CheckButton::is_active),
                        },
                        run_services
                            .as_ref()
                            .is_some_and(gtk::CheckButton::is_active),
                    )
                }
                UbuntuConfirmation::Update(_) => Action::UpdateUbuntu(release, configuration),
                UbuntuConfirmation::AptUpdate(package, version) => {
                    Action::UpdateUbuntuApt(package.clone(), version.clone(), configuration)
                }
                UbuntuConfirmation::Reinstall(package) => {
                    Action::ReinstallUbuntu(package.clone(), configuration)
                }
                UbuntuConfirmation::Publisher(package, update) => Action::UpdateUbuntuPublisher(
                    package.clone(),
                    update.clone(),
                    configuration,
                    use_publisher.is_active(),
                ),
                UbuntuConfirmation::Resume(_) => {
                    let archives = resume_archives
                        .as_ref()
                        .map_or_else(Vec::new, |paths| paths.take());
                    Action::ResumeUbuntu(release, configuration, archives)
                }
            };
            view.state.borrow_mut().confirming = false;
            dialog.destroy();
            view.start(Task::Apply(action));
        });
        dialog.present();
    }

    fn confirm_publisher_update(self: &Rc<Self>, title: &str, update: Arc<Update>) {
        let explanation = if update.links_feed {
            "The feed no longer lists your installed version. Applying this signed update also links future updates to this publisher."
        } else {
            "Pacman will install the package from the verified feed."
        };
        self.confirm(
            &format!("Update {title} to {}?", update.version),
            &format!("{explanation}\n\n{}", update.publisher),
            "Update",
            Action::UpdateLocal(update),
        );
    }

    fn configure_publisher(
        self: &Rc<Self>,
        target: FeedTarget,
        title: &str,
        settings: PublisherFeedSettings,
    ) {
        let (hint, bundled, current) = match settings {
            PublisherFeedSettings::Add { hint, bundled } => (hint, bundled, None),
            PublisherFeedSettings::Change(source) => (None, None, Some(source)),
        };
        let changing = current.is_some();
        let operation = if changing { "Change" } else { "Add" };
        let dialog = gtk::Window::builder()
            .transient_for(&self.window)
            .modal(true)
            .title(format!("{operation} update feed for {title}"))
            .default_width(535)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
        body.set_margin_top(18);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        let bundled = bundled.map(|source| {
            let section = gtk::Box::new(gtk::Orientation::Vertical, 10);
            let heading = label("Bundled signing key");
            heading.add_css_class("heading");
            section.append(&heading);
            section.append(&label(
                "This key comes from the package you installed. Confirm the publisher’s identity and fingerprint separately before trusting the key.",
            ));
            section.append(&publisher_source_details(&source));
            let use_key = gtk::Button::with_label("Use bundled key");
            use_key.set_halign(gtk::Align::End);
            use_key.add_css_class("suggested-action");
            section.append(&use_key);
            body.append(&section);
            body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            (use_key, source)
        });
        let instructions = label(if changing {
            "Enter the replacement feed details and full signing key fingerprint from the publisher’s documentation. The current feed stays in use until the replacement verifies."
        } else if hint.is_some() {
            "The package provided these repository details. Check them against the publisher’s documentation, then enter the signing key URL and fingerprint from that documentation."
        } else {
            "Enter the repository details, signing key URL, and fingerprint from the publisher’s documentation. Arch DEB verifies the feed before offering an update."
        });
        instructions.set_max_width_chars(62);
        body.append(&instructions);

        let form = PublisherSourceForm::new(hint.as_deref());
        if let Some(source) = &current {
            let fingerprint = label(&format!("Current signing key\n{}", source.fingerprint));
            fingerprint.set_selectable(true);
            body.append(&fingerprint);
            for (entry, value) in form.entries.iter().zip([
                &source.repository,
                &source.suite,
                &source.component,
                &source.key_url,
            ]) {
                entry.set_text(value);
            }
        }

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let add = gtk::Button::with_label(if changing {
            "Verify and change feed"
        } else {
            "Verify and add feed"
        });
        actions.append(&cancel);
        actions.append(&add);
        if bundled.is_some() {
            body.append(&form.widget);
            let layout = gtk::Box::new(gtk::Orientation::Vertical, 8);
            let scroll = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .max_content_height(460)
                .propagate_natural_height(true)
                .vexpand(true)
                .child(&body)
                .build();
            actions.set_margin_bottom(18);
            actions.set_margin_end(18);
            layout.append(&scroll);
            layout.append(&actions);
            dialog.set_child(Some(&layout));
        } else {
            add.add_css_class("suggested-action");
            body.append(&form.scrollable());
            body.append(&actions);
            dialog.set_child(Some(&body));
        }
        dialog.set_default_widget(Some(&cancel));
        self.state.borrow_mut().confirming = true;

        let weak = Rc::downgrade(self);
        dialog.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                let mut state = view.state.borrow_mut();
                state.confirming = false;
                state.update_review_active = false;
                drop(state);
                view.show_message(
                    if changing {
                        "Update feed change canceled."
                    } else {
                        "Open a newer .deb to update manually."
                    },
                    false,
                );
                view.handle_queued_request();
            }
            glib::Propagation::Proceed
        });
        let weak_window = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak_window.upgrade() {
                dialog.close();
            }
        });

        let weak = Rc::downgrade(self);
        let weak_window = dialog.downgrade();
        let package = target.package().to_owned();
        let first = form.entries[0].clone();
        let submit = move |source| {
            let (Some(dialog), Some(view)) = (weak_window.upgrade(), weak.upgrade()) else {
                return;
            };
            let mut state = view.state.borrow_mut();
            if !state.confirming || state.busy {
                return;
            }
            state.confirming = false;
            drop(state);
            dialog.destroy();
            view.start(Task::ConfigureFeed(target.clone(), source));
        };
        let submit_manual = submit.clone();
        add.connect_clicked(move |_| {
            if let Some(source) = form.read(&package) {
                submit_manual(Box::new(source));
            }
        });
        let has_bundled = bundled.is_some();
        if let Some((button, source)) = bundled {
            button.connect_clicked(move |_| submit(source.clone()));
        }
        dialog.present();
        if has_bundled {
            cancel.grab_focus();
        } else {
            first.grab_focus();
        }
    }

    fn confirm_ubuntu_remove(
        self: &Rc<Self>,
        package: Arc<ubuntu::Package>,
        suite_entry: Option<&str>,
    ) {
        let mut details = String::new();
        if let Some(entry) = suite_entry {
            details.push_str(&format!(
                "{entry} is provided by {}. This removes the owning package, which may provide other apps.\n\n",
                package.name
            ));
        }
        details.push_str("APT will resolve dependencies and keep package configuration files. If other packages must be removed, you’ll review the exact list before continuing.");
        self.confirm(
            &format!("Uninstall {} from {}?", package.name, package.release),
            &details,
            "Uninstall",
            Action::RemoveUbuntu(package),
        );
    }

    fn confirm_remove(self: &Rc<Self>) {
        let state = self.state.borrow();
        let selected = state.selection.clone();
        let existing_local = state.file.clone().zip(
            state
                .reviewed_local
                .as_ref()
                .map(|review| review.native.clone()),
        );
        drop(state);
        if let Selection::Ubuntu(package) = &selected {
            self.confirm_ubuntu_remove(package.clone(), None);
            return;
        }
        if let Selection::Local(identity) = selected {
            if let Some((file, review)) = existing_local
                && let Some(provider) = local_deb::removable_provider(&review)
            {
                self.confirm(
                    &format!("Remove {provider}?"),
                    "Pacman will remove the existing package. Your personal profile and settings stay on disk. You can then install the selected .deb.",
                    "Remove existing installation",
                    Action::RemoveLocalProvider(file, review),
                );
                return;
            }
            self.confirm(
                &format!("Uninstall {}?", identity.title),
                "Pacman will remove the package’s installed files.",
                "Uninstall",
                Action::RemoveLocal(identity.name),
            );
            return;
        }
        let existing = self
            .state
            .borrow()
            .status
            .as_ref()
            .filter(|status| status.version.is_none())
            .and_then(|status| status.existing_provider.as_deref())
            .filter(|provider| can_remove_existing(provider))
            .map(str::to_owned);
        if let Some(package) = existing {
            self.confirm(
                &format!("Remove {package}?"),
                "Pacman will remove the existing installation. Your settings, extensions, and projects are kept. You can then install the verified Microsoft package.",
                "Remove existing installation",
                Action::Code(DesktopAction::RemoveExisting(package)),
            );
            return;
        }
        self.confirm(
            "Uninstall Visual Studio Code?",
            "Pacman will remove the application. Your settings, extensions, and projects are kept.",
            "Uninstall",
            Action::Code(DesktopAction::Remove),
        );
    }

    fn confirm(self: &Rc<Self>, title: &str, detail: &str, button: &str, action: Action) {
        let mut state = self.state.borrow_mut();
        if state.busy || state.confirming {
            return;
        }
        state.confirming = true;
        drop(state);

        let dialog = gtk::AlertDialog::builder()
            .message(title)
            .detail(detail)
            .modal(true)
            .build();
        dialog.set_buttons(&["Cancel", button]);
        dialog.set_cancel_button(0);
        dialog.set_default_button(0);
        let weak = Rc::downgrade(self);
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(view) = weak.upgrade() {
                let mut state = view.state.borrow_mut();
                state.confirming = false;
                if result != Ok(1)
                    && matches!(
                        &action,
                        Action::Code(DesktopAction::UpdateTo(_)) | Action::UpdateLocal(_)
                    )
                {
                    state.update_review_active = false;
                }
                drop(state);
                if result == Ok(1) {
                    view.start(Task::Apply(action));
                } else if matches!(&action, Action::LaunchUbuntuEntry(_)) {
                    view.show_message("Application launch canceled.", false);
                    view.finish_menu_visibility();
                } else {
                    if matches!(&action, Action::Code(DesktopAction::Rollback(..))) {
                        view.show_message(
                            "Installation of an older Visual Studio Code version canceled.",
                            false,
                        );
                    } else if matches!(&action, Action::RestoreUbuntuBackup(_)) {
                        view.show_message("Ubuntu backup restore canceled.", false);
                    }
                    view.render();
                    view.handle_queued_request();
                }
            }
        });
    }

    fn finish_menu_visibility(self: &Rc<Self>) {
        if self.menu_auto_hide.replace(false) {
            self.hide_until_displays_close();
        }
        self.handle_queued_request();
    }

    fn finish_native_menu_removal(self: &Rc<Self>, review: Result<native_menu::Removal>) {
        self.state.borrow_mut().busy = false;
        match review {
            Ok(review) => self.confirm(
                &format!("Uninstall {}?", review.title),
                "Pacman will remove the package’s installed files.",
                "Uninstall",
                Action::RemoveNativeFromMenu(review),
            ),
            Err(error) => {
                self.show_message(&format!("{error:#}"), true);
                self.render();
                self.handle_queued_request();
            }
        }
    }

    fn finish_ubuntu_menu(self: &Rc<Self>, outcome: Result<UbuntuMenuOutcome>) {
        let mut state = self.state.borrow_mut();
        state.busy = false;
        if let Ok(UbuntuMenuOutcome::Launched {
            graphics_prepared: Some(scope),
            ..
        }) = &outcome
        {
            state.mark_graphics_ready(*scope);
        }
        drop(state);
        self.render();
        match outcome {
            Ok(UbuntuMenuOutcome::Resolved(launch)) => {
                let mode = launch.target.mode;
                let setup = match &launch.input {
                    UbuntuMenuInput::Files(_) | UbuntuMenuInput::Action(_) => {
                        self.ubuntu_display_setup(&launch.package, mode, launch.terminal)
                    }
                    UbuntuMenuInput::Link(_) if ubuntu::arch_desktop_enabled(&launch.package) => {
                        Ok(Vec::new())
                    }
                    UbuntuMenuInput::Link(_) => ubuntu::reuse_link_display(launch.package.release)
                        .map(|reused| {
                            if reused {
                                Vec::new()
                            } else {
                                self.ubuntu_display_requirements(&launch.package, mode.cold())
                            }
                        }),
                };
                let mut setup = match setup {
                    Ok(setup) => setup,
                    Err(error) => {
                        self.finish_ubuntu_menu_error(error);
                        return;
                    }
                };
                if setup.is_empty() {
                    self.start(Task::Apply(Action::LaunchUbuntuEntry(launch)));
                    return;
                }
                let release = launch.target.release;
                let action = match &launch.input {
                    UbuntuMenuInput::Action(_) => format!("Launch {}", launch.title),
                    UbuntuMenuInput::Files(files) if files.is_empty() => {
                        format!("Launch {}", launch.title)
                    }
                    UbuntuMenuInput::Files(files)
                        if files.iter().any(|path| {
                            std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
                        }) =>
                    {
                        format!("Open the selection in {}", launch.title)
                    }
                    UbuntuMenuInput::Files(files) if files.len() == 1 => {
                        format!("Open a file in {}", launch.title)
                    }
                    UbuntuMenuInput::Files(files) => {
                        format!("Open {} files in {}", files.len(), launch.title)
                    }
                    UbuntuMenuInput::Link(_) => format!("Open an app link in {}", launch.title),
                };
                let title = if mode == SessionPreference::Wayland {
                    format!("{action} with Wayland in {release}?")
                } else {
                    format!("{action} in {release}?")
                };
                let launch_only = matches!(&launch.input, UbuntuMenuInput::Action(_))
                    || matches!(&launch.input, UbuntuMenuInput::Files(files) if files.is_empty());
                let accept = match (mode == SessionPreference::Wayland, launch_only) {
                    (false, true) => "Set up and launch",
                    (false, false) => "Set up and open",
                    (true, true) => "Launch with Wayland",
                    (true, false) => "Open with Wayland",
                };
                if matches!(&launch.input, UbuntuMenuInput::Files(files) if !files.is_empty()) {
                    setup.push("Arch DEB will copy the selected files into ~/Host files before opening them.".into());
                }
                self.window.present();
                self.confirm(
                    &title,
                    &setup.join("\n\n"),
                    accept,
                    Action::LaunchUbuntuEntry(launch),
                );
            }
            Ok(UbuntuMenuOutcome::Launched { message, .. }) => {
                self.show_message(&message, false);
                self.finish_menu_visibility();
            }
            Ok(UbuntuMenuOutcome::ReviewRemoval(package, suite_entry)) => {
                self.confirm_ubuntu_remove(package, suite_entry.as_deref());
            }
            Err(error) => self.finish_ubuntu_menu_error(error),
        }
    }

    fn finish_ubuntu_menu_error(self: &Rc<Self>, error: anyhow::Error) {
        self.menu_auto_hide.set(false);
        let restart = error.downcast_ref::<ubuntu::RestartRecovery>();
        if let Some(plan) = restart {
            self.state.borrow_mut().record_restart_failure(plan);
            self.render();
        }
        self.window.present();
        let message = restart.map_or_else(
            || format!("{error:#}"),
            |plan| {
                format!(
                    "{} could not restart. Select it and choose Repair Ubuntu.",
                    plan.release
                )
            },
        );
        self.show_message(&message, true);
        self.handle_queued_request();
    }

    fn start(self: &Rc<Self>, task: Task) {
        let document_scope = match &task {
            Task::Documents(scope, _) => Some(*scope),
            _ => None,
        };
        let menu_task = matches!(
            &task,
            Task::ResolveUbuntuMenu(..)
                | Task::ResolveUbuntuMenuRemoval(_)
                | Task::Apply(Action::LaunchUbuntuEntry(_))
        );
        let native_menu_task = matches!(&task, Task::ResolveNativeMenuRemoval(_));
        let app_links_task = matches!(&task, Task::AppLinks(_));
        let service_ports_task = matches!(&task, Task::ServicePorts(..));
        let user_services_task = matches!(&task, Task::UserServices(..));
        let mut state = self.state.borrow_mut();
        if state.busy {
            return;
        }
        state.busy = true;
        let known_update_apps =
            matches!(&task, Task::CheckAllUpdates).then(|| KnownUpdateApps::from(&*state));
        if let Task::Apply(Action::ResumeUbuntu(release, ..)) = &task {
            state.last_resume_scope = Some(*release);
        }
        let observed_ubuntu = (state.ubuntu_inventory_observed
            && matches!(
                &task,
                Task::Review(_)
                    | Task::ReviewUbuntu(_)
                    | Task::ReviewMozillaApp(_)
                    | Task::Apply(Action::RemoveLocalProvider(..) | Action::InstallLocal(..))
            ))
        .then(|| ObservedUbuntuInventory {
            packages: state.ubuntu_installed.clone(),
            unavailable: state
                .ubuntu_recovery
                .iter()
                .copied()
                .chain(
                    state
                        .ubuntu_restart_recoveries
                        .iter()
                        .map(|item| item.release),
                )
                .collect(),
        });
        drop(state);

        self.show_task_message(
            document_scope.is_some(),
            service_ports_task,
            user_services_task,
            match &task {
                Task::Refresh => "Reading the pacman package database…",
                Task::Review(_) => "Reviewing the Debian package…",
                Task::ReviewUbuntu(_) => "Reviewing packages for Ubuntu…",
                Task::ReviewMozillaApp(_) => "Downloading from Mozilla’s signed feed…",
                Task::ReadUbuntuInstallBundle(_) => "Reviewing repository information in the .deb…",
                Task::CheckUpdate
                | Task::CheckUbuntuCodeUpdate(_)
                | Task::CheckArchDesktopCodeUpdate(_) => {
                    "Checking Microsoft’s signed feed for VS Code updates…"
                }
                Task::CheckAllUpdates => "Checking for updates to installed apps…",
                Task::CheckPublisher(_) | Task::CheckUbuntuPublisher(..) => {
                    "Checking the publisher’s signed feed…"
                }
                Task::CheckUbuntuApt(_) => "Checking Ubuntu’s signed APT sources for this app…",
                Task::ReadNativeFeed(_) | Task::ReadUbuntuFeed(_) => {
                    "Reading package repository details…"
                }
                Task::ReadUbuntuBackup(_) => "Reading the Ubuntu backup…",
                Task::ReadSavedUbuntuConfiguration(_) => {
                    "Checking for saved Ubuntu package configuration…"
                }
                Task::ConfigureFeed(_, _) => "Verifying the feed and the installed package…",
                Task::ResolveUbuntuMenu(..) => "Finding the Ubuntu application…",
                Task::ResolveUbuntuMenuRemoval(_) => "Finding the installed Ubuntu package…",
                Task::ResolveNativeMenuRemoval(_) => "Finding the installed Arch package…",
                Task::AppLinks(_) => "Reading Ubuntu app link settings…",
                Task::ServicePorts(_, ServicePortAction::List) => "Reading local access ports…",
                Task::ServicePorts(_, ServicePortAction::Forward { .. }) => {
                    "Starting the port forward…"
                }
                Task::ServicePorts(_, ServicePortAction::Stop(_)) => "Stopping the port forward…",
                Task::UserServices(_, UserServicesOperation::List) => {
                    "Reading Ubuntu user services…"
                }
                Task::UserServices(_, UserServicesOperation::Change(_, _)) => {
                    "Applying the approved user service change…"
                }
                Task::Documents(_, DocumentAction::List) => "Reading files in Ubuntu…",
                Task::Documents(_, DocumentAction::Import(_)) => "Copying the file into Ubuntu…",
                Task::Documents(_, DocumentAction::ImportFolder(_)) => {
                    "Copying the folder into Ubuntu…"
                }
                Task::Documents(_, DocumentAction::Export(..)) => "Saving the copy to Arch…",
                Task::Documents(_, DocumentAction::PreparePrint(_)) => {
                    "Preparing the PDF for printing…"
                }
                Task::Documents(_, DocumentAction::Open(..)) => "Opening the selection in Ubuntu…",
                Task::Apply(Action::Code(DesktopAction::Remove)) => {
                    "Preparing to uninstall Visual Studio Code…"
                }
                Task::Apply(Action::Code(DesktopAction::RemoveExisting(_))) => {
                    "Preparing to remove the existing Visual Studio Code package…"
                }
                Task::Apply(Action::Code(DesktopAction::Rollback(..))) => {
                    "Preparing to install the older Visual Studio Code version…"
                }
                Task::Apply(
                    Action::RemoveLocal(_)
                    | Action::RemoveLocalProvider(..)
                    | Action::RemoveNativeFromMenu(_),
                ) => "Preparing to remove the selected package…",
                Task::Apply(Action::UpdateLocal(_) | Action::UpdateUbuntuPublisher(..)) => {
                    "Downloading the verified update…"
                }
                Task::Apply(Action::UpdateUbuntuApt(..)) => {
                    "Applying the approved Ubuntu package update…"
                }
                Task::Apply(Action::ReinstallUbuntu(..)) => "Reinstalling the Ubuntu package…",
                Task::Apply(Action::ReconfigureUbuntu(_)) => "Opening Ubuntu package setup…",
                Task::Apply(
                    Action::InstallUbuntu(..)
                    | Action::InstallLocal(..)
                    | Action::Code(DesktopAction::Install(..)),
                ) => "Preparing installation…",
                Task::Apply(Action::LaunchUbuntu(..)) => "Opening the Ubuntu display…",
                Task::Apply(Action::LaunchUbuntuWithMicrophone(_)) => {
                    "Opening the Ubuntu display with microphone access…"
                }
                Task::Apply(Action::LaunchUbuntuWithClipboard(..)) => {
                    "Opening the Ubuntu display with clipboard sharing…"
                }
                Task::Apply(Action::LaunchUbuntuWithHardwareGraphics(_)) => {
                    "Opening the Ubuntu display with hardware graphics…"
                }
                Task::Apply(Action::RememberUbuntuWallet(..)) => {
                    "Saving the Ubuntu keyring unlock in your desktop wallet…"
                }
                Task::Apply(Action::ForgetUbuntuWallet(_)) => {
                    "Removing the saved Ubuntu keyring unlock from your desktop wallet…"
                }
                Task::Apply(Action::LaunchUbuntuTerminal(_)) => "Opening the Ubuntu terminal…",
                Task::Apply(Action::LaunchUbuntuEntry(_)) => "Opening the Ubuntu application…",
                Task::Apply(Action::UpdateUbuntu(..)) => "Checking Ubuntu APT sources…",
                Task::Apply(Action::ResumeUbuntu(..)) => "Resuming Ubuntu package configuration…",
                Task::Apply(Action::RepairUbuntuRestart(_)) => "Repairing the Ubuntu environment…",
                Task::Apply(Action::ExportUbuntuBackup(..)) => "Preparing the Ubuntu backup…",
                Task::Apply(Action::RestoreUbuntuBackup(_)) => "Restoring the Ubuntu environment…",
                Task::Apply(Action::UbuntuServices(_, UbuntuServiceAction::Enable)) => {
                    "Preparing Ubuntu services…"
                }
                Task::Apply(Action::UbuntuServices(_, UbuntuServiceAction::Start)) => {
                    "Starting Ubuntu services…"
                }
                Task::Apply(Action::UbuntuServices(_, UbuntuServiceAction::Stop)) => {
                    "Stopping Ubuntu services…"
                }
                Task::Apply(Action::RemoveUbuntu(..)) => "Preparing to uninstall from Ubuntu…",
                Task::Apply(Action::RemoveUnusedUbuntu(_)) => {
                    "Checking for unused Ubuntu packages…"
                }
                Task::Apply(Action::RemoveSavedUbuntuConfiguration(..)) => {
                    "Removing selected Ubuntu package configuration…"
                }
                Task::Apply(_) => "Preparing the package transaction…",
            },
            false,
        );
        self.render();

        let root = self.root.clone();
        let (sender, receiver) = mpsc::channel();
        let ubuntu_transaction_review_lifetime =
            Arc::downgrade(&self.ubuntu_transaction_review_lifetime);
        thread::spawn(move || {
            if let Some(known) = known_update_apps {
                let code = vscode::desktop_status(root.as_deref());
                let local = local_deb::installed_for_display(root.as_deref());
                let container = root.is_none().then(read_ubuntu_status);
                let report = build_update_report(
                    root.as_deref(),
                    known,
                    &code,
                    &local,
                    container.as_deref(),
                );
                let _ = sender.send(Event::Complete {
                    code,
                    local,
                    guests: GuestStatus {
                        container,
                        ..GuestStatus::default()
                    },
                    result: Ok(Outcome::UpdatesChecked(report)),
                });
                return;
            }
            let refresh_all = matches!(&task, Task::Refresh);
            let read_container_state_on_preview = root.is_none()
                && matches!(
                    &task,
                    Task::Review(_) | Task::ReviewUbuntu(_) | Task::ReviewMozillaApp(_)
                );
            let refresh_ubuntu = task.refreshes_ubuntu();
            let removal_review = match &task {
                Task::Apply(Action::RemoveUnusedUbuntu(release)) => RemovalReview::Unused(*release),
                _ => RemovalReview::Changes,
            };
            let progress = |line: &str| {
                let _ = sender.send(Event::Progress(line.into()));
            };
            let confirm_transaction_changes = |changes| {
                let (decision, response) = mpsc::channel();
                if sender
                    .send(Event::ReviewUbuntuTransaction { changes, decision })
                    .is_err()
                {
                    return false;
                }
                // GTK can finish shutting down before dispatching the queued event.
                while ubuntu_transaction_review_lifetime.strong_count() != 0 {
                    match response.recv_timeout(Duration::from_millis(250)) {
                        Ok(accepted) => return accepted,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                    }
                }
                false
            };
            let confirm_removals = |removals: &[Removal]| {
                removals.is_empty()
                    || confirm_transaction_changes(UbuntuTransactionReview::Removals(
                        removal_review,
                        removals.to_vec(),
                    ))
            };
            if let Task::Documents(scope, action) = &task {
                let result = action.run(*scope, progress);
                let _ = sender.send(Event::DocumentsComplete(CompletedDocuments {
                    scope: *scope,
                    result,
                }));
                return;
            }
            let result = match task {
                Task::CheckAllUpdates => unreachable!(),
                Task::Refresh => Ok(Outcome::Refreshed),
                Task::Documents(..) => unreachable!(),
                Task::AppLinks(task) => {
                    let _ = sender.send(Event::AppLinksComplete(task.run()));
                    return;
                }
                Task::ServicePorts(release, action) => {
                    let _ = sender.send(Event::ServicePortsComplete(action.run(release, progress)));
                    return;
                }
                Task::UserServices(package, operation) => {
                    let result = (|| {
                        let message = match operation {
                            UserServicesOperation::List => None,
                            UserServicesOperation::Change(service, action) => Some(
                                ubuntu::change_user_service(&package, &service, action, progress)?,
                            ),
                        };
                        let services = ubuntu::package_user_services(&package, progress)
                            .with_context(|| {
                                message.as_ref().map_or_else(
                                    || "Could not read this package’s user services.".to_owned(),
                                    |message| format!("{message} Could not refresh the service list."),
                                )
                            })?;
                        Ok((services, message))
                    })();
                    let _ = sender.send(Event::UserServicesComplete(package, result));
                    return;
                }
                Task::ResolveUbuntuMenu(target, input) => {
                    let result = (|| {
                        if let UbuntuMenuInput::Files(files) = &input
                            && let Some(message) = ubuntu::launch_arch_shortcut(&target, files, &progress)?
                        {
                            return Ok(UbuntuMenuOutcome::Launched {
                                graphics_prepared: None,
                                message,
                            });
                        }
                        let launch = UbuntuMenuLaunch::resolve(target, input)?;
                        Ok(UbuntuMenuOutcome::Resolved(Box::new(launch)))
                    })();
                    let _ = sender.send(Event::UbuntuMenuComplete(result));
                    return;
                }
                Task::ResolveUbuntuMenuRemoval(target) => {
                    let result = target.resolve_uninstall().map(|(package, suite_entry)| {
                        UbuntuMenuOutcome::ReviewRemoval(Arc::new(package), suite_entry)
                    });
                    let _ = sender.send(Event::UbuntuMenuComplete(result));
                    return;
                }
                Task::ResolveNativeMenuRemoval(target) => {
                    let result = native_menu::Removal::review(target);
                    let _ = sender.send(Event::NativeMenuRemoval(result));
                    return;
                }
                Task::Review(path) => review_file(root.as_deref(), &path, observed_ubuntu.as_ref(), |identity| {
                    let _ = sender.send(Event::Identified(identity));
                }),
                Task::ReviewUbuntu(paths) => ubuntu::review_files(&paths).map(|review| {
                    let releases = UbuntuInstallReview::application_releases_for(
                        &review, observed_ubuntu.as_ref(),
                    );
                    Outcome::UbuntuReviewed(UbuntuInstallReview::new(review, releases, true))
                }),
                Task::ReviewMozillaApp(app) => ubuntu::review_mozilla_app(app).map(|review| {
                    let releases = UbuntuInstallReview::application_releases_for(
                        &review, observed_ubuntu.as_ref(),
                    );
                    Outcome::UbuntuReviewed(UbuntuInstallReview::new(review, releases, true))
                }),
                Task::ReadUbuntuInstallBundle(mut review) => {
                    review.read_bundled_update();
                    Ok(Outcome::UbuntuReviewed(review))
                }
                Task::CheckUpdate => {
                    vscode::desktop_check_update(root.as_deref()).map(Outcome::UpdateChecked)
                }
                Task::CheckPublisher(name) => local_deb::check_update(root.as_deref(), &name)
                    .map(|check| Outcome::PublisherChecked(name, Box::new(check))),
                Task::CheckUbuntuPublisher(package) => ubuntu::check_publisher(&package)
                    .map(|check| Outcome::UbuntuPublisherChecked(package, check)),
                Task::CheckUbuntuCodeUpdate(request) => {
                    if request.is_active() {
                        ubuntu::check_vscode_menu_update(request.release(), false).map(|(package, check)| {
                            Outcome::UbuntuCodeUpdateChecked {
                                request,
                                package: Arc::new(package),
                                check,
                            }
                        })
                    } else {
                        Ok(Outcome::Applied {
                            message: "Update check canceled.".into(),
                            clear_file: false,
                        })
                    }
                }
                Task::CheckArchDesktopCodeUpdate(release) => {
                    ubuntu::check_vscode_menu_update(release, true).map(|(package, check)| {
                        Outcome::UbuntuPublisherChecked(Arc::new(package), check)
                    })
                }
                Task::CheckUbuntuApt(package) => ubuntu::check_apt_update(&package, progress)
                    .map(|version| Outcome::UbuntuAptChecked(package, version)),
                Task::ReadSavedUbuntuConfiguration(release) => {
                    ubuntu::saved_configurations(release, progress)
                        .map(|removals| Outcome::SavedUbuntuConfiguration(release, removals))
                }
                Task::ReadUbuntuBackup(path) => ubuntu::read_backup(&path)
                    .map(|review| Outcome::UbuntuBackupReviewed(Box::new(review))),
                Task::ReadNativeFeed(name) => {
                    publisher_updates::configured_feed(root.as_deref(), &name).map(|source| {
                        let settings = match source {
                            Some(source) => PublisherFeedSettings::Change(Box::new(source)),
                            None => PublisherFeedSettings::Add {
                                hint: None,
                                bundled: None,
                            },
                        };
                        Outcome::NativeFeed(name, settings)
                    })
                }
                Task::ReadUbuntuFeed(package) => {
                    let settings = if package.publisher.is_some() {
                        ubuntu::publisher_source(&package).and_then(|source| {
                            source
                                .map(|source| PublisherFeedSettings::Change(Box::new(source)))
                                .context("The saved update feed changed. Select the app again to refresh it.")
                        })
                    } else {
                        let hint = ubuntu::publisher_hint(&package).unwrap_or_default();
                        let bundled = hint
                            .as_ref()
                            .and_then(|hint| hint.bundled_source(&package.name).ok().flatten())
                            .map(Box::new);
                        Ok(PublisherFeedSettings::Add {
                            hint: hint.map(Box::new),
                            bundled,
                        })
                    };
                    settings.map(|settings| Outcome::UbuntuFeed { package, settings })
                }
                Task::ConfigureFeed(FeedTarget::Native(name), source) => {
                    local_deb::configure_feed(root.as_deref(), &name, *source)
                        .and_then(|_| local_deb::check_update(root.as_deref(), &name))
                        .map(|check| Outcome::PublisherChecked(name, Box::new(check)))
                }
                Task::ConfigureFeed(FeedTarget::Ubuntu(package), source) => {
                    ubuntu::configure_publisher(&package, *source)
                        .map(|check| Outcome::UbuntuPublisherChecked(package, check))
                }
                Task::Apply(Action::RemoveLocalProvider(path, review)) => {
                    local_deb::remove_existing(root.as_deref(), &path, &review)
                        .and_then(|()| review_file(root.as_deref(), &path, observed_ubuntu.as_ref(), |_| {}))
                }
                Task::Apply(Action::InstallUbuntu(review, release, configuration, options, run_services)) => {
                    let focus = review.identities.first().map(|package| {
                        (release, package.name.clone(), package.architecture.clone())
                    });
                    let prepare = if run_services {
                        ubuntu::enable_services(release, progress).map(drop)
                    } else {
                        Ok(())
                    };
                    let confirm_downgrades = |downgrades: &[Downgrade]| {
                        downgrades.is_empty()
                            || confirm_transaction_changes(UbuntuTransactionReview::Downgrades(
                                release,
                                downgrades.to_vec(),
                            ))
                    };
                    prepare
                        .and_then(|()| ubuntu::install_with_reviewed_changes(
                                &review,
                                release,
                                configuration,
                                options,
                                Some(&confirm_removals),
                                Some(&confirm_downgrades),
                                progress,
                            ))
                        .map(|message| Outcome::UbuntuApplied {
                            message,
                            focus,
                        })
                }
                Task::Apply(Action::LaunchUbuntu(package, mode)) => {
                    ubuntu::launch_in(&package, mode, progress)
                    .map(|message| Outcome::UbuntuApplied {
                        message,
                        focus: None,
                    })
                }
                Task::Apply(Action::ConfigureArchDesktop(package, enable)) => {
                    ubuntu::configure_arch_desktop(&package, enable, progress)
                        .map(|message| Outcome::UbuntuApplied { message, focus: None })
                }
                Task::Apply(Action::LaunchUbuntuWithMicrophone(package)) => {
                    ubuntu::launch_with_microphone(&package, progress).map(|message| {
                        Outcome::UbuntuApplied {
                            message,
                            focus: None,
                        }
                    })
                }
                Task::Apply(Action::LaunchUbuntuWithClipboard(package, microphone)) => {
                    ubuntu::launch_with_clipboard(&package, microphone, progress).map(|message| {
                        Outcome::UbuntuApplied {
                            message,
                            focus: None,
                        }
                    })
                }
                Task::Apply(Action::LaunchUbuntuWithHardwareGraphics(package)) => {
                    ubuntu::launch_with_hardware_graphics(&package, progress).map(|message| {
                        Outcome::UbuntuApplied {
                            message,
                            focus: None,
                        }
                    })
                }
                Task::Apply(Action::LaunchUbuntuTerminal(release)) => {
                    ubuntu::launch_terminal(release, progress).map(|message| Outcome::UbuntuApplied {
                        message,
                        focus: None,
                    })
                }
                Task::Apply(Action::LaunchUbuntuEntry(launch)) => {
                    let uses_arch = launch.target.mode == SessionPreference::Automatic
                        && !launch.terminal
                        && ubuntu::arch_desktop_enabled(&launch.package);
                    let result = launch.launch(progress).map(|message| UbuntuMenuOutcome::Launched {
                        graphics_prepared: (!uses_arch).then_some(launch.target.release),
                        message,
                    });
                    let _ = sender.send(Event::UbuntuMenuComplete(result));
                    return;
                }
                Task::Apply(Action::UpdateUbuntu(release, configuration)) =>
                    ubuntu::update_with_configuration(release, configuration, Some(&confirm_removals), progress)
                        .map(|message| Outcome::UbuntuApplied { message, focus: None }),
                Task::Apply(Action::UpdateUbuntuApt(package, version, configuration)) => {
                    ubuntu::apply_apt_update(
                        &package,
                        &version,
                        configuration,
                        Some(&confirm_removals),
                        progress,
                    )
                    .map(|message| Outcome::UbuntuApplied {
                        message,
                        focus: None,
                    })
                }
                Task::Apply(Action::ReinstallUbuntu(package, configuration)) => {
                    ubuntu::reinstall(&package, configuration, progress).map(|message| {
                        Outcome::UbuntuApplied {
                            message,
                            focus: None,
                        }
                    })
                }
                Task::Apply(Action::ReconfigureUbuntu(package)) => {
                    ubuntu::reconfigure(&package, progress).map(|message| Outcome::UbuntuApplied {
                        message,
                        focus: None,
                    })
                }
                Task::Apply(Action::UpdateUbuntuPublisher(package, update, configuration, use_dependencies)) => {
                    let result = if use_dependencies {
                        ubuntu::apply_publisher_update_with_dependencies(
                            &package, &update, configuration, true, Some(&confirm_removals), progress,
                        )
                    } else {
                        ubuntu::apply_publisher_update_with_confirmation(
                            &package, &update, configuration, Some(&confirm_removals), progress,
                        )
                    };
                    result.map(|message| Outcome::UbuntuApplied {
                        message,
                        focus: Some((package.release, package.name.clone(), update.architecture.clone())),
                    })
                }
                Task::Apply(Action::ResumeUbuntu(release, configuration, archives)) => {
                    let result = if archives.is_empty() {
                        ubuntu::resume_configuration_with_mode(release, configuration, progress)
                    } else {
                        ubuntu::resume_configuration_with_archives(release, configuration, &archives, progress)
                    };
                    result.map(|message| Outcome::UbuntuApplied { message, focus: None })
                }
                Task::Apply(Action::RepairUbuntuRestart(plan)) => {
                    ubuntu::recover_restart(&plan, progress).map(|message| Outcome::UbuntuApplied {
                        message,
                        focus: None,
                    })
                }
                Task::Apply(Action::ExportUbuntuBackup(release, path)) => {
                    ubuntu::export_backup(release, &path, progress).map(|message| Outcome::Applied {
                        message,
                        clear_file: false,
                    })
                }
                Task::Apply(Action::RestoreUbuntuBackup(review)) => {
                    ubuntu::restore_backup(&review, progress)
                        .map(|message| Outcome::UbuntuBackupRestored(review.release, message))
                }
                Task::Apply(Action::RememberUbuntuWallet(release, credential)) => {
                    ubuntu::remember_wallet(release, credential).map(|message| Outcome::Applied {
                        message,
                        clear_file: false,
                    })
                }
                Task::Apply(Action::ForgetUbuntuWallet(release)) => {
                    ubuntu::forget_wallet(release).map(|message| Outcome::Applied {
                        message,
                        clear_file: false,
                    })
                }
                Task::Apply(Action::UbuntuServices(release, operation)) => match operation {
                    UbuntuServiceAction::Enable => ubuntu::enable_services(release, progress),
                    UbuntuServiceAction::Start => ubuntu::start_services(release, progress),
                    UbuntuServiceAction::Stop => ubuntu::stop_services(release, progress),
                }
                .map(|message| Outcome::UbuntuApplied {
                    message,
                    focus: None,
                }),
                Task::Apply(Action::RemoveUnusedUbuntu(release)) => {
                    ubuntu::remove_unused_with_confirmation(release, &confirm_removals, progress)
                        .map(|message| Outcome::UbuntuApplied {
                            message,
                            focus: None,
                        })
                }
                Task::Apply(Action::RemoveSavedUbuntuConfiguration(release, approved)) => {
                    ubuntu::remove_saved_configurations(release, &approved, progress)
                        .context("Open Remove saved package configuration again to review the current list.")
                        .map(|message| Outcome::UbuntuApplied {
                            message,
                            focus: None,
                        })
                }
                Task::Apply(Action::RemoveUbuntu(package)) =>
                    ubuntu::remove_with_confirmation(&package, Some(&confirm_removals), progress)
                        .map(|message| Outcome::UbuntuApplied { message, focus: None }),
                Task::Apply(Action::InstallLocal(path, review, feed)) => {
                    match local_deb::install_discovered(
                        root.as_deref(), &path, &review, feed.as_deref(), progress,
                    ) {
                        Ok(message) => Ok(Outcome::Applied { message, clear_file: true }),
                        Err(error) => {
                            if let Some(reason) = error.downcast_ref::<UbuntuPayloadFallback>()
                                && root.is_none() && !review.has_arch_installation()
                            {
                                UbuntuPayloadReview::for_file(path, review, observed_ubuntu.as_ref(), reason.to_string())
                                    .map(|review| Outcome::UbuntuPayloadReviewed(Box::new(review)))
                            } else {
                                Err(error)
                            }
                        }
                    }
                }
                Task::Apply(action) => {
                    let clear_file =
                        !matches!(&action, Action::Code(DesktopAction::RemoveExisting(_)));
                    let result = match action {
                        Action::Code(action) => {
                            vscode::desktop_apply(root.as_deref(), action, progress)
                        }
                        Action::UpdateLocal(update) => {
                            local_deb::apply_update(root.as_deref(), &update, progress)
                        }
                        Action::RemoveLocal(name) => local_deb::remove(root.as_deref(), &name),
                        Action::RemoveNativeFromMenu(review) => match &review.target.owner {
                            native_menu::Owner::Local(_) => local_deb::remove_from_menu(&review),
                            native_menu::Owner::Code => vscode::desktop_remove_from_menu(&review, progress),
                        },
                        Action::InstallLocal(..)
                        | Action::RemoveLocalProvider(..)
                        | Action::InstallUbuntu(..)
                        | Action::LaunchUbuntu(..)
                        | Action::ConfigureArchDesktop(..)
                        | Action::LaunchUbuntuWithMicrophone(_)
                        | Action::LaunchUbuntuWithClipboard(..)
                        | Action::LaunchUbuntuWithHardwareGraphics(_)
                        | Action::RememberUbuntuWallet(..)
                        | Action::ForgetUbuntuWallet(_)
                        | Action::LaunchUbuntuTerminal(_)
                        | Action::LaunchUbuntuEntry(_)
                        | Action::UpdateUbuntu(..)
                        | Action::UpdateUbuntuApt(..)
                        | Action::ReinstallUbuntu(..)
                        | Action::ReconfigureUbuntu(_)
                        | Action::UpdateUbuntuPublisher(..)
                        | Action::ResumeUbuntu(..)
                        | Action::RepairUbuntuRestart(_)
                        | Action::ExportUbuntuBackup(..)
                        | Action::RestoreUbuntuBackup(_)
                        | Action::UbuntuServices(..)
                        | Action::RemoveUnusedUbuntu(_)
                        | Action::RemoveSavedUbuntuConfiguration(..)
                        | Action::RemoveUbuntu(..) => unreachable!(),
                    };
                    result.map(|message| Outcome::Applied {
                        message,
                        clear_file,
                    })
                }
            };
            let code = vscode::desktop_status(root.as_deref());
            let local = local_deb::installed_for_display(root.as_deref());
            let refresh_ubuntu = root.is_none()
                && (refresh_all
                    || refresh_ubuntu
                    || matches!(&result, Ok(Outcome::UbuntuPublisherChecked(package, check))
                        if !package.publisher_verified || matches!(check, ubuntu::PublisherCheck::Unlinked)));
            let guests = GuestStatus {
                container: refresh_ubuntu.then(read_ubuntu_status),
                environment_releases_on_preview: read_container_state_on_preview
                    .then(ubuntu::environment_releases)
                    .and_then(Result::ok),
                container_recovery_on_preview: read_container_state_on_preview
                    .then(ubuntu::recovery_releases)
                    .and_then(Result::ok),
            };
            let _ = sender.send(Event::Complete {
                code,
                local,
                guests,
                result,
            });
        });

        // Shortcuts can start the installer with no visible window. Keep it
        // alive through the launch or until it can present an error.
        let launch_hold = if menu_task && !self.window.is_visible() {
            self.window.application().map(|app| app.hold())
        } else {
            None
        };
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(65), move || {
            let _hold = &launch_hold;
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            loop {
                match receiver.try_recv() {
                    Ok(Event::Identified(identity)) => {
                        view.state.borrow_mut().selection =
                            package_selection(view.root.as_deref(), identity);
                        view.render();
                    }
                    Ok(Event::Progress(line)) => {
                        view.show_task_message(
                            document_scope.is_some(),
                            service_ports_task,
                            user_services_task,
                            &line,
                            false,
                        );
                    }
                    Ok(Event::ReviewUbuntuTransaction { changes, decision }) => {
                        view.confirm_ubuntu_transaction(changes, decision);
                    }
                    Ok(Event::DocumentsComplete(completed)) => {
                        view.finish_documents(completed);
                        return glib::ControlFlow::Break;
                    }
                    Ok(Event::AppLinksComplete(completed)) => {
                        view.finish_app_links(completed);
                        return glib::ControlFlow::Break;
                    }
                    Ok(Event::ServicePortsComplete(completed)) => {
                        view.finish_service_ports(completed);
                        return glib::ControlFlow::Break;
                    }
                    Ok(Event::UserServicesComplete(package, result)) => {
                        view.finish_user_services(Some(&package), result);
                        return glib::ControlFlow::Break;
                    }
                    Ok(Event::UbuntuMenuComplete(result)) => {
                        view.finish_ubuntu_menu(result);
                        return glib::ControlFlow::Break;
                    }
                    Ok(Event::NativeMenuRemoval(result)) => {
                        view.finish_native_menu_removal(result);
                        return glib::ControlFlow::Break;
                    }
                    Ok(Event::Complete {
                        code,
                        local,
                        guests,
                        result,
                    }) => {
                        view.finish(code, local, guests, result);
                        return glib::ControlFlow::Break;
                    }
                    Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(TryRecvError::Disconnected) => {
                        let error = anyhow::anyhow!(
                            "The installer stopped before completing the operation."
                        );
                        if menu_task {
                            view.finish_ubuntu_menu(Err(error));
                        } else if native_menu_task {
                            view.finish_native_menu_removal(Err(error));
                        } else if app_links_task {
                            view.finish_app_links(CompletedAppLinks {
                                enabled: Vec::new(),
                                change: Err(error),
                            });
                        } else if service_ports_task {
                            view.state.borrow_mut().busy = false;
                            view.show_task_message(false, true, false, &error.to_string(), true);
                            view.render();
                        } else if user_services_task {
                            view.finish_user_services(None, Err(error));
                        } else if let Some(scope) = document_scope {
                            view.finish_documents(CompletedDocuments {
                                scope,
                                result: Err(error),
                            });
                        } else {
                            view.finish(
                                Err(anyhow::anyhow!("Package status is unavailable.")),
                                Err(anyhow::anyhow!("Installed packages are unavailable.")),
                                GuestStatus::default(),
                                Err(error),
                            );
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            }
        });
    }

    fn show_task_message(
        &self,
        in_documents: bool,
        in_service_ports: bool,
        in_user_services: bool,
        message: &str,
        error: bool,
    ) {
        if in_user_services {
            if let Some(dialog) = self.user_services_dialog.borrow().as_ref() {
                dialog.show_message(message, error);
            }
        } else if in_service_ports {
            if let Some(dialog) = self.service_ports_dialog.borrow().as_ref() {
                dialog.show_message(message, error);
            }
        } else if in_documents {
            if let Some(dialog) = self.documents_dialog.borrow().as_ref() {
                dialog.show_message(message, error);
            }
        } else {
            self.show_message(message, error);
        }
    }

    fn finish_documents(self: &Rc<Self>, completed: CompletedDocuments) {
        let CompletedDocuments { scope, result } = completed;
        let mut state = self.state.borrow_mut();
        state.busy = false;
        if matches!(&result, Ok(DocumentResult::Opened(_))) {
            state.mark_graphics_ready(scope);
        }
        let restart = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<ubuntu::RestartRecovery>());
        if let Some(plan) = restart {
            state.record_restart_failure(plan);
        }
        let restart_needed = restart.is_some();
        drop(state);

        if let Some(dialog) = self.documents_dialog.borrow().clone() {
            match result {
                Ok(DocumentResult::Listed(files)) => {
                    let message = if files.is_empty() {
                        "No files or folders in ~/Host files."
                    } else {
                        ""
                    };
                    let selected = dialog.selected();
                    dialog.set_files(files, selected.as_ref().map(|file| file.name.as_str()));
                    dialog.show_message(message, false);
                }
                Ok(DocumentResult::Imported(file)) => {
                    let name = file.name.clone();
                    let mut files = dialog.files.borrow().clone();
                    files.retain(|existing| existing.name != name);
                    files.push(file);
                    dialog.set_files(files, Some(&name));
                    dialog.show_message(&format!("Imported {name} into ~/Host files."), false);
                }
                Ok(DocumentResult::Exported(path)) => {
                    dialog.show_message(&format!("Saved a copy to {}.", path.display()), false);
                }
                Ok(DocumentResult::PrintReady(name, snapshot)) => {
                    self.show_document_print_dialog(&dialog, name, snapshot);
                }
                Ok(DocumentResult::Opened(message)) => {
                    dialog.show_message(&message, false);
                }
                Err(_) if restart_needed => {
                    dialog.show_message("Close Files and choose Repair Ubuntu.", true);
                }
                Err(error) => dialog.show_message(&format!("{error:#}"), true),
            }
        }
        self.render();
    }

    fn finish(
        self: &Rc<Self>,
        code: Result<DesktopStatus>,
        local: Result<InstalledApps>,
        guests: GuestStatus,
        outcome: Result<Outcome>,
    ) {
        let mut state = self.state.borrow_mut();
        state.busy = false;
        let code_error = match code {
            Ok(status) => {
                state.status = Some(status);
                None
            }
            Err(error) => {
                state.status = None;
                Some(error)
            }
        };
        let local_error = match local {
            Ok(installed) => {
                state.local_installed = installed.packages;
                state.local_publishers = installed.publishers;
                None
            }
            Err(error) => {
                state.local_installed.clear();
                state.local_publishers.clear();
                Some(error)
            }
        };
        let mut menu_warning = None;
        if let Some(releases) = guests.environment_releases_on_preview {
            state.ubuntu_environments = releases;
        }
        if let Some(releases) = guests.container_recovery_on_preview {
            state.ubuntu_recovery = releases;
        }
        let ubuntu_error = guests.container.and_then(|status| {
            menu_warning = status.menu_warning;
            state.ubuntu_reinstallable = status.reinstallable;
            state.ubuntu_service_environments = status.services.ok();
            let environments = status.environments.map(|releases| {
                state.ubuntu_environments = releases;
                if let Selection::UbuntuEnvironment(release) = &state.selection
                    && !state.ubuntu_environments.contains(release)
                {
                    state.selection = Selection::Overview;
                }
            });
            let installed = status.installed.map(|packages| {
                state.set_ubuntu_packages(packages);
            });
            state.ubuntu_inventory_observed = installed.is_ok();
            let recovery = status.recovery.map(|releases| {
                state.ubuntu_recovery = releases;
            });
            let restart_recoveries = status.restart_recoveries.map(|plans| {
                state.ubuntu_restart_recoveries = plans;
                if let Selection::Ubuntu(package) = &state.selection
                    && state.restart_recovery(package.release).is_some()
                {
                    state.selection = Selection::UbuntuEnvironment(package.release);
                }
            });
            installed
                .err()
                .or_else(|| environments.err())
                .or_else(|| recovery.err())
                .or_else(|| restart_recoveries.err())
        });
        let managing_ubuntu = matches!(
            &outcome,
            Ok(Outcome::UbuntuReviewed(_)
                | Outcome::UbuntuPayloadReviewed(_)
                | Outcome::UbuntuApplied { .. }
                | Outcome::UbuntuBackupReviewed(_)
                | Outcome::UbuntuBackupRestored(..)
                | Outcome::UbuntuFeed { .. }
                | Outcome::UbuntuPublisherChecked(..)
                | Outcome::UbuntuCodeUpdateChecked { .. }
                | Outcome::UbuntuAptChecked(..))
        ) || state.selection.ubuntu_release().is_some();
        let mut available_update = None;
        let mut update_report = None;
        let mut apt_update = None;
        let mut publisher_prompt = None;
        let mut ubuntu_review = None;
        let mut ubuntu_backup = None;
        let mut saved_configuration = None;
        let mut review_feed = None;
        let cancellation = outcome.as_ref().err().and_then(|error| {
            if error.is::<RemovalCancelled>() {
                Some(RemovalCancelled.to_string())
            } else if error.is::<DowngradeCancelled>() {
                Some(DowngradeCancelled.to_string())
            } else {
                None
            }
        });
        let transaction_cancelled = cancellation.is_some();
        let (message, error) = match outcome {
            Ok(Outcome::Applied {
                message,
                clear_file,
            }) => {
                if clear_file {
                    state.reviewed_code = None;
                    state.reviewed_local = None;
                    state.file = None;
                    state.file_feed = FileFeed::Idle;
                }
                (message, false)
            }
            Ok(Outcome::UbuntuReviewed(review)) => {
                if matches!(state.selection, Selection::Loading) {
                    state.selection = Selection::Overview;
                }
                if !matches!(
                    state.queued,
                    Some(Request::OpenFile(_) | Request::OpenUbuntu(_))
                ) {
                    ubuntu_review = Some(review);
                }
                ("Review the installation options.".into(), false)
            }
            Ok(Outcome::UbuntuBackupReviewed(review)) => {
                ubuntu_backup = Some(review);
                (
                    "Review the Ubuntu backup before restoring it.".into(),
                    false,
                )
            }
            Ok(Outcome::UbuntuBackupRestored(release, message)) => {
                if state.ubuntu_environments.contains(&release) {
                    state.selection = Selection::UbuntuEnvironment(release);
                    state.reviewed_code = None;
                    state.reviewed_local = None;
                    state.file = None;
                    state.file_feed = FileFeed::Idle;
                }
                (message, false)
            }
            Ok(Outcome::UbuntuPayloadReviewed(review)) => {
                let UbuntuPayloadReview {
                    path,
                    native,
                    ubuntu,
                    reason,
                } = *review;
                if state.file.as_deref() == Some(path.as_path())
                    && matches!(&state.selection, Selection::Local(identity) if managed_local(&state, identity).is_none())
                    && let Some(current) = state.reviewed_local.as_mut()
                    && Arc::ptr_eq(&current.native, &native)
                {
                    current.ubuntu = Some(ubuntu);
                    (format!("This package needs Ubuntu. {reason}"), false)
                } else {
                    (
                        "The package review changed. Open the .deb again before installing.".into(),
                        true,
                    )
                }
            }
            Ok(Outcome::UbuntuApplied { message, focus }) => {
                let fallback = state
                    .selection
                    .ubuntu_release()
                    .filter(|release| state.ubuntu_environments.contains(release))
                    .map(Selection::UbuntuEnvironment)
                    .unwrap_or_default();
                let focus = focus.or_else(|| match &state.selection {
                    Selection::Ubuntu(package) => Some((
                        package.release,
                        package.name.clone(),
                        package.architecture.clone(),
                    )),
                    _ => None,
                });
                state.selection = focus
                    .and_then(|(release, name, arch)| {
                        state
                            .ubuntu_installed
                            .iter()
                            .find(|package| {
                                package.release == release
                                    && package.name == name
                                    && package.architecture == arch
                            })
                            .cloned()
                            .map(Selection::Ubuntu)
                    })
                    .unwrap_or(fallback);
                state.file = None;
                state.reviewed_code = None;
                state.reviewed_local = None;
                state.file_feed = FileFeed::Idle;
                (message, false)
            }
            Ok(Outcome::Reviewed(review)) => {
                let FileReview { identity, result } = *review;
                state.selection = package_selection(self.root.as_deref(), identity);
                match result {
                    Ok(Reviewed::Code(review)) => {
                        state.reviewed_code = Some(review);
                        (
                            "The file matches Microsoft’s signed package index.".into(),
                            false,
                        )
                    }
                    Ok(Reviewed::Local(review)) => {
                        let managed = managed_local(&state, &review.native.identity);
                        let native = managed.is_some_and(|app| app.name == "chatgpt-bin");
                        let ubuntu_available = review.ubuntu.is_some() && managed.is_none();
                        let (message, blocked) = if let Some(app) =
                            review.mozilla_replacement(self.root.as_deref())
                        {
                            (
                                format!(
                                    "This Ubuntu package starts a Snap installation. Get Mozilla’s signed {} package for the compatibility environment.",
                                    app.title()
                                ),
                                false,
                            )
                        } else if let Some(app) = review.native.mozilla_snap_transition {
                            if review.native.has_arch_installation() {
                                (
                                    format!("{} is already installed through Arch.", app.title()),
                                    false,
                                )
                            } else {
                                (
                                    format!(
                                        "This package starts a Snap installation. To use Mozilla’s signed package, open an Ubuntu {} .deb for your system’s architecture.",
                                        app.title()
                                    ),
                                    true,
                                )
                            }
                        } else if native {
                            (
                                "Update checks OpenAI’s signed Arch repository for the installed ChatGPT app.".into(),
                                false,
                            )
                        } else if local_deb::removable_provider(&review.native).is_some() {
                            (
                                "Remove the existing package before installing this .deb.".into(),
                                false,
                            )
                        } else if let Some(reason) = review.ubuntu_blocked {
                            (reason.to_owned(), true)
                        } else if ubuntu_available {
                            (
                                "Ready to install. Package setup runs in the compatibility environment.".into(),
                                false,
                            )
                        } else {
                            review.native.blocked.as_ref().map_or_else(
                                || ("Ready to install.".into(), false),
                                |reason| (reason.to_owned(), true),
                            )
                        };
                        if let Some(path) = state.file.clone()
                            && review.native.mozilla_snap_transition.is_none()
                        {
                            state.file_feed = FileFeed::Checking;
                            let ubuntu = review.ubuntu.as_ref().map(|review| review.review.clone());
                            review_feed = Some((path, review.native.clone(), ubuntu));
                        }
                        state.reviewed_local = Some(review);
                        (message, blocked)
                    }
                    Err(error) => (format!("{error:#}"), true),
                }
            }
            Ok(Outcome::UpdateChecked(Some(version))) => {
                let message = format!("Visual Studio Code {version} is available.");
                available_update = Some(version);
                (message, false)
            }
            Ok(Outcome::UpdateChecked(None)) => ("Visual Studio Code is up to date.".into(), false),
            Ok(Outcome::UpdatesChecked(report)) => {
                update_report = Some(report);
                ("Finished checking for app updates.".into(), false)
            }
            Ok(Outcome::PublisherChecked(name, check)) => {
                if let Some(identity) = state
                    .local_installed
                    .iter()
                    .find(|identity| identity.name == name)
                {
                    let title = identity.title.clone();
                    match *check {
                        UpdateCheck::NeedsSource => {
                            publisher_prompt = Some(PublisherPrompt::Configure {
                                target: FeedTarget::Native(name),
                                title,
                                settings: PublisherFeedSettings::Add {
                                    hint: None,
                                    bundled: None,
                                },
                            });
                            (
                                "Add the publisher’s feed to check for updates.".into(),
                                false,
                            )
                        }
                        UpdateCheck::Current => (format!("{title} is up to date."), false),
                        UpdateCheck::Available(update) => {
                            let message = format!("{title} {} is available.", update.version);
                            publisher_prompt = Some(PublisherPrompt::Confirm {
                                title,
                                update: Box::new(update),
                            });
                            (message, false)
                        }
                    }
                } else {
                    ("The application is no longer installed.".into(), true)
                }
            }
            Ok(Outcome::NativeFeed(name, settings)) => {
                if let Some(identity) = state.local_installed.iter().find(|app| app.name == name) {
                    publisher_prompt = Some(PublisherPrompt::Configure {
                        target: FeedTarget::Native(name),
                        title: identity.title.clone(),
                        settings,
                    });
                    ("Review the publisher’s repository details.".into(), false)
                } else {
                    ("The application is no longer installed.".into(), true)
                }
            }
            Ok(Outcome::UbuntuFeed { package, settings }) => {
                let title = format!("{} in {}", package.name, package.release);
                publisher_prompt = Some(PublisherPrompt::Configure {
                    target: FeedTarget::Ubuntu(package),
                    title,
                    settings,
                });
                ("Review the publisher’s repository details.".into(), false)
            }
            Ok(Outcome::UbuntuCodeUpdateChecked { ref request, .. }) if !request.is_active() => {
                ("Update check canceled.".into(), false)
            }
            Ok(
                Outcome::UbuntuPublisherChecked(package, check)
                | Outcome::UbuntuCodeUpdateChecked { package, check, .. },
            ) => match check {
                ubuntu::PublisherCheck::Unlinked => (
                    "Add a signed publisher feed to check this app for updates.".into(),
                    false,
                ),
                ubuntu::PublisherCheck::Current => (
                    format!("The signed feed has no newer version of {}.", package.name),
                    false,
                ),
                ubuntu::PublisherCheck::Available(update) => {
                    let message = format!("{} {} is available.", package.name, update.version);
                    publisher_prompt = Some(PublisherPrompt::Ubuntu(package, Arc::from(update)));
                    (message, false)
                }
            },
            Ok(Outcome::UbuntuAptChecked(package, Some(version))) => {
                let message = format!(
                    "{} {version} is available from Ubuntu’s signed APT sources.",
                    package.name
                );
                apt_update = Some(UbuntuConfirmation::AptUpdate(package, version));
                (message, false)
            }
            Ok(Outcome::UbuntuAptChecked(package, None)) => (
                format!(
                    "No newer eligible APT version is available for {}.",
                    package.name
                ),
                false,
            ),
            Ok(Outcome::SavedUbuntuConfiguration(release, removals)) => {
                if removals.is_empty() {
                    (
                        format!("No saved package configuration remains in {release}."),
                        false,
                    )
                } else {
                    saved_configuration = Some((release, removals));
                    (
                        "Review the saved Ubuntu package configuration.".into(),
                        false,
                    )
                }
            }
            Ok(Outcome::Refreshed) if !state.ubuntu_restart_recoveries.is_empty() => (
                "Select the affected Ubuntu environment and choose Repair Ubuntu.".into(),
                false,
            ),
            Ok(Outcome::Refreshed) => (
                "Open a .deb file to review it before installation.".into(),
                false,
            ),
            Err(error) => {
                if let Some(message) = cancellation {
                    (message, false)
                } else {
                    if matches!(state.selection, Selection::Loading) {
                        state.selection = Selection::Overview;
                    }
                    if let Some(plan) = error.downcast_ref::<ubuntu::RestartRecovery>() {
                        state.record_restart_failure(plan);
                        (
                            format!(
                                "{} could not restart. Select it and choose Repair Ubuntu.",
                                plan.release
                            ),
                            true,
                        )
                    } else {
                        (format!("{error:#}"), true)
                    }
                }
            }
        };
        let code_selected = matches!(state.selection, Selection::Code);
        let status_error = if managing_ubuntu {
            ubuntu_error
        } else if code_selected {
            code_error
        } else {
            local_error
        };
        let (mut message, error) = if !error && !transaction_cancelled && update_report.is_none() {
            if let Some(status_error) = status_error {
                (format!("{message}\n\n{status_error:#}"), true)
            } else if !managing_ubuntu
                && code_selected
                && state.status.as_ref().is_some_and(|status| {
                    status.version.is_none() && status.existing_provider.is_some()
                })
            {
                (
                    "Pacman already has another package for the code command. Remove that package before installing this one.".into(),
                    true,
                )
            } else if available_update.is_some()
                && state
                    .status
                    .as_ref()
                    .is_none_or(|status| status.version.is_none())
            {
                (
                    "Visual Studio Code is no longer installed through Arch DEB.".into(),
                    true,
                )
            } else {
                (message, false)
            }
        } else {
            (message, error)
        };
        if !error
            && !transaction_cancelled
            && let Some(warning) = menu_warning
        {
            message.push_str("\n\n");
            message.push_str(&warning);
        }
        if error || (available_update.is_none() && publisher_prompt.is_none()) {
            state.update_review_active = false;
        }
        if self.close_after_ubuntu_transaction_review.replace(false) {
            state.queued = None;
            state.queued_ubuntu_launches.clear();
            drop(state);
            self.window.close();
            return;
        }
        drop(state);
        self.show_message(&message, error);
        self.render();
        if let Some(report) = update_report {
            self.show_update_report(report);
            self.handle_queued_request();
        } else if !error && let Some(backup) = ubuntu_backup {
            self.confirm_ubuntu_backup(backup);
        } else if !error && let Some(review) = ubuntu_review {
            self.confirm_ubuntu_operation(UbuntuConfirmation::Install(review));
        } else if !error && let Some((release, removals)) = saved_configuration {
            self.review_saved_configuration(release, removals);
        } else if !error && let Some(update) = apt_update {
            self.confirm_ubuntu_operation(update);
        } else if !error && let Some(version) = available_update {
            self.confirm_update(version);
        } else if !error && let Some(prompt) = publisher_prompt {
            match prompt {
                PublisherPrompt::Configure {
                    target,
                    title,
                    settings,
                } => self.configure_publisher(target, &title, settings),
                PublisherPrompt::Confirm { title, update } => {
                    self.confirm_publisher_update(&title, Arc::from(update));
                }
                PublisherPrompt::Ubuntu(package, update) => {
                    self.confirm_ubuntu_operation(UbuntuConfirmation::Publisher(package, update));
                }
            }
        } else {
            self.handle_queued_request();
        }
        if let Some((path, review, ubuntu)) = review_feed
            && self
                .state
                .borrow()
                .reviewed_local
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.native, &review))
        {
            self.discover_feed(path, review, ubuntu);
        }
    }
}

fn read_ubuntu_status() -> Box<UbuntuStatus> {
    let installed = ubuntu::installed();
    let menu_warning = sync_ubuntu_menu(&installed);
    let reinstallable = installed
        .iter()
        .flatten()
        .filter(|package| ubuntu::reinstall_available(package).unwrap_or(false))
        .map(|package| ReinstallableUbuntuPackage {
            release: package.release,
            name: package.name.clone(),
            version: package.version.clone(),
            architecture: package.architecture.clone(),
        })
        .collect();
    Box::new(UbuntuStatus {
        installed,
        reinstallable,
        environments: ubuntu::environment_releases(),
        services: ubuntu::service_environments(),
        recovery: ubuntu::recovery_releases(),
        restart_recoveries: ubuntu::restart_recoveries(),
        menu_warning,
    })
}

fn build_update_report(
    root: Option<&Path>,
    known: KnownUpdateApps,
    code: &Result<DesktopStatus>,
    local: &Result<InstalledApps>,
    ubuntu: Option<&UbuntuStatus>,
) -> UpdateReport {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut unavailable = |summary: &str, error: &anyhow::Error, targets: Vec<UpdateTarget>| {
        warnings.push(format!("{summary} {error:#}"));
        entries.extend(targets.into_iter().map(|target| UpdateEntry {
            target,
            status: ResultStatus::Unavailable("Could not confirm the installed version.".into()),
        }));
    };

    let code = match code {
        Ok(status) => status.version.clone(),
        Err(error) => {
            unavailable(
                "Could not check the installed version of Visual Studio Code.",
                error,
                known.code.into_iter().map(UpdateTarget::Code).collect(),
            );
            None
        }
    };
    let local = match local {
        Ok(installed) => installed.packages.clone(),
        Err(error) => {
            unavailable(
                "Could not read the managed Arch apps.",
                error,
                known.native.into_iter().map(UpdateTarget::Native).collect(),
            );
            Vec::new()
        }
    };
    let mut blocked = Vec::new();
    let mut guests = Vec::new();
    if let Some(ubuntu) = ubuntu {
        let recovery = ubuntu.recovery.as_ref();
        let restart_recoveries = ubuntu.restart_recoveries.as_ref();
        if recovery.is_err() || restart_recoveries.is_err() {
            blocked.extend(known.blocked);
        }
        blocked.extend(
            recovery
                .iter()
                .flat_map(|releases| releases.iter().copied()),
        );
        blocked.extend(
            restart_recoveries
                .iter()
                .flat_map(|plans| plans.iter().map(|plan| plan.release)),
        );
        let (blocked_apps, prior_apps): (Vec<_>, Vec<_>) = known
            .ubuntu
            .into_iter()
            .partition(|package| blocked.contains(&package.release));
        match &ubuntu.installed {
            Ok(packages) => guests.extend(packages.iter().cloned().map(Arc::new)),
            Err(error) => unavailable(
                "Could not read the managed Ubuntu apps.",
                error,
                prior_apps.into_iter().map(UpdateTarget::Ubuntu).collect(),
            ),
        }
        for package in blocked_apps {
            if !guests.iter().any(|entry| {
                entry.release == package.release && entry.tracking_key() == package.tracking_key()
            }) {
                guests.push(package);
            }
        }
        if let Some(error) = ubuntu
            .environments
            .as_ref()
            .err()
            .or_else(|| recovery.err())
            .or_else(|| restart_recoveries.err())
        {
            warnings.push(format!(
                "Could not check all Ubuntu environment states. {error:#}"
            ));
        }
        for release in Release::ALL {
            if blocked.contains(&release) {
                warnings.push(format!(
                    "Finish recovery in {release} before updating its apps."
                ));
            }
        }
    }
    entries.extend(update_overview::check_all(
        root, code, local, guests, blocked,
    ));
    entries
        .sort_by_cached_key(|entry| (entry.target.title().to_lowercase(), entry.target.location()));
    UpdateReport { entries, warnings }
}

fn sync_ubuntu_menu(installed: &Result<Vec<ubuntu::Package>>) -> Option<Box<str>> {
    let packages = installed.as_ref().ok()?;
    let error = ubuntu_menu::sync(packages).err()?;
    Some(format!("Could not refresh the applications menu for Ubuntu. {error:#}").into_boxed_str())
}

fn deb_file_dialog(title: &str, accept: &str) -> gtk::FileDialog {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Debian packages"));
    filter.add_pattern("*.deb");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);

    gtk::FileDialog::builder()
        .title(title)
        .accept_label(accept)
        .default_filter(&filter)
        .filters(&filters)
        .modal(true)
        .build()
}

fn resume_archive_picker(
    parent: &gtk::Window,
    release_picker: &gtk::DropDown,
) -> (gtk::Box, Rc<RefCell<Vec<PathBuf>>>) {
    const CHOOSE: &str = "_Choose original .deb files…";
    const REPLACE: &str = "_Replace selected .deb files…";

    let archives = Rc::new(RefCell::new(Vec::new()));
    let section = gtk::Box::new(gtk::Orientation::Vertical, 8);
    section.append(&label(
        "If a saved archive is missing, Arch DEB can look for the exact .deb in an approved signed publisher feed. You can also choose the original .deb files. The installer checks any saved checksums.",
    ));
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let choose = gtk::Button::with_mnemonic(CHOOSE);
    let clear = gtk::Button::with_mnemonic("C_lear files");
    actions.append(&choose);
    actions.append(&clear);
    section.append(&actions);

    let names = label("");
    names.set_selectable(true);
    let list = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .max_content_height(112)
        .propagate_natural_height(true)
        .child(&names)
        .build();
    section.append(&list);
    let error = label("");
    error.add_css_class("installer-error");
    section.append(&error);

    let set_archives = {
        let archives = archives.clone();
        let choose = choose.downgrade();
        let clear = clear.downgrade();
        let error = error.clone();
        move |paths: Vec<PathBuf>| {
            let titles = paths
                .iter()
                .map(|path| {
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                })
                .collect::<Vec<_>>()
                .join("\n");
            let selected = !paths.is_empty();
            names.set_text(&titles);
            list.set_visible(selected);
            if let Some(choose) = choose.upgrade() {
                choose.set_label(if selected { REPLACE } else { CHOOSE });
            }
            if let Some(clear) = clear.upgrade() {
                clear.set_visible(selected);
            }
            error.set_visible(false);
            archives.replace(paths);
        }
    };
    set_archives(Vec::new());
    let reset = set_archives.clone();
    release_picker.connect_selected_notify(move |_| reset(Vec::new()));

    let clear_archives = set_archives.clone();
    clear.connect_clicked(move |_| clear_archives(Vec::new()));
    let parent = parent.downgrade();
    let release_picker = release_picker.downgrade();
    choose.connect_clicked(move |_| {
        let (Some(parent_window), Some(picker)) = (parent.upgrade(), release_picker.upgrade())
        else {
            return;
        };
        let selected_release = picker.selected();
        let parent = parent.clone();
        let release_picker = release_picker.clone();
        let set_archives = set_archives.clone();
        let error = error.clone();
        let dialog = deb_file_dialog("Choose original Debian packages", "Use selected files");
        dialog.open_multiple(
            Some(&parent_window),
            gio::Cancellable::NONE,
            move |result| {
                if !parent.upgrade().is_some_and(|window| window.is_visible())
                    || !release_picker
                        .upgrade()
                        .is_some_and(|picker| picker.selected() == selected_release)
                {
                    return;
                }
                let message = match result {
                    Ok(files) => {
                        let paths = (0..files.n_items())
                            .map(|index| {
                                let file = files.item(index)?.downcast::<gio::File>().ok()?;
                                file.path()
                                    .filter(|path| file.is_native() && path.is_absolute())
                            })
                            .collect::<Option<Vec<_>>>();
                        if let Some(paths) = paths.filter(|paths| !paths.is_empty()) {
                            set_archives(paths);
                            return;
                        }
                        "Choose local .deb files.".to_owned()
                    }
                    Err(failure)
                        if failure.matches(gtk::DialogError::Cancelled)
                            || failure.matches(gtk::DialogError::Dismissed) =>
                    {
                        return;
                    }
                    Err(failure) => format!("Could not open the file picker. {failure}"),
                };
                error.set_text(&message);
                error.set_visible(true);
            },
        );
    });
    (section, archives)
}

fn file_request(mut files: Vec<PathBuf>) -> Option<Request> {
    match files.len() {
        0 => None,
        1 => files.pop().map(Request::OpenFile),
        _ => Some(Request::OpenUbuntu(files)),
    }
}

fn review_file(
    root: Option<&Path>,
    path: &Path,
    observed_ubuntu: Option<&ObservedUbuntuInventory>,
    identified: impl FnOnce(Identity),
) -> Result<Outcome> {
    let mut identity = local_deb::identify(path)?;
    identified(identity.clone());
    let review = if identity.uses_vscode_profile(root) {
        let source = local_deb::SourceStamp::read(&local_deb::open_deb(path)?)?;
        vscode::desktop_review(root, path).and_then(|native| {
            let ubuntu = if root.is_none() && native.rollback_from().is_none() {
                UbuntuInstallReview::for_file(path, false, observed_ubuntu)
            } else {
                None
            };
            ensure!(
                source == local_deb::SourceStamp::read(&local_deb::open_deb(path)?)?,
                "The selected .deb changed during review. Open it again before installing."
            );
            Ok(Reviewed::Code(ReviewedCode { native, ubuntu }))
        })
    } else {
        local_deb::review(root, path).and_then(|review| {
            ensure!(
                identity.name == review.identity.name
                    && identity.version == review.identity.version
                    && identity.architecture == review.identity.architecture,
                "The selected package changed while it was being reviewed."
            );
            identity = review.identity.clone();
            let ubuntu_blocked = (root.is_none()
                && identity.architecture == "armhf"
                && Architecture::native().ok() == Some(Architecture::Arm64)
                && !Architecture::Arm64.can_run_compat())
            .then_some("This .deb needs 32-bit ARM (armhf) support in your Linux kernel and CPU. Look for an arm64 package from the publisher.");
            let ubuntu = if root.is_none() && !review.has_arch_installation()
                && review.mozilla_snap_transition.is_none()
                && (review.requires_ubuntu() || review.blocked.is_none()) && ubuntu_blocked.is_none()
            {
                let candidate = UbuntuInstallReview::for_file(path, review.requires_ubuntu(), observed_ubuntu);
                review.verify_source(path)?;
                candidate
            } else {
                None
            };
            Ok(Reviewed::Local(ReviewedLocal {
                native: Arc::new(review),
                ubuntu,
                ubuntu_blocked,
            }))
        })
    };
    Ok(Outcome::Reviewed(Box::new(FileReview {
        identity,
        result: review,
    })))
}

fn package_selection(root: Option<&Path>, identity: Identity) -> Selection {
    if identity.uses_vscode_profile(root) {
        Selection::Code
    } else {
        Selection::Local(identity)
    }
}

fn installed_local<'a>(state: &'a State, identity: &Identity) -> Option<&'a str> {
    managed_local(state, identity)
        .map(|app| app.version.as_str())
        .or_else(|| {
            state
                .reviewed_local
                .as_ref()
                .and_then(|review| review.native.installed.as_deref())
        })
}

fn native_publisher_check_pending(state: &State, identity: &Identity) -> bool {
    matches!(state.file_feed, FileFeed::Checking)
        && state.reviewed_ubuntu_install().is_none()
        && publisher_feed::builtin(&identity.name).is_some()
}

fn managed_local<'a>(state: &'a State, identity: &Identity) -> Option<&'a Identity> {
    state
        .local_installed
        .iter()
        .find(|app| app.name == identity.name)
        .or_else(|| {
            (identity.name == "chatgpt")
                .then(|| {
                    state
                        .local_installed
                        .iter()
                        .find(|app| app.name == "chatgpt-bin")
                })
                .flatten()
        })
}

fn can_remove_existing(package: &str) -> bool {
    matches!(package, "code" | "visual-studio-code-bin")
}

fn button_with_options<const N: usize>(
    primary: &gtk::Button,
    options_title: &str,
    option_titles: [&str; N],
) -> (gtk::Box, gtk::MenuButton, [gtk::Button; N]) {
    let group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    group.add_css_class("linked");
    group.append(primary);
    let (options, buttons) = options_menu("pan-down-symbolic", options_title, option_titles);
    group.append(&options);
    (group, options, buttons)
}

fn options_menu<const N: usize>(
    icon_name: &str,
    options_title: &str,
    option_titles: [&str; N],
) -> (gtk::MenuButton, [gtk::Button; N]) {
    let options = gtk::MenuButton::builder()
        .icon_name(icon_name)
        .tooltip_text(options_title)
        .build();
    options.update_property(&[gtk::accessible::Property::Label(options_title)]);
    let menu = gtk::Popover::new();
    menu.set_has_arrow(false);
    let items = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let buttons = option_titles.map(|title| {
        let button = gtk::Button::with_label(title);
        button.add_css_class("flat");
        let weak = menu.downgrade();
        button.connect_clicked(move |_| {
            if let Some(menu) = weak.upgrade() {
                menu.popdown();
            }
        });
        items.append(&button);
        button
    });
    menu.set_child(Some(&items));
    options.set_popover(Some(&menu));
    (options, buttons)
}

fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label
}

fn detail(grid: &gtk::Grid, row: i32, title: &str) -> gtk::Label {
    detail_row(grid, row, title).1
}

fn detail_row(grid: &gtk::Grid, row: i32, title: &str) -> (gtk::Label, gtk::Label) {
    let heading = label(title);
    heading.add_css_class("dim-label");
    heading.set_valign(gtk::Align::Start);
    let value = label("");
    value.set_hexpand(true);
    value.set_selectable(true);
    grid.attach(&heading, 0, row, 1, 1);
    grid.attach(&value, 1, row, 1, 1);
    (heading, value)
}

fn publisher_source_details(source: &Source) -> gtk::Grid {
    let details = gtk::Grid::builder()
        .column_spacing(16)
        .row_spacing(6)
        .build();
    for (row, (caption, value)) in [
        ("Repository URL", source.repository.as_str()),
        ("Suite", source.suite.as_str()),
        ("Component", source.component.as_str()),
        ("Primary key fingerprint", source.fingerprint.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        detail(&details, row as i32, caption).set_text(value);
    }
    details
}

fn style(window: &gtk::ApplicationWindow) {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        "
        .installer-masthead {
            padding: 20px;
            border-radius: 14px;
            border: 1px solid alpha(@theme_selected_bg_color, 0.22);
            background: linear-gradient(
                110deg, alpha(@theme_selected_bg_color, 0.16),
                alpha(@theme_selected_bg_color, 0.035)
            );
        }
        .installer-icon {
            min-width: 52px;
            min-height: 52px;
            border-radius: 12px;
            color: @theme_selected_bg_color;
            background-color: alpha(@theme_selected_bg_color, 0.16);
        }
        .installer-product { font-size: 23px; font-weight: 700; }
        .installer-details {
            padding: 16px;
            border: 1px solid @borders;
            border-radius: 12px;
        }
        .installer-verified { font-weight: 600; }
        .installer-error { color: @error_color; }
        ",
    );
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(window),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}
