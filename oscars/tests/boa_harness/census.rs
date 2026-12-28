//! Escape-hatch census.
//!
//! `523 -> 518 errors` is not progress: errors fall when generic arity is
//! appeased, not when the design works. What actually tracks convergence is
//! the number of places the brand is *bypassed*. This layer counts them and
//! ratchets.
//!
//! Ignored: it reads the boa checkout beside this one, which CI does not
//! have. `mise harness:report` runs it.

use std::path::{Path, PathBuf};

/// Baseline measured on `dev/oscars-gc`. May only ever be lowered. Raising it
/// means a migration step added more places where the brand is bypassed.
///
/// The census scans whatever `../boa` has checked out: against `main` this is
/// 0 (no oscars dependency), against `kevin/branded-handles` 108. Compare like
/// with like.
mod baseline {
    pub const BRAND_BYPASS: usize = 118;
}

fn boa_core() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the checkout has a parent directory");
    let core = root.join("boa/core");
    assert!(
        core.is_dir(),
        "the census needs a boa checkout at {}",
        core.display()
    );
    core
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Counts occurrences of any needle across boa's `core/`, returning
/// `(total, per-file breakdown)` sorted by count descending.
fn count(needles: &[&str]) -> (usize, Vec<(String, usize)>) {
    let core = boa_core();
    let mut files = Vec::new();
    rust_files(&core, &mut files);

    let mut total = 0;
    let mut breakdown = Vec::new();
    for file in files {
        let Ok(src) = std::fs::read_to_string(&file) else {
            continue;
        };
        let n: usize = needles
            .iter()
            .map(|needle| src.matches(needle).count())
            .sum();
        if n > 0 {
            total += n;
            let rel = file
                .strip_prefix(&core)
                .unwrap_or(&file)
                .display()
                .to_string();
            breakdown.push((rel, n));
        }
    }
    breakdown.sort_by_key(|(_, n)| core::cmp::Reverse(*n));
    (total, breakdown)
}

/// The headline metric: every call site that manufactures a context out of
/// nothing, defeating the generative brand.
#[test]
#[ignore = "reads ../boa; run by `mise harness:report`"]
fn brand_bypasses_do_not_increase() {
    let (total, breakdown) = count(&[
        "MutationContext::dummy()",
        "MutationContext::global()",
        "mc::dummy(",
        "mc::global(",
    ]);

    eprintln!(
        "brand bypasses: {total} (baseline {})",
        baseline::BRAND_BYPASS
    );
    for (file, n) in breakdown.iter().take(10) {
        eprintln!("  {n:>4}  {file}");
    }

    assert!(
        total <= baseline::BRAND_BYPASS,
        "brand bypasses rose from {} to {total}. Each one is a place the \
         generative brand is defeated; a migration that adds them is building \
         a more elaborate impersonation, not converging. Lower the baseline \
         when you remove them.",
        baseline::BRAND_BYPASS
    );
}
