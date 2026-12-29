// SPDX-License-Identifier: GPL-3.0-or-later

//! Run the existing build worker on an isolated writable view of a leased base.

use super::{
    Session, archives,
    base::{self, Base, BaseStore},
};
use crate::{
    config::Config,
    planner::Environment,
    process::{self, Cancellation},
};
use rust_i18n::t;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::SystemTime,
};

const OVERLAYFS_MAGIC: u32 = 0x794c7630;
const SESSION: &str = include_str!("overlay.sh");

pub(crate) struct BuildBases<'a> {
    config: &'a Config,
    store: Option<Result<BaseStore, String>>,
    bases: BTreeMap<Environment, Base>,
}

impl<'a> BuildBases<'a> {
    pub(crate) fn new(config: &'a Config) -> Self {
        Self {
            config,
            store: None,
            bases: BTreeMap::new(),
        }
    }

    pub(crate) fn run(
        &mut self,
        session: &Session,
        environment: &Environment,
    ) -> Result<(), String> {
        let cancellation = Cancellation::new()?;
        let cache = self
            .config
            .cache_dir
            .as_deref()
            .expect("resolved build cache");
        let candidates = locations(session.on_disk, self.config.cache_explicit.then_some(cache));
        for (index, directory) in candidates.into_iter().enumerate() {
            cancellation.check()?;
            if let Err(error) = check_location(&directory, index != 0) {
                unavailable(&directory, &error);
                continue;
            }
            let store = match self
                .store
                .get_or_insert_with(|| BaseStore::for_config(self.config))
            {
                Ok(store) => store,
                Err(error) => {
                    unavailable(&directory, error);
                    break;
                }
            };
            let profile = base::bootstrap_profile(environment);
            let base = match self.bases.entry(profile) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    match store.prepare(entry.key(), self.config.refresh, SystemTime::now()) {
                        Ok(base) => entry.insert(base),
                        Err(error) => {
                            unavailable(&directory, &error);
                            break;
                        }
                    }
                }
            };
            match run_overlay(session, store, base, environment, &directory, &cancellation)? {
                Attempt::Built => return Ok(()),
                Attempt::Unavailable(error) => unavailable(&directory, &error),
            }
        }
        cancellation.check()?;
        eprintln!("{}", t!("session.overlay_fallback"));
        session.run()
    }
}

fn locations(on_disk: bool, explicit_cache: Option<&Path>) -> Vec<PathBuf> {
    if !on_disk {
        return vec![PathBuf::from("/tmp")];
    }
    vec![PathBuf::from("/var/tmp"), disk_fallback(explicit_cache)]
}

fn disk_fallback(explicit_cache: Option<&Path>) -> PathBuf {
    explicit_cache
        .unwrap_or_else(|| Path::new("/var/cache/makedebpkg"))
        .join("tmp")
        .join(rustix::process::geteuid().as_raw().to_string())
}

pub(crate) fn disk_staging(config: &Config, cache: &Path) -> Result<tempfile::TempDir, String> {
    let mut staging = tempfile::Builder::new();
    staging.prefix("makedebpkg-rs-");
    match staging.tempdir_in("/var/tmp") {
        Ok(directory) => Ok(directory),
        Err(error) => {
            let fallback = disk_fallback(config.cache_explicit.then_some(cache));
            base::private_directory(&fallback)
                .and_then(|()| {
                    staging
                        .tempdir_in(&fallback)
                        .map_err(|error| error.to_string())
                })
                .map_err(|fallback_error| {
                    format!(
                        "/var/tmp: {error}\n{}: {fallback_error}",
                        fallback.display()
                    )
                })
        }
    }
}

fn check_location(path: &Path, private_cache: bool) -> Result<(), String> {
    if private_cache {
        base::private_directory(path)?;
    }
    let stat = rustix::fs::statfs(path).map_err(|error| error.to_string())?;
    if stat.f_type as u32 == OVERLAYFS_MAGIC {
        return Err(t!("session.overlay_upper").into_owned());
    }
    Ok(())
}

