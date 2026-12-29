// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent, leased generations of the Debian bootstrap root.

use super::{archives, bootstrap_key, bootstrap_options, bootstrap_target, lock, shell_quote};
use crate::{
    config::Config,
    planner::{Environment, Plan},
    process::{self, Cancellation},
};
use rust_i18n::t;
use rustix::fs::{FlockOperation, flock};
use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, File},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

const REFRESH_AFTER: Duration = Duration::from_secs(24 * 3600);
const EXPIRE_AFTER: Duration = Duration::from_secs(30 * 24 * 3600);
const GENERATION_PREFIX: &str = "generation-";

pub(super) struct BaseStore {
    path: PathBuf,
    apt_cache: PathBuf,
    mmdebstrap: PathBuf,
    pub(super) namespace: Namespace,
}

pub(super) struct Base {
    pub(super) root: PathBuf,
    _lease: File,
}

impl Base {
    pub(super) fn last_used_marker(&self) -> PathBuf {
        self.root
            .parent()
            .expect("generation directory")
            .join("last-used")
    }
}

#[derive(Default)]
pub(super) struct Namespace {
    arguments: Vec<String>,
    mapping: Vec<u8>,
    pub(super) archive_owner: String,
}

impl Namespace {
    fn discover(mmdebstrap: &Path) -> Result<Self, String> {
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        let uid_map = read_mapping(mmdebstrap, "/proc/self/uid_map")?;
        let gid_map = read_mapping(mmdebstrap, "/proc/self/gid_map")?;
        let mapping = format!("{uid_map}\n{gid_map}").into_bytes();
        let mut arguments = Vec::new();
        let archive_owner = if uid == 0 {
            format!("{uid}:{gid}")
        } else {
            // Keep the mmdebstrap IDs and also map the owner of the cache so
            // namespace root can traverse directories with mode 0700.
            let user = add_mapping(&mut arguments, "users", &uid_map, uid)?;
            let group = add_mapping(&mut arguments, "groups", &gid_map, gid)?;
            arguments.extend(
                [
                    "--mount",
                    "--propagation",
                    "private",
                    "--keep-caps",
                    "--",
                    "setpriv",
                    "--reuid=0",
                    "--regid=0",
                    "--clear-groups",
                    "--",
                ]
                .map(str::to_owned),
            );
            format!("{user}:{group}")
        };
        Ok(Self {
            arguments,
            mapping,
            archive_owner,
        })
    }

    pub(super) fn command(&self, program: &Path) -> Command {
        if self.arguments.is_empty() {
            return Command::new(program);
        }
        let mut command = Command::new("unshare");
        command.args(&self.arguments).arg(program);
        command
    }
}

