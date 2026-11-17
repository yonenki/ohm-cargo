//! # Interact with the compiler
//!
//! If you consider [`ops::cargo_compile::compile`] as a `rustc` driver but on
//! Cargo side, this module is kinda the `rustc_interface` for that merits.
//! It contains all the interaction between Cargo and the rustc compiler,
//! from preparing the context for the entire build process, to scheduling
//! and executing each unit of work (e.g. running `rustc`), to managing and
//! caching the output artifact of a build.
//!
//! However, it hasn't yet exposed a clear definition of each phase or session,
//! like what rustc has done. Also, no one knows if Cargo really needs that.
//! To be pragmatic, here we list a handful of items you may want to learn:
//!
//! * [`BuildContext`] is a static context containing all information you need
//!   before a build gets started.
//! * [`BuildRunner`] is the center of the world, coordinating a running build and
//!   collecting information from it.
//! * [`custom_build`] is the home of build script executions and output parsing.
//! * [`fingerprint`] not only defines but also executes a set of rules to
//!   determine if a re-compile is needed.
//! * [`job_queue`] is where the parallelism, job scheduling, and communication
//!   machinery happen between Cargo and the compiler.
//! * [`layout`] defines and manages output artifacts of a build in the filesystem.
//! * [`unit_dependencies`] is for building a dependency graph for compilation
//!   from a result of dependency resolution.
//! * [`Unit`] contains sufficient information to build something, usually
//!   turning into a compiler invocation in a later phase.
//!
//! [`ops::cargo_compile::compile`]: crate::ops::compile

pub mod artifact;
mod build_config;
pub(crate) mod build_context;
pub(crate) mod build_runner;
mod cached_doctests;
mod clippy_driver_checksum;
mod compilation;
mod compile_kind;
mod crate_type;
mod custom_build;
pub(crate) mod fingerprint;
pub mod future_incompat;
pub(crate) mod job_queue;
pub(crate) mod layout;
mod links;
mod locking;
mod lto;
#[cfg(all(
    feature = "ohm-defaults",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")
    )
))]
mod native_link;
#[cfg(all(
    feature = "ohm-defaults",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")
    )
))]
pub mod native_link_driver;
mod ohm_deferred_dev_deps;
mod ohm_early_tests;
mod ohm_linker;
mod ohm_thinlto_cache;
mod output_depinfo;
mod output_sbom;
pub mod rustdoc;
pub mod standard_lib;
pub mod timings;
pub(crate) mod trim_paths;
mod unit;
pub mod unit_dependencies;
pub mod unit_graph;
pub mod unused_deps;
mod verified_macro_expansion;

use crate::util::data_structures::{HashMap, HashSet};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context as _, Error};
use cargo_platform::{Cfg, Platform};
use cargo_util_terminal::report::{AnnotationKind, Group, Level, Renderer, Snippet};
use regex::Regex;
use tracing::{debug, instrument, trace};

pub use self::build_config::UserIntent;
pub use self::build_config::{BuildConfig, CompileMode, MessageFormat};
pub use self::build_context::BuildContext;
pub use self::build_context::DepKindSet;
pub use self::build_context::FileFlavor;
pub use self::build_context::FileType;
pub use self::build_context::RustcTargetData;
pub use self::build_context::TargetInfo;
pub use self::build_runner::{BuildRunner, Metadata, UnitHash};
pub use self::compilation::{Compilation, Doctest, UnitOutput};
pub use self::compile_kind::{CompileKind, CompileKindFallback, CompileTarget};
pub use self::crate_type::CrateType;
pub use self::custom_build::LinkArgTarget;
pub use self::custom_build::{BuildOutput, BuildScriptOutputs, BuildScripts, LibraryPath};
use self::fingerprint::BuildState;
pub(crate) use self::fingerprint::DirtyReason;
pub use self::fingerprint::RustdocFingerprint;
pub use self::job_queue::Freshness;
use self::job_queue::{Job, JobQueue, JobState, PublicApiHash, Work};
pub(crate) use self::layout::Layout;
pub use self::lto::Lto;
use self::output_depinfo::output_depinfo;
use self::output_sbom::build_sbom;
use self::trim_paths::trim_paths_args;
use self::trim_paths::trim_paths_args_rustdoc;
use self::unit_graph::UnitDep;

use crate::GlobalContext;
use crate::compiler::future_incompat::FutureIncompatReport;
use crate::compiler::locking::LockKey;
use crate::compiler::timings::SectionTiming;
pub use crate::compiler::unit::Unit;
pub use crate::compiler::unit::UnitIndex;
pub use crate::compiler::unit::UnitInterner;
use crate::context::FingerprintMethod;
use crate::diagnostics::get_key_value;
use crate::util::OnceExt;
use crate::util::errors::{CargoResult, VerboseError};
use crate::util::interning::InternedString;
use crate::util::machine_message::{self, Message};
use crate::util::{add_path_args, internal, path_args};
use crate::workspace::Feature;
use crate::workspace::PackageId;
use crate::workspace::Target;
use crate::workspace::TargetKind;
use crate::workspace::manifest::TargetSourcePath;
use crate::workspace::profiles::{PanicStrategy, Profile, ProfileRoot, StripInner};

use cargo_util::{ProcessBuilder, ProcessError, paths};
use cargo_util_schemas::manifest::TomlDebugInfo;
use cargo_util_terminal::Verbosity;
use rustfix::diagnostics::Applicability;

const OHM_DEFAULT_RUSTFLAGS: [&str; 2] = ["-Zpublic-api-hash", "-Zthreads=8"];
const OHM_EARLY_METADATA_RUSTFLAG: &str = "-Zohm-early-metadata";
// Allow rustc's short level-0 inlining pipeline to see the entire build helper.
const OHM_BUILD_HELPER_RUSTFLAGS: [&str; 2] = [
    "-Ccodegen-units=1",
    "-Zllvm-module-flag=ohm.build-script-helper:u32:1:max",
];
const OHM_INCREMENTAL_CODEGEN_RUSTFLAGS: [&str; 2] =
    ["-Zohm-caller-local-cgus", "-Zohm-stable-cgu-merging"];

/// Marks a workspace/profile namespace prepared under the current seed policy.
pub(crate) const OHM_WORKTREE_SEED_MARKER: &str = ".ohm-worktree-seed-v7";
/// Cargo supplies this package root for physical source paths observed in compiled code.
pub(crate) const OHM_WORKTREE_SOURCE_PATHS: &str = "__CARGO_OHM_WORKTREE_SOURCE_PATHS";
/// Permanently excludes a namespace with unsupported inputs from seeding.
pub(crate) const OHM_WORKTREE_SEED_DENY_MARKER: &str = ".ohm-worktree-seed-deny-v7";
/// Requires explicit trust at import time, including when a recipient is re-exported.
pub(crate) const OHM_WORKTREE_SEED_LOCAL_PROC_MACRO_MARKER: &str =
    ".ohm-worktree-seed-local-proc-macro-v7";
/// Private Clippy state is retained locally but never imported into another worktree.
pub(crate) const OHM_WORKTREE_CLIPPY_DIRECTORY: &str = ".ohm-clippy-v1";
/// Marks SBOM precursors generated from this checkout's dependency graph.
pub(crate) const OHM_WORKTREE_LOCAL_SBOM: &str = ".ohm-worktree-local-sbom";
// Version the compiler-visible prefix too: changing only Cargo's fingerprint
// cannot invalidate an older incremental session containing untracked macro output.
const OHM_WORKTREE_SEED_RUSTFLAG: &str = "-Zremap-cwd-prefix=/ohm-workspace/v7";

/// A successful non-check registry build can make a later check worth speculating on.
///
/// This lives in the build root so worktrees sharing registry artifacts observe the same hint.
/// The normal artifact, fingerprint, and compiler-provenance checks remain authoritative.
pub(crate) const OHM_BUILT_REGISTRY_READY_MARKER: &str = ".ohm-built-registry-ready";

/// Loader overrides can change a genuine compiler's behavior without changing
/// its executable path, version output, or Cargo's normal fingerprints.
pub(crate) const OHM_COMPILER_LOADER_ENVIRONMENT: &[&str] = &[
    "DYLD_INSERT_LIBRARIES",
    "DYLD_FORCE_FLAT_NAMESPACE",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_FRAMEWORK_PATH",
    "DYLD_VERSIONED_LIBRARY_PATH",
    "DYLD_VERSIONED_FRAMEWORK_PATH",
    "DYLD_IMAGE_SUFFIX",
    "DYLD_ROOT_PATH",
    "LD_PRELOAD",
    "LD_AUDIT",
    "LD_LIBRARY_PATH",
];

/// Unlike ordinary library search paths, these overrides can insert arbitrary
/// executable code or replace the compiler's loaded images outright.
pub(crate) const OHM_COMPILER_LOADER_INJECTION_ENVIRONMENT: &[&str] = &[
    "DYLD_INSERT_LIBRARIES",
    "DYLD_FORCE_FLAT_NAMESPACE",
    "DYLD_VERSIONED_LIBRARY_PATH",
    "DYLD_VERSIONED_FRAMEWORK_PATH",
    "DYLD_IMAGE_SUFFIX",
    "DYLD_ROOT_PATH",
    "LD_PRELOAD",
    "LD_AUDIT",
];

fn unit_rustflags_without_ohm_defaults<'a>(
    gctx: &GlobalContext,
    rustflags: &'a [String],
) -> &'a [String] {
    if gctx.cli_unstable().ohm_defaults()
        && rustflags.len() >= OHM_DEFAULT_RUSTFLAGS.len()
        && rustflags
            .iter()
            .zip(OHM_DEFAULT_RUSTFLAGS)
            .all(|(actual, expected)| actual == expected)
    {
        &rustflags[OHM_DEFAULT_RUSTFLAGS.len()..]
    } else {
        rustflags
    }
}

/// Detects either spelling of the compiler's path remapping option.
fn has_remap_path_prefix(args: &[impl AsRef<str>]) -> bool {
    args.iter()
        .map(AsRef::as_ref)
        .any(|arg| arg == "--remap-path-prefix" || arg.starts_with("--remap-path-prefix="))
}

/// Keeps source identities in compiled artifacts stable across seeded worktrees.
fn worktree_seed_remap(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> Option<WorktreeSeedRemap> {
    let rustdoc = unit.mode.is_doc() || unit.mode.is_doc_scrape();
    let flags = if rustdoc {
        &unit.rustdocflags
    } else {
        &unit.rustflags
    };
    let extra_args = build_runner
        .bcx
        .extra_args_for(unit)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let compiler_args = unit
        .profile
        .rustflags
        .iter()
        .map(|arg| arg.as_str())
        .chain(extra_args.iter().map(String::as_str))
        .chain(flags.iter().map(String::as_str));
    let unstable = build_runner.bcx.gctx.cli_unstable();
    let enabled = unstable.ohm_worktree_seeds()
        && !unit.is_std
        && unit.pkg.package_id().source_id().is_path()
        && unit.profile.trim_paths.is_none();
    if !enabled {
        return None;
    }
    // Rustdoc requires -Zunstable-options for --remap-path-scope. Rustc accepts
    // only one scope, so preserve any scope already supplied by the caller.
    let mut use_object_scope = !rustdoc;
    let mut local_inputs = true;
    let mut local_sources = true;
    let mut coverage = false;
    let mut full_debug_info = unit.profile.debuginfo.into_inner() == TomlDebugInfo::Full;
    let skip_remap = may_have_compiler_option(compiler_args, |name, value, possible_operand| {
        match name {
            // The seed's cwd mapping wins over explicit rules.
            "remap-path-prefix" => return true,
            "remap-path-scope" => {
                use_object_scope = false;
                local_sources = false;
            }
            "remap-cwd-prefix" | "remap_cwd_prefix" => {
                use_object_scope = false;
                local_inputs = false;
            }
            "g" => full_debug_info = true,
            "debuginfo" => full_debug_info = matches!(value, "2" | "full"),
            // llvm-cov opens the source filenames embedded in instrumented artifacts.
            "instrument-coverage" | "instrument_coverage" => {
                coverage = !matches!(value, "0" | "n" | "no" | "off" | "false");
            }
            _ => return false,
        }
        possible_operand
    });
    if skip_remap || coverage {
        return None;
    }
    // With a synthetic compilation directory, a debugger can silently open
    // source in the wrong checkout. Prefer real paths for full debuginfo
    // unless the user explicitly requested worktree seeding.
    if full_debug_info && !rustdoc && unstable.ohm_worktree_seeds.is_none() {
        return None;
    }
    let flags: &'static [&str] = if use_object_scope {
        &[OHM_WORKTREE_SEED_RUSTFLAG, "--remap-path-scope=object"]
    } else {
        &[OHM_WORKTREE_SEED_RUSTFLAG]
    };
    Some(WorktreeSeedRemap {
        flags,
        local_inputs,
        local_sources: local_inputs && local_sources,
    })
}

#[derive(Hash)]
struct WorktreeSeedRemap {
    flags: &'static [&'static str],
    local_inputs: bool,
    local_sources: bool,
}

fn add_worktree_seed_flags(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    cmd: &mut ProcessBuilder,
) {
    const INPUT_PATHS: &str = "__CARGO_OHM_WORKTREE_INPUT_PATHS";
    cmd.env_remove(INPUT_PATHS);
    cmd.env_remove(OHM_WORKTREE_SOURCE_PATHS);
    let Some(remap) = worktree_seed_remap(build_runner, unit) else {
        return;
    };
    // Keep the checkout out of the incremental compatibility hash. The compiler
    // can still use the physical file when file!() selects a compile-time input.
    cmd.args(remap.flags);
    if remap.local_inputs {
        cmd.env(INPUT_PATHS, "1");
    }
    if remap.local_sources {
        cmd.env(OHM_WORKTREE_SOURCE_PATHS, unit.pkg.root());
    }
}

/// A library can assemble external inputs before any executable is linked.
/// Ask the driver that actually emits this unit's objects whether it can track them.
fn unit_checks_relink_inputs(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    let bcx = build_runner.bcx;
    let unstable = bcx.gctx.cli_unstable();
    // `dep_info::has_link_only_marker` reads rustc's marker only on Unix. Elsewhere the
    // marker would stay an ordinary missing input and dirty the unit on every build.
    cfg!(unix)
        && (unstable.ohm_defaults() || unstable.relink_only())
        // Shared check/build stages need the same tracked compiler options.
        && (matches!(unit.mode, CompileMode::Build | CompileMode::Test)
            || unit_uses_ohm_shared_stages(build_runner, unit))
        && !(bcx.build_config.primary_unit_rustc.is_some() && build_runner.is_primary_package(unit))
        && bcx
            .rustc()
            .supports_relink_input_checks(bcx.gctx, bcx.ws.is_member(&unit.pkg))
}

