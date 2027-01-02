// SPDX-License-Identifier: GPL-3.0-or-later

//! Resolve compatible build groups without creating build environments.

use rust_i18n::t;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config::{self, Config};
use crate::debscript::Recipe;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipeFormat {
    Debscript,
    Translated(String),
}

impl RecipeFormat {
    pub fn from_path(path: &Path) -> Result<Self, String> {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("debscript") => Ok(Self::Debscript),
            Some(format) if crate::translator::valid_format(format) => {
                if crate::translator::executable(format).is_some() {
                    Ok(Self::Translated(format.into()))
                } else {
                    Err(format!(
                        "{}: {}",
                        path.display(),
                        crate::translator::missing(format)
                    ))
                }
            }
            _ => Err(t!("engine.dependency_format", path = path.display()).into_owned()),
        }
    }
}

/// A local recipe path can optionally select a group or a binary package.
pub(crate) fn dependency_reference(value: &str) -> Result<(&str, Option<&str>), String> {
    let (path, selector) = match value.rsplit_once(':') {
        Some((path, selector))
            if Path::new(path)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(crate::translator::valid_format) =>
        {
            let valid = if let Some(name) = selector.strip_prefix("package=") {
                crate::dependencies::package_name(name)
            } else {
                config::valid_optional_group(selector)
                    || crate::dependencies::package_name(selector)
            };
            if !valid {
                return Err(t!("recipe.dependency_selector", selector = selector).into_owned());
            }
            (path, Some(selector))
        }
        _ => (value, None),
    };
    RecipeFormat::from_path(Path::new(path))?;
    Ok((path, selector))
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum DependencySelection {
    Primary,
    Group(String),
    Package(String),
}

pub(crate) fn resolve_dependency_selection(
    recipe: &Recipe,
    selector: Option<&str>,
) -> Result<DependencySelection, String> {
    let Some(selector) = selector else {
        if recipe.requires_package_selection() {
            return Err(t!(
                "plan.dependency_selector_required",
                recipe = &recipe.pkgname
            )
            .into());
        }
        return Ok(DependencySelection::Primary);
    };
    if recipe.optional_groups.contains_key(selector) {
        return Ok(DependencySelection::Group(selector.into()));
    }
    let name = selector.strip_prefix("package=").unwrap_or(selector);
    if recipe.binary_names().iter().any(|binary| binary == name)
        || (selector.starts_with("package=")
            && crate::dependencies::package_name(name)
            && (recipe.automatic_packages() || recipe.is_translated()))
    {
        return Ok(DependencySelection::Package(name.into()));
    }
    Err(t!(
        "plan.dependency_selector_unknown",
        selector = format!("{}:{selector}", recipe.pkgname)
    )
    .into_owned())
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Environment {
    pub suite: String,
    pub architecture: String,
    pub backports: bool,
    pub repositories: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct Job {
    pub path: PathBuf,
    pub recipe: Recipe,
}

#[derive(Debug)]
pub struct Plan {
    pub groups: BTreeMap<Environment, Vec<Job>>,
}

impl Plan {
    pub fn prepare(paths: &[PathBuf], config: &Config) -> Result<Self, String> {
        Self::prepare_inner(paths, config, false)
    }

    pub(crate) fn prepare_resolving_suites(
        paths: &[PathBuf],
        config: &Config,
    ) -> Result<Self, String> {
        Self::prepare_inner(paths, config, true)
    }

    fn prepare_inner(
        paths: &[PathBuf],
        config: &Config,
        resolve_aliases: bool,
    ) -> Result<Self, String> {
        if paths.is_empty() {
            return Err(t!("plan.recipe_required").into());
        }
        if config
            .suite
            .iter()
            .chain(&config.default_suite)
            .any(|s| !config::valid_target(s) || s == "all")
        {
            return Err(t!("plan.suite").into());
        }
        for architecture in config
            .architectures
            .iter()
            .chain(&config.default_architectures)
        {
            if !config::valid_target(architecture) || matches!(architecture.as_str(), "any" | "all")
            {
                return Err(t!("plan.arch").into());
            }
        }
        let architectures: BTreeSet<String> = if config.architectures.is_empty() {
            if config.default_architectures.is_empty() {
                [config::native_architecture()?].into()
            } else {
                config.default_architectures.iter().cloned().collect()
            }
        } else {
            config.architectures.iter().cloned().collect()
        };
        let mut groups: BTreeMap<Environment, Vec<Job>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let paths = ordered_paths(paths)?;
        let repositories = repository_profiles(&paths)?;
        let mut suite_aliases = BTreeMap::<String, String>::new();
        for path in &paths {
            let canonical = std::fs::canonicalize(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            if !seen.insert(canonical.clone()) {
                return Err(t!("plan.duplicate", path = path.display()).into_owned());
            }
            // Read once, then resolve declarative variants for each target.
            let text = std::fs::read_to_string(&canonical)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let recipe = Recipe::parse(path, &text).map_err(|e| e.to_string())?;
            let mut suite = resolve_suite(&recipe, config)?;
            if resolve_aliases
                && matches!(
                    suite.as_str(),
                    "stable" | "testing" | "oldstable" | "oldoldstable" | "unstable"
                )
            {
                suite = match suite_aliases.entry(suite) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let codename = resolve_suite_alias(entry.key(), config)?;
                        entry.insert(codename).clone()
                    }
                };
            }
            for architecture in &architectures {
                let matches_arch = |candidate: &Recipe| {
                    candidate.arch.is_empty()
                        || candidate
                            .arch
                            .iter()
                            .any(|a| a == "all" || a == "any" || a == architecture)
                };
                let mut candidates = recipe.jobs_for_target(&suite, architecture)?;
                candidates.retain(|candidate| matches_arch(candidate));
                if candidates.is_empty() || (!recipe.scoped_builds() && !matches_arch(&recipe)) {
                    return Err(t!(
                        "plan.arch_conflict",
                        path = path.display(),
                        architecture = architecture
                    )
                    .into_owned());
                }
                for recipe in candidates {
                    crate::sources::inspect_local_inputs(&canonical, &recipe)
                        .map_err(|message| format!("{}: {message}", path.display()))?;
                    if let Some(translation) = &recipe.translation {
                        for allowed in translation.architectures.values() {
                            if !allowed.is_empty()
                                && !allowed
                                    .iter()
                                    .any(|a| a == "all" || a == "any" || a == architecture)
                            {
                                return Err(t!(
                                    "plan.arch_conflict",
                                    path = path.display(),
                                    architecture = architecture
                                )
                                .into_owned());
                            }
                        }
                    }
                    let environment = Environment {
                        suite: suite.clone(),
                        architecture: architecture.clone(),
                        backports: recipe.debian_backports || config.backports,
                        repositories: repositories[&canonical].iter().cloned().collect(),
                    };
                    let jobs = groups.entry(environment).or_default();
                    for name in &recipe.binary_names() {
                        if let Some(previous) = jobs
                            .iter()
                            .find(|job| job.recipe.binary_names().contains(name))
                        {
                            return Err(t!(
                                "plan.output_conflict",
                                path = path.display(),
                                name = name,
                                previous = previous.path.display()
                            )
                            .into_owned());
                        }
                    }
                    jobs.push(Job {
                        path: canonical.clone(),
                        recipe,
                    });
                }
            }
        }
        let jobs = groups.values().flatten();
        if config.selected_packages.is_empty()
            && config.selected_optional_groups.is_empty()
            && jobs
                .clone()
                .all(|job| job.recipe.requires_package_selection())
        {
            let names = jobs
                .flat_map(|job| &job.recipe.optional_packages)
                .map(String::as_str)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ");
            return Err(t!("plan.package_selection_required", names = names).into());
        }
        for jobs in groups.values_mut() {
            retain_requested_jobs(jobs, config)?;
        }
        groups.retain(|_, jobs| !jobs.is_empty());
        for jobs in groups.values() {
            let present: BTreeSet<_> = jobs.iter().map(|job| job.path.clone()).collect();
            for job in jobs {
                for dependency in local_dependencies(&job.path, &job.recipe)? {
                    if !present.contains(&dependency) {
                        return Err(t!(
                            "engine.incompatible",
                            path = job.path.display(),
                            dependency = dependency.display()
                        )
                        .into_owned());
                    }
                }
            }
        }
        for name in &config.selected_packages {
            if !groups.values().flatten().any(|job| {
                if job.recipe.automatic_packages() {
                    !job.recipe.patches.is_empty()
                        || crate::sources_debian::local_binary_names(&job.path, &job.recipe)
                            .is_none_or(|names| names.contains(name))
                } else {
                    job.recipe.binary_names().contains(name)
                }
            }) {
                return Err(t!("plan.package_unknown", name = name).into_owned());
            }
        }
        let plan = Self { groups };
        for selector in &config.selected_optional_groups {
            plan.optional_group(selector)?;
        }
        Ok(plan)
    }

    pub(crate) fn optional_group(&self, selector: &str) -> Result<&[String], String> {
        let (recipe, group) = config::optional_selector(selector)
            .ok_or_else(|| t!("cli.optional_value").into_owned())?;
        let mut jobs = self
            .groups
            .values()
            .flatten()
            .filter(|job| job.recipe.pkgname == recipe);
        let job = jobs
            .next()
            .ok_or_else(|| t!("plan.optional_unknown", selector = selector).into_owned())?;
        if jobs.any(|other| other.path != job.path) {
            return Err(t!("plan.optional_ambiguous", selector = selector).into_owned());
        }
        job.recipe
            .optional_groups
            .get(group)
            .map(Vec::as_slice)
            .ok_or_else(|| t!("plan.optional_unknown", selector = selector).into_owned())
    }

    pub fn print(&self) {
        for (index, (environment, jobs)) in self.groups.iter().enumerate() {
            println!(
                "{}",
                t!(
                    "plan.group",
                    index = index + 1,
                    suite = &environment.suite,
                    architecture = &environment.architecture,
                    enabled = if environment.backports {
                        t!("common.yes")
                    } else {
                        t!("common.no")
                    }
                )
            );
            for job in jobs {
                let primary = job.recipe.primary_packages();
                println!(
                    "  {} → {}",
                    job.path.display(),
                    if job.recipe.automatic_packages() {
                        t!(
                            "plan.automatic_packages",
                            name = job.recipe.pkgname.as_str()
                        )
                        .into_owned()
                    } else if primary.is_empty() {
                        job.recipe.optional_packages.join(", ")
                    } else {
                        primary.join(", ")
                    }
                );
                if !job.recipe.requires_package_selection()
                    && !job.recipe.optional_packages.is_empty()
                {
                    println!(
                        "    {}",
                        t!(
                            "plan.optional_packages",
                            names = job.recipe.optional_packages.join(", ")
                        )
                    );
                }
                for (group, names) in &job.recipe.optional_groups {
                    println!(
                        "    {}",
                        t!(
                            "plan.optional_group",
                            group = group,
                            names = names.join(", ")
                        )
                    );
                }
                for (field, references) in [
                    ("extramakedepends", &job.recipe.extramakedepends),
                    ("extradepends", &job.recipe.extradepends),
                ] {
                    for reference in references {
                        let Ok((path, selector)) = dependency_reference(reference) else {
                            continue;
                        };
                        if selector.is_some() {
                            println!("    {field}: {reference}");
                        } else if field == "extramakedepends"
                            && job
                                .path
                                .parent()
                                .and_then(|parent| parent.join(path).canonicalize().ok())
                                .is_some_and(|path| {
                                    jobs.iter().any(|dependency| {
                                        dependency.path == path
                                            && dependency.recipe.optional_groups.contains_key("dev")
                                    })
                                })
                        {
                            println!("    {field}: {reference} ({})", t!("plan.automatic_dev"));
                        }
                    }
                }
            }
        }
        println!("{}", t!("plan.not_executed"));
    }
}

fn resolve_suite_alias(suite: &str, config: &Config) -> Result<String, String> {
    let cache = crate::cache::Cache::new(
        config
            .cache_dir
            .clone()
            .ok_or_else(|| t!("config.cache_missing").into_owned())?,
    );
    let url = format!("https://deb.debian.org/debian/dists/{suite}/Release");
    crate::artifact_metadata::cached_value(
        &cache,
        &config.cache_policy()?,
        &format!("debian-release-codename:{suite}"),
        crate::recipe_lock::concrete_suite,
        || {
            let bytes = crate::artifact_metadata::fetch_https(&url)?;
            let text = std::str::from_utf8(&bytes).map_err(|error| error.to_string())?;
            text.lines()
                .find_map(|line| line.strip_prefix("Codename:").map(str::trim))
                .filter(|value| crate::recipe_lock::concrete_suite(value))
                .map(String::from)
                .ok_or_else(|| t!("plan.suite").into_owned())
        },
    )
}

fn retain_requested_jobs(jobs: &mut Vec<Job>, config: &Config) -> Result<(), String> {
    if !jobs
        .iter()
        .any(|job| job.recipe.requires_package_selection())
    {
        return Ok(());
    }
    let selected: BTreeSet<_> = config.selected_packages.iter().cloned().collect();
    let mut required = BTreeMap::<PathBuf, BTreeSet<String>>::new();
    let mut retained = Vec::new();
    // Prerequisites precede their consumers, so selectors propagate in reverse order.
    for job in std::mem::take(jobs).into_iter().rev() {
        if job.recipe.requires_package_selection()
            && !job.recipe.optional_packages.iter().any(|name| {
                selected.contains(name)
                    || required
                        .get(&job.path)
                        .is_some_and(|names| names.contains(name))
            })
        {
            continue;
        }
        for reference in job
            .recipe
            .extramakedepends
            .iter()
            .chain(&job.recipe.extradepends)
        {
            let (path, selector) = dependency_reference(reference)?;
            if let Some(selector) = selector {
                let path = job.path.parent().expect("recipe parent").join(path);
                required
                    .entry(
                        path.canonicalize()
                            .map_err(|error| format!("{}: {error}", path.display()))?,
                    )
                    .or_default()
                    .insert(selector.strip_prefix("package=").unwrap_or(selector).into());
            }
        }
        retained.push(job);
    }
    jobs.extend(retained.into_iter().rev());
    Ok(())
}

pub fn local_dependencies(path: &Path, recipe: &Recipe) -> Result<Vec<PathBuf>, String> {
    Ok(extra_recipes(path, recipe, false)?
        .into_iter()
        .filter(|(_, recipe)| recipe.kind.as_deref() != Some("repository"))
        .map(|(path, _)| path)
        .collect())
}

pub(crate) fn repository_dependencies(
    path: &Path,
    recipe: &Recipe,
    runtime_only: bool,
) -> Result<Vec<PathBuf>, String> {
    extra_recipes(path, recipe, runtime_only)?
        .into_iter()
        .filter(|(_, recipe)| recipe.kind.as_deref() == Some("repository"))
        .map(|(path, recipe)| {
            crate::repository::validate(&recipe)?;
            Ok(path)
        })
        .collect()
}

fn extra_recipes(
    path: &Path,
    recipe: &Recipe,
    runtime_only: bool,
) -> Result<Vec<(PathBuf, Recipe)>, String> {
    recipe
        .extramakedepends
        .iter()
        .filter(|_| !runtime_only)
        .chain(&recipe.extradepends)
        .map(|name| {
            let (name, selector) = dependency_reference(name)?;
            let path = path
                .parent()
                .expect("recipe parent")
                .join(name)
                .canonicalize()
                .map_err(|e| e.to_string())?;
            let recipe = Recipe::load(&path).map_err(|e| e.to_string())?;
            resolve_dependency_selection(&recipe, selector)?;
            Ok((path, recipe))
        })
        .collect()
}

/// A recipe and its ordinary prerequisites share the repository configuration
/// needed by their connected dependency graph, while independent jobs stay separate.
fn repository_profiles(paths: &[PathBuf]) -> Result<BTreeMap<PathBuf, BTreeSet<PathBuf>>, String> {
    let mut profiles = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
    let mut edges = Vec::new();
    for path in paths {
        let recipe = Recipe::load(path).map_err(|e| e.to_string())?;
        profiles.insert(
            path.clone(),
            repository_dependencies(path, &recipe, false)?
                .into_iter()
                .collect(),
        );
        for (dependency, _) in extra_recipes(path, &recipe, false)? {
            if paths.contains(&dependency) {
                edges.push((path.clone(), dependency));
            }
        }
    }
    loop {
        let mut changed = false;
        for (left, right) in &edges {
            let combined: BTreeSet<_> = profiles[left].union(&profiles[right]).cloned().collect();
            for path in [left, right] {
                if profiles[path] != combined {
                    profiles.insert(path.clone(), combined.clone());
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    Ok(profiles)
}

fn ordered_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    fn visit(
        path: PathBuf,
        active: &mut BTreeSet<PathBuf>,
        done: &mut BTreeSet<PathBuf>,
        ordered: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        if active.contains(&path) {
            return Err(t!("engine.cycle", path = path.display()).into_owned());
        }
        if done.contains(&path) {
            return Ok(());
        }
        active.insert(path.clone());
        let recipe = Recipe::load(&path).map_err(|e| e.to_string())?;
        for dependency in local_dependencies(&path, &recipe)? {
            visit(dependency, active, done, ordered)?;
        }
        active.remove(&path);
        done.insert(path.clone());
        ordered.push(path);
        Ok(())
    }
    let mut requested = BTreeSet::new();
    let mut ordered = Vec::new();
    let mut active = BTreeSet::new();
    let mut done = BTreeSet::new();
    for path in paths {
        let canonical = path
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if !requested.insert(canonical.clone()) {
            return Err(t!("plan.duplicate", path = path.display()).into_owned());
        }
        visit(canonical, &mut active, &mut done, &mut ordered)?;
    }
    Ok(ordered)
}

fn resolve_suite(recipe: &Recipe, config: &Config) -> Result<String, String> {
    config
        .suite
        .as_ref()
        .or_else(|| recipe.target.as_ref().filter(|target| *target != "all"))
        .or(config.default_suite.as_ref())
        .cloned()
        .map_or_else(config::native_suite, Ok)
}