fn read_mapping(mmdebstrap: &Path, path: &str) -> Result<String, String> {
    let output = process::output(Command::new(mmdebstrap).args(["--unshare-helper", "cat", path]))?;
    if !output.status.success() {
        return Err(format!(
            "{}\n{}",
            t!("session.failed", status = output.status),
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

fn add_mapping(
    arguments: &mut Vec<String>,
    option: &str,
    map: &str,
    owner: u32,
) -> Result<u32, String> {
    let invalid = || t!("base.invalid_mapping").into_owned();
    if map.trim().is_empty() {
        return Err(invalid());
    }
    let mut next = 65536;
    let mut mapped_owner = None;
    for line in map.lines() {
        let mut fields = line.split_whitespace().map(str::parse::<u32>);
        let (Some(Ok(inside)), Some(Ok(outside)), Some(Ok(count)), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(invalid());
        };
        next = next.max(inside.checked_add(count).ok_or_else(invalid)?);
        if let Some(offset) = owner.checked_sub(outside).filter(|offset| *offset < count) {
            mapped_owner = Some(inside + offset);
        }
        arguments.push(format!("--map-{option}={inside}:{outside}:{count}"));
    }
    if let Some(mapped_owner) = mapped_owner {
        return Ok(mapped_owner);
    }
    arguments.push(format!("--map-{option}={next}:{owner}:1"));
    Ok(next)
}

pub(crate) fn prepare_plan(plan: &Plan, config: &Config) -> Result<(), String> {
    let store = BaseStore::for_config(config)?;
    let profiles: BTreeSet<_> = plan.groups.keys().map(bootstrap_profile).collect();

    for profile in profiles {
        let base = store.prepare(&profile, config.refresh, SystemTime::now())?;
        println!("{}", base.root.display());
    }
    Ok(())
}

pub(super) fn bootstrap_profile(environment: &Environment) -> Environment {
    Environment {
        suite: environment.suite.clone(),
        architecture: environment.architecture.clone(),
        backports: environment.backports,
        repositories: Vec::new(),
    }
}

impl BaseStore {
    pub(super) fn for_config(config: &Config) -> Result<Self, String> {
        let cache = config
            .cache_dir
            .as_ref()
            .ok_or_else(|| t!("config.cache_missing").into_owned())?;
        let root = if config.cache_explicit {
            cache.as_path()
        } else {
            Path::new("/var/cache/makedebpkg")
        };
        let mmdebstrap = PathBuf::from("mmdebstrap");
        let mut store = Self {
            path: root
                .join("chroots")
                .join(rustix::process::geteuid().as_raw().to_string()),
            apt_cache: cache.join("apt"),
            namespace: Namespace::default(),
            mmdebstrap,
        };
        private_directory(&store.path)?;
        store.namespace = Namespace::discover(&store.mmdebstrap)?;
        Ok(store)
    }

    pub(super) fn prepare(
        &self,
        environment: &Environment,
        refresh: bool,
        now: SystemTime,
    ) -> Result<Base, String> {
        private_directory(&self.path)?;
        let cancellation = Cancellation::new()?;
        let _store_lock = lock(&self.path.join("store.lock"), &cancellation)?;
        self.check_mapping()?;
        for entry in at(&self.path, fs::read_dir(&self.path))? {
            let entry = at(&self.path, entry)?;
            if entry.file_name().to_str().is_some_and(|name| {
                name.starts_with("debian-v1-") && crate::config::valid_target(name)
            }) && at(&entry.path(), entry.file_type())?.is_dir()
            {
                self.prune(&entry.path(), now)?;
            }
        }

        let key = bootstrap_key(environment);
        let profile = self.path.join(&key);
        at(&profile, fs::create_dir_all(&profile))?;
        let previous = current(&profile)?.map(|name| profile.join(name));
        if let Some(generation) = &previous {
            let timestamp = modified(&generation.join("created"))?;
            if !refresh
                && timestamp.is_some_and(|time| {
                    now.duration_since(time)
                        .is_ok_and(|age| age < REFRESH_AFTER)
                })
            {
                return lease(generation);
            }
        }

        let cache = self.apt_cache.join(key);
        let archives = cache.join("archives");
        at(&archives, fs::create_dir_all(&archives))?;
        let _apt_lock = lock(&cache.join("session.lock"), &cancellation)?;
        let usage = at(
            &cache,
            tempfile::Builder::new()
                .prefix(".archive-usage-")
                .tempdir_in(&cache),
        )?;
        // A directory is visible to readers only after replacing `current`.
        let generation = at(
            &profile,
            tempfile::Builder::new()
                .prefix(GENERATION_PREFIX)
                .tempdir_in(&profile),
        )?
        .keep();
        let result = (|| {
            let root = generation.join("root");
            let mut command = self.namespace.command(&self.mmdebstrap);
            if let Some(previous) = &previous {
                command
                    .args([
                        "--unshare-helper",
                        "unshare",
                        "--mount",
                        "--pid",
                        "--fork",
                        "--kill-child",
                        "--propagation",
                        "private",
                        "sh",
                        "-eu",
                        "-c",
                    ])
                    .arg(format!(
                        "{}\n{REFRESH_SCRIPT}\n{EXPORT_ARCHIVES}\n{EXPORT_USAGE}",
                        archives::SETUP_USAGE
                    ))
                    .arg("refresh-base")
                    .arg(previous.join("root"))
                    .arg(&root)
                    .arg(&archives)
                    .arg(&self.namespace.archive_owner)
                    .arg(usage.path());
            } else {
                let quoted_archives = shell_quote(&archives)?;
                let quoted_usage = shell_quote(usage.path())?;
                let owner = &self.namespace.archive_owner;
                command
                    .args(bootstrap_options(
                        environment,
                        "directory",
                        &quoted_archives,
                    ))
                    .arg(format!("--customize-hook=set -eu\nroot=\"$1\"\narchives={quoted_archives}\narchive_owner={owner}\n{EXPORT_ARCHIVES}"))
                    .arg(format!("--customize-hook=set -eu\nroot=\"$1\"\nusage={quoted_usage}\narchive_owner={owner}\n{EXPORT_USAGE}"))
                    .args(bootstrap_target(environment, &root));
            }
            command
                .env("DEBIAN_FRONTEND", "noninteractive")
                .stdin(Stdio::null());
            let result = run(&mut command);
            archives::record(&cache, &usage.path().join("selected"));
            result?;
            at(
                &generation.join("created"),
                File::create(generation.join("created")),
            )?;
            let base = lease(&generation)?;
            cancellation.check()?;
            publish(
                &profile.join("current"),
                generation
                    .file_name()
                    .expect("generation name")
                    .as_encoded_bytes(),
            )?;
            Ok::<_, String>(base)
        })();
        match result {
            Ok(base) => {
                self.prune(&profile, now)?;
                Ok(base)
            }
            Err(error) => match self.remove(&generation) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(format!("{error}\n{cleanup}")),
            },
        }
    }

    fn check_mapping(&self) -> Result<(), String> {
        let path = self.path.join("mapping");
        match read_optional(&path)? {
            Some(contents) if contents == self.namespace.mapping => Ok(()),
            Some(_) => Err(t!("base.mapping", path = self.path.display()).into_owned()),
            None => publish(&path, &self.namespace.mapping),
        }
    }

    fn prune(&self, profile: &Path, now: SystemTime) -> Result<(), String> {
        let current_name = current(profile)?;
        for entry in at(profile, fs::read_dir(profile))? {
            let entry = at(profile, entry)?;
            let name = entry.file_name();
            let path = entry.path();
            if !name.to_str().is_some_and(generation_name)
                || !at(&path, entry.file_type())?.is_dir()
            {
                continue;
            }
            let active = current_name
                .as_ref()
                .is_some_and(|current| name == current.as_str());
            if active {
                let last_use =
                    modified(&path.join("last-used"))?.or(modified(&path.join("created"))?);
                if last_use.is_none_or(|time| {
                    !now.duration_since(time)
                        .is_ok_and(|age| age >= EXPIRE_AFTER)
                }) {
                    continue;
                }
            }
            let lease_path = path.join("lease");
            // An interrupted preparation may have stopped before creating its lease.
            let lease = at(
                &lease_path,
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(!active)
                    .truncate(false)
                    .open(&lease_path),
            )?;
            match flock(&lease, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {
                    if active {
                        at(profile, fs::remove_file(profile.join("current")))?;
                    }
                    self.remove(&path)?;
                }
                Err(rustix::io::Errno::WOULDBLOCK) => (),
                Err(error) => return Err(format!("{}: {error}", lease_path.display())),
            }
        }
        Ok(())
    }

    fn remove(&self, generation: &Path) -> Result<(), String> {
        run(self
            .namespace
            .command(&self.mmdebstrap)
            .args(["--unshare-helper", "rm", "-rf", "--one-file-system", "--"])
            .arg(generation))
    }
}

pub(super) fn private_directory(path: &Path) -> Result<(), String> {
    let parent = path.parent().expect("cache parent");
    at(parent, fs::create_dir_all(parent))?;
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return at(path, Err(error)),
    }
    let metadata = at(path, fs::symlink_metadata(path))?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(t!("base.private", path = path.display()).into_owned());
    }
    Ok(())
}

fn generation_name(name: &str) -> bool {
    name.strip_prefix(GENERATION_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn current(profile: &Path) -> Result<Option<String>, String> {
    let path = profile.join("current");
    let Some(value) = read_optional(&path)? else {
        return Ok(None);
    };
    let name = String::from_utf8(value)
        .ok()
        .filter(|name| generation_name(name))
        .ok_or_else(|| t!("base.current", path = path.display()).into_owned())?;
    let generation = profile.join(&name);
    match fs::symlink_metadata(&generation) {
        Ok(metadata) if metadata.is_dir() => Ok(Some(name)),
        Ok(_) => Err(t!("base.current", path = path.display()).into_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => at(&generation, Err(error)),
    }
}

fn lease(generation: &Path) -> Result<Base, String> {
    let root = generation.join("root");
    if !at(&root, fs::symlink_metadata(&root))?.is_dir() {
        return Err(t!("base.root", path = root.display()).into_owned());
    }
    let path = generation.join("lease");
    let lease = at(
        &path,
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path),
    )?;
    flock(&lease, FlockOperation::LockShared)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Base {
        root,
        _lease: lease,
    })
}

fn modified(path: &Path) -> Result<Option<SystemTime>, String> {
    match fs::metadata(path) {
        Ok(metadata) => at(path, metadata.modified()).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => at(path, Err(error)),
    }
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => at(path, Err(error)),
    }
}

fn publish(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut temporary = at(
        path,
        tempfile::NamedTempFile::new_in(path.parent().expect("marker parent")),
    )?;
    at(path, temporary.write_all(bytes))?;
    at(path, temporary.as_file().sync_all())?;
    temporary
        .persist(path)
        .map_err(|error| format!("{}: {}", path.display(), error.error))?;
    Ok(())
}

fn run(command: &mut Command) -> Result<(), String> {
    let status = process::session(command)?;
    if status.success() {
        Ok(())
    } else {
        Err(t!("session.failed", status = status).into_owned())
    }
}

fn at<T>(path: &Path, result: io::Result<T>) -> Result<T, String> {
    result.map_err(|error| format!("{}: {error}", path.display()))
}

const REFRESH_SCRIPT: &str = r#"
old_root=$1
root=$2
archives=$3
archive_owner=$4
usage=$5
cp -a --reflink=auto -- "$old_root" "$root"
setup_archive_usage "$root"
rm -f -- "$root/etc/resolv.conf"
cp -L -- /etc/resolv.conf "$root/etc/resolv.conf"
mount -t proc -o nosuid,nodev,noexec proc "$root/proc"
mount -t tmpfs -o mode=0755,nosuid tmpfs "$root/dev"
for device in null zero random urandom tty; do
    touch "$root/dev/$device"
    mount --bind "/dev/$device" "$root/dev/$device"
done
ln -s /proc/self/fd "$root/dev/fd"
for archive in "$archives"/*.deb; do
    [ -f "$archive" ] || continue
    cp --reflink=auto -- "$archive" "$root/var/cache/apt/archives/"
done
chroot "$root" /usr/bin/apt-get -o APT::Update::Error-Mode=any update
chroot "$root" /usr/bin/apt-get --yes -o Dpkg::Use-Pty=0 -o Dpkg::Options::=--force-confold full-upgrade
"#;

const EXPORT_USAGE: &str = r#"
cp -- "$root/var/lib/makedebpkg-apt-usage/selected" "$usage/selected"
chown -- "$archive_owner" "$usage/selected"
rm -rf -- "$root/var/lib/makedebpkg-apt-usage"
rm -f -- "$root/etc/apt/apt.conf.d/99makedebpkg-archive-usage"
"#;

pub(super) const EXPORT_ARCHIVES: &str = r#"
incoming=
trap 'if [ -n "$incoming" ]; then rm -f -- "$incoming"; fi' EXIT
for archive in "$root/var/cache/apt/archives/"*.deb; do
    [ -f "$archive" ] || continue
    name=${archive##*/}
    if ! cmp -s -- "$archive" "$archives/$name"; then
        incoming=$(mktemp --tmpdir="$archives" .archive-XXXXXXXX)
        cp --reflink=auto -- "$archive" "$incoming"
        chmod 0644 "$incoming"
        chown "$archive_owner" "$incoming"
        mv -fT -- "$incoming" "$archives/$name"
        incoming=
    fi
    rm -- "$archive"