/// Restoring an unchanged public metadata generation can preserve the mtime of a
/// rewritten file. Units that reuse compilation or codegen must check the contents
/// of direct inputs, including when the dependency was built by a previous command.
fn unit_fingerprint_method(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<FingerprintMethod> {
    if worktree_seed_remap(build_runner, unit).is_some()
        || fingerprint::unit_can_use_early_cutoff(build_runner, unit)
        || fingerprint::unit_can_use_relink_only(build_runner, unit)
    {
        Ok(FingerprintMethod::Content)
    } else if build_runner.bcx.gctx.cli_unstable().checksum_freshness {
        Ok(build_runner
            .bcx
            .gctx
            .build_config()?
            .fingerprint
            .unwrap_or_default())
    } else {
        Ok(FingerprintMethod::Mtime)
    }
}

/// Returns the private namespace whose completed artifacts may seed another worktree.
fn unit_worktree_seed_namespace(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> Option<PathBuf> {
    (worktree_seed_remap(build_runner, unit).is_some()
        && build_runner.bcx.ws.shared_registry_cache_enabled())
    .then(|| build_runner.files().worktree_seed_namespace(unit))
}

/// Whether rustc can report nonempty Rust library metadata for this target.
/// This includes library examples, but excludes binaries and native-only libraries.
fn has_rust_library_metadata(unit: &Unit) -> bool {
    let (TargetKind::Lib(types) | TargetKind::ExampleLib(types)) = unit.target.kind() else {
        return false;
    };
    types
        .iter()
        .any(|ty| matches!(ty, CrateType::Lib | CrateType::Rlib | CrateType::Dylib))
}

/// A library's reported metadata can have readers outside the current graph.
/// Its dependency references must survive edits that leave public hashes unchanged.
fn check_references_dependency_metadata(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    matches!(unit.mode, CompileMode::Check { test: false })
        && has_rust_library_metadata(unit)
        && runner
            .unit_deps(unit)
            .iter()
            .any(|dep| has_rust_library_metadata(&dep.unit))
}

/// Skips public API production when an output cannot expose a reusable changed interface.
fn unit_suppresses_default_public_api_hash(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> bool {
    build_runner.bcx.gctx.cli_unstable().ohm_defaults()
        && ((build_runner.is_terminal_check_unit(unit)
            && !unit_uses_ohm_shared_stages(build_runner, unit)
            && !check_references_dependency_metadata(build_runner, unit))
            || matches!(unit.mode, CompileMode::Test | CompileMode::Doctest)
            || (matches!(unit.mode, CompileMode::Build | CompileMode::Check { .. })
                && unit.target.is_lib()
                && !unit.target.proc_macro()
                && !unit.artifact.is_true()
                && unit
                    .target
                    .rustc_crate_types()
                    .iter()
                    .all(|kind| matches!(kind, CrateType::Lib | CrateType::Rlib))
                && build_runner.is_immutable_shared_registry_unit(unit)))
        && fingerprint::unit_public_api_hash_override(build_runner, unit).is_none()
}

/// Terminal library checks have no consumer for their metadata. Require a
/// dedicated unit directory and a compiler that can finish analysis without
/// producing an rmeta file.
fn terminal_library_check(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    use crate::workspace::features::OhmTerminalChecks;

    let bcx = runner.bcx;
    let enabled = match bcx.gctx.cli_unstable().ohm_terminal_checks {
        OhmTerminalChecks::Off => false,
        OhmTerminalChecks::Plain => !bcx.build_config.emit_json(),
        OhmTerminalChecks::Diagnostics => true,
    };
    enabled
        && bcx.build_config.allow_terminal_check
        && matches!(unit.mode, CompileMode::Check { test: false })
        && runner.is_terminal_check_unit(unit)
        && unit.target.is_lib()
        && unit
            .target
            .rustc_crate_types()
            .iter()
            .all(|kind| matches!(kind, CrateType::Lib | CrateType::Rlib))
        && unit.profile.incremental
        && bcx.ws.is_member(&unit.pkg)
        && bcx.gctx.cli_unstable().ohm_defaults()
        && bcx.gctx.cli_unstable().build_dir_new_layout
        && unit_uses_ohm_shared_stages(runner, unit)
        && supports_check_hint(runner, unit, "-Zohm-check-only")
}

/// Only binary checks may reuse a result after a dependency's declaration locations move.
/// Intermediates can reexport those locations in their own metadata.
fn terminal_check_hash(runner: &BuildRunner<'_, '_>, unit: &Unit, check_messages: bool) -> bool {
    if !runner.bcx.gctx.cli_unstable().ohm_defaults()
        || !matches!(unit.mode, CompileMode::Check { test: false })
        || !unit.target.is_lib()
        || unit.target.proc_macro()
        || unit.artifact.is_true()
        || !unit.profile.incremental
        || !runner.bcx.ws.is_member(&unit.pkg)
        || fingerprint::unit_public_api_hash_override(runner, unit).is_some()
    {
        return false;
    }

    // A library selected alongside its binaries is both a root and a
    // dependency. Keep its fingerprint compatible with --lib, where there
    // is no reader and rustc may still prefer the whole-crate hash. A graph
    // with an intermediate reader must always request the exact key.
    if runner.is_terminal_check_unit(unit) {
        return !check_messages
            && unit.pkg.manifest().targets().iter().any(|t| t.is_bin())
            && runner
                .bcx
                .rustc()
                .supports_metadata_hint(runner.bcx.gctx, "-Zohm-terminal-check-hash");
    }
    // The receipt changes the encoding hint, never the fingerprint.
    if check_messages && only_unused_binary_consumers(runner, unit) {
        return false;
    }

    let mut found_consumer = false;
    for (consumer, dependencies) in &runner.bcx.unit_graph {
        if dependencies.iter().any(|dep| dep.unit == *unit) {
            if !runner.is_terminal_check_unit(consumer)
                || !consumer.target.is_bin()
                || consumer.mode != unit.mode
                || (check_messages && !can_replay_terminal_diagnostics(runner, unit, consumer))
            {
                return false;
            }
            found_consumer = true;
        }
    }
    found_consumer
        && runner
            .bcx
            .rustc()
            .supports_metadata_hint(runner.bcx.gctx, "-Zohm-terminal-check-hash")
}

/// Ask rustc to account for metadata inherited through this library, including
/// foreign trait implementations which are visible without an explicit reexport.
fn supports_transitive_check_hash(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    supports_check_hint(runner, unit, "-Zohm-transitive-check-hash")
}

/// Check hints are safe only for the unmodified compiler invocation.
fn supports_check_hint(runner: &BuildRunner<'_, '_>, unit: &Unit, hint: &str) -> bool {
    let rustc = runner.bcx.rustc();
    rustc.wrapper.is_none()
        && rustc.workspace_wrapper.is_none()
        && runner.bcx.build_config.primary_unit_rustc.is_none()
        && unit.profile.rustflags.is_empty()
        && runner.bcx.extra_args_for(unit).is_none_or(Vec::is_empty)
        && unit_rustflags_without_ohm_defaults(
            runner.bcx.gctx,
            runner.rustflags_for_cache_admission(unit),
        )
        .iter()
        .all(|flag| flag == OHM_EARLY_METADATA_RUSTFLAG)
        && rustc.supports_metadata_hint(runner.bcx.gctx, hint)
}

/// A declaration can move without changing a terminal hash. Replay a warning
/// only if its locations all come from a file checked for freshness by the binary.
fn can_replay_terminal_diagnostics(
    runner: &BuildRunner<'_, '_>,
    producer: &Unit,
    unit: &Unit,
) -> bool {
    let path = runner.files().message_cache_path(unit);
    if matches!(path.try_exists(), Ok(false)) {
        // A new binary will be checked anyway. For an existing binary, a removed
        // output file may have contained a warning referring to this library.
        let fingerprint = runner.files().fingerprint_file_path(unit, "");
        return matches!(fingerprint.try_exists(), Ok(false));
    }
    let Ok(output) = paths::read_regular_bounded(&path, 1024 * 1024) else {
        return false;
    };
    if !output.ends_with(b"\n") {
        return false;
    }
    let inputs = OnceCell::new();
    let is_local = |name: &str| {
        if !Path::new(name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return false;
        }
        let inputs = inputs.get_or_init(|| {
            // Do not infer source identity from remapped diagnostic paths.
            let rustc = runner.bcx.rustc();
            if rustc.wrapper.is_some()
                || rustc.workspace_wrapper.is_some()
                || runner.bcx.build_config.primary_unit_rustc.is_some()
                || !worktree_seed_remap(runner, producer)?.local_sources
                || !worktree_seed_remap(runner, unit)?.local_sources
            {
                return None;
            }
            fingerprint::parse_dep_info(
                unit.pkg.root(),
                &runner.files().build_root(unit),
                &fingerprint::dep_info_loc(runner, unit),
            )
            .ok()?
        });
        let path = runner.bcx.ws.root().join(name);
        path.starts_with(unit.pkg.root())
            && inputs.as_ref().is_some_and(|info| {
                info.foreign_span_marker.is_none() && info.files.contains_key(&path)
            })
    };
    std::str::from_utf8(&output).is_ok_and(|lines| {
        lines.lines().all(|line| {
            serde_json::from_str::<serde_json::Value>(line).is_ok_and(|message| {
                match message["$message_type"].as_str() {
                    Some("unused_extern" | "artifact") => true,
                    Some("diagnostic") => local_terminal_warning(&message, &is_local),
                    _ => false,
                }
            })
        })
    })
}

/// A diagnostic can also refer to declaration locations in its message text.
/// Limit reuse to known lints and check every label and suggestion, including
/// notes. An expansion may refer to another crate even when the call is local.
fn local_terminal_warning(message: &serde_json::Value, is_local: impl Fn(&str) -> bool) -> bool {
    use serde_json::Value;
    if message["level"] != "warning" {
        return false;
    }
    let (Some(spans), Some(children)) =
        (message["spans"].as_array(), message["children"].as_array())
    else {
        return false;
    };
    if spans.is_empty() {
        return message.get("code").is_some_and(Value::is_null)
            && children.is_empty()
            && message["message"].as_str().is_some_and(|text| {
                text == "1 warning emitted"
                    || text
                        .strip_suffix(" warnings emitted")
                        .is_some_and(|n| n.parse::<usize>().is_ok_and(|n| n >= 2))
            });
    }
    if !matches!(
        message["code"]["code"].as_str(),
        Some("dead_code" | "deprecated" | "mismatched_lifetime_syntaxes" | "unexpected_cfgs")
    ) {
        return false;
    }
    let Some(name) = spans[0]["file_name"].as_str() else {
        return false;
    };
    let local = |span: &Value| {
        span["file_name"] == name && span.get("expansion").is_some_and(Value::is_null)
    };
    spans.iter().any(|span| span["is_primary"] == true)
        && spans.iter().all(local)
        && children.iter().all(|child| {
            matches!(child["level"].as_str(), Some("note" | "help"))
                && child.get("code").is_some_and(Value::is_null)
                && child["children"].as_array().is_some_and(Vec::is_empty)
                && child["spans"]
                    .as_array()
                    .is_some_and(|s| s.iter().all(local))
        })
        && is_local(name)
}

/// Prefer whole-crate invalidation when the library still needs stable dependency
/// references but no consumer needs a fine-grained public API hash.
///
/// This only selects a rustc encoding strategy. Consumers still receive the library
/// and all the usual freshness and link checks, even if their usage has since changed.
/// Keep the unit identity so a wider graph may use either fresh representation.
fn prefer_full_crate_hash(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    if !matches!(
        unit.mode,
        CompileMode::Build | CompileMode::Check { test: false }
    ) || !has_rust_library_metadata(unit)
        || unit.artifact.is_true()
    {
        return false;
    }
    let terminal = runner.is_terminal_check_unit(unit)
        && (!unit_uses_ohm_shared_stages(runner, unit)
            || (unit.profile.incremental
                && runner.bcx.ws.is_member(&unit.pkg)
                && runner.files().terminal_hash_marker(unit).is_file()));
    (terminal || only_unused_binary_consumers(runner, unit))
        && fingerprint::unit_public_api_hash_override(runner, unit).is_none()
        && runner
            .bcx
            .rustc()
            .supports_metadata_hint(runner.bcx.gctx, "-Zohm-prefer-full-crate-hash")
}

/// Whether this package's binaries are the only consumers and previously ignored the library.
fn only_unused_binary_consumers(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    if !unit.target.is_lib()
        || !unit.profile.incremental
        || !runner.is_primary_package(unit)
        || !runner.bcx.roots.contains(unit)
        || runner.bcx.roots.iter().any(|root| root.pkg != unit.pkg)
    {
        return false;
    }

    let mut found_consumer = false;
    for (consumer, dependencies) in &runner.bcx.unit_graph {
        for dep in dependencies.iter().filter(|dep| dep.unit == *unit) {
            if consumer.pkg != unit.pkg
                || !consumer.target.is_bin()
                || consumer.mode != unit.mode
                || dep.manifest_deps.0.is_some()
                || !ohm_early_tests::previously_unused(runner, consumer, dep.extern_crate_name)
            {
                return false;
            }
            found_consumer = true;
        }
    }
    found_consumer
}

/// Shares compiler identity across ordinary debug checks and builds, including
/// non-incremental dependencies whose identity reaches an incremental consumer.
/// Cargo's artifact and fingerprint identities remain distinct for each mode.
fn unit_uses_ohm_shared_stages(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    let bcx = build_runner.bcx;
    bcx.gctx.cli_unstable().ohm_shared_stages()
        && unit.profile.root == ProfileRoot::Debug
        && unit.profile.codegen_backend.is_none()
        && matches!(
            unit.mode,
            CompileMode::Build | CompileMode::Check { test: false }
        )
        && !unit.is_std
        && !unit.target.is_compile_time_dependency()
        && !unit.artifact.is_true()
        && (bcx.rustc().workspace_wrapper.is_none() || !bcx.ws.is_member(&unit.pkg))
        && bcx.rustc().supports_ohm_shared_stages(bcx.gctx)
}

/// Workspace-private evidence for a registry crate and the mode chosen for this invocation.
struct RegistryObserver {
    hint: PathBuf,
    incremental: bool,
}

fn registry_observer_history(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    rustc: &ProcessBuilder,
) -> Option<PathBuf> {
    let package = unit.pkg.package_id();
    if !package.source_id().is_remote_registry()
        || !unit.target.is_lib()
        || !unit
            .target
            .rustc_crate_types()
            .iter()
            .all(|ty| matches!(ty, CrateType::Lib | CrateType::Rlib))
        || !build_runner.bcx.gctx.cli_unstable().ohm_defaults()
        || !unit_uses_ohm_shared_stages(build_runner, unit)
        || build_runner.files().is_shared_registry_unit(unit)
        || !build_runner
            .bcx
            .profiles
            .registry_observer_incremental(package)
        // Extra arguments to cargo rustc can change a registry root's identity
        // without changing its ordinary check/build metadata.
        || build_runner.bcx.extra_args_for(unit).is_some_and(|args| !args.is_empty())
        || rustc.get_args().any(|arg| {
            let bytes = arg.as_encoded_bytes();
            // An opaque response file may already select an incremental directory.
            bytes.starts_with(b"@")
                || bytes.starts_with(b"incremental=")
                || bytes.starts_with(b"-Cincremental=")
                || bytes.starts_with(b"--codegen=incremental=")
        })
    {
        return None;
    }
    build_runner.files().registry_observer_hint(unit)
}

/// Generators run during a cold check as well as a build. Limit the
/// extra LLVM work to their level-0 host libraries under an unmodified profile.
fn unit_uses_ohm_build_helper(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    let bcx = build_runner.bcx;
    unit.kind == CompileKind::Host
        && unit.mode == CompileMode::Build
        && unit.profile.opt_level.as_str() == "0"
        && unit.profile.codegen_units.is_none()
        && unit.profile.codegen_backend.is_none()
        && unit.profile.debuginfo.into_inner() == TomlDebugInfo::None
        && unit.profile.rustflags.is_empty()
        && unit.target.is_lib()
        && !unit.artifact.is_true()
        && unit
            .target
            .rustc_crate_types()
            .iter()
            .all(|ty| matches!(ty, CrateType::Lib | CrateType::Rlib))
        && bcx.profiles.is_build_helper(unit.pkg.package_id())
        && bcx.extra_args_for(unit).is_none_or(|args| args.is_empty())
        && build_runner.configured_rustflags(unit).is_empty()
}

fn unit_uses_ohm_incremental_codegen(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    let gctx = build_runner.bcx.gctx;
    if !gctx.cli_unstable().ohm_defaults()
        || unit.profile.root != ProfileRoot::Debug
        || !unit.profile.incremental
        || !matches!(unit.profile.opt_level.as_str(), "0" | "1")
        || unit.profile.codegen_backend.is_some()
        || !(matches!(unit.mode, CompileMode::Build | CompileMode::Test)
            || unit_uses_ohm_shared_stages(build_runner, unit))
        || unit.target.is_compile_time_dependency()
        || !build_runner.bcx.ws.is_member(&unit.pkg)
    {
        return false;
    }

    let extra_args = build_runner
        .bcx
        .extra_args_for(unit)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let user_rustflags = unit_rustflags_without_ohm_defaults(gctx, &unit.rustflags);
    let mut options = unit
        .pkg
        .manifest()
        .lint_rustflags()
        .iter()
        .map(String::as_str)
        .chain(unit.profile.rustflags.iter().map(|flag| flag.as_str()))
        .chain(extra_args.iter().map(String::as_str))
        .chain(user_rustflags.iter().map(String::as_str));

    while let Some(argument) = options.next() {
        let option = if argument == "-C" || argument == "-Z" {
            options.next()
        } else {
            argument
                .strip_prefix("-C")
                .or_else(|| argument.strip_prefix("-Z"))
        };
        let Some(option) = option else {
            continue;
        };
        if option.starts_with("instrument-coverage")
            || option.starts_with("profile-generate")
            || option.starts_with("profile-use")
            || option.starts_with("sanitizer")
            || option.starts_with("codegen-backend")
            || option
                .strip_prefix("opt-level=")
                .is_some_and(|level| !matches!(level, "0" | "1"))
        {
            return false;
        }
    }

    build_runner
        .bcx
        .rustc()
        .supports_ohm_incremental_codegen(gctx)
}

/// Enables local monomorphization reuse without requiring a public API hash.
fn unit_uses_ohm_incremental_mono_partitions(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> bool {
    unit_uses_ohm_incremental_codegen(build_runner, unit)
        && build_runner
            .bcx
            .rustc()
            .supports_ohm_incremental_mono_partitions(build_runner.bcx.gctx)
}

/// A glorified callback for executing calls to rustc. Rather than calling rustc
/// directly, we'll use an `Executor`, giving clients an opportunity to intercept
/// the build calls.
pub trait Executor: Send + Sync + 'static {
    /// Called after a rustc process invocation is prepared up-front for a given
    /// unit of work (may still be modified for runtime-known dependencies, when
    /// the work is actually executed).
    fn init(&self, _build_runner: &BuildRunner<'_, '_>, _unit: &Unit) {}

    /// In case of an `Err`, Cargo will not continue with the build process for
    /// this package.
    fn exec(
        &self,
        cmd: &ProcessBuilder,
        id: PackageId,
        target: &Target,
        mode: CompileMode,
        on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
    ) -> CargoResult<()>;

    /// Queried when queuing each unit of work. If it returns true, then the
    /// unit will always be rebuilt, independent of whether it needs to be.
    fn force_rebuild(&self, _unit: &Unit) -> bool {
        false
    }
}

/// A `DefaultExecutor` calls rustc without doing anything else. It is Cargo's
/// default behaviour.
#[derive(Copy, Clone)]
pub struct DefaultExecutor;

impl Executor for DefaultExecutor {
    #[instrument(name = "rustc", skip_all, fields(package = id.name().as_str(), process = cmd.to_string()))]
    fn exec(
        &self,
        cmd: &ProcessBuilder,
        id: PackageId,
        _target: &Target,
        _mode: CompileMode,
        on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
    ) -> CargoResult<()> {
        cmd.exec_with_streaming(on_stdout_line, on_stderr_line, false)
            .map(drop)
    }
}

/// Builds up and enqueue a list of pending jobs onto the `job` queue.
///
/// Starting from the `unit`, this function recursively calls itself to build
/// all jobs for dependencies of the `unit`. Each of these jobs represents
/// compiling a particular package.
///
/// Note that **no actual work is executed as part of this**, that's all done
/// next as part of [`JobQueue::execute`] function which will run everything
/// in order with proper parallelism.
#[tracing::instrument(skip(build_runner, jobs, exec))]
fn compile<'gctx>(
    build_runner: &mut BuildRunner<'_, 'gctx>,
    jobs: &mut JobQueue<'gctx>,
    unit: &Unit,
    exec: &Arc<dyn Executor>,
    force_rebuild: bool,
) -> CargoResult<()> {
    if !build_runner.compiled.insert(unit.clone()) {
        return Ok(());
    }

    let lock = if build_runner.bcx.gctx.cli_unstable().fine_grain_locking {
        Some(build_runner.lock_manager.lock_shared(build_runner, unit)?)
    } else {
        None
    };

    match build_runner
        .bcx
        .gctx
        .build_config()?
        .fingerprint
        .unwrap_or_default()
    {
        FingerprintMethod::Content => {
            if !build_runner.bcx.gctx.cli_unstable().checksum_freshness {
                build_runner.bcx.gctx.shell().warn(
                    r#"ignoring `build.fingerprint = "content"` without `-Zchecksum-freshness`"#,
                )?;
            }
        }
        FingerprintMethod::Mtime => {}
    }

    // If we are in `--compile-time-deps` and the given unit is not a compile time
    // dependency, skip compiling the unit and jumps to dependencies, which still
    // have chances to be compile time dependencies
    if !unit.skip_non_compile_time_dep {
        // Build up the work to be done to compile this unit, enqueuing it once
        // we've got everything constructed.
        fingerprint::prepare_init(build_runner, unit)?;

        let job = if unit.mode.is_run_custom_build() {
            custom_build::prepare(build_runner, unit)?
        } else if unit.mode.is_doc_test() && !cached_doctests::enabled(build_runner.bcx, unit) {
            // Rustdoc builds these targets when the test runner executes them.
            Job::new_fresh()
        } else {
            let force = exec.force_rebuild(unit) || force_rebuild;
            let reused_test = build_runner
                .reused_test_check(unit)
                .filter(|_| !force)
                .cloned();
            let mut job = if reused_test.is_some() {
                Job::new_fresh()
            } else {
                fingerprint::prepare_target(build_runner, unit, force)?
            };
            if let Some(native) = &reused_test {
                job.before(
                    reused_test_check_work(build_runner, unit, native)?.then(link_targets(
                        build_runner,
                        unit,
                        true,
                    )?),
                );
            } else if unit.mode.is_doc_test() {
                if job.freshness().is_dirty() {
                    job.defer_doctest(force);
                }
            } else if job.freshness().is_dirty() {
                let work = if unit.mode.is_doc() || unit.mode.is_doc_scrape() {
                    rustdoc(build_runner, unit)?
                } else {
                    rustc(build_runner, unit, exec, force)?
                };
                job.before(work.then(link_targets(build_runner, unit, false)?));
            } else if build_runner.shares_library_report(unit)
                && build_runner.is_metadata_only_reused_registry_dependency(unit)
            {
                // The check root already emits the diagnostics. Report the metadata
                // used by its dependents without replaying those diagnostics again.
                job.before(link_targets(build_runner, unit, true)?);
            } else {
                let output_options = OutputOptions::for_fresh(build_runner, unit);
                let manifest = ManifestErrorContext::new(build_runner, unit);
                let work = replay_output_cache(
                    unit.pkg.package_id(),
                    manifest,
                    &unit.target,
                    build_runner.files().message_cache_path(unit),
                    output_options,
                );
                // Need to link targets on both the dirty and fresh.
                job.before(work.then(link_targets(build_runner, unit, true)?));
            }

            // Record only a change in demand. I/O failures or races affect
            // output selection and can never make a stale unit fresh.
            if matches!(unit.mode, CompileMode::Check { test: false })
                && unit.target.is_lib()
                && build_runner.bcx.ws.is_member(&unit.pkg)
                && build_runner.bcx.gctx.cli_unstable().ohm_defaults()
            {
                let files = build_runner.files();
                let metadata = files.metadata(unit);
                // Start with per-item hashes. After successive terminal checks we
                // can use the cheaper whole-crate hash. A consumer, even of fresh
                // metadata, restores per-item hashing on the next edit.
                if !metadata.check_only
                    && unit.profile.incremental
                    && unit_uses_ohm_shared_stages(build_runner, unit)
                {
                    let marker = files.terminal_hash_marker(unit);
                    if build_runner.is_terminal_check_unit(unit) {
                        // Cache the compiler capability on the initial check, so
                        // selecting the hint on an edit won't need another probe.
                        if job.freshness().is_dirty()
                            && build_runner.bcx.rustc().supports_metadata_hint(
                                build_runner.bcx.gctx,
                                "-Zohm-prefer-full-crate-hash",
                            )
                        {
                            job.after(Work::new(move |_| {
                                let _ = std::fs::File::create_new(&marker);
                                Ok(())
                            }));
                        }
                    } else if marker.exists() {
                        job.after(Work::new(move |_| {
                            let _ = std::fs::remove_file(&marker);
                            Ok(())
                        }));
                    }
                }
                if metadata.anticipates_metadata && job.freshness().is_dirty() {
                    let marker = files.unrequested_metadata_marker(unit);
                    job.after(Work::new(move |_| {
                        let _ = std::fs::File::create_new(&marker);
                        Ok(())
                    }));
                } else if !metadata.check_only && !metadata.anticipates_metadata {
                    let marker = files.unrequested_metadata_marker(unit);
                    if marker.exists() {
                        job.after(Work::new(move |_| {
                            let _ = std::fs::remove_file(&marker);
                            Ok(())
                        }));
                    }
                }
            }

            // If -Zfine-grain-locking is enabled, we wrap the job with an upgrade to exclusive
            // lock before starting, then downgrade to a shared lock after the job is finished.
            if build_runner.bcx.gctx.cli_unstable().fine_grain_locking
                && (job.freshness().is_dirty() || reused_test.is_some())
            {
                if let Some(lock) = lock {
                    // Here we unlock the current shared lock to avoid deadlocking with other cargo
                    // processes. Then we configure our compile job to take an exclusive lock
                    // before starting. Once we are done compiling (including both rmeta and rlib)
                    // we downgrade to a shared lock to allow other cargo's to read the build unit.
                    // We will hold this shared lock for the remainder of compilation to prevent
                    // other cargo from re-compiling while we are still using the unit.
                    build_runner.lock_manager.unlock(&lock)?;
                    job.before(prebuild_lock_exclusive(lock.clone()));
                    job.after(downgrade_lock_to_shared(lock));
                }
            }

            job
        };
        jobs.enqueue(build_runner, unit, job)?;
    }

    // Be sure to compile all dependencies of this target as well.
    for dep in build_runner.unit_deps(unit) {
        if build_runner
            .deferred_dev_deps
            .dependencies
            .contains(&dep.unit)
            && build_runner.bcx.roots.contains(unit)
        {
            continue;
        }
        compile(build_runner, jobs, &dep.unit, exec, false)?;
    }

    Ok(())
}

/// Generates the warning message used when fallible doc-scrape units fail,
/// either for rustdoc or rustc.
fn make_failed_scrape_diagnostic(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    top_line: impl Display,
) -> String {
    let manifest_path = unit.pkg.manifest_path();
    let relative_manifest_path = manifest_path
        .strip_prefix(build_runner.bcx.ws.root())
        .unwrap_or(&manifest_path);

    format!(
        "\
{top_line}
    Try running with `--verbose` to see the error message.
    If an example should not be scanned, then consider adding `doc-scrape-examples = false` to its `[[example]]` definition in {}",
        relative_manifest_path.display()
    )
}

const RELINK_CACHE_VERSION: u32 = 6;

/// Hashes the explicit extern paths that rustc resolves when writing an rlink.
/// The recipe can outlive a symlink target even if its own bytes still match.
fn relink_extern_paths_hash(command: &ProcessBuilder) -> Option<u64> {
    use std::hash::{Hash, Hasher};

    let mut hash = crate::util::StableHasher::new();
    let cwd = command.get_cwd().unwrap_or(Path::new(""));
    let opaque = may_have_compiler_flag(command.get_args(), |name, value, _| {
        if name == "extern"
            && let Some((_, path)) = value.split_once('=')
        {
            let path = cwd.join(path);
            let resolved = crate::util::try_canonicalize(&path).unwrap_or(path);
            (value, resolved).hash(&mut hash);
        }
        false
    });
    (!opaque).then(|| Hasher::finish(&hash))
}

#[derive(Hash, serde::Deserialize, serde::Serialize)]
struct RelinkCacheFile {
    path: PathBuf,
    blake3: String,
}

#[derive(Hash, serde::Deserialize, serde::Serialize)]
struct RelinkCacheObject {
    path: PathBuf,
    len: u64,
    modified_nanos: u64,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct RelinkCacheManifest {
    version: u32,
    extern_paths_hash: Option<u64>,
    rlink: RelinkCacheFile,
    executable: RelinkCacheObject,
    objects: Vec<RelinkCacheFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unused_extern_names: Option<Vec<String>>,
}

impl RelinkCacheManifest {
    fn input_checksum(&self) -> u64 {
        crate::util::hash_u64((
            self.version,
            self.extern_paths_hash,
            &self.rlink,
            &self.executable,
            &self.objects,
        ))
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct CheckedRelinkManifest {
    input_checksum: u64,
    proof_checksum: u64,
    #[serde(flatten)]
    manifest: RelinkCacheManifest,
}

fn read_relink_manifest_slice(bytes: &[u8]) -> Option<CheckedRelinkManifest> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        path: PathBuf,
        blake3: String,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Object {
        path: PathBuf,
        len: u64,
        modified_nanos: u64,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
        input_checksum: u64,
        proof_checksum: u64,
        version: u32,
        extern_paths_hash: Option<u64>,
        rlink: File,
        executable: Object,
        objects: Vec<File>,
        #[serde(default)]
        unused_extern_names: Option<Vec<String>>,
    }

    fn file(value: File) -> RelinkCacheFile {
        RelinkCacheFile {
            path: value.path,
            blake3: value.blake3,
        }
    }

    // The writer emits a compact object. Read its fields directly rather than
    // buffering the manifest in serde's intermediate flatten representation.
    if bytes.first() == Some(&b'{') {
        if let Ok(fields) = serde_json::from_slice::<Fields>(bytes) {
            return Some(CheckedRelinkManifest {
                input_checksum: fields.input_checksum,
                proof_checksum: fields.proof_checksum,
                manifest: RelinkCacheManifest {
                    version: fields.version,
                    extern_paths_hash: fields.extern_paths_hash,
                    rlink: file(fields.rlink),
                    executable: RelinkCacheObject {
                        path: fields.executable.path,
                        len: fields.executable.len,
                        modified_nanos: fields.executable.modified_nanos,
                    },
                    objects: fields.objects.into_iter().map(file).collect(),
                    unused_extern_names: fields.unused_extern_names,
                },
            });
        }
    }

    // Flatten also validates unknown values, including nested out-of-range
    // numbers. Preserve that behavior and the original map-only root format.
    serde_json::from_slice(bytes).ok()
}

const RELINK_MANIFEST_SLICE_LIMIT: u64 = 1024 * 1024;

fn read_relink_manifest_json(
    mut reader: impl Read + Seek,
    len: Option<u64>,
) -> Option<CheckedRelinkManifest> {
    if let Some(len) = len.filter(|len| *len <= RELINK_MANIFEST_SLICE_LIMIT) {
        // The length is only a hint: read an extra byte so a growing file cannot
        // turn a valid JSON prefix into an accepted manifest. Bound the buffer
        // independently of the file's current size.
        let mut bytes = Vec::with_capacity(len as usize + 1);
        reader.by_ref().take(len + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 == len {
            return read_relink_manifest_slice(&bytes);
        }
        reader.rewind().ok()?;
    }

    // Keep streaming large files, or files whose length changed, from the same
    // opened descriptor rather than reopening a potentially different path.
    serde_json::from_reader(BufReader::new(reader)).ok()
}

struct RelinkCachePaths {
    rlink: PathBuf,
    executable: PathBuf,
    manifest: PathBuf,
    objects: PathBuf,
}

/// Keeps the last executable's unpacked debug objects until rustc replaces it.
struct PreviousDebugObjects<'a> {
    cache: &'a RelinkCachePaths,
    backup: tempfile::TempDir,
    replaced: bool,
}

impl Drop for PreviousDebugObjects<'_> {
    fn drop(&mut self) {
        if self.replaced {
            return;
        }

        let previous = self.backup.path().join("objects");
        let restore = self
            .cache
            .clear_codegen_temps()
            .and_then(|()| fs::rename(&previous, &self.cache.objects).map_err(Into::into));
        if let Err(err) = restore {
            self.backup.disable_cleanup(true);
            tracing::warn!(
                "could not restore debug objects from `{}`: {err}",
                previous.display()
            );
        }
    }
}

impl RelinkCachePaths {
    fn new(executable: PathBuf) -> Self {
        let rlink = executable.with_extension("rlink");
        let manifest = executable.with_extension("rlink-cache.json");
        let objects = executable.with_extension("rlink-objects");
        Self {
            rlink,
            executable,
            manifest,
            objects,
        }
    }

    /// Retains the objects referenced by this cache across full and link-only invocations.
    fn preserve_codegen(&self, rustc: &mut ProcessBuilder) {
        rustc.arg("-Z").arg("emit-rlink");
        let mut temps_dir = OsString::from("temps-dir=");
        temps_dir.push(&self.objects);
        rustc.arg("-Z").arg(temps_dir);
    }

    fn is_valid(&self, extern_paths_hash: Option<u64>) -> bool {
        let manifest = self.read_manifest();
        let Some(manifest) = manifest else {
            return false;
        };
        manifest.version == RELINK_CACHE_VERSION
            && manifest.extern_paths_hash.is_some()
            && manifest.extern_paths_hash == extern_paths_hash
            && manifest.rlink.path == self.rlink
            && manifest.executable.path == self.executable
            && self.has_object_directory()
            && !manifest.objects.is_empty()
            && file_matches(&manifest.rlink)
            && object_matches(&manifest.executable)
            && manifest.objects.iter().all(file_matches)
    }

    fn initialize(
        &self,
        extern_paths_hash: Option<u64>,
        unused_externs: Option<&std::collections::BTreeSet<InternedString>>,
    ) -> CargoResult<()> {
        let mut objects = Vec::new();
        for path in self.codegen_temps()? {
            match path.extension().and_then(OsStr::to_str) {
                Some("o" | "obj") => objects.push(cached_file(path)?),
                Some("bc") => paths::remove_file(&path)?,
                _ => {}
            }
        }
        // All paths come from one read_dir, so only their final component
        // differs. Keep the same order without reparsing the shared prefix.
        objects.sort_by(|left, right| left.path.as_os_str().cmp(right.path.as_os_str()));
        if objects.is_empty() {
            // A successful wrapper invocation may intentionally skip compilation.
            // The cache was invalidated before running rustc, so leave it absent.
            return Ok(());
        }
        let manifest = RelinkCacheManifest {
            version: RELINK_CACHE_VERSION,
            extern_paths_hash,
            rlink: cached_file(self.rlink.clone())?,
            executable: cached_object(self.executable.clone())?,
            objects,
            unused_extern_names: unused_externs.map(|unused_externs| {
                unused_externs
                    .iter()
                    .map(|unused_extern| unused_extern.as_str().to_owned())
                    .collect()
            }),
        };
        self.write_manifest(manifest)
    }

    fn has_object_directory(&self) -> bool {
        self.objects
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir())
    }

    fn codegen_temps(&self) -> CargoResult<Vec<PathBuf>> {
        if !self.has_object_directory() {
            return Ok(Vec::new());
        }
        let entries = match fs::read_dir(&self.objects) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        Ok(entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                matches!(
                    path.extension().and_then(OsStr::to_str),
                    Some("bc" | "o" | "obj")
                )
            })
            .collect())
    }

    /// Give rustc an empty directory without losing the last executable's split
    /// debug info on failure. The old relink recipe must stay invalid either way.
    fn begin_rebuild(
        &self,
        rustc: &ProcessBuilder,
    ) -> CargoResult<Option<PreviousDebugObjects<'_>>> {
        self.invalidate()?;
        let unpacked = may_have_compiler_option(rustc.get_args(), |name, value, _| {
            matches!(name, "split-debuginfo" | "split_debuginfo") && value == "unpacked"
        });
        if !unpacked || !self.has_object_directory() {
            self.clear_codegen_temps()?;
            return Ok(None);
        }

        let backup = tempfile::tempdir_in(self.objects.parent().unwrap())?;
        fs::rename(&self.objects, backup.path().join("objects"))?;
        Ok(Some(PreviousDebugObjects {
            cache: self,
            backup,
            replaced: false,
        }))
    }

    fn clear_codegen_temps(&self) -> CargoResult<()> {
        // rustc recreates this private directory on demand. Remove the entry
        // itself so a saved symlink cannot redirect cleanup or the next build.
        match fs::symlink_metadata(&self.objects) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&self.objects)
                .with_context(|| format!("failed to clear `{}`", self.objects.display())),
            Ok(_) => paths::remove_file(&self.objects),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn refresh_executable(&self) -> CargoResult<()> {
        let mut manifest = self
            .read_manifest()
            .ok_or_else(|| internal("validated relink cache manifest disappeared"))?;
        manifest.executable = cached_object(self.executable.clone())?;
        self.write_manifest(manifest)
    }

    fn write_manifest(&self, manifest: RelinkCacheManifest) -> CargoResult<()> {
        let input_checksum = manifest.input_checksum();
        let checked = CheckedRelinkManifest {
            input_checksum,
            proof_checksum: crate::util::hash_u64((input_checksum, &manifest.unused_extern_names)),
            manifest,
        };
        paths::write_atomic_no_follow(&self.manifest, serde_json::to_vec(&checked)?)?;
        Ok(())
    }

    fn read_manifest(&self) -> Option<RelinkCacheManifest> {
        let file = paths::open_regular(&self.manifest).ok()?;
        let len = file.metadata().ok().map(|metadata| metadata.len());
        let mut checked = read_relink_manifest_json(file, len)?;
        if checked.input_checksum != checked.manifest.input_checksum() {
            return None;
        }
        if checked.proof_checksum
            != crate::util::hash_u64((
                checked.input_checksum,
                &checked.manifest.unused_extern_names,
            ))
        {
            checked.manifest.unused_extern_names = None;
        }
        Some(checked.manifest)
    }

    fn proves_unused_extern(&self, extern_name: InternedString) -> bool {
        self.unused_extern_names()
            .is_some_and(|unused_externs| unused_externs.contains(&extern_name))
    }

    fn unused_extern_names(&self) -> Option<HashSet<InternedString>> {
        let Some(manifest) = self.read_manifest() else {
            return None;
        };

        if manifest.version != RELINK_CACHE_VERSION
            || manifest.executable.path != self.executable
            || !object_matches(&manifest.executable)
        {
            return None;
        }

        Some(
            manifest
                .unused_extern_names?
                .into_iter()
                .map(InternedString::from)
                .collect(),
        )
    }

    fn invalidate(&self) -> CargoResult<()> {
        for path in [&self.manifest, &self.rlink] {
            if let Err(error) = paths::remove_file(path)
                && !error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                return Err(error).with_context(|| {
                    format!("failed to invalidate relink cache `{}`", path.display())
                });
            }
        }
        Ok(())
    }
}

