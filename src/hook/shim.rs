//! The hook shims git runs, in `<common dir>/hooks/` (or `core.hooksPath`):
//! short `sh` scripts that `exec` the program with the repository's constants
//! set.
//!
//! A failing `reference-transaction` hook aborts git's transaction in the
//! `preparing` and `prepared` states, so its shim runs the program only in the
//! committed state, where its exit status is ignored, and every shim exits 0
//! when the program is gone, as after a Nix garbage collection.

use std::path::Path;

use super::{COMMITTED, HookKind};
use crate::model::ids::CommandName;
use crate::names::{PROGRAM, Variable};

/// The comment line every hook file this program installs carries, so
/// `hook install` and `hook uninstall` touch only their own files.
pub fn marker() -> String {
    format!("# {PROGRAM} hook; do not edit")
}

/// Whether `bytes` is a hook file this program installed.
pub fn is_ours(bytes: &[u8]) -> bool {
    let expected = marker();
    std::str::from_utf8(bytes)
        .ok()
        .is_some_and(|text| text.lines().any(|line| line == expected))
}

/// `text` as one `sh` word, in single quotes.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The shim for `kind`, which runs `program` and appends to `log`. For
/// `reference-transaction`, it also passes `default_ref` to trigger the sweep;
/// an empty `default_ref` starts none.
pub fn shim_for(kind: HookKind, program: &Path, log: &Path, default_ref: &str) -> String {
    let marker = marker();
    let program = quoted(&program.to_string_lossy());
    let log = quoted(&log.to_string_lossy());
    match kind {
        HookKind::ReferenceTransaction => format!(
            "#!/bin/sh\n\
             {marker}\n\
             [ \"$1\" = {COMMITTED} ] && [ -x {program} ] || exit 0\n\
             {}={log} {}={} exec {program} {} \"$@\"\n",
            Variable::Log.name(),
            Variable::DefaultRef.name(),
            quoted(default_ref),
            CommandName::Hook.as_str(),
        ),
        HookKind::PostCheckout => format!(
            "#!/bin/sh\n\
             {marker}\n\
             [ -x {program} ] || exit 0\n\
             {}={log} exec {program} {} \"$@\"\n",
            Variable::Log.name(),
            CommandName::HookPostCheckout.as_str(),
        ),
        HookKind::PostRewrite => format!(
            "#!/bin/sh\n\
             {marker}\n\
             [ -x {program} ] || exit 0\n\
             {}={log} exec {program} {} \"$@\"\n",
            Variable::Log.name(),
            CommandName::HookPostRewrite.as_str(),
        ),
    }
}

/// The `reference-transaction` hook's text, which runs `program`, appends to
/// `log`, and starts the sweep when `default_ref` moves; an empty
/// `default_ref` starts none.
pub fn shim(program: &Path, log: &Path, default_ref: &str) -> String {
    shim_for(HookKind::ReferenceTransaction, program, log, default_ref)
}
