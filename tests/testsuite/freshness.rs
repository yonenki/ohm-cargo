//! Tests for fingerprinting (rebuild detection).
//!
//! This is for general rebuild detection,
//! including config, manifest, and cli inputs.
//!
//! For source change detection, see [`freshness_mtime`] and [`freshness_checksum`].

use std::ffi::OsStr;
use std::fs;
use std::io::prelude::*;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{
    basic_lib_manifest, basic_manifest, is_coarse_mtime, paths, project, rustc_host,
    rustc_host_env, sleep_ms, str,
};
use filetime::FileTime;

use super::death;

#[cargo_test(
    requires = "clippy-driver",
    reason = "exercises Clippy configuration discovery"
)]
fn new_clippy_config_invalidates_a_fresh_check() {
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers = ['member']\nresolver = '2'\n",
        )
        .file("member/Cargo.toml", &basic_lib_manifest("member"))
        .file("settings/.keep", "")
        .file(
            "member/src/lib.rs",
            "pub fn f(a: u8, b: u8, c: u8, d: u8) -> u8 { a ^ b ^ c ^ d }",
        )
        .build();
    let driver = PathBuf::from(paths::sysroot())
        .join("bin/clippy-driver")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let check = || {
        let mut cmd = p.cargo("check -p member --lib");
        cmd.env("RUSTC_WORKSPACE_WRAPPER", &driver)
            .env("CLIPPY_CONF_DIR", "settings")
            .env(
                "CLIPPY_ARGS",
                "-Dclippy::too_many_arguments__CLIPPY_HACKERY__",
            );
        cmd
    };

    check().run();
    p.change_file("settings/clippy.toml", "too-many-arguments-threshold = 3");
    check()
        .with_status(101)
        .with_stderr_contains("[..]too many arguments[..]")
        .run();
    p.change_file("settings/.clippy.toml", "too-many-arguments-threshold = 5");
    check().run();
}

#[cargo_test]
fn shared_build_directory_distinguishes_workspace_sources() {
    let shared = paths::root().join("shared");
    let [first, second] = ["first", "second"].map(|name| {
        project()
            .at(name)
            .file("Cargo.toml", &basic_manifest("demo", "0.1.0"))
            .file(
                "build.rs",
                r#"
                    fn main() {
                        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                        let output = out.join("name");
                        if !output.exists() {
                            std::fs::copy("name", output).unwrap();
                        }
                    }
                "#,
            )
            .file("name", name)
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", include_str!(concat!(env!("OUT_DIR"), "/name"))); }"#,
            )
            .build()
    });
    #[cfg(unix)]
    {
        fs::create_dir(&shared).unwrap();
        for project in [&first, &second] {
            project.symlink(&shared, "build-cache");
        }
    }
    for (project, expected) in [(&first, "first"), (&second, "second"), (&first, "first")] {
        #[cfg(unix)]
        let shared = project.root().join("build-cache");
        project
            .cargo("-Zohm-defaults=no run --quiet")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_BUILD_BUILD_DIR", &shared)
            .env("CARGO_TARGET_DIR", project.root().join("target"))
            .with_stdout_data(format!("{expected}\n"))
            .run();
    }
    second
        .process(&second.bin("demo"))
        .with_stdout_data("second\n")
        .run();
    assert!(shared.join("debug/build").is_dir());
}

