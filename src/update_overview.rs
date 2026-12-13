use std::path::Path;
use std::sync::Arc;
use std::thread;

use anyhow::Result;

use crate::local_deb::{self, Identity, UpdateCheck};
use crate::publisher_feed::UpdateRefresh;
use crate::publisher_updates;
use crate::ubuntu::{self, Package, PublisherCheck};
use crate::ubuntu_release::Release;
use crate::vscode;

pub(crate) struct Entry {
    pub(crate) target: Target,
    pub(crate) status: ResultStatus,
}

pub(crate) enum Target {
    Code(String),
    Native(Identity),
    Ubuntu(Arc<Package>),
}

impl Target {
    pub(crate) fn title(&self) -> &str {
        match self {
            Self::Code(_) => "Visual Studio Code",
            Self::Native(package) => &package.title,
            Self::Ubuntu(package) => &package.name,
        }
    }

    pub(crate) fn current_version(&self) -> &str {
        match self {
            Self::Code(version) => version,
            Self::Native(package) => &package.version,
            Self::Ubuntu(package) => &package.version,
        }
    }

    pub(crate) fn location(&self) -> String {
        match self {
            Self::Code(_) => "Arch Linux · x86-64".into(),
            Self::Native(package) => format!("Arch Linux · {}", package.architecture),
            Self::Ubuntu(package) => format!("{} · {}", package.release, package.architecture),
        }
    }
}

pub(crate) enum ResultStatus {
    Current,
    NeedsFeed,
    RecoveryRequired,
    Unavailable(String),
    CodeUpdate(String),
    NativeUpdate(Arc<local_deb::Update>),
    UbuntuPublisherUpdate(Arc<ubuntu::PublisherUpdate>),
    UbuntuAptUpdate(String),
}

impl ResultStatus {
    pub(crate) fn available_version(&self) -> Option<&str> {
        match self {
            Self::CodeUpdate(version) | Self::UbuntuAptUpdate(version) => Some(version),
            Self::NativeUpdate(update) => Some(&update.version),
            Self::UbuntuPublisherUpdate(update) => Some(&update.version),
            _ => None,
        }
    }
}

pub(crate) fn check_all(
    root: Option<&Path>,
    code: Option<String>,
    native: Vec<Identity>,
    guests: Vec<Arc<Package>>,
    blocked: Vec<Release>,
) -> Vec<Entry> {
    thread::scope(|scope| {
        // Each Ubuntu release, native Code, and other native apps have separate state locks.
        let code_check = code.as_ref().map(|_| {
            scope.spawn(move || {
                status(vscode::desktop_check_update(root), |candidate| {
                    candidate.map_or(ResultStatus::Current, ResultStatus::CodeUpdate)
                })
            })
        });
        let mut entries = Vec::new();
        let mut ubuntu_checks = Vec::new();
        for release in Release::ALL {
            let packages: Vec<_> = guests
                .iter()
                .filter(|package| package.release == release)
                .cloned()
                .collect();
            if blocked.contains(&release) {
                entries.extend(packages.into_iter().map(|package| Entry {
                    target: Target::Ubuntu(package),
                    status: ResultStatus::RecoveryRequired,
                }));
            } else if !packages.is_empty() {
                ubuntu_checks.push((
                    release,
                    scope.spawn(move || check_ubuntu(release, packages)),
                ));
            }
        }
        let mut refresh = UpdateRefresh::default();
        entries.extend(native.into_iter().map(|package| Entry {
            status: status(
                publisher_updates::check_update_with_refresh(root, &package.name, &mut refresh),
                |checked| match checked {
                    UpdateCheck::Current => ResultStatus::Current,
                    UpdateCheck::NeedsSource => ResultStatus::NeedsFeed,
                    UpdateCheck::Available(update) => ResultStatus::NativeUpdate(Arc::new(update)),
                },
            ),
            target: Target::Native(package),
        }));
        if let Some((version, check)) = code.zip(code_check) {
            entries.push(Entry {
                target: Target::Code(version),
                status: check.join().unwrap_or_else(|_| worker_unavailable()),
            });
        }
        for (release, check) in ubuntu_checks {
            match check.join() {
                Ok(checked) => entries.extend(checked),
                Err(_) => entries.extend(
                    guests
                        .iter()
                        .filter(|package| package.release == release)
                        .map(|package| Entry {
                            target: Target::Ubuntu(package.clone()),
                            status: worker_unavailable(),
                        }),
                ),
            }
        }
        entries
    })
}

fn check_ubuntu(release: Release, packages: Vec<Arc<Package>>) -> Vec<Entry> {
    let (publishers, apt): (Vec<_>, Vec<_>) = packages
        .into_iter()
        .partition(|package| package.publisher.is_some());
    let mut entries = Vec::with_capacity(publishers.len() + apt.len());
    if !apt.is_empty() {
        let packages: Vec<_> = apt.iter().map(Arc::as_ref).collect();
        match ubuntu::check_apt_updates(release, &packages, |_| {}) {
            Ok(checked) => {
                entries.extend(apt.into_iter().zip(checked).map(|(package, result)| Entry {
                    target: Target::Ubuntu(package),
                    status: status(result, |candidate| {
                        candidate.map_or(ResultStatus::Current, ResultStatus::UbuntuAptUpdate)
                    }),
                }))
            }
            Err(error) => {
                let message = format!("{error:#}");
                entries.extend(apt.into_iter().map(|package| Entry {
                    target: Target::Ubuntu(package),
                    status: ResultStatus::Unavailable(message.clone()),
                }));
            }
        }
    }
    let mut refresh = UpdateRefresh::default();
    entries.extend(publishers.into_iter().map(|package| Entry {
        status: status(
            ubuntu::check_publisher_with_refresh(&package, &mut refresh),
            |checked| match checked {
                PublisherCheck::Unlinked => ResultStatus::NeedsFeed,
                PublisherCheck::Current => ResultStatus::Current,
                PublisherCheck::Available(update) => {
                    ResultStatus::UbuntuPublisherUpdate(Arc::from(update))
                }
            },
        ),
        target: Target::Ubuntu(package),
    }));
    entries
}

fn status<T>(result: Result<T>, checked: impl FnOnce(T) -> ResultStatus) -> ResultStatus {
    match result {
        Ok(value) => checked(value),
        Err(error) => ResultStatus::Unavailable(format!("{error:#}")),
    }
}

fn worker_unavailable() -> ResultStatus {
    ResultStatus::Unavailable("The update check stopped unexpectedly. Try checking again.".into())
}
