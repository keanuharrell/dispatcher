//! [`CaptureStore`]: values taken from responses by `[capture]`, kept in
//! memory per run (ARCHITECTURE.md §5, "Assertions and captures").
//!
//! A run is a name a client picks (`dispatch run` a fresh one per run, the
//! app one per window until the environment changes). Sends with the same
//! `run` see each other's captures as `{{variables}}`. Nothing here is ever
//! written to disk; values that look like credentials are [`Secret`]s and
//! never leave the store (they are interpolated into requests and masked
//! in responses).

use std::fmt;
use std::sync::{Mutex, PoisonError};

use indexmap::IndexMap;

use crate::secrets::Secret;

/// Runs kept at most; the least recently used is dropped beyond that, so a
/// client that never clears its run can't grow the store forever.
pub const MAX_RUNS: usize = 64;

/// Captured values kept per run at most.
pub const MAX_VARS_PER_RUN: usize = 256;

/// One captured value.
#[derive(Clone, PartialEq, Eq)]
pub struct RunVar {
    /// The value. For secrets, never shown.
    pub value: Secret,
    /// Whether it is a secret: interpolated as one (masked wherever the
    /// send's secrets are) and never returned.
    pub secret: bool,
}

impl fmt::Debug for RunVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunVar")
            .field("secret", &self.secret)
            .finish_non_exhaustive()
    }
}

/// Captured values per run. A registry service.
#[derive(Debug, Default)]
pub struct CaptureStore {
    /// Most recently used last.
    runs: Mutex<IndexMap<String, IndexMap<String, RunVar>>>,
}

impl CaptureStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every value of `run` (empty for an unknown run).
    pub fn vars(&self, run: &str) -> IndexMap<String, RunVar> {
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        match runs.shift_remove(run) {
            Some(vars) => {
                let copy = vars.clone();
                runs.insert(run.to_owned(), vars);
                copy
            }
            None => IndexMap::new(),
        }
    }

    /// Sets `name` in `run`, replacing an earlier value.
    pub fn set(&self, run: &str, name: &str, var: RunVar) {
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        let mut vars = runs.shift_remove(run).unwrap_or_default();
        vars.shift_remove(name);
        vars.insert(name.to_owned(), var);
        while vars.len() > MAX_VARS_PER_RUN {
            vars.shift_remove_index(0);
        }
        runs.insert(run.to_owned(), vars);
        while runs.len() > MAX_RUNS {
            runs.shift_remove_index(0);
        }
    }

    /// Forgets `run`; returns how many values it had.
    pub fn clear(&self, run: &str) -> usize {
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shift_remove(run)
            .map_or(0, |vars| vars.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(value: &str) -> RunVar {
        RunVar {
            value: Secret::new(value),
            secret: false,
        }
    }

    #[test]
    fn keeps_runs_apart_and_bounded() {
        let store = CaptureStore::new();
        store.set("a", "x", var("1"));
        store.set("b", "x", var("2"));
        assert_eq!(store.vars("a")["x"].value.expose(), "1");
        assert_eq!(store.vars("b")["x"].value.expose(), "2");
        assert_eq!(store.clear("a"), 1);
        assert!(store.vars("a").is_empty());
        for i in 0..=MAX_RUNS {
            store.set(&format!("r{i}"), "x", var("v"));
        }
        assert!(store.vars("b").is_empty(), "the oldest run was dropped");
        assert_eq!(store.vars(&format!("r{MAX_RUNS}")).len(), 1);
    }
}