#[cargo_test(nightly, reason = "requires -Zchecksum-hash-algorithm")]
fn checksum_build_compatible_with_mtime_build() {
    let p = project()
        .file("src/main.rs", "mod a; fn main() {}")
        .file("src/a.rs", "")
        .build();

    p.cargo("check")
        .env("CARGO_BUILD_FINGERPRINT", "content")
        .arg("-Zchecksum-freshness")
        .masquerade_as_nightly_cargo(&["checksum-freshness"])
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("check")
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("check")
        .env("CARGO_BUILD_FINGERPRINT", "content")
        .arg("-Zchecksum-freshness")
        .masquerade_as_nightly_cargo(&["checksum-freshness"])
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("check")
        .with_stderr_data(str![[r#"
[CHECKING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn changing_lib_features_caches_targets() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                authors = []
                version = "0.0.1"
                edition = "2015"

                [features]
                foo = []
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build --features foo")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    /* Targets should be cached from the first build */

    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build --features foo")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn changing_profiles_caches_targets() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                authors = []
                version = "0.0.1"
                edition = "2015"

                [profile.dev]
                panic = "abort"
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("test")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `test` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] unittests src/lib.rs (target/debug/build/foo/[HASH]/out/foo-[HASH][EXE])
[DOCTEST] foo

"#]])
        .run();

    /* Targets should be cached from the first build */

    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("test foo")
        .with_stderr_data(str![[r#"
[FINISHED] `test` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] unittests src/lib.rs (target/debug/build/foo/[HASH]/out/foo-[HASH][EXE])

"#]])
        .run();
}

#[cargo_test]
fn changing_bin_paths_common_target_features_caches_targets() {
    // Make sure dep_cache crate is built once per feature
    let p = project()
        .no_manifest()
        .file(
            ".cargo/config.toml",
            r#"
                [build]
                target-dir = "./target"
            "#,
        )
        .file(
            "dep_crate/Cargo.toml",
            r#"
                [package]
                name    = "dep_crate"
                version = "0.0.1"
                edition = "2015"
                authors = []

                [features]
                ftest  = []
            "#,
        )
        .file(
            "dep_crate/src/lib.rs",
            r#"
                #[cfg(feature = "ftest")]
                pub fn yo() {
                    println!("ftest on")
                }
                #[cfg(not(feature = "ftest"))]
                pub fn yo() {
                    println!("ftest off")
                }
            "#,
        )
        .file(
            "a/Cargo.toml",
            r#"
                [package]
                name    = "a"
                version = "0.0.1"
                edition = "2015"
                authors = []

                [dependencies]
                dep_crate = {path = "../dep_crate", features = []}
            "#,
        )
        .file("a/src/lib.rs", "")
        .file(
            "a/src/main.rs",
            r#"
                extern crate dep_crate;
                use dep_crate::yo;
                fn main() {
                    yo();
                }
            "#,
        )
        .file(
            "b/Cargo.toml",
            r#"
                [package]
                name    = "b"
                version = "0.0.1"
                edition = "2015"
                authors = []

                [dependencies]
                dep_crate = {path = "../dep_crate", features = ["ftest"]}
            "#,
        )
        .file("b/src/lib.rs", "")
        .file(
            "b/src/main.rs",
            r#"
                extern crate dep_crate;
                use dep_crate::yo;
                fn main() {
                    yo();
                }
            "#,
        )
        .build();

    /* Build and rebuild a/. Ensure dep_crate only builds once */
    p.cargo("run")
        .cwd("a")
        .with_stdout_data(str![[r#"
ftest off

"#]])
        .with_stderr_data(str![[r#"
[LOCKING] 1 package to highest compatible version
[COMPILING] dep_crate v0.0.1 ([ROOT]/foo/dep_crate)
[COMPILING] a v0.0.1 ([ROOT]/foo/a)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `[ROOT]/foo/./target/debug/a[EXE]`

"#]])
        .run();
    p.cargo("clean -p a").cwd("a").run();
    p.cargo("run")
        .cwd("a")
        .with_stdout_data(str![[r#"
ftest off

"#]])
        .with_stderr_data(str![[r#"
[COMPILING] a v0.0.1 ([ROOT]/foo/a)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `[ROOT]/foo/./target/debug/a[EXE]`

"#]])
        .run();

    /* Build and rebuild b/. Ensure dep_crate only builds once */
    p.cargo("run")
        .cwd("b")
        .with_stdout_data(str![[r#"
ftest on

"#]])
        .with_stderr_data(str![[r#"
[LOCKING] 1 package to highest compatible version
[COMPILING] dep_crate v0.0.1 ([ROOT]/foo/dep_crate)
[COMPILING] b v0.0.1 ([ROOT]/foo/b)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `[ROOT]/foo/./target/debug/b[EXE]`

"#]])
        .run();
    p.cargo("clean -p b").cwd("b").run();
    p.cargo("run")
        .cwd("b")
        .with_stdout_data(str![[r#"
ftest on

"#]])
        .with_stderr_data(str![[r#"
[COMPILING] b v0.0.1 ([ROOT]/foo/b)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `[ROOT]/foo/./target/debug/b[EXE]`

"#]])
        .run();

    /* Build a/ package again. If we cache different feature dep builds correctly,
     * this should not cause a rebuild of dep_crate */
    p.cargo("clean -p a").cwd("a").run();
    p.cargo("run")
        .cwd("a")
        .with_stdout_data(str![[r#"
ftest off

"#]])
        .with_stderr_data(str![[r#"
[COMPILING] a v0.0.1 ([ROOT]/foo/a)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `[ROOT]/foo/./target/debug/a[EXE]`

"#]])
        .run();

    /* Build b/ package again. If we cache different feature dep builds correctly,
     * this should not cause a rebuild */
    p.cargo("clean -p b").cwd("b").run();
    p.cargo("run")
        .cwd("b")
        .with_stdout_data(str![[r#"
ftest on

"#]])
        .with_stderr_data(str![[r#"
[COMPILING] b v0.0.1 ([ROOT]/foo/b)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `[ROOT]/foo/./target/debug/b[EXE]`

"#]])
        .run();
}

#[cargo_test]
fn changing_bin_features_caches_targets() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                authors = []
                version = "0.0.1"
                edition = "2015"

                [features]
                foo = []
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    let msg = if cfg!(feature = "foo") { "feature on" } else { "feature off" };
                    println!("{}", msg);
                }
            "#,
        )
        .build();

    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.rename_run("foo", "off1")
        .with_stdout_data(str![[r#"
feature off

"#]])
        .run();

    p.cargo("build --features foo")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.rename_run("foo", "on1")
        .with_stdout_data(str![[r#"
feature on

"#]])
        .run();

    /* Targets should be cached from the first build */
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.rename_run("foo", "off2")
        .with_stdout_data(str![[r#"
feature off

"#]])
        .run();

    p.cargo("build --features foo -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.rename_run("foo", "on2")
        .with_stdout_data(str![[r#"
feature on

"#]])
        .run();
}

#[cargo_test]
fn no_rebuild_transitive_target_deps() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"
                authors = []

                [dependencies]
                a = { path = "a" }
                [dev-dependencies]
                b = { path = "b" }

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/lib.rs", "")
        .file("tests/foo.rs", "")
        .file(
            "a/Cargo.toml",
            r#"
                [package]
                name = "a"
                version = "0.0.1"
                edition = "2015"
                authors = []

                [target.foo.dependencies]
                c = { path = "../c" }
            "#,
        )
        .file("a/src/lib.rs", "")
        .file(
            "b/Cargo.toml",
            r#"
                [package]
                name = "b"
                version = "0.0.1"
                edition = "2015"
                authors = []

                [dependencies]
                c = { path = "../c" }
            "#,
        )
        .file("b/src/lib.rs", "")
        .file("c/Cargo.toml", &basic_manifest("c", "0.0.1"))
        .file("c/src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("test --no-run")
        .with_stderr_data(str![[r#"
[COMPILING] c v0.0.1 ([ROOT]/foo/c)
[COMPILING] b v0.0.1 ([ROOT]/foo/b)
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `test` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[EXECUTABLE] unittests src/lib.rs (target/debug/build/foo/[HASH]/out/foo-[HASH][EXE])
[EXECUTABLE] tests/foo.rs (target/debug/build/foo/[HASH]/out/foo-[HASH][EXE])

"#]])
        .run();
}

#[cargo_test]
fn rerun_if_changed_in_dep() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"
                authors = []

                [dependencies]
                a = { path = "a" }

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/lib.rs", "")
        .file(
            "a/Cargo.toml",
            r#"
                [package]
                name = "a"
                version = "0.0.1"
                edition = "2015"
                authors = []
                build = "build.rs"
            "#,
        )
        .file(
            "a/build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-changed=build.rs");
                }
            "#,
        )
        .file("a/src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn same_build_dir_cached_packages() {
    let p = project()
        .no_manifest()
        .file(
            "a1/Cargo.toml",
            r#"
                [package]
                name = "a1"
                version = "0.0.1"
                edition = "2015"
                authors = []
                [dependencies]
                b = { path = "../b" }

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("a1/src/lib.rs", "")
        .file(
            "a2/Cargo.toml",
            r#"
                [package]
                name = "a2"
                version = "0.0.1"
                edition = "2015"
                authors = []
                [dependencies]
                b = { path = "../b" }

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("a2/src/lib.rs", "")
        .file(
            "b/Cargo.toml",
            r#"
                [package]
                name = "b"
                version = "0.0.1"
                edition = "2015"
                authors = []
                [dependencies]
                c = { path = "../c" }
            "#,
        )
        .file("b/src/lib.rs", "")
        .file(
            "c/Cargo.toml",
            r#"
                [package]
                name = "c"
                version = "0.0.1"
                edition = "2015"
                authors = []
                [dependencies]
                d = { path = "../d" }
            "#,
        )
        .file("c/src/lib.rs", "")
        .file("d/Cargo.toml", &basic_manifest("d", "0.0.1"))
        .file("d/src/lib.rs", "")
        .file(
            ".cargo/config.toml",
            r#"
                [build]
                target-dir = "./target"
            "#,
        )
        .build();

    p.cargo("build")
        .cwd("a1")
        .with_stderr_data(str![[r#"
[LOCKING] 3 packages to highest compatible versions
[COMPILING] d v0.0.1 ([ROOT]/foo/d)
[COMPILING] c v0.0.1 ([ROOT]/foo/c)
[COMPILING] b v0.0.1 ([ROOT]/foo/b)
[COMPILING] a1 v0.0.1 ([ROOT]/foo/a1)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build")
        .cwd("a2")
        .with_stderr_data(str![[r#"
[LOCKING] 3 packages to highest compatible versions
[COMPILING] a2 v0.0.1 ([ROOT]/foo/a2)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn rebuild_if_environment_changes() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                description = "old desc"
                version = "0.0.1"
                edition = "2015"
                authors = []
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    println!("{}", env!("CARGO_PKG_DESCRIPTION"));
                }
            "#,
        )
        .build();

    p.cargo("run")
        .with_stdout_data(str![[r#"
old desc

"#]])
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();

    p.change_file(
        "Cargo.toml",
        r#"
            [package]
            name = "foo"
            description = "new desc"
            version = "0.0.1"
            edition = "2015"
            authors = []
        "#,
    );

    p.cargo("run -v")
        .env("CARGO_PKG_DESCRIPTION", "old desc")
        .with_stdout_data(str![[r#"
new desc

"#]])
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the environment variable CARGO_PKG_DESCRIPTION changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo[EXE]`

"#]])
        .run();
}

#[cargo_test]
fn unused_optional_dep() {
    Package::new("registry1", "0.1.0").publish();
    Package::new("registry2", "0.1.0").publish();
    Package::new("registry3", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "p"
                authors = []
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = { path = "bar" }
                baz = { path = "baz" }
                registry1 = "*"

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/lib.rs", "")
        .file(
            "bar/Cargo.toml",
            r#"
                [package]
                name = "bar"
                version = "0.1.1"
                edition = "2015"
                authors = []

                [dev-dependencies]
                registry2 = "*"
            "#,
        )
        .file("bar/src/lib.rs", "")
        .file(
            "baz/Cargo.toml",
            r#"
                [package]
                name = "baz"
                version = "0.1.1"
                edition = "2015"
                authors = []

                [dependencies]
                registry3 = { version = "*", optional = true }
            "#,
        )
        .file("baz/src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn path_dev_dep_registry_updates() {
    Package::new("registry1", "0.1.0").publish();
    Package::new("registry2", "0.1.0").publish();

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "p"
                authors = []
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = { path = "bar" }

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/lib.rs", "")
        .file(
            "bar/Cargo.toml",
            r#"
                [package]
                name = "bar"
                version = "0.1.1"
                edition = "2015"
                authors = []

                [dependencies]
                registry1 = "*"

                [dev-dependencies]
                baz = { path = "../baz"}
            "#,
        )
        .file("bar/src/lib.rs", "")
        .file(
            "baz/Cargo.toml",
            r#"
                [package]
                name = "baz"
                version = "0.1.1"
                edition = "2015"
                authors = []

                [dependencies]
                registry2 = "*"
            "#,
        )
        .file("baz/src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn change_panic_mode() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ['bar', 'baz']
                [profile.dev]
                panic = 'abort'
            "#,
        )
        .file("src/lib.rs", "")
        .file("bar/Cargo.toml", &basic_manifest("bar", "0.1.1"))
        .file("bar/src/lib.rs", "")
        .file(
            "baz/Cargo.toml",
            r#"
                [package]
                name = "baz"
                version = "0.1.1"
                edition = "2015"
                authors = []

                [lib]
                proc-macro = true

                [dependencies]
                bar = { path = '../bar' }
            "#,
        )
        .file("baz/src/lib.rs", "extern crate bar;")
        .build();

    p.cargo("build -p bar").run();
    p.cargo("build -p baz").run();
}

#[cargo_test]
fn dont_rebuild_based_on_plugins() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "bar"
                version = "0.1.1"
                edition = "2015"

                [workspace]
                members = ['baz']

                [dependencies]
                proc-macro-thing = { path = 'proc-macro-thing' }

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/lib.rs", "")
        .file(
            "proc-macro-thing/Cargo.toml",
            r#"
                [package]
                name = "proc-macro-thing"
                version = "0.1.1"
                edition = "2015"

                [lib]
                proc-macro = true

                [dependencies]
                qux = { path = '../qux' }
            "#,
        )
        .file("proc-macro-thing/src/lib.rs", "")
        .file(
            "baz/Cargo.toml",
            r#"
                [package]
                name = "baz"
                version = "0.1.1"
                edition = "2015"

                [dependencies]
                qux = { path = '../qux' }
            "#,
        )
        .file("baz/src/main.rs", "fn main() {}")
        .file("qux/Cargo.toml", &basic_manifest("qux", "0.1.1"))
        .file("qux/src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("build -p baz").run();
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build -p bar")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn reuse_workspace_lib() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "bar"
                version = "0.1.1"
                edition = "2015"

                [workspace]

                [dependencies]
                baz = { path = 'baz' }
            "#,
        )
        .file("src/lib.rs", "")
        .file("baz/Cargo.toml", &basic_manifest("baz", "0.1.1"))
        .file("baz/src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("test -p baz -v --no-run")
        .with_stderr_data(str![[r#"
[COMPILING] baz v0.1.1 ([ROOT]/foo/baz)
[RUNNING] `rustc --crate-name baz [..]
[FINISHED] `test` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[EXECUTABLE] `[ROOT]/foo/target/debug/build/baz/[HASH]/out/baz-[HASH][EXE]`

"#]])
        .run();
}

#[cargo_test]
fn reuse_shared_build_dep() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"

                [dependencies]
                shared = {path = "shared"}

                [workspace]
                members = ["shared", "bar"]

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/main.rs", "fn main() {}")
        .file("shared/Cargo.toml", &basic_manifest("shared", "0.0.1"))
        .file("shared/src/lib.rs", "")
        .file(
            "bar/Cargo.toml",
            r#"
                [package]
                name = "bar"
                version = "0.0.1"
                edition = "2015"

                [build-dependencies]
                shared = { path = "../shared" }
            "#,
        )
        .file("bar/src/lib.rs", "")
        .file("bar/build.rs", "fn main() {}")
        .build();

    p.cargo("build --workspace").run();
    // This should not recompile!
    p.cargo("build -p foo -v")
        .with_stderr_data(str![[r#"
[FRESH] shared v0.0.1 ([ROOT]/foo/shared)
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn changing_rustflags_is_cached() {
    let p = project().file("src/lib.rs", "").build();

    // This isn't ever cached, we always have to recompile
    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build -v")
        .env("RUSTFLAGS", "-C linker=cc")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build -v")
        .env("RUSTFLAGS", "-C linker=cc")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn changing_rustc_extra_flags_is_cached() {
    let p = project().file("src/lib.rs", "").build();

    // This isn't ever cached, we always have to recompile
    p.cargo("rustc")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("rustc -v -- -C linker=cc")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("rustc -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("rustc -v -- -C linker=cc")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn reuse_panic_build_dep_test() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"

                [build-dependencies]
                bar = { path = "bar" }

                [dev-dependencies]
                bar = { path = "bar" }

                [profile.dev]
                panic = "abort"

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/lib.rs", "")
        .file("build.rs", "fn main() {}")
        .file("bar/Cargo.toml", &basic_manifest("bar", "0.0.1"))
        .file("bar/src/lib.rs", "")
        .build();

    // Check that `bar` is not built twice. It is only needed once (without `panic`).
    p.cargo("test --lib --no-run -v")
        .with_stderr_data(str![[r#"
[LOCKING] 1 package to highest compatible version
[COMPILING] bar v0.0.1 ([ROOT]/foo/bar)
[RUNNING] `rustc --crate-name bar [..]
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `rustc --crate-name build_script_build [..]
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc --crate-name foo [..] src/lib.rs [..]--test[..]
[FINISHED] `test` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[EXECUTABLE] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/foo-[HASH][EXE]`

"#]])
        .run();
}

#[cargo_test]
fn reuse_panic_pm() {
    // foo(panic) -> bar(panic)
    // somepm(nopanic) -> bar(nopanic)
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"

                [dependencies]
                bar = { path = "bar" }
                somepm = { path = "somepm" }

                [profile.dev]
                panic = "abort"

                [lints.cargo]
                default = "allow"
            "#,
        )
        .file("src/lib.rs", "extern crate bar;")
        .file("bar/Cargo.toml", &basic_manifest("bar", "0.0.1"))
        .file("bar/src/lib.rs", "")
        .file(
            "somepm/Cargo.toml",
            r#"
                [package]
                name = "somepm"
                version = "0.0.1"
                edition = "2015"

                [lib]
                proc-macro = true

                [dependencies]
                bar = { path = "../bar" }
            "#,
        )
        .file("somepm/src/lib.rs", "extern crate bar;")
        .build();

    // bar is built once without panic (for proc-macro) and once with (for the
    // normal dependency).
    p.cargo("build -v")
        .with_stderr_data(
            str![[r#"
[LOCKING] 2 packages to highest compatible versions
[COMPILING] bar v0.0.1 ([ROOT]/foo/bar)
[RUNNING] `rustc --crate-name bar [..] -C panic=abort [..]
[RUNNING] `rustc --crate-name bar [..]
[COMPILING] somepm v0.0.1 ([ROOT]/foo/somepm)
[RUNNING] `rustc --crate-name somepm [..]
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `rustc --crate-name foo [..] -C panic=abort [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
}

#[cargo_test]
fn metadata_change_invalidates() {
    // (key, value, value-updated, env-var-name)
    let scenarios = [
        (
            "description",
            r#""foo""#,
            r#""foo_updated""#,
            "CARGO_PKG_DESCRIPTION",
        ),
        (
            "homepage",
            r#""foo""#,
            r#""foo_updated""#,
            "CARGO_PKG_HOMEPAGE",
        ),
        (
            "repository",
            r#""foo""#,
            r#""foo_updated""#,
            "CARGO_PKG_REPOSITORY",
        ),
        (
            "license",
            r#""foo""#,
            r#""foo_updated""#,
            "CARGO_PKG_LICENSE",
        ),
        (
            "license-file",
            r#""foo""#,
            r#""foo_updated""#,
            "CARGO_PKG_LICENSE_FILE",
        ),
        (
            "authors",
            r#"["foo"]"#,
            r#"["foo_updated"]"#,
            "CARGO_PKG_AUTHORS",
        ),
        (
            "rust-version",
            r#""1.0.0""#,
            r#""1.0.1""#,
            "CARGO_PKG_RUST_VERSION",
        ),
        ("readme", r#""foo""#, r#""foo_updated""#, "CARGO_PKG_README"),
    ];
    let base_cargo_toml = r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"
                "#;

    let p = project().build();
    for (key, value, value_updated, env_var) in scenarios {
        p.change_file("Cargo.toml", base_cargo_toml);
        p.change_file(
            "src/main.rs",
            &format!(
                r#"
            fn main() {{
                let output = env!("{env_var}");
                println!("{{output}}");
            }}
            "#
            ),
        );

        // Compile the first time
        p.cargo("build").run();

        // Update the manifest, rebuild, and verify the build was invalided
        p.change_file("Cargo.toml", &format!("{base_cargo_toml}\n{key} = {value}"));
        p.cargo("build -v")
            .with_stderr_data(format!(
                r#"[DIRTY] foo v0.1.0 ([ROOT]/foo): the environment variable {env_var} changed
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
"#
            ))
            .run();

        // Remove references to the metadata and rebuild
        p.change_file(
            "src/main.rs",
            r#"
            fn main() {
                println!("foo");
            }
            "#,
        );
        p.cargo("build").run();

        // Update the manifest value and verify the build is NOT invalidated.
        p.change_file(
            "Cargo.toml",
            &format!("{base_cargo_toml}\n{key} = {value_updated}"),
        );

        p.cargo("build -v")
            .with_stderr_data(str![[r#"
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
            .run();
    }
}

#[cargo_test]
fn edition_change_invalidates() {
    const MANIFEST: &str = r#"
        [package]
        name = "foo"
        version = "0.1.0"
    "#;
    let p = project()
        .file("Cargo.toml", MANIFEST)
        .file("src/lib.rs", "")
        .build();
    p.cargo("build").run();
    p.change_file("Cargo.toml", &format!("{}edition = \"2018\"", MANIFEST));
    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.change_file(
        "Cargo.toml",
        &format!(
            r#"{}edition = "2018"
            [lib]
            edition = "2015"
            "#,
            MANIFEST
        ),
    );
    p.cargo("build")
        .with_stderr_data(str![[r#"
[WARNING] Cargo.toml: `edition` is set on library `foo` which is deprecated
[WARNING] `foo` (manifest) generated 1 warning
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[WARNING] Cargo.toml: `edition` is set on library `foo` which is deprecated
[WARNING] `foo` (manifest) generated 1 warning
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    assert_eq!(
        p.glob("target/debug/build/foo/*/out/libfoo-*.rlib").count(),
        1
    );
}

#[cargo_test]
fn rerun_if_changes() {
    let p = project()
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=FOO");
                    if std::env::var("FOO").is_ok() {
                        println!("cargo::rerun-if-env-changed=BAR");
                    }
                }
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build -v")
        .env("FOO", "1")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the env variable FOO changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build")
        .env("FOO", "1")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build -v")
        .env("FOO", "1")
        .env("BAR", "1")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the env variable BAR changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build")
        .env("FOO", "1")
        .env("BAR", "1")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build -v")
        .env("BAR", "2")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the env variable FOO changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build")
        .env("BAR", "2")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn channel_shares_filenames() {
    // Test that different "nightly" releases use the same output filename.

    // Create separate rustc binaries to emulate running different toolchains.
    let nightly1 = format!(
        "\
rustc 1.44.0-nightly (38114ff16 2020-03-21)
binary: rustc
commit-hash: 38114ff16e7856f98b2b4be7ab4cd29b38bed59a
commit-date: 2020-03-21
host: {}
release: 1.44.0-nightly
LLVM version: 9.0
",
        rustc_host()
    );

    let nightly2 = format!(
        "\
rustc 1.44.0-nightly (a5b09d354 2020-03-31)
binary: rustc
commit-hash: a5b09d35473615e7142f5570f5c5fad0caf68bd2
commit-date: 2020-03-31
host: {}
release: 1.44.0-nightly
LLVM version: 9.0
",
        rustc_host()
    );

    let beta1 = format!(
        "\
rustc 1.43.0-beta.3 (4c587bbda 2020-03-25)
binary: rustc
commit-hash: 4c587bbda04ab55aaf56feab11dfdfe387a85d7a
commit-date: 2020-03-25
host: {}
release: 1.43.0-beta.3
LLVM version: 9.0
",
        rustc_host()
    );

    let beta2 = format!(
        "\
rustc 1.42.0-beta.5 (4e1c5f0e9 2020-02-28)
binary: rustc
commit-hash: 4e1c5f0e9769a588b91c977e3d81e140209ef3a2
commit-date: 2020-02-28
host: {}
release: 1.42.0-beta.5
LLVM version: 9.0
",
        rustc_host()
    );

    let stable1 = format!(
        "\
rustc 1.42.0 (b8cedc004 2020-03-09)
binary: rustc
commit-hash: b8cedc00407a4c56a3bda1ed605c6fc166655447
commit-date: 2020-03-09
host: {}
release: 1.42.0
LLVM version: 9.0
",
        rustc_host()
    );

    let stable2 = format!(
        "\
rustc 1.41.1 (f3e1a954d 2020-02-24)
binary: rustc
commit-hash: f3e1a954d2ead4e2fc197c7da7d71e6c61bad196
commit-date: 2020-02-24
host: {}
release: 1.41.1
LLVM version: 9.0
",
        rustc_host()
    );

    let compiler = project()
        .at("compiler")
        .file("Cargo.toml", &basic_manifest("compiler", "0.1.0"))
        .file(
            "src/main.rs",
            r#"
            fn main() {
                if std::env::args_os().any(|a| a == "-vV") {
                    print!("{}", env!("FUNKY_VERSION_TEST"));
                    return;
                }
                let mut cmd = std::process::Command::new("rustc");
                cmd.args(std::env::args_os().skip(1));
                assert!(cmd.status().unwrap().success());
            }
            "#,
        )
        .build();

    let makeit = |version, vv| {
        // Force a rebuild.
        compiler.target_debug_dir().join("deps").rm_rf();
        compiler.cargo("build").env("FUNKY_VERSION_TEST", vv).run();
        fs::rename(compiler.bin("compiler"), compiler.bin(version)).unwrap();
    };
    makeit("nightly1", nightly1);
    makeit("nightly2", nightly2);
    makeit("beta1", beta1);
    makeit("beta2", beta2);
    makeit("stable1", stable1);
    makeit("stable2", stable2);

    // Run `cargo check` with different rustc versions to observe its behavior.
    let p = project().file("src/lib.rs", "").build();

    // Runs `cargo check` and returns the rmeta filename created.
    // Checks that the freshness matches the given value.
    let check = |version, fresh| -> String {
        let output = p
            .cargo("check --message-format=json")
            .env("RUSTC", compiler.bin(version))
            .run();
        // Collect the filenames generated.
        let mut artifacts: Vec<_> = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                if value["reason"].as_str().unwrap() == "compiler-artifact" {
                    assert_eq!(value["fresh"].as_bool().unwrap(), fresh);
                    let filenames = value["filenames"].as_array().unwrap();
                    assert_eq!(filenames.len(), 1);
                    Some(filenames[0].to_string())
                } else {
                    None
                }
            })
            .collect();
        // Should only generate one rmeta file.
        assert_eq!(artifacts.len(), 1);
        artifacts.pop().unwrap()
    };

    let nightly1_name = check("nightly1", false);
    assert_eq!(check("nightly1", true), nightly1_name);
    assert_eq!(check("nightly2", false), nightly1_name); // same as before
    assert_eq!(check("nightly2", true), nightly1_name);
    // Should rebuild going back to nightly1.
    assert_eq!(check("nightly1", false), nightly1_name);

    let beta1_name = check("beta1", false);
    assert_ne!(beta1_name, nightly1_name);
    assert_eq!(check("beta1", true), beta1_name);
    assert_eq!(check("beta2", false), beta1_name); // same as before
    assert_eq!(check("beta2", true), beta1_name);
    // Should rebuild going back to beta1.
    assert_eq!(check("beta1", false), beta1_name);

    let stable1_name = check("stable1", false);
    assert_ne!(stable1_name, nightly1_name);
    assert_ne!(stable1_name, beta1_name);
    let stable2_name = check("stable2", false);
    assert_ne!(stable1_name, stable2_name);
    // Check everything is fresh.
    assert_eq!(check("stable1", true), stable1_name);
    assert_eq!(check("stable2", true), stable2_name);
    assert_eq!(check("beta1", true), beta1_name);
    assert_eq!(check("nightly1", true), nightly1_name);
}

#[cargo_test]
fn linking_interrupted() {
    // Interrupt during the linking phase shouldn't leave test executable as "fresh".

    // This is used to detect when linking starts, then to pause the linker so
    // that the test can kill cargo.
    let link_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let link_addr = link_listener.local_addr().unwrap();

    // This is used to detect when rustc exits.
    let rustc_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let rustc_addr = rustc_listener.local_addr().unwrap();

    // Create a linker that we can interrupt.
    let linker = project()
        .at("linker")
        .file("Cargo.toml", &basic_manifest("linker", "1.0.0"))
        .file(
            "src/main.rs",
            &r#"
            fn main() {
                // Figure out the output filename.
                let output = match std::env::args().find(|a| a.starts_with("/OUT:")) {
                    Some(s) => s[5..].to_string(),
                    None => {
                        let mut args = std::env::args();
                        loop {
                            if args.next().unwrap() == "-o" {
                                break;
                            }
                        }
                        args.next().unwrap()
                    }
                };
                std::fs::remove_file(&output).unwrap();
                std::fs::write(&output, "").unwrap();
                // Tell the test that we are ready to be interrupted.
                let mut socket = std::net::TcpStream::connect("__ADDR__").unwrap();
                // Wait for the test to kill us.
                std::thread::sleep(std::time::Duration::new(60, 0));
            }
            "#
            .replace("__ADDR__", &link_addr.to_string()),
        )
        .build();
    linker.cargo("build").run();

    // Create a wrapper around rustc that will tell us when rustc is finished.
    let rustc = project()
        .at("rustc-waiter")
        .file("Cargo.toml", &basic_manifest("rustc-waiter", "1.0.0"))
        .file(
            "src/main.rs",
            &r#"
            fn main() {
                let mut conn = None;
                // Check for a normal build (not -vV or --print).
                if std::env::args().any(|arg| arg == "t1") {
                    // Tell the test that rustc has started.
                    conn = Some(std::net::TcpStream::connect("__ADDR__").unwrap());
                }
                let status = std::process::Command::new("rustc")
                    .args(std::env::args().skip(1))
                    .status()
                    .expect("rustc to run");
                std::process::exit(status.code().unwrap_or(1));
            }
            "#
            .replace("__ADDR__", &rustc_addr.to_string()),
        )
        .build();
    rustc.cargo("build").run();

    // Build it once so that the fingerprint gets saved to disk.
    let p = project()
        .file("src/lib.rs", "")
        .file("tests/t1.rs", "")
        .build();
    p.cargo("test --test t1 --no-run").run();

    // Make a change, start a build, then interrupt it.
    p.change_file("src/lib.rs", "// modified");
    let linker_env = format!("CARGO_TARGET_{}_LINKER", rustc_host_env());
    // NOTE: This assumes that the paths to the linker or rustc are not in the
    // fingerprint. But maybe they should be?
    let mut cmd = p
        .cargo("test --test t1 --no-run")
        .env(&linker_env, linker.bin("linker"))
        .env("RUSTC", rustc.bin("rustc-waiter"))
        .build_command();
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("__CARGO_TEST_SETSID_PLEASE_DONT_USE_ELSEWHERE", "1")
        .spawn()
        .unwrap();
    // Wait for rustc to start.
    let mut rustc_conn = rustc_listener.accept().unwrap().0;
    // Wait for linking to start.
    drop(link_listener.accept().unwrap());

    // Interrupt the child.
    death::ctrl_c(&mut child);
    assert!(!child.wait().unwrap().success());
    // Wait for rustc to exit. If we don't wait, then the command below could
    // start while rustc is still being torn down.
    let mut buf = [0];
    drop(rustc_conn.read_exact(&mut buf));

    // Build again, shouldn't be fresh.
    p.cargo("test --test t1 -v")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the config settings changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `rustc --crate-name foo [..]
[RUNNING] `rustc --crate-name t1 [..]
[FINISHED] `test` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/t1-[HASH][EXE]`

"#]])
        .run();
}

#[cargo_test]
#[cfg_attr(
    not(all(target_arch = "x86_64", target_os = "windows", target_env = "msvc")),
    ignore
)]
fn lld_is_fresh() {
    // Check for bug when using lld linker that it remains fresh with dylib.
    let p = project()
        .file(
            ".cargo/config.toml",
            r#"
                [target.x86_64-pc-windows-msvc]
                linker = "rust-lld"
            "#,
        )
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [lib]
                crate-type = ["dylib"]
            "#,
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("build").run();
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn build_script_tracks_non_unicode_environment_values() {
    use std::os::unix::ffi::OsStrExt;

    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("SEEN")); }"#,
        )
        .file(
            "build.rs",
            r#"
            use std::os::unix::ffi::OsStrExt;
            fn main() {
                println!("cargo:rerun-if-env-changed=TRACKED");
                let value = std::env::var_os("TRACKED");
                println!("cargo:rustc-env=SEEN={:?}", value.as_deref().map(OsStrExt::as_bytes));
            }
        "#,
        )
        .build();

    for (value, expected) in [
        (Some(0xff), "Some([255])"),
        (Some(0xfe), "Some([254])"),
        (None, "None"),
    ] {
        let mut run = p.cargo("run --quiet");
        if let Some(value) = value {
            run.env("TRACKED", OsStr::from_bytes(&[value]));
        } else {
            run.env_remove("TRACKED");
        }
        run.with_stdout_data(format!("{expected}\n")).run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn literal_separators_in_dep_info_paths() {
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() {
            println!("{} {}", include_str!("data\nnotes"), include_str!("trailing\\"));
        }"#,
        )
        .file("src/data", "one")
        .file("src/data\nnotes", "one")
        .file("src/trailing\\", "two")
        .build();
    p.cargo("run --quiet").with_stdout_data("one two\n").run();
    p.change_file("src/data\nnotes", "new");
    p.change_file("src/trailing\\", "end");
    p.cargo("run --quiet").with_stdout_data("new end\n").run();
}

#[cfg(unix)]
#[cargo_test]
fn option_env_rechecks_non_unicode_value() {
    use std::os::unix::ffi::OsStrExt as _;

    let p = project()
        .file(
            "src/lib.rs",
            r#"pub const VALUE: Option<&str> = option_env!("PROBE");"#,
        )
        .build();

    p.cargo("check").env_remove("PROBE").run();
    p.cargo("check")
        .env("PROBE", OsStr::from_bytes(b"\xff"))
        .with_status(101)
        .with_stderr_contains("[ERROR] environment variable `PROBE` is not a valid Unicode string")
        .run();
}

#[cargo_test]
fn env_in_code_causes_rebuild() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    println!("{:?}", option_env!("FOO"));
                    println!("{:?}", option_env!("FOO\nBAR"));
                }
            "#,
        )
        .build();

    p.cargo("build").env_remove("FOO").run();
    p.cargo("build")
        .env_remove("FOO")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build -v")
        .env("FOO", "bar")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.1.0 ([ROOT]/foo): the environment variable FOO changed
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build")
        .env("FOO", "bar")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build -v")
        .env("FOO", "baz")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.1.0 ([ROOT]/foo): the environment variable FOO changed
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build")
        .env("FOO", "baz")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build -v")
        .env_remove("FOO")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.1.0 ([ROOT]/foo): the environment variable FOO changed
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("build")
        .env_remove("FOO")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    let interesting = " #!$\nabc\r\\\t\u{8}\r\n";
    p.cargo("build").env("FOO", interesting).run();
    p.cargo("build")
        .env("FOO", interesting)
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    p.cargo("build").env("FOO\nBAR", interesting).run();
    p.cargo("build")
        .env("FOO\nBAR", interesting)
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn env_build_script_no_rebuild() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"
            "#,
        )
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rustc-env=FOO=bar");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    println!("{:?}", env!("FOO"));
                }
            "#,
        )
        .build();

    p.cargo("build").run();
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn cargo_env_changes() {
    // Checks that changes to the env var CARGO in the dep-info file triggers
    // a rebuild.
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "1.0.0"))
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    println!("{:?}", env!("CARGO"));
                }
            "#,
        )
        .build();

    let cargo_exe = crate::utils::cargo_exe();
    let other_cargo_path = p.root().join(cargo_exe.file_name().unwrap());
    std::fs::hard_link(&cargo_exe, &other_cargo_path).unwrap();
    let other_cargo = || {
        let mut pb = cargo_test_support::process(&other_cargo_path);
        pb.cwd(p.root());
        cargo_test_support::execs().with_process_builder(pb)
    };

    p.cargo("check").run();
    other_cargo()
        .arg("check")
        .arg("-v")
        .with_stderr_data(str![[r#"
[DIRTY] foo v1.0.0 ([ROOT]/foo): the environment variable CARGO changed
[CHECKING] foo v1.0.0 ([ROOT]/foo)
[RUNNING] `rustc [..]
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // And just to confirm that without using env! it doesn't rebuild.
    p.change_file("src/main.rs", "fn main() {}");
    p.cargo("check")
        .with_stderr_data(str![[r#"
[CHECKING] foo v1.0.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    other_cargo()
        .arg("check")
        .arg("-v")
        .with_stderr_data(str![[r#"
[FRESH] foo v1.0.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn changing_linker() {
    // Changing linker should rebuild.
    let p = project().file("src/main.rs", "fn main() {}").build();
    p.cargo("build").run();
    let linker_env = format!("CARGO_TARGET_{}_LINKER", rustc_host_env());
    p.cargo("build --verbose")
        .env(&linker_env, "nonexistent-linker")
        .with_status(101)
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the config settings changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `rustc --crate-name foo [..] -C linker=nonexistent-linker[..]`
[ERROR] linker `nonexistent-linker` not found
...
"#]])
        .run();
}

fn public_api_hash_wrapper() -> PathBuf {
    // The Cargo testsuite's rustc does not know about our fork's
    // `-Zpublic-api-hash`. Strip the flag and attach a deterministic hash to
    // rustc's metadata artifact notification so this test exercises Cargo's
    // transport and scheduling behavior independently.
    let wrapper = project()
        .at("public-api-hash-wrapper")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "public-api-hash-wrapper"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                use std::env;
                use std::ffi::OsStr;
                use std::fs::OpenOptions;
                use std::io::{self, Write};
                use std::process::{Command, exit};

                fn main() {
                    let mut args = env::args_os().skip(1);
                    let rustc = args.next().expect("rustc path");
                    let args = args.collect::<Vec<_>>();
                    let crate_name = args
                        .windows(2)
                        .find(|args| args[0] == OsStr::new("--crate-name"))
                        .map(|args| &args[1]);
                    if let Some(path) = env::var_os("PUBLIC_API_HASH_WRAPPER_LOG")
                        && let Some(crate_name) = crate_name
                        && crate_name != OsStr::new("___")
                    {
                        let mut log = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(path)
                            .expect("wrapper log should open");
                        writeln!(log, "{}", crate_name.to_string_lossy())
                            .expect("wrapper log should be writable");
                    }
                    let public_api_hash = if crate_name.is_some_and(|crate_name| {
                        env::var_os("PUBLIC_API_HASH_WRAPPER_CHANGED_CRATE")
                            .as_deref()
                            == Some(crate_name.as_os_str())
                    }) {
                        "11111111111111111111111111111111"
                    } else {
                        "00000000000000000000000000000000"
                    };
                    let args = args
                        .into_iter()
                        .filter(|arg| {
                            !matches!(
                                arg.to_str(),
                                Some(
                                    "-Zpublic-api-hash"
                                        | "-Zpublic-api-hash=no"
                                        | "-Zcache-proc-macros"
                                        | "-Zcache-proc-macros=no"
                                        | "-Zohm-early-metadata"
                                        | "-Zthreads=8"
                                )
                            )
                        });
                    let output = Command::new(rustc)
                        .args(args)
                        // Keep upstream checksum and path-remapping flags active
                        // when emulating Ohm defaults with the stable compiler.
                        .env("RUSTC_BOOTSTRAP", "1")
                        .output()
                        .expect("rustc should run");

                    io::stdout().write_all(&output.stdout).unwrap();
                    let stderr = String::from_utf8(output.stderr).unwrap();
                    for line in stderr.lines() {
                        if line.contains("\"artifact\":")
                            && line.contains(".rmeta")
                            && let Some(prefix) = line.strip_suffix('}')
                        {
                            eprintln!(
                                "{prefix},\"public_api_hash\":{{\"version\":1,\
                                 \"value\":\"{public_api_hash}\"}}}}"
                            );
                        } else {
                            eprintln!("{line}");
                        }
                    }
                    exit(output.status.code().unwrap_or(1));
                }
            "#,
        )
        .build();
    wrapper
        .cargo("-Zohm-defaults=no build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .run();
    wrapper.bin("public-api-hash-wrapper")
}

fn conditional_metadata_pipeline_wrapper() -> PathBuf {
    let wrapper = project()
        .at("conditional-metadata-pipeline-wrapper")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "conditional-metadata-pipeline-wrapper"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                use std::env;
                use std::ffi::OsStr;
                use std::fs::{self, OpenOptions};
                use std::io::{self, BufRead, BufReader, Write};
                use std::path::PathBuf;
                use std::process::{Command, Stdio, exit};
                use std::thread;
                use std::time::{Duration, Instant};

                fn main() {
                    let mut arguments = env::args_os().skip(1);
                    let rustc = arguments.next().expect("rustc path");
                    let arguments = arguments.collect::<Vec<_>>();
                    let crate_name = arguments
                        .windows(2)
                        .find(|arguments| arguments[0] == OsStr::new("--crate-name"))
                        .and_then(|arguments| arguments[1].to_str())
                        .map(str::to_owned);
                    let control = env::var_os("CONDITIONAL_PIPELINE_CONTROL").map(PathBuf::from);
                    let phase = env::var("CONDITIONAL_PIPELINE_PHASE").ok();

                    if let Some(path) = env::var_os("CONDITIONAL_PIPELINE_LOG")
                        && let Some(crate_name) = &crate_name
                        && crate_name != "___"
                    {
                        writeln!(
                            OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(path)
                                .expect("wrapper log"),
                            "{crate_name}"
                        )
                        .expect("write wrapper log");
                    }

                    if crate_name.as_deref() == Some("app")
                        && let Some(control) = &control
                        && phase.is_some()
                    {
                        if control.join("dependency-metadata").exists()
                            && !control.join("dependency-finished").exists()
                        {
                            fs::write(control.join("parent-started-early"), b"ready")
                                .expect("record early parent");
                        }
                        if control.join("middle-metadata").exists()
                            && !control.join("middle-finished").exists()
                        {
                            fs::write(control.join("parent-started-before-middle-finish"), b"ready")
                                .expect("record parent before intermediate completion");
                        }
                        fs::write(control.join("parent-started"), b"ready")
                            .expect("record parent");
                    }

                    if crate_name.as_deref() == Some("middle")
                        && let Some(control) = &control
                        && phase.is_some()
                    {
                        if control.join("dependency-metadata").exists()
                            && !control.join("dependency-finished").exists()
                        {
                            fs::write(control.join("middle-started-early"), b"ready")
                                .expect("record early intermediate");
                        }
                        fs::write(control.join("middle-started"), b"ready")
                            .expect("record intermediate");
                    }

                    let arguments = arguments.into_iter().filter(|argument| {
                        !matches!(
                            argument.to_str(),
                            Some(
                                "-Zpublic-api-hash"
                                    | "-Zpublic-api-hash=no"
                                    | "-Zcache-proc-macros"
                                    | "-Zcache-proc-macros=no"
                                    | "-Zohm-early-metadata"
                            )
                        )
                    });
                    let mut child = Command::new(rustc)
                        .args(arguments)
                        .env("RUSTC_BOOTSTRAP", "1")
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::piped())
                        .spawn()
                        .expect("rustc should start");
                    let stderr = child.stderr.take().expect("rustc stderr");

                    for line in BufReader::new(stderr).lines() {
                        let line = line.expect("read rustc stderr");
                        if line.contains("\"artifact\":")
                            && line.contains(".rmeta")
                            && let Some(prefix) = line.strip_suffix('}')
                        {
                            let public_api_hash = if matches!(
                                phase.as_deref(),
                                Some("changed" | "failure" | "committed-failure")
                            ) && (crate_name.as_deref() == Some("dep")
                                || (crate_name.as_deref() == Some("middle")
                                    && env::var_os("CONDITIONAL_PIPELINE_CHANGE_MIDDLE").is_some()))
                            {
                                "11111111111111111111111111111111"
                            } else {
                                "00000000000000000000000000000000"
                            };
                            // Cargo can start the dependent as soon as it reads this notification.
                            let marker = match crate_name.as_deref() {
                                Some("dep") => Some("dependency-metadata"),
                                Some("middle") => Some("middle-metadata"),
                                _ => None,
                            };
                            if let (Some(control), Some(marker)) = (&control, marker) {
                                fs::write(control.join(marker), b"ready").expect("record metadata");
                            }
                            eprintln!(
                                "{prefix},\"public_api_hash\":{{\"version\":1,\
                                 \"value\":\"{public_api_hash}\"}}}}"
                            );
                            io::stderr().flush().expect("flush metadata notification");

                            if crate_name.as_deref() == Some("dep")
                                && let Some(control) = &control
                                && let Some(phase) = &phase
                            {
                                if phase == "unchanged" {
                                    thread::sleep(Duration::from_millis(150));
                                } else {
                                    let expected = if phase == "committed-failure" {
                                        PathBuf::from(
                                            env::var_os("CONDITIONAL_PIPELINE_PARENT_FINGERPRINT")
                                                .expect("parent fingerprint path"),
                                        )
                                    } else if env::var_os("CONDITIONAL_PIPELINE_WAIT_FOR")
                                        .as_deref()
                                        == Some(OsStr::new("middle"))
                                    {
                                        control.join("middle-started")
                                    } else {
                                        control.join("parent-started")
                                    };
                                    let deadline = Instant::now() + Duration::from_secs(5);
                                    while !fs::metadata(&expected)
                                        .is_ok_and(|metadata| metadata.len() != 0)
                                        && Instant::now() < deadline
                                    {
                                        thread::sleep(Duration::from_millis(5));
                                    }
                                    if !fs::metadata(&expected)
                                        .is_ok_and(|metadata| metadata.len() != 0)
                                    {
                                        fs::write(control.join("parent-timed-out"), b"timeout")
                                            .expect("record timeout");
                                    }
                                    if matches!(phase.as_str(), "failure" | "committed-failure") {
                                        let _ = child.kill();
                                        let _ = child.wait();
                                        fs::write(control.join("dependency-failed"), b"failed")
                                            .expect("record dependency failure");
                                        exit(1);
                                    }
                                }
                            } else if crate_name.as_deref() == Some("middle")
                                && control.is_some()
                                && env::var_os("CONDITIONAL_PIPELINE_HOLD_MIDDLE").is_some()
                            {
                                thread::sleep(Duration::from_millis(150));
                            }
                        } else {
                            eprintln!("{line}");
                        }
                    }

                    let status = child.wait().expect("rustc should finish");
                    if crate_name.as_deref() == Some("dep")
                        && let Some(control) = &control
                        && phase.is_some()
                    {
                        fs::write(control.join("dependency-finished"), b"finished")
                            .expect("record dependency completion");
                    }
                    if crate_name.as_deref() == Some("middle")
                        && let Some(control) = &control
                        && env::var_os("CONDITIONAL_PIPELINE_HOLD_MIDDLE").is_some()
                    {
                        fs::write(control.join("middle-finished"), b"finished")
                            .expect("record intermediate completion");
                    }
                    exit(status.code().unwrap_or(1));
                }
            "#,
        )
        .build();
    wrapper
        .cargo("-Zohm-defaults=no build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .run();
    wrapper.bin("conditional-metadata-pipeline-wrapper")
}

fn assert_conditional_metadata_pipeline(command: &str, phase: &str) {
    let wrapper = conditional_metadata_pipeline_wrapper();
    let p = project()
        .at(&format!("conditional-metadata-pipeline-{command}-{phase}"))
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file("src/lib.rs", "pub fn value() -> i32 { dep::value() }")
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "pub fn value() -> i32 { 1 }")
        .build();

    let log = p.root().join("conditional-pipeline.log");
    p.cargo(&format!("{command} -j2"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("CONDITIONAL_PIPELINE_LOG", &log)
        .run();

    let previous_hash_path = p
        .glob("target/debug/build/dep/*/fingerprint/lib-dep.public-api-hash")
        .map(Result::unwrap)
        .next()
        .expect("dependency public API hash");
    let previous_hash = fs::read(&previous_hash_path).expect("read previous public API hash");
    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("dep/src/lib.rs", "pub fn value() -> i32 { 2 }");

    let mut rebuilt = p.cargo(&format!("{command} -j2"));
    rebuilt
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("CONDITIONAL_PIPELINE_LOG", &log)
        .env("CONDITIONAL_PIPELINE_CONTROL", p.root())
        .env("CONDITIONAL_PIPELINE_PHASE", phase);
    if phase == "failure" {
        rebuilt.with_status(101).with_stderr_data(str![[r#"
[COMPILING] dep v0.1.0 ([ROOT]/conditional-metadata-pipeline-build-failure/dep)
[COMPILING] app v0.1.0 ([ROOT]/conditional-metadata-pipeline-build-failure)
[ERROR] could not compile `dep` (lib)
...
"#]]);
    }
    rebuilt.run();

    let invocations = fs::read_to_string(&log).expect("read wrapper log");
    match phase {
        "unchanged" => {
            assert_eq!(invocations, "dep\n");
            assert!(!p.root().join("parent-started").exists());
            assert!(!p.root().join("parent-started-early").exists());
            assert_eq!(
                fs::read(&previous_hash_path).expect("read preserved public API hash"),
                previous_hash,
            );
        }
        "changed" => {
            assert!(invocations.lines().any(|line| line == "app"));
            assert!(p.root().join("parent-started-early").exists());
            assert!(!p.root().join("parent-timed-out").exists());
            assert_ne!(
                fs::read(&previous_hash_path).expect("read committed public API hash"),
                previous_hash,
            );
        }
        "failure" => {
            assert!(p.root().join("dependency-failed").exists());
            assert!(p.root().join("parent-started-early").exists());
            assert!(!previous_hash_path.exists());

            for marker in [
                "dependency-metadata",
                "dependency-finished",
                "dependency-failed",
                "parent-started",
                "parent-started-early",
                "parent-timed-out",
            ] {
                let path = p.root().join(marker);
                if path.exists() {
                    fs::remove_file(path).expect("clear pipeline marker");
                }
            }
            fs::write(&log, "").expect("clear recovery log");
            p.cargo(&format!("{command} -j2"))
                .env("RUSTC_WRAPPER", &wrapper)
                .env("RUSTFLAGS", "-Zpublic-api-hash")
                .env("CONDITIONAL_PIPELINE_LOG", &log)
                .env("CONDITIONAL_PIPELINE_PHASE", "changed")
                .run();
            let recovery = fs::read_to_string(&log).expect("read recovery log");
            assert!(recovery.lines().any(|line| line == "dep"));
            assert!(recovery.lines().any(|line| line == "app"));
            assert!(!p.root().join("parent-timed-out").exists());
            assert!(previous_hash_path.exists());
        }
        _ => panic!("unsupported pipeline phase: {phase}"),
    }
}

fn assert_conditional_metadata_pipeline_preserves_transitive_barriers(binary_target: bool) {
    let wrapper = conditional_metadata_pipeline_wrapper();
    let scenario = if binary_target {
        "binary"
    } else {
        "unchanged-middle"
    };
    let (app_target, app_source) = if binary_target {
        ("src/main.rs", "fn main() { let _ = middle::value(); }")
    } else {
        ("src/lib.rs", "pub fn value() -> i32 { middle::value() }")
    };
    let p = project()
        .at(&format!("conditional-metadata-transitive-{scenario}"))
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file(app_target, app_source)
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "../dep" }
            "#,
        )
        .file(
            "middle/src/lib.rs",
            "pub fn value() -> i32 { dep::value() }",
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "pub fn value() -> i32 { 1 }")
        .build();

    let log = p.root().join("conditional-pipeline.log");
    p.cargo("build -j3")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("CONDITIONAL_PIPELINE_LOG", &log)
        .run();

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("dep/src/lib.rs", "pub fn value() -> i32 { 2 }");

    let mut rebuilt = p.cargo("build -j3");
    rebuilt
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("CONDITIONAL_PIPELINE_LOG", &log)
        .env("CONDITIONAL_PIPELINE_CONTROL", p.root())
        .env("CONDITIONAL_PIPELINE_PHASE", "changed")
        .env("CONDITIONAL_PIPELINE_WAIT_FOR", "middle")
        .env("CONDITIONAL_PIPELINE_HOLD_MIDDLE", "1");
    if binary_target {
        rebuilt.env("CONDITIONAL_PIPELINE_CHANGE_MIDDLE", "1");
    }
    rebuilt.run();

    let invocations = fs::read_to_string(&log).expect("read wrapper log");
    for crate_name in ["dep", "middle", "app"] {
        assert!(invocations.lines().any(|line| line == crate_name));
    }
    assert!(p.root().join("middle-started-early").exists());
    assert!(p.root().join("middle-metadata").exists());
    assert!(p.root().join("middle-finished").exists());
    assert!(p.root().join("parent-started").exists());
    assert!(!p.root().join("parent-started-early").exists());
    assert!(
        !p.root()
            .join("parent-started-before-middle-finish")
            .exists()
    );
    assert!(!p.root().join("parent-timed-out").exists());
}

#[cargo_test]
fn conditional_metadata_pipelines_changed_rlib_before_codegen_finishes() {
    assert_conditional_metadata_pipeline("build", "changed");
}

#[cargo_test]
fn conditional_metadata_pipelines_changed_check_before_compiler_finishes() {
    assert_conditional_metadata_pipeline("check", "changed");
}

#[cargo_test]
fn conditional_metadata_waits_for_unchanged_hash_and_preserves_early_cutoff() {
    assert_conditional_metadata_pipeline("build", "unchanged");
}

#[cargo_test]
fn conditional_metadata_recovers_when_dependency_fails_after_metadata() {
    assert_conditional_metadata_pipeline("build", "failure");
}

#[cargo_test]
fn conditional_metadata_rebuilds_committed_dependent_after_failed_producer_is_reverted() {
    let wrapper = conditional_metadata_pipeline_wrapper();
    let p = project()
        .at("conditional-metadata-pipeline-committed-failure")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file("src/lib.rs", "pub fn value() -> i32 { dep::VALUE }")
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", app::value()); }",
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "pub const VALUE: i32 = 1;")
        .build();

    let log = p.root().join("conditional-pipeline.log");
    p.cargo("build -j3")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("CONDITIONAL_PIPELINE_LOG", &log)
        .run();
    p.process(&p.bin("app"))
        .with_stdout_data(str![[r#"
1

"#]])
        .run();

    let parent_fingerprint = p
        .glob("target/debug/build/app/*/fingerprint/lib-app")
        .map(Result::unwrap)
        .next()
        .expect("parent fingerprint");

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("dep/src/lib.rs", "pub const VALUE: i32 = 2;");
    p.cargo("build -j3")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("CONDITIONAL_PIPELINE_LOG", &log)
        .env("CONDITIONAL_PIPELINE_CONTROL", p.root())
        .env(
            "CONDITIONAL_PIPELINE_PARENT_FINGERPRINT",
            &parent_fingerprint,
        )
        .env("CONDITIONAL_PIPELINE_PHASE", "committed-failure")
        .with_status(101)
        .with_stderr_data(str![[r#"
[COMPILING] dep v0.1.0 ([ROOT]/conditional-metadata-pipeline-committed-failure/dep)
[COMPILING] app v0.1.0 ([ROOT]/conditional-metadata-pipeline-committed-failure)
[ERROR] could not compile `dep` (lib)
...
"#]])
        .run();

    assert!(p.root().join("dependency-failed").exists());
    assert!(p.root().join("parent-started-early").exists());
    assert!(!p.root().join("parent-timed-out").exists());
    assert!(
        fs::metadata(&parent_fingerprint)
            .expect("committed parent fingerprint")
            .len()
            != 0
    );

    fs::write(&log, "").expect("clear recovery log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("dep/src/lib.rs", "pub const VALUE: i32 = 1;");
    p.cargo("build -j3")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("CONDITIONAL_PIPELINE_LOG", &log)
        .env("CONDITIONAL_PIPELINE_CONTROL", p.root())
        .env("CONDITIONAL_PIPELINE_PHASE", "unchanged")
        .run();

    let recovery = fs::read_to_string(&log).expect("read recovery log");
    assert!(recovery.lines().any(|line| line == "dep"));
    assert!(recovery.lines().any(|line| line == "app"));
    p.process(&p.bin("app"))
        .with_stdout_data(str![[r#"
1

"#]])
        .run();
}

#[cargo_test]
fn conditional_metadata_preserves_transitive_binary_object_barriers() {
    assert_conditional_metadata_pipeline_preserves_transitive_barriers(true);
}

#[cargo_test]
fn conditional_metadata_waits_when_unchanged_middle_has_changed_dependency() {
    assert_conditional_metadata_pipeline_preserves_transitive_barriers(false);
}

#[cargo_test]
#[cfg(not(windows))]
fn early_cutoff_skips_dependent_rebuild() {
    let wrapper = public_api_hash_wrapper();

    // Changing a native library rebuilds its Rust wrapper with byte-identical
    // metadata. Intermediate Rust libraries can be reused, but the final
    // binary must still be relinked against the new native implementation.
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", middle::value()); }",
        )
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                dep = { path = "../dep" }
            "#,
        )
        .file(
            "middle/src/lib.rs",
            "fn unused() {}\npub fn value() -> i32 { dep::value() }",
        )
        .file(
            "dep/Cargo.toml",
            r#"
                [package]
                name = "dep"
                version = "0.1.0"
                edition = "2021"
                build = "build.rs"
            "#,
        )
        .file(
            "dep/build.rs",
            r#"
                use std::env;
                use std::path::PathBuf;
                use std::process::Command;

                fn main() {
                    let out_dir =
                        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR should be set"));
                    let object = out_dir.join("native.o");
                    let archive = out_dir.join("libnative.a");
                    assert!(
                        Command::new("cc")
                            .args(["-c", "native.c", "-o"])
                            .arg(&object)
                            .status()
                            .expect("cc should run")
                            .success()
                    );
                    assert!(
                        Command::new("ar")
                            .arg("rcs")
                            .arg(&archive)
                            .arg(&object)
                            .status()
                            .expect("ar should run")
                            .success()
                    );
                    println!("cargo::rerun-if-changed=native.c");
                    println!("cargo::rustc-link-search=native={}", out_dir.display());
                    println!("cargo::rustc-link-lib=static=native");
                }
            "#,
        )
        .file(
            "dep/src/lib.rs",
            r#"
                unsafe extern "C" {
                    fn native_value() -> i32;
                }

                #[inline(never)]
                pub fn value() -> i32 {
                    // SAFETY: `native_value` is defined by `native.c`, which is
                    // linked by this package's build script.
                    unsafe { native_value() }
                }
            "#,
        )
        .file("dep/native.c", "int native_value(void) { return 1; }")
        .build();

    p.cargo("build")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();
    p.process(&p.bin("app"))
        .with_stdout_data(str![[r#"
1

"#]])
        .run();

    sleep_ms(1000);
    p.change_file("dep/native.c", "int native_value(void) { return 2; }");

    // `middle` can be reused, while the final executable must be rebuilt.
    p.cargo("build -v")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_stderr_data(str![[r#"
[DIRTY] dep v0.1.0 ([ROOT]/foo/dep): the file `dep/native.c` has changed ([TIME_DIFF_AFTER_LAST_BUILD])
[COMPILING] dep v0.1.0 ([ROOT]/foo/dep)
[RUNNING] `[ROOT]/foo/target/debug/build/dep/[HASH]/out/build_script_build`
[RUNNING] `[..]/public-api-hash-wrapper[EXE] rustc --crate-name dep [..]`
[DIRTY] middle v0.1.0 ([ROOT]/foo/middle): the dependency `dep` was rebuilt
[COMPILING] middle v0.1.0 ([ROOT]/foo/middle)
[WARNING] function `unused` is never used
 --> middle/src/lib.rs:1:4
  |
1 | fn unused() {}
  |    ^^^^^^
  |
  = [NOTE] `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default

[WARNING] `middle` (lib) generated 1 warning
[DIRTY] app v0.1.0 ([ROOT]/foo): the dependency `middle` was rebuilt
[COMPILING] app v0.1.0 ([ROOT]/foo)
[RUNNING] `[..]/public-api-hash-wrapper[EXE] rustc --crate-name app [..]`
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("app"))
        .with_stdout_data(str![[r#"
2

"#]])
        .run();

    sleep_ms(1000);
    p.change_file("dep/native.c", "int native_value(void) { return 3; }");

    // Replayed diagnostics must retain their normal policy effects, not merely be displayed.
    // Keep unrelated running jobs from adding a timing-dependent failure warning.
    p.cargo("build -j1")
        .arg("--config")
        .arg("build.warnings='deny'")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_stderr_data(str![[r#"
[COMPILING] dep v0.1.0 ([ROOT]/foo/dep)
[COMPILING] middle v0.1.0 ([ROOT]/foo/middle)
[WARNING] function `unused` is never used
 --> middle/src/lib.rs:1:4
  |
1 | fn unused() {}
  |    ^^^^^^
  |
  = [NOTE] `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default

[ERROR] `middle` (lib) generated 1 warning
[ERROR] warnings are denied by `build.warnings` configuration

"#]])
        .with_status(101)
        .run();

    sleep_ms(1000);
    p.change_file(
        "dep/src/lib.rs",
        r#"
            unsafe extern "C" {
                fn native_value() -> i32;
            }

            #[inline(never)]
            pub fn value() -> i32 {
                // SAFETY: `native_value` is defined by `native.c`, which is
                // linked by this package's build script.
                let value = unsafe { native_value() };
                value
            }
        "#,
    );
    p.change_file(
        "middle/src/lib.rs",
        "pub fn value() -> i32 { dep::value() + 0 }",
    );

    // The leaf's public API hash is unchanged, but the middle crate also has
    // a local source change. The failed build already cleared the app's fingerprint.
    p.cargo("build -v")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_stderr_data(str![[r#"
[DIRTY] dep v0.1.0 ([ROOT]/foo/dep): file size changed (394 != 389) for `dep/src/lib.rs`
[COMPILING] dep v0.1.0 ([ROOT]/foo/dep)
[RUNNING] `[..]/public-api-hash-wrapper[EXE] rustc --crate-name dep [..]`
[DIRTY] middle v0.1.0 ([ROOT]/foo/middle): file size changed (53 != 42) for `middle/src/lib.rs`
[COMPILING] middle v0.1.0 ([ROOT]/foo/middle)
[RUNNING] `[..]/public-api-hash-wrapper[EXE] rustc --crate-name middle [..]`
[DIRTY] app v0.1.0 ([ROOT]/foo): the previous build has no matching fingerprint
[COMPILING] app v0.1.0 ([ROOT]/foo)
[RUNNING] `[..]/public-api-hash-wrapper[EXE] rustc --crate-name app [..]`
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("app")).with_stdout_data("3\n").run();
}

fn assert_early_cutoff_checks_dependents(
    command: &str,
    rustflags: Option<&str>,
    expected_invocations: &str,
) {
    assert_early_cutoff_checks_dependents_with_build_directory(
        command,
        rustflags,
        expected_invocations,
        false,
        false,
    );
}

fn assert_early_cutoff_checks_dependents_with_build_directory(
    command: &str,
    rustflags: Option<&str>,
    expected_invocations: &str,
    shared_build: bool,
    changed_public_api: bool,
) {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at("check-workspace")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
                pub fn value() -> i32 {
                    middle::value()
                }

                #[test]
                fn value_is_positive() {
                    assert!(value() > 0);
                }
            "#,
        )
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "../dep" }
            "#,
        )
        .file(
            "middle/src/lib.rs",
            "pub fn value() -> i32 { dep::value() }",
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "pub fn value() -> i32 { 1 }")
        .build();
    let log = p.root().join("public-api-hash-wrapper.log");
    let shared_build_directory =
        shared_build.then(|| paths::root().join("shared-early-cutoff-build-directory"));

    let mut initial = p.cargo(command);
    if command.contains("ohm-defaults") {
        if shared_build {
            initial.masquerade_as_nightly_cargo(&["ohm-defaults", "ohm-shared-registry-cache"]);
        } else {
            initial.masquerade_as_nightly_cargo(&["ohm-defaults"]);
        }
    }
    initial
        .env("PUBLIC_API_HASH_WRAPPER_LOG", &log)
        .env("RUSTC_WRAPPER", &wrapper);
    if let Some(rustflags) = rustflags {
        initial.env("RUSTFLAGS", rustflags);
    }
    if let Some(directory) = &shared_build_directory {
        initial.env("CARGO_BUILD_BUILD_DIR", directory);
    }
    initial.run();

    let initial_metadata = shared_build_directory.as_ref().map(|directory| {
        assert!(directory.join(".ohm-shared-registry-cache-v1").is_file());
        let workspaces = p.root().join("target/debug/build/workspaces");
        assert!(
            walkdir::WalkDir::new(&workspaces)
                .into_iter()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name() == ".cargo-workspace-lock"),
            "shared registry builds must hold a workspace-private lock",
        );
        let metadata = walkdir::WalkDir::new(workspaces)
            .into_iter()
            .filter_map(Result::ok)
            .map(|entry| entry.into_path())
            .find(|path| {
                path.extension().and_then(|extension| extension.to_str()) == Some("rmeta")
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("libdep-"))
            })
            .expect("workspace-private dependency metadata should exist");
        let modified = FileTime::from_last_modification_time(
            &fs::metadata(&metadata).expect("dependency metadata should be readable"),
        );
        (metadata, modified)
    });

    fs::write(&log, "").unwrap();
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    let source = if changed_public_api {
        "pub fn value() -> i32 { 2 }\npub fn newly_public() -> i32 { 3 }\n"
    } else {
        "pub fn value() -> i32 { 2 }"
    };
    p.change_file("dep/src/lib.rs", source);
    let mut rebuilt = p.cargo(command);
    if command.contains("ohm-defaults") {
        if shared_build {
            rebuilt.masquerade_as_nightly_cargo(&["ohm-defaults", "ohm-shared-registry-cache"]);
        } else {
            rebuilt.masquerade_as_nightly_cargo(&["ohm-defaults"]);
        }
    }
    rebuilt
        .env("PUBLIC_API_HASH_WRAPPER_LOG", &log)
        .env("RUSTC_WRAPPER", &wrapper);
    if changed_public_api {
        rebuilt.env("PUBLIC_API_HASH_WRAPPER_CHANGED_CRATE", "dep");
    }
    if let Some(rustflags) = rustflags {
        rebuilt.env("RUSTFLAGS", rustflags);
    }
    if let Some(directory) = &shared_build_directory {
        rebuilt.env("CARGO_BUILD_BUILD_DIR", directory);
    }
    rebuilt.run();
    assert_eq!(fs::read_to_string(&log).unwrap(), expected_invocations);

    if let Some((metadata, initial_modified)) = initial_metadata {
        let rebuilt_modified = FileTime::from_last_modification_time(
            &fs::metadata(metadata).expect("rebuilt dependency metadata should be readable"),
        );
        if changed_public_api {
            assert_ne!(rebuilt_modified, initial_modified);
        } else {
            assert_eq!(rebuilt_modified, initial_modified);
        }
    }
}

#[cargo_test]
fn early_cutoff_rechecks_included_dependency_metadata() {
    let wrapper = public_api_hash_wrapper();
    let old = "#![allow(dead_code)]\npub const VALUE: u8 = 1; fn private() -> u8 { 10 }";
    let outputs = paths::cargo_home().join("registry/generated-artifacts");
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\ndep = { path = 'dep' }",
        )
        .file("src/lib.rs", "pub use dep::VALUE;")
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", old)
        .build();
    let check = || {
        let mut cmd = p.cargo("check");
        cmd.env("RUSTC_WRAPPER", &wrapper)
            .env("RUSTFLAGS", "-Zpublic-api-hash")
            .env("CARGO_TARGET_DIR", outputs.join("target"))
            .env("CARGO_BUILD_BUILD_DIR", outputs.join("build"));
        cmd
    };
    let built = check().arg("--message-format=json").run();
    let dep = std::str::from_utf8(&built.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|msg| msg["reason"] == "compiler-artifact" && msg["target"]["name"] == "dep")
        .unwrap();
    let rmeta = PathBuf::from(dep["filenames"][0].as_str().unwrap());
    assert!(rmeta.starts_with(&outputs) && rmeta.extension().unwrap() == "rmeta");
    let previous = fs::read(&rmeta).unwrap();
    fs::write(p.root().join("src/previous.rmeta"), &previous).unwrap();
    p.change_file(
        "src/lib.rs",
        &format!(
            r#"
            pub use dep::VALUE;
            const PREVIOUS: &[u8] = include_bytes!("previous.rmeta");
            const CURRENT: &[u8] = include_bytes!({rmeta:?});
            const _: [(); 1] = [(); {{
                let mut i = 0;
                while i < CURRENT.len() && i < PREVIOUS.len() && CURRENT[i] == PREVIOUS[i] {{
                    i += 1;
                }}
                (i == PREVIOUS.len() && i == CURRENT.len()) as usize
            }}];
        "#
        ),
    );
    check().run();
    sleep_ms(1000);
    p.change_file("dep/src/lib.rs", &old.replace("10", "20"));
    check()
        .with_status(101)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
    assert_ne!(fs::read(&rmeta).unwrap(), previous);
    sleep_ms(1000);
    p.change_file("dep/src/lib.rs", old);
    check().run();
}

#[cargo_test]
fn early_cutoff_rechecks_generated_rust_library() {
    check_generated_rust_library(GeneratedCratePath::Producer, false);
}

#[cargo_test]
fn early_cutoff_rechecks_library_published_by_sibling() {
    check_generated_rust_library(GeneratedCratePath::Sibling, false);
}

#[cargo_test]
fn early_cutoff_rechecks_library_rebuilt_before_consumer() {
    check_generated_rust_library(GeneratedCratePath::Sibling, true);
}

#[cargo_test]
fn early_cutoff_rechecks_separately_rebuilt_extern() {
    check_generated_rust_library(GeneratedCratePath::Rustc, true);
}

#[derive(PartialEq)]
enum GeneratedCratePath {
    Producer,
    Sibling,
    Rustc,
}

/// Changes the library without changing the API hash of the package that built it.
fn check_generated_rust_library(path: GeneratedCratePath, split_build: bool) {
    let wrapper = public_api_hash_wrapper();
    let mut manifest = String::from(
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\ndep = { path = 'dep' }\n",
    );
    let mut app = project();
    if path == GeneratedCratePath::Sibling {
        manifest.push_str("publisher = { path = 'publisher' }\n");
        app = app
            .file(
                "publisher/Cargo.toml",
                &basic_manifest("publisher", "0.1.0"),
            )
            .file("publisher/src/lib.rs", "")
            .file(
                "publisher/build.rs",
                r#"
                    fn main() {
                        let path = std::env::var("GENERATED_DIR").unwrap();
                        println!("cargo::rerun-if-env-changed=GENERATED_DIR");
                        println!("cargo::rustc-link-search={path}");
                    }
                "#,
            );
    }
    let p = app
        .file("Cargo.toml", &manifest)
        .file(
            "src/lib.rs",
            "extern crate generated; const _: () = assert!(generated::VALUE == 1);",
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "")
        .file("dep/generated.rs", "pub const VALUE: u32 = 1;")
        .file(
            "dep/build.rs",
            r#"
                use std::{env, process::Command};
                fn main() {
                    let out = env::var("OUT_DIR").unwrap();
                    println!("cargo::rerun-if-changed=generated.rs");
                    if env::var_os("PUBLISH_SELF").is_some() {
                        println!("cargo::rustc-link-search={out}");
                    }
                    assert!(Command::new(env::var_os("RUSTC").unwrap())
                        .args(["--crate-type=rlib", "generated.rs", "--out-dir", &out])
                        .status().unwrap().success());
                }
            "#,
        )
        .build();
    let cargo = |command: &str| {
        let mut cmd = p.cargo(command);
        cmd.env("RUSTC_WRAPPER", &wrapper)
            .env("RUSTFLAGS", "-Zpublic-api-hash");
        if path == GeneratedCratePath::Producer {
            cmd.env("PUBLISH_SELF", "1");
        }
        cmd
    };
    let command = if split_build {
        "build --release"
    } else {
        "check"
    };
    let generate = || {
        cargo(command).args(&["-p", "dep"]).run();
    };

    if path != GeneratedCratePath::Producer {
        generate();
    }
    let check = || {
        let library = || {
            p.glob("target/**/out/libgenerated.rlib")
                .next()
                .unwrap()
                .unwrap()
        };
        match path {
            GeneratedCratePath::Producer => cargo(command),
            GeneratedCratePath::Sibling => {
                let mut cmd = cargo(command);
                cmd.env("GENERATED_DIR", library().parent().unwrap());
                cmd
            }
            GeneratedCratePath::Rustc => {
                let mut cmd = cargo("rustc --release --lib -- --extern");
                cmd.arg(format!("generated={}", library().display()));
                cmd
            }
        }
    };
    check().run();
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("dep/generated.rs", "pub const VALUE: u32 = 2;");
    if split_build {
        // The producer can preserve its old .rmeta timestamp across invocations.
        generate();
    }
    check()
        .with_status(101)
        .with_stderr_contains("error[E0080]: [..]")
        .run();
}

#[cargo_test]
fn early_cutoff_rechecks_a_simultaneous_byte_change() {
    assert_early_cutoff_rechecks_local_input("b", "a");
}

#[cargo_test]
fn early_cutoff_rechecks_a_simultaneous_env_change() {
    assert_early_cutoff_rechecks_local_input("a", "b");
}

fn assert_early_cutoff_rechecks_local_input(data: &str, env: &str) {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[dependencies]\ndep = {{ path = \"dep\" }}",
                basic_manifest("app", "0.1.0")
            ),
        )
        .file("dep/Cargo.toml", &basic_lib_manifest("dep"))
        .file("dep/src/lib.rs", "pub fn value() -> u8 { 1 }")
        .file("src/data", "a")
        .file(
            "src/lib.rs",
            r#"
                pub fn value() -> u8 { dep::value() }
                const _: () = assert!(include_bytes!("data")[0] == b'a');
                const _: () = assert!(env!("LOCAL_INPUT").as_bytes()[0] == b'a');
            "#,
        )
        .build();
    let log = p.root().join("rustc-invocations");
    let check = |input: &str| {
        fs::write(&log, "").unwrap();
        let mut cmd = p.cargo("-Zohm-defaults check");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("PUBLIC_API_HASH_WRAPPER_LOG", &log)
            .env("LOCAL_INPUT", input);
        cmd
    };
    check("a").run();

    // The wrapper reports the same public hash on both dependency edits.
    p.change_file("dep/src/lib.rs", "pub fn value() -> u8 { 2 }");
    check("a").run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "dep\n");

    p.change_file("dep/src/lib.rs", "pub fn value() -> u8 { 3 }");
    if data != "a" {
        let path = p.root().join("src/data");
        let mtime = FileTime::from_last_modification_time(&path.metadata().unwrap());
        fs::write(&path, data).unwrap();
        filetime::set_file_mtime(&path, mtime).unwrap();
    }
    check(env)
        .with_status(101)
        .with_stderr_contains("[..]E0080[..]")
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "dep\napp\n");
}

#[cargo_test]
fn early_cutoff_skips_check_dependents() {
    assert_early_cutoff_checks_dependents("check", Some("-Zpublic-api-hash"), "dep\n");
}

#[cargo_test]
fn early_cutoff_skips_check_test_dependents() {
    // Clippy schedules the same Check units, including test-mode units for
    // local test targets when invoked with `--tests`.
    assert_early_cutoff_checks_dependents("check --tests", Some("-Zpublic-api-hash"), "dep\n");
}

#[cargo_test]
fn early_cutoff_rechecks_a_repaired_test_after_failure() {
    let valid = "pub fn value() -> u32 { dep::value() }\nfn unused_after_repair() {}\n";
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[dependencies]\ndep = {{ path = \"dep\" }}",
                basic_manifest("app", "0.1.0")
            ),
        )
        .file("src/lib.rs", valid)
        .file("dep/Cargo.toml", &basic_lib_manifest("dep"))
        .file("dep/src/lib.rs", "pub fn value() -> u32 { 1 }")
        .build();
    let wrapper = public_api_hash_wrapper();
    let log = p.root().join("rustc-invocations");
    let check = || {
        let mut cmd = p.cargo("-Zohm-defaults check --tests --message-format=json");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("PUBLIC_API_HASH_WRAPPER_LOG", &log);
        cmd
    };
    check().run();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "src/lib.rs",
        &format!("{valid}const BAD: u32 = \"invalid\";\n"),
    );
    check()
        .with_status(101)
        .with_stdout_contains("[..]E0308[..]")
        .run();

    // The wrapper reports the same public hash for both edits to the dependency.
    p.change_file("src/lib.rs", valid);
    for (value, expected) in [(2, "dep\napp\n"), (3, "dep\n")] {
        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        p.change_file(
            "dep/src/lib.rs",
            &format!("pub fn value() -> u32 {{ {value} }}"),
        );
        fs::write(&log, "").unwrap();
        check()
            .with_stdout_does_not_contain("[..]E0308[..]")
            .with_stdout_contains("[..]unused_after_repair[..]")
            .run();
        assert_eq!(fs::read_to_string(&log).unwrap(), expected);
    }
}

#[cargo_test]
fn ohm_defaults_enable_check_early_cutoff() {
    assert_early_cutoff_checks_dependents("-Zohm-defaults check", None, "dep\n");
}

#[cargo_test]
fn shared_registry_cache_preserves_private_check_early_cutoff() {
    assert_early_cutoff_checks_dependents_with_build_directory(
        "-Zohm-shared-registry-cache -Zohm-defaults check",
        None,
        "dep\n",
        true,
        false,
    );
}

#[cargo_test]
fn shared_registry_cache_rechecks_dependents_when_public_api_changes() {
    assert_early_cutoff_checks_dependents_with_build_directory(
        "-Zohm-shared-registry-cache -Zohm-defaults check",
        None,
        "dep\nmiddle\napp\n",
        true,
        true,
    );
}

#[cargo_test]
fn ohm_defaults_enable_check_test_early_cutoff() {
    assert_early_cutoff_checks_dependents("-Zohm-defaults check --tests", None, "dep\n");
}

#[cargo_test]
fn ohm_defaults_reuse_terminal_and_dependency_check_artifacts() {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at("terminal-check-artifacts")
        // Shared stages keep the public API hash on terminal libraries too.
        // Exercise the separate artifacts even when rustc supports sharing.
        .file(
            ".cargo/config.toml",
            "[unstable]\nohm-shared-stages = false\n",
        )
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["middle"]

                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file("src/lib.rs", "pub fn value() -> i32 { middle::value() }")
        .file("middle/Cargo.toml", &basic_manifest("middle", "0.1.0"))
        .file("middle/src/lib.rs", "pub fn value() -> i32 { 1 }")
        .build();
    let log = p.root().join("public-api-hash-wrapper.log");

    p.cargo("-Zohm-defaults check -p middle --lib")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("PUBLIC_API_HASH_WRAPPER_LOG", &log)
        .env("RUSTC_WRAPPER", &wrapper)
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "middle\n");

    fs::write(&log, "").unwrap();
    p.cargo("-Zohm-defaults check -p app --lib")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("PUBLIC_API_HASH_WRAPPER_LOG", &log)
        .env("RUSTC_WRAPPER", &wrapper)
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "middle\napp\n");

    for package in ["middle", "app"] {
        fs::write(&log, "").unwrap();
        p.cargo(&format!("-Zohm-defaults check -p {package} --lib"))
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("PUBLIC_API_HASH_WRAPPER_LOG", &log)
            .env("RUSTC_WRAPPER", &wrapper)
            .run();
        assert_eq!(fs::read_to_string(&log).unwrap(), "");
    }
}

#[cargo_test]
fn ohm_defaults_respect_public_api_hash_opt_out() {
    assert_early_cutoff_checks_dependents(
        "-Zohm-defaults check",
        Some("-Zpublic-api-hash=no"),
        "dep\nmiddle\napp\n",
    );
}

#[cargo_test]
fn disabled_ohm_defaults_do_not_enable_check_early_cutoff() {
    assert_early_cutoff_checks_dependents("-Zohm-defaults=no check", None, "dep\nmiddle\napp\n");
}

#[cargo_test]
fn disabled_ohm_defaults_preserve_explicit_public_api_hash() {
    assert_early_cutoff_checks_dependents(
        "-Zohm-defaults=no check",
        Some("-Zpublic-api-hash"),
        "dep\n",
    );
}

fn assert_early_cutoff_rechecks_transitive_trait_implementations(
    command: &str,
    rebuild_producer_separately: bool,
    producer_type: &str,
) {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at("transitive-trait-workspace")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
                use middle::{Candidate, External};

                trait Local {
                    fn selected(&self) -> usize;
                }

                impl Local for External {
                    fn selected(&self) -> usize {
                        1
                    }
                }

                pub fn selected() -> usize {
                    External.selected()
                }
            "#,
        )
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                helper = { path = "../helper" }
                producer = { path = "../producer" }
            "#,
        )
        .file(
            "middle/src/lib.rs",
            "pub use helper::Candidate;\npub use producer::External;\n",
        )
        .file(
            "producer/Cargo.toml",
            &format!(
                r#"
                [package]
                name = "producer"
                version = "0.1.0"
                edition = "2024"

                [lib]
                crate-type = ['{producer_type}']

                [dependencies]
                helper = {{ path = "../helper" }}
            "#
            ),
        )
        .file(
            "producer/src/lib.rs",
            r#"
                pub struct External;

                pub type ExistingReference = &'static dyn helper::Candidate;
            "#,
        )
        .file("helper/Cargo.toml", &basic_manifest("helper", "0.1.0"))
        .file(
            "helper/src/lib.rs",
            r#"
                pub trait Candidate {
                    fn selected(&self) -> usize;
                }
            "#,
        )
        .build();

    p.cargo(command)
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "producer/src/lib.rs",
        r#"
            pub struct External;

            pub type ExistingReference = &'static dyn helper::Candidate;

            impl helper::Candidate for External {
                fn selected(&self) -> usize {
                    2
                }
            }
        "#,
    );

    if rebuild_producer_separately {
        // A separate Cargo invocation updates the producer without updating its dependents.
        // During the full build below, the producer is fresh for this invocation even though its
        // metadata differs from what the intermediate crate was originally compiled against.
        p.cargo(&format!("{command} -p producer"))
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RUSTFLAGS", "-Zpublic-api-hash")
            .env("PUBLIC_API_HASH_WRAPPER_CHANGED_CRATE", "producer")
            .run();
    }

    let expected = match (command, rebuild_producer_separately) {
        ("build", true) => str![[r#"
[COMPILING] middle v0.1.0 ([ROOT]/transitive-trait-workspace/middle)
[COMPILING] app v0.1.0 ([ROOT]/transitive-trait-workspace)
error[E0034]: multiple applicable items in scope
...
[ERROR] could not compile `app` (lib) due to 1 previous error

"#]],
        ("build", false) => str![[r#"
[COMPILING] producer v0.1.0 ([ROOT]/transitive-trait-workspace/producer)
[COMPILING] middle v0.1.0 ([ROOT]/transitive-trait-workspace/middle)
[COMPILING] app v0.1.0 ([ROOT]/transitive-trait-workspace)
error[E0034]: multiple applicable items in scope
...
[ERROR] could not compile `app` (lib) due to 1 previous error

"#]],
        ("check", true) => str![[r#"
[CHECKING] middle v0.1.0 ([ROOT]/transitive-trait-workspace/middle)
[CHECKING] app v0.1.0 ([ROOT]/transitive-trait-workspace)
error[E0034]: multiple applicable items in scope
...
[ERROR] could not compile `app` (lib) due to 1 previous error

"#]],
        ("check", false) => str![[r#"
[CHECKING] producer v0.1.0 ([ROOT]/transitive-trait-workspace/producer)
[CHECKING] middle v0.1.0 ([ROOT]/transitive-trait-workspace/middle)
[CHECKING] app v0.1.0 ([ROOT]/transitive-trait-workspace)
error[E0034]: multiple applicable items in scope
...
[ERROR] could not compile `app` (lib) due to 1 previous error

"#]],
        _ => panic!("unsupported command: {command}"),
    };
    p.cargo(command)
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("PUBLIC_API_HASH_WRAPPER_CHANGED_CRATE", "producer")
        .with_status(101)
        .with_stderr_data(expected)
        .run();
}

#[cargo_test]
fn early_cutoff_rechecks_transitive_trait_implementations() {
    assert_early_cutoff_rechecks_transitive_trait_implementations("check", false, "rlib");
}

#[cargo_test]
fn early_cutoff_rechecks_previously_rebuilt_transitive_trait_implementations_in_checks() {
    assert_early_cutoff_rechecks_transitive_trait_implementations("check", true, "rlib");
}

#[cargo_test]
fn early_cutoff_rechecks_transitive_trait_implementations_in_builds() {
    assert_early_cutoff_rechecks_transitive_trait_implementations("build", false, "rlib");
}

#[cargo_test]
fn early_cutoff_rechecks_previously_rebuilt_transitive_trait_implementations_in_builds() {
    assert_early_cutoff_rechecks_transitive_trait_implementations("build", true, "rlib");
}

#[cargo_test]
fn early_cutoff_rechecks_transitive_dylib_implementations() {
    assert_early_cutoff_rechecks_transitive_trait_implementations("build", false, "dylib");
}

fn assert_early_cutoff_rechecks_previously_changed_dependency(
    command: &str,
    rebuild_changed_dependency_again: bool,
) {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at("previously-changed-dependency")
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["producer_a", "producer_b", "consumer", "app"]
                resolver = "2"
            "#,
        )
        .file(
            "producer_a/Cargo.toml",
            &basic_manifest("producer_a", "0.1.0"),
        )
        .file(
            "producer_a/src/lib.rs",
            "pub fn value() -> i32 { 1 }\npub fn stable() -> i32 { 10 }\n",
        )
        .file(
            "producer_b/Cargo.toml",
            &basic_manifest("producer_b", "0.1.0"),
        )
        .file("producer_b/src/lib.rs", "pub fn value() -> i32 { 2 }\n")
        .file(
            "consumer/Cargo.toml",
            r#"
                [package]
                name = "consumer"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                producer_a = { path = "../producer_a" }
                producer_b = { path = "../producer_b" }
            "#,
        )
        .file(
            "consumer/src/lib.rs",
            "pub fn value() -> i32 { producer_a::value() + producer_b::value() }\n",
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                producer_a = { path = "../producer_a" }
            "#,
        )
        .file(
            "app/src/lib.rs",
            "pub fn value() -> i32 { producer_a::stable() }\n",
        )
        .build();

    p.cargo(&format!("{command} -p consumer"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "producer_a/src/lib.rs",
        "pub fn value() -> &'static str { \"changed\" }\npub fn stable() -> i32 { 10 }\n",
    );
    p.cargo(&format!("{command} -p app"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("PUBLIC_API_HASH_WRAPPER_CHANGED_CRATE", "producer_a")
        .run();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    if rebuild_changed_dependency_again {
        // Its public API is unchanged in this invocation, but still differs from the metadata
        // recorded when `consumer` was compiled before the previous invocation.
        p.change_file(
            "producer_a/src/lib.rs",
            "pub fn value() -> &'static str { \"changed again\" }\npub fn stable() -> i32 { 10 }\n",
        );
    } else {
        p.change_file("producer_b/src/lib.rs", "pub fn value() -> i32 { 3 }\n");
    }
    p.cargo(&format!("{command} -p consumer"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .env("PUBLIC_API_HASH_WRAPPER_CHANGED_CRATE", "producer_a")
        .env("CARGO_BUILD_JOBS", "1")
        .with_status(101)
        .with_stderr_data(str![[r#"
...
error[E0369]: cannot add `i32` to `&str`
...
[ERROR] could not compile `consumer` (lib) due to 1 previous error
...

"#]])
        .run();
}

#[cargo_test]
fn early_cutoff_rechecks_fresh_dependency_changed_by_previous_build() {
    assert_early_cutoff_rechecks_previously_changed_dependency("build", false);
}

#[cargo_test]
fn early_cutoff_rechecks_unchanged_dependency_changed_by_previous_build() {
    assert_early_cutoff_rechecks_previously_changed_dependency("build", true);
}

#[cargo_test]
fn early_cutoff_rechecks_fresh_dependency_changed_by_previous_check() {
    assert_early_cutoff_rechecks_previously_changed_dependency("check", false);
}

#[cargo_test]
fn early_cutoff_rechecks_unchanged_dependency_changed_by_previous_check() {
    assert_early_cutoff_rechecks_previously_changed_dependency("check", true);
}

#[cargo_test]
fn early_cutoff_rechecks_reexported_proc_macro() {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nfacade = { path = 'facade' }",
        )
        .file("src/lib.rs", "const _: () = assert!(facade::value!() == 1);")
        .file(
            "facade/Cargo.toml",
            "[package]\nname = 'facade'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nmac = { path = '../mac' }",
        )
        .file("facade/src/lib.rs", "pub use mac::value;")
        .file(
            "mac/Cargo.toml",
            "[package]\nname = 'mac'\nversion = '0.1.0'\nedition = '2024'\n[lib]\nproc-macro = true",
        )
        .file(
            "mac/build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-changed=value");
                    let dir = std::env::var_os("OUT_DIR").unwrap();
                    std::fs::copy("value", std::path::Path::new(&dir).join("value")).unwrap();
                }
            "#,
        )
        .file(
            "mac/src/lib.rs",
            r#"
                use proc_macro::TokenStream;
                #[proc_macro]
                pub fn value(_: TokenStream) -> TokenStream {
                    std::fs::read_to_string(concat!(env!("OUT_DIR"), "/value"))
                        .unwrap().parse().unwrap()
                }
            "#,
        )
        .file("mac/value", "1")
        .build();
    let cargo = |command: &str| {
        let mut cmd = p.cargo(command);
        cmd.env("RUSTC_WRAPPER", &wrapper)
            .env("RUSTFLAGS", "-Zpublic-api-hash");
        cmd
    };

    for separate in [false, true] {
        cargo("check").run();
        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        p.change_file("mac/value", "2");
        if separate {
            cargo("build -p mac").run();
        }
        cargo("check")
            .with_status(101)
            .with_stderr_contains("error[E0080]: [..]")
            .run();
        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        p.change_file("mac/value", "1");
    }
}

fn assert_early_cutoff_rechecks_proc_macro_changed_by_previous_build(command: &str) {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at("previously-changed-proc-macro")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "consumer"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                macro_dep = { path = "macro_dep" }
                producer = { path = "producer" }
            "#,
        )
        .file(
            "src/lib.rs",
            "macro_dep::make_value!();\npub fn value() -> i32 { generated() + producer::value() }\n",
        )
        .file(
            "macro_dep/Cargo.toml",
            r#"
                [package]
                name = "macro_dep"
                version = "0.1.0"
                edition = "2024"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "macro_dep/src/lib.rs",
            r#"
                use proc_macro::TokenStream;

                #[proc_macro]
                pub fn make_value(_: TokenStream) -> TokenStream {
                    "pub fn generated() -> i32 { 1 }"
                        .parse()
                        .expect("generated function should parse")
                }
            "#,
        )
        .file("producer/Cargo.toml", &basic_manifest("producer", "0.1.0"))
        .file("producer/src/lib.rs", "pub fn value() -> i32 { 2 }\n")
        .build();

    p.cargo(command)
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "macro_dep/src/lib.rs",
        r#"
            use proc_macro::TokenStream;

            #[proc_macro]
            pub fn make_value(_: TokenStream) -> TokenStream {
                "pub fn generated() -> i32 { \"changed\" }"
                    .parse()
                    .expect("generated function should parse")
            }
        "#,
    );
    p.cargo("build -p macro_dep")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("producer/src/lib.rs", "pub fn value() -> i32 { 3 }\n");
    p.cargo(command)
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_status(101)
        .with_stderr_data(str![[r#"
...
error[E0308]: mismatched types
...
[ERROR] could not compile `consumer` (lib) due to 1 previous error

"#]])
        .run();
}

#[cargo_test]
fn early_cutoff_rechecks_proc_macro_changed_by_previous_build() {
    assert_early_cutoff_rechecks_proc_macro_changed_by_previous_build("build");
}

#[cargo_test]
fn early_cutoff_rechecks_proc_macro_changed_by_previous_check() {
    assert_early_cutoff_rechecks_proc_macro_changed_by_previous_build("check");
}

fn find_metadata_output(project: &cargo_test_support::Project, crate_name: &str) -> PathBuf {
    project
        .glob(&format!(
            "target/debug/build/{crate_name}/*/out/lib{crate_name}-*.rmeta"
        ))
        .map(Result::unwrap)
        .next()
        .expect("metadata output should exist")
}

fn assert_private_dependency_rebuild_preserves_metadata_generation(command: &str) {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at(&format!("private-metadata-generation-{command}"))
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "consumer"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                producer = { path = "producer" }
            "#,
        )
        .file(
            "src/lib.rs",
            "pub fn value() -> i32 { producer::value() }\n",
        )
        .file("producer/Cargo.toml", &basic_manifest("producer", "0.1.0"))
        .file("producer/src/lib.rs", "pub fn value() -> i32 { 1 }\n")
        .build();

    p.cargo(command)
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    let metadata = find_metadata_output(&p, "producer");
    let initial_mtime = FileTime::from_last_modification_time(
        &fs::metadata(&metadata).expect("producer metadata should be readable"),
    );

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("producer/src/lib.rs", "pub fn value() -> i32 { 2 }\n");
    p.cargo(&format!("{command} -p producer"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    let rebuilt_mtime = FileTime::from_last_modification_time(
        &fs::metadata(&metadata).expect("rebuilt producer metadata should be readable"),
    );
    assert_eq!(rebuilt_mtime, initial_mtime);

    p.cargo(&format!("{command} -v"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_stderr_data(str![[r#"
[FRESH] producer v0.1.0 ([ROOT]/private-metadata-generation-[..]/producer)
[FRESH] consumer v0.1.0 ([ROOT]/private-metadata-generation-[..])
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn private_dependency_rebuild_preserves_build_metadata_generation() {
    assert_private_dependency_rebuild_preserves_metadata_generation("build");
}

#[cargo_test]
fn private_dependency_rebuild_preserves_check_metadata_generation() {
    assert_private_dependency_rebuild_preserves_metadata_generation("check");
}

#[cargo_test]
fn rustdoc_updates_inlined_source_links_after_an_api_preserving_check() {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[workspace]\n[dependencies]\nleaf.path = 'leaf'\n",
                basic_manifest("facade", "0.1.0"),
            ),
        )
        .file(
            "src/lib.rs",
            "extern crate leaf;\n#[doc(inline)]\npub use leaf::read;\n",
        )
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "0.1.0"))
        .file(
            "leaf/src/lib.rs",
            "#![doc(html_root_url = \"https://docs.invalid/\")]\npub fn read() ->\n    u32 { 7 }\n",
        )
        .build();
    let cargo = |command: &str| {
        let mut cargo = p.cargo(command);
        cargo
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RUSTFLAGS", "-Zpublic-api-hash");
        cargo
    };
    let page = "target/doc/facade/fn.read.html";
    cargo("doc --no-deps").run();
    assert!(p.read_file(page).contains("src/leaf/lib.rs.html#2-3\""));

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "leaf/src/lib.rs",
        "#![doc(html_root_url = \"https://docs.invalid/\")]\npub fn read() -> u32 { 7 }\n",
    );
    cargo("check -p leaf").run();
    cargo("doc --no-deps -v")
        .with_stderr_contains("[FRESH] leaf [..]")
        .run();
    assert!(p.read_file(page).contains("src/leaf/lib.rs.html#2\""));
    cargo("doc --no-deps -v")
        .with_stderr_contains("[FRESH] facade [..]")
        .run();
}

fn assert_private_dependency_rebuild_propagates_link_generation(package: &str) {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at(&format!("private-dependency-link-generation-{package}"))
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", middle::value()); }\n",
        )
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                producer = { path = "../producer" }
            "#,
        )
        .file(
            "middle/src/lib.rs",
            "pub fn value() -> i32 { producer::value() }\n",
        )
        .file(
            "producer/Cargo.toml",
            r#"
                [package]
                name = "producer"
                version = "0.1.0"
                edition = "2024"
                build = "build.rs"
            "#,
        )
        .file(
            "producer/build.rs",
            r#"
                use std::env;
                use std::path::PathBuf;
                use std::process::Command;

                fn main() {
                    let out_dir =
                        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR should be set"));
                    let object = out_dir.join("native.o");
                    let archive = out_dir.join("libnative.a");
                    assert!(
                        Command::new("cc")
                            .args(["-c", "native.c", "-o"])
                            .arg(&object)
                            .status()
                            .expect("cc should run")
                            .success()
                    );
                    assert!(
                        Command::new("ar")
                            .arg("rcs")
                            .arg(&archive)
                            .arg(&object)
                            .status()
                            .expect("ar should run")
                            .success()
                    );
                    println!("cargo::rerun-if-changed=native.c");
                    println!("cargo::rustc-link-search=native={}", out_dir.display());
                    println!("cargo::rustc-link-lib=static=native");
                }
            "#,
        )
        .file(
            "producer/src/lib.rs",
            r#"
                unsafe extern "C" {
                    fn native_value() -> i32;
                }

                #[inline(never)]
                pub fn value() -> i32 {
                    // SAFETY: `native_value` is defined by the static archive
                    // generated by this package's build script.
                    unsafe { native_value() }
                }
            "#,
        )
        .file("producer/native.c", "int native_value(void) { return 1; }")
        .build();

    p.cargo("run --quiet")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_stdout_data(str![[r#"
1

"#]])
        .run();

    let metadata = find_metadata_output(&p, "middle");
    let initial_mtime = FileTime::from_last_modification_time(
        &fs::metadata(&metadata).expect("middle metadata should be readable"),
    );

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("producer/native.c", "int native_value(void) { return 2; }");
    p.cargo(&format!("build -p {package}"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    let rebuilt_mtime = FileTime::from_last_modification_time(
        &fs::metadata(&metadata).expect("skipped middle metadata should be readable"),
    );
    assert_eq!(rebuilt_mtime, initial_mtime);

    // Its effective link generation must make the existing executable stale,
    // even though metadata-only intermediate crates do not recompile.
    p.cargo("run --quiet")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_stdout_data(str![[r#"
2

"#]])
        .run();
}

#[cargo_test]
#[cfg(not(windows))]
fn skipped_dependency_preserves_metadata_and_propagates_link_generation() {
    assert_private_dependency_rebuild_propagates_link_generation("middle");
}

#[cargo_test]
#[cfg(not(windows))]
fn separately_rebuilt_dependency_propagates_transitive_link_generation() {
    assert_private_dependency_rebuild_propagates_link_generation("producer");
}

#[cargo_test]
fn unchanged_check_metadata_does_not_fall_behind_rerun_build_script() {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .at("check-metadata-build-script-generation")
        .file("src/lib.rs", "pub fn value() -> i32 { 1 }\n")
        .file("touch-me", "initial")
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-changed=touch-me") }"#,
        )
        .build();

    p.cargo("check")
        .env("CARGO_INCREMENTAL", "1")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("touch-me", "updated");
    p.cargo("check")
        .env("CARGO_INCREMENTAL", "1")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();

    p.cargo("check -v")
        .env("CARGO_INCREMENTAL", "1")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/check-metadata-build-script-generation)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cfg(not(windows))]
pub(super) fn relink_only_wrapper() -> PathBuf {
    // The testsuite compiler does not implement the public API hash or
    // separate-link flags used by this prototype. This wrapper attaches a
    // deterministic public hash and emulates rustc's `.rlink` protocol while
    // still running the real compiler for behavioral validation.
    let wrapper = project()
        .at("relink-only-wrapper")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "relink-only-wrapper"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                use std::env;
                use std::ffi::{OsStr, OsString};
                use std::fs::{self, OpenOptions};
                use std::io::{self, Write};
                use std::path::{Path, PathBuf};
                use std::process::{Command, Output, exit};

                fn has_flag(args: &[OsString], name: &str) -> bool {
                    let combined = format!("-Z{name}");
                    args.iter().any(|arg| arg == OsStr::new(&combined))
                        || args.windows(2).any(|args| {
                            args[0] == OsStr::new("-Z") && args[1] == OsStr::new(name)
                        })
                }

                fn strip_flags(args: &[OsString]) -> Vec<OsString> {
                    let mut stripped = Vec::new();
                    let mut index = 0;
                    let mock_wild_search = env::var("UNUSED_INTEGRATION_MOCK_SYSROOT")
                        .ok()
                        .map(|sysroot| format!(
                            "-Clink-arg=-B{sysroot}/lib/rustlib/x86_64-unknown-linux-gnu/bin/wild-ld"
                        ));
                    while index < args.len() {
                        if args[index] == OsStr::new("-Zohm-check-relink-inputs") {
                            if env::var_os("RELINK_WRAPPER_LEGACY_COMPILER").is_some() {
                                eprintln!("unknown unstable option: ohm-check-relink-inputs");
                                exit(1);
                            }
                            index += 1;
                        } else if matches!(
                            args[index].to_str(),
                            Some(
                                "-Zpublic-api-hash"
                                    | "-Zpublic-api-hash=no"
                                    | "-Zcache-proc-macros"
                                    | "-Zohm-early-metadata"
                            )
                        ) {
                            index += 1;
                        } else if index + 1 < args.len()
                            && args[index] == OsStr::new("-Z")
                            && matches!(
                                args[index + 1].to_str(),
                                Some("emit-rlink" | "link-only")
                            )
                        {
                            index += 2;
                        } else if mock_wild_search.is_some()
                            && (args[index].to_str() == mock_wild_search.as_deref()
                                || matches!(args[index].to_str(), Some(
                                    "-Clinker-features=-lld"
                                        | "-Clink-self-contained=-linker"
                                        | "-Clink-arg=-fuse-ld=bfd"
                                )))
                        {
                            index += 1;
                        } else if let Some(argument) = args[index].to_str()
                            && argument.starts_with("--json=")
                            && argument.contains("unused-externs-transparent")
                            && env::var_os("UNUSED_INTEGRATION_UNSUPPORTED_COMPILER").is_none()
                        {
                            stripped.push(OsString::from(argument.replace(
                                "unused-externs-transparent",
                                "unused-externs-silent",
                            )));
                            index += 1;
                        } else {
                            stripped.push(args[index].clone());
                            index += 1;
                        }
                    }
                    stripped
                }

                fn crate_name(args: &[OsString]) -> Option<&str> {
                    args.windows(2)
                        .find(|args| args[0] == OsStr::new("--crate-name"))
                        .and_then(|args| args[1].to_str())
                }

                fn log(kind: &str, args: &[OsString]) {
                    let Some(crate_name) = crate_name(args) else {
                        return;
                    };
                    if crate_name == "___" {
                        return;
                    }
                    if crate_name == "integration" && kind == "compile-link"
                        && let Ok(sysroot) = env::var("UNUSED_INTEGRATION_MOCK_SYSROOT")
                    {
                        let search = format!(
                            "-Clink-arg=-B{sysroot}/lib/rustlib/x86_64-unknown-linux-gnu/bin/wild-ld"
                        );
                        assert!(args.iter().any(|arg| arg == search.as_str()));
                        assert!(args.iter().any(|arg| arg == "-Clink-arg=-fuse-ld=bfd"));
                    }
                    let path = env::var_os("RELINK_WRAPPER_LOG")
                        .expect("RELINK_WRAPPER_LOG should be set");
                    let mut log = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .expect("wrapper log should open");
                    log.write_all(format!("{kind}:{crate_name}\n").as_bytes())
                        .expect("wrapper log should be writable");
                }

                fn run(rustc: &OsStr, args: &[OsString]) -> Output {
                    let native = args.iter().any(|arg| arg.to_str().is_some_and(|arg| {
                        arg.strip_prefix("--emit=").is_some_and(|emit| emit.split(',').any(|part| part == "link"))
                    }));
                    let control = env::var_os("EARLY_TEST_CONTROL").map(PathBuf::from).filter(|_| native);
                    if let Some(control) = &control {
                        if crate_name(args) == Some("app") {
                            fs::write(control.join("library-started"), "").unwrap();
                            if env::var_os("EARLY_TEST_EXPECT_OVERLAP").is_some() {
                                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                                while !control.join("test-finished").exists() {
                                    assert!(std::time::Instant::now() < deadline, "test did not finish early");
                                    std::thread::sleep(std::time::Duration::from_millis(5));
                                }
                            }
                        } else if crate_name(args) == Some("integration") {
                            // Cargo assigns the library worker first, but the
                            // test's compiler process can reach this wrapper first.
                            if env::var_os("EARLY_TEST_EXPECT_OVERLAP").is_none() {
                                assert!(control.join("library-finished").exists(), "test started too early");
                            }
                            fs::write(control.join("test-started"), "").unwrap();
                        }
                    }
                    let mut command = Command::new(rustc);
                    command.args(args).env("RUSTC_BOOTSTRAP", "1");
                    if env::var_os("UNUSED_INTEGRATION_DEPENDENCY_PROOF").is_some()
                        && (crate_name(args) == Some("integration")
                            || (args.iter().any(|arg| arg == "--test")
                                && env::var("UNUSED_TEST_CRATE").ok().as_deref() == crate_name(args)))
                    {
                        command.arg("--force-warn=unused_crate_dependencies");
                    }
                    if env::var("WRAPPED_MIR_CRATE").is_ok_and(|name| Some(name.as_str()) == crate_name(args)) {
                        command.arg("--emit=mir=wrapped.mir");
                    }
                    let mut output = command.output().expect("rustc should run");
                    // Model rustc's link-only marker on a dependency of an otherwise fresh binary.
                    if output.status.success() && crate_name(args) == Some("dep")
                        && let Ok(marker) = env::var("RELINK_WRAPPER_NATIVE_RECHECK")
                    {
                        let out = args.windows(2).find(|pair| pair[0] == "--out-dir").unwrap();
                        let file = fs::read_dir(&out[1]).unwrap().map(|e| e.unwrap().path())
                            .find(|path| path.extension().is_some_and(|ext| ext == "d")
                                && path.file_stem().unwrap().as_encoded_bytes().starts_with(b"dep-")).unwrap();
                        let raw = fs::read_to_string(&file).unwrap();
                        let (rule, input) = raw.lines().find_map(|line| line.split_once(".d: ")).unwrap();
                        let (_, annotations) = raw.split_once(&format!("\n\n{input}:\n")).unwrap();
                        let prefix = raw.lines().next().filter(|line| line.starts_with('#'))
                            .map(|line| format!("{line}\n")).unwrap_or_default();
                        fs::write(&file, format!("{prefix}libdep.rlib: {input} {marker}\n\n{rule}.d: {input}\n\n{input}:\n{marker}:\n{annotations}")).unwrap();
                    }
                    if let Some(control) = &control {
                        if crate_name(args) == Some("app") {
                            fs::write(control.join("library-finished"), "").unwrap();
                        } else if crate_name(args) == Some("integration") {
                            fs::write(control.join("test-finished"), "").unwrap();
                        }
                    }
                    if args.iter().any(|arg| arg == "--print=sysroot")
                        && let Ok(mock_sysroot) = env::var("UNUSED_INTEGRATION_MOCK_SYSROOT")
                    {
                        let real_sysroot = env::var("UNUSED_INTEGRATION_REAL_SYSROOT")
                            .expect("real sysroot for bundled-linker fixture");
                        output.stdout = (String::from_utf8(output.stdout)
                            .expect("UTF-8 compiler query output")
                            .lines()
                            .map(|line| if line == real_sysroot { mock_sysroot.as_str() } else { line })
                            .collect::<Vec<_>>()
                            .join("\n") + "\n")
                            .into_bytes();
                    }
                    output
                }

                fn emit(output: Output, args: &[OsString]) -> ! {
                    io::stdout().write_all(&output.stdout).unwrap();
                    let stderr = String::from_utf8(output.stderr).unwrap();
                    let public_api_hash = env::var("UNUSED_INTEGRATION_PUBLIC_HASH")
                        .unwrap_or_else(|_| "00000000000000000000000000000000".to_owned());
                    for line in stderr.lines() {
                        if (crate_name(args) == Some("integration")
                            || (args.iter().any(|arg| arg == "--test")
                                && env::var("UNUSED_TEST_CRATE").ok().as_deref() == crate_name(args)))
                            && line.contains("\"$message_type\":\"unused_extern\"")
                            && env::var_os("EARLY_TEST_MISSING_PROOF").is_some()
                        {
                            continue;
                        }
                        if line.contains("\"artifact\":")
                            && line.contains(".rmeta")
                            && let Some(prefix) = line.strip_suffix('}')
                        {
                            eprintln!(
                                "{prefix},\"public_api_hash\":{{\"version\":1,\
                                 \"value\":\"{public_api_hash}\"}}}}"
                            );
                            if crate_name(args) == Some("app")
                                && let Some(path) =
                                    env::var_os("UNUSED_INTEGRATION_FAIL_AFTER_METADATA")
                            {
                                io::stderr().flush().expect("flush metadata notification");
                                fs::write(path, b"metadata emitted")
                                    .expect("record metadata emission");
                                exit(1);
                            }
                        } else {
                            eprintln!("{line}");
                            if line.contains("\"$message_type\":\"unused_extern\"")
                                && env::var_os("UNUSED_INTEGRATION_CONFLICTING_PROOF").is_some()
                            {
                                eprintln!(
                                    "{{\"$message_type\":\"unused_extern\",\
                                      \"lint_level\":\"allow\",\
                                      \"unused_extern_names\":[]}}"
                                );
                            }
                            if line.contains("\"$message_type\":\"unused_extern\"")
                                && env::var_os("UNUSED_INTEGRATION_MALFORMED_PROOF").is_some()
                            {
                                eprintln!(
                                    "{{\"$message_type\":\"unused_extern\",\
                                      \"unused_extern_names\":\"malformed\"}}"
                                );
                            }
                        }
                    }
                    let mut code = output.status.code().unwrap_or(1);
                    if args.iter().any(|arg| arg == "--test")
                        && env::var("UNUSED_TEST_CRATE").ok().as_deref() == crate_name(args)
                    {
                        if let Ok(value) = env::var("UNUSED_TEST_EXIT") {
                            code = value.parse().unwrap();
                        }
                        if let Some(path) = env::var_os("UNUSED_TEST_RESULTS") {
                            writeln!(OpenOptions::new().create(true).append(true).open(path).unwrap(), "{code}").unwrap();
                        }
                    }
                    exit(code);
                }

                fn artifact_path(stderr: &[u8]) -> PathBuf {
                    let stderr = String::from_utf8_lossy(stderr);
                    stderr
                        .lines()
                        .filter(|line| !line.contains(".rmeta"))
                        .find_map(|line| {
                            let (_, rest) = line.split_once("\"artifact\":\"")?;
                            let (path, _) = rest.split_once('"')?;
                            Some(PathBuf::from(path))
                        })
                        .expect("rustc should report its executable artifact")
                }

                fn write_args(path: &Path, args: &[OsString]) {
                    let args = args
                        .iter()
                        .map(|arg| arg.to_str().expect("test arguments should be UTF-8"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    fs::write(path, args).expect("saved rustc arguments should be writable");
                }

                fn read_args(path: &Path) -> Vec<OsString> {
                    fs::read_to_string(path)
                        .expect("saved rustc arguments should be readable")
                        .lines()
                        .map(OsString::from)
                        .collect()
                }

                fn main() {
                    let mut wrapper_args = env::args_os().skip(1);
                    let rustc = env::var_os("RELINK_WRAPPER_COMPILER")
                        .unwrap_or_else(|| wrapper_args.next().expect("rustc path"));
                    let args = wrapper_args.collect::<Vec<_>>();
                    let stripped = strip_flags(&args);

                    if has_flag(&args, "link-only") {
                        log("link", &args);
                        let rlink = args
                            .iter()
                            .find(|arg| Path::new(arg).extension() == Some(OsStr::new("rlink")))
                            .map(PathBuf::from)
                            .expect("link-only should receive an rlink");
                        let saved_args = read_args(&rlink.with_extension("relink-args"));
                        emit(run(&rustc, &saved_args), &saved_args);
                    }

                    if has_flag(&args, "emit-rlink") {
                        if env::var("RELINK_WRAPPER_SKIP")
                            .is_ok_and(|name| crate_name(&args) == Some(name.as_str()))
                        {
                            log("skip", &args);
                            return;
                        }
                        log("compile-link", &args);
                        let output = run(&rustc, &stripped);
                        if output.status.success() {
                            let artifact = artifact_path(&output.stderr);
                            let rlink = artifact.with_extension("rlink");
                            fs::write(&rlink, b"test rlink").unwrap();
                            let objects = args
                                .windows(2)
                                .find_map(|args| {
                                    (args[0] == OsStr::new("-Z"))
                                        .then(|| args[1].to_str())
                                        .flatten()
                                        .and_then(|arg| arg.strip_prefix("temps-dir="))
                                        .map(PathBuf::from)
                                })
                                .expect("cached relinking should isolate codegen objects");
                            fs::create_dir_all(&objects).unwrap();
                            let object = objects.join(
                                artifact
                                    .with_extension("fake.rcgu.o")
                                    .file_name()
                                    .unwrap(),
                            );
                            fs::write(object, b"test object").unwrap();
                            write_args(&rlink.with_extension("relink-args"), &stripped);
                        }
                        emit(output, &args);
                    }

                    log("compile", &args);
                    emit(run(&rustc, &stripped), &args);
                }
            "#,
        )
        .build();
    wrapper
        .cargo("-Zohm-defaults=no build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .run();
    wrapper.bin("relink-only-wrapper")
}

#[cfg(unix)]
#[cargo_test]
fn native_recheck_reuses_codegen_until_the_root_changes() {
    check_native_relink("/dev/null/ohm-recheck-dependent-links-v2");
}

#[cfg(unix)]
#[cargo_test]
fn legacy_native_recheck_reuses_codegen_until_the_root_changes() {
    check_native_relink("/dev/null/ohm-recheck-dependent-links");
}

#[cfg(unix)]
fn check_native_relink(marker: &str) {
    let wrapper = relink_only_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[dependencies]\ndep = {{ path = 'dep' }}",
                basic_manifest("app", "0.1.0")
            ),
        )
        .file(
            "src/main.rs",
            "extern crate dep; fn main() { println!(\"{}\", dep::value()); }",
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "pub fn value() -> i32 { 17 }")
        .build();
    let log = p.root().join("compiler.log");
    let build = || {
        fs::write(&log, "").unwrap();
        p.cargo("-Zohm-defaults build")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC", &wrapper)
            .env(
                "RELINK_WRAPPER_COMPILER",
                std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()),
            )
            .env("RELINK_WRAPPER_NATIVE_RECHECK", marker)
            .env("RELINK_WRAPPER_LOG", &log)
            .run();
        fs::read_to_string(&log).unwrap()
    };
    assert_eq!(build(), "compile:dep\ncompile-link:app\n");
    let depinfo = fs::read_to_string(p.bin("app").with_extension("d")).unwrap();
    let mut rules = depinfo.lines();
    assert!(rules.next().unwrap().contains(marker));
    assert!(rules.any(|line| line.strip_suffix(':') == Some(marker)));
    assert_eq!(build(), "");
    p.change_file("dep/src/lib.rs", "pub fn value() -> i32 { 18 }");
    assert_eq!(build(), "compile:dep\nlink:app\n");
    p.process(&p.bin("app")).with_stdout_data("18\n").run();
    p.change_file("dep/src/lib.rs", "pub fn value() -> i32 { 17 }");
    p.change_file(
        "src/main.rs",
        "extern crate dep; fn main() { println!(\"{}\", dep::value() + 25); }",
    );
    assert_eq!(build(), "compile:dep\ncompile-link:app\n");
    p.process(&p.bin("app")).with_stdout_data("42\n").run();
}

#[cfg(unix)]
#[cargo_test]
fn assembler_checks_follow_the_compiler_for_each_unit() {
    let checked = relink_only_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [workspace]
                exclude = ["external"]
                [lib]
                name = "engine"
                [dependencies]
                external = { path = "external" }
            "#,
        )
        .file("src/lib.rs", "pub fn value() -> u8 { external::value() }")
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", engine::value()); }"#,
        )
        .file("external/Cargo.toml", &basic_manifest("external", "0.1.0"))
        .file("external/src/lib.rs", "pub fn value() -> u8 { 17 }")
        .executable(
            "select-driver",
            r#"#!/bin/sh
if [ "$1" = "$RUSTC_WORKSPACE_WRAPPER" ]; then
    exec "$@"
fi
export RELINK_WRAPPER_LEGACY_COMPILER=1
exec "$RUSTC_WORKSPACE_WRAPPER" "$@"
"#,
        )
        .build();
    let run = |args: &str| {
        let mut cmd = p.cargo(args);
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults", "relink-only"])
            .env("RUSTC_WRAPPER", p.root().join("select-driver"))
            .env("RUSTC_WORKSPACE_WRAPPER", &checked)
            .env("RELINK_WRAPPER_LOG", p.root().join("calls"));
        cmd
    };
    run("-Zohm-defaults build -vv")
        .with_stderr_contains("[..]--crate-name engine [..]-Zohm-check-relink-inputs[..]")
        .with_stderr_contains("[..]--crate-name app [..]-Zohm-check-relink-inputs[..]")
        .run();
    run("-Zohm-defaults build -vv")
        .with_stderr_does_not_contain("[..]--crate-name [..]")
        .run();
    // A selected non-member still uses the plain compiler, including for its test harness.
    run("-Zohm-defaults -Zrelink-only=yes test -p external --lib --no-run -vv")
        .with_stderr_contains("[..]--crate-name external [..]--test[..]")
        .with_stderr_does_not_contain("[..]--crate-name external [..]-Zohm-check-relink-inputs[..]")
        .run();
    run("-Zohm-defaults=no build -vv")
        .with_stderr_does_not_contain("[..]-Zohm-check-relink-inputs[..]")
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cargo_test]
fn dependency_edit_reassembles_native_targets_by_default() {
    check_assembler_input_after_dependency_edit(false);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cargo_test]
fn explicit_relink_falls_back_with_an_older_compiler() {
    check_assembler_input_after_dependency_edit(true);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn check_assembler_input_after_dependency_edit(legacy_relink: bool) {
    let wrapper = relink_only_wrapper();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/lib.rs", "pub fn value() -> u8 { 1 }")
        .file("payload.bin", "A")
        .file(
            "input.rs",
            r#"
                extern crate app;
                std::arch::global_asm!(concat!(
                    ".pushsection .rodata\n.globl payload\npayload:\n",
                    ".incbin \"", env!("CARGO_MANIFEST_DIR"), "/payload.bin\"\n.popsection"
                ));
                unsafe extern "C" { static payload: u8; }
                fn current() -> String { format!("{}:{}", app::value(), unsafe { payload }) }
            "#,
        )
        .file("src/bin/reader.rs", r#"include!("../../input.rs"); fn main() { println!("{}", current()); }"#)
        .file(
            "tests/integration.rs",
            r#"include!("../input.rs");
               #[test] fn reads_payload() { assert_eq!(current(), std::env::var("EXPECTED").unwrap()); }"#,
        )
        .build();
    let log = p.root().join("compiler.log");
    let test = |expected| {
        let mut cmd = if legacy_relink {
            let mut cmd = p.cargo("-Zohm-defaults -Zrelink-only=yes test --test integration");
            cmd.env("RELINK_WRAPPER_LEGACY_COMPILER", "1");
            cmd
        } else {
            p.cargo("-Zohm-defaults test --test integration")
        };
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults", "relink-only"])
            .env("CARGO_INCREMENTAL", "0")
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("EXPECTED", expected);
        cmd
    };
    test("1:65").run();
    fs::write(&log, "").unwrap();
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 22 }");
    p.change_file("payload.bin", "B");
    test("22:66").run();
    p.process(&p.bin("reader"))
        .with_stdout_data("22:66\n")
        .run();

    // The wrapper also invokes rustc for an emulated link-only call. Check the
    // requested operation as well as the native value to distinguish the two.
    let calls = fs::read_to_string(&log).unwrap();
    let mut consumers: Vec<_> = calls
        .lines()
        .filter(|line| line.ends_with(":reader") || line.ends_with(":integration"))
        .collect();
    consumers.sort_unstable();
    assert_eq!(
        consumers,
        ["compile-link:integration", "compile-link:reader"],
        "{calls}"
    );

    p.change_file("src/lib.rs", "pub fn value() -> u8 { 3 }");
    fs::remove_file(p.root().join("payload.bin")).unwrap();
    test("")
        .with_status(101)
        .with_stderr_contains("[..]incbin file [..]payload.bin[..]")
        .run();
}

#[cargo_test]
#[cfg(not(windows))]
fn switching_relink_cache_collection_runs_the_matching_binary() {
    let wrapper = relink_only_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                probe = { path = "probe" }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", probe::collecting!()); }"#,
        )
        .file(
            "probe/Cargo.toml",
            r#"
                [package]
                name = "probe"
                version = "0.1.0"
                edition = "2024"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "probe/src/lib.rs",
            r#"
                use proc_macro::TokenStream;

                #[proc_macro]
                pub fn collecting(_: TokenStream) -> TokenStream {
                    // The wrapper consumes emit-rlink but forwards its temps-dir to rustc.
                    let collecting = std::env::args_os()
                        .any(|arg| arg.to_string_lossy().starts_with("temps-dir="));
                    collecting.to_string().parse().unwrap()
                }
            "#,
        )
        .build();
    let log = p.root().join("relink-wrapper.log");

    for collect in [true, false, false, true, true] {
        let mut build = p.cargo("-Zohm-defaults run --quiet");
        if !collect {
            build.arg("-Zrelink-only=no");
        }
        build
            .masquerade_as_nightly_cargo(&["ohm-defaults", "relink-only"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .with_stdout_data(if collect { "true\n" } else { "false\n" })
            .run();
    }
}

#[cargo_test]
#[cfg(not(windows))]
fn relink_cache_respects_redirected_executables() {
    let wrapper = relink_only_wrapper();
    let p = project().file("src/main.rs", "fn main() {}").build();
    for args in ["-o chosen", "--emit=link=chosen"] {
        p.cargo(&format!("-Zohm-defaults rustc -- {args}"))
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", p.root().join("compiler.log"))
            .run();
        fs::remove_file(p.root().join("chosen")).unwrap();
        assert!(!p.root().join("chosen.rlink").exists());
    }
}

#[cargo_test]
#[cfg(target_os = "linux")]
fn failed_rebuild_preserves_unpacked_debug_objects() {
    let wrapper = relink_only_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[profile.dev]\nsplit-debuginfo = 'unpacked'\n",
                basic_manifest("app", "0.1.0")
            ),
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    let build = || {
        let mut cmd = p.cargo("-Zohm-defaults build");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", p.root().join("compiler.log"));
        cmd
    };
    build().run();
    let manifest = p
        .glob("target/debug/build/app/*/out/*.rlink-cache.json")
        .map(Result::unwrap)
        .next()
        .unwrap();
    let cache: serde_json::Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let executable = Path::new(cache["executable"]["path"].as_str().unwrap());
    // The wrapper simulates relinking on stock rustc. Stand in for an object
    // referenced by the previous executable's split DWARF.
    let debug = executable.with_extension("rlink-objects").join("app.dwo");
    fs::write(&debug, b"previous").unwrap();

    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("src/main.rs", "fn main() { let _: u8 = false; }");
    for _ in 0..2 {
        build()
            .with_status(101)
            .with_stderr_contains("[..]mismatched types[..]")
            .run();
        assert!(p.bin("app").exists());
        assert_eq!(fs::read(&debug).unwrap(), b"previous");
        assert!(!manifest.exists());
    }
    p.change_file("src/main.rs", "fn main() { println!(\"fixed\"); }");
    build().run();
    assert!(manifest.exists());
    assert!(!debug.exists());
    p.process(&p.bin("app")).with_stdout_data("fixed\n").run();
}

#[cargo_test]
#[cfg(not(windows))]
fn relink_only_reuses_root_codegen() {
    let wrapper = relink_only_wrapper();
    let p = project()
        .file(".cargo/config.toml", "[unstable]\nrelink-only = true\n")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", dep::value()); }",
        )
        .file(
            "dep/Cargo.toml",
            r#"
                [package]
                name = "dep"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("dep/src/lib.rs", "pub fn value() -> i32 { 1 }")
        .build();
    let log = p.root().join("relink-wrapper.log");

    // Preparation wrappers may successfully skip the root compiler invocation.
    p.cargo("-Zohm-defaults build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("RELINK_WRAPPER_SKIP", "app")
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "compile:dep\nskip:app\n");
    assert!(!p.bin("app").exists());
    assert!(
        p.glob("target/debug/build/app/*/out/*.rlink-cache.json")
            .next()
            .is_none()
    );

    fs::write(&log, "").unwrap();
    p.cargo("-Zohm-defaults build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "compile-link:app\n");

    let manifest = p
        .glob("target/debug/build/app/*/out/*.rlink-cache.json")
        .map(Result::unwrap)
        .next()
        .unwrap();
    let cache: serde_json::Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(cache["version"], 6);
    let executable = Path::new(cache["executable"]["path"].as_str().unwrap());
    let objects = executable.with_extension("rlink-objects");
    assert!(objects.is_dir());
    assert!(cache["objects"].as_array().unwrap().iter().all(|object| {
        Path::new(object["path"].as_str().unwrap()).parent() == Some(objects.as_path())
    }));
    assert!(
        !executable.with_extension("fake.rcgu.o").exists(),
        "cached relink objects must not remain in the dependency search directory"
    );
    let saved_args = fs::read_to_string(executable.with_extension("relink-args")).unwrap();
    assert!(
        !saved_args
            .lines()
            .any(|argument| argument == "save-temps=yes"),
        "cached relinking must not force unrelated compiler temporaries"
    );

    fs::write(&log, "").unwrap();
    sleep_ms(1000);
    p.change_file("dep/src/lib.rs", "pub fn value() -> i32 { 2 }");
    p.cargo("-Zohm-defaults build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "compile:dep\nlink:app\n");
    p.process(&p.bin("app"))
        .with_stdout_data(str![[r#"
2

"#]])
        .run();

    // A corrupt sidecar must fail closed and regenerate the codegen cache.
    fs::write(&manifest, "corrupt").unwrap();
    let external = p.root().join("external-objects");
    fs::create_dir(&external).unwrap();
    fs::write(external.join("keep.o"), b"other project").unwrap();
    fs::remove_dir_all(&objects).unwrap();
    p.symlink(&external, &objects);
    fs::write(&log, "").unwrap();
    sleep_ms(1000);
    p.change_file("dep/src/lib.rs", "pub fn value() -> i32 { 3 }");
    p.cargo("-Zohm-defaults build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .run();
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "compile:dep\ncompile-link:app\n"
    );
    assert!(fs::symlink_metadata(&objects).unwrap().is_dir());
    assert_eq!(fs::read(external.join("keep.o")).unwrap(), b"other project");
    assert_eq!(external.read_dir().unwrap().count(), 1);
    p.process(&p.bin("app"))
        .with_stdout_data(str![[r#"
3

"#]])
        .run();

    let rebuilt_cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(rebuilt_cache["version"], 6);
    let rebuilt_objects = rebuilt_cache["objects"].as_array().unwrap();
    assert!(!rebuilt_objects.is_empty());
    assert!(
        rebuilt_objects
            .iter()
            .all(|object| Path::new(object["path"].as_str().unwrap()).is_file())
    );

    let object = Path::new(rebuilt_objects[0]["path"].as_str().unwrap());
    let mtime = filetime::FileTime::from_last_modification_time(&object.metadata().unwrap());
    let replacement = object.with_extension("replacement");
    fs::write(&replacement, b"bad! object").unwrap();
    filetime::set_file_mtime(&replacement, mtime).unwrap();
    fs::rename(replacement, object).unwrap();
    fs::write(&log, "").unwrap();
    sleep_ms(1000);
    p.change_file("dep/src/lib.rs", "pub fn value() -> i32 { 13 }");
    p.cargo("-Zohm-defaults build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .run();
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "compile:dep\ncompile-link:app\n"
    );

    // A skipped invocation must invalidate the old cache after a source change.
    fs::write(&log, "").unwrap();
    sleep_ms(1000);
    p.change_file(
        "src/main.rs",
        "fn main() { println!(\"value={}\", dep::value()); }",
    );
    p.cargo("-Zohm-defaults build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("RELINK_WRAPPER_SKIP", "app")
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "skip:app\n");
    assert!(!manifest.exists());
    assert!(
        rebuilt_objects
            .iter()
            .all(|object| !Path::new(object["path"].as_str().unwrap()).exists())
    );

    // A dependency change cannot reuse the invalidated cache. Compile the new
    // root body, then confirm that normal relink-only reuse resumes.
    for (value, expected_log) in [
        (4, "compile:dep\ncompile-link:app\n"),
        (5, "compile:dep\nlink:app\n"),
    ] {
        fs::write(&log, "").unwrap();
        sleep_ms(1000);
        p.change_file(
            "dep/src/lib.rs",
            &format!("pub fn value() -> i32 {{ {value} }}"),
        );
        p.cargo("-Zohm-defaults build")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .run();
        assert_eq!(fs::read_to_string(&log).unwrap(), expected_log);
        assert!(manifest.is_file());
        p.process(&p.bin("app"))
            .with_stdout_data(format!("value={value}\n").raw())
            .run();
    }

    // A failed compiler invocation must still fail the build and invalidate the cache.
    sleep_ms(1000);
    p.change_file(
        "src/main.rs",
        r#"compile_error!("relink test failure"); fn main() { let _ = dep::value(); }"#,
    );
    p.cargo("-Zohm-defaults build")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .with_status(101)
        .with_stderr_data(str![[r#"
[COMPILING] app v0.1.0 ([ROOT]/foo)
[ERROR] relink test failure
...
[ERROR] could not compile `app` (bin "app") due to 1 previous error

"#]])
        .run();
    assert!(!manifest.exists());
}

#[cargo_test]
#[cfg(not(windows))]
fn terminal_test_harness_reuses_codegen_without_public_api_hash() {
    let wrapper = relink_only_wrapper();
    let library_source = r#"
        pub fn value() -> i32 { dep::value() }

        #[cfg(test)]
        mod tests {
            #[test]
            fn observes_current_dependency() {
                let expected = std::env::var("TERMINAL_TEST_EXPECTED")
                    .expect("expected value")
                    .parse::<i32>()
                    .expect("integer expected value");
                assert_eq!(super::value(), expected);
            }
        }
    "#;
    let p = project()
        .at("terminal-test-harness-relink")
        .file(".cargo/config.toml", "[unstable]\nrelink-only = true\n")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file("src/lib.rs", library_source)
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file(
            "dep/src/lib.rs",
            "#[inline(never)] pub fn value() -> i32 { 1 }",
        )
        .build();
    let log = p.root().join("relink-wrapper.log");
    let run = |expected| {
        p.cargo("-Zohm-defaults test --lib -j2")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("TERMINAL_TEST_EXPECTED", expected)
            .run();
    };

    run("1");
    assert_eq!(
        fs::read_to_string(&log).expect("initial wrapper log"),
        "compile:dep\ncompile-link:app\n"
    );

    assert!(
        p.glob("target/debug/build/app/*/fingerprint/test-lib-app.public-api-hash")
            .next()
            .is_none(),
        "a terminal test executable must not persist an unusable public API hash"
    );

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "dep/src/lib.rs",
        "#[inline(never)] pub fn value() -> i32 { 2 }",
    );
    run("2");
    assert_eq!(
        fs::read_to_string(&log).expect("dependency rebuild wrapper log"),
        "compile:dep\nlink:app\n",
        "a terminal test still consumes dependency hashes and must relink updated objects"
    );

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "src/lib.rs",
        &format!("{library_source}\nconst _: () = ();\n"),
    );
    run("2");
    assert_eq!(
        fs::read_to_string(&log).expect("local source rebuild wrapper log"),
        "compile-link:app\n",
        "changed test sources must regenerate their cached codegen"
    );
}

#[cfg(not(windows))]
fn assert_integration_was_only_relinked(invocations: &str) {
    assert_eq!(
        invocations
            .lines()
            .filter(|line| line.ends_with(":integration"))
            .collect::<Vec<_>>(),
        ["link:integration"],
        "compiler invocations: {invocations}"
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_package_library_relinks_without_recompiling_integration_test() {
    let wrapper = relink_only_wrapper();
    let p = project()
        .at("unused-integration-package-library")
        .file(".cargo/config.toml", "[unstable]\nrelink-only = true\n")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-changed=build.rs"); }"#,
        )
        .file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 1 }")
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", app::value()); }",
        )
        .file(
            "tests/integration.rs",
            r#"
                #[test]
                fn executes_current_binary() {
                    let output = std::process::Command::new(env!("CARGO_BIN_EXE_app"))
                        .output()
                        .expect("package binary should run");
                    assert!(output.status.success());
                    assert_eq!(
                        String::from_utf8(output.stdout).expect("UTF-8 output").trim(),
                        std::env::var("UNUSED_INTEGRATION_EXPECTED").expect("expected value"),
                    );
                }
            "#,
        )
        .build();
    let log = p.root().join("relink-wrapper.log");
    // Exercise automatic Wild admission even when the test compiler has no bundled linker.
    // The wrapper reports this sysroot to Cargo, then invokes the stock compiler's linker.
    let mock_sysroot = cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    ))
    .then(|| p.root().join("mock-sysroot"));
    if let Some(sysroot) = &mock_sysroot {
        let linker = sysroot.join("lib/rustlib/x86_64-unknown-linux-gnu/bin/wild-ld/ld.bfd");
        fs::create_dir_all(linker.parent().unwrap()).unwrap();
        fs::write(linker, "fixture").unwrap();
    }
    let run = |expected| {
        let mut command = p.cargo("-Zohm-defaults test --test integration -j2");
        command
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("UNUSED_INTEGRATION_EXPECTED", expected);
        if let Some(sysroot) = &mock_sysroot {
            command
                .env("UNUSED_INTEGRATION_MOCK_SYSROOT", sysroot)
                .env("UNUSED_INTEGRATION_REAL_SYSROOT", paths::sysroot());
        }
        command.run();
    };

    run("1");

    let manifest = p
        .glob("target/debug/build/app/*/out/integration-*.rlink-cache.json")
        .map(Result::unwrap)
        .next()
        .expect("integration relink cache");
    let cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).expect("relink cache contents"))
            .expect("valid relink cache");
    assert!(
        cache["unused_extern_names"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == "app"))
    );

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 2 }");
    run("2");

    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(invocations.lines().any(|line| line == "compile:app"));
    assert!(invocations.lines().any(|line| line == "link:app"));
    assert_integration_was_only_relinked(&invocations);

    let mut cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).expect("relink cache contents"))
            .expect("valid relink cache");
    cache
        .as_object_mut()
        .expect("relink cache object")
        .remove("unused_extern_names");
    fs::write(
        &manifest,
        serde_json::to_vec(&cache).expect("serialize relink cache"),
    )
    .expect("write legacy relink cache");
    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 3 }");
    run("3");
    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(
        invocations.lines().any(|line| line == "link:integration"),
        "missing compiler proof must conservatively relink the integration executable: \
         {invocations}"
    );

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file(
        "tests/integration.rs",
        r#"
            #[test]
            fn uses_package_library() {
                let expected = std::env::var("UNUSED_INTEGRATION_EXPECTED")
                    .expect("expected value")
                    .parse::<i32>()
                    .expect("integer expected value");
                assert_eq!(app::value(), expected);
            }
        "#,
    );
    run("3");
    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(
        invocations
            .lines()
            .any(|line| line == "compile-link:integration"),
        "changed integration source must perform a full compile: {invocations}"
    );
    let cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).expect("relink cache contents"))
            .expect("valid relink cache");
    assert!(
        cache["unused_extern_names"]
            .as_array()
            .is_some_and(|names| !names.iter().any(|name| name == "app")),
        "a full compilation must replace stale unused-library proof"
    );

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 4 }");
    run("4");
    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(
        invocations.lines().any(|line| line == "link:integration"),
        "a now-used package library must relink the integration executable: {invocations}"
    );
}

#[cfg(not(windows))]
#[derive(Clone, Copy, PartialEq)]
enum WorkspaceIntegrationReuse {
    Unlinked,
    Transitive,
    Renamed,
    DependencyBuildScript,
    HarmlessTransitiveBuildScript,
    NativeTransitiveBuildScript,
    RootNativeLink,
    GlobalAllocator,
    ChangedTestSource,
}

#[cfg(not(windows))]
fn assert_workspace_integration_dependency_reuse(case: WorkspaceIntegrationReuse) {
    let wrapper = relink_only_wrapper();
    let name = match case {
        WorkspaceIntegrationReuse::Unlinked => "unlinked",
        WorkspaceIntegrationReuse::Transitive => "transitive",
        WorkspaceIntegrationReuse::Renamed => "renamed",
        WorkspaceIntegrationReuse::DependencyBuildScript => "dependency-build-script",
        WorkspaceIntegrationReuse::HarmlessTransitiveBuildScript => {
            "harmless-transitive-build-script"
        }
        WorkspaceIntegrationReuse::NativeTransitiveBuildScript => "native-transitive-build-script",
        WorkspaceIntegrationReuse::RootNativeLink => "root-native-link",
        WorkspaceIntegrationReuse::GlobalAllocator => "global-allocator",
        WorkspaceIntegrationReuse::ChangedTestSource => "changed-test-source",
    };
    let dependency_name = if case == WorkspaceIntegrationReuse::Renamed {
        "renamed"
    } else {
        "dep"
    };
    let helper_required = matches!(
        case,
        WorkspaceIntegrationReuse::Transitive | WorkspaceIntegrationReuse::GlobalAllocator
    );
    let transitive_build_script = matches!(
        case,
        WorkspaceIntegrationReuse::HarmlessTransitiveBuildScript
            | WorkspaceIntegrationReuse::NativeTransitiveBuildScript
    );
    let root_manifest = format!(
        r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            [workspace]
            members = ["dep"{additional_member}]

            [dependencies]
            {dependency_name} = {{ package = "dep", path = "dep" }}

            {dev_dependency}
        "#,
        additional_member = if helper_required {
            ", \"helper\""
        } else if transitive_build_script {
            ", \"native\""
        } else {
            ""
        },
        dev_dependency = if helper_required {
            "[dev-dependencies]\nhelper = { path = \"helper\" }"
        } else {
            ""
        },
    );
    let dependency_manifest = if case == WorkspaceIntegrationReuse::DependencyBuildScript {
        r#"
            [package]
            name = "dep"
            version = "0.1.0"
            edition = "2024"
            build = "build.rs"
        "#
    } else if transitive_build_script {
        r#"
            [package]
            name = "dep"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            native = { path = "../native" }
        "#
    } else {
        r#"
            [package]
            name = "dep"
            version = "0.1.0"
            edition = "2024"

            [features]
            extra = []
        "#
    };
    let dependency_source = |value| {
        if case == WorkspaceIntegrationReuse::GlobalAllocator {
            format!(
                "#[global_allocator]\nstatic ALLOCATOR: std::alloc::System = \
                 std::alloc::System;\n#[inline(never)] pub fn value() -> i32 {{ {value} }}"
            )
        } else if transitive_build_script {
            format!("#[inline(never)] pub fn value() -> i32 {{ native::marker() + {value} }}")
        } else {
            format!("#[inline(never)] pub fn value() -> i32 {{ {value} }}")
        }
    };
    let transitive_assertion = if helper_required {
        "assert_eq!(helper::value(), expected);"
    } else {
        ""
    };
    let native_declaration = if case == WorkspaceIntegrationReuse::NativeTransitiveBuildScript {
        r#"
            #[link(name = "native", kind = "static")]
            unsafe extern "C" {
                fn native_value() -> i32;
            }
        "#
    } else {
        ""
    };
    let native_assertion = if case == WorkspaceIntegrationReuse::NativeTransitiveBuildScript {
        r#"
            // SAFETY: the native archive is built by the transitive package.
            assert_eq!(unsafe { native_value() }, expected);
        "#
    } else {
        ""
    };
    let integration_source = format!(
        r#"
            {native_declaration}

            #[test]
            fn observes_current_binary_and_dependencies() {{
                let expected = std::env::var("UNUSED_INTEGRATION_EXPECTED")
                    .expect("expected value")
                    .parse::<i32>()
                    .expect("integer expected value");
                {transitive_assertion}
                {native_assertion}

                let output = std::process::Command::new(env!("CARGO_BIN_EXE_app"))
                    .output()
                    .expect("package binary should run");
                assert!(output.status.success());
                assert_eq!(
                    String::from_utf8(output.stdout)
                        .expect("UTF-8 output")
                        .trim()
                        .parse::<i32>()
                        .expect("integer binary output"),
                    expected,
                );
            }}
        "#,
    );
    let mut project = project()
        .at(&format!("unused-workspace-integration-{name}"))
        .file(".cargo/config.toml", "[unstable]\nrelink-only = true\n")
        .file("Cargo.toml", &root_manifest)
        .file("src/lib.rs", "pub fn package_marker() {}")
        .file(
            "src/main.rs",
            &format!("fn main() {{ println!(\"{{}}\", {dependency_name}::value()); }}"),
        )
        .file("dep/Cargo.toml", dependency_manifest)
        .file("dep/src/lib.rs", &dependency_source(1))
        .file("tests/integration.rs", &integration_source);

    if helper_required {
        project = project
            .file(
                "helper/Cargo.toml",
                r#"
                    [package]
                    name = "helper"
                    version = "0.1.0"
                    edition = "2024"

                    [dependencies]
                    dep = { path = "../dep", features = ["extra"] }
                "#,
            )
            .file(
                "helper/src/lib.rs",
                "pub fn value() -> i32 { dep::value() }",
            );
    }
    if transitive_build_script {
        project = project
            .file(
                "native/Cargo.toml",
                r#"
                    [package]
                    name = "native"
                    version = "0.1.0"
                    edition = "2024"
                    build = "build.rs"
                "#,
            )
            .file("native/src/lib.rs", "pub fn marker() -> i32 { 0 }");
        if case == WorkspaceIntegrationReuse::NativeTransitiveBuildScript {
            project = project
                .file(
                    "native/build.rs",
                    r#"
                        use std::env;
                        use std::path::PathBuf;
                        use std::process::Command;

                        fn main() {
                            let out_dir = PathBuf::from(
                                env::var_os("OUT_DIR").expect("OUT_DIR should be set"),
                            );
                            let object = out_dir.join("native.o");
                            let archive = out_dir.join("libnative.a");
                            assert!(
                                Command::new("cc")
                                    .args(["-c", "native.c", "-o"])
                                    .arg(&object)
                                    .status()
                                    .expect("cc should run")
                                    .success()
                            );
                            assert!(
                                Command::new("ar")
                                    .arg("rcs")
                                    .arg(&archive)
                                    .arg(&object)
                                    .status()
                                    .expect("ar should run")
                                    .success()
                            );
                            println!("cargo::rerun-if-changed=native.c");
                            println!("cargo::rustc-link-search=native={}", out_dir.display());
                        }
                    "#,
                )
                .file("native/native.c", "int native_value(void) { return 1; }");
        } else {
            project = project.file(
                "native/build.rs",
                r#"
                    fn main() {
                        println!("cargo::rustc-check-cfg=cfg(harmless_build_script)");
                        println!("cargo::rustc-cfg=harmless_build_script");
                    }
                "#,
            );
        }
    }
    if case == WorkspaceIntegrationReuse::DependencyBuildScript {
        project = project.file(
            "dep/build.rs",
            r#"fn main() { println!("cargo::rerun-if-changed=build.rs"); }"#,
        );
    }
    if case == WorkspaceIntegrationReuse::RootNativeLink {
        project = project.file(
            "build.rs",
            r#"fn main() { println!("cargo::rustc-link-arg-tests=-Wl,-rpath,/tmp"); }"#,
        );
    }
    let project = project.build();
    let log = project.root().join("relink-wrapper.log");
    let run = |expected| {
        project
            .cargo("-Zohm-defaults test --test integration -j2")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("UNUSED_INTEGRATION_EXPECTED", expected)
            .run();
    };

    run("1");
    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    project.change_file("dep/src/lib.rs", &dependency_source(2));
    if case == WorkspaceIntegrationReuse::NativeTransitiveBuildScript {
        project.change_file("native/native.c", "int native_value(void) { return 2; }");
    }
    if helper_required {
        // The testsuite compiler cannot reuse old helper metadata across the
        // wrapper's emulated public-hash cutoff.
        project.change_file(
            "helper/src/lib.rs",
            "pub fn value() -> i32 { dep::value() }\n",
        );
    }
    if case == WorkspaceIntegrationReuse::ChangedTestSource {
        project.change_file(
            "tests/integration.rs",
            &format!(
                "{integration_source}\n#[test] fn now_uses_dependency() {{ \
                 assert_eq!(dep::value(), std::env::var(\"UNUSED_INTEGRATION_EXPECTED\")\
                 .expect(\"expected value\").parse::<i32>().expect(\"integer\")); }}\n"
            ),
        );
    }
    run("2");

    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(
        invocations.lines().any(|line| line == "compile:dep"),
        "the edited workspace dependency must recompile: {invocations}"
    );

    let integration_rebuilt = invocations
        .lines()
        .any(|line| line.ends_with(":integration"));
    if matches!(
        case,
        WorkspaceIntegrationReuse::Unlinked
            | WorkspaceIntegrationReuse::HarmlessTransitiveBuildScript
    ) {
        assert_integration_was_only_relinked(&invocations);

        fs::write(&log, "").expect("clear wrapper log");
        run("2");
        assert!(
            fs::read_to_string(&log)
                .expect("wrapper log")
                .lines()
                .all(|line| !line.ends_with(":integration")),
            "a second invocation must preserve the reused integration executable"
        );

        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        project.change_file("dep/src/lib.rs", "pub fn value() -> i32 {");
        fs::write(&log, "").expect("clear wrapper log");
        project
            .cargo("-Zohm-defaults test --test integration -j2")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("UNUSED_INTEGRATION_EXPECTED", "2")
            .with_status(101)
            .with_stderr_data(str![[r#"
...
[ERROR] this file contains an unclosed delimiter
...
[ERROR] could not compile `dep` (lib) due to 1 previous error

"#]])
            .run();
        assert!(
            fs::read_to_string(&log)
                .expect("wrapper log")
                .lines()
                .all(|line| !line.ends_with(":integration")),
            "a failed dependency must not reuse or rebuild its downstream test"
        );

        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        project.change_file("dep/src/lib.rs", &dependency_source(3));
        fs::write(&log, "").expect("clear wrapper log");
        run("3");
        assert!(
            fs::read_to_string(&log)
                .expect("wrapper log")
                .lines()
                .any(|line| line == "compile:dep"),
            "a successful retry must recompile the failed producer before running the test"
        );
    } else {
        assert!(
            integration_rebuilt,
            "{name} must conservatively rebuild or relink the integration executable: \
             {invocations}"
        );

        if case == WorkspaceIntegrationReuse::ChangedTestSource {
            let manifest = project
                .glob("target/debug/build/app/*/out/integration-*.rlink-cache.json")
                .map(Result::unwrap)
                .next()
                .expect("integration relink cache");
            let cache: serde_json::Value =
                serde_json::from_slice(&fs::read(&manifest).expect("relink cache contents"))
                    .expect("valid relink cache");
            assert!(
                cache["unused_extern_names"]
                    .as_array()
                    .is_some_and(|names| names.iter().all(|name| name != "dep")),
                "recompiled integration source must invalidate unused workspace proof"
            );

            if is_coarse_mtime() {
                sleep_ms(1000);
            }
            project.change_file("dep/src/lib.rs", &dependency_source(3));
            fs::write(&log, "").expect("clear wrapper log");
            run("3");
            let invocations = fs::read_to_string(&log).expect("wrapper log");
            assert!(
                invocations
                    .lines()
                    .any(|line| line.ends_with(":integration")),
                "a now-used workspace dependency must relink the integration executable: \
                 {invocations}"
            );
        }
    }
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_relinks_without_recompilation() {
    assert_workspace_integration_dependency_reuse(WorkspaceIntegrationReuse::Unlinked);
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_relinks_transitive_library() {
    assert_workspace_integration_dependency_reuse(WorkspaceIntegrationReuse::Transitive);
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_relinks_renamed_library() {
    assert_workspace_integration_dependency_reuse(WorkspaceIntegrationReuse::Renamed);
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_rejects_dependency_build_script() {
    assert_workspace_integration_dependency_reuse(WorkspaceIntegrationReuse::DependencyBuildScript);
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_allows_harmless_transitive_build_script() {
    assert_workspace_integration_dependency_reuse(
        WorkspaceIntegrationReuse::HarmlessTransitiveBuildScript,
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_relinks_transitive_native_archive() {
    assert_workspace_integration_dependency_reuse(
        WorkspaceIntegrationReuse::NativeTransitiveBuildScript,
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[cargo_test(requires = "cc", requires = "ar")]
fn unused_package_library_relinks_native_input_from_driver_environment() {
    let wrapper = relink_only_wrapper();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file(
            ".cargo/config.toml",
            r#"[env]
LIBRARY_PATH = { value = "vendor", relative = true, force = true }
"#,
        )
        .file("src/lib.rs", "pub struct Original;")
        .file("vendor/choice.c", "int choice(void) { return 17; }")
        .file(
            "tests/integration.rs",
            r#"
                #[link(name = "ohm_native_choice", kind = "static", modifiers = "-bundle")]
                unsafe extern "C" { fn choice() -> i32; }
                #[test]
                fn reads_current_native_input() {
                    let expected: i32 = std::env::var("EXPECTED").unwrap().parse().unwrap();
                    assert_eq!(unsafe { choice() }, expected);
                }
            "#,
        )
        .build();
    let archive = || {
        p.process("cc")
            .args(&["-c", "vendor/choice.c", "-o", "vendor/choice.o"])
            .run();
        p.process("ar")
            .args(&["crs", "vendor/libohm_native_choice.a", "vendor/choice.o"])
            .run();
    };
    let test = |expected| {
        let mut cmd = p.cargo("-Zohm-defaults test --test integration");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", p.root().join("compiler.log"))
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("EXPECTED", expected);
        cmd
    };

    archive();
    test("17").run();
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("vendor/choice.c", "int choice(void) { return 29; }");
    archive();
    p.change_file("src/lib.rs", "pub struct Edited;");
    test("29").run();
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("vendor/libohm_native_choice.a", "malformed native input");
    p.change_file("src/lib.rs", "pub struct Original;");
    test("29")
        .with_status(101)
        .with_stderr_contains("[..]linking with [..] failed[..]")
        .run();
}

#[cfg(unix)]
#[cargo_test(requires = "cc", requires = "ar")]
fn unused_package_library_relinks_with_dependency_search_path() {
    let wrapper = relink_only_wrapper();
    let app_source =
        |n| format!("extern crate middle; pub fn value() -> i32 {{ middle::value() + {n} }}");
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[workspace]\nmembers = ['middle', 'provider']\n[dependencies]\nmiddle = {{ path = 'middle' }}",
                basic_manifest("app", "0.1.0")
            ),
        )
        .file("src/lib.rs", &app_source(1))
        .file(
            "middle/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nprovider = {{ path = '../provider' }}",
                basic_lib_manifest("middle")
            ),
        )
        .file(
            "middle/src/lib.rs",
            "extern crate provider; pub fn value() -> i32 { provider::value() }",
        )
        .file("provider/Cargo.toml", &basic_lib_manifest("provider"))
        .file("provider/src/lib.rs", "pub fn value() -> i32 { 1 }")
        .file("provider/value", "17")
        .file(
            "provider/build.rs",
            r#"
                use std::{env, fs, path::PathBuf, process::Command};
                fn main() {
                    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                    println!("cargo::rerun-if-changed=value");
                    println!("cargo::rustc-link-search=native={}", out.display());
                    let value = fs::read_to_string("value").unwrap();
                    if value == "malformed" {
                        fs::write(out.join("libchoice.a"), "malformed archive").unwrap();
                    } else {
                        let source = format!("int choice(void) {{ return {value}; }}");
                        fs::write(out.join("choice.c"), source).unwrap();
                        let run = |tool, args: &[&str]| {
                            assert!(Command::new(tool).args(args).current_dir(&out)
                                .status().unwrap().success());
                        };
                        run("cc", &["-c", "choice.c"]);
                        run("ar", &["crs", "libchoice.a", "choice.o"]);
                    }
                }
            "#,
        )
        .file(
            "tests/integration.rs",
            r#"
                #[link(name = "choice", kind = "static")]
                unsafe extern "C" { fn choice() -> i32; }
                #[test]
                fn reads_native_provider() {
                    let expected: i32 = std::env::var("EXPECTED").unwrap().parse().unwrap();
                    assert_eq!(unsafe { choice() }, expected);
                }
            "#,
        )
        .build();
    let cargo = |args: &str| {
        let mut cmd = p.cargo(args);
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", p.root().join("compiler.log"))
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1");
        cmd
    };
    let stage = |provider, app_value| {
        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        // Publish the archive in a separate command, so the script is already
        // fresh when the unused package library changes.
        p.change_file("provider/value", provider);
        cargo("-Zohm-defaults build -p provider").run();
        p.change_file("src/lib.rs", &app_source(app_value));
    };
    let test = "-Zohm-defaults test --test integration";
    cargo(test).env("EXPECTED", "17").run();
    stage("29", 2);
    cargo(test).env("EXPECTED", "29").run();
    stage("malformed", 3);
    cargo(test)
        .env("EXPECTED", "29")
        .with_status(101)
        .with_stderr_contains("[..]linking with [..] failed[..]")
        .run();
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_rejects_root_native_link() {
    assert_workspace_integration_dependency_reuse(WorkspaceIntegrationReuse::RootNativeLink);
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_rejects_transitive_global_allocator() {
    assert_workspace_integration_dependency_reuse(WorkspaceIntegrationReuse::GlobalAllocator);
}

#[cargo_test]
#[cfg(not(windows))]
fn unused_workspace_integration_invalidates_changed_test_source() {
    assert_workspace_integration_dependency_reuse(WorkspaceIntegrationReuse::ChangedTestSource);
}

#[cfg(not(windows))]
#[derive(Clone, Copy, PartialEq)]
enum ChangedPublicIntegrationReuse {
    Unused,
    DirectlyUsed,
    TransitiveDevelopmentDependency,
    NativeLinkInput,
    ChangedTestSource,
    FailureAfterMetadata,
    DeniedWarnings,
}

#[cfg(not(windows))]
fn assert_changed_public_integration_dependency(case: ChangedPublicIntegrationReuse) {
    const INITIAL_HASH: &str = "00000000000000000000000000000000";
    const ADDED_ITEM_HASH: &str = "11111111111111111111111111111111";
    const REPLACED_PROVIDER_HASH: &str = "22222222222222222222222222222222";
    const REMOVED_ITEM_HASH: &str = "33333333333333333333333333333333";
    const RECOVERED_HASH: &str = "44444444444444444444444444444444";

    let wrapper = relink_only_wrapper();
    let name = match case {
        ChangedPublicIntegrationReuse::Unused => "unused",
        ChangedPublicIntegrationReuse::DirectlyUsed => "directly-used",
        ChangedPublicIntegrationReuse::TransitiveDevelopmentDependency => "transitive-dev",
        ChangedPublicIntegrationReuse::NativeLinkInput => "native-link-input",
        ChangedPublicIntegrationReuse::ChangedTestSource => "changed-test-source",
        ChangedPublicIntegrationReuse::FailureAfterMetadata => "failure-after-metadata",
        ChangedPublicIntegrationReuse::DeniedWarnings => "denied-warnings",
    };
    let transitive = case == ChangedPublicIntegrationReuse::TransitiveDevelopmentDependency;
    let manifest = format!(
        r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"

            {dev_dependency}
        "#,
        dev_dependency = if transitive {
            "[dev-dependencies]\nhelper = { path = \"helper\" }"
        } else {
            ""
        },
    );
    let original_library = |value| {
        format!(
            "#[inline(never)] pub fn value() -> i32 {{ {value} }}\n\
             pub fn original_provider<T: Copy>(value: T) -> T {{ value }}\n"
        )
    };
    let added_library = |value| {
        format!(
            "{}pub const ADDED_PUBLIC_ITEM: i32 = 40;\n\
             pub fn newly_exported<T: Copy>(value: T) -> T {{ value }}\n",
            original_library(value)
        )
    };
    let replaced_library = |value, retain_added_item| {
        format!(
            "#[inline(never)] pub fn value() -> i32 {{ {value} }}\n\
             pub fn replacement_provider<T: Copy>(value: T) -> T {{ value }}\n\
             {added_item}",
            added_item = if retain_added_item {
                "pub const ADDED_PUBLIC_ITEM: i32 = 40;\n"
            } else {
                ""
            },
        )
    };
    let direct_assertion = match case {
        ChangedPublicIntegrationReuse::DirectlyUsed => "assert_eq!(app::value(), expected);",
        ChangedPublicIntegrationReuse::TransitiveDevelopmentDependency => {
            "assert_eq!(helper::value(), expected);"
        }
        _ => "",
    };
    let integration_source = format!(
        r#"
            #[test]
            fn observes_current_binary_and_dependencies() {{
                let expected = std::env::var("UNUSED_INTEGRATION_EXPECTED")
                    .expect("expected value")
                    .parse::<i32>()
                    .expect("integer expected value");
                {direct_assertion}

                let output = std::process::Command::new(env!("CARGO_BIN_EXE_app"))
                    .output()
                    .expect("package binary should run");
                assert!(output.status.success());
                assert_eq!(
                    String::from_utf8(output.stdout)
                        .expect("UTF-8 output")
                        .trim()
                        .parse::<i32>()
                        .expect("integer binary output"),
                    expected,
                );
            }}
        "#,
    );

    let mut project = project()
        .at(&format!("changed-public-integration-{name}"))
        .file(".cargo/config.toml", "[unstable]\nrelink-only = true\n")
        .file("Cargo.toml", &manifest)
        .file("src/lib.rs", &original_library(1))
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", app::original_provider(app::value())); }",
        )
        .file("tests/integration.rs", &integration_source);
    if transitive {
        project = project
            .file(
                "helper/Cargo.toml",
                r#"
                    [package]
                    name = "helper"
                    version = "0.1.0"
                    edition = "2024"

                    [dependencies]
                    app = { path = ".." }
                "#,
            )
            .file(
                "helper/src/lib.rs",
                "pub fn value() -> i32 { app::value() }",
            );
    }
    if case == ChangedPublicIntegrationReuse::NativeLinkInput {
        project = project.file(
            "build.rs",
            r#"fn main() { println!("cargo::rustc-link-arg-tests=-Wl,-rpath,/tmp"); }"#,
        );
    }
    let project = project.build();
    let log = project.root().join("relink-wrapper.log");
    let run = |expected: &str, public_api_hash: &str| {
        project
            .cargo("-Zohm-defaults test --test integration -j2")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("UNUSED_INTEGRATION_EXPECTED", expected)
            .env("UNUSED_INTEGRATION_PUBLIC_HASH", public_api_hash)
            .run();
    };

    run("1", INITIAL_HASH);
    let previous_hash_path = project
        .glob("target/debug/build/app/*/fingerprint/lib-app.public-api-hash")
        .map(Result::unwrap)
        .next()
        .expect("package public API hash");
    let initial_hash = fs::read(&previous_hash_path).expect("initial public API hash");

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    project.change_file("src/lib.rs", &added_library(2));
    if transitive {
        // Ordinary testsuite rustc cannot reuse metadata for the old app crate instance.
        project.change_file(
            "helper/src/lib.rs",
            "pub fn value() -> i32 { app::value() }\n",
        );
    }
    if case == ChangedPublicIntegrationReuse::ChangedTestSource {
        project.change_file(
            "tests/integration.rs",
            &format!(
                "{integration_source}\n#[test] fn now_uses_package_library() {{ \
                 assert_eq!(app::value(), std::env::var(\"UNUSED_INTEGRATION_EXPECTED\")\
                 .expect(\"expected value\").parse::<i32>().expect(\"integer\")); }}\n"
            ),
        );
    }
    if case == ChangedPublicIntegrationReuse::FailureAfterMetadata {
        let metadata_marker = project.root().join("producer-metadata-emitted");
        project
            .cargo("-Zohm-defaults test --test integration -j2")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("UNUSED_INTEGRATION_EXPECTED", "2")
            .env("UNUSED_INTEGRATION_PUBLIC_HASH", ADDED_ITEM_HASH)
            .env("UNUSED_INTEGRATION_FAIL_AFTER_METADATA", &metadata_marker)
            .with_status(101)
            .with_stderr_data(str![[r#"
...
[ERROR] could not compile `app` (lib)
...
"#]])
            .run();
        assert!(
            metadata_marker.exists(),
            "the producer must fail only after publishing changed metadata"
        );
        let invocations = fs::read_to_string(&log).expect("post-metadata failure wrapper log");
        assert!(invocations.lines().any(|line| line == "compile:app"));
        assert!(
            invocations
                .lines()
                .all(|line| !line.ends_with(":integration")),
            "an integration executable must not run after its producer fails post-metadata: \
             {invocations}"
        );

        fs::write(&log, "").expect("clear post-metadata recovery log");
        run("2", ADDED_ITEM_HASH);
        assert!(
            fs::read_to_string(&log)
                .expect("post-metadata recovery wrapper log")
                .lines()
                .any(|line| line == "compile:app"),
            "recovery must retry a producer that previously failed after metadata"
        );
        return;
    }
    if case == ChangedPublicIntegrationReuse::DeniedWarnings {
        project.change_file(
            "src/lib.rs",
            &format!("{}fn unused_warning() {{}}\n", added_library(2)),
        );
        project
            .cargo("-Zohm-defaults test --test integration -j2")
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .arg("--config")
            .arg("build.warnings='deny'")
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("UNUSED_INTEGRATION_EXPECTED", "2")
            .env("UNUSED_INTEGRATION_PUBLIC_HASH", ADDED_ITEM_HASH)
            .with_status(101)
            .with_stderr_data(str![[r#"
...
[WARNING] function `unused_warning` is never used
...
[ERROR] `app` (lib) generated 1 warning
[ERROR] warnings are denied by `build.warnings` configuration
...
"#]])
            .run();
        let invocations = fs::read_to_string(&log).expect("denied-warning wrapper log");
        assert!(invocations.lines().any(|line| line == "compile:app"));
        assert!(
            invocations
                .lines()
                .all(|line| !line.ends_with(":integration")),
            "warnings denied after metadata must prevent integration execution: {invocations}"
        );

        fs::write(&log, "").expect("clear denied-warning recovery log");
        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        project.change_file("src/lib.rs", &added_library(2));
        run("2", ADDED_ITEM_HASH);
        return;
    }
    run("2", ADDED_ITEM_HASH);

    let changed_hash = fs::read(&previous_hash_path).expect("changed public API hash");
    assert_ne!(
        initial_hash, changed_hash,
        "the producer must actually transition to BuiltChanged"
    );
    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(
        invocations.lines().any(|line| line == "compile:app"),
        "the changed producer library must recompile: {invocations}"
    );
    assert!(
        invocations.lines().any(|line| line == "compile-link:app"),
        "the package CLI must rebuild against the new public API: {invocations}"
    );
    let integration_rebuilt = invocations
        .lines()
        .any(|line| line.ends_with(":integration"));
    if case != ChangedPublicIntegrationReuse::Unused {
        assert!(
            integration_rebuilt,
            "{name} must conservatively rebuild the integration executable: {invocations}"
        );

        if case == ChangedPublicIntegrationReuse::ChangedTestSource {
            let integration_manifest = project
                .glob("target/debug/build/app/*/out/integration-*.rlink-cache.json")
                .map(Result::unwrap)
                .next()
                .expect("integration relink cache");
            let cache: serde_json::Value = serde_json::from_slice(
                &fs::read(&integration_manifest).expect("relink cache contents"),
            )
            .expect("valid relink cache");
            assert!(
                cache["unused_extern_names"]
                    .as_array()
                    .is_some_and(|names| names.iter().all(|name| name != "app")),
                "newly used package library must invalidate previous compiler proof"
            );
        }
        return;
    }

    assert_integration_was_only_relinked(&invocations);

    fs::write(&log, "").expect("clear generic-provider log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    project.change_file("src/lib.rs", &replaced_library(3, true));
    project.change_file(
        "src/main.rs",
        "fn main() { println!(\"{}\", app::replacement_provider(app::value())); }",
    );
    run("3", REPLACED_PROVIDER_HASH);
    let invocations = fs::read_to_string(&log).expect("generic-provider wrapper log");
    assert!(invocations.lines().any(|line| line == "compile:app"));
    assert!(invocations.lines().any(|line| line == "compile-link:app"));
    assert_integration_was_only_relinked(&invocations);

    fs::write(&log, "").expect("clear removed-public-item log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    project.change_file("src/lib.rs", &replaced_library(4, false));
    run("4", REMOVED_ITEM_HASH);
    let invocations = fs::read_to_string(&log).expect("removed-public-item wrapper log");
    assert!(invocations.lines().any(|line| line == "compile:app"));
    assert!(invocations.lines().any(|line| line == "compile-link:app"));
    assert_integration_was_only_relinked(&invocations);

    fs::write(&log, "").expect("clear producer-failure log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    project.change_file("src/lib.rs", "pub fn value() -> i32 {");
    project
        .cargo("-Zohm-defaults test --test integration -j2")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
        .env("UNUSED_INTEGRATION_EXPECTED", "4")
        .env("UNUSED_INTEGRATION_PUBLIC_HASH", RECOVERED_HASH)
        .with_status(101)
        .with_stderr_data(str![[r#"
...
[ERROR] this file contains an unclosed delimiter
...
[ERROR] could not compile `app` (lib) due to 1 previous error

"#]])
        .run();
    assert!(
        fs::read_to_string(&log)
            .expect("failed producer wrapper log")
            .lines()
            .all(|line| !line.ends_with(":integration")),
        "a failed producer must never reuse or run a downstream integration target"
    );

    fs::write(&log, "").expect("clear recovery log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    project.change_file("src/lib.rs", &replaced_library(5, false));
    run("5", RECOVERED_HASH);
    assert!(
        fs::read_to_string(&log)
            .expect("recovered producer wrapper log")
            .lines()
            .any(|line| line == "compile:app"),
        "a successful retry must rebuild its previously failing producer"
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn changed_unused_package_public_api_relinks_without_recompiling_integration_test() {
    assert_changed_public_integration_dependency(ChangedPublicIntegrationReuse::Unused);
}

#[cargo_test]
#[cfg(not(windows))]
fn changed_directly_used_package_public_api_rebuilds_integration_test() {
    assert_changed_public_integration_dependency(ChangedPublicIntegrationReuse::DirectlyUsed);
}

#[cargo_test]
#[cfg(not(windows))]
fn changed_transitive_package_public_api_rebuilds_integration_test() {
    assert_changed_public_integration_dependency(
        ChangedPublicIntegrationReuse::TransitiveDevelopmentDependency,
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn changed_package_public_api_with_native_link_inputs_rebuilds_integration_test() {
    assert_changed_public_integration_dependency(ChangedPublicIntegrationReuse::NativeLinkInput);
}

#[cargo_test]
#[cfg(not(windows))]
fn changed_integration_source_rebuilds_after_package_public_api_change() {
    assert_changed_public_integration_dependency(ChangedPublicIntegrationReuse::ChangedTestSource);
}

#[cargo_test]
#[cfg(not(windows))]
fn changed_unused_package_producer_failure_after_metadata_stops_integration_test() {
    assert_changed_public_integration_dependency(
        ChangedPublicIntegrationReuse::FailureAfterMetadata,
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn changed_unused_package_denied_warnings_stop_integration_test() {
    assert_changed_public_integration_dependency(ChangedPublicIntegrationReuse::DeniedWarnings);
}

#[cfg(not(windows))]
#[derive(Clone, Copy, PartialEq)]
enum UnsafeIntegrationReuse {
    BuildScriptLinkerArgument,
    CompilerLinkerArgument,
    UnsupportedCompiler,
    ConflictingCompilerReports,
    MalformedCompilerReport,
}

#[cfg(not(windows))]
fn assert_unsafe_integration_dependency_is_relinked(case: UnsafeIntegrationReuse) {
    let wrapper = relink_only_wrapper();
    let name = match case {
        UnsafeIntegrationReuse::BuildScriptLinkerArgument => "build-script-linker-argument",
        UnsafeIntegrationReuse::CompilerLinkerArgument => "compiler-linker-argument",
        UnsafeIntegrationReuse::UnsupportedCompiler => "unsupported-compiler",
        UnsafeIntegrationReuse::ConflictingCompilerReports => "conflicting-compiler-reports",
        UnsafeIntegrationReuse::MalformedCompilerReport => "malformed-compiler-report",
    };
    let mut project = project()
        .at(&format!("unsafe-integration-{name}"))
        .file(".cargo/config.toml", "[unstable]\nrelink-only = true\n")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 1 }")
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", app::value()); }",
        )
        .file(
            "tests/integration.rs",
            r#"
                #[test]
                fn executes_current_binary() {
                    let output = std::process::Command::new(env!("CARGO_BIN_EXE_app"))
                        .output()
                        .expect("package binary should run");
                    assert!(output.status.success());
                    assert_eq!(
                        String::from_utf8(output.stdout).expect("UTF-8 output").trim(),
                        std::env::var("UNUSED_INTEGRATION_EXPECTED").expect("expected value"),
                    );
                }
            "#,
        );
    if case == UnsafeIntegrationReuse::BuildScriptLinkerArgument {
        project = project.file(
            "build.rs",
            r#"fn main() { println!("cargo::rustc-link-arg-tests=-Wl,-rpath,/tmp"); }"#,
        );
    }
    let project = project.build();
    let log = project.root().join("relink-wrapper.log");

    let run = |expected: &str| {
        let mut command = project.cargo("-Zohm-defaults test --test integration -j2");
        command
            .masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_EXPECTED", expected);
        match case {
            UnsafeIntegrationReuse::BuildScriptLinkerArgument => {
                command.env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1");
            }
            UnsafeIntegrationReuse::CompilerLinkerArgument => {
                command
                    .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
                    .env("RUSTFLAGS", "-Clink_arg=-Wl,-rpath,/tmp");
            }
            UnsafeIntegrationReuse::UnsupportedCompiler => {
                command.env("UNUSED_INTEGRATION_UNSUPPORTED_COMPILER", "1");
            }
            UnsafeIntegrationReuse::ConflictingCompilerReports => {
                command
                    .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
                    .env("UNUSED_INTEGRATION_CONFLICTING_PROOF", "1");
            }
            UnsafeIntegrationReuse::MalformedCompilerReport => {
                command
                    .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
                    .env("UNUSED_INTEGRATION_MALFORMED_PROOF", "1");
            }
        }
        command.run();
    };

    run("1");
    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    project.change_file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 2 }");
    run("2");

    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(
        invocations
            .lines()
            .any(|line| matches!(line, "link:integration" | "compile-link:integration")),
        "{name} must conservatively relink the integration executable: {invocations}"
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn build_script_linker_arguments_disable_unused_integration_reuse() {
    assert_unsafe_integration_dependency_is_relinked(
        UnsafeIntegrationReuse::BuildScriptLinkerArgument,
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn compiler_linker_arguments_disable_unused_integration_reuse() {
    assert_unsafe_integration_dependency_is_relinked(
        UnsafeIntegrationReuse::CompilerLinkerArgument,
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn unsupported_compiler_disables_unused_integration_reuse() {
    assert_unsafe_integration_dependency_is_relinked(UnsafeIntegrationReuse::UnsupportedCompiler);
}

#[cargo_test]
#[cfg(not(windows))]
fn conflicting_compiler_reports_disable_unused_integration_reuse() {
    assert_unsafe_integration_dependency_is_relinked(
        UnsafeIntegrationReuse::ConflictingCompilerReports,
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn malformed_compiler_report_disables_unused_integration_reuse() {
    assert_unsafe_integration_dependency_is_relinked(
        UnsafeIntegrationReuse::MalformedCompilerReport,
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn cyclic_development_dependency_still_relinks_integration_test() {
    let wrapper = relink_only_wrapper();
    let p = project()
        .at("cyclic-integration-package-library")
        .file(".cargo/config.toml", "[unstable]\nrelink-only = true\n")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dev-dependencies]
                helper = { path = "helper" }
            "#,
        )
        .file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 1 }")
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", app::value()); }",
        )
        .file(
            "helper/Cargo.toml",
            r#"
                [package]
                name = "helper"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                app = { path = ".." }
            "#,
        )
        .file(
            "helper/src/lib.rs",
            "pub fn value() -> i32 { app::value() }",
        )
        .file(
            "tests/integration.rs",
            r#"
                #[test]
                fn observes_transitive_package_library() {
                    let expected = std::env::var("UNUSED_INTEGRATION_EXPECTED")
                        .expect("expected value")
                        .parse::<i32>()
                        .expect("integer expected value");
                    assert_eq!(helper::value(), expected);
                }
            "#,
        )
        .build();
    let log = p.root().join("relink-wrapper.log");

    p.cargo("-Zohm-defaults test --test integration -j2")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
        .env("UNUSED_INTEGRATION_EXPECTED", "1")
        .run();

    let integration_manifest = p
        .glob("target/debug/build/app/*/out/integration-*.rlink-cache.json")
        .map(Result::unwrap)
        .next()
        .expect("integration relink cache");
    let cache: serde_json::Value = serde_json::from_slice(
        &fs::read(&integration_manifest).expect("integration relink cache contents"),
    )
    .expect("valid integration relink cache");
    assert!(
        cache.get("unused_extern_names").is_none(),
        "a package library reached through a development dependency must not acquire reuse proof"
    );

    fs::write(&log, "").expect("clear wrapper log");
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("src/lib.rs", "#[inline(never)] pub fn value() -> i32 { 2 }");
    // The testsuite's ordinary rustc cannot reuse `helper` across the emulated
    // public-hash cutoff, so rebuild its metadata for the new crate instance.
    p.change_file(
        "helper/src/lib.rs",
        "pub fn value() -> i32 { app::value() }\n",
    );
    p.cargo("-Zohm-defaults test --test integration -j2")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
        .env("UNUSED_INTEGRATION_EXPECTED", "2")
        .run();

    let invocations = fs::read_to_string(&log).expect("wrapper log");
    assert!(
        invocations.lines().any(|line| line == "link:integration"),
        "a package library reached through a development dependency must remain linked: \
         {invocations}"
    );
}

#[cargo_test]
#[cfg(not(windows))]
fn relink_only_reuses_root_codegen_after_separate_transitive_dependency_build() {
    let wrapper = relink_only_wrapper();
    let p = project()
        .at("transitive-relink-only")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", middle::value()); }",
        )
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "../dep" }
            "#,
        )
        .file(
            "middle/src/lib.rs",
            "pub fn value() -> i32 { dep::value() }",
        )
        .file(
            "dep/Cargo.toml",
            r#"
                [package]
                name = "dep"
                version = "0.1.0"
                edition = "2024"
                build = "build.rs"
            "#,
        )
        .file(
            "dep/build.rs",
            r#"
                use std::env;
                use std::path::PathBuf;
                use std::process::Command;

                fn main() {
                    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                    let object = out_dir.join("native.o");
                    let archive = out_dir.join("libnative.a");
                    assert!(
                        Command::new("cc")
                            .args(["-c", "native.c", "-o"])
                            .arg(&object)
                            .status()
                            .unwrap()
                            .success()
                    );
                    assert!(
                        Command::new("ar")
                            .arg("rcs")
                            .arg(&archive)
                            .arg(&object)
                            .status()
                            .unwrap()
                            .success()
                    );
                    println!("cargo::rerun-if-changed=native.c");
                    println!("cargo::rustc-link-search=native={}", out_dir.display());
                    println!("cargo::rustc-link-lib=static=native");
                }
            "#,
        )
        .file(
            "dep/src/lib.rs",
            r#"
                unsafe extern "C" {
                    fn native_value() -> i32;
                }

                pub fn value() -> i32 {
                    // SAFETY: `native_value` is provided by the build-script archive.
                    unsafe { native_value() }
                }
            "#,
        )
        .file("dep/native.c", "int native_value(void) { return 1; }")
        .build();
    let log = p.root().join("relink-wrapper.log");

    p.cargo("-Zrelink-only build")
        .masquerade_as_nightly_cargo(&["relink-only"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "compile:build_script_build\ncompile:dep\ncompile:middle\ncompile-link:app\n"
    );

    fs::write(&log, "").unwrap();
    if is_coarse_mtime() {
        sleep_ms(1000);
    }
    p.change_file("dep/native.c", "int native_value(void) { return 2; }");
    p.cargo("-Zrelink-only build -p dep")
        .masquerade_as_nightly_cargo(&["relink-only"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "compile:dep\n");

    fs::write(&log, "").unwrap();
    p.cargo("-Zrelink-only build")
        .masquerade_as_nightly_cargo(&["relink-only"])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("RUSTFLAGS", "-Zpublic-api-hash")
        .run();
    assert_eq!(fs::read_to_string(&log).unwrap(), "link:app\n");
    p.process(&p.bin("app"))
        .with_stdout_data(str![[r#"
2

"#]])
        .run();
}

/// Exercise real compiler success/failure with deterministic scheduler overlap.
#[cargo_test]
#[cfg(not(windows))]
fn early_native_integration_tests_default_and_fallback() {
    let wrapper = relink_only_wrapper();
    for (case, flags, extra_env, used, fails, overlap, invocations) in [
        ("unused", "", None, false, false, true, 1),
        ("used", "", None, true, false, true, 2),
        (
            "sbom",
            "-Zsbom --config build.sbom=true",
            None,
            true,
            false,
            true,
            2,
        ),
        ("built-library", "", None, true, false, false, 1),
        (
            "missing-proof",
            "",
            Some("EARLY_TEST_MISSING_PROOF"),
            false,
            false,
            true,
            2,
        ),
        (
            "conflicting-proof",
            "",
            Some("UNUSED_INTEGRATION_CONFLICTING_PROOF"),
            false,
            false,
            true,
            2,
        ),
        (
            "malformed-proof",
            "",
            Some("UNUSED_INTEGRATION_MALFORMED_PROOF"),
            false,
            false,
            true,
            2,
        ),
        ("producer-error", "", None, false, true, true, 1),
        ("denied-warning", "", None, false, true, true, 1),
        (
            "opt-out",
            "-Zohm-early-tests=no",
            None,
            false,
            false,
            false,
            1,
        ),
        ("serial", "", None, false, false, false, 1),
    ] {
        let p = project()
            .at(case)
            .file(
                "Cargo.toml",
                "[package]\nname=\"app\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
            )
            .file(
                "src/lib.rs",
                if case == "producer-error" {
                    "compile_error!(\"intentional producer failure\");"
                } else if case == "denied-warning" {
                    "pub fn value() -> u32 { 7 } fn unused() {}"
                } else {
                    "pub fn value() -> u32 { 7 }"
                },
            )
            .file(
                "tests/integration.rs",
                if case == "sbom" {
                    r#"
                        #[test]
                        fn works() {
                            assert_eq!(app::value(), 7);
                            assert!(!include_str!(env!("CARGO_SBOM_PATH")).is_empty());
                        }
                    "#
                } else if used {
                    "#[test] fn works() { assert_eq!(app::value(), 7); }"
                } else {
                    "#[test] fn works() { assert_eq!(2 + 2, 4); }"
                },
            )
            .build();
        let log = p.root().join("wrapper.log");
        let jobs = if case == "serial" { 1 } else { 2 };
        if case == "built-library" {
            p.cargo("-Zohm-defaults -Zheadstart -Zsection-timings build --lib -j2")
                .masquerade_as_nightly_cargo(&["ohm-defaults", "headstart", "section-timings"])
                .env("RUSTC_WRAPPER", &wrapper)
                .env("RELINK_WRAPPER_LOG", &log)
                .env("EARLY_TEST_CONTROL", p.root())
                .run();
        }
        let mut command = p.cargo(&format!(
            "-Zohm-defaults -Zheadstart -Zsection-timings {flags} test --test integration -j{jobs}"
        ));
        if case == "denied-warning" {
            command.arg("--config").arg(r#"build.warnings="deny""#);
        }
        command
            .masquerade_as_nightly_cargo(&[
                "ohm-defaults",
                "headstart",
                "ohm-early-tests",
                "section-timings",
                "sbom",
            ])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("EARLY_TEST_CONTROL", p.root())
            .env("CARGO_LOG", "cargo::compiler::ohm_early_tests=info");
        if overlap {
            command.env("EARLY_TEST_EXPECT_OVERLAP", "1");
        }
        if let Some(key) = extra_env {
            command.env(key, "1");
        }
        if fails {
            command
                .with_status(101)
                .with_stdout_does_not_contain("[..]1 passed[..]")
                .with_stderr_does_not_contain("[..]accepted early integration[..]");
        } else {
            command.with_stdout_contains("[..]1 passed[..]");
            if overlap && invocations == 1 {
                command.with_stderr_contains("[..]accepted early integration[..]");
            } else if invocations == 2 {
                command
                    .with_stderr_contains("[..]retrying integration[..]")
                    .with_stderr_does_not_contain("[..]E0463[..]");
            }
        }
        command.run();
        if fails {
            assert!(
                p.glob("target/debug/build/app/*/out/integration-*.rlink-cache.json")
                    .next()
                    .is_none()
            );
        }
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|line| line.ends_with(":integration"))
                .count(),
            invocations,
            "{case}: {calls}"
        );
        if case == "unused" {
            // The accepted executable is fresh on the next unchanged command.
            fs::write(&log, "").unwrap();
            p.cargo("-Zohm-defaults -Zheadstart -Zsection-timings test --test integration -j2")
                .masquerade_as_nightly_cargo(&["ohm-defaults", "headstart", "section-timings"])
                .env("RUSTC_WRAPPER", &wrapper)
                .env("RELINK_WRAPPER_LOG", &log)
                .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
                .run();
            assert!(fs::read_to_string(&log).unwrap().is_empty());
            // A dependency-only edit still runs full integration-test codegen by default.
            p.change_file("src/lib.rs", "pub fn value() -> u32 { 11 }");
            p.cargo("-Zohm-defaults -Zheadstart -Zsection-timings test --test integration -j2")
                .masquerade_as_nightly_cargo(&["ohm-defaults", "headstart", "section-timings"])
                .env("RUSTC_WRAPPER", &wrapper)
                .env("RELINK_WRAPPER_LOG", &log)
                .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
                .run();
            let calls = fs::read_to_string(&log).unwrap();
            assert_eq!(
                calls
                    .lines()
                    .filter(|line| line.ends_with(":integration"))
                    .collect::<Vec<_>>(),
                ["compile-link:integration"],
                "{calls}"
            );
        }
    }
}

/// Prior proof controls warm admission; current proof controls acceptance.
#[cargo_test]
#[cfg(not(windows))]
fn early_native_integration_tests_warm_evidence_and_fallback() {
    let wrapper = relink_only_wrapper();
    for case in [
        "unused",
        "used",
        "missing-proof",
        "missing-manifest",
        "malformed-manifest",
        "old-version",
        "wrong-executable",
        "stale-executable",
        "opt-out",
        "new-use",
        "embedded-metadata",
        "wrapped-mir",
        "current-missing-proof",
        "producer-error",
        "checked-unused",
        "checked-new-use",
        "checked-missing-proof",
        "checked-other-features",
        "checked-then-unused",
    ] {
        let p = project()
            .at(case)
            .file(
                "Cargo.toml",
                "[package]\nname=\"app\"\nversion=\"0.1.0\"\nedition=\"2024\"\n[features]\nother = []\n",
            )
            .file("src/lib.rs", "pub fn value() -> u32 { 7 }")
            .file(
                "tests/integration.rs",
                if case == "used" {
                    "#[test] fn works() { assert_eq!(app::value(), 7); }"
                } else {
                    "#[test] fn works() { assert_eq!(2 + 2, 4); }"
                },
            )
            .build();
        let log = p.root().join("wrapper.log");
        let mut seed = p.cargo(
            "-Zohm-defaults -Zheadstart -Zsection-timings -Zohm-early-tests=no test --test integration -j2",
        );
        seed.masquerade_as_nightly_cargo(&[
            "ohm-defaults",
            "headstart",
            "section-timings",
            "ohm-early-tests",
        ])
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RELINK_WRAPPER_LOG", &log)
        .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1");
        if case == "wrapped-mir" {
            seed.env("WRAPPED_MIR_CRATE", "app");
        }
        if case == "missing-proof" {
            seed.env("EARLY_TEST_MISSING_PROOF", "1");
        }
        seed.run();
        let manifest = p
            .glob("target/debug/build/app/*/out/integration-*.rlink-cache.json")
            .map(Result::unwrap)
            .next()
            .expect("native integration-test manifest");
        let mut proof: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        match case {
            "missing-manifest" => fs::remove_file(&manifest).unwrap(),
            "malformed-manifest" => fs::write(&manifest, b"{").unwrap(),
            "old-version" | "wrong-executable" | "stale-executable" => {
                match case {
                    "old-version" => proof["version"] = 0.into(),
                    "wrong-executable" => proof["executable"]["path"] = "wrong-executable".into(),
                    "stale-executable" => proof["executable"]["modified_nanos"] = 0.into(),
                    _ => unreachable!(),
                }
                fs::write(&manifest, serde_json::to_vec(&proof).unwrap()).unwrap();
            }
            _ => {}
        }
        fs::write(&log, "").unwrap();
        if is_coarse_mtime() {
            sleep_ms(1000);
        }
        p.change_file(
            "src/lib.rs",
            if case == "producer-error" {
                "compile_error!(\"intentional warm producer failure\");"
            } else if case == "embedded-metadata" {
                "pub const ADDED: u8 = 9;"
            } else {
                "pub fn value() -> u32 { 9 }"
            },
        );
        p.change_file(
            "tests/integration.rs",
            if matches!(
                case,
                "used"
                    | "new-use"
                    | "checked-new-use"
                    | "checked-missing-proof"
                    | "checked-other-features"
                    | "checked-then-unused"
            ) {
                "#[test] fn works() { assert_eq!(app::value(), 9); }"
            } else if matches!(case, "embedded-metadata" | "wrapped-mir") {
                r#"#[test] fn works() {
                    let bytes = include_bytes!(env!("APP_METADATA"));
                    assert!(bytes[..] == std::fs::read(env!("APP_METADATA")).unwrap()[..]);
                }"#
            } else {
                "#[test] fn works() { assert_eq!(3 + 3, 6); }"
            },
        );
        if case.starts_with("checked-") {
            let mut check = p.cargo("-Zohm-defaults -Zheadstart check --test integration -j2");
            check
                .masquerade_as_nightly_cargo(&["ohm-defaults", "headstart"])
                .env("RUSTC_WRAPPER", &wrapper)
                .env("RELINK_WRAPPER_LOG", &log)
                .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1");
            if case == "checked-missing-proof" {
                check.env("EARLY_TEST_MISSING_PROOF", "1");
            }
            if case == "checked-other-features" {
                check.arg("--features=other");
            }
            check.run();
            fs::write(&log, "").unwrap();
            if case == "checked-then-unused" {
                p.change_file(
                    "tests/integration.rs",
                    "#[test] fn works() { assert_eq!(3 + 3, 6); }",
                );
            }
        }
        let overlap = matches!(
            case,
            "unused"
                | "new-use"
                | "embedded-metadata"
                | "wrapped-mir"
                | "current-missing-proof"
                | "producer-error"
                | "checked-unused"
                | "checked-missing-proof"
                | "checked-other-features"
        );
        let retry = matches!(
            case,
            "new-use"
                | "embedded-metadata"
                | "wrapped-mir"
                | "current-missing-proof"
                | "checked-missing-proof"
                | "checked-other-features"
        );
        let mut command =
            p.cargo("-Zohm-defaults -Zheadstart -Zsection-timings test --test integration -j2");
        command
            .masquerade_as_nightly_cargo(&[
                "ohm-defaults",
                "headstart",
                "section-timings",
                "ohm-early-tests",
            ])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RELINK_WRAPPER_LOG", &log)
            .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
            .env("EARLY_TEST_CONTROL", p.root())
            .env("CARGO_LOG", "cargo::compiler::ohm_early_tests=info");
        if overlap {
            command.env("EARLY_TEST_EXPECT_OVERLAP", "1");
        }
        if case == "opt-out" {
            command.arg("-Zohm-early-tests=no");
        }
        if case == "embedded-metadata" {
            let metadata = p
                .glob("target/debug/build/app/*/out/libapp-*.rmeta")
                .map(Result::unwrap)
                .next()
                .expect("package library metadata");
            command.env("APP_METADATA", metadata);
        } else if case == "wrapped-mir" {
            command
                .env("WRAPPED_MIR_CRATE", "app")
                .env("APP_METADATA", p.root().join("wrapped.mir"));
        }
        if case == "current-missing-proof" {
            command.env("EARLY_TEST_MISSING_PROOF", "1");
        }
        if case == "producer-error" {
            command
                .with_status(101)
                .with_stdout_does_not_contain("[..]1 passed[..]");
        } else {
            command.with_stdout_contains("[..]1 passed[..]");
        }
        if matches!(case, "unused" | "checked-unused") {
            command.with_stderr_contains("[..]accepted early integration[..]");
        } else {
            command.with_stderr_does_not_contain("[..]accepted early integration[..]");
        }
        if retry {
            command.with_stderr_contains("[..]retrying integration[..]");
        } else {
            command.with_stderr_does_not_contain("[..]retrying integration[..]");
        }
        command.run();
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|line| line.ends_with(":integration"))
                .count(),
            if retry { 2 } else { 1 },
            "{case}: {calls}"
        );
        if case == "producer-error" {
            assert!(!manifest.exists());
        } else if case == "new-use" {
            let proof: serde_json::Value =
                serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            assert!(
                !proof["unused_extern_names"]
                    .as_array()
                    .unwrap()
                    .contains(&"app".into())
            );
        }
        if case == "checked-then-unused" {
            // A stale negative check hint only defers one native compilation.
            for marker in [
                "library-started",
                "library-finished",
                "test-started",
                "test-finished",
            ] {
                fs::remove_file(p.root().join(marker)).unwrap();
            }
            fs::write(&log, "").unwrap();
            if is_coarse_mtime() {
                sleep_ms(1000);
            }
            p.change_file("src/lib.rs", "pub fn value() -> u32 { 11 }");
            p.change_file(
                "tests/integration.rs",
                "#[test] fn works() { assert_eq!(4 + 4, 8); }",
            );
            p.cargo("-Zohm-defaults -Zheadstart -Zsection-timings test --test integration -j2")
                .masquerade_as_nightly_cargo(&["ohm-defaults", "headstart", "section-timings"])
                .env("RUSTC_WRAPPER", &wrapper)
                .env("RELINK_WRAPPER_LOG", &log)
                .env("UNUSED_INTEGRATION_DEPENDENCY_PROOF", "1")
                .env("EARLY_TEST_CONTROL", p.root())
                .env("EARLY_TEST_EXPECT_OVERLAP", "1")
                .env("CARGO_LOG", "cargo::compiler::ohm_early_tests=info")
                .with_stderr_contains("[..]accepted early integration[..]")
                .with_stdout_contains("[..]1 passed[..]")
                .run();
            assert_eq!(
                fs::read_to_string(&log)
                    .unwrap()
                    .matches(":integration\n")
                    .count(),
                1
            );
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
#[cargo_test(requires = "cc", requires = "ar")]
fn checked_bundled_archive_reopens_the_git_dependency_search_path() {
    use cargo_test_support::git;

    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    if cargo_test_support::process(rustc)
        .args(&["-Zohm-check-relink-inputs", "--print=sysroot"])
        .exec_with_output()
        .is_err()
    {
        return;
    }
    let dep = project()
        .at("native-provider")
        .file("Cargo.toml", &basic_manifest("provider", "0.1.0"))
        .file(
            "src/lib.rs",
            r#"
            unsafe extern "C" { fn native_value() -> i32; }
            pub fn value() -> i32 { unsafe { core::arch::asm!("nop"); native_value() } }
        "#,
        )
        .file(
            "build.rs",
            r#"
            use std::{env, os::unix::fs::symlink, path::PathBuf};
            fn main() {
                let package = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
                let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                let link = out.join("libprobe.a");
                if !link.exists() { symlink(package.join("v7.a"), link).unwrap(); }
                println!("cargo:rerun-if-changed=build.rs");
                println!("cargo:rustc-link-search=native={}", out.display());
                println!("cargo:rustc-link-lib=static=probe");
            }
        "#,
        )
        .build();
    for n in [7, 9] {
        dep.change_file(
            "value.c",
            &format!("int native_value(void) {{ return {n}; }}"),
        );
        dep.process("cc")
            .args(&["-c", "value.c", "-o", "value.o"])
            .run();
        dep.process("ar")
            .args(&["rcs", &format!("v{n}.a"), "value.o"])
            .run();
    }
    let repo = git::init(&dep.root());
    git::add(&repo);
    git::commit(&repo);
    let app = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[dependencies]\nprovider = {{ git = '{}' }}",
                basic_manifest("app", "0.1.0"),
                dep.url()
            ),
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", provider::value()); }",
        )
        .build();
    let run = || {
        let mut cmd = app.cargo("-Zohm-defaults run --quiet");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_TARGET_DIR", app.root().join("target"))
            .env_remove("CARGO_BUILD_BUILD_DIR");
        cmd
    };
    run().with_stdout_data("7\n").run();
    let mut archives = app.glob("target/**/out/libprobe.a");
    let lookup = archives.next().unwrap().unwrap();
    assert!(archives.next().is_none());
    // Only the generated symlink changes. Both of its targets remain immutable
    // files within the very same Git dependency revision.
    let next = fs::read_link(&lookup).unwrap().with_file_name("v9.a");
    fs::remove_file(&lookup).unwrap();
    std::os::unix::fs::symlink(next, lookup).unwrap();
    run().with_stdout_data("9\n").run();
}

#[cargo_test]
fn early_cutoff_respects_the_requested_warning_format() {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[dependencies]\ndep = {{ path = \"dep\" }}",
                basic_manifest("foo", "0.1.0"),
            ),
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "pub fn n() -> u8 { 1 }")
        .file("src/lib.rs", "fn unused() { dep::n(); }")
        .build();
    let check = || {
        let mut cmd = p.cargo("-Zohm-defaults check -v");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper);
        cmd
    };
    check().run();

    p.change_file("dep/src/lib.rs", "pub fn n() -> u8 { 2 }");
    let short = "[..]lib.rs:1:4: [WARNING] function `unused` is never used";
    check()
        .arg("--message-format=short")
        .with_stderr_contains(short)
        .run();

    // A second edit can still reuse the warning now that the layout matches.
    p.change_file("dep/src/lib.rs", "pub fn n() -> u8 { 3 }");
    check()
        .arg("--message-format=short")
        .with_stderr_contains(short)
        .with_stderr_does_not_contain("[..]--crate-name foo [..]")
        .run();

    // Without a warning, either layout can reuse the same output.
    p.change_file("src/lib.rs", "pub fn used() { dep::n(); }");
    check().run();
    p.change_file("dep/src/lib.rs", "pub fn n() -> u8 { 4 }");
    check()
        .arg("--message-format=short")
        .with_stderr_does_not_contain("[..]--crate-name foo [..]")
        .run();
}

#[cargo_test]
fn early_cutoff_rechecks_module_lookup_after_a_library_edit() {
    let wrapper = public_api_hash_wrapper();
    let p = project()
        .file("src/main.rs", "mod data; fn main() { foo::value(); }")
        .file("src/data.rs", "")
        .file("src/lib.rs", "pub fn value() -> u8 { 1 }")
        .build();
    let check = || {
        let mut cmd = p.cargo("-Zohm-defaults check");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("RUSTC_WRAPPER", &wrapper);
        cmd
    };
    check().run();

    // Moving the implementation leaves the library API unchanged, but makes
    // the binary's module ambiguous. Its old dep-info names only data.rs.
    p.change_file("src/data/mod.rs", "pub(super) fn item() -> u8 { 2 }");
    p.change_file(
        "src/lib.rs",
        "pub fn value() -> u8 { helper::item() }\n#[path = \"data/mod.rs\"] mod helper;",
    );
    check()
        .with_status(101)
        .with_stderr_contains("[..]E0761[..]")
        .run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_library_cutoff_replays_warnings_and_checks_changed_inputs() {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    if cargo_test_support::process(rustc)
        .args(&["-Zohm-check-only", "--print=sysroot"])
        .exec_with_output()
        .is_err()
    {
        return;
    }
    let dep = |n| format!(r#"#[deprecated(note = "use other")] pub fn value() -> u8 {{ {n} }}"#);
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", &dep(1))
        .file("src/lib.rs", "pub fn result() -> u8 { dep::value() }")
        .build();
    let check = || {
        let mut cmd = p.cargo("-Zohm-defaults check -v -p app");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_UNSTABLE_OHM_TERMINAL_CHECKS", "true")
            .env_remove("LIBRARY_PATH");
        cmd
    };
    let app = "[..]--crate-name app [..]";
    let warning = "[WARNING] use of deprecated function `dep::value`: use other";
    check()
        .with_stderr_contains("[..]-Zohm-check-only --emit=dep-info [..]")
        .with_stderr_contains(warning)
        .run();
    for n in [2, 3] {
        p.change_file("dep/src/lib.rs", &dep(n));
        check()
            .with_stderr_contains("[..]--crate-name dep [..]")
            .with_stderr_does_not_contain(app)
            .with_stderr_contains(warning)
            .run();
    }
    p.change_file("dep/src/lib.rs", &dep(4).replace("u8", "i8"));
    check()
        .with_status(101)
        .with_stderr_contains(app)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();

    p.change_file("dep/src/lib.rs", &dep(5));
    check().run();
    p.change_file("dep/src/lib.rs", &dep(6));
    p.change_file("src/lib.rs", "pub fn result() -> i8 { dep::value() }");
    check()
        .with_status(101)
        .with_stderr_contains(app)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_library_check_does_not_satisfy_a_metadata_consumer() {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    if cargo_test_support::process(rustc)
        .args(&["-Zohm-check-only", "--print=sysroot"])
        .exec_with_output()
        .is_err()
    {
        return;
    }
    let p = project()
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .file("src/main.rs", "fn main() { let _: u32 = foo::value(); }")
        .build();
    let run = |command: &str| {
        let mut cmd = p.cargo(&format!(
            "-Zohm-defaults -Zohm-terminal-checks {command} -v"
        ));
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults", "ohm-terminal-checks"])
            .env("CARGO_INCREMENTAL", "1");
        cmd
    };
    let terminal = "[..]-Zohm-check-only --emit=dep-info [..]";
    // The default check must still write metadata for tools that read it from disk.
    p.cargo("-Zohm-defaults check --lib -v")
        .masquerade_as_nightly_cargo(&["ohm-defaults"])
        .env("CARGO_INCREMENTAL", "1")
        .with_stderr_contains("[..]--emit=dep-info,metadata[..]")
        .run();
    p.change_file("src/lib.rs", "pub fn value() -> u32 { 9 }");
    run("check --lib").with_stderr_contains(terminal).run();
    run("check --lib")
        .with_stderr_does_not_contain("[..]--crate-name foo [..]")
        .run();
    let diagnostics = || run("check --lib --message-format=json -Zohm-terminal-checks=diagnostics");
    // Reuse the plain check. The older rmeta on disk belongs to a different fingerprint.
    diagnostics()
        .with_stderr_does_not_contain("[..]--crate-name foo [..]")
        .with_stdout_contains(r#"[..]"filenames":[][..]"fresh":true[..]"#)
        .run();
    p.change_file("src/lib.rs", "pub fn value() -> u32 { let unused = 0; 2 }");
    diagnostics()
        .with_stderr_contains(terminal)
        .with_stdout_contains(r#"[..]"compiler-message"[..]"unused_variables"[..]"#)
        .with_stdout_contains(r#"[..]"filenames":[][..]"fresh":false[..]"#)
        .run();
    run("check")
        .with_stderr_does_not_contain(terminal)
        .with_stderr_contains("[..]--crate-type lib [..]--emit=dep-info,metadata[..]")
        .run();
    // An ordinary package check needed metadata for the binary. Keep
    // producing it so checking the binary again can reuse the library.
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 3 }");
    run("check --lib")
        .with_stderr_contains("[..]--emit=dep-info,metadata[..]")
        .run();
    run("rustc --profile check --lib")
        .with_stderr_does_not_contain("[..]--crate-name foo [..]")
        .run();
    run("check")
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();

    // Failed terminal checks must not leave a fresh fingerprint.
    p.change_file("src/lib.rs", "pub fn value() -> u32 { false }");
    for _ in 0..2 {
        run("check --lib")
            .with_status(101)
            .with_stderr_contains("[..]mismatched types[..]")
            .run();
    }
    p.change_file("src/lib.rs", "pub fn value() -> u32 { 2 }");
    run("check --lib").with_stderr_contains(terminal).run();
    run("rustc --profile check --lib")
        .with_stderr_does_not_contain(terminal)
        .with_stderr_contains("[..]--emit=dep-info,metadata[..]")
        .run();
    // One request buys one edit. Repeated no-ops must stay fresh, and
    // only another actual metadata request should extend the policy.
    p.change_file("src/lib.rs", "pub fn value() -> u32 { 4 }");
    run("check --lib")
        .with_stderr_contains("[..]--emit=dep-info,metadata[..]")
        .run();
    for _ in 0..2 {
        run("check --lib")
            .with_stderr_does_not_contain("[..]--crate-name foo [..]")
            .run();
    }
    run("rustc --profile check --lib")
        .with_stderr_does_not_contain("[..]--crate-name foo [..]")
        .run();
    p.change_file("src/lib.rs", "pub fn value() -> u32 { 5 }");
    run("check --lib")
        .with_stderr_contains("[..]--emit=dep-info,metadata[..]")
        .run();
    p.change_file("src/lib.rs", "pub fn value() -> u32 { 6 }");
    run("check --lib").with_stderr_contains(terminal).run();
    run("rustc --profile check --lib")
        .with_stderr_contains("[..]--emit=dep-info,metadata[..]")
        .run();

    // A binary-only check uses a different public API hash even though
    // the regular library artifact has exactly the same path.
    if supports_terminal_declaration_hash() {
        run("check --bin foo").run();
        run("check --lib")
            .with_stderr_does_not_contain("[..]--crate-name foo [..]")
            .run();
    }
    // Even with omission enabled, JSON clients must receive current metadata.
    p.change_file("src/lib.rs", "pub fn value() -> u32 { 7 }");
    run("check --lib --message-format=json")
        .with_stderr_does_not_contain(terminal)
        .with_stdout_contains("[..]libfoo[..].rmeta[..]")
        .run();
    run("build").run();
    run("test --no-run").run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn whole_crate_hash_hint_follows_binary_usage_and_current_graph() {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    if cargo_test_support::process(rustc)
        .args(&["-Zohm-prefer-full-crate-hash", "--print=sysroot"])
        .exec_with_output()
        .is_err()
    {
        return;
    }
    let main = r#"fn main() { println!("{}", app::value()); }"#;
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2024"
            [workspace]
            members = ["client"]
        "#,
        )
        .file("src/lib.rs", "pub fn value() -> u8 { 1 }")
        .file("src/main.rs", "fn main() {}")
        .file(
            "client/Cargo.toml",
            r#"
            [package]
            name = "client"
            version = "0.1.0"
            edition = "2024"
            [dependencies]
            app = { path = ".." }
        "#,
        )
        .file("client/src/main.rs", main)
        .build();
    let invoke = |op: &str, selection: &str, hinted| {
        let mut cmd = p.cargo(&format!("-Zohm-defaults {op} -v {selection}"));
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("LIBRARY_PATH");
        let hint = "[..]-Zohm-prefer-full-crate-hash[..]";
        if hinted {
            cmd.with_stderr_contains(hint);
        } else {
            cmd.with_stderr_does_not_contain(hint);
        }
        cmd
    };
    invoke("check", "-p app", false).run();
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 0 }");
    invoke("check", "-p app", true).run();
    let build = |selection: &str, hinted| invoke("build", selection, hinted);
    build("-p app", false).run();
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 2 }");
    build("-p app", true).run();
    build("--workspace", false)
        .with_stderr_does_not_contain("[..]--crate-name app [..]")
        .run();
    p.process(p.bin("client")).with_stdout_contains("2").run();
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 3 }");
    build("--workspace", false).run();
    p.process(p.bin("client")).with_stdout_contains("3").run();

    // The previous receipt can be stale. Compile the new consumer as usual.
    p.change_file("src/main.rs", main);
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 4 }");
    build("-p app", true).run();
    p.process(p.bin("app")).with_stdout_contains("4").run();
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 5 }");
    build("-p app", false).run();
    p.process(p.bin("app")).with_stdout_contains("5").run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn repeated_terminal_checks_use_whole_crate_hash_until_metadata_is_consumed() {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    if cargo_test_support::process(rustc)
        .args(&[
            "-Zohm-shared-stages",
            "-Zohm-prefer-full-crate-hash",
            "--print=sysroot",
        ])
        .exec_with_output()
        .is_err()
    {
        return;
    }
    let p = project()
        .file("src/lib.rs", "pub fn value() -> u8 { 1 }")
        .file("src/main.rs", "fn main() { let _: u8 = foo::value(); }")
        .build();
    let check = |selection: &str| {
        let mut cmd = p.cargo(&format!("-Zohm-defaults check -v {selection}"));
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1");
        cmd
    };
    let hint = "[..]-Zohm-prefer-full-crate-hash[..]";
    check("--lib").with_stderr_does_not_contain(hint).run();
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 2 }");
    check("--lib").with_stderr_contains(hint).run();
    // The binary consumes the metadata from the terminal check.
    check("")
        .with_stderr_does_not_contain("[..]--crate-type lib [..]")
        .run();
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 3 }");
    check("--lib").with_stderr_does_not_contain(hint).run();
    p.change_file("src/lib.rs", "pub fn value() -> u64 { 4 }");
    check("--lib").with_stderr_contains(hint).run();
    check("")
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
}

#[cfg(feature = "ohm-defaults")]
fn supports_terminal_declaration_hash() -> bool {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    cargo_test_support::process(rustc)
        .args(&["-Zohm-terminal-check-hash", "--print=sysroot"])
        .exec_with_output()
        .is_ok()
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_declaration_hash_applies_to_a_root_library_with_a_binary() {
    if !supports_terminal_declaration_hash() {
        return;
    }
    let source = "fn private() {}\npub fn value() -> u8 { private(); 1 }";
    let p = project()
        .file("src/lib.rs", source)
        .file("src/main.rs", "fn main() { let _: u8 = foo::value(); }")
        .build();
    let check = || {
        let mut cmd = p.cargo("-Zohm-defaults check -v");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("LIBRARY_PATH");
        cmd
    };
    let binary = "[..]--crate-type bin [..]";
    check().with_stderr_contains(binary).run();
    let shifted = source.replace("private() {}", "private() {\n    let _ = 42;\n}");
    p.change_file("src/lib.rs", &shifted);
    check()
        .with_stderr_contains("[..]-Zohm-terminal-check-hash [..]--crate-type lib [..]")
        .with_stderr_does_not_contain(binary)
        .run();
    p.change_file("src/lib.rs", &shifted.replace("u8", "u16"));
    check()
        .with_status(101)
        .with_stderr_contains(binary)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_check_can_cut_off_a_transitive_change_only_for_current_consumers() {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    if cargo_test_support::process(rustc)
        .args(&["-Zohm-transitive-check-hash", "--print=sysroot"])
        .exec_with_output()
        .is_err()
    {
        return;
    }
    let source = "pub struct Value; pub const SIZE: usize = 1; pub const OTHER: usize = 1;";
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                middle = { path = "middle" }
            "#,
        )
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                dep = { path = "../dep" }
            "#,
        )
        .file("middle/src/lib.rs", "pub use dep::{SIZE, Value};")
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", source)
        .file(
            "src/bin/other.rs",
            "fn main() { let _: [(); 1] = [(); middle::SIZE]; }",
        )
        .file(
            "src/bin/app.rs",
            r#"
                trait Local { fn clone(&self); }
                impl Local for middle::Value { fn clone(&self) {} }
                fn main() { middle::Value.clone(); }
            "#,
        )
        .build();
    let check = |selection: &str| {
        let mut cmd = p.cargo(&format!("-Zohm-defaults check -v {selection}"));
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("LIBRARY_PATH");
        cmd
    };
    check("--bins").run();
    // The selected app sees a new interface. The other binary stays stale.
    let changed = source.replace("SIZE: usize = 1", "SIZE: usize = 2");
    p.change_file("dep/src/lib.rs", &changed);
    check("--bin app")
        .with_stderr_contains("[..]--crate-name app [..]")
        .run();
    let unrelated = changed.replace("OTHER: usize = 1", "OTHER: usize = 2");
    p.change_file("dep/src/lib.rs", &unrelated);
    check("--bin app")
        .with_stderr_contains("[..]-Zohm-transitive-check-hash [..]--crate-name middle [..]")
        .with_stderr_does_not_contain("[..]--crate-name app [..]")
        .run();
    check("--bin app")
        .with_stderr_does_not_contain("[..]--crate-name [..]")
        .run();
    // An equal key from the latest two builds cannot validate an older consumer.
    p.change_file("dep/src/lib.rs", &changed);
    check("--bin other")
        .with_status(101)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
    check("--bin app")
        .env("RUSTFLAGS", "--cfg extra")
        .with_stderr_contains("[..]--crate-name app [..]")
        .with_stderr_does_not_contain("[..]-Zohm-transitive-check-hash[..]")
        .run();
    check("--bin app").run();
    // The new foreign implementation is visible without an explicit reexport.
    p.change_file(
        "dep/src/lib.rs",
        &format!("{changed} impl Clone for Value {{ fn clone(&self) -> Self {{ Value }} }}"),
    );
    check("--bin app")
        .with_status(101)
        .with_stderr_contains("error[E0034]: multiple applicable items in scope")
        .run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_declaration_hash_follows_the_graph_and_cached_diagnostics() {
    if !supports_terminal_declaration_hash() {
        return;
    }
    let manifest = |name| {
        format!(
            r#"
                [package]
                name = "{name}"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                dep = {{ path = "../dep" }}
            "#
        )
    };
    let source =
        "fn internal() {}\n/// Copy a number.\npub fn value(n: u8) -> u8 { internal(); n }";
    let shifted = source.replace("internal() {}", "internal() {\n    let _ = 0;\n}");
    let client = "fn main() { let _: u8 = dep::value(1); }";
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["dep", "client", "reader"]
            resolver = "3"
            "#,
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", source)
        .file("client/Cargo.toml", &manifest("client"))
        .file("client/src/main.rs", client)
        .file("reader/Cargo.toml", &manifest("reader"))
        .file("reader/src/lib.rs", "pub use dep::value;")
        .build();
    let check = |selection: &str, hinted| {
        let mut cmd = p.cargo(&format!("-Zohm-defaults check -v -p client {selection}"));
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("LIBRARY_PATH");
        let hint = "[..]-Zohm-terminal-check-hash[..]";
        if hinted {
            cmd.with_stderr_contains(hint);
        } else {
            cmd.with_stderr_does_not_contain(hint);
        }
        cmd
    };
    check("", true).run();
    p.change_file("dep/src/lib.rs", &shifted);
    check("", true)
        .with_stderr_does_not_contain("[..]--crate-name client [..]")
        .run();
    check("-p reader", false)
        .with_stderr_contains("[..]--crate-name dep [..]")
        .run();
    check("", true).run();
    p.change_file(
        "client/src/main.rs",
        "fn main() { let unused: u8 = dep::value(1); }",
    );
    check("", false)
        .with_stderr_contains("[WARNING] unused variable: `unused`")
        .run();
    p.change_file("dep/src/lib.rs", source);
    check("", false)
        .with_stderr_contains("[..]--crate-name client [..]")
        .run();
    p.change_file("client/src/main.rs", client);
    check("", false).run();
    p.change_file("dep/src/lib.rs", &source.replace("u8", "u32"));
    check("", true)
        .with_status(101)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_declaration_hash_refreshes_unselected_binary_diagnostics() {
    if !supports_terminal_declaration_hash() {
        return;
    }
    let source = "pub fn f<'a, 'b: 'a, 'c>(x: &'a str, _: &'b str, _: &'c str) -> &'a str { x }";
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", source)
        .file(
            "src/bin/a.rs",
            r#"fn main() { dep::f::<'static, 'static>("", "", ""); }"#,
        )
        .file("src/bin/b.rs", r#"fn main() { dep::f("", "", ""); }"#)
        .build();
    let check = |binary: &str| {
        let mut cmd = p.cargo(&format!("-Zohm-defaults check -v --bin {binary}"));
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("LIBRARY_PATH");
        cmd
    };
    check("a").with_stderr_contains("[..]lib.rs:1:22").run();
    check("b")
        .with_stderr_does_not_contain("[..]--crate-name dep [..]")
        .run();
    p.change_file("dep/src/lib.rs", &format!("{0}{source}", "\n".repeat(10)));
    check("b")
        .with_stderr_contains("[..]-Zohm-terminal-check-hash[..]")
        .with_stderr_does_not_contain("[..]--crate-name b [..]")
        .run();
    check("a")
        .with_stderr_contains("[..]lib.rs:11:22")
        .with_stderr_does_not_contain("[..]--crate-name dep [..]")
        .run();
    for bin in ["b", "a"] {
        check(bin)
            .with_stderr_does_not_contain("[..]--crate-name [..]")
            .run();
    }

    let messages = p
        .glob("target/**/output-bin-a")
        .map(Result::unwrap)
        .next()
        .expect("cached warning");
    std::fs::remove_file(messages).unwrap();
    p.change_file("dep/src/lib.rs", source);
    check("a")
        .with_stderr_does_not_contain("[..]-Zohm-terminal-check-hash[..]")
        .with_stderr_contains("[..]lib.rs:1:22")
        .run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_declaration_hash_replays_local_warnings() {
    if !supports_terminal_declaration_hash() {
        return;
    }
    let source = "#[deprecated(note = \"use other\")]\npub fn f() {}";
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", source)
        .file("src/main.rs", "fn main() { dep::f(); }")
        .build();
    let check = || {
        let mut cmd = p.cargo("-Zohm-defaults check -v -p app");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults"])
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("LIBRARY_PATH");
        cmd
    };
    let warning = "[WARNING] use of deprecated function `dep::f`: use other";
    check().with_stderr_contains(warning).run();
    // Move just the declaration. Rustc still hashes the attribute's location.
    p.change_file("dep/src/lib.rs", &source.replace("pub fn", "\npub fn"));
    check()
        .with_stderr_contains(warning)
        .with_stderr_contains("[..]-Zohm-terminal-check-hash[..]")
        .with_stderr_does_not_contain("[..]--crate-name app [..]")
        .run();
    p.change_file("dep/src/lib.rs", &source.replace("use other", "use new"));
    check()
        .with_stderr_contains("[WARNING] use of deprecated function `dep::f`: use new")
        .with_stderr_contains("[..]--crate-name app [..]")
        .run();

    p.change_file(
        "src/main.rs",
        "macro_rules! m { () => { dep::f() }; } fn main() { m!(); }",
    );
    check().run();
    p.change_file("dep/src/lib.rs", source);
    check()
        .with_stderr_contains(warning)
        .with_stderr_does_not_contain("[..]-Zohm-terminal-check-hash[..]")
        .run();
}

#[cfg(feature = "ohm-defaults")]
#[cargo_test]
fn terminal_binary_rechecks_inputs_after_build_scripts() {
    if !supports_terminal_declaration_hash() {
        return;
    }
    let p = project()
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo:rerun-if-changed=src/lib.rs");
                    let src = std::fs::read_to_string("src/lib.rs").unwrap();
                    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                    let value = if src.contains("v2") { "2" } else { "1" };
                    std::fs::write(out.join("value.rs"), value).unwrap();
                    if src.contains("rewrite") {
                        std::fs::write("tracked.rs", "false").unwrap();
                    }
                    std::fs::write("observed", src).unwrap();
                }
            "#,
        )
        .file("tracked.rs", "0")
        .file("src/lib.rs", "pub fn value() -> u8 { 1 }")
        .file(
            "src/main.rs",
            r#"
                fn unused_binary_item() {}
                fn main() {
                    let _ = foo::value();
                    let _: u8 = include!(concat!(env!("OUT_DIR"), "/value.rs"));
                    let _: u8 = include!("../tracked.rs");
                }
            "#,
        )
        .build();
    let check = || {
        let mut cmd = p.cargo("-Zohm-defaults -Zohm-shared-registry-cache check -v");
        cmd.masquerade_as_nightly_cargo(&["ohm-defaults", "ohm-shared-registry-cache"])
            .env("CARGO_BUILD_BUILD_DIR", paths::root().join("shared-build"))
            .env("CARGO_TARGET_DIR", p.root().join("target"))
            .env("CARGO_INCREMENTAL", "1")
            .env_remove(cargo::CARGO_INHERITED_OHM_WORKTREE_SEEDS_ENV)
            .env_remove("LIBRARY_PATH");
        cmd
    };
    let binary = "[..]--crate-name foo [..]--crate-type bin [..]";
    check().with_stderr_contains(binary).run();

    // The script ran, but neither its result nor the library interface changed.
    let source = "pub fn value() -> u8 { 2 }";
    p.change_file("src/lib.rs", source);
    check()
        .with_stderr_contains("[..]-Zohm-terminal-check-hash [..]--crate-type lib [..]")
        .with_stderr_does_not_contain(binary)
        .run();
    assert_eq!(
        fs::read_to_string(p.root().join("observed")).unwrap(),
        source
    );
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 7 }");
    check()
        .with_stderr_does_not_contain(binary)
        .with_stderr_contains("[..]unused_binary_item[..] is never used[..]")
        .run();
    check().with_stderr_does_not_contain("[RUNNING]").run();

    // Change the generated bytes, then the library interface alone.
    p.change_file("src/lib.rs", "pub fn value() -> u8 { 3 } // v2");
    check().with_stderr_contains(binary).run();
    p.change_file("src/lib.rs", "pub fn value() -> u16 { 3 } // v2");
    check().with_stderr_contains(binary).run();

    // The last script run rewrites a binary input after Cargo checked freshness.
    p.change_file("src/lib.rs", "pub fn value() -> u16 { 4 } // v2");
    check().with_stderr_does_not_contain(binary).run();
    p.change_file("src/lib.rs", "pub fn value() -> u16 { 5 } // v2 rewrite");
    check()
        .with_status(101)
        .with_stderr_contains(binary)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
}

#[cfg(windows)]
#[cargo_test]
fn ohm_registry_script_watches_its_sources_by_another_spelling() {
    // Like a Windows short name, a different case names the same file.
    Package::new("dep", "1.0.0")
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            r#"
            fn main() {
                let root = std::env::var("CARGO_MANIFEST_DIR").unwrap().to_uppercase();
                println!("cargo::rerun-if-changed={root}\\src\\lib.rs");
            }
            "#,
        )
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                dep = "1.0"
            "#,
        )
        .file("src/lib.rs", "pub use dep;")
        .build();

    p.cargo("build").run();
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] dep v1.0.0
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}
