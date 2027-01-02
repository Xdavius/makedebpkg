// SPDX-License-Identifier: GPL-3.0-or-later

//! Bind planned jobs to a locked source resolution.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use rust_i18n::t;

use crate::{
    cache::Cache,
    config::Config,
    debscript::Recipe,
    planner::{Environment, Job, Plan},
    recipe_lock::{Fingerprint, Lock, Pin, fingerprint, recipe_sha256},
    source_resolution::Resolver,
    sources::{GitSource, InputRecord, Provenance},
};

#[derive(Default, Debug)]
pub(crate) enum Mode {
    #[default]
    Auto,
    Ignore,
    Required,
    Write(Option<PathBuf>),
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct JobKey {
    path: PathBuf,
    suite: String,
    arch: String,
    package: Option<String>,
}

impl JobKey {
    fn new(env: &Environment, job: &Job) -> Self {
        let names = job.recipe.binary_names();
        Self {
            path: job.path.clone(),
            suite: env.suite.clone(),
            arch: env.architecture.clone(),
            package: (names.len() == 1).then(|| names[0].clone()),
        }
    }
}

struct JobPin {
    pin: Pin,
    moving: Option<PathBuf>,
}

impl JobPin {
    fn new(pin: Pin) -> Self {
        Self { pin, moving: None }
    }
}

struct Resolution {
    path: PathBuf,
    fingerprint: Fingerprint,
    split: bool,
    pins: BTreeMap<JobKey, JobPin>,
    _directory: tempfile::TempDir,
}

impl Resolution {
    fn prepare(
        plan: &Plan,
        config: &Config,
        root: &Path,
        input: Option<&Path>,
        source_for: &impl Fn(&Job) -> Result<GitSource, String>,
    ) -> Result<Self, String> {
        let path = root.canonicalize().map_err(|error| error.to_string())?;
        let (recipe, text) = Recipe::load_with_text(&path).map_err(|error| error.to_string())?;
        if recipe.is_translated() {
            return Err(t!("lock.native_only").into_owned());
        }
        let fingerprint = fingerprint(&path, &recipe, &text)?;
        let lock = input
            .map(|path| {
                Lock::read(path, false)?
                    .ok_or_else(|| t!("lock.missing", path = path.display()).into_owned())
            })
            .transpose()?;
        if let Some(lock) = &lock {
            lock.check_fingerprint(&fingerprint.sha256)?;
        }
        let directory = tempfile::Builder::new()
            .prefix("makedebpkg-resolve-")
            .tempdir()
            .map_err(|error| error.to_string())?;
        let mut resolver = Resolver::default();
        let cache = Cache::new(
            config
                .cache_dir
                .clone()
                .ok_or_else(|| t!("config.cache_missing").into_owned())?,
        );
        let policy = config.cache_policy()?;
        let mut pins = BTreeMap::new();
        let mut targets = BTreeMap::new();
        for (env, jobs) in &plan.groups {
            for job in jobs.iter().filter(|job| job.path == path) {
                if !crate::recipe_lock::concrete_suite(&env.suite) {
                    return Err(
                        t!("lock.target", suite = env.suite, arch = env.architecture).into_owned(),
                    );
                }
                let key = JobKey::new(env, job);
                if !recipe
                    .jobs_for_target(&env.suite, &env.architecture)?
                    .contains(&job.recipe)
                {
                    return Err(t!("engine.recipe_changed", path = path.display()).into_owned());
                }
                let job_directory = directory.path().join(pins.len().to_string());
                let moving = job.recipe.from.as_deref() == Some("url");
                let resolved = if let Some(lock) = lock.as_ref().filter(|_| !moving) {
                    if !lock.covers(&env.suite, &env.architecture, false) {
                        return Err(target_missing(&path, env));
                    }
                    JobPin::new(lock.pin(&env.suite, &env.architecture, key.package.as_deref()))
                } else if job.recipe.artifact_type() {
                    let pin = resolver.pin_artifact(
                        &job.recipe,
                        &env.architecture,
                        &cache,
                        &policy,
                        &job_directory,
                    )?;
                    JobPin {
                        pin,
                        moving: moving.then(|| job_directory.join("artifact.input")),
                    }
                } else if job.recipe.git_source() {
                    let prepared = source_for(job)?.prepare_recipe_for(
                        &path,
                        &cache,
                        &policy,
                        &job_directory,
                        &job.recipe,
                        (&env.suite, &env.architecture),
                    )?;
                    fingerprint.check_inputs(&prepared.inputs)?;
                    let provenance: Provenance = toml::from_str(
                        &fs::read_to_string(prepared.root.join("provenance.toml"))
                            .map_err(|error| error.to_string())?,
                    )
                    .map_err(|error| error.to_string())?;
                    JobPin::new(Pin {
                        pkgver: Some(crate::packaging::git_upstream_version(&prepared)?),
                        commit: Some(provenance.source_commit),
                        sha256: Some(provenance.source_sha256),
                        reference: Some(provenance.source_reference),
                        git_sources: provenance
                            .git_sources
                            .into_iter()
                            .map(|(name, source)| {
                                (
                                    name,
                                    Pin {
                                        commit: Some(source.commit),
                                        sha256: Some(source.sha256),
                                        ..Pin::default()
                                    },
                                )
                            })
                            .collect(),
                        ..Pin::default()
                    })
                } else if job.recipe.kind.as_deref() == Some("repository") {
                    JobPin::new(Pin {
                        pkgver: job.recipe.pkgver.clone(),
                        ..Pin::default()
                    })
                } else {
                    JobPin::new(crate::sources_debian::resolve_native(
                        &path,
                        &job.recipe,
                        &job_directory,
                        &cache,
                    )?)
                };
                if resolved.pin.pkgver.is_none() {
                    return Err(t!("lock.field", field = "pkgver").into_owned());
                }
                *targets.entry((&env.suite, &env.architecture)).or_insert(0) += 1;
                pins.insert(key, resolved);
            }
        }
        if pins.is_empty() {
            return Err(t!("lock.missing", path = path.display()).into_owned());
        }
        for ((suite, arch), count) in targets {
            let complete = recipe
                .jobs_for_target(suite, arch)?
                .into_iter()
                .filter(|job| {
                    job.arch.is_empty()
                        || job
                            .arch
                            .iter()
                            .any(|value| matches!(value.as_str(), "any" | "all") || value == arch)
                })
                .count();
            if count != complete {
                return Err(t!("lock.incomplete").into_owned());
            }
        }
        Ok(Self {
            path,
            fingerprint,
            split: recipe.split_builds(),
            pins,
            _directory: directory,
        })
    }