fn cached_file(path: PathBuf) -> CargoResult<RelinkCacheFile> {
    let mut hasher = blake3::Hasher::new();
    // Keep BLAKE3's wide reads without zeroing a 64 KiB buffer for every
    // object. File can fill the BufReader's uninitialized storage directly.
    let mut reader = BufReader::with_capacity(64 * 1024, paths::open_regular(&path)?);
    std::io::copy(&mut reader, &mut hasher)
        .with_context(|| format!("failed to hash `{}`", path.display()))?;
    Ok(RelinkCacheFile {
        path,
        blake3: hasher.finalize().to_hex().to_string(),
    })
}

fn file_matches(expected: &RelinkCacheFile) -> bool {
    cached_file(expected.path.clone()).is_ok_and(|actual| actual.blake3 == expected.blake3)
}

fn cached_object(path: PathBuf) -> CargoResult<RelinkCacheObject> {
    let metadata = fs::metadata(&path)?;
    let modified_nanos = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(|error| internal(format!("invalid mtime for `{}`: {error}", path.display())))?
        .as_nanos()
        .try_into()
        .map_err(|_| {
            internal(format!(
                "mtime for `{}` does not fit in u64",
                path.display()
            ))
        })?;
    Ok(RelinkCacheObject {
        path,
        len: metadata.len(),
        modified_nanos,
    })
}

fn object_matches(expected: &RelinkCacheObject) -> bool {
    cached_object(expected.path.clone())
        .map(|actual| {
            actual.len == expected.len && actual.modified_nanos == expected.modified_nanos
        })
        .unwrap_or(false)
}

