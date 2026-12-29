// SPDX-License-Identifier: GPL-3.0-or-later

//! Retain APT archives by actual use, independently of indexes and base roots.

use crate::config::Config;
use rust_i18n::t;
use rustix::fs::{FlockOperation, flock};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const RETENTION_SECONDS: u64 = 30 * 24 * 3600;
const ARCHIVE_DIRECTORY: &str = "/var/cache/apt/archives/";

pub(super) const SETUP_USAGE: &str = r#"
setup_archive_usage() {
    mkdir -p -- "$1/var/lib/makedebpkg-apt-usage"
    touch -- "$1/var/lib/makedebpkg-apt-usage/selected"
    printf '%s\n' 'DPkg::Pre-Install-Pkgs { "cat >> /var/lib/makedebpkg-apt-usage/selected"; };' \
        > "$1/etc/apt/apt.conf.d/99makedebpkg-archive-usage"
}
"#;

// mmdebstrap unpacks the essential set directly with dpkg. The APT hook
// records the remaining packages, which mmdebstrap installs through APT.
pub(super) const BOOTSTRAP_USAGE: &str = r#"
installed=$(chroot "$1" /usr/bin/dpkg-query -W -f='${db:Status-Status} ${Package} ${Version} ${Architecture}\n')
printf '%s\n' "$installed" |
    awk '$1 == "installed" { gsub(/:/, "%3a", $3); print "/var/cache/apt/archives/" $2 "_" $3 "_" $4 ".deb" }' \
    >> "$1/var/lib/makedebpkg-apt-usage/selected"
"#;

#[derive(Default)]
struct Usage {
    times: BTreeMap<String, u64>,
    changed: bool,
}

impl Usage {
    fn read(profile: &Path) -> Result<Self, String> {
        let path = profile.join("archive-usage.json");
        let times = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return at(&path, Err(error)),
        };
        Ok(Self {
            times,
            changed: false,
        })
    }

    fn put(&mut self, name: String, time: u64) {
        self.changed |= self.times.insert(name, time) != Some(time);
    }

    fn write(self, profile: &Path) -> Result<(), String> {
        if self.changed {
            let path = profile.join("archive-usage.json");
            let mut file = at(profile, tempfile::NamedTempFile::new_in(profile))?;
            serde_json::to_writer(&mut file, &self.times).map_err(|error| error.to_string())?;
            at(&path, file.flush())?;
            file.persist(&path)
                .map_err(|error| format!("{}: {}", path.display(), error.error))?;
        }
        Ok(())
    }
}

pub(super) fn record(profile: &Path, log: &Path) {
    if let Err(error) = record_at(profile, log, timestamp()) {
        warn(&error);
    }
}

// Call while holding the profile's session lock and after saving its archives.
fn record_at(profile: &Path, log: &Path, now: u64) -> Result<(), String> {
    let selected = match fs::read_to_string(log) {
        Ok(selected) => selected,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return at(log, Err(error)),
    };
    let archives = profile.join("archives");
    let mut usage = Usage::read(profile)?;
    for path in selected.lines() {
        if let Some(name) = path
            .strip_prefix(ARCHIVE_DIRECTORY)
            .filter(|name| archive_name(name))
        {
            let archive = archives.join(name);
            match fs::symlink_metadata(&archive) {
                Ok(metadata) if metadata.is_file() => usage.put(name.to_owned(), now),
                Ok(_) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return at(&archive, Err(error)),
            }
        }
    }
    usage.write(profile)
}

pub(crate) fn maintain(config: &Config) {
    let Some(cache) = &config.cache_dir else {
        return;
    };
    if let Err(error) = config
        .apt_cache_limit()
        .and_then(|limit| prune(&cache.join("apt"), limit, timestamp()))
    {
        warn(&error);
    }
}

struct Profile {
    directory: PathBuf,
    usage: Usage,
    _lock: File,
}

struct Archive {
    profile: usize,
    name: String,
    last_used: u64,
    size: u64,
}

