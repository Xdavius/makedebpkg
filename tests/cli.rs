// SPDX-License-Identifier: GPL-3.0-or-later

use std::process::Command;

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_makedebpkg"))
        .args(args)
        .env("LC_ALL", "C")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env(
            "XDG_CONFIG_HOME",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/no-config"),
        )
        .output()
        .unwrap()
}

#[test]
fn validation_accepts_multiple_recipes_and_checks_after_a_failure() {
    let output = cli(&[
        "--validate",
        "tests/fixtures/mesa.debscript",
        "tests/fixtures/xboxctl.debscript",
    ]);
    assert!(output.status.success());
    let output = cli(&[
        "--validate",
        "missing.debscript",
        "tests/fixtures/mesa.debscript",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("mesa.debscript: valid"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing.debscript"));
}

#[test]
fn recipe_lock_checks_the_fingerprint_of_declared_local_inputs() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp = tempfile::tempdir().unwrap();
    let mut recipes = Vec::new();
    for clone in ["first", "second"] {
        let directory = temp.path().join(clone).join("nested");
        fs::create_dir_all(&directory).unwrap();
        for file in [
            "xboxctl.debscript",
            "fake-nano-write-reply.patch",
            "70-xboxctl.rules",
        ] {
            fs::copy(format!("tests/fixtures/{file}"), directory.join(file)).unwrap();
        }
        recipes.push(directory.join("xboxctl.debscript"));
    }

    let path = recipes[0].to_str().unwrap();
    let fingerprint = |path| {
        let output = cli(&["--recipe-sha256", path]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let initial = fingerprint(path);
    assert_eq!(initial, fingerprint(recipes[1].to_str().unwrap()));
    assert_eq!(initial.len(), 64);
    assert!(cli(&["--validate", path]).status.success());

    let lock = recipes[0].with_extension("lock");
    let lock_text = format!(
        r#"schema = 1
recipe_sha256 = "{initial}"
updated_at = "2026-12-30T09:30:00Z"
pkgver = "0.9.2"

[package.xboxctl]
source.amd64 = "https://example.org/xboxctl_0.9.2_amd64.deb"

[[verified]]
suite = "trixie"
arch = "amd64"
verified_at = "2026-12-30T09:30:00Z"
"#
    );
    fs::write(&lock, &lock_text).unwrap();
    assert_eq!(initial, fingerprint(path));
    assert!(cli(&["--validate", path]).status.success());

    for (malformed, diagnostic) in [
        (
            lock_text.replace("schema = 1", "schema = 2"),
            "Unsupported recipe lock schema 2",
        ),
        (
            lock_text.replace("suite = \"trixie\"", "suite = \"stable\""),
            "Invalid or duplicate verified lock target stable/amd64",
        ),
    ] {
        fs::write(&lock, malformed).unwrap();
        let result = cli(&["--validate", path]);
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains(diagnostic));
    }
    fs::write(&lock, lock_text).unwrap();
    let patch = recipes[0].with_file_name("fake-nano-write-reply.patch");
    let original_mode = fs::metadata(&patch).unwrap().permissions().mode();
    fs::set_permissions(&patch, fs::Permissions::from_mode(original_mode ^ 0o011)).unwrap();
    assert_eq!(initial, fingerprint(path));
    fs::set_permissions(&patch, fs::Permissions::from_mode(original_mode ^ 0o100)).unwrap();
    assert_ne!(initial, fingerprint(path));
    fs::set_permissions(&patch, fs::Permissions::from_mode(original_mode)).unwrap();
    assert_eq!(initial, fingerprint(path));
    fs::write(&patch, "changed patch").unwrap();
    let result = cli(&["--validate", path]);
    assert_eq!(result.status.code(), Some(1));
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains("xboxctl.lock"));
    assert!(error.contains("Recipe lock is stale"));
}

#[test]
fn resolve_is_unverified_and_locked_build_requires_a_published_target() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("probe.debscript");
    fs::write(
        &path,
        "pkgname='lock-probe'\npkgver='1.0'\ntype='meta'\narch=['all']\n",
    )
    .unwrap();
    let path_arg = path.to_str().unwrap();
    let cache = temp.path().join("cache");
    let cache_arg = cache.to_str().unwrap();
    let options = [
        "--suite",
        "trixie",
        "--arch",
        "amd64",
        "--cache-dir",
        cache_arg,
        path_arg,
    ];
    let run = |mode| cli(&[&[mode][..], &options].concat());
    let resolution = run("--resolve");
    assert!(
        resolution.status.success(),
        "{}",
        String::from_utf8_lossy(&resolution.stderr)
    );
    let text = String::from_utf8(resolution.stdout).unwrap();
    let metadata: toml::Table = toml::from_str(&text).unwrap();
    assert!(metadata.get("verified").is_none());
    assert_eq!(
        metadata["target"]["trixie"]["pkgver"]["amd64"].as_str(),
        Some("1.0")
    );
    let sidecar = path.with_extension("lock");
    assert!(!sidecar.exists());
    let missing = run("--locked");
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("No recipe lock"));
    fs::write(&sidecar, text).unwrap();
    let unpublished = run("--locked");
    assert_eq!(unpublished.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unpublished.stderr).contains("Invalid recipe lock"));
    assert!(!cache.join("apt").exists());
    assert_eq!(
        cli(&["--locked", "--no-lock", path_arg]).status.code(),
        Some(2)
    );
}