fn unused_integration_self_dependency(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> Option<(UnitIndex, InternedString)> {
    if !unit.target.is_test() || unit.mode == CompileMode::Build {
        return None;
    }
    implicit_library_dependency(build_runner, unit)
}

/// Excludes transitive uses of an implicit library, including dev-dependency cycles.
fn implicit_library_dependency(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> Option<(UnitIndex, InternedString)> {
    let check = unit.mode == CompileMode::Check { test: true }
        && build_runner.bcx.gctx.cli_unstable().ohm_early_tests();
    if !build_runner.bcx.gctx.cli_unstable().ohm_defaults()
        || (!matches!(unit.mode, CompileMode::Build | CompileMode::Test) && !check)
        || build_runner.bcx.build_config.primary_unit_rustc.is_some()
        || matches!(unit.kind, CompileKind::Target(CompileTarget::Json { .. }))
        || build_runner.compilation.target_linker(unit.kind).is_some()
        || !build_runner
            .bcx
            .rustc()
            .supports_transparent_unused_externs(build_runner.bcx.gctx)
        || has_opaque_integration_linker_flags(build_runner, unit)
    {
        return None;
    }

    let dependencies = build_runner.unit_deps(unit);
    let mut self_dependencies = dependencies.iter().enumerate().filter(|(_, dependency)| {
        dependency.unit.pkg.package_id() == unit.pkg.package_id()
            && (dependency.unit.mode == CompileMode::Build
                || (check && dependency.unit.mode == CompileMode::Check { test: false }))
            && dependency.unit.target.is_lib()
            && !dependency.unit.artifact.is_true()
            && dependency.manifest_deps.0.is_none()
            && !dependency.nounused
            && dependency
                .unit
                .target
                .rustc_crate_types()
                .iter()
                .all(|crate_type| matches!(crate_type, CrateType::Lib | CrateType::Rlib))
    });
    let (self_index, self_dependency) = self_dependencies.next()?;
    if self_dependencies.next().is_some() {
        return None;
    }

    let mut pending = dependencies
        .iter()
        .enumerate()
        .filter(|(index, dependency)| *index != self_index && dependency.unit.target.is_linkable())
        .map(|(_, dependency)| dependency.unit.clone())
        .collect::<Vec<_>>();
    let mut visited = HashSet::default();
    while let Some(dependency) = pending.pop() {
        if dependency.pkg.package_id() == unit.pkg.package_id() && dependency.target.is_lib() {
            return None;
        }
        if visited.insert(dependency.clone()) {
            pending.extend(
                build_runner
                    .unit_deps(&dependency)
                    .iter()
                    .filter(|dependency| dependency.unit.target.is_linkable())
                    .map(|dependency| dependency.unit.clone()),
            );
        }
    }

    Some((
        build_runner.bcx.unit_to_index[&self_dependency.unit],
        self_dependency.extern_crate_name,
    ))
}

/// Finds workspace libraries that cannot contribute to this test executable.
///
/// An unused direct `--extern` is insufficient: the same package may still be
/// linked through a different, actually used dependency. Walk only the roots
/// which the previous compiler invocation did not prove unused, then reject
/// every candidate package reachable from one of those roots. Comparing package
/// identities also rules out alternate features, profiles, and renamed edges.
fn unused_integration_workspace_dependencies(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    unused_extern_names: &HashSet<InternedString>,
) -> HashSet<UnitIndex> {
    let dependencies = build_runner.unit_deps(unit);
    let mut pending = dependencies
        .iter()
        .filter(|dependency| {
            dependency.unit.target.is_linkable()
                && !unused_extern_names.contains(&dependency.extern_crate_name)
        })
        .map(|dependency| dependency.unit.clone())
        .collect::<Vec<_>>();
    let mut reachable_units = HashSet::default();
    let mut reachable_packages = HashSet::default();

    while let Some(dependency) = pending.pop() {
        if reachable_units.insert(dependency.clone()) {
            reachable_packages.insert(dependency.pkg.package_id());
            pending.extend(
                build_runner
                    .unit_deps(&dependency)
                    .iter()
                    .filter(|dependency| dependency.unit.target.is_linkable())
                    .map(|dependency| dependency.unit.clone()),
            );
        }
    }

    let mut unused_dependencies = HashSet::default();
    for dependency in dependencies.iter().filter(|dependency| {
        let package_id = dependency.unit.pkg.package_id();

        package_id != unit.pkg.package_id()
            && build_runner.bcx.ws.is_member_id(package_id)
            && dependency.unit.kind == unit.kind
            && dependency.unit.mode == CompileMode::Build
            && dependency.unit.target.is_lib()
            && !dependency.unit.artifact.is_true()
            && !dependency.nounused
            && dependency.manifest_deps.0.is_some()
            && dependency.extern_crate_name.as_str() == dependency.unit.target.crate_name()
            && dependency.unit.pkg.manifest().links().is_none()
            && build_runner
                .find_build_script_units(&dependency.unit)
                .is_none()
            && !has_opaque_integration_linker_flags(build_runner, &dependency.unit)
            && dependency
                .unit
                .target
                .rustc_crate_types()
                .iter()
                .all(|crate_type| matches!(crate_type, CrateType::Lib | CrateType::Rlib))
            && unused_extern_names.contains(&dependency.extern_crate_name)
            && !reachable_packages.contains(&package_id)
            && dependencies
                .iter()
                .filter(|other| other.unit.pkg.package_id() == package_id)
                .count()
                == 1
    }) {
        unused_dependencies.insert(build_runner.bcx.unit_to_index[&dependency.unit]);
    }

    unused_dependencies
}

/// Conservatively checks for an option in the user-supplied rustc arguments.
/// Response files may supply any option. For `-C` and `-Z`, inspect the named suboption.
fn may_set_rustc_option(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    matches: impl Fn(&str, &str) -> bool,
) -> bool {
    let arguments = unit
        .profile
        .rustflags
        .iter()
        .map(|argument| argument.as_str())
        .chain(
            build_runner
                .bcx
                .extra_args_for(unit)
                .into_iter()
                .flatten()
                .map(String::as_str),
        )
        .chain(
            build_runner
                .rustflags_for_cache_admission(unit)
                .iter()
                .map(String::as_str),
        );
    may_have_compiler_option(arguments, |name, value, _| matches(name, value))
}

/// Visits possible options, including `-C` and `-Z` suboptions. Returns true on a
/// match or opaque input. The last callback argument is true when
/// the token could be the value of a preceding option, such as a search path.
pub(crate) fn may_have_compiler_option<'a, S: AsRef<OsStr> + ?Sized + 'a>(
    arguments: impl Iterator<Item = &'a S>,
    mut matches: impl FnMut(&str, &str, bool) -> bool,
) -> bool {
    may_have_compiler_flag(arguments, |name, value, possible_operand| {
        let (name, value) = if matches!(name, "C" | "codegen" | "Z") {
            value.split_once('=').unwrap_or((value, ""))
        } else {
            (name, value)
        };
        matches(name, value, possible_operand)
    })
}

/// Scans rustc flags before splitting codegen and unstable options. Inspect
/// every possible flag, including those in groups and those following a
/// potential operand. Treat response files and non-UTF-8 flags as opaque.
fn may_have_compiler_flag<'a, S: AsRef<OsStr> + ?Sized + 'a>(
    arguments: impl Iterator<Item = &'a S>,
    mut matches: impl FnMut(&str, &str, bool) -> bool,
) -> bool {
    let mut arguments = arguments.map(|arg| arg.as_ref().to_str()).peekable();
    let mut may_take_value = false;
    while let Some(argument) = arguments.next() {
        let Some(argument) = argument else {
            return true;
        };
        if argument.starts_with('@') {
            return true;
        }
        let possible_operand = std::mem::take(&mut may_take_value);
        let (name, value) = if let Some(long) = argument.strip_prefix("--") {
            long.split_once('=').unwrap_or((long, ""))
        } else if let Some(mut short) = argument.strip_prefix('-') {
            // In `-vglstatic=number`, only `-l` takes a value.
            while short.starts_with(['g', 'O', 'v']) {
                let (flag, rest) = short.split_at(1);
                if matches(flag, "", possible_operand) {
                    return true;
                }
                short = rest;
            }
            let Some(pair) = short.split_at_checked(1) else {
                continue;
            };
            pair
        } else {
            continue;
        };
        may_take_value = value.is_empty() && !argument.ends_with('=');
        let value = if may_take_value {
            arguments.peek().copied().flatten().unwrap_or_default()
        } else {
            value
        };
        if matches(name, value, possible_operand) {
            return true;
        }
    }
    false
}

/// The relink cache expects both the executable and its rlink at Cargo's planned paths.
fn has_custom_link_output(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    may_set_rustc_option(build_runner, unit, |name, value| match name {
        "o" | "extra-filename" | "extra_filename" | "no-link" | "no_link" => true,
        "emit" => value.split(',').any(|kind| kind.starts_with("link=")),
        _ => false,
    })
}

/// Whether rustc can resolve Rust crates from a `-L` search directory.
fn can_supply_rust_crates(path: &str) -> bool {
    !path.starts_with("native=") && !path.starts_with("framework=")
}

/// Whether another package can replace a Rust library without rebuilding the
/// script or changing the compiler arguments that expose it to this unit.
fn has_external_crate_inputs(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    build_runner
        .build_scripts
        .get(unit)
        .is_some_and(|s| s.previous_external_crate_path)
        || may_set_rustc_option(build_runner, unit, |name, value| match name {
            "extern" => true,
            "L" | "library-path" => can_supply_rust_crates(value),
            _ => false,
        })
}

/// Whether user-controlled compiler arguments can add untracked linker inputs.
fn has_opaque_integration_linker_flags(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    may_set_rustc_option(build_runner, unit, |name, _| {
        matches!(
            name,
            "l" | "L"
                | "extern"
                | "library-path"
                | "linker"
                | "link-arg"
                | "link_arg"
                | "link-args"
                | "link_args"
                | "pre-link-arg"
                | "pre_link_arg"
                | "pre-link-args"
                | "pre_link_args"
        )
    })
}

/// Dependency artifacts whose unchanged public metadata permits reusing consumer codegen.
fn relinkable_dependencies(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> HashSet<UnitIndex> {
    build_runner
        .unit_deps(unit)
        .iter()
        .filter(|dep| {
            dep.unit.mode == CompileMode::Build
                && !dep.unit.artifact.is_true()
                && dep.unit.target.is_lib()
                && dep
                    .unit
                    .target
                    .rustc_crate_types()
                    .iter()
                    .all(|crate_type| matches!(crate_type, CrateType::Lib | CrateType::Rlib))
        })
        .map(|dep| build_runner.bcx.unit_to_index[&dep.unit])
        .collect()
}

/// Returns the raw depfile name that rustc writes alongside the unit's artifacts.
fn rustc_dep_info_name(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> String {
    if let Some(extra) = build_runner.files().metadata(unit).c_extra_filename() {
        format!("{}-{extra}.d", unit.target.crate_name())
    } else {
        format!("{}.d", unit.target.crate_name())
    }
}

/// Creates a unit of work invoking `rustc` for building the `unit`.
#[tracing::instrument(skip_all)]
fn rustc(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    exec: &Arc<dyn Executor>,
    force: bool,
) -> CargoResult<Work> {
    let mut rustc = prepare_rustc(build_runner, unit)?;

    let name = unit.pkg.name();

    let outputs = build_runner.outputs(unit)?;
    let registry_observer = registry_observer_history(build_runner, unit, &rustc).map(|hint| {
        // A new rlib may adopt the mode learned from a previous check or build.
        // A live rlib retains the mode that produced it, including on upgrade.
        let incremental = unit.mode == CompileMode::Build
            && outputs
                .iter()
                .find(|o| o.path.extension() == Some(OsStr::new("rlib")))
                .is_some_and(|o| match o.path.symlink_metadata() {
                    Ok(metadata) => {
                        metadata.is_file()
                            && fingerprint::dep_info::was_registry_observer_incremental(
                                &fingerprint::dep_info_loc(build_runner, unit),
                            )
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        paths::read_regular_bounded(&hint, 2).is_ok_and(|bytes| bytes == b"1\n")
                    }
                    Err(_) => false,
                });
        if incremental {
            add_codegen_incremental(
                &mut rustc,
                &build_runner
                    .files()
                    .fingerprint_dir(unit)
                    .join("observer-incremental"),
            );
        }
        RegistryObserver { hint, incremental }
    });
    let root = build_runner.files().output_dir(unit);
    let unstable = build_runner.bcx.gctx.cli_unstable();
    let relink_cache = (unstable.collect_relink_cache()
        && fingerprint::unit_can_use_relink_only(build_runner, unit))
    .then(|| {
        outputs
            .iter()
            .find(|output| output.flavor == FileFlavor::Normal)
            .map(|output| RelinkCachePaths::new(output.path.clone()))
    })
    .flatten();
    #[cfg(all(feature = "ohm-defaults", target_os = "macos", target_arch = "aarch64"))]
    let use_native_driver =
        relink_cache.is_some() && native_link_driver::supported(build_runner, unit);
    let check_relink_inputs = unit_checks_relink_inputs(build_runner, unit);
    if check_relink_inputs {
        rustc.arg("-Zohm-check-relink-inputs");
    }
    let reuse_codegen = relink_cache.is_some() && unstable.relink_only() && check_relink_inputs;
    let source_arg = path_args(build_runner.bcx.ws, unit).0;
    let relinkable_dependencies = relinkable_dependencies(build_runner, unit);
    let unused_integration_dependency = unused_integration_self_dependency(build_runner, unit);
    #[cfg(all(
        feature = "ohm-defaults",
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    ))]
    let binary_dependency = (relink_cache.is_some()
        && check_relink_inputs
        && !force
        && unit.kind == CompileKind::Host
        && unit.mode == CompileMode::Build
        && build_runner.bcx.ws.is_member_id(unit.pkg.package_id())
        && !unit.pkg.has_custom_build()
        && !build_runner.bcx.build_config.sbom
        && !build_runner.bcx.build_config.future_incompat_report
        && !build_runner.bcx.build_config.dry_run
        && native_link_driver::declared_driver(build_runner, unit).is_some()
        // The unit's rustflags end with the generated linker flags.
        && build_runner.rustflags_for_cache_admission(unit).len() < unit.rustflags.len())
    .then(|| implicit_library_dependency(build_runner, unit))
    .flatten();
    #[cfg(not(all(
        feature = "ohm-defaults",
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )))]
    let binary_dependency = None;
    let record_dev_unused = ohm_deferred_dev_deps::supported(build_runner, unit);
    let dev_native_output_dirs = record_dev_unused
        .then(|| ohm_deferred_dev_deps::native_output_dirs(build_runner))
        .unwrap_or_default();
    let previous_dev_unused = record_dev_unused
        .then(|| {
            relink_cache
                .as_ref()
                .and_then(RelinkCachePaths::unused_extern_names)
        })
        .flatten();
    let deferred_dev_names =
        ohm_deferred_dev_deps::plan(build_runner, unit, previous_dev_unused.as_ref());
    let deferred_dev_retry = build_runner.deferred_dev_deps.retry.clone();
    let workspace_integration_proof = unused_integration_dependency
        .and_then(|_| relink_cache.as_ref())
        .and_then(RelinkCachePaths::unused_extern_names);
    let check_hint = unused_integration_dependency
        .filter(|_| build_runner.bcx.gctx.cli_unstable().ohm_early_tests())
        .map(|(_, name)| ohm_early_tests::CheckHint::new(build_runner, unit, name));
    let early_test = ohm_early_tests::dependency(
        build_runner,
        unit,
        workspace_integration_proof.as_ref(),
        check_hint.as_ref(),
    )
    .map(|(dependency, name)| {
        let dep_info = ohm_early_tests::wrapped_library_dep_info(build_runner, &dependency);
        build_runner
            .early_test_dependencies
            .insert(unit.clone(), dependency.clone());
        let completion = build_runner
            .early_test_completions
            .entry(dependency)
            .or_default()
            .clone();
        (completion, name, dep_info)
    });
    if let Some(cache) = &relink_cache {
        cache.preserve_codegen(&mut rustc);
    }

    // Prepare the native lib state (extra `-L` and `-l` flags).
    let build_script_outputs = Arc::clone(&build_runner.build_script_outputs);
    let current_id = unit.pkg.package_id();
    let manifest = ManifestErrorContext::new(build_runner, unit);
    let build_scripts = build_runner.build_scripts.get(unit).cloned();
    #[cfg(all(
        feature = "ohm-defaults",
        any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")
        )
    ))]
    let declared_link = relink_cache.as_ref().and_then(|_| {
        let scripts = build_scripts.as_ref()?;
        let linker = native_link_driver::declared_driver(build_runner, unit)?;
        let roots = scripts
            .to_link
            .iter()
            .map(|(id, metadata)| {
                Some((
                    *metadata,
                    build_runner
                        .bcx
                        .packages
                        .get_one(*id)
                        .ok()?
                        .root()
                        .to_owned(),
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        Some((linker, roots))
    });

    // If we are a binary and the package also contains a library, then we
    // don't pass the `-l` flags.
    let pass_l_flag = unit.target.is_lib() || !unit.pkg.targets().iter().any(|t| t.is_lib());

    let rustc_dep_info_loc = root.join(rustc_dep_info_name(build_runner, unit));
    let dep_info_loc = fingerprint::dep_info_loc(build_runner, unit);

    let mut output_options = OutputOptions::for_dirty(build_runner, unit);
    let package_id = unit.pkg.package_id();
    let target = Target::clone(&unit.target);
    let mode = unit.mode;

    exec.init(build_runner, unit);
    let exec = exec.clone();

    let root_output = build_runner.files().host_dest().map(|v| v.to_path_buf());
    let build_dir = build_runner.files().build_root(unit);
    let shared_registry_root = build_runner
        .bcx
        .ws
        .shared_registry_cache_enabled()
        .then(|| {
            build_runner
                .bcx
                .ws
                .configured_build_dir()
                .into_path_unlocked()
        });
    let pkg_root = unit.pkg.root().to_path_buf();
    let cwd = rustc
        .get_cwd()
        .unwrap_or_else(|| build_runner.bcx.gctx.cwd())
        .to_path_buf();
    let fingerprint_dir = build_runner.files().fingerprint_dir(unit);
    let cached_output_path = build_runner.files().message_cache_path(unit);
    let mut message_provenance = if (unit.mode == CompileMode::Build
        && unit.pkg.package_id().source_id().is_remote_registry())
        || (build_runner.bcx.gctx.cli_unstable().ohm_reuse_built_deps()
            && build_runner.bcx.ws.is_member(&unit.pkg)
            && !unit.target.for_host()
            && ((unit.mode == CompileMode::Build
                && (unit.target.is_lib() || unit.target.is_executable()))
                || (unit.mode == CompileMode::Test
                    && (unit.target.is_lib()
                        || unit.target.is_executable()
                        || unit.target.is_test()
                        || unit.target.is_bench())
                    && unit.target.harness())))
    {
        build_runner
            .registry_message_provenance()?
            .map(|provenance| {
                (
                    build_runner.registry_message_provenance_path(unit),
                    provenance,
                )
            })
    } else {
        None
    };
    let registry_reuse_readiness_path = (message_provenance.is_some()
        && build_runner.bcx.gctx.cli_unstable().ohm_reuse_built_deps()
        && !matches!(
            build_runner.bcx.build_config.intent,
            UserIntent::Check { .. }
        ))
    .then(|| build_dir.join(OHM_BUILT_REGISTRY_READY_MARKER));
    let mut cached_output_options = OutputOptions::for_fresh(build_runner, unit);
    let script_metadatas = build_runner.find_build_script_metadatas(unit);
    let is_local = unit.is_local();
    let checksum_freshness =
        unit_fingerprint_method(build_runner, unit)? == FingerprintMethod::Content;
    let input_bytes = build_runner.input_bytes.clone();
    let registry_inputs = unit.pkg.package_id().source_id().is_registry() && checksum_freshness;
    let worktree_seed_namespace = unit_worktree_seed_namespace(build_runner, unit);
    let artifact = unit.artifact;
    let sbom_files = build_runner.sbom_output_files(unit)?;
    let sbom = if !sbom_files.is_empty() {
        Some(build_sbom(build_runner, unit)?)
    } else {
        None
    };

    let unremap_files = build_runner.unremap_output_files(unit)?;
    let unremap_content = if unremap_files.is_empty() {
        None
    } else {
        let mut buf = Vec::new();
        trim_paths::write_unremap_file(&mut buf, build_runner, unit)?;
        Some(buf)
    };

    let hide_diagnostics_for_scrape_unit = build_runner.bcx.unit_can_fail_for_docscraping(unit)
        && !matches!(
            build_runner.bcx.gctx.shell().verbosity(),
            Verbosity::Verbose
        );
    let failed_scrape_diagnostic = hide_diagnostics_for_scrape_unit.then(|| {
        // If this unit is needed for doc-scraping, then we generate a diagnostic that
        // describes the set of reverse-dependencies that cause the unit to be needed.
        let target_desc = unit.target.description_named();
        let mut for_scrape_units = build_runner
            .bcx
            .scrape_units_have_dep_on(unit)
            .into_iter()
            .map(|unit| unit.target.description_named())
            .collect::<Vec<_>>();
        for_scrape_units.sort();
        let for_scrape_units = for_scrape_units.join(", ");
        make_failed_scrape_diagnostic(build_runner, unit, format_args!("failed to check {target_desc} in package `{name}` as a prerequisite for scraping examples from: {for_scrape_units}"))
    });
    if hide_diagnostics_for_scrape_unit {
        output_options.show_diagnostics = false;
    }
    let env_config = Arc::clone(build_runner.bcx.gctx.env_config()?);

    let fingerprint = build_runner.fingerprints.get(unit).cloned();
    let unit_name = format!("{} v{}", unit.pkg.name(), unit.pkg.version());
    let consumes_native_inputs = matches!(unit.mode, CompileMode::Build | CompileMode::Test)
        && unit.requires_upstream_objects();
    let recheck_rebuilt_dependencies = !force
        && check_relink_inputs
        && relink_cache.is_some()
        && fingerprint
            .as_ref()
            .is_some_and(|fp| fp.native_recheck_can_reuse_codegen(build_runner, unit));
    let external_crate_inputs = has_external_crate_inputs(build_runner, unit);
    // Terminal library checks record dep-info but have no advertised outputs.
    let check_dep_info = build_runner
        .files()
        .metadata(unit)
        .check_only
        .then(|| fingerprint::dep_info_loc(build_runner, unit));
    let can_skip_compilation = fingerprint::unit_can_use_early_cutoff(build_runner, unit)
        && fingerprint
            .as_ref()
            .is_some_and(|fingerprint| fingerprint.is_early_cutoff_candidate());

    let script_consumer = if consumes_native_inputs {
        fingerprint::ScriptConsumer::Native
    } else if can_skip_compilation
        && matches!(mode, CompileMode::Check { test: false })
        && unit.target.is_bin()
        && build_runner.is_terminal_check_unit(unit)
    {
        fingerprint::ScriptConsumer::TerminalCheck
    } else {
        fingerprint::ScriptConsumer::Other
    };

    let clippy_driver_checksum = build_runner
        .clippy_driver_checksum
        .as_ref()
        .filter(|_| build_runner.bcx.ws.is_member(&unit.pkg))
        .cloned();

    return Ok(Work::new(move |state| {
        // Build-script outputs are only authoritative after their jobs finish.
        // An unused Rust extern can still be consumed through native linking.
        let record_dev_unused = record_dev_unused
            && build_scripts.as_ref().is_none_or(|scripts| {
                let script_outputs = build_script_outputs.lock().unwrap();
                scripts.to_link.iter().all(|(package, metadata)| {
                    script_outputs.get(*metadata).is_some_and(|output| {
                        let has_linker_args = output.linker_args.iter().any(|(link_target, _)| {
                            // Match add_native_deps: a dependency's ordinary
                            // link arguments do not reach this test compiler.
                            link_target.applies_to(&target, mode)
                                && (*package == current_id || *link_target == LinkArgTarget::Cdylib)
                        });
                        if has_linker_args {
                            return false;
                        }
                        if output.library_paths.is_empty() && output.library_links.is_empty() {
                            return true;
                        }
                        // Dependency -l flags belong to their retained Rust
                        // libraries; only their -L paths reach this compiler.
                        *package != current_id
                            && dev_native_output_dirs.get(metadata).is_some_and(|out_dir| {
                                ohm_deferred_dev_deps::native_search_paths_supported(
                                    output, out_dir,
                                )
                            })
                    })
                })
            });
        if !deferred_dev_names.is_empty() && !record_dev_unused {
            tracing::info!(target: "cargo::compiler::ohm_deferred_dev_deps", "native linker inputs require complete graph");
            deferred_dev_retry.store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(ohm_deferred_dev_deps::Retry.into());
        }
        let unused_integration_dependency = unused_integration_dependency.filter(|_| {
            let Some(build_scripts) = build_scripts.as_ref() else {
                return true;
            };
            let script_outputs = build_script_outputs.lock().unwrap();
            build_scripts.to_link.iter().all(|(package_id, metadata)| {
                if *package_id != current_id {
                    // add_native_deps forwards every dependency's search paths to
                    // the linker, even when the test does not use its Rust library.
                    return mode != CompileMode::Test
                        || script_outputs
                            .get(*metadata)
                            .is_some_and(|output| output.library_paths.is_empty());
                }
                script_outputs.get(*metadata).is_some_and(|output| {
                    output.library_paths.is_empty()
                        && output.library_links.is_empty()
                        && !output
                            .linker_args
                            .iter()
                            .any(|(link_target, _)| link_target.applies_to(&target, mode))
                })
            })
        });
        let early_test = if let Some((completion, ..)) = &early_test
            && (unused_integration_dependency.is_none() || completion.is_finished())
        {
            // A test that starts after its library finished can compile against it normally.
            completion.wait()?;
            None
        } else {
            early_test
        };
        // This package's build scripts can expose separate Rust libraries to its
        // dependents. Rebuilding the publisher must advance its metadata even
        // when the published search paths and its own public hash are unchanged.
        let extra_crate_inputs = external_crate_inputs
            || script_metadatas.as_ref().is_some_and(|scripts| {
                let outputs = build_script_outputs.lock().unwrap();
                scripts.iter().any(|metadata| {
                    outputs.get(*metadata).is_none_or(|output| {
                        output
                            .library_paths
                            .iter()
                            .any(|path| path.as_ref().to_str().is_none_or(can_supply_rust_crates))
                    })
                })
            });
        if extra_crate_inputs {
            state.invalid_public_api_hash();
        }
        let can_reuse_inputs = !extra_crate_inputs
            && !fingerprint
                .as_ref()
                .is_some_and(|fp| fp.observes_foreign_span());
        // An unchanged public API does not cover files read directly by the compiler,
        // e.g. a dependency's metadata consumed by include_bytes! through a symlink.
        let compiler_inputs_are_fresh = std::cell::LazyCell::new(|| {
            fingerprint.as_ref().is_some_and(|fp| {
                fp.dep_info_files_are_fresh(
                    &pkg_root,
                    &build_dir,
                    registry_inputs,
                    input_bytes.as_deref(),
                    clippy_driver_checksum.as_deref(),
                )
            })
        });
        let essential_outputs = || outputs.iter().filter(|o| o.flavor != FileFlavor::DebugInfo);
        let all_outputs_exist = || {
            if essential_outputs().next().is_none() {
                check_dep_info.as_ref().is_some_and(|path| path.is_file())
            } else {
                essential_outputs().all(|o| o.path.exists())
            }
        };
        let advance_outputs = |fp: &fingerprint::Fingerprint| {
            // Touch output files to update their mtimes so future builds
            // don't see them as stale compared to rebuilt dependencies.
            let now = filetime::FileTime::now();
            for output in essential_outputs() {
                if fingerprint::can_preserve_skipped_output(fp, &output.path) {
                    continue;
                }
                if let Err(e) = filetime::set_file_mtime(&output.path, now) {
                    tracing::debug!(
                        "early cutoff: failed to touch output {:?}: {}",
                        output.path,
                        e
                    );
                }
            }
        };
        if let Some(ref fp) = fingerprint
            && can_reuse_inputs
        {
            tracing::info!(
                "early cutoff check for {}: fs_status={:?}, outputs={:?}",
                unit_name,
                fp.fs_status(),
                outputs
                    .iter()
                    .map(|o| (&o.path, o.path.exists()))
                    .collect::<Vec<_>>()
            );

            if early_test.is_none()
                && deferred_dev_names.is_empty()
                && can_skip_compilation
                && fingerprint::can_skip_due_to_early_cutoff(fp)
                && *compiler_inputs_are_fresh
            {
                if all_outputs_exist() {
                    replay_output_cache_inner(
                        state,
                        package_id,
                        &manifest,
                        &target,
                        &cached_output_path,
                        &mut cached_output_options,
                    )?;

                    advance_outputs(fp);
                    tracing::info!(
                        "early cutoff: skipping compilation of {} (all deps unchanged)",
                        unit_name
                    );
                    fp.set_build_state(BuildState::SkippedEarlyCutoff);
                    state.skipped_early_cutoff();
                    return Ok(());
                } else {
                    tracing::info!(
                        "early cutoff: cannot skip {} (outputs don't exist yet)",
                        unit_name
                    );
                }
            }
        }

        let can_relink_dependencies = fingerprint.as_ref().is_some_and(|fingerprint| {
            if (reuse_codegen || recheck_rebuilt_dependencies)
                && fingerprint::can_relink_due_to_early_cutoff(
                    fingerprint,
                    &relinkable_dependencies,
                )
            {
                return true;
            }
            // Rustc can prove this particular dependency unused even when its
            // public API changes. Native resolution still runs independently.
            binary_dependency
                .or(unused_integration_dependency.filter(|_| reuse_codegen))
                .is_some_and(|(dependency, extern_name)| {
                    fingerprint::can_relink_unused_dependency(fingerprint, dependency)
                        && relink_cache
                            .as_ref()
                            .is_some_and(|cache| cache.proves_unused_extern(extern_name))
                })
        });
        let validation_started = Instant::now();
        let extern_paths_hash = relink_cache
            .as_ref()
            .and_then(|_| relink_extern_paths_hash(&rustc));
        let use_cached_relink = early_test.is_none()
            && deferred_dev_names.is_empty()
            && can_relink_dependencies
            && can_reuse_inputs
            && relink_cache
                .as_ref()
                .is_some_and(|cache| cache.is_valid(extern_paths_hash))
            && *compiler_inputs_are_fresh;
        if can_relink_dependencies {
            tracing::info!(
                "relink-only: cache validation for {unit_name} took {:?}",
                validation_started.elapsed()
            );
        }
        let mut previous_debug_objects = None;
        if use_cached_relink {
            tracing::info!("relink-only: reusing cached codegen for {unit_name}");
        } else if let Some(cache) = &relink_cache {
            previous_debug_objects = cache.begin_rebuild(&rustc)?;
        }

        // Artifacts are in a different location than typical units,
        // hence we must assure the crate- and target-dependent
        // directory is present.
        if artifact.is_true() {
            paths::create_dir_all(&root)?;
        }

        // Only at runtime have we discovered what the extra -L and -l
        // arguments are for native libraries, so we process those here. We
        // also need to be sure to add any -L paths for our plugins to the
        // dynamic library load path as a plugin's dynamic library may be
        // located somewhere in there.
        // Finally, if custom environment variables have been produced by
        // previous build scripts, we include them in the rustc invocation.
        #[cfg(all(feature = "ohm-defaults", target_os = "macos", target_arch = "aarch64"))]
        let before_script_args = rustc.get_args().count();
        let mut build_script_overrides_loader = false;
        #[cfg(all(
            feature = "ohm-defaults",
            any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")
            )
        ))]
        let mut declared_inputs = None;
        if let Some(build_scripts) = build_scripts {
            let script_outputs = build_script_outputs.lock().unwrap();
            #[cfg(all(
                feature = "ohm-defaults",
                any(
                    all(target_os = "macos", target_arch = "aarch64"),
                    all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")
                )
            ))]
            if let Some((linker, roots)) = &declared_link {
                declared_inputs = native_link_driver::declarations(
                    linker,
                    roots.iter().map(|(key, root)| {
                        script_outputs
                            .get(*key)
                            .map(|output| (root.as_path(), output))
                    }),
                );
            }
            add_native_deps(
                &mut rustc,
                &script_outputs,
                &build_scripts,
                pass_l_flag,
                &target,
                current_id,
                mode,
            )?;
            if let Some(ref root_output) = root_output {
                add_plugin_deps(
                    &mut rustc,
                    &script_outputs,
                    &build_scripts,
                    root_output,
                    shared_registry_root.as_deref(),
                )?;
            }
            if message_provenance.is_some() {
                build_script_overrides_loader = script_metadatas
                    .as_ref()
                    .into_iter()
                    .flatten()
                    .filter_map(|metadata| script_outputs.get(*metadata))
                    .any(|output| {
                        output.env.iter().any(|(name, _)| {
                            build_runner::is_sensitive_compiler_environment(name, cfg!(windows))
                        })
                    });
            }
            add_custom_flags(&mut rustc, &script_outputs, script_metadatas)?;
        }

        if let (Some(fingerprint), Some(namespace)) =
            (fingerprint.as_ref(), worktree_seed_namespace.as_deref())
            && early_test.is_none()
            && deferred_dev_names.is_empty()
            && can_reuse_inputs
            && fingerprint::can_reuse_after_scripts(
                fingerprint,
                &pkg_root,
                &build_dir,
                namespace,
                &rustc_dep_info_loc,
                &rustc,
                script_consumer,
            )
            && all_outputs_exist()
        {
            replay_output_cache_inner(
                state,
                package_id,
                &manifest,
                &target,
                &cached_output_path,
                &mut cached_output_options,
            )?;
            tracing::info!(
                "worktree seed: reusing {unit_name} after unchanged build script results"
            );
            if script_consumer == fingerprint::ScriptConsumer::TerminalCheck {
                advance_outputs(fingerprint);
                fingerprint.set_build_state(BuildState::SkippedEarlyCutoff);
            } else {
                fingerprint.mark_worktree_reused();
            }
            state.skipped_early_cutoff();
            return Ok(());
        }

        // Script reuse above needs the previous messages and unused-extern
        // receipt. Only discard them once we know rustc has to run.
        if !use_cached_relink {
            output_options.prepare_for_compiler();
        }

        if let Some((_, provenance)) = &mut message_provenance {
            provenance.capture_compiler_environment(&rustc, build_script_overrides_loader);
        }

        #[cfg(all(feature = "ohm-defaults", target_os = "macos", target_arch = "aarch64"))]
        if use_native_driver
            && check_relink_inputs
            && let (Some(cache), Some(fp)) = (relink_cache.as_ref(), fingerprint.as_ref())
            && fp.needs_native_link_driver()
            && rustc.get_args().skip(before_script_args).all(|arg| {
                arg.to_str().is_some_and(|arg| {
                    !arg.starts_with("link-arg")
                        && !arg.starts_with("link_arg")
                        && !arg.starts_with("-Clink-arg")
                        && !arg.starts_with('@')
                })
            })
        {
            native_link_driver::install(&mut rustc, cache);
        }
        #[cfg(all(
            feature = "ohm-defaults",
            any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")
            )
        ))]
        if let (Some(inputs), Some(cache), Some(fp)) =
            (declared_inputs, &relink_cache, &fingerprint)
            && check_relink_inputs
            && fp.needs_native_link_driver()
        {
            native_link_driver::install_declared(&mut rustc, cache, &inputs);
        } else if let (Some((_, name)), Some(cache)) = (binary_dependency, &relink_cache) {
            native_link_driver::install_declared(
                &mut rustc,
                cache,
                &("cc".into(), format!("unused:{name}")),
            );
        }
        let link_only = if let Some(cache) = &relink_cache {
            let mut link_only = rustc.clone();
            if !link_only.replace_arg(&source_arg, &cache.rlink) {
                return Err(internal(format!(
                    "could not replace rustc input `{}` with cached rlink `{}`",
                    source_arg.display(),
                    cache.rlink.display()
                )));
            }
            link_only.arg("-Z").arg("link-only");
            Some(link_only)
        } else {
            None
        };

        for output in outputs.iter() {
            // If there is both an rmeta and rlib, rustc will prefer to use the
            // rlib, even if it is older. Therefore, we must delete the rlib to
            // force using the new rmeta.
            if output.path.extension() == Some(OsStr::new("rmeta")) {
                let dst = root.join(&output.path).with_extension("rlib");
                if dst.exists() {
                    paths::remove_file(&dst)?;
                }
            }

            // Some linkers do not remove the executable, but truncate and modify it.
            // That results in the old hard-link being modified even after renamed.
            // We delete the old artifact here to prevent this behavior from confusing users.
            // See rust-lang/cargo#8348.
            if output.hardlink.is_some() && output.path.exists() {
                _ = paths::remove_file(&output.path).map_err(|e| {
                    tracing::debug!(
                        "failed to delete previous output file `{:?}`: {e:?}",
                        output.path
                    );
                });
            }
        }

        if use_cached_relink {
            replay_output_cache_inner(
                state,
                package_id,
                &manifest,
                &target,
                &cached_output_path,
                &mut cached_output_options,
            )?;
            let cache = relink_cache.as_ref().expect("relink cache was validated");
            let link_only = link_only.as_ref().expect("relink command was prepared");
            state.running(link_only);
            let link_started = Instant::now();
            exec.exec(
                link_only,
                package_id,
                &target,
                mode,
                &mut |line| on_stdout_line(state, line, package_id, &target),
                &mut |line| {
                    on_stderr_line(
                        state,
                        line,
                        package_id,
                        &manifest,
                        &target,
                        &mut cached_output_options,
                    )
                },
            )
            .map_err(verbose_if_simple_exit_code)
            .with_context(|| format!("could not relink `{unit_name}` from cached codegen"))?;
            tracing::info!(
                "relink-only: rustc link for {unit_name} took {:?}",
                link_started.elapsed()
            );
            let update_started = Instant::now();
            cache.refresh_executable()?;
            tracing::info!(
                "relink-only: cache update for {unit_name} took {:?}",
                update_started.elapsed()
            );
            return Ok(());
        }

        if let Some((path, _)) = &message_provenance {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }

        if mode.is_check()
            && let Some(hint) = &check_hint
        {
            hint.clear();
        }
        // Attach only when the job will execute, after the graph's freshness checks.
        if let Some(driver) = &clippy_driver_checksum {
            driver.dispatch_to(&mut rustc, &dep_info_loc);
        }
        state.running(&rustc);
        let timestamp = paths::set_invocation_time(&fingerprint_dir)?;
        let wrote_sbom = sbom.is_some();
        if let Some(sbom) = sbom {
            for file in sbom_files {
                tracing::debug!("writing sbom to {}", file.display());
                let outfile = BufWriter::new(paths::create(&file)?);
                serde_json::to_writer(outfile, &sbom)?;
            }
            if worktree_seed_namespace.is_some() {
                paths::write_atomic_no_follow(&fingerprint_dir.join(OHM_WORKTREE_LOCAL_SBOM), b"")?;
            }
        }

        if let Some(content) = &unremap_content {
            for file in &unremap_files {
                tracing::debug!("writing unremap file to {}", file.display());
                paths::write_atomic(file, content)?;
            }
        }

        let independent_inputs = || {
            ohm_early_tests::has_independent_inputs(
                &rustc_dep_info_loc,
                &cwd,
                &build_dir,
                record_dev_unused.then_some(pkg_root.as_path()),
            )
        };
        let mut accepted_early_test = false;
        if !deferred_dev_names.is_empty() || early_test.is_some() {
            let output = std::cell::RefCell::new(ohm_early_tests::Output::default());
            let result = exec.exec(
                &rustc,
                package_id,
                &target,
                mode,
                &mut |line| {
                    output.borrow_mut().push(line, false);
                    Ok(())
                },
                &mut |line| {
                    if early_test.is_some()
                        && let Ok(timing) = serde_json::from_str::<SectionTiming>(line)
                    {
                        state.on_section_timing_emitted(timing);
                    } else {
                        output.borrow_mut().push(line, true);
                    }
                    Ok(())
                },
            );
            let output = output.into_inner();
            if let Some((completion, extern_name, dep_info)) = &early_test {
                // Wait for the producer before publishing provisional output.
                let producer_result = completion.wait();
                accepted_early_test = producer_result.is_ok()
                    && result.is_ok()
                    && output.proves_unused(*extern_name)
                    && dep_info
                        .as_deref()
                        .is_none_or(ohm_early_tests::has_only_library_outputs)
                    && independent_inputs();
                if accepted_early_test {
                    // Linking may have finished before the producer. Record the
                    // acceptance time so the next build sees a fresh executable.
                    let accepted_at = filetime::FileTime::now();
                    for artifact in outputs
                        .iter()
                        .filter(|output| output.flavor == FileFlavor::Normal)
                    {
                        filetime::set_file_mtime(&artifact.path, accepted_at)?;
                    }
                    tracing::info!(target: "cargo::compiler::ohm_early_tests", "accepted early {}", target.name());
                } else {
                    if let Some(cache) = &relink_cache {
                        cache.clear_codegen_temps()?;
                    }
                    for output in outputs.iter() {
                        // Cargo wrote the SBOM before the first attempt. The retry
                        // invokes only rustc, which may also read it via CARGO_SBOM_PATH.
                        if output.flavor == FileFlavor::Sbom && producer_result.is_ok() {
                            continue;
                        }
                        if output.path.exists() {
                            paths::remove_file(&output.path)?;
                        }
                    }
                    producer_result?;
                    tracing::info!(target: "cargo::compiler::ohm_early_tests", "retrying {} after dependency completion", target.name());
                }
            } else {
                if result.is_err()
                    || !deferred_dev_names
                        .iter()
                        .all(|name| output.proves_unused(*name))
                    || !independent_inputs()
                {
                    if let Some(cache) = &relink_cache {
                        cache.clear_codegen_temps()?;
                        if cache.rlink.exists() {
                            paths::remove_file(&cache.rlink)?;
                        }
                    }
                    for output in outputs.iter() {
                        if output.path.is_dir() {
                            // macOS debug bundles are directories.
                            paths::remove_dir_all(&output.path)?;
                        } else if output.path.exists() {
                            paths::remove_file(&output.path)?;
                        }
                    }
                    // Only ordinary diagnostics can be repaired by building
                    // deferred dependencies. Preserve crashes and interruptions.
                    if let Err(error) = result
                        && error
                            .downcast_ref::<ProcessError>()
                            .and_then(|error| error.code)
                            != Some(1)
                    {
                        for line in output.stderr {
                            on_stderr_line(
                                state,
                                &line,
                                package_id,
                                &manifest,
                                &target,
                                &mut output_options,
                            )?;
                        }
                        return Err(error);
                    }
                    deferred_dev_retry.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Err(ohm_deferred_dev_deps::Retry.into());
                }
                tracing::info!(target: "cargo::compiler::ohm_deferred_dev_deps", "accepted current unused-dependency proof");
                accepted_early_test = true;
            }
            if accepted_early_test {
                for line in output.stdout {
                    on_stdout_line(state, &line, package_id, &target)?;
                }
                for line in output.stderr {
                    on_stderr_line(
                        state,
                        &line,
                        package_id,
                        &manifest,
                        &target,
                        &mut output_options,
                    )?;
                }
            }
        }

        let result = if accepted_early_test {
            Ok(())
        } else {
            exec.exec(
                &rustc,
                package_id,
                &target,
                mode,
                &mut |line| on_stdout_line(state, line, package_id, &target),
                &mut |line| {
                    on_stderr_line(
                        state,
                        line,
                        package_id,
                        &manifest,
                        &target,
                        &mut output_options,
                    )
                },
            )
        }
        .map_err(|e| {
            if output_options.errors_seen == 0 {
                // If we didn't expect an error, do not require --verbose to fail.
                // This is intended to debug
                // https://github.com/rust-lang/crater/issues/733, where we are seeing
                // Cargo exit unsuccessfully while seeming to not show any errors.
                e
            } else {
                verbose_if_simple_exit_code(e)
            }
        })
        .with_context(|| {
            // adapted from rustc_errors/src/lib.rs
            let warnings = match output_options.warnings_seen {
                0 => String::new(),
                1 => "; 1 warning emitted".to_string(),
                count => format!("; {} warnings emitted", count),
            };
            let errors = match output_options.errors_seen {
                0 => String::new(),
                1 => " due to 1 previous error".to_string(),
                count => format!(" due to {} previous errors", count),
            };
            let name = descriptive_pkg_name(&name, &target, &mode);
            format!("could not compile {name}{errors}{warnings}")
        });

        if let Err(e) = result {
            if let Some(diagnostic) = failed_scrape_diagnostic {
                state.warning(diagnostic);
            }

            return Err(e);
        }

        if let Some(mut previous) = previous_debug_objects {
            previous.replaced = true;
        }

        // Exec should never return with success *and* generate an error.
        debug_assert_eq!(output_options.errors_seen, 0);

        if let Some(hint) = &check_hint {
            if mode.is_check() {
                hint.record(state.recorded_unused_externs().as_ref());
            } else {
                hint.clear();
            }
        }

        if let Some(cache) = &relink_cache {
            let unused_externs = (unused_integration_dependency.is_some()
                || binary_dependency.is_some()
                || record_dev_unused)
                .then(|| state.recorded_unused_externs())
                .flatten()
                // Avoid speculating again when the last test embedded a build artifact.
                .filter(|names| names.is_empty() || accepted_early_test || independent_inputs());
            cache.initialize(extern_paths_hash, unused_externs.as_ref())?;
        }

        let mut independent_of_build_paths = false;
        if rustc_dep_info_loc.exists() {
            let summary = fingerprint::dep_info::translate_dep_info_with_observer(
                &rustc_dep_info_loc,
                &dep_info_loc,
                &cwd,
                &pkg_root,
                &build_dir,
                &rustc,
                // Do not track source files in the fingerprint for registry dependencies.
                is_local,
                registry_inputs,
                &env_config,
                worktree_seed_namespace.as_deref(),
                checksum_freshness,
                registry_observer.as_ref(),
            )
            .with_context(|| {
                internal(format!(
                    "could not parse/generate dep info at: {}",
                    rustc_dep_info_loc.display()
                ))
            })?;
            if let Some(fp) = &fingerprint {
                fp.record_native_link_inputs(summary.recheck_dependent_links);
            }
            independent_of_build_paths = summary.independent_of_build_paths;
            // This mtime shift allows Cargo to detect if a source file was
            // modified in the middle of the build.
            paths::set_file_time_no_err(dep_info_loc, timestamp);
        }

        if let Some((path, provenance)) = &message_provenance {
            let mut provenance = provenance.clone();
            provenance.independent_of_build_paths =
                (is_local || wrote_sbom).then_some(independent_of_build_paths);
            provenance.capture_messages(&cached_output_path)?;
            paths::write_atomic_no_follow(path, serde_json::to_vec(&provenance)?)?;

            if let Some(readiness_path) = &registry_reuse_readiness_path
                && let Err(error) = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(readiness_path)
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                debug!(
                    path = %readiness_path.display(),
                    %error,
                    "could not record registry build readiness"
                );
            }
        }

        // This mtime shift for .rmeta is a workaround as rustc incremental build
        // since rust-lang/rust#114669 (1.90.0) skips unnecessary rmeta generation.
        //
        // The situation is like this:
        //
        // 1. When build script execution's external dependendies
        //    (rerun-if-changed, rerun-if-env-changed) got updated,
        //    the execution unit reran and got a newer mtime.
        // 2. rustc type-checked the associated crate, though with incremental
        //    compilation, no rmeta regeneration. Its `.rmeta` stays old.
        // 3. Run `cargo check` again. Cargo found build script execution had
        //    a new mtime than existing crate rmeta, so re-checking the crate.
        //    However the check is a no-op (input has no change), so stuck.
        if mode.is_check() {
            for output in outputs.iter() {
                paths::set_file_time_no_err(&output.path, timestamp);
            }
        }

        Ok(())
    }));

    // Add all relevant `-L` and `-l` flags from dependencies (now calculated and
    // present in `state`) to the command provided.
    fn add_native_deps(
        rustc: &mut ProcessBuilder,
        build_script_outputs: &BuildScriptOutputs,
        build_scripts: &BuildScripts,
        pass_l_flag: bool,
        target: &Target,
        current_id: PackageId,
        mode: CompileMode,
    ) -> CargoResult<()> {
        let mut library_paths = vec![];

        for key in build_scripts.to_link.iter() {
            let output = build_script_outputs.get(key.1).ok_or_else(|| {
                internal(format!(
                    "couldn't find build script output for {}/{}",
                    key.0, key.1
                ))
            })?;
            library_paths.extend(output.library_paths.iter());
        }

        // NOTE: This very intentionally does not use the derived ord from LibraryPath because we need to
        // retain relative ordering within the same type (i.e. not lexicographic). The use of a stable sort
        // is also important here because it ensures that paths of the same type retain the same relative
        // ordering (for an unstable sort to work here, the list would need to retain the idx of each element
        // and then sort by that idx when the type is equivalent.
        library_paths.sort_by_key(|p| match p {
            LibraryPath::CargoArtifact(_) => 0,
            LibraryPath::External(_) => 1,
        });

        for path in library_paths.iter() {
            rustc.arg("-L").arg(path.as_ref());
        }

        for key in build_scripts.to_link.iter() {
            let output = build_script_outputs.get(key.1).ok_or_else(|| {
                internal(format!(
                    "couldn't find build script output for {}/{}",
                    key.0, key.1
                ))
            })?;

            if key.0 == current_id {
                if pass_l_flag {
                    for name in output.library_links.iter() {
                        rustc.arg("-l").arg(name);
                    }
                }
            }

            for (lt, arg) in &output.linker_args {
                // There was an unintentional change where cdylibs were
                // allowed to be passed via transitive dependencies. This
                // clause should have been kept in the `if` block above. For
                // now, continue allowing it for cdylib only.
                // See https://github.com/rust-lang/cargo/issues/9562
                if lt.applies_to(target, mode)
                    && (key.0 == current_id || *lt == LinkArgTarget::Cdylib)
                {
                    rustc.arg("-C").arg(format!("link-arg={}", arg));
                }
            }
        }
        Ok(())
    }
}