done
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn extending_the_namespace_keeps_the_bootstrap_ids() {
        let mut arguments = Vec::new();
        assert_eq!(
            add_mapping(&mut arguments, "users", "0 100000 65536\n", 1000).unwrap(),
            65536
        );
        assert_eq!(
            arguments,
            ["--map-users=0:100000:65536", "--map-users=65536:1000:1"]
        );
    }

    fn setup(root: &Path) -> (BaseStore, Environment) {
        let tool = root.join("mmdebstrap");
        fs::write(
            &tool,
            r#"#!/bin/sh
set -eu
if [ "$1" = --unshare-helper ]; then
    shift
    case "$1" in
        cat|rm) exec "$@" ;;
        unshare)
            [ ! -f "$0.fail" ] || exit 37
            while [ "$#" -gt 5 ]; do shift; done
            cp -a -- "$1" "$2"
            printf 'upgraded\n' > "$2/version"
            exit 0 ;;
    esac
fi
while [ "$1" != trixie ]; do shift; done
mkdir "$2"
printf 'bootstrapped\n' > "$2/version"
"#,
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        (
            BaseStore {
                path: root.join("chroots"),
                apt_cache: root.join("apt"),
                mmdebstrap: tool,
                namespace: Namespace::default(),
            },
            Environment {
                suite: "trixie".into(),
                architecture: "amd64".into(),
                backports: false,
                repositories: Vec::new(),
            },
        )
    }

    #[test]
    fn refresh_failure_preserves_the_current_root_and_leased_generations_survive_purge() {
        let directory = tempfile::tempdir().unwrap();
        let (store, environment) = setup(directory.path());
        let old = store
            .prepare(&environment, false, SystemTime::now())
            .unwrap();
        let failure = store.mmdebstrap.with_extension("fail");
        File::create(&failure).unwrap();
        assert!(
            store
                .prepare(&environment, true, SystemTime::now())
                .err()
                .unwrap()
                .contains("37")
        );
        assert_eq!(
            store
                .prepare(&environment, false, SystemTime::now())
                .unwrap()
                .root,
            old.root
        );
        let profile = old.root.parent().unwrap().parent().unwrap();
        assert_eq!(fs::read_dir(profile).unwrap().count(), 2);

        fs::remove_file(failure).unwrap();
        let next = store
            .prepare(&environment, false, SystemTime::now() + REFRESH_AFTER)
            .unwrap();
        assert_ne!(next.root, old.root);
        assert_eq!(
            fs::read_to_string(next.root.join("version")).unwrap(),
            "upgraded\n"
        );
        assert_eq!(
            fs::read_to_string(old.root.join("version")).unwrap(),
            "bootstrapped\n"
        );
        let old_path = old.root.clone();
        drop(old);
        assert_eq!(
            store
                .prepare(&environment, false, SystemTime::now())
                .unwrap()
                .root,
            next.root
        );
        assert!(!old_path.exists());
    }

    #[test]
    fn thirty_day_expiry_only_removes_unused_bases() {
        let directory = tempfile::tempdir().unwrap();
        let (store, environment) = setup(directory.path());
        let base = store
            .prepare(&environment, false, SystemTime::now())
            .unwrap();
        let generation = base.root.parent().unwrap();
        let profile = generation.parent().unwrap().to_owned();
        let retention = Duration::from_secs(30 * 24 * 3600);
        let later = SystemTime::now() + retention;
        store.prune(&profile, later).unwrap();
        assert!(base.root.exists());

        let last_used = File::create(generation.join("last-used")).unwrap();
        last_used.set_modified(later).unwrap();
        let root = base.root.clone();
        drop(base);
        let last_used = last_used.metadata().unwrap().modified().unwrap();
        store
            .prune(&profile, last_used + retention - Duration::from_secs(1))
            .unwrap();
        assert!(root.exists());
        store.prune(&profile, last_used + retention).unwrap();
        assert!(!root.exists());
        assert_eq!(current(&profile).unwrap(), None);
    }
}