    fn record(&self, lock: &mut Lock, time: Option<&str>) {
        if let Some(version) = self
            .pins
            .values()
            .next()
            .and_then(|job| job.pin.pkgver.as_deref())
        {
            lock.update_default_version(version, |suite, arch| {
                self.pins
                    .keys()
                    .any(|key| key.suite == suite && key.arch == arch)
            });
        }
        for (key, resolved) in &self.pins {
            let package = self.split.then_some(key.package.as_deref()).flatten();
            lock.record(&key.suite, &key.arch, package, &resolved.pin);
            if let Some(time) = time {
                lock.verify_target(&key.suite, &key.arch, time);
            }
        }
    }

    fn publish(&self) -> Result<(), String> {
        let recipe_file = File::open(&self.path).map_err(|error| error.to_string())?;
        rustix::fs::flock(&recipe_file, rustix::fs::FlockOperation::LockExclusive)
            .map_err(|error| error.to_string())?;
        let (recipe, text) =
            Recipe::load_with_text(&self.path).map_err(|error| error.to_string())?;
        if recipe_sha256(&self.path, &recipe, &text)? != self.fingerprint.sha256 {
            return Err(t!("engine.recipe_changed", path = self.path.display()).into_owned());
        }
        let sidecar = self.path.with_extension("lock");
        let mut lock = Lock::read(&sidecar, true)?
            .filter(|lock| lock.recipe_sha256 == self.fingerprint.sha256)
            .unwrap_or_else(|| Lock::new(self.fingerprint.sha256.clone()));
        let now = crate::process::output(
            std::process::Command::new("date").args(["-u", "+%Y-%m-%dT%H:%M:%SZ"]),
        )?;
        if !now.status.success() {
            return Err(t!("packaging.date").into_owned());
        }
        let time = std::str::from_utf8(&now.stdout).map_err(|error| error.to_string())?;
        self.record(&mut lock, Some(time.trim()));
        let mut file = tempfile::NamedTempFile::new_in(self.path.parent().expect("recipe parent"))
            .map_err(|error| error.to_string())?;
        file.write_all(lock.toml()?.as_bytes())
            .map_err(|error| error.to_string())?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(|error| error.to_string())?;
        file.as_file()
            .sync_all()
            .map_err(|error| error.to_string())?;
        file.persist(sidecar).map_err(|error| error.to_string())?;
        Ok(())
    }
}

pub(crate) fn resolve(plan: &Plan, config: &Config, root: &Path) -> Result<String, String> {
    let resolution = Resolution::prepare(plan, config, root, None, &|job| {
        GitSource::from_recipe(&job.recipe)
    })?;
    let mut lock = Lock::new(resolution.fingerprint.sha256.clone());
    resolution.record(&mut lock, None);
    lock.toml()
}

#[derive(Default)]
pub(crate) struct BuildLocks {
    pins: BTreeMap<JobKey, JobPin>,
    fingerprints: BTreeMap<PathBuf, Fingerprint>,
    pending: Option<Resolution>,
}

impl BuildLocks {
    pub(crate) fn prepare(
        mode: &Mode,
        plan: &Plan,
        config: &Config,
        root: Option<&Path>,
        source_for: &impl Fn(&Job) -> Result<GitSource, String>,
    ) -> Result<Self, String> {
        let pending = match mode {
            Mode::Ignore => return Ok(Self::default()),
            Mode::Write(input) => Some(Resolution::prepare(
                plan,
                config,
                root.expect("lock mode root"),
                input.as_deref(),
                source_for,
            )?),
            Mode::Auto | Mode::Required => None,
        };
        let mut loaded = BTreeMap::<PathBuf, Option<Lock>>::new();
        let mut pins = BTreeMap::new();
        let mut fingerprints = BTreeMap::new();
        for (env, jobs) in &plan.groups {
            for job in jobs {
                if pending
                    .as_ref()
                    .is_some_and(|pending| pending.path == job.path)
                    || job.recipe.is_translated()
                    || job.recipe.from.as_deref() == Some("url")
                {
                    continue;
                }
                let lock = match loaded.entry(job.path.clone()) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let lock = Lock::read(&job.path.with_extension("lock"), true)?;
                        if let Some(lock) = &lock {
                            let (recipe, text) = Recipe::load_with_text(&job.path)
                                .map_err(|error| error.to_string())?;
                            let fingerprint = fingerprint(&job.path, &recipe, &text)?;
                            lock.check_fingerprint(&fingerprint.sha256)
                                .map_err(|error| {
                                    format!(
                                        "{}: {error}",
                                        job.path.with_extension("lock").display()
                                    )
                                })?;
                            fingerprints.insert(job.path.clone(), fingerprint);
                        }
                        entry.insert(lock)
                    }
                };
                if let Some(lock) = lock {
                    if !lock.covers(&env.suite, &env.architecture, true) {
                        return Err(target_missing(&job.path, env));
                    }
                    let key = JobKey::new(env, job);
                    let pin = lock.pin(&env.suite, &env.architecture, key.package.as_deref());
                    pins.insert(key, JobPin::new(pin));
                } else if matches!(mode, Mode::Required) {
                    return Err(t!(
                        "lock.missing",
                        path = job.path.with_extension("lock").display()
                    )
                    .into_owned());
                }
            }
        }
        Ok(Self {
            pins,
            fingerprints,
            pending,
        })
    }

    pub(crate) fn fingerprint(&self, path: &Path) -> Option<&Fingerprint> {
        self.pending
            .as_ref()
            .filter(|pending| pending.path == path)
            .map(|pending| &pending.fingerprint)
            .or_else(|| self.fingerprints.get(path))
    }

    fn record_for(&self, env: &Environment, job: &Job) -> Option<&JobPin> {
        let key = JobKey::new(env, job);
        self.pending
            .as_ref()
            .and_then(|pending| pending.pins.get(&key))
            .or_else(|| self.pins.get(&key))
    }

    pub(crate) fn pin(&self, env: &Environment, job: &Job) -> Option<&Pin> {
        self.record_for(env, job).map(|pinned| &pinned.pin)
    }

    pub(crate) fn stage_artifacts(
        &self,
        env: &Environment,
        job: &Job,
        directory: &Path,
        inputs: &mut Vec<InputRecord>,
        recipe: &Recipe,
        cache: &Cache,
        policy: &crate::cache::CachePolicy,
    ) -> Result<(), String> {
        let Some(record) = self.record_for(env, job) else {
            return Ok(());
        };
        if let Some(file) = &record.moving {
            let snapshot = PathBuf::from("inputs/resolved-artifact");
            let sha256 = record
                .pin
                .sha256
                .as_ref()
                .ok_or_else(|| t!("lock.field", field = "sha256").into_owned())?;
            fs::copy(file, directory.join(&snapshot)).map_err(|error| error.to_string())?;
            crate::sources::verify_file_sha256(&directory.join(&snapshot), sha256)?;
            inputs.push(InputRecord {
                field: "resolved_artifact".into(),
                declared: job.recipe.source.clone(),
                snapshot,
                sha256: sha256.clone(),
                mode: 0o644,
            });
        } else if !policy.force_refresh
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.path == job.path)
        {
            for (source, sha256) in recipe.source_inputs() {
                if let Some(sha256) = sha256.filter(|sha| crate::artifact_metadata::digest(sha)) {
                    if !source.starts_with("https://") {
                        continue;
                    }
                    let snapshot =
                        PathBuf::from(format!("inputs/resolved-artifact-{}", inputs.len()));
                    if crate::backends::artifact::stage_native_cache(
                        cache,
                        source,
                        sha256,
                        &directory.join(&snapshot),
                    )? {
                        inputs.push(InputRecord {
                            field: "resolved_artifact".into(),
                            declared: source.into(),
                            snapshot,
                            sha256: sha256.into(),
                            mode: 0o644,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn publish(&self) -> Result<(), String> {
        self.pending.as_ref().map_or(Ok(()), Resolution::publish)
    }
}

fn target_missing(path: &Path, env: &Environment) -> String {
    t!(
        "lock.target_missing",
        path = path.display(),
        suite = env.suite,
        arch = env.architecture
    )
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_preserves_verified_targets_and_rejects_changed_inputs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("probe.debscript");
        let recipe = "pkgname='lock-probe'\npkgver='1.0'\ntype='meta'\narch=['all']\n";
        fs::write(&path, recipe).unwrap();
        let prepare = |arch: &str| {
            let config = Config {
                suite: Some("trixie".into()),
                architectures: vec![arch.into()],
                cache_dir: Some(directory.path().join("cache")),
                ..Config::default()
            };
            let plan = Plan::prepare(std::slice::from_ref(&path), &config).unwrap();
            BuildLocks::prepare(&Mode::Write(None), &plan, &config, Some(&path), &|_| {
                panic!("static recipe should not acquire a Git source")
            })
            .unwrap()
        };
        let first = prepare("amd64");
        let sidecar = path.with_extension("lock");
        assert!(!sidecar.exists());
        first.publish().unwrap();
        let second = prepare("i386");
        second.publish().unwrap();
        let lock = Lock::read(&sidecar, true).unwrap().unwrap();
        assert!(lock.covers("trixie", "amd64", true));
        assert!(lock.covers("trixie", "i386", true));
        let contents = fs::read(&sidecar).unwrap();
        let pending = prepare("amd64");
        fs::write(&path, format!("{recipe}# changed after preparation\n")).unwrap();
        assert!(pending.publish().is_err());
        assert_eq!(fs::read(&sidecar).unwrap(), contents);
    }
}