fn verbose_if_simple_exit_code(err: Error) -> Error {
    // If a signal on unix (`code == None`) or an abnormal termination
    // on Windows (codes like `0xC0000409`), don't hide the error details.
    match err
        .downcast_ref::<ProcessError>()
        .as_ref()
        .and_then(|perr| perr.code)
    {
        Some(n) if cargo_util::is_simple_exit_code(n) => VerboseError::new(err).into(),
        _ => err,
    }
}

fn prebuild_lock_exclusive(lock: LockKey) -> Work {
    Work::new(move |state| {
        state.lock_exclusive(&lock)?;
        Ok(())
    })
}

/// Replays a validated native root as a check without publishing a check fingerprint.
/// Libraries retain their real native metadata. Executables and test harnesses
/// have empty metadata because no crate can import them. Future checks must
/// still validate the native proof or compile normally.
fn reused_test_check_work(
    build_runner: &mut BuildRunner<'_, '_>,
    check: &Unit,
    native: &Unit,
) -> CargoResult<Work> {
    let outputs = build_runner.outputs(check)?;
    let metadata = if native.mode == CompileMode::Build && native.target.is_lib() {
        Some(
            build_runner
                .outputs(native)?
                .iter()
                .find(|output| output.flavor == FileFlavor::Rmeta)
                .expect("validated native library metadata")
                .path
                .clone(),
        )
    } else {
        None
    };
    let fingerprint_path = build_runner.files().fingerprint_file_path(check, "");
    let messages = replay_output_cache(
        check.pkg.package_id(),
        ManifestErrorContext::new(build_runner, check),
        &check.target,
        build_runner.files().message_cache_path(native),
        OutputOptions::for_fresh(build_runner, check),
    );
    Ok(Work::new(move |_| {
        // Restoring a metadata file must not revive an older check
        // fingerprint whose output was missing. The native record remains
        // the sole proof for this result.
        paths::write(&fingerprint_path, b"")?;
        for output in outputs.iter() {
            let dir = output.path.parent().unwrap();
            paths::create_dir_all(dir)?;
            if let Some(metadata) = &metadata {
                // rustc may have hard-linked the previous check output into its incremental
                // cache. Avoid staging a new file on every check once the output is private.
                let replace = match output.path.symlink_metadata() {
                    #[cfg(unix)]
                    Ok(m) if m.is_file() => std::os::unix::fs::MetadataExt::nlink(&m) != 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    _ => true,
                };
                if replace {
                    let staging = tempfile::tempdir_in(dir)?;
                    let staged = staging.path().join("metadata");
                    paths::copy(metadata, &staged)?;
                    std::fs::rename(staged, &output.path)?;
                } else {
                    paths::copy(metadata, &output.path)?;
                }
            } else {
                paths::write(&output.path, b"")?;
            }
        }
        Ok(())
    })
    .then(messages))
}

fn downgrade_lock_to_shared(lock: LockKey) -> Work {
    Work::new(move |state| {
        state.downgrade_to_shared(&lock)?;
        Ok(())
    })
}

/// Publishes a directory link inside a unique workspace build directory on a cold or fresh build.
fn workspace_output_link(source: &Path, views: &Path, name: &str) -> CargoResult<PathBuf> {
    // A view lives at `build/<views>/<hash>/<name>`. Link within `build` using
    // relative paths so the view follows its outputs when the tree moves.
    let target = if cfg!(unix)
        && let Ok(relative) = source.strip_prefix(views.parent().unwrap())
    {
        Path::new("../..").join(relative)
    } else {
        source.to_owned()
    };
    let entry = views.join(crate::util::short_hash(&target));
    let link = entry.join(name);
    if !same_file::is_same_file(source, &link).unwrap_or(false) {
        paths::create_dir_all(views)?;
        let staging = tempfile::tempdir_in(views)?;
        let staged_link = staging.path().join(name);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &staged_link)?;
        #[cfg(windows)]
        junction::create(source, &staged_link)
            .or_else(|_| std::os::windows::fs::symlink_dir(source, &staged_link))?;
        if let Err(err) = std::fs::rename(staging.path(), &entry)
            && !same_file::is_same_file(source, &link).unwrap_or(false)
        {
            return Err(err).with_context(|| {
                format!("failed to expose build outputs at `{}`", entry.display())
            });
        }
    }
    Ok(link)
}

/// Refresh any SBOMs imported from another worktree before publishing the outputs.
fn link_targets(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    fresh: bool,
) -> CargoResult<Work> {
    let publish = link_and_report_outputs(build_runner, unit, fresh)?;
    if !build_runner.bcx.build_config.sbom
        || unit_worktree_seed_namespace(build_runner, unit).is_none()
    {
        return Ok(publish);
    }
    // Native outputs can be shared, but path package IDs are checkout-specific.
    // A worktree seed copies the precursors without their local marker.
    let marker = build_runner
        .files()
        .fingerprint_dir(unit)
        .join(OHM_WORKTREE_LOCAL_SBOM);
    if marker.try_exists()? {
        return Ok(publish);
    }
    let files = build_runner.sbom_output_files(unit)?;
    if !files.iter().any(|file| file.is_file()) {
        return Ok(publish);
    }
    let sbom = build_sbom(build_runner, unit)?;
    let refresh = Work::new(move |_| {
        // A dirty job may already have generated the precursors while running rustc.
        if !marker.try_exists()? {
            let bytes = serde_json::to_vec(&sbom)?;
            for file in files {
                // Changing package IDs must not make the dependency look newer.
                let mtime = filetime::FileTime::from_last_modification_time(&file.metadata()?);
                paths::write_atomic_no_follow(&file, &bytes)?;
                filetime::set_file_mtime(&file, mtime)?;
            }
            paths::write_atomic_no_follow(&marker, b"")?;
        }
        Ok(())
    });
    Ok(refresh.then(publish))
}

/// Link the compiled target (often of form `foo-{metadata_hash}`) to the
/// final target. This must happen during both "Fresh" and "Compile".
fn link_and_report_outputs(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    fresh: bool,
) -> CargoResult<Work> {
    let bcx = build_runner.bcx;
    let outputs = build_runner.outputs(unit)?;
    let json_messages = bcx.build_config.emit_json()
        && !(fresh && build_runner.deferred_dev_deps.already_reported(unit))
        && !(unit.mode.is_check() && build_runner.shares_library_report(unit));
    if !json_messages && outputs.iter().all(|output| output.hardlink.is_none()) {
        return Ok(Work::noop());
    }
    let export_dir = build_runner.files().export_dir();
    let private_export = (cfg!(any(target_os = "linux", target_os = "macos"))
        && export_dir.is_some()
        && bcx.ws.shared_registry_cache_enabled()
        && !build_runner.files().is_shared_registry_unit(unit))
    .then(|| {
        (
            bcx.ws.target_dir(),
            build_runner.files().private_context_dir(unit),
        )
    });
    let package_id = unit.pkg.package_id();
    let manifest_path = PathBuf::from(unit.pkg.manifest_path());
    let profile = unit.profile.clone();
    let unit_mode = unit.mode;
    let metadata_only_artifact = matches!(bcx.build_config.intent, UserIntent::Check { .. })
        && build_runner.is_metadata_only_reused_registry_dependency(unit);
    let additional_check_artifact = matches!(bcx.build_config.intent, UserIntent::Check { .. })
        && build_runner.is_reused_registry_dependency(unit)
        && !metadata_only_artifact;
    let features = unit.features.iter().map(|s| s.to_string()).collect();
    let executable = build_runner.get_executable(unit)?;
    let test_output_views = (json_messages
        && unit_mode.is_any_test()
        && bcx.ws.shared_registry_cache_enabled())
    .then(|| {
        build_runner
            .files()
            .layout(unit.kind)
            .build_dir()
            .build()
            .join(".ohm-test-binaries")
    });
    let mut target = Target::clone(&unit.target);
    if let TargetSourcePath::Metabuild = target.src_path() {
        // Give it something to serialize.
        let path = unit.pkg.manifest().metabuild_path(build_runner.bcx.ws);
        target.set_src_path(TargetSourcePath::Path(path));
    }

    Ok(Work::new(move |state| {
        // If we're a "root crate", e.g., the target of this compilation, then we
        // hard link our outputs out of the `deps` directory into the directory
        // above. This means that `cargo build` will produce binaries in
        // `target/debug` which one probably expects.
        let mut destinations = vec![];
        for output in outputs.iter() {
            let src = &output.path;
            // This may have been a `cargo rustc` command which changes the
            // output, so the source may not actually exist.
            if !src.exists() {
                continue;
            }
            let Some(dst) = output.hardlink.as_ref() else {
                destinations.push(src.clone());
                continue;
            };
            destinations.push(dst.clone());
            paths::link_or_copy(src, dst)?;
            if let Some(ref path) = output.export_path {
                let export_dir = export_dir.as_ref().unwrap();
                paths::create_dir_all(export_dir)?;

                // Cargo exports directory artifacts such as dSYMs as symlinks.
                // An external consumer can use that path long after this build.
                if let Some((root, context)) = &private_export
                    && src.is_dir()
                {
                    crate::workspace::build_cache_gc::worktrees::provenance::keep_export(
                        root.as_path_unlocked(),
                        context,
                        export_dir,
                    )?;
                }
                paths::link_or_copy(src, path)?;
            }
        }

        if json_messages {
            let mut executable = executable;
            if let (Some(views), Some(path)) = (&test_output_views, &mut executable)
                && path.is_file()
            {
                // Cargo JSON consumers recover the profile's dylib directory from
                // `build/<package>/<unit>/out/<test>`. Keep the unit's sibling files together.
                let original = path.parent().unwrap();
                let view = workspace_output_link(original, views, "out")?;
                for filename in &mut destinations {
                    if let Ok(relative) = filename.strip_prefix(original) {
                        *filename = view.join(relative);
                    }
                }
                *path = view.join(path.file_name().unwrap());
            }
            let debuginfo = match profile.debuginfo.into_inner() {
                TomlDebugInfo::None => machine_message::ArtifactDebuginfo::Int(0),
                TomlDebugInfo::Limited => machine_message::ArtifactDebuginfo::Int(1),
                TomlDebugInfo::Full => machine_message::ArtifactDebuginfo::Int(2),
                TomlDebugInfo::LineDirectivesOnly => {
                    machine_message::ArtifactDebuginfo::Named("line-directives-only")
                }
                TomlDebugInfo::LineTablesOnly => {
                    machine_message::ArtifactDebuginfo::Named("line-tables-only")
                }
            };
            let art_profile = machine_message::ArtifactProfile {
                opt_level: profile.opt_level.as_str(),
                debuginfo: Some(debuginfo),
                debug_assertions: profile.debug_assertions,
                overflow_checks: profile.overflow_checks,
                test: unit_mode.is_any_test(),
            };

            let mut artifact = machine_message::Artifact {
                package_id: package_id.to_spec(),
                manifest_path,
                target: &target,
                profile: art_profile,
                features,
                filenames: if metadata_only_artifact {
                    destinations
                        .into_iter()
                        .filter(|path| {
                            path.extension().and_then(|extension| extension.to_str())
                                == Some("rmeta")
                        })
                        .collect()
                } else {
                    destinations
                },
                executable,
                fresh,
            };
            state.stdout(artifact.to_json_string())?;

            // Ordinary check mode emits separate artifacts when the same
            // package is both a genuine build helper and a checked library.
            // Promotion can merge their units, but must not erase either
            // machine-readable event.
            if additional_check_artifact {
                artifact.filenames.retain(|path| {
                    path.extension().and_then(|extension| extension.to_str()) == Some("rmeta")
                });
                state.stdout(artifact.to_json_string())?;
            }
        }
        Ok(())
    }))
}

// For all plugin dependencies, add their -L paths (now calculated and present
// in `build_script_outputs`) to the dynamic library load path for the command
// to execute.
fn add_plugin_deps(
    rustc: &mut ProcessBuilder,
    build_script_outputs: &BuildScriptOutputs,
    build_scripts: &BuildScripts,
    root_output: &Path,
    shared_registry_root: Option<&Path>,
) -> CargoResult<()> {
    let var = paths::dylib_path_envvar();
    let existing_search_path = rustc.get_env(var);
    let mut search_path = existing_search_path
        .as_deref()
        .map(|path| env::split_paths(path).collect::<Vec<_>>())
        .unwrap_or_default();
    for (pkg_id, metadata) in &build_scripts.plugins {
        let output = build_script_outputs
            .get(*metadata)
            .ok_or_else(|| internal(format!("couldn't find libs for plugin dep {}", pkg_id)))?;
        search_path.append(&mut filter_dynamic_search_path(
            output.library_paths.iter().map(AsRef::as_ref),
            root_output,
            shared_registry_root,
        ));
    }
    if existing_search_path.is_some() || !search_path.is_empty() {
        let search_path = paths::join_paths(&search_path, var)?;
        rustc.env(var, &search_path);
    }
    Ok(())
}

fn get_dynamic_search_path(path: &Path) -> &Path {
    split_dynamic_search_path(path).1
}

fn split_dynamic_search_path(path: &Path) -> (Option<&str>, &Path) {
    match path.to_str().and_then(|s| s.split_once("=")) {
        Some((kind @ ("native" | "crate" | "dependency" | "framework" | "all"), path)) => {
            (Some(kind), Path::new(path))
        }
        _ => (None, path),
    }
}

/// Resolves a search directory inside a Cargo-managed registry build script's output.
fn shared_registry_search_path(dir: &Path, canonical_root: &Path) -> Option<PathBuf> {
    let canonical = dir.canonicalize().ok()?;
    let components: Vec<_> = canonical
        .strip_prefix(canonical_root)
        .ok()?
        .components()
        .map(|component| component.as_os_str())
        .collect();
    components
        .windows(6)
        .any(|directory| {
            directory[0] == OsStr::new("build")
                && directory[1] == OsStr::new("registries")
                && directory[5] == OsStr::new("out")
        })
        .then_some(canonical)
}

// Determine paths to add to the dynamic search path from -L entries
//
// Strip off prefixes like "native=" or "framework=" and filter out directories
// **not** inside our output directory since they are likely spurious and can cause
// clashes with system shared libraries (issue #3366).
fn filter_dynamic_search_path<'a, I>(
    paths: I,
    root_output: &Path,
    shared_registry_root: Option<&Path>,
) -> Vec<PathBuf>
where
    I: Iterator<Item = &'a PathBuf>,
{
    let mut search_path = vec![];
    let shared_registry_root = shared_registry_root.and_then(|root| root.canonicalize().ok());
    for dir in paths {
        let dir = get_dynamic_search_path(dir);
        if dir.starts_with(&root_output) {
            search_path.push(dir.to_path_buf());
        } else if let Some(root) = &shared_registry_root
            && let Some(canonical) = shared_registry_search_path(dir, root)
        {
            search_path.push(canonical);
        } else {
            debug!(
                "Not including path {} in runtime library search path because it is \
                 outside target root {}",
                dir.display(),
                root_output.display()
            );
        }
    }
    search_path
}

/// Keeps configured flags before a trailing CLI list when both can contain an option terminator.
fn add_compiler_args(command: &mut ProcessBuilder, extra: &[String], configured: &[String]) {
    if may_end_options(extra) {
        add_extra_args(command, configured);
        command.args_last(extra);
    } else {
        command.args(extra);
        add_extra_args(command, configured);
    }
}

/// Adds the user's compiler or rustdoc arguments while preserving a possible option terminator.
fn add_extra_args(command: &mut ProcessBuilder, args: &[String]) {
    if may_end_options(args) {
        command.args_last(args);
    } else {
        command.args(args);
    }
}

/// An argument file can contain an end-of-options marker, including one consumed as a value.
fn may_end_options(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--" || arg.starts_with('@'))
}

