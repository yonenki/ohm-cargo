//! Reuse of units whose procedural macros read source text from their dependencies.

use std::path::{Path, PathBuf};
use std::{env, fs};

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, basic_manifest, paths, project};
use filetime::FileTime;

/// Records the dep-info input that Ohm's rustc writes for `reader`: a file that cannot exist.
fn compiler() -> PathBuf {
    let helper = project()
        .at("observing-compiler")
        .file("Cargo.toml", &basic_manifest("observing-compiler", "0.1.0"))
        .file(
            "src/main.rs",
            r#"
            use std::{env, fs, path::PathBuf, process::{Command, exit}};

            fn main() {
                let args: Vec<String> = env::args().skip(1).collect();
                let status = Command::new(env::var_os("REAL_RUSTC").unwrap())
                    .args(&args).status().unwrap();
                let value = |name: &str| args.windows(2).find(|pair| pair[0] == name).map(|pair| &pair[1]);
                if status.success() && value("--crate-name").is_some_and(|name| name == "reader") {
                    let extra = args.iter().find_map(|arg| arg.strip_prefix("extra-filename=")).unwrap();
                    let path = PathBuf::from(value("--out-dir").unwrap()).join(format!("reader{extra}.d"));
                    let marker = path.join("ohm-foreign-span-bytes");
                    let marker = marker.to_str().unwrap();
                    let text = fs::read_to_string(&path).unwrap();
                    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
                    for line in lines.iter_mut().filter(|line| line.contains(": ")) {
                        if !line.starts_with('#') {
                            *line = format!("{line} {marker}");
                        }
                    }
                    lines.push(format!("{marker}:"));
                    fs::write(&path, lines.join("\n") + "\n").unwrap();
                }
                exit(status.code().unwrap_or(1));
            }
        "#,
        )
        .build();
    helper.cargo("build").run();
    helper.bin("observing-compiler")
}

fn build(p: &Project, compiler: &Path) -> Execs {
    let mut exec = p.cargo("build -v");
    exec.env("RUSTC", compiler).env(
        "REAL_RUSTC",
        Path::new(&paths::sysroot())
            .join("bin/rustc")
            .with_extension(env::consts::EXE_EXTENSION),
    );
    exec
}

fn app(manifest_tail: &str) -> Project {
    Package::new("base", "1.0.0")
        .file("src/lib.rs", "pub fn base() {}")
        .publish();
    Package::new("mid", "1.0.0")
        .dep("base", "1.0")
        .file("src/lib.rs", "pub fn mid() { base::base() }")
        .publish();
    Package::new("reader", "1.0.0")
        .dep("mid", "1.0")
        .file("src/lib.rs", "pub fn reader() { mid::mid() }")
        .publish();
    project()
        .file(
            "Cargo.toml",
            &format!(
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                reader = "1.0"
                {manifest_tail}
                "#
            ),
        )
        .file("src/lib.rs", "pub fn app() { reader::reader() }")
        .file("base/Cargo.toml", &basic_manifest("base", "1.0.0"))
        .file("base/src/lib.rs", "pub fn base() {}")
        .build()
}

/// Cargo's dep-info record for a package, whose modification time is when its rustc started.
fn dep_info(p: &Project, package: &str) -> PathBuf {
    find(p, |file| file == format!("dep-lib-{package}"))
}

fn started(p: &Project, package: &str) -> FileTime {
    FileTime::from_last_modification_time(&fs::metadata(dep_info(p, package)).unwrap())
}

fn find(p: &Project, wanted: impl Fn(&str) -> bool) -> PathBuf {
    let mut pending = vec![p.target_debug_dir()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if wanted(path.file_name().unwrap().to_str().unwrap()) {
                return path;
            }
        }
    }
    panic!("no such file in the target directory");
}

fn assert_reader_is_rebuilt(p: &Project, compiler: &Path) {
    build(p, compiler)
        .with_stderr_contains(
            "[DIRTY] reader v1.0.0: the file [..]ohm-foreign-span-bytes[..] is missing",
        )
        .run();
}

#[cargo_test]
fn registry_reader_of_registry_sources_stays_fresh() {
    let compiler = compiler();
    let p = app("");
    build(&p, &compiler).run();
    build(&p, &compiler)
        .with_stderr_contains("[FRESH] base v1.0.0")
        .with_stderr_contains("[FRESH] reader v1.0.0")
        .with_stderr_contains("[FRESH] app v0.1.0 ([ROOT]/foo)")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
}

#[cargo_test]
fn registry_reader_of_a_path_source_is_always_rebuilt() {
    let compiler = compiler();
    let p = app("[patch.crates-io]\nbase = { path = \"base\" }");
    for _ in 0..2 {
        build(&p, &compiler).run();
    }
    assert_reader_is_rebuilt(&p, &compiler);
}

#[cargo_test]
fn registry_reader_of_a_vendored_source_is_always_rebuilt() {
    let compiler = compiler();
    let p = app("");
    p.cargo("vendor --respect-source-config").run();
    p.change_file(
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"vendor\"\n[source.vendor]\ndirectory = \"vendor\"\n",
    );
    build(&p, &compiler).run();
    assert_reader_is_rebuilt(&p, &compiler);
}

#[cargo_test]
fn registry_reader_with_an_external_crate_directory_is_always_rebuilt() {
    let compiler = compiler();
    let p = app("");
    p.change_file(
        ".cargo/config.toml",
        "[build]\nrustflags = [\"-L\", \"external\"]\n",
    );
    build(&p, &compiler).run();
    assert_reader_is_rebuilt(&p, &compiler);
}

#[cargo_test]
fn registry_reader_is_rebuilt_with_a_dependency_that_is_stale_now() {
    let compiler = compiler();
    let p = app("");
    build(&p, &compiler).run();
    let rlib = find(&p, |file| {
        file.starts_with("libbase-") && file.ends_with(".rlib")
    });
    fs::remove_file(rlib).unwrap();
    assert_reader_is_rebuilt(&p, &compiler);
}

#[cargo_test]
fn registry_reader_is_rebuilt_once_after_a_transitive_dependency_alone_was_rebuilt() {
    let compiler = compiler();
    let p = app("");
    build(&p, &compiler).run();

    // An unchanged public hash restores the outputs' times, so only the record of the
    // compiler's start shows that an earlier invocation rebuilt the dependency. A start at
    // the same time as the reader's does not show which came first.
    for _ in 0..2 {
        filetime::set_file_mtime(dep_info(&p, "base"), started(&p, "reader")).unwrap();
        assert_reader_is_rebuilt(&p, &compiler);
        build(&p, &compiler)
            .with_stderr_contains("[FRESH] reader v1.0.0")
            .with_stderr_does_not_contain("[RUNNING] [..]")
            .run();
    }
}