#[test]
fn usage_errors_are_distinct_from_recipe_errors() {
    for args in [&["--validate"][..], &["--validate", "--unknown"]] {
        assert_eq!(cli(args).status.code(), Some(2));
    }
    let help = cli(&["--help"]);
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("The default mode builds recipes"));
    assert!(help.contains("--lintian"));
    assert!(help.contains("--metadata"));
    assert!(help.contains("--optional RECIPE:GROUP"));
    assert!(help.contains("TTL/refresh policy as builds"));
    assert!(cli(&["--version"]).status.success());
    assert_eq!(
        cli(&[
            "--suite",
            "trixie",
            "--arch",
            "amd64",
            "tests/fixtures/missing.debscript"
        ])
        .status
        .code(),
        Some(1)
    );
}

#[test]
fn optional_groups_can_be_selected_alongside_explicit_binaries() {
    let output = cli(&[
        "--plan",
        "--suite",
        "trixie",
        "--arch",
        "amd64",
        "--optional",
        "mesa:dev",
        "--optional",
        "libdrm:dev",
        "--package",
        "mesa-vulkan-drivers",
        "tests/fixtures/mesa.debscript",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Include optional groups: mesa:dev, libdrm:dev"));
    assert!(
        text.contains("extramakedepends: libdrm/libdrm-backport.debscript (automatic dev group)")
    );
    assert!(text.contains("Publish: mesa-vulkan-drivers"));
    for selector in ["mesa", "mesa:", "mesa:bad group", "mesa:dev:tests"] {
        assert_eq!(
            cli(&[
                "--plan",
                "--optional",
                selector,
                "tests/fixtures/mesa.debscript"
            ])
            .status
            .code(),
            Some(2)
        );
    }
    let output = cli(&[
        "--plan",
        "--suite",
        "trixie",
        "--arch",
        "amd64",
        "--optional",
        "mesa:missing",
        "tests/fixtures/mesa.debscript",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("unknown optional package group mesa:missing")
    );
}

#[test]
fn planning_groups_multiple_recipes_without_starting_builds() {
    let output = cli(&[
        "--plan",
        "--suite",
        "trixie",
        "--arch",
        "amd64",
        "tests/fixtures/mesa.debscript",
        "tests/fixtures/xboxctl.debscript",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.matches("Group ").count(), 1);
    assert!(text.contains("No chroot created"));
    assert!(text.contains("APT package resolution takes place during the build"));
    assert!(text.contains("venus-protocol-backport"));
    for args in [
        vec!["--plan", "--suite"],
        vec![
            "--validate",
            "--arch",
            "amd64",
            "tests/fixtures/mesa.debscript",
        ],
        vec!["--plan", "--validate", "tests/fixtures/mesa.debscript"],
    ] {
        assert_eq!(cli(&args).status.code(), Some(2));
    }
}

#[test]
fn french_locale_translates_help_errors_and_plan() {
    for (args, expected, success) in [
        (vec!["--help"], "Vérifier les recettes", true),
        (
            vec!["--validate", "tests/fixtures/mesa.debscript"],
            "mesa.debscript: valide",
            true,
        ),
        (
            vec![
                "--plan",
                "--suite",
                "trixie",
                "--arch",
                "amd64",
                "tests/fixtures/mesa.debscript",
            ],
            "Groupe 1",
            true,
        ),
        (
            vec![
                "--plan",
                "--suite",
                "bookworm",
                "--arch",
                "amd64",
                "tests/fixtures/mesa.debscript",
            ],
            "Groupe 1 — bookworm / amd64",
            true,
        ),
        (vec!["--invalid"], "option inconnue --invalid", false),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_makedebpkg"))
            .args(args)
            .env("LC_ALL", "fr_FR.UTF-8")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env(
                "XDG_CONFIG_HOME",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/no-config"),
            )
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn english_fallback_and_locale_precedence_are_applied() {
    for (all, messages, lang, expected) in [
        ("C", "fr_FR.UTF-8", "fr_FR.UTF-8", "Validate recipes"),
        ("", "fr_CA.UTF-8", "en_US.UTF-8", "Vérifier les recettes"),
        ("", "", "fr_FR.UTF-8", "Vérifier les recettes"),
        ("de_DE.UTF-8", "", "", "Validate recipes"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_makedebpkg"))
            .arg("--help")
            .env("LC_ALL", all)
            .env("LC_MESSAGES", messages)
            .env("LANG", lang)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    }
}

#[test]
fn planning_loads_configuration_and_has_no_cache_write_side_effects() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    let cache = directory.path().join("persistent-cache");
    std::fs::write(
        &path,
        format!(
            "suite = 'bookworm'\narch = ['amd64']\ncache_ttl_hours = 12\ncache_dir = {:?}",
            cache.to_str().unwrap()
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_makedebpkg"))
        .args(["--plan", "--refresh", "--config"])
        .arg(&path)
        .arg("tests/fixtures/it87-dkms.debscript")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("bookworm / amd64"), "{text}");
    assert!(text.contains("validity 12 h / forced refresh yes"));
    assert!(!cache.exists());
}

#[test]
fn package_selection_is_validated_without_downloads_or_cache_creation() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let output = Command::new(env!("CARGO_BIN_EXE_makedebpkg"))
        .args([
            "--plan",
            "--suite",
            "trixie",
            "--arch",
            "amd64",
            "--package",
            "debstall-sh",
            "--package",
            "makedebpkg",
            "--cache-dir",
        ])
        .arg(&cache)
        .arg("tests/fixtures/debstall-sh.debscript")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("LC_ALL", "C")
        .env("XDG_CONFIG_HOME", directory.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Publish: debstall-sh, makedebpkg"));
    assert!(!cache.exists());
    let output = cli(&[
        "--plan",
        "--suite",
        "trixie",
        "--arch",
        "amd64",
        "--package",
        "unknown",
        "tests/fixtures/debstall-sh.debscript",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not declared"));
    assert_eq!(cli(&["--package"]).status.code(), Some(2));
    assert_eq!(
        cli(&[
            "--validate",
            "--package",
            "debstall-sh",
            "tests/fixtures/debstall-sh.debscript"
        ])
        .status
        .code(),
        Some(2)
    );
}