/// Prepares flags and environments we can compute for a `rustc` invocation
/// before the job queue starts compiling any unit.
///
/// This builds a static view of the invocation. Flags depending on the
/// completion of other units will be added later in runtime, such as flags
/// from build scripts.
#[tracing::instrument(skip_all)]
fn prepare_rustc(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<ProcessBuilder> {
    let gctx = build_runner.bcx.gctx;
    let is_primary = build_runner.is_primary_package(unit);
    let is_workspace = build_runner.bcx.ws.is_member(&unit.pkg);

    let mut base = build_runner
        .compilation
        .rustc_process(unit, is_primary, is_workspace)?;
    if unit_uses_ohm_shared_stages(build_runner, unit) {
        base.arg("-Zohm-shared-stages");
    }
    if gctx.cli_unstable().ohm_defaults() {
        base.args(&OHM_DEFAULT_RUSTFLAGS);
        // A small incremental check spends more time coordinating frontend workers
        // than checking in parallel. The last successful dep-info is a cheap size hint.
        if cfg!(all(target_os = "linux", target_arch = "x86_64"))
            && is_workspace
            && unit.kind == CompileKind::Host
            && unit.profile.root == ProfileRoot::Debug
            && unit.profile.incremental
            && matches!(unit.mode, CompileMode::Check { test: false })
            && fingerprint::dep_info_loc(build_runner, unit)
                .metadata()
                .is_ok_and(|info| info.is_file() && info.len() <= 16 * 1024)
        {
            base.arg("-Zthreads=1");
        }
        if unit_uses_ohm_build_helper(build_runner, unit) {
            base.args(&OHM_BUILD_HELPER_RUSTFLAGS);
        }
        if unit_uses_ohm_incremental_codegen(build_runner, unit) {
            base.args(&OHM_INCREMENTAL_CODEGEN_RUSTFLAGS);
        }
        if unit_uses_ohm_incremental_mono_partitions(build_runner, unit) {
            base.arg("-Zohm-incremental-mono-partitions");
        }
        if unit_suppresses_default_public_api_hash(build_runner, unit) {
            base.arg("-Zpublic-api-hash=no");
        } else if terminal_check_hash(build_runner, unit, true) {
            base.arg("-Zohm-terminal-check-hash");
            if supports_transitive_check_hash(build_runner, unit) {
                base.arg("-Zohm-transitive-check-hash");
            }
        } else if prefer_full_crate_hash(build_runner, unit) {
            base.arg("-Zohm-prefer-full-crate-hash");
        }
    }
    add_worktree_seed_flags(build_runner, unit, &mut base);
    build_base_args(build_runner, &mut base, unit)?;
    if unit.pkg.manifest().is_embedded() {
        if !gctx.cli_unstable().script {
            anyhow::bail!(
                "parsing `{}` requires `-Zscript`",
                unit.pkg.manifest_path().display()
            );
        }
        base.arg("-Z").arg("crate-attr=feature(frontmatter)");
        base.arg("-Z").arg("crate-attr=allow(unused_features)");
    }

    base.inherit_jobserver(&build_runner.jobserver);
    build_deps_args(&mut base, build_runner, unit)?;
    add_cap_lints(build_runner.bcx, unit, &mut base);
    let extra = build_runner
        .bcx
        .extra_args_for(unit)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let info = build_runner.bcx.target_data.info(unit.kind);
    let mut rustflags = unit_rustflags_without_ohm_defaults(gctx, &unit.rustflags);
    if info.ohm_linker_flags != 0 {
        // Profile flags and `cargo rustc -- ...` arrive after target discovery.
        // Preserve their explicit linker choices too, without dropping the
        // conservative linker identity already included in the unit fingerprint.
        let explicit = ohm_linker::has_linker_flags(
            unit.profile
                .rustflags
                .iter()
                .map(|flag| flag.as_str())
                .chain(extra.iter().map(String::as_str)),
        );
        if !explicit
            && gctx.cli_unstable().ohm_linker() == Some(crate::workspace::features::OhmLinker::Wild)
        {
            let linker = ohm_linker::wild_directory(&info.sysroot).join("ld.bfd");
            anyhow::ensure!(
                linker.is_file(),
                "bundled Wild linker not found at `{}`; install an Ohm toolchain that includes Wild or use `-Zohm-linker=lld`",
                linker.display()
            );
        }
        let (configured, bundled) = rustflags.split_at(rustflags.len() - info.ohm_linker_flags);
        if explicit {
            rustflags = configured;
        } else if may_end_options(configured) {
            // Keep the suffix for fingerprints, but emit it before the whole
            // trailing list. An option can take `--` as its value.
            base.args(bundled);
            rustflags = configured;
        }
    }
    add_compiler_args(&mut base, extra, rustflags);
    if gctx.cli_unstable().binary_dep_depinfo {
        base.arg("-Z").arg("binary-dep-depinfo");
    }
    if unit_fingerprint_method(build_runner, unit)? == FingerprintMethod::Content {
        base.arg("-Z").arg("checksum-hash-algorithm=blake3");
    }

    if is_primary {
        base.env("CARGO_PRIMARY_PACKAGE", "1");
        let file_list = build_runner.sbom_output_files(unit)?;
        if !file_list.is_empty() {
            let file_list = std::env::join_paths(file_list)?;
            base.env("CARGO_SBOM_PATH", file_list);
        }
    }

    if unit.target.is_test() || unit.target.is_bench() {
        let tmp = build_runner
            .files()
            .layout(unit.kind)
            .build_dir()
            .prepare_tmp()?;
        base.env("CARGO_TARGET_TMPDIR", tmp.display().to_string());
    }

    // Added last to reduce the risk of RUSTFLAGS or `[lints]` from interfering with
    // `unused_dependencies` tracking
    base.arg("--force-warn=unused_crate_dependencies");

    ohm_thinlto_cache::configure(build_runner, unit, &mut base);
    build_runner.inherit_shared_cache_locks(&mut base)?;
    Ok(base)
}

/// Prepares flags and environments we can compute for a `rustdoc` invocation
/// before the job queue starts compiling any unit.
///
/// This builds a static view of the invocation. Flags depending on the
/// completion of other units will be added later in runtime, such as flags
/// from build scripts.
#[tracing::instrument(skip_all)]
fn prepare_rustdoc(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<ProcessBuilder> {
    let bcx = build_runner.bcx;
    // script_metadata is not needed here, it is only for tests.
    let mut rustdoc = build_runner.compilation.rustdoc_process(unit, None)?;
    let wants_json_output = build_runner.bcx.build_config.intent.wants_doc_json_output();
    add_worktree_seed_flags(build_runner, unit, &mut rustdoc);
    if unit.pkg.manifest().is_embedded() {
        if !bcx.gctx.cli_unstable().script {
            anyhow::bail!(
                "parsing `{}` requires `-Zscript`",
                unit.pkg.manifest_path().display()
            );
        }
        rustdoc.arg("-Z").arg("crate-attr=feature(frontmatter)");
        rustdoc.arg("-Z").arg("crate-attr=allow(unused_features)");
    }
    rustdoc.inherit_jobserver(&build_runner.jobserver);
    let crate_name = unit.target.crate_name();
    rustdoc.arg("--crate-name").arg(&crate_name);
    add_path_args(bcx.ws, unit, &mut rustdoc);
    add_cap_lints(bcx, unit, &mut rustdoc);

    unit.kind.add_target_arg(&mut rustdoc);

    let doc_dir = if wants_json_output {
        // Always use new layout for '--output-format=json'.
        // In fix for https://github.com/rust-lang/cargo/issues/16291

        build_runner.files().out_dir_new_layout(unit)
    } else {
        build_runner.files().output_dir(unit)
    };

    rustdoc.arg("-o").arg(&doc_dir);
    rustdoc.args(&features_args(unit));
    rustdoc.args(&check_cfg_args(unit));

    add_error_format_and_color(build_runner, &mut rustdoc);
    add_allow_features(build_runner, &mut rustdoc);

    if build_runner.bcx.gctx.cli_unstable().rustdoc_depinfo {
        // html-static-files is required for keeping the shared styling resources
        // html-non-static-files is required for keeping the original rustdoc emission
        let mut arg = if wants_json_output {
            OsString::from("--emit=dep-info=")
        } else if build_runner.bcx.gctx.cli_unstable().rustdoc_mergeable_info {
            // toolchain resources are written at the end, at the same time as merging
            OsString::from("--emit=html-non-static-files,dep-info=")
        } else {
            // if not using mergeable CCI, everything is written every time
            OsString::from("--emit=html-static-files,html-non-static-files,dep-info=")
        };
        arg.push(rustdoc_dep_info_loc(build_runner, unit));
        rustdoc.arg(arg);

        if unit_fingerprint_method(build_runner, unit)? == FingerprintMethod::Content {
            rustdoc.arg("-Z").arg("checksum-hash-algorithm=blake3");
        }
    } else if build_runner.bcx.gctx.cli_unstable().rustdoc_mergeable_info && !wants_json_output {
        // toolchain resources are written at the end, at the same time as merging
        rustdoc.arg("--emit=html-non-static-files");
    }

    if build_runner.bcx.gctx.cli_unstable().rustdoc_mergeable_info && !wants_json_output {
        // write out mergeable data to be imported
        rustdoc.arg("-Zunstable-options");
        let mut arg = OsString::from("--write-doc-meta-dir=");
        // `-Zrustdoc-mergeable-info` always uses the new layout.
        arg.push(build_runner.files().out_dir_new_layout(unit));
        rustdoc.arg(arg);
    }

    trim_paths_args_rustdoc(&mut rustdoc, build_runner, unit, &unit.profile.trim_paths)?;

    rustdoc.args(unit.pkg.manifest().lint_rustflags());

    let metadata = build_runner.metadata_for_doc_units[unit];
    rustdoc
        .arg("-C")
        .arg(format!("metadata={}", metadata.c_metadata()));

    if unit.mode.is_doc_scrape() {
        debug_assert!(build_runner.bcx.scrape_units.contains(unit));

        if unit.target.is_test() {
            rustdoc.arg("--scrape-tests");
        }

        rustdoc.arg("-Zunstable-options");

        rustdoc
            .arg("--scrape-examples-output-path")
            .arg(scrape_output_path(build_runner, unit)?);

        // Only scrape example for items from crates in the workspace, to reduce generated file size
        for pkg in build_runner.bcx.packages.packages() {
            let names = pkg
                .targets()
                .iter()
                .map(|target| target.crate_name())
                .collect::<HashSet<_>>();
            for name in names {
                rustdoc.arg("--scrape-examples-target-crate").arg(name);
            }
        }
    }

    if should_include_scrape_units(build_runner.bcx, unit) {
        rustdoc.arg("-Zunstable-options");
    }

    build_deps_args(&mut rustdoc, build_runner, unit)?;
    rustdoc::add_root_urls(build_runner, unit, &mut rustdoc)?;

    rustdoc::add_output_format(build_runner, &mut rustdoc)?;

    let extra = build_runner
        .bcx
        .extra_args_for(unit)
        .map(Vec::as_slice)
        .unwrap_or_default();
    add_compiler_args(&mut rustdoc, extra, &unit.rustdocflags);

    build_runner.inherit_shared_cache_locks(&mut rustdoc)?;
    Ok(rustdoc)
}

/// Creates a unit of work invoking `rustdoc` for documenting the `unit`.
#[tracing::instrument(skip_all)]
fn rustdoc(build_runner: &mut BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<Work> {
    let mut rustdoc = prepare_rustdoc(build_runner, unit)?;
    let crate_version = unit.pkg.version().to_string();

    let crate_name = unit.target.crate_name();
    let is_json_output = build_runner.bcx.build_config.intent.wants_doc_json_output();
    let output_marker = rustdoc_output_marker(build_runner, unit);
    let doc_dir = build_runner.files().output_dir(unit);
    // Create the documentation directory ahead of time as rustdoc currently has
    // a bug where concurrent invocations will race to create this directory if
    // it doesn't already exist.
    paths::create_dir_all(&doc_dir)?;

    let target_desc = unit.target.description_named();
    let name = unit.pkg.name();
    let build_script_outputs = Arc::clone(&build_runner.build_script_outputs);
    let package_id = unit.pkg.package_id();
    let target = Target::clone(&unit.target);
    let manifest = ManifestErrorContext::new(build_runner, unit);

    let rustdoc_dep_info_loc = rustdoc_dep_info_loc(build_runner, unit);
    let dep_info_loc = fingerprint::dep_info_loc(build_runner, unit);
    let build_dir = build_runner.files().build_root(unit);
    let pkg_root = unit.pkg.root().to_path_buf();
    let cwd = rustdoc
        .get_cwd()
        .unwrap_or_else(|| build_runner.bcx.gctx.cwd())
        .to_path_buf();
    let fingerprint_dir = build_runner.files().fingerprint_dir(unit);
    let is_local = unit.is_local();
    let worktree_seed_namespace = unit_worktree_seed_namespace(build_runner, unit);
    let env_config = Arc::clone(build_runner.bcx.gctx.env_config()?);
    let rustdoc_depinfo_enabled = build_runner.bcx.gctx.cli_unstable().rustdoc_depinfo;

    let mut output_options = OutputOptions::for_dirty(build_runner, unit);
    let script_metadatas = build_runner.find_build_script_metadatas(unit);
    let scrape_outputs = if should_include_scrape_units(build_runner.bcx, unit) {
        Some(
            build_runner
                .bcx
                .scrape_units
                .iter()
                .map(|unit| {
                    Ok((
                        build_runner.files().metadata(unit).unit_id(),
                        scrape_output_path(build_runner, unit)?,
                    ))
                })
                .collect::<CargoResult<HashMap<_, _>>>()?,
        )
    } else {
        None
    };

    let failed_scrape_units = Arc::clone(&build_runner.failed_scrape_units);
    let hide_diagnostics_for_scrape_unit = build_runner.bcx.unit_can_fail_for_docscraping(unit)
        && !matches!(
            build_runner.bcx.gctx.shell().verbosity(),
            Verbosity::Verbose
        );
    let failed_scrape_diagnostic = hide_diagnostics_for_scrape_unit.then(|| {
        make_failed_scrape_diagnostic(
            build_runner,
            unit,
            format_args!("failed to scan {target_desc} in package `{name}` for example code usage"),
        )
    });
    if hide_diagnostics_for_scrape_unit {
        output_options.show_diagnostics = false;
    }

    Ok(Work::new(move |state| {
        // Build scripts can produce argument files, so wait for them to finish.
        let (_streams, expanded) = if rustdoc
            .get_args()
            .any(|arg| arg.as_encoded_bytes().starts_with(b"@"))
        {
            crate::util::argfiles::rustdoc_args(&mut rustdoc)?
        } else {
            (Vec::new(), None)
        };
        let has_version = match &expanded {
            Some(args) => crate_version_flag_already_present(args.iter().map(String::as_str)),
            None => crate_version_flag_already_present(
                rustdoc
                    .get_args()
                    .map(|arg| arg.to_str().unwrap_or_default()),
            ),
        };
        if !has_version {
            rustdoc.arg("--crate-version").arg(&crate_version);
        }
        output_options.prepare_for_compiler();

        add_custom_flags(
            &mut rustdoc,
            &build_script_outputs.lock().unwrap(),
            script_metadatas,
        )?;

        // Add the output of scraped examples to the rustdoc command.
        // This action must happen after the unit's dependencies have finished,
        // because some of those deps may be Docscrape units which have failed.
        // So we dynamically determine which `--with-examples` flags to pass here.
        if let Some(scrape_outputs) = scrape_outputs {
            let failed_scrape_units = failed_scrape_units.lock().unwrap();
            for (metadata, output_path) in &scrape_outputs {
                if !failed_scrape_units.contains(metadata) {
                    rustdoc.arg("--with-examples").arg(output_path);
                }
            }
        }

        // Different build contexts and profiles can render into the same crate directory.
        // Serialize replacement even when the callers use different build-directory locks.
        let mut _output_locks = Vec::new();
        if output_marker.is_some() {
            use crate::util::flock::FileLock;

            // Keep the lock name no longer than Cargo's doc-lib-<crate>.json fingerprint.
            let path = doc_dir.with_file_name(format!(".ohm-rustdoc-{crate_name}"));
            _output_locks.push(FileLock::for_rustdoc(&path)?);
            // Coordinate with older Cargo processes wherever their lock name is valid.
            match FileLock::for_rustdoc(&path.with_extension("lock")) {
                Err(error)
                    if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                        error.kind() == std::io::ErrorKind::InvalidFilename
                    }) => {}
                lock => _output_locks.push(lock?),
            }
        }
        #[cfg(unix)]
        for lock in _output_locks {
            rustdoc.inherit_file(Arc::new(lock.into_file()));
        }
        if !is_json_output {
            let crate_dir = doc_dir.join(&crate_name);
            if crate_dir.exists() {
                // Remove output from a previous build. This ensures that stale
                // files for removed items are removed.
                debug!("removing pre-existing doc directory {:?}", crate_dir);
                paths::remove_dir_all(&crate_dir)?;
            }
        };
        state.running(&rustdoc);
        let timestamp = paths::set_invocation_time(&fingerprint_dir)?;

        let result = rustdoc
            .exec_with_streaming(
                &mut |line| on_stdout_line(state, line, package_id, &target),
                &mut |line| {
                    on_stderr_line(
                        state,
                        line,
                        package_id,
                        &manifest,
                        &target,
                        &mut output_options,
                    )
                },
                false,
            )
            .map_err(verbose_if_simple_exit_code)
            .with_context(|| format!("could not document `{}`", name));

        if let Err(e) = result {
            if let Some(diagnostic) = failed_scrape_diagnostic {
                state.warning(diagnostic);
            }

            return Err(e);
        }

        if rustdoc_depinfo_enabled && rustdoc_dep_info_loc.exists() {
            fingerprint::translate_dep_info(
                &rustdoc_dep_info_loc,
                &dep_info_loc,
                &cwd,
                &pkg_root,
                &build_dir,
                &rustdoc,
                // Should we track source file for doc gen?
                is_local,
                false,
                &env_config,
                worktree_seed_namespace.as_deref(),
                false,
            )
            .with_context(|| {
                internal(format_args!(
                    "could not parse/generate dep info at: {}",
                    rustdoc_dep_info_loc.display()
                ))
            })?;
            // This mtime shift allows Cargo to detect if a source file was
            // modified in the middle of the build.
            paths::set_file_time_no_err(dep_info_loc, timestamp);
        }

        if let Some(marker) = output_marker
            && marker.with_file_name("index.html").is_file()
        {
            // Replacing the crate directory removes every previous writer's marker.
            paths::write_atomic_no_follow(&marker, b"")?;
        }
        Ok(())
    }))
}

/// Skip option values that look like a crate version, such as a path after -L.
fn crate_version_flag_already_present<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            if name == "crate-version" {
                return true;
            }
            // Rustdoc's long switches take no value. Skip the argument of other
            // bare options, including paths spelled `--crate-version=1.0`.
            if value.is_none()
                && !matches!(
                    name,
                    "help"
                        | "version"
                        | "verbose"
                        | "extern-html-root-takes-precedence"
                        | "document-private-items"
                        | "document-hidden-items"
                        | "test"
                        | "markdown-no-toc"
                        | "display-doctest-warnings"
                        | "sort-modules-by-appearance"
                        | "enable-index-page"
                        | "show-coverage"
                        | "check"
                        | "generate-redirect-map"
                        | "no-run"
                        | "show-type-layout"
                        | "no-capture"
                        | "generate-link-to-definition"
                        | "scrape-tests"
                        | "html-no-source"
                        | "disable-minification"
                        | "generate-macro-expansion"
                        | "no-defaults"
                )
            {
                args.next();
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            let mut chars = short.chars();
            while let Some(option) = chars.next() {
                if matches!(option, 'h' | 'v' | 'V') {
                    continue;
                }
                if chars.as_str().is_empty() {
                    args.next();
                }
                break;
            }
        }
    }
    false
}

enum CapLints {
    Allow,
    Warn,
}

fn compute_cap_lints(bcx: &BuildContext<'_, '_>, unit: &Unit) -> Option<CapLints> {
    // If this is an upstream dep we don't want warnings from, turn off all
    // lints.
    if !unit.show_warnings(bcx.gctx) {
        Some(CapLints::Allow)
    // If this is an upstream dep but we *do* want warnings, make sure that they
    // don't fail compilation.
    } else if !unit.is_local() {
        Some(CapLints::Warn)
    } else {
        None
    }
}

/// Adds [`--cap-lints`] to the command to execute.
///
/// [`--cap-lints`]: https://doc.rust-lang.org/nightly/rustc/lints/levels.html#capping-lints
fn add_cap_lints(bcx: &BuildContext<'_, '_>, unit: &Unit, cmd: &mut ProcessBuilder) {
    if let Some(cap_lints) = compute_cap_lints(bcx, unit) {
        match cap_lints {
            CapLints::Allow => {
                cmd.arg("--cap-lints").arg("allow");
            }
            CapLints::Warn => {
                cmd.arg("--cap-lints").arg("warn");
            }
        }
    }
}

/// Forwards [`-Zallow-features`] if it is set for cargo.
///
/// [`-Zallow-features`]: https://doc.rust-lang.org/nightly/cargo/reference/unstable.html#allow-features
fn add_allow_features(build_runner: &BuildRunner<'_, '_>, cmd: &mut ProcessBuilder) {
    if let Some(allow) = &build_runner.bcx.gctx.cli_unstable().allow_features {
        use std::fmt::Write;
        let mut arg = String::from("-Zallow-features=");
        for f in allow {
            let _ = write!(&mut arg, "{f},");
        }
        cmd.arg(arg.trim_end_matches(','));
    }
}

/// Adds [`--error-format`] to the command to execute.
///
/// Cargo always uses JSON output. This has several benefits, such as being
/// easier to parse, handles changing formats (for replaying cached messages),
/// ensures atomic output (so messages aren't interleaved), allows for
/// intercepting messages like rmeta artifacts, etc. rustc includes a
/// "rendered" field in the JSON message with the message properly formatted,
/// which Cargo will extract and display to the user.
///
/// [`--error-format`]: https://doc.rust-lang.org/nightly/rustc/command-line-arguments.html#--error-format-control-how-errors-are-produced
fn add_error_format_and_color(build_runner: &BuildRunner<'_, '_>, cmd: &mut ProcessBuilder) {
    let enable_timings =
        build_runner.bcx.gctx.cli_unstable().section_timings && build_runner.bcx.logger.is_some();
    if enable_timings {
        cmd.arg("-Zunstable-options");
    }

    cmd.arg("--error-format=json");

    let mut json = String::from(
        "--json=diagnostic-rendered-ansi,artifacts,future-incompat,unused-externs-silent",
    );
    match build_runner.diagnostic_rendering() {
        build_runner::DiagnosticRendering::Short => json.push_str(",diagnostic-short"),
        build_runner::DiagnosticRendering::Unicode => json.push_str(",diagnostic-unicode"),
        build_runner::DiagnosticRendering::Full => {}
    }
    if enable_timings {
        json.push_str(",timings");
    }
    cmd.arg(json);

    let gctx = build_runner.bcx.gctx;
    if let Some(width) = gctx.shell().err_width().diagnostic_terminal_width() {
        cmd.arg(format!("--diagnostic-width={width}"));
    }
}

/// Returns whether an immutable internal library can omit its embedded metadata.
fn unit_uses_no_embed_metadata(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    if let Some(embed) = build_runner.bcx.gctx.cli_unstable().embed_metadata {
        return !embed && unit.benefits_from_no_embed_metadata();
    }
    let unstable = build_runner.bcx.gctx.cli_unstable();
    if unstable.no_embed_metadata.is_none() && !unstable.ohm_defaults() {
        return unit.benefits_from_no_embed_metadata();
    }
    let source = unit.pkg.package_id().source_id();

    build_runner.bcx.gctx.cli_unstable().no_embed_metadata()
        && unit.benefits_from_no_embed_metadata()
        && (source.is_registry() || source.is_git())
        && !build_runner.bcx.roots.contains(unit)
        && !unit.target.rustc_crate_types().contains(&CrateType::Dylib)
}

/// Adds essential rustc flags and environment variables to the command to execute.
fn build_base_args(
    build_runner: &BuildRunner<'_, '_>,
    cmd: &mut ProcessBuilder,
    unit: &Unit,
) -> CargoResult<()> {
    assert!(!unit.mode.is_run_custom_build());

    let bcx = build_runner.bcx;
    let Profile {
        ref opt_level,
        codegen_backend,
        codegen_units,
        debuginfo,
        debug_assertions,
        split_debuginfo,
        overflow_checks,
        rpath,
        ref panic,
        incremental,
        strip,
        rustflags: profile_rustflags,
        trim_paths,
        hint_mostly_unused: profile_hint_mostly_unused,
        ..
    } = unit.profile.clone();
    let hints = unit.pkg.hints().cloned().unwrap_or_default();
    let test = unit.mode.is_any_test();

    cmd.arg("--crate-name").arg(&unit.target.crate_name());

    let edition = unit.target.edition();
    edition.cmd_edition_arg(cmd);

    add_path_args(bcx.ws, unit, cmd);
    add_error_format_and_color(build_runner, cmd);
    add_allow_features(build_runner, cmd);

    let mut contains_dy_lib = false;
    if !test {
        for crate_type in &unit.target.rustc_crate_types() {
            cmd.arg("--crate-type").arg(crate_type.as_str());
            contains_dy_lib |= crate_type == &CrateType::Dylib;
        }
    }

    if unit.mode.is_check() {
        if build_runner.files().metadata(unit).check_only {
            cmd.arg("-Zohm-check-only").arg("--emit=dep-info");
        } else {
            cmd.arg("--emit=dep-info,metadata");
        }
        if unit_uses_ohm_shared_stages(build_runner, unit)
            && unit_uses_no_embed_metadata(build_runner, unit)
        {
            cmd.args(&["-Z", "embed-metadata=no"]);
        }
    } else if !build_runner
        .bcx
        .target_data
        .info(unit.kind)
        .should_embed_metadata()
    {
        // Nightly rustc supports the -Zembed-metadata=no flag, which tells it to avoid including
        // full metadata in rlib/dylib artifacts, to save space on disk. In this case, metadata
        // will only be stored in .rmeta files.
        // When we use this flag, we should also pass --emit=metadata to all artifacts that
        // contain useful metadata (rlib/dylib/proc macros), so that a .rmeta file is actually
        // generated. If we didn't do this, the full metadata would not get written anywhere.
        // However, we do not want to pass --emit=metadata to artifacts that never produce useful
        // metadata, such as binaries, because that would just unnecessarily create empty .rmeta
        // files on disk.
        if unit.benefits_from_no_embed_metadata() {
            cmd.arg("--emit=dep-info,metadata,link");
            if unit_uses_no_embed_metadata(build_runner, unit) {
                cmd.args(&["-Z", "embed-metadata=no"]);
            }
        } else {
            cmd.arg("--emit=dep-info,link");
        }
    } else {
        // If we don't use -Zembed-metadata=no, we emit .rmeta files only for rlib outputs.
        // This metadata may be used in this session for a pipelined compilation, or it may
        // be used in a future Cargo session as part of a pipelined compile.
        if !unit.requires_upstream_objects() {
            cmd.arg("--emit=dep-info,metadata,link");
        } else {
            cmd.arg("--emit=dep-info,link");
        }
    }

    let prefer_dynamic = (unit.target.for_host() && !unit.target.is_custom_build())
        || (contains_dy_lib && !build_runner.is_primary_package(unit));
    if prefer_dynamic {
        cmd.arg("-C").arg("prefer-dynamic");
    }

    if opt_level.as_str() != "0" {
        cmd.arg("-C").arg(&format!("opt-level={}", opt_level));
    }

    if *panic != PanicStrategy::Unwind {
        cmd.arg("-C").arg(format!("panic={}", panic));
    }
    if *panic == PanicStrategy::ImmediateAbort {
        cmd.arg("-Z").arg("unstable-options");
    }

    cmd.args(&lto_args(build_runner, unit));

    if let Some(backend) = codegen_backend {
        cmd.arg("-Z").arg(&format!("codegen-backend={}", backend));
    }

    if let Some(n) = codegen_units {
        cmd.arg("-C").arg(&format!("codegen-units={}", n));
    }

    let debuginfo = debuginfo.into_inner();
    // Shorten the number of arguments if possible.
    if debuginfo != TomlDebugInfo::None {
        cmd.arg("-C").arg(format!("debuginfo={debuginfo}"));
        // This is generally just an optimization on build time so if we don't
        // pass it then it's ok. The values for the flag (off, packed, unpacked)
        // may be supported or not depending on the platform, so availability is
        // checked per-value. For example, at the time of writing this code, on
        // Windows the only stable valid value for split-debuginfo is "packed",
        // while on Linux "unpacked" is also stable.
        if let Some(split) = split_debuginfo {
            if build_runner
                .bcx
                .target_data
                .info(unit.kind)
                .supports_debuginfo_split(split)
            {
                cmd.arg("-C").arg(format!("split-debuginfo={split}"));
            }
        }
    }

    trim_paths_args(cmd, build_runner, unit, &trim_paths)?;

    match compute_cap_lints(bcx, unit) {
        None | Some(CapLints::Warn) => {
            cmd.args(unit.pkg.manifest().lint_rustflags());
        }
        // If we pass --cap-lints=allow, there is no point in making the CLI larger by including
        // potentially a lot of --warn lint flags.
        Some(CapLints::Allow) => {}
    }
    cmd.args(&profile_rustflags);

    // `-C overflow-checks` is implied by the setting of `-C debug-assertions`,
    // so we only need to provide `-C overflow-checks` if it differs from
    // the value of `-C debug-assertions` we would provide.
    if opt_level.as_str() != "0" {
        if debug_assertions {
            cmd.args(&["-C", "debug-assertions=on"]);
            if !overflow_checks {
                cmd.args(&["-C", "overflow-checks=off"]);
            }
        } else if overflow_checks {
            cmd.args(&["-C", "overflow-checks=on"]);
        }
    } else if !debug_assertions {
        cmd.args(&["-C", "debug-assertions=off"]);
        if overflow_checks {
            cmd.args(&["-C", "overflow-checks=on"]);
        }
    } else if !overflow_checks {
        cmd.args(&["-C", "overflow-checks=off"]);
    }

    if test && unit.target.harness() {
        cmd.arg("--test");

        // Cargo has historically never compiled `--test` binaries with
        // `panic=abort` because the `test` crate itself didn't support it.
        // Support is now upstream, however, but requires an unstable flag to be
        // passed when compiling the test. We require, in Cargo, an unstable
        // flag to pass to rustc, so register that here. Eventually this flag
        // will simply not be needed when the behavior is stabilized in the Rust
        // compiler itself.
        if *panic == PanicStrategy::Abort || *panic == PanicStrategy::ImmediateAbort {
            cmd.arg("-Z").arg("panic-abort-tests");
        }
    } else if test {
        cmd.arg("--cfg").arg("test");
    }

    cmd.args(&features_args(unit));
    cmd.args(&check_cfg_args(unit));

    let meta = build_runner.files().metadata(unit);
    cmd.arg("-C")
        .arg(&format!("metadata={}", meta.c_metadata()));
    if let Some(c_extra_filename) = meta.c_extra_filename() {
        cmd.arg("-C")
            .arg(&format!("extra-filename=-{c_extra_filename}"));
    }

    if rpath {
        cmd.arg("-C").arg("rpath");
    }

    cmd.arg("--out-dir")
        .arg(&build_runner.files().output_dir(unit));

    unit.kind.add_target_arg(cmd);

    add_codegen_linker(cmd, build_runner, unit, bcx.gctx.target_applies_to_host()?);

    if incremental {
        add_codegen_incremental(cmd, &build_runner.files().incremental_dir(unit))
    }

    let pkg_hint_mostly_unused = match hints.mostly_unused {
        Some(toml::Value::Boolean(b)) => Some(b),
        // Unsupported values and ignored hints are reported before the build, see
        // `crate::diagnostics::rules::PARSE_PASS_RULES`.
        _ => None,
    };
    if profile_hint_mostly_unused
        .or(pkg_hint_mostly_unused)
        .unwrap_or(false)
        && bcx.gctx.cli_unstable().profile_hint_mostly_unused
    {
        cmd.arg("-Zhint-mostly-unused");
    }

    let strip = strip.into_inner();
    if strip != StripInner::None {
        cmd.arg("-C").arg(format!("strip={}", strip));
    }

    if unit.is_std {
        // -Zforce-unstable-if-unmarked prevents the accidental use of
        // unstable crates within the sysroot (such as "extern crate libc" or
        // any non-public crate in the sysroot).
        //
        // RUSTC_BOOTSTRAP allows unstable features on stable.
        cmd.arg("-Z")
            .arg("force-unstable-if-unmarked")
            .env("RUSTC_BOOTSTRAP", "1");
    }

    if let Some(version) = unit.pkg.manifest().rust_version()
        && bcx.gctx.cli_unstable().hint_msrv
    {
        cmd.arg("-Z").arg(format!("hint-msrv={version}"));
    }

    Ok(())
}

/// All active features for the unit passed as `--cfg features=<feature-name>`.
fn features_args(unit: &Unit) -> Vec<OsString> {
    let mut args = Vec::with_capacity(unit.features.len() * 2);

    for feat in &unit.features {
        args.push(OsString::from("--cfg"));
        args.push(OsString::from(format!("feature=\"{}\"", feat)));
    }

    args
}

/// Generates the `--check-cfg` arguments for the `unit`.
fn check_cfg_args(unit: &Unit) -> Vec<OsString> {
    // The routine below generates the --check-cfg arguments. Our goals here are to
    // enable the checking of conditionals and pass the list of declared features.
    //
    // In the simplified case, it would resemble something like this:
    //
    //   --check-cfg=cfg() --check-cfg=cfg(feature, values(...))
    //
    // but having `cfg()` is redundant with the second argument (as well-known names
    // and values are implicitly enabled when one or more `--check-cfg` argument is
    // passed) so we don't emit it and just pass:
    //
    //   --check-cfg=cfg(feature, values(...))
    //
    // This way, even if there are no declared features, the config `feature` will
    // still be expected, meaning users would get "unexpected value" instead of name.
    // This wasn't always the case, see rust-lang#119930 for some details.

    let gross_cap_estimation = unit.pkg.summary().features().len() * 7 + 25;
    let mut arg_feature = OsString::with_capacity(gross_cap_estimation);

    arg_feature.push("cfg(feature, values(");
    for (i, feature) in unit.pkg.summary().features().keys().enumerate() {
        if i != 0 {
            arg_feature.push(", ");
        }
        arg_feature.push("\"");
        arg_feature.push(feature);
        arg_feature.push("\"");
    }
    arg_feature.push("))");

    // In addition to the package features, we also include the `test` cfg (since
    // compiler-team#785, as to be able to someday apply it conditionally), as well
    // the `docsrs` cfg from the docs.rs service.
    //
    // We include `docsrs` here (in Cargo) instead of rustc, since there is a much closer
    // relationship between Cargo and docs.rs than rustc and docs.rs. In particular, all
    // users of docs.rs use Cargo, but not all users of rustc (like Rust-for-Linux) use docs.rs.

    vec![
        OsString::from("--check-cfg"),
        OsString::from("cfg(docsrs,test)"),
        OsString::from("--check-cfg"),
        arg_feature,
    ]
}

