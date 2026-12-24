//! [`GcConfig`]: how a `windowed` context is built, and its
//! diagnostic modes.
//!
//! The collectors never read the environment. An embedder builds a config,
//! from [`GcConfig::from_env`] at its edges (a CLI, a test harness) or by
//! hand, and passes it to `GcContext::with_config`.

use core::num::NonZeroUsize;

use rust_alloc::string::String;

use super::membalancer::Tuning;

/// How a context collects and which diagnostics it runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GcConfig {
    /// After marking, check that every edge out of a marked object reaches
    /// a marked object, and after a compaction that every edge reaches a
    /// live one; panics naming the types. Catches a `Trace` impl that
    /// misses a field. Costs a trace of the heap per check.
    /// `OSCARS_VERIFY_HEAP=1`.
    pub verify_heap: bool,
    /// Keep dead or moved objects allocated and stamped, so a stale handle
    /// panics naming the type instead of reading recycled memory.
    pub poison: Poison,
    /// `c`, the heap-limit rule's tuning constant. Read only with `std`:
    /// without a clock the limit is twice the live bytes.
    /// `OSCARS_MEMBALANCER_C=<c>`.
    pub tuning: Tuning,
    /// `windowed`: bytes per slab (`mempool3`); the block heaps size their
    /// blocks themselves.
    /// `OSCARS_PAGE_SIZE=<bytes>`.
    pub page_size: NonZeroUsize,
}

impl Default for GcConfig {
    /// No diagnostics, [`Tuning::DEFAULT`], 64 KiB slabs.
    fn default() -> Self {
        Self {
            verify_heap: false,
            poison: Poison::Off,
            tuning: Tuning::DEFAULT,
            page_size: DEFAULT_PAGE_SIZE,
        }
    }
}

/// 64 KiB, `windowed`'s default slab. Smaller than `mempool3`'s 256 KiB
/// because a slab is only reclaimable when fully empty, and pinned objects
/// can keep a slab from emptying even under compaction.
pub const DEFAULT_PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(65_536).unwrap();

/// What a collection keeps allocated so that stale handles are caught.
/// Leaks by design.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Poison {
    /// Free everything: dead slots are reused.
    #[default]
    Off,
    /// Keep the old copy of every object compaction or evacuation moves,
    /// stamped moved, so a handle never reported to the collector panics on
    /// its next dereference. Swept objects are still freed, so pages empty
    /// and compaction keeps running. `OSCARS_POISON_MOVED=1`.
    Moved,
    /// [`Moved`](Self::Moved), and keep every swept object too, stamped
    /// freed, so a use after free names the dead type.
    /// `OSCARS_POISON_FREED=1`.
    Freed,
}

impl Poison {
    /// Swept objects stay allocated.
    #[must_use]
    pub fn keeps_freed(self) -> bool {
        self == Self::Freed
    }

    /// The old copies of moved objects stay allocated.
    #[must_use]
    pub fn keeps_moved(self) -> bool {
        self != Self::Off
    }
}

/// What requests a collection; see `GcContext::set_collect_trigger`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CollectTrigger {
    /// The collector's own rule: `windowed`'s heap limit.
    #[default]
    CollectorRule,
    /// This many bytes allocated since the last collection. A small value
    /// such as 8192 is a stress run.
    EveryBytes(NonZeroUsize),
    /// Nothing but an explicit request, which separates "collector frees
    /// live data" from "integration bug".
    Never,
}

/// A configuration variable that does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    /// The variable.
    pub var: &'static str,
    /// Its value.
    pub value: String,
    /// What it should have been.
    pub expected: &'static str,
}

impl core::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{}={:?}: expected {}",
            self.var, self.value, self.expected
        )
    }
}

impl core::error::Error for ConfigError {}

