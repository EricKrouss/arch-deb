use std::collections::BTreeSet;
use std::fmt::Write as _;

use anyhow::{Context, Result, ensure};

use super::{
    DPKG_FORMAT, FinishedArchives, Guest, Release, Removal, State, record_configuration,
    require_configuration_clear,
};

// Dpkg takes the frontend lock after its pre-invoke hooks. Keep a POSIX
// record lock from the status check through exec, then let dpkg take its
// inner database lock. Exec preserves both our PID and the frontend lock.
const PURGE_SAVED_CONFIGURATION: &str = r#"
use strict;
use warnings;
use Fcntl qw(O_CREAT O_RDWR O_NOFOLLOW F_SETLK F_SETFD);

my ($record, $format, @approved) = @ARGV;
sysopen(my $lock, '/var/lib/dpkg/lock-frontend', O_CREAT | O_RDWR | O_NOFOLLOW, 0660)
    or die "Could not open Ubuntu’s package frontend lock: $!\n";
fcntl($lock, F_SETLK, pack('H*', $record))
    or die "Ubuntu’s package frontend lock is unavailable: $!\n";

my @selectors;
my %expected;
for my $identity (@approved) {
    my ($name, $architecture, $version) = split /\t/, $identity;
    push @selectors, "$name:$architecture";
    $expected{"config-files\t$name\t$version\t$architecture"} = 1;
}
open(my $status, '-|', '/usr/bin/dpkg-query', '--admindir=/var/lib/dpkg',
     '--show', "--showformat=$format", '--', @selectors)
    or die "Could not recheck Ubuntu’s saved configuration: $!\n";
my $matches = 1;
while (my $line = <$status>) {
    chomp $line;
    $matches = 0 unless delete $expected{$line};
}
my $queried = close($status);
die "The selected Ubuntu packages changed after review. Refresh the saved configuration list.\n"
    unless $queried && $matches && !keys(%expected);

fcntl($lock, F_SETFD, 0)
    or die "Could not preserve Ubuntu’s package frontend lock: $!\n";
$ENV{"DPKG_FRONTEND_LOCKED"} = "1";
exec { '/usr/bin/dpkg' } '/usr/bin/dpkg', '--root=/', '--admindir=/var/lib/dpkg',
    '--abort-after=1', '--purge', '--', @selectors
    or die "Could not remove Ubuntu’s saved configuration: $!\n";
"#;

pub(crate) fn saved_configurations(
    release: Release,
    progress: impl Fn(&str),
) -> Result<Vec<Removal>> {
    let state = State::open_ubuntu(release)?;
    let Some(guest) = Guest::open(&state, release, false, &progress)? else {
        return Ok(Vec::new());
    };
    let mut entries: Vec<_> = guest
        .packages_in_states(|status| status == "config-files")?
        .into_iter()
        .map(|package| Removal {
            name: package.name,
            version: package.version,
            architecture: package.architecture,
        })
        .collect();
    entries.sort_unstable();
    Ok(entries)
}

pub(crate) fn remove_saved_configurations(
    release: Release,
    approved: &[Removal],
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(
        !approved.is_empty(),
        "Select saved package configuration to remove."
    );
    let mut identities = BTreeSet::new();
    ensure!(
        approved.iter().all(|entry| {
            entry.valid() && identities.insert((&entry.name, &entry.architecture))
        }),
        "The saved Ubuntu configuration review contains an invalid or duplicate package identity."
    );
    let state = State::open_ubuntu(release)?;
    require_configuration_clear(&state)?;
    let guest = Guest::open(&state, release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    let records: Vec<_> = approved
        .iter()
        .map(|entry| format!("{}\t{}\t{}", entry.name, entry.architecture, entry.version))
        .collect();
    let lock = frontend_lock_record();
    let args: Vec<_> = [
        "/usr/bin/env",
        "-u",
        "DPKG_ADMINDIR",
        "-u",
        "DPKG_ROOT",
        "DEBIAN_FRONTEND=noninteractive",
        "LC_ALL=C",
        "/usr/bin/perl",
        "-e",
        PURGE_SAVED_CONFIGURATION,
        "--",
        &lock,
        DPKG_FORMAT,
    ]
    .into_iter()
    .chain(records.iter().map(String::as_str))
    .collect();

    record_configuration(&state, &[], &[])?;
    progress("Removing the reviewed saved package configuration in Ubuntu.");
    if let Err(error) = guest
        .exec(&args)
        .context("Remove saved Ubuntu configuration")
    {
        if let Err(recovery) = guest.record_interrupted_removals(&state) {
            return Err(error.context(format!(
                "Could not check Ubuntu’s package recovery state. {recovery:#}"
            )));
        }
        return Err(error);
    }
    guest.finish_configuration(&state, &[], FinishedArchives::Transaction(&[]))?;
    let remaining = guest.packages_in_states(|status| status == "config-files")?;
    ensure!(
        !remaining
            .iter()
            .any(|package| identities.contains(&(&package.name, &package.architecture))),
        "Some selected package configuration remains in Ubuntu. Refresh the list and try again."
    );
    Ok(match approved.len() {
        1 => format!("Removed saved configuration for one package in {release}."),
        count => format!("Removed saved configuration for {count} packages in {release}."),
    })
}

fn frontend_lock_record() -> String {
    // This is the native Linux flock ABI. The rootless Ubuntu base uses
    // the host architecture, even when dpkg holds a foreign package's configuration.
    let mut record = [0; std::mem::size_of::<libc::flock>()];
    let start = std::mem::offset_of!(libc::flock, l_type);
    let type_bytes = (libc::F_WRLCK as libc::c_short).to_ne_bytes();
    record[start..start + type_bytes.len()].copy_from_slice(&type_bytes);

    let mut hex = String::with_capacity(record.len() * 2);
    for byte in record {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