fn unavailable(path: &Path, error: &str) {
    eprintln!(
        "{}",
        t!(
            "session.overlay_unavailable",
            path = path.display(),
            error = error
        )
    );
}

enum Attempt {
    Built,
    Unavailable(String),
}

fn run_overlay(
    session: &Session,
    store: &BaseStore,
    base: &Base,
    environment: &Environment,
    directory: &Path,
    cancellation: &Cancellation,
) -> Result<Attempt, String> {
    let build = session.build.as_ref().expect("build session");
    let temporary = match tempfile::Builder::new()
        .prefix("makedebpkg-overlay-")
        .tempdir_in(directory)
    {
        Ok(temporary) => temporary,
        Err(error) => return Ok(Attempt::Unavailable(error.to_string())),
    };
    let usable_path = |path: &Path| {
        path.to_str().is_some_and(|text| {
            !text.contains([',', ':', '\\', '"']) && !text.chars().any(char::is_control)
        })
    };
    if !usable_path(&base.root) || !usable_path(temporary.path()) {
        return Ok(Attempt::Unavailable(
            t!("session.overlay_path").into_owned(),
        ));
    }
    let apt = session.prepare_apt(cancellation)?;
    for name in ["cargo", "sources"] {
        let directory = session.cache_directory.join(name);
        fs::create_dir_all(&directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
    }
    let path = temporary.keep();
    let mounted = path.join("mounted");
    let mut command = store.namespace.command(Path::new("unshare"));
    command
        .args([
            "--mount",
            "--pid",
            "--fork",
            "--kill-child",
            "--propagation",
            "private",
            "--",
            "sh",
            "-eu",
            "-c",
        ])
        .arg(format!(
            "{}\n{SESSION}\n{}\nfinish",
            archives::SETUP_USAGE,
            base::EXPORT_ARCHIVES
        ))
        .arg("overlay-session")
        .arg(&base.root)
        .arg(&path)
        .arg(base.last_used_marker())
        .arg(&environment.architecture)
        .arg(&store.namespace.archive_owner)
        .arg(&session.cache_directory)
        .arg(apt.repositories.path())
        .arg(apt.exported_lists.path())
        .arg(apt.exported_usage.path())
        .arg(if apt.fresh { "fresh" } else { "refresh" })
        .arg(&build.inputs)
        .arg(&build.output)
        .arg(if session.on_disk { "disk" } else { "normal" })
        .env("DEBIAN_FRONTEND", "noninteractive")
        .stdin(Stdio::null());
    let result = session.run_logged(&mut command);
    let active = mounted.is_file();
    if active {
        apt.record_archive_usage();
    }
    cleanup(store, &path)?;
    cancellation.check()?;
    if !active {
        let error = match result {
            Ok(status) => status.to_string(),
            Err(error) => error,
        };
        return Ok(Attempt::Unavailable(error));
    }
    let status = result?;
    if !status.success() {
        return Err(t!("session.overlay_failed", status = status).into_owned());
    }
    apt.publish()?;
    Ok(Attempt::Built)
}

fn cleanup(store: &BaseStore, path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => (),
    }
    let status = process::session(
        store
            .namespace
            .command(Path::new("rm"))
            .args(["-rf", "--one-file-system", "--"])
            .arg(path),
    )?;
    if !status.success() {
        return Err(t!(
            "session.overlay_cleanup",
            path = path.display(),
            status = status
        )
        .into_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_on_disk_builds_try_the_cache_as_an_overlay_upper() {
        let uid = rustix::process::geteuid().as_raw().to_string();
        let cache = Path::new("/custom/cache");
        assert_eq!(locations(false, Some(cache)), [PathBuf::from("/tmp")]);
        assert_eq!(
            locations(true, None),
            [
                PathBuf::from("/var/tmp"),
                Path::new("/var/cache/makedebpkg/tmp").join(&uid)
            ]
        );
        assert_eq!(
            locations(true, Some(cache)),
            [PathBuf::from("/var/tmp"), cache.join("tmp").join(uid)]
        );
    }
}