impl GcConfig {
    /// The default config with every `OSCARS_*` variable that is set
    /// applied: `OSCARS_VERIFY_HEAP`, `OSCARS_POISON_MOVED`,
    /// `OSCARS_POISON_FREED` (`1` turns each on, `0` leaves it off),
    /// `OSCARS_MEMBALANCER_C=<c>` and `OSCARS_PAGE_SIZE=<bytes>`
    /// (positive). `OSCARS_POISON_FREED` wins over `OSCARS_POISON_MOVED`.
    ///
    /// # Errors
    ///
    /// A [`ConfigError`] naming the first variable whose value does not
    /// parse: a sweep over a knob must not silently run the default.
    #[cfg(any(test, feature = "std"))]
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// [`from_env`](Self::from_env) over `var`, which returns a variable's
    /// value if it is set: for an embedder without `std`, or a test that
    /// must not touch the process environment.
    ///
    /// # Errors
    ///
    /// As [`from_env`](Self::from_env).
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let flag = |name: &'static str, default: bool| match var(name) {
            None => Ok(default),
            Some(v) => match v.as_str() {
                "1" => Ok(true),
                "0" => Ok(false),
                _ => Err(ConfigError {
                    var: name,
                    value: v,
                    expected: "0 or 1",
                }),
            },
        };
        let mut config = Self::default();
        config.verify_heap = flag("OSCARS_VERIFY_HEAP", false)?;
        config.poison = if flag("OSCARS_POISON_FREED", false)? {
            Poison::Freed
        } else if flag("OSCARS_POISON_MOVED", false)? {
            Poison::Moved
        } else {
            Poison::Off
        };
        if let Some(v) = var("OSCARS_MEMBALANCER_C") {
            config.tuning = v
                .parse()
                .ok()
                .and_then(Tuning::new)
                .ok_or_else(|| ConfigError {
                    var: "OSCARS_MEMBALANCER_C",
                    value: v,
                    expected: "a positive, finite number",
                })?;
        }
        if let Some(v) = var("OSCARS_PAGE_SIZE") {
            config.page_size = Self::parse_page_size("OSCARS_PAGE_SIZE", v)?;
        }
        Ok(config)
    }

    /// Parses `value`, read from `var`, as a
    /// [`page_size`](Self::page_size): a positive number of bytes.
    /// [`from_vars`](Self::from_vars) uses it for `OSCARS_PAGE_SIZE`; an
    /// embedder reading its own variable passes that variable's name.
    ///
    /// # Errors
    ///
    /// A [`ConfigError`] naming `var` and `value` if `value` is not a
    /// positive whole number.
    pub fn parse_page_size(var: &'static str, value: String) -> Result<NonZeroUsize, ConfigError> {
        match value.parse() {
            Ok(bytes) => Ok(bytes),
            Err(_) => Err(ConfigError {
                var,
                value,
                expected: "a positive whole number of bytes",
            }),
        }
    }
}

/// The config unit tests build their contexts from: the `OSCARS_*`
/// environment, so a stress run reaches them. A test whose claim needs a
/// setting a variable would change (a moving heap, released pools, a page
/// size) overrides that setting itself.
#[cfg(test)]
pub(crate) fn test_config() -> GcConfig {
    GcConfig::from_env().unwrap_or_else(|err| panic!("{err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    /// No variables give the default; each variable sets its field.
    #[test]
    fn each_variable_sets_its_field() {
        assert_eq!(GcConfig::from_vars(vars(&[])), Ok(GcConfig::default()));
        let config = GcConfig::from_vars(vars(&[
            ("OSCARS_VERIFY_HEAP", "1"),
            ("OSCARS_POISON_MOVED", "1"),
            ("OSCARS_MEMBALANCER_C", "0.5"),
            ("OSCARS_PAGE_SIZE", "4096"),
        ]))
        .unwrap();
        assert_eq!(
            config,
            GcConfig {
                verify_heap: true,
                poison: Poison::Moved,
                tuning: Tuning::new(0.5).unwrap(),
                page_size: NonZeroUsize::new(4096).unwrap(),
            }
        );
        let config = GcConfig::from_vars(vars(&[
            ("OSCARS_POISON_MOVED", "1"),
            ("OSCARS_POISON_FREED", "1"),
        ]))
        .unwrap();
        assert_eq!(config.poison, Poison::Freed);
    }

    /// A value that does not parse is an error naming the variable and the
    /// value, not a silent default.
    #[test]
    fn a_bad_value_names_the_variable_and_the_value() {
        for (var, value) in [
            ("OSCARS_VERIFY_HEAP", "yes"),
            ("OSCARS_POISON_FREED", "true"),
            ("OSCARS_MEMBALANCER_C", "0"),
            ("OSCARS_MEMBALANCER_C", "fast"),
            ("OSCARS_PAGE_SIZE", "0"),
            ("OSCARS_PAGE_SIZE", "4k"),
        ] {
            let err = GcConfig::from_vars(vars(&[(var, value)])).unwrap_err();
            assert_eq!((err.var, err.value.as_str()), (var, value));
            let message = err.to_string();
            assert!(
                message.contains(var) && message.contains(value),
                "{message}"
            );
        }
    }
}