fn prune(root: &Path, limit: Option<u64>, now: u64) -> Result<(), String> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return at(root, Err(error)),
    };
    let cancellation = crate::process::Cancellation::new()?;
    let _prune_lock = super::lock(&root.join("archive-prune.lock"), &cancellation)?;
    let mut profiles = Vec::new();
    let mut archives = Vec::new();
    let mut total = 0u64;
    for entry in entries {
        let entry = at(root, entry)?;
        let directory = entry.path();
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("debian-v1-") && crate::config::valid_target(name))
            || !at(&directory, entry.file_type())?.is_dir()
        {
            continue;
        }
        let path = directory.join("archives");
        let files = match fs::read_dir(&path) {
            Ok(files) => files,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return at(&path, Err(error)),
        };
        let lock = try_lock(&directory.join("session.lock"))?;
        let mut profile = lock
            .map(|lock| {
                Usage::read(&directory).map(|usage| Profile {
                    directory,
                    usage,
                    _lock: lock,
                })
            })
            .transpose()?;
        let index = profiles.len();
        let first_archive = archives.len();
        for file in files {
            let file = at(&path, file)?;
            let Some(name) = file
                .file_name()
                .into_string()
                .ok()
                .filter(|name| archive_name(name))
            else {
                continue;
            };
            let metadata = match fs::symlink_metadata(file.path()) {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return at(&file.path(), Err(error)),
            };
            let size = metadata.len();
            total = total.saturating_add(size);
            if let Some(profile) = &mut profile {
                // Existing archives get a full grace period at first observation.
                let last_used = profile.usage.times.get(&name).copied().unwrap_or(now);
                profile.usage.put(name.clone(), last_used);
                archives.push(Archive {
                    profile: index,
                    name,
                    last_used,
                    size,
                });
            }
        }
        if let Some(profile) = profile {
            let mut profile = profile;
            let names: BTreeSet<_> = archives[first_archive..]
                .iter()
                .map(|archive| archive.name.as_str())
                .collect();
            let before = profile.usage.times.len();
            profile
                .usage
                .times
                .retain(|name, _| names.contains(name.as_str()));
            profile.usage.changed |= before != profile.usage.times.len();
            if names.is_empty() {
                profile.usage.write(&profile.directory)?;
            } else {
                profiles.push(profile);
            }
        }
    }
    archives.sort_unstable_by(|a, b| {
        (a.last_used, &profiles[a.profile].directory, &a.name).cmp(&(
            b.last_used,
            &profiles[b.profile].directory,
            &b.name,
        ))
    });
    for archive in archives {
        let expired = now.saturating_sub(archive.last_used) >= RETENTION_SECONDS;
        if !expired && limit.is_none_or(|bytes| total <= bytes) {
            continue;
        }
        let profile = &mut profiles[archive.profile];
        let path = profile.directory.join("archives").join(&archive.name);
        at(&path, fs::remove_file(&path))?;
        profile.usage.times.remove(&archive.name);
        profile.usage.changed = true;
        total -= archive.size;
    }
    for profile in profiles {
        profile.usage.write(&profile.directory)?;
    }
    Ok(())
}

fn archive_name(name: &str) -> bool {
    name.len() > 4
        && name.ends_with(".deb")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+._~%:-".contains(&byte))
}

fn try_lock(path: &Path) -> Result<Option<File>, String> {
    let file = at(
        path,
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path),
    )?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn warn(error: &str) {
    eprintln!("{}", t!("session.apt_cache_warning", error = error));
}

fn at<T>(path: &Path, result: io::Result<T>) -> Result<T, String> {
    result.map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_size_limit_defaults_to_five_gib_and_can_be_disabled() {
        let mut config = Config::default();
        assert_eq!(config.apt_cache_limit().unwrap(), Some(5 << 30));
        config.apt_cache_max_gib = Some(2);
        assert_eq!(config.apt_cache_limit().unwrap(), Some(2 << 30));
        config.apt_cache_max_gib = Some(0);
        assert_eq!(config.apt_cache_limit().unwrap(), None);
        config.apt_cache_max_gib = Some(u64::MAX);
        assert!(config.apt_cache_limit().is_err());
    }

    fn archive(root: &Path, profile: &str, name: &str) -> PathBuf {
        let directory = root.join(profile).join("archives");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(name);
        fs::write(&path, b"1234").unwrap();
        path
    }

    #[test]
    fn only_selected_archives_extend_their_retention() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let group = "debian-v1-trixie-amd64-base";
        let selected = "wanted_1%3a1_all.deb";
        let unused = archive(root, group, "unused_1_all.deb");
        let wanted = archive(root, group, selected);
        let profile = root.join(group);
        let start = 1_000;
        let expired = start + RETENTION_SECONDS;
        prune(root, None, start).unwrap();
        let log = root.join("selected");
        fs::write(&log, format!("/build/0/unused_1_all.deb\n{ARCHIVE_DIRECTORY}partial/unused_1_all.deb\n{ARCHIVE_DIRECTORY}{selected}\n")).unwrap();
        record_at(&profile, &log, expired - 1).unwrap();
        prune(root, None, expired - 1).unwrap();
        assert!(unused.exists());
        prune(root, None, expired).unwrap();
        assert!(!unused.exists());
        assert!(wanted.exists());
        assert_eq!(
            Usage::read(&profile).unwrap().times,
            BTreeMap::from([(selected.to_owned(), expired - 1)])
        );
    }

    #[test]
    fn a_global_limit_counts_locked_profiles_and_evicts_the_oldest_unlocked_archive() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let first = "debian-v1-trixie-amd64-base";
        let second = "debian-v1-trixie-i386-base";
        let busy = archive(root, first, "busy_1_all.deb");
        let old = archive(root, second, "old_1_all.deb");
        let kept = archive(root, second, "kept_1_all.deb");
        prune(root, None, 10).unwrap();
        let log = root.join("selected");
        fs::write(&log, format!("{ARCHIVE_DIRECTORY}kept_1_all.deb\n")).unwrap();
        record_at(&root.join(second), &log, 12).unwrap();
        let cancellation = crate::process::Cancellation::new().unwrap();
        let lock =
            super::super::lock(&root.join(first).join("session.lock"), &cancellation).unwrap();
        prune(root, Some(8), 13).unwrap();
        assert!(busy.exists());
        assert!(!old.exists());
        assert!(kept.exists());
        // Other tests may fork while this file descriptor is open. Release
        // the advisory lock explicitly before testing the unlocked state.
        flock(&lock, FlockOperation::Unlock).unwrap();
        drop(lock);
        prune(root, Some(4), 14).unwrap();
        assert!(!busy.exists());
        assert!(kept.exists());
    }
}
