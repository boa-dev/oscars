//! Build-level contract between `oscars` and `boa_gc`.
//!
//! A feature `boa_gc` names that `oscars` lacks fails Boa at *cargo
//! resolution*, before any type checking. That class of break is invisible to
//! every test in this crate, so it gets its own layer.

use std::path::{Path, PathBuf};

use oscars::collectors::windowed::{GcContext, MutationContext, PersistentRoot, Rootable};

// Binds each `[api]` path of `contract/boa_backend.toml`: a rename fails the
// build.
const _: fn() -> GcContext = GcContext::default;
fn _api_types<R: Rootable>(_: &MutationContext<'_>, _: &PersistentRoot<R>) {}

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is `<root>/oscars`.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate dir has a parent")
        .to_path_buf()
}

/// Extracts a bare TOML array of strings (`name = [ "a", "b" ]`), tolerating
/// multi-line formatting. Deliberately hand-rolled: a contract file is not
/// worth a `toml` dev-dependency, and the format here is fixed.
fn toml_string_array(src: &str, key: &str) -> Vec<String> {
    let start = src
        .find(&format!("{key} = ["))
        .unwrap_or_else(|| panic!("contract file has no `{key}` array"));
    let open = src[start..].find('[').expect("array opens") + start;
    let close = src[open..].find(']').expect("array closes") + open;
    src[open + 1..close]
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn declared_oscars_features() -> Vec<String> {
    let manifest = std::fs::read_to_string(repo_root().join("oscars/Cargo.toml"))
        .expect("read oscars/Cargo.toml");
    let header = manifest
        .find("[features]")
        .expect("oscars manifest has a [features] table");
    let body_start = header
        + manifest[header..]
            .find('\n')
            .expect("[features] header is followed by a newline");
    manifest[body_start..]
        .lines()
        .map(str::trim)
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(name, _)| name.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

fn contract() -> String {
    std::fs::read_to_string(repo_root().join("contract/boa_backend.toml"))
        .expect("read contract/boa_backend.toml")
}

/// Every feature boa_gc depends on today must exist in `oscars`.
#[test]
#[cfg_attr(miri, ignore = "reads the manifests; Miri's isolation rejects `open`")]
fn required_features_are_declared() {
    let declared = declared_oscars_features();
    let missing: Vec<_> = toml_string_array(&contract(), "required")
        .into_iter()
        .filter(|f| !declared.contains(f))
        .collect();

    assert!(
        missing.is_empty(),
        "oscars/Cargo.toml is missing features boa_gc depends on: {missing:?}\n\
         declared: {declared:?}"
    );
}