/// Adds LTO related codegen flags.
fn lto_args(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Vec<OsString> {
    let mut result = Vec::new();
    let mut push = |arg: &str| {
        result.push(OsString::from("-C"));
        result.push(OsString::from(arg));
    };
    match build_runner.lto[unit] {
        lto::Lto::Run(None) => push("lto"),
        lto::Lto::Run(Some(s)) => push(&format!("lto={}", s)),
        lto::Lto::Off => {
            push("lto=off");
            push("embed-bitcode=no");
        }
        lto::Lto::ObjectAndBitcode => {} // this is rustc's default
        lto::Lto::OnlyBitcode => push("linker-plugin-lto"),
        lto::Lto::OnlyObject => push("embed-bitcode=no"),
    }
    result
}

/// Adds dependency-relevant rustc flags and environment variables
/// to the command to execute, such as [`-L`] and [`--extern`].
///
/// [`-L`]: https://doc.rust-lang.org/nightly/rustc/command-line-arguments.html#-l-add-a-directory-to-the-library-search-path
/// [`--extern`]: https://doc.rust-lang.org/nightly/rustc/command-line-arguments.html#--extern-specify-where-an-external-library-is-located
fn build_deps_args(
    cmd: &mut ProcessBuilder,
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<()> {
    let bcx = build_runner.bcx;

    for arg in lib_search_paths(build_runner, unit)? {
        cmd.arg(arg);
    }

    let deps = build_runner.unit_deps(unit);

    // If there is not one linkable target but should, rustc fails later
    // on if there is an `extern crate` for it. This may turn into a hard
    // error in the future (see PR #4797).
    if !deps
        .iter()
        .any(|dep| !dep.unit.mode.is_doc() && dep.unit.target.is_linkable())
    {
        if let Some(dep) = deps.iter().find(|dep| {
            !dep.unit.mode.is_doc() && dep.unit.target.is_lib() && !dep.unit.artifact.is_true()
        }) {
            let dep_name = dep.unit.target.crate_name();
            let name = unit.target.crate_name();
            bcx.gctx.shell().print_report(&[
                Level::WARNING.secondary_title(format!("the package `{dep_name}` provides no linkable target"))
                    .elements([
                        Level::NOTE.message(format!("this might cause `{name}` to fail compilation")),
                        Level::NOTE.message("this warning might turn into a hard error in the future"),
                        Level::HELP.message(format!("consider adding 'dylib' or 'rlib' to key 'crate-type' in `{dep_name}`'s Cargo.toml"))
                    ])
            ], false)?;
        }
    }

    let mut unstable_opts = false;

    // Add `OUT_DIR` environment variables for build scripts
    let first_custom_build_dep = deps.iter().find(|dep| dep.unit.mode.is_run_custom_build());
    if let Some(dep) = first_custom_build_dep {
        let out_dir = if bcx.gctx.cli_unstable().build_dir_new_layout {
            build_runner.files().out_dir_new_layout(&dep.unit)
        } else {
            build_runner.files().build_script_out_dir(&dep.unit)
        };
        cmd.env("OUT_DIR", &out_dir);
    }

    // Adding output directory for each build script
    let is_multiple_build_scripts_enabled = unit
        .pkg
        .manifest()
        .unstable_features()
        .is_enabled(Feature::multiple_build_scripts());

    if is_multiple_build_scripts_enabled {
        for dep in deps {
            if dep.unit.mode.is_run_custom_build() {
                let out_dir = if bcx.gctx.cli_unstable().build_dir_new_layout {
                    build_runner.files().out_dir_new_layout(&dep.unit)
                } else {
                    build_runner.files().build_script_out_dir(&dep.unit)
                };
                let target_name = dep.unit.target.name();
                let out_dir_prefix = target_name
                    .strip_prefix("build-script-")
                    .unwrap_or(target_name);
                let out_dir_name = format!("{out_dir_prefix}_OUT_DIR");
                cmd.env(&out_dir_name, &out_dir);
            }
        }
    }
    for arg in extern_args(build_runner, unit, &mut unstable_opts)? {
        cmd.arg(arg);
    }

    for (var, env) in artifact::get_env(build_runner, unit, deps)? {
        cmd.env(&var, env);
    }

    // This will only be set if we're already using a feature
    // requiring nightly rust
    if unstable_opts {
        cmd.arg("-Z").arg("unstable-options");
    }

    Ok(())
}

/// Adds extra rustc flags and environment variables collected from the output
/// of a build-script to the command to execute, include custom environment
/// variables and `cfg`.
fn add_custom_flags(
    cmd: &mut ProcessBuilder,
    build_script_outputs: &BuildScriptOutputs,
    metadata_vec: Option<Vec<UnitHash>>,
) -> CargoResult<()> {
    if let Some(metadata_vec) = metadata_vec {
        for metadata in metadata_vec {
            if let Some(output) = build_script_outputs.get(metadata) {
                for cfg in output.cfgs.iter() {
                    cmd.arg("--cfg").arg(cfg);
                }
                for check_cfg in &output.check_cfgs {
                    cmd.arg("--check-cfg").arg(check_cfg);
                }
                for (name, value) in output.env.iter() {
                    cmd.env(name, value);
                }
            }
        }
    }

    Ok(())
}

/// Generate a list of `-L` arguments
#[tracing::instrument(skip_all)]
pub fn lib_search_paths(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<Vec<OsString>> {
    let mut lib_search_paths = Vec::new();
    if build_runner.bcx.gctx.cli_unstable().build_dir_new_layout {
        let dependencies = build_runner
            .unit_deps(unit)
            .iter()
            .filter(|dep| !dep.unit.target.is_custom_build())
            .map(|dep| dep.unit.clone())
            .collect();
        lib_search_paths = build_runner
            .files()
            .dependency_search_args(dependencies, || {
                let paths = dep_paths_for_args(unit, build_runner);

                let mut args = Vec::new();
                for path in paths {
                    let mut deps = OsString::from("dependency=");
                    deps.push(path);
                    args.extend(["-L".into(), deps]);
                }
                args
            });
    } else {
        let mut deps = OsString::from("dependency=");
        deps.push(build_runner.files().deps_dir(unit));
        lib_search_paths.extend(["-L".into(), deps]);
    }

    // Be sure that the host path is also listed. This'll ensure that proc macro
    // dependencies are correctly found (for reexported macros).
    if !unit.kind.is_host() {
        let mut deps = OsString::from("dependency=");
        deps.push(build_runner.files().host_deps(unit));
        lib_search_paths.extend(["-L".into(), deps]);
    }

    Ok(lib_search_paths)
}

/// Generate a list of paths for the rustc `-L` args.
///
/// To generate the list of paths we walk the dependency graph using DFS with a stack.
///
/// We try to avoid bloating the amount of args passed rustc as it can cause issues with OS limits
/// for large projects. (and generally just makes the rustc command ugly!).
/// Below are the rules for excluding build units from the args.
/// 1. Don't include build script out dir in the args to reduce rustc command bloat.
/// 2. Proc macros are statically linked, so when including a proc-macro dependency we can skip
///    adding it's dependencies. Note that we still do add them when we are compiling the
///    proc-macro itself.
/// 3. Don't include direct dependencies because they are passed with `--extern` and rustc does not
///    need `-L` if it was already passed as `--extern`
fn dep_paths_for_args(unit: &Unit, build_runner: &BuildRunner<'_, '_>) -> Vec<PathBuf> {
    let direct = build_runner.unit_deps(unit);
    if direct.is_empty() {
        return Vec::new();
    }

    // Checks crate type rustc actually set rather than the `target.proc-macro` flag.
    // The latter is inconsistent.
    // See https://github.com/rust-lang/cargo/issues/17579
    let is_proc_macro = |u: &Unit| match u.target.kind() {
        TargetKind::Lib(kinds) => kinds.contains(&CrateType::ProcMacro),
        _ => false,
    };

    let mut indirect = HashSet::default();
    let mut visited = HashSet::default();
    let mut stack: Vec<&Unit> = direct
        .iter()
        .filter(|d| !d.unit.target.is_custom_build())
        .map(|d| &d.unit)
        .collect();
    while let Some(u) = stack.pop() {
        if !visited.insert(u.clone()) {
            continue;
        }
        if is_proc_macro(u) {
            continue;
        }
        for dep in build_runner.unit_deps(u) {
            let v = &dep.unit;
            if v.target.is_custom_build() {
                continue;
            }
            indirect.insert(v.clone());
            if is_proc_macro(v) {
                continue;
            }
            if !visited.contains(v) {
                stack.push(v);
            }
        }
    }

    let mut paths: Vec<PathBuf> = indirect
        .into_iter()
        .map(|u| build_runner.files().deps_dir(&u))
        .collect();

    // Validate UTF-8 once per path. For valid paths the encoded bytes have
    // exactly the same lexical ordering and equality as the strings.
    if paths.iter().all(|p| p.to_str().is_some()) {
        paths.sort_unstable_by(|a, b| {
            a.as_os_str()
                .as_encoded_bytes()
                .cmp(b.as_os_str().as_encoded_bytes())
        });
        paths.dedup_by(|a, b| a.as_os_str() == b.as_os_str());
        return paths;
    }

    // Preserve the existing ordering and deduplication for non-UTF-8 paths.
    paths.sort_unstable_by(|a, b| match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => a.cmp(b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Less,
    });
    paths.dedup_by(|a, b| matches!((a.to_str(), b.to_str()), (Some(x), Some(y)) if x == y));

    paths
}

fn is_public_dependency_enabled(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    unit.pkg
        .manifest()
        .unstable_features()
        .is_enabled(Feature::public_dependency())
        || build_runner.bcx.gctx.cli_unstable().public_dependency
}

/// Generates a list of `--extern` arguments.
pub fn extern_args(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    unstable_opts: &mut bool,
) -> CargoResult<Vec<OsString>> {
    let mut result = Vec::new();
    let deps = build_runner.unit_deps(unit);

    let no_embed_metadata = !build_runner
        .bcx
        .target_data
        .info(unit.kind)
        .should_embed_metadata();
    let public_dependency_enabled = is_public_dependency_enabled(build_runner, unit);

    // Closure to add one dependency to `result`.
    let mut link_to = |dep: &UnitDep,
                       extern_crate_name: InternedString,
                       noprelude: bool,
                       nounused: bool|
     -> CargoResult<()> {
        let mut value = OsString::new();
        let mut opts = Vec::new();
        if !dep.public && unit.target.is_lib() && public_dependency_enabled {
            opts.push("priv");
            *unstable_opts = true;
        }
        if noprelude {
            opts.push("noprelude");
            *unstable_opts = true;
        }
        if nounused {
            opts.push("nounused");
            *unstable_opts = true;
        }
        if !opts.is_empty() {
            value.push(opts.join(","));
            value.push(":");
        }
        value.push(extern_crate_name.as_str());
        value.push("=");

        let mut pass = |file| {
            let mut value = value.clone();
            value.push(file);
            result.push(OsString::from("--extern"));
            result.push(value);
        };

        let outputs = build_runner.outputs(&dep.unit)?;

        if build_runner.only_requires_rmeta(unit, &dep.unit) || dep.unit.mode.is_check() {
            // Example: rlib dependency for an rlib, rmeta is all that is required.
            let output = outputs
                .iter()
                .find(|output| output.flavor == FileFlavor::Rmeta)
                .expect("failed to find rmeta dep for pipelined dep");
            pass(&output.path);
        } else {
            // Example: a bin needs `rlib` for dependencies, it cannot use rmeta.
            for output in outputs.iter() {
                if output.flavor == FileFlavor::Linkable {
                    pass(&output.path);
                }
                // If we use -Zembed-metadata=no, we also need to pass the path to the
                // corresponding .rmeta file to the linkable artifact, because the
                // normal dependency (rlib) doesn't contain the full metadata.
                else if no_embed_metadata && output.flavor == FileFlavor::Rmeta {
                    pass(&output.path);
                }
            }
        }
        Ok(())
    };

    for dep in deps {
        if dep.unit.target.is_linkable() && !dep.unit.mode.is_doc() {
            link_to(dep, dep.extern_crate_name, dep.noprelude, dep.nounused)?;
        }
    }
    if unit.target.proc_macro() {
        // Automatically import `proc_macro`.
        result.push(OsString::from("--extern"));
        result.push(OsString::from("proc_macro"));
    }

    Ok(result)
}

/// Adds `-C linker=<path>` if specified.
fn add_codegen_linker(
    cmd: &mut ProcessBuilder,
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    target_applies_to_host: bool,
) {
    let linker = if unit.target.for_host() && !target_applies_to_host {
        build_runner
            .compilation
            .host_linker()
            .map(|s| s.as_os_str())
    } else {
        build_runner
            .compilation
            .target_linker(unit.kind)
            .map(|s| s.as_os_str())
    };

    if let Some(linker) = linker {
        let mut arg = OsString::from("linker=");
        arg.push(linker);
        cmd.arg("-C").arg(arg);
    }
}

/// Adds `-C incremental=<path>`.
fn add_codegen_incremental(cmd: &mut ProcessBuilder, dir: &Path) {
    let mut arg = OsString::from("incremental=");
    arg.push(dir.as_os_str());
    cmd.arg("-C").arg(arg);
}

fn envify(s: &str) -> String {
    s.chars()
        .flat_map(|c| c.to_uppercase())
        .map(|c| if c == '-' { '_' } else { c })
        .collect()
}

/// Configuration of the display of messages emitted by the compiler,
/// e.g. diagnostics, warnings, errors, and message caching.
struct OutputOptions {
    /// What format we're emitting from Cargo itself.
    format: MessageFormat,
    /// Where to write the JSON messages to support playback later if the unit
    /// is fresh. The file is created lazily so that in the normal case, lots
    /// of empty files are not created. If this is None, the output will not
    /// be cached (such as when replaying cached messages).
    cache_cell: Option<(PathBuf, OnceCell<File>)>,
    /// If `true`, display any diagnostics.
    /// Other types of JSON messages are processed regardless
    /// of the value of this flag.
    ///
    /// This is used primarily for cache replay. If you build with `-vv`, the
    /// cache will be filled with diagnostics from dependencies. When the
    /// cache is replayed without `-vv`, we don't want to show them.
    show_diagnostics: bool,
    /// Tracks the number of warnings we've seen so far.
    warnings_seen: usize,
    /// Tracks the number of errors we've seen so far.
    errors_seen: usize,
}

impl OutputOptions {
    fn for_dirty(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> OutputOptions {
        let path = build_runner.files().message_cache_path(unit);
        let cache_cell = Some((path, OnceCell::new()));

        let show_diagnostics = true;

        let format = build_runner.bcx.build_config.message_format;

        OutputOptions {
            format,
            cache_cell,
            show_diagnostics,
            warnings_seen: 0,
            errors_seen: 0,
        }
    }

    /// Clears output from the previous invocation immediately before the compiler runs.
    ///
    /// Dirty units can still be reused by early cutoff, in which case their cached diagnostics
    /// must remain available for replay.
    fn prepare_for_compiler(&mut self) {
        if let Some((path, _)) = &self.cache_cell {
            // Ignore ENOENT, which is the common case.
            drop(fs::remove_file(path));
        }
    }

    fn for_fresh(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> OutputOptions {
        let cache_cell = None;

        // We always replay the output cache,
        // since it might contain future-incompat-report messages
        let show_diagnostics = unit.show_warnings(build_runner.bcx.gctx)
            && !build_runner.deferred_dev_deps.already_reported(unit);

        let format = build_runner.bcx.build_config.message_format;

        OutputOptions {
            format,
            cache_cell,
            show_diagnostics,
            warnings_seen: 0,
            errors_seen: 0,
        }
    }
}

/// Cloned and sendable context about the manifest file.
///
/// Sometimes we enrich rustc's errors with some locations in the manifest file; this
/// contains a `Send`-able copy of the manifest information that we need for the
/// enriched errors.
struct ManifestErrorContext {
    /// The path to the manifest, also used by machine-readable compiler messages.
    path: PathBuf,
    /// Source information available for annotating compiler diagnostics.
    annotation: Option<ManifestDiagnosticContext>,
}

/// Retained manifest source and dependency information for diagnostic annotations.
struct ManifestDiagnosticContext {
    /// The locations of various spans within the manifest.
    spans: Arc<crate::workspace::manifest::ManifestDocument>,
    /// The raw manifest contents.
    contents: String,
    /// A lookup for all the unambiguous renamings, mapping from the original package
    /// name to the renamed one.
    rename_table: HashMap<InternedString, InternedString>,
    /// A list of targets we're compiling for, to determine which of the `[target.<something>.dependencies]`
    /// tables might be of interest.
    requested_kinds: Vec<CompileKind>,
    /// A list of all the collections of cfg values, one collection for each target, to determine
    /// which of the `[target.'cfg(...)'.dependencies]` tables might be of interest.
    cfgs: Vec<Vec<Cfg>>,
    host_name: InternedString,
    /// Cargo's working directory (for printing out a more friendly manifest path).
    cwd: PathBuf,
    /// Terminal width for formatting diagnostics.
    term_width: usize,
}

fn on_stdout_line(
    state: &JobState<'_, '_>,
    line: &str,
    _package_id: PackageId,
    _target: &Target,
) -> CargoResult<()> {
    state.stdout(line.to_string())?;
    Ok(())
}

fn on_stderr_line(
    state: &JobState<'_, '_>,
    line: &str,
    package_id: PackageId,
    manifest: &ManifestErrorContext,
    target: &Target,
    options: &mut OutputOptions,
) -> CargoResult<()> {
    if on_stderr_line_inner(state, line, package_id, manifest, target, options)? {
        // Check if caching is enabled.
        if let Some((path, cell)) = &mut options.cache_cell {
            // Cache the output, which will be replayed later when Fresh.
            let f = cell.try_borrow_mut_with(|| paths::create(path))?;
            debug_assert!(!line.contains('\n'));
            f.write_all(line.as_bytes())?;
            f.write_all(&[b'\n'])?;
        }
    }
    Ok(())
}

/// rustc emits this notification even for units with no unused externs. It is
/// also replayed on fresh builds. Recognize only the complete, unambiguous
/// envelope so that all other messages retain the usual dispatch order (and
/// malformed usage proofs still take the usual invalidation path).
fn rustc_unused_externs(line: &str) -> Option<std::collections::BTreeSet<InternedString>> {
    let names = line
        .strip_prefix(
            r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":"#,
        )?
        .strip_suffix('}')?;
    serde_json::from_str(names).ok()
}

/// Returns true if the line should be cached.
fn on_stderr_line_inner(
    state: &JobState<'_, '_>,
    line: &str,
    package_id: PackageId,
    manifest: &ManifestErrorContext,
    target: &Target,
    options: &mut OutputOptions,
) -> CargoResult<bool> {
    // We primarily want to use this function to process JSON messages from
    // rustc. The compiler should always print one JSON message per line, and
    // otherwise it may have other output intermingled (think RUST_LOG or
    // something like that), so skip over everything that doesn't look like a
    // JSON message.
    if !line.starts_with('{') {
        state.stderr(line.to_string())?;
        return Ok(true);
    }

    if let Some(names) = rustc_unused_externs(line) {
        trace!("obtained unused externs list from rustc: {names:?}");
        state.unused_externs(names);
        return Ok(true);
    }

    let mut compiler_message: Box<serde_json::value::RawValue> = match serde_json::from_str(line) {
        Ok(msg) => msg,

        // If the compiler produced a line that started with `{` but it wasn't
        // valid JSON, maybe it wasn't JSON in the first place! Forward it along
        // to stderr.
        Err(e) => {
            debug!("failed to parse json: {:?}", e);
            state.stderr(line.to_string())?;
            return Ok(true);
        }
    };

    let count_diagnostic = |level, options: &mut OutputOptions| {
        if level == "warning" {
            options.warnings_seen += 1;
        } else if level == "error" {
            options.errors_seen += 1;
        }
    };

    if let Ok(report) = serde_json::from_str::<FutureIncompatReport>(compiler_message.get()) {
        for item in &report.future_incompat_report {
            count_diagnostic(&*item.diagnostic.level, options);
        }
        state.future_incompat_report(report.future_incompat_report);
        return Ok(true);
    }

    let res = serde_json::from_str::<SectionTiming>(compiler_message.get());
    if let Ok(timing_record) = res {
        state.on_section_timing_emitted(timing_record);
        return Ok(false);
    }

    // Returns `true` if the diagnostic was modified.
    let add_pub_in_priv_diagnostic = |diag: &mut String| -> bool {
        let Some(annotation) = &manifest.annotation else {
            return false;
        };
        // We are parsing the compiler diagnostic here, as this information isn't
        // currently exposed elsewhere.
        // At the time of writing this comment, rustc emits two different
        // "exported_private_dependencies" errors:
        //  - type `FromPriv` from private dependency 'priv_dep' in public interface
        //  - struct `FromPriv` from private dependency 'priv_dep' is re-exported
        // This regex matches them both. To see if it needs to be updated, grep the rust
        // source for "EXPORTED_PRIVATE_DEPENDENCIES".
        static PRIV_DEP_REGEX: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("from private dependency '([A-Za-z0-9-_]+)'").unwrap());
        if let Some(crate_name) = PRIV_DEP_REGEX.captures(diag).and_then(|m| m.get(1))
            && let Some(span) = annotation.find_crate_span(crate_name.as_str())
        {
            let rel_path = pathdiff::diff_paths(&manifest.path, &annotation.cwd)
                .unwrap_or_else(|| manifest.path.clone())
                .display()
                .to_string();
            let report = [Group::with_title(Level::NOTE.secondary_title(format!(
                "dependency `{}` declared here",
                crate_name.as_str()
            )))
            .element(
                Snippet::source(&annotation.contents)
                    .path(rel_path)
                    .annotation(AnnotationKind::Context.span(span)),
            )];

            let rendered = Renderer::styled()
                .term_width(annotation.term_width)
                .render(&report);
            diag.push_str(&rendered);
            diag.push('\n');
            return true;
        }
        false
    };

    // Depending on what we're emitting from Cargo itself, we figure out what to
    // do with this JSON message.
    match options.format {
        // In the "human" output formats (human/short) or if diagnostic messages
        // from rustc aren't being included in the output of Cargo's JSON
        // messages then we extract the diagnostic (if present) here and handle
        // it ourselves.
        MessageFormat::Human
        | MessageFormat::Short
        | MessageFormat::Json {
            render_diagnostics: true,
            ..
        } => {
            #[derive(serde::Deserialize)]
            struct CompilerMessage<'a> {
                // `rendered` contains escape sequences, which can't be
                // zero-copy deserialized by serde_json.
                // See https://github.com/serde-rs/json/issues/742
                rendered: String,
                #[serde(borrow)]
                message: Cow<'a, str>,
                #[serde(borrow)]
                level: Cow<'a, str>,
                children: Vec<PartialDiagnostic>,
                code: Option<DiagnosticCode>,
            }

            // A partial rustfix::diagnostics::Diagnostic. We deserialize only a
            // subset of the fields because rustc's output can be extremely
            // deeply nested JSON in pathological cases involving macro
            // expansion. Rustfix's Diagnostic struct is recursive containing a
            // field `children: Vec<Self>`, and it can cause deserialization to
            // hit serde_json's default recursion limit, or overflow the stack
            // if we turn that off. Cargo only cares about the 1 field listed
            // here.
            #[derive(serde::Deserialize)]
            struct PartialDiagnostic {
                spans: Vec<PartialDiagnosticSpan>,
            }

            // A partial rustfix::diagnostics::DiagnosticSpan.
            #[derive(serde::Deserialize)]
            struct PartialDiagnosticSpan {
                suggestion_applicability: Option<Applicability>,
            }

            #[derive(serde::Deserialize)]
            struct DiagnosticCode {
                code: String,
            }

            if let Ok(mut msg) = serde_json::from_str::<CompilerMessage<'_>>(compiler_message.get())
            {
                if msg.message.starts_with("aborting due to")
                    || msg.message.ends_with("warning emitted")
                    || msg.message.ends_with("warnings emitted")
                {
                    // Skip this line; we'll print our own summary at the end.
                    return Ok(true);
                }
                // state.stderr will add a newline
                if msg.rendered.ends_with('\n') {
                    msg.rendered.pop();
                }
                let mut rendered = msg.rendered;
                if options.show_diagnostics {
                    let machine_applicable: bool = msg
                        .children
                        .iter()
                        .map(|child| {
                            child
                                .spans
                                .iter()
                                .filter_map(|span| span.suggestion_applicability)
                                .any(|app| app == Applicability::MachineApplicable)
                        })
                        .any(|b| b);
                    count_diagnostic(&msg.level, options);
                    if msg
                        .code
                        .as_ref()
                        .is_some_and(|c| c.code == "exported_private_dependencies")
                        && options.format != MessageFormat::Short
                    {
                        add_pub_in_priv_diagnostic(&mut rendered);
                    }
                    let lint = msg.code.is_some();
                    state.emit_diag(&msg.level, rendered, lint, machine_applicable)?;
                }
                return Ok(true);
            }
        }

        MessageFormat::Json { ansi, .. } => {
            #[derive(serde::Deserialize, serde::Serialize)]
            struct CompilerMessage<'a> {
                rendered: String,
                #[serde(flatten, borrow)]
                other: std::collections::BTreeMap<Cow<'a, str>, serde_json::Value>,
                code: Option<DiagnosticCode<'a>>,
            }

            #[derive(serde::Deserialize, serde::Serialize)]
            struct DiagnosticCode<'a> {
                code: String,
                #[serde(flatten, borrow)]
                other: std::collections::BTreeMap<Cow<'a, str>, serde_json::Value>,
            }

            if let Ok(mut error) =
                serde_json::from_str::<CompilerMessage<'_>>(compiler_message.get())
            {
                let modified_diag = if error
                    .code
                    .as_ref()
                    .is_some_and(|c| c.code == "exported_private_dependencies")
                {
                    add_pub_in_priv_diagnostic(&mut error.rendered)
                } else {
                    false
                };

                // Remove color information from the rendered string if color is not
                // enabled. Cargo always asks for ANSI colors from rustc. This allows
                // cached replay to enable/disable colors without re-invoking rustc.
                if !ansi {
                    error.rendered = anstream::adapter::strip_str(&error.rendered).to_string();
                }
                if !ansi || modified_diag {
                    let new_line = serde_json::to_string(&error)?;
                    compiler_message = serde_json::value::RawValue::from_string(new_line)?;
                }
            }
        }
    }

    // We always tell rustc to emit messages about artifacts being produced.
    // These messages feed into pipelined compilation, as well as timing
    // information.
    //
    // Look for a matching directive and inform Cargo internally that a
    // metadata file has been produced.
    #[derive(serde::Deserialize)]
    struct ArtifactNotification<'a> {
        #[serde(borrow)]
        artifact: Cow<'a, str>,
        public_api_hash: Option<serde_json::Value>,
    }

    #[derive(serde::Deserialize)]
    struct PublicApiHashNotification {
        version: u32,
        value: String,
    }

    if let Ok(artifact) = serde_json::from_str::<ArtifactNotification<'_>>(compiler_message.get()) {
        trace!("found directive from rustc: `{}`", artifact.artifact);
        if artifact.artifact.ends_with(".rmeta") {
            if let Some(public_api_hash) = artifact.public_api_hash {
                if let Ok(public_api_hash) =
                    serde_json::from_value::<PublicApiHashNotification>(public_api_hash)
                    && let Some(public_api_hash) =
                        PublicApiHash::new(public_api_hash.version, &public_api_hash.value)
                {
                    state.public_api_hash_produced(public_api_hash);
                } else {
                    state.invalid_public_api_hash();
                    debug!(
                        "rustc reported invalid public API hash for `{}`; disabling early cutoff",
                        artifact.artifact
                    );
                }
            }
            debug!("looks like metadata finished early!");
            state.rmeta_produced();
        }
        return Ok(false);
    }

    #[derive(serde::Deserialize)]
    struct CompilerNotification<'a> {
        #[serde(rename = "$message_type")]
        message_type: &'a str,
    }

    #[derive(serde::Deserialize)]
    struct UnusedExterns {
        unused_extern_names: std::collections::BTreeSet<InternedString>,
    }
    if let Ok(notification) =
        serde_json::from_str::<CompilerNotification<'_>>(compiler_message.get())
        && notification.message_type == "unused_extern"
    {
        match serde_json::from_str::<UnusedExterns>(compiler_message.get()) {
            Ok(unused_externs) => {
                trace!(
                    "obtained unused externs list from rustc: `{:?}`",
                    unused_externs.unused_extern_names
                );
                state.unused_externs(unused_externs.unused_extern_names);
            }
            Err(error) => {
                debug!("rustc reported malformed unused externs; disabling reuse: {error}");
                state.invalid_unused_externs();
            }
        }
        return Ok(true);
    }

    // And failing all that above we should have a legitimate JSON diagnostic
    // from the compiler, so wrap it in an external Cargo JSON message
    // indicating which package it came from and then emit it.

    if !options.show_diagnostics {
        return Ok(true);
    }

    #[derive(serde::Deserialize)]
    struct CompilerMessage<'a> {
        #[serde(borrow)]
        message: Cow<'a, str>,
        #[serde(borrow)]
        level: Cow<'a, str>,
    }

    if let Ok(msg) = serde_json::from_str::<CompilerMessage<'_>>(compiler_message.get()) {
        if msg.message.starts_with("aborting due to")
            || msg.message.ends_with("warning emitted")
            || msg.message.ends_with("warnings emitted")
        {
            // Skip this line; we'll print our own summary at the end.
            return Ok(true);
        }
        count_diagnostic(&msg.level, options);
    }

    let msg = machine_message::FromCompiler {
        package_id: package_id.to_spec(),
        manifest_path: &manifest.path,
        target,
        message: compiler_message,
    }
    .to_json_string();

    // Switch json lines from rustc/rustdoc that appear on stderr to stdout
    // instead. We want the stdout of Cargo to always be machine parseable as
    // stderr has our colorized human-readable messages.
    state.stdout(msg)?;
    Ok(true)
}

impl ManifestErrorContext {
    fn new(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> ManifestErrorContext {
        ManifestErrorContext {
            path: unit.pkg.manifest_path().to_owned(),
            annotation: ManifestDiagnosticContext::new(build_runner, unit),
        }
    }
}

impl ManifestDiagnosticContext {
    /// Skips annotation-only allocations when source spans or contents are unavailable.
    fn new(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let spans = unit.pkg.manifest().diagnostic_document()?;
        let contents = unit.pkg.manifest().contents()?;
        let mut duplicates = HashSet::default();
        let mut rename_table = HashMap::default();

        for dep in build_runner.unit_deps(unit) {
            let unrenamed_id = dep.unit.pkg.package_id().name();
            if duplicates.contains(&unrenamed_id) {
                continue;
            }
            match rename_table.entry(unrenamed_id) {
                std::collections::hash_map::Entry::Occupied(occ) => {
                    occ.remove_entry();
                    duplicates.insert(unrenamed_id);
                }
                std::collections::hash_map::Entry::Vacant(vac) => {
                    vac.insert(dep.extern_crate_name);
                }
            }
        }

        let bcx = build_runner.bcx;
        Some(Self {
            spans,
            contents: contents.to_owned(),
            requested_kinds: bcx.target_data.requested_kinds().to_owned(),
            host_name: bcx.rustc().host,
            rename_table,
            cwd: path_args(build_runner.bcx.ws, unit).1,
            cfgs: bcx
                .target_data
                .requested_kinds()
                .iter()
                .map(|k| bcx.target_data.cfg(*k).to_owned())
                .collect(),
            term_width: bcx
                .gctx
                .shell()
                .err_width()
                .diagnostic_terminal_width()
                .unwrap_or(cargo_util_terminal::report::renderer::DEFAULT_TERM_WIDTH),
        })
    }

    fn requested_target_names(&self) -> impl Iterator<Item = &str> {
        self.requested_kinds.iter().map(|kind| match kind {
            CompileKind::Host => &self.host_name,
            CompileKind::Target(target) => target.short_name(),
        })
    }

    /// Find a span for the dependency that specifies this unrenamed crate, if it's unique.
    ///
    /// rustc diagnostics (at least for public-in-private) mention the un-renamed
    /// crate: if you have `foo = { package = "bar" }`, the rustc diagnostic will
    /// say "bar".
    ///
    /// This function does its best to find a span for "bar", but it could fail if
    /// there are multiple candidates:
    ///
    /// ```toml
    /// foo = { package = "bar" }
    /// baz = { path = "../bar", package = "bar" }
    /// ```
    fn find_crate_span(&self, unrenamed: &str) -> Option<Range<usize>> {
        let orig_name = self.rename_table.get(unrenamed)?.as_str();
        let spans = self.spans.get();

        if let Some((k, v)) = get_key_value(&spans, &["dependencies", orig_name]) {
            // We make some effort to find the unrenamed text: in
            //
            // ```
            // foo = { package = "bar" }
            // ```
            //
            // we try to find the "bar", but fall back to "foo" if we can't (which might
            // happen if the renaming took place in the workspace, for example).
            if let Some(package) = v.get_ref().as_table().and_then(|t| t.get("package")) {
                return Some(package.span());
            } else {
                return Some(k.span());
            }
        }

        // The dependency could also be in a target-specific table, like
        // [target.x86_64-unknown-linux-gnu.dependencies] or
        // [target.'cfg(something)'.dependencies]. We filter out target tables
        // that don't match a requested target or a requested cfg.
        if let Some(target) = spans
            .as_ref()
            .get("target")
            .and_then(|t| t.as_ref().as_table())
        {
            for (platform, platform_table) in target.iter() {
                match platform.as_ref().parse::<Platform>() {
                    Ok(Platform::Name(name)) => {
                        if !self.requested_target_names().any(|n| n == name) {
                            continue;
                        }
                    }
                    Ok(Platform::Cfg(cfg_expr)) => {
                        if !self.cfgs.iter().any(|cfgs| cfg_expr.matches(cfgs)) {
                            continue;
                        }
                    }
                    Err(_) => continue,
                }

                let Some(platform_table) = platform_table.as_ref().as_table() else {
                    continue;
                };

                if let Some(deps) = platform_table
                    .get("dependencies")
                    .and_then(|d| d.as_ref().as_table())
                {
                    if let Some((k, v)) = deps.get_key_value(orig_name) {
                        if let Some(package) = v.get_ref().as_table().and_then(|t| t.get("package"))
                        {
                            return Some(package.span());
                        } else {
                            return Some(k.span());
                        }
                    }
                }
            }
        }
        None
    }
}

/// Creates a unit of work that replays the cached compiler message.
///
/// Usually used when a job is fresh and doesn't need to recompile.
fn replay_output_cache(
    package_id: PackageId,
    manifest: ManifestErrorContext,
    target: &Target,
    path: PathBuf,
    mut output_options: OutputOptions,
) -> Work {
    let target = target.clone();
    Work::new(move |state| {
        replay_output_cache_inner(
            state,
            package_id,
            &manifest,
            &target,
            &path,
            &mut output_options,
        )
    })
}

fn replay_output_cache_inner(
    state: &JobState<'_, '_>,
    package_id: PackageId,
    manifest: &ManifestErrorContext,
    target: &Target,
    path: &Path,
    output_options: &mut OutputOptions,
) -> CargoResult<()> {
    if !path.exists() {
        // No cached output, probably didn't emit anything.
        return Ok(());
    }
    // We sometimes have gigabytes of output from the compiler, so avoid
    // loading it all into memory at once, as that can cause OOM where
    // otherwise there would be none.
    let file = paths::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    loop {
        let length = reader.read_line(&mut line)?;
        if length == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\n', '\r'][..]);
        on_stderr_line(state, trimmed, package_id, manifest, target, output_options)?;
        line.clear();
    }
    Ok(())
}

/// Provides a package name with descriptive target information,
/// e.g., '`foo` (bin "bar" test)', '`foo` (lib doctest)'.
fn descriptive_pkg_name(name: &str, target: &Target, mode: &CompileMode) -> String {
    let desc_name = target.description_named();
    let mode = if mode.is_rustc_test() && !(target.is_test() || target.is_bench()) {
        " test"
    } else if mode.is_doc_test() {
        " doctest"
    } else if mode.is_doc() {
        " doc"
    } else {
        ""
    };
    format!("`{name}` ({desc_name}{mode})")
}

/// Applies environment variables from config `[env]` to [`ProcessBuilder`].
pub(crate) fn apply_env_config(
    gctx: &crate::GlobalContext,
    cmd: &mut ProcessBuilder,
) -> CargoResult<()> {
    for (key, value) in gctx.env_config()?.iter() {
        // never override a value that has already been set by cargo
        if cmd.get_envs().contains_key(key) {
            continue;
        }
        cmd.env(key, value);
    }
    Ok(())
}

/// Checks if there are some scrape units waiting to be processed.
fn should_include_scrape_units(bcx: &BuildContext<'_, '_>, unit: &Unit) -> bool {
    unit.mode.is_doc() && bcx.scrape_units.len() > 0 && bcx.ws.unit_needs_doc_scrape(unit)
}

/// Gets the file path of function call information output from `rustdoc`.
fn scrape_output_path(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<PathBuf> {
    assert!(unit.mode.is_doc() || unit.mode.is_doc_scrape());
    build_runner
        .outputs(unit)
        .map(|outputs| outputs[0].path.clone())
}

/// Identifies the unit whose HTML currently occupies the shared crate directory.
fn rustdoc_output_marker(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<PathBuf> {
    if !unit.mode.is_doc() || build_runner.bcx.build_config.intent.wants_doc_json_output() {
        return None;
    }
    let files = build_runner.files();
    let owner = crate::util::short_hash(&files.fingerprint_file_path(unit, ""));
    Some(
        files
            .output_dir(unit)
            .join(unit.target.crate_name())
            .join(format!(".ohm-doc-{owner}")),
    )
}

/// Gets the dep-info file emitted by rustdoc.
fn rustdoc_dep_info_loc(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> PathBuf {
    let mut loc = build_runner.files().fingerprint_file_path(unit, "");
    loc.set_extension("d");
    loc
}

#[test]
fn unused_extern_fast_path_requires_the_entire_report() {
    let report = |names: &str| {
        rustc_unused_externs(&format!(
            r#"{{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":{names}}}"#
        ))
    };
    assert!(report("[]").unwrap().is_empty());
    assert_eq!(
        report(r#"["dep","dep"]"#).unwrap(),
        [InternedString::new("dep")].into()
    );
    for invalid in [
        "null",
        "[",
        "[true]",
        r#"[],"unused_extern_names":["dep"]"#,
        r#"[],"artifact":"output.rmeta""#,
    ] {
        assert!(report(invalid).is_none());
    }
    assert!(rustc_unused_externs(r#"{"$message_type":"diagnostic"}"#).is_none());
}

#[cfg(test)]
mod relink_cache_tests {
    use super::*;

    fn manifest_json() -> CargoResult<Vec<u8>> {
        let manifest = RelinkCacheManifest {
            version: RELINK_CACHE_VERSION,
            extern_paths_hash: Some(17),
            rlink: RelinkCacheFile {
                path: PathBuf::from("quoted-\"-雪.rlink"),
                blake3: "hash".to_owned(),
            },
            executable: RelinkCacheObject {
                path: PathBuf::from("app"),
                len: 42,
                modified_nanos: u64::MAX,
            },
            objects: Vec::new(),
            unused_extern_names: Some(vec!["unused".to_owned()]),
        };
        let input_checksum = manifest.input_checksum();
        Ok(serde_json::to_vec(&CheckedRelinkManifest {
            input_checksum,
            proof_checksum: crate::util::hash_u64((input_checksum, &manifest.unused_extern_names)),
            manifest,
        })?)
    }

    #[test]
    fn relink_manifest_json_matches_streaming_at_size_boundaries() -> CargoResult<()> {
        let original = manifest_json()?;
        let expected: serde_json::Value = serde_json::from_slice(&original)?;
        for size in [
            original.len(),
            RELINK_MANIFEST_SLICE_LIMIT as usize,
            RELINK_MANIFEST_SLICE_LIMIT as usize + 1,
        ] {
            let mut bytes = original.clone();
            bytes.resize(size, b' ');
            // Include unknown, accurate, stale-short and stale-long file sizes.
            for len in [
                None,
                Some(size as u64),
                Some(1),
                Some(size as u64 - 1),
                Some(size as u64 + 1),
            ] {
                let actual = read_relink_manifest_json(std::io::Cursor::new(&bytes), len).unwrap();
                let streaming: CheckedRelinkManifest =
                    serde_json::from_reader(BufReader::new(bytes.as_slice()))?;
                assert_eq!(serde_json::to_value(actual)?, expected);
                assert_eq!(serde_json::to_value(streaming)?, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn relink_manifest_json_rejects_truncation_trailing_and_invalid_data() -> CargoResult<()> {
        let original = manifest_json()?;
        let mut wrong_type: serde_json::Value = serde_json::from_slice(&original)?;
        wrong_type["version"] = serde_json::json!("not an integer");
        let mut large_trailing = original.clone();
        large_trailing.resize(RELINK_MANIFEST_SLICE_LIMIT as usize + 1, b' ');
        large_trailing.extend_from_slice(b"false");
        let invalid = [
            Vec::new(),
            original[..original.len() - 1].to_vec(),
            [original.as_slice(), b"{}"].concat(),
            [original.as_slice(), b"\0"].concat(),
            serde_json::to_vec(&wrong_type)?,
            large_trailing,
        ];
        for bytes in invalid {
            for len in [None, Some(bytes.len() as u64), Some(original.len() as u64)] {
                assert!(read_relink_manifest_json(std::io::Cursor::new(&bytes), len).is_none());
                assert!(
                    serde_json::from_reader::<_, CheckedRelinkManifest>(BufReader::new(
                        bytes.as_slice()
                    ))
                    .is_err()
                );
            }
        }
        Ok(())
    }

    fn assert_manifest_decoder_parity(bytes: &[u8], accepted: bool) -> CargoResult<()> {
        let expected = serde_json::from_slice::<CheckedRelinkManifest>(bytes)
            .ok()
            .map(|value| serde_json::to_vec(&value))
            .transpose()?;
        assert_eq!(expected.is_some(), accepted);
        for len in [
            None,
            Some(bytes.len() as u64),
            Some(1),
            Some(bytes.len() as u64 + 1),
        ] {
            let actual = read_relink_manifest_json(std::io::Cursor::new(bytes), len)
                .map(|value| serde_json::to_vec(&value))
                .transpose()?;
            assert_eq!(actual, expected);
        }
        Ok(())
    }

    #[test]
    fn relink_manifest_json_preserves_field_and_sequence_behavior() -> CargoResult<()> {
        let original = manifest_json()?;
        let mut value: serde_json::Value = serde_json::from_slice(&original)?;
        value["objects"] = serde_json::json!([{"path": "object.o", "blake3": "hash"}]);
        let bytes = serde_json::to_vec(&value)?;
        assert_manifest_decoder_parity(&bytes, true)?;
        assert_manifest_decoder_parity(&[b" \n\t\r".as_slice(), &bytes].concat(), true)?;

        for field in [
            "input_checksum",
            "proof_checksum",
            "version",
            "rlink",
            "executable",
            "objects",
        ] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert_manifest_decoder_parity(&serde_json::to_vec(&missing)?, false)?;
        }
        for (field, contents) in value.as_object().unwrap() {
            let duplicate = format!("{{{}:{},", serde_json::to_string(field)?, contents);
            assert_manifest_decoder_parity(&[duplicate.as_bytes(), &bytes[1..]].concat(), false)?;
        }

        let mut optional = value.clone();
        optional
            .as_object_mut()
            .unwrap()
            .remove("unused_extern_names");
        assert_manifest_decoder_parity(&serde_json::to_vec(&optional)?, true)?;
        optional["unused_extern_names"] = serde_json::Value::Null;
        assert_manifest_decoder_parity(&serde_json::to_vec(&optional)?, true)?;
        let duplicate_null = b"{\"unused_extern_names\":null,";
        assert_manifest_decoder_parity(&[duplicate_null.as_slice(), &bytes[1..]].concat(), false)?;

        let mut sequences = value.clone();
        sequences["rlink"] = serde_json::json!(["recipe.rlink", "hash"]);
        sequences["executable"] = serde_json::json!(["app", 42, u64::MAX]);
        sequences["objects"] = serde_json::json!([["object.o", "hash"]]);
        assert_manifest_decoder_parity(&serde_json::to_vec(&sequences)?, true)?;
        let root_sequence = serde_json::json!([
            value["input_checksum"],
            value["proof_checksum"],
            value["version"],
            value["rlink"],
            value["executable"],
            value["objects"],
            value["unused_extern_names"]
        ]);
        assert_manifest_decoder_parity(&serde_json::to_vec(&root_sequence)?, false)?;
        sequences["rlink"] = serde_json::json!(["recipe.rlink", "hash", "extra"]);
        assert_manifest_decoder_parity(&serde_json::to_vec(&sequences)?, false)?;
        Ok(())
    }

    #[test]
    fn relink_manifest_json_preserves_unknown_value_validation() -> CargoResult<()> {
        let mut value: serde_json::Value = serde_json::from_slice(&manifest_json()?)?;
        value["objects"] = serde_json::json!([{"path": "object.o", "blake3": "hash"}]);
        let original = serde_json::to_string(&value)?;
        let deep = format!("{}0{}", "[".repeat(130), "]".repeat(130));
        for (unknown, accepted) in [
            ("{\"nested\":[null,true,1.5,\"text\"]}", true),
            ("1e400", false),
            ("\"\\ud800\"", false),
            (deep.as_str(), false),
        ] {
            for prefix in ["{", "\"rlink\":{", "\"executable\":{", "\"objects\":[{"] {
                let replacement = format!("{prefix}\"future\":{unknown},");
                let bytes = original.replacen(prefix, &replacement, 1);
                assert_manifest_decoder_parity(bytes.as_bytes(), accepted)?;
            }
        }
        let duplicate_unknown = format!("{{\"future\":1,\"future\":null,{}", &original[1..]);
        assert_manifest_decoder_parity(duplicate_unknown.as_bytes(), true)?;
        let invalid_utf8 = [
            b"{\"future\":\"\xff\",".as_slice(),
            &original.as_bytes()[1..],
        ]
        .concat();
        assert_manifest_decoder_parity(&invalid_utf8, false)?;
        Ok(())
    }

    #[test]
    fn relink_manifest_json_keeps_checksum_failures_distinct() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let cache = RelinkCachePaths::new(dir.path().join("app"));
        let original = manifest_json()?;
        fs::write(&cache.manifest, &original)?;
        assert!(cache.read_manifest().unwrap().unused_extern_names.is_some());

        let mut value: serde_json::Value = serde_json::from_slice(&original)?;
        value["input_checksum"] = serde_json::json!(value["input_checksum"].as_u64().unwrap() ^ 1);
        fs::write(&cache.manifest, serde_json::to_vec(&value)?)?;
        assert!(cache.read_manifest().is_none());

        let mut value: serde_json::Value = serde_json::from_slice(&original)?;
        value["proof_checksum"] = serde_json::json!(value["proof_checksum"].as_u64().unwrap() ^ 1);
        fs::write(&cache.manifest, serde_json::to_vec(&value)?)?;
        assert!(cache.read_manifest().unwrap().unused_extern_names.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn relink_manifest_reads_and_writes_do_not_follow_a_final_symlink() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let cache = RelinkCachePaths::new(dir.path().join("app"));
        let target = dir.path().join("manifest.json");
        let original = manifest_json()?;
        fs::write(&target, &original)?;
        std::os::unix::fs::symlink(&target, &cache.manifest)?;
        assert!(cache.read_manifest().is_none());

        let mut manifest = serde_json::from_slice::<CheckedRelinkManifest>(&original)?.manifest;
        manifest.unused_extern_names = None;
        cache.write_manifest(manifest)?;
        assert_eq!(fs::read(target)?, original);
        assert!(cache.read_manifest().unwrap().unused_extern_names.is_none());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn retargeting_an_extern_invalidates_the_relink_manifest() -> CargoResult<()> {
        use std::os::unix::fs::symlink;

        let dir = crate::util::text_path_tempdir();
        let cache = RelinkCachePaths::new(dir.path().join("app"));
        fs::create_dir(&cache.objects)?;
        fs::write(cache.objects.join("a.o"), b"codegen")?;
        fs::write(&cache.rlink, b"recipe")?;
        fs::write(&cache.executable, b"exe")?;
        fs::write(dir.path().join("old"), b"library")?;
        fs::write(dir.path().join("new"), b"library")?;
        let alias = dir.path().join("libdep.rlib");
        for args in [
            &["--extern", "dep=libdep.rlib"][..],
            &["--extern=dep=libdep.rlib"],
        ] {
            symlink("old", &alias)?;
            let mut rustc = ProcessBuilder::new("rustc");
            rustc.cwd(dir.path()).args(args);
            let hash = || relink_extern_paths_hash(&rustc);
            cache.initialize(hash(), None)?;
            assert!(cache.is_valid(hash()));
            fs::remove_file(&alias)?;
            symlink("new", &alias)?;
            assert!(!cache.is_valid(hash()));
            fs::remove_file(&alias)?;
        }
        Ok(())
    }

    #[test]
    fn relink_hashes_complete_files_across_buffer_boundaries() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("object.o");
        for size in [0, 1, 65535, 65536, 65537, 150000] {
            let mut data = vec![42; size];
            fs::write(&path, &data)?;
            let expected = cached_file(path.clone())?;
            assert_eq!(expected.blake3, blake3::hash(&data).to_hex().as_str());
            if let Some(last) = data.last_mut() {
                *last ^= 1;
                fs::write(&path, &data)?;
                assert!(!super::file_matches(&expected));
            }
        }
        Ok(())
    }

    #[test]
    fn relink_objects_keep_path_order() -> CargoResult<()> {
        let dir = crate::util::text_path_tempdir();
        let cache = RelinkCachePaths::new(dir.path().join("app"));
        fs::create_dir(&cache.objects)?;
        fs::write(&cache.rlink, b"recipe")?;
        fs::write(&cache.executable, b"exe")?;
        let mut paths = vec![];
        for name in ["z.obj", "b.o", "b.o.o", "Δ.o", "a-1.o"] {
            let path = cache.objects.join(name);
            fs::write(&path, name)?;
            paths.push(path);
        }
        paths.sort();
        cache.initialize(Some(1), None)?;
        let objects = cache.read_manifest().unwrap().objects;
        assert!(objects.iter().map(|object| &object.path).eq(&paths));
        assert!(cache.is_valid(Some(1)));
        Ok(())
    }

    #[test]
    fn incomplete_object_list_invalidates_relink_manifest() -> CargoResult<()> {
        let dir = crate::util::text_path_tempdir();
        let cache = RelinkCachePaths::new(dir.path().join("app"));
        fs::create_dir(&cache.objects)?;
        fs::write(&cache.rlink, b"recipe")?;
        fs::write(&cache.executable, b"exe")?;
        for name in ["a.o", "b.o"] {
            fs::write(cache.objects.join(name), b"codegen")?;
        }
        let hash = relink_extern_paths_hash(&ProcessBuilder::new("rustc"));
        cache.initialize(hash, None)?;
        assert!(cache.is_valid(hash));

        let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(&cache.manifest)?)?;
        manifest["objects"].as_array_mut().unwrap().pop();
        fs::write(&cache.manifest, serde_json::to_vec(&manifest)?)?;
        fs::remove_file(cache.objects.join("b.o"))?;
        assert!(!cache.is_valid(hash));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cache_fifos_do_not_wait_for_a_writer() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("out");
        std::os::unix::fs::symlink(dir.path(), &output)?;
        let cache = RelinkCachePaths::new(output.join("app"));
        fs::write(&cache.rlink, b"recipe")?;
        cached_file(cache.rlink.clone())?;
        fs::remove_file(&cache.rlink)?;
        let public_hash = dir.path().join("lib-dep.public-api-hash");
        assert!(
            std::process::Command::new("mkfifo")
                .args([&cache.manifest, &cache.rlink, &public_hash])
                .status()?
                .success()
        );

        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let misses = fingerprint::read_public_api_hash(&public_hash).is_none()
                && cache.read_manifest().is_none()
                && cached_file(cache.rlink.clone()).is_err();
            let cleared =
                cache.invalidate().is_ok() && !cache.rlink.exists() && !cache.manifest.exists();
            send.send(misses && cleared).unwrap();
        });
        assert!(receive.recv_timeout(std::time::Duration::from_secs(5))?);
        Ok(())
    }
}
