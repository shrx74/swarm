//! Lock manager and RAII guard for path globs and named resources.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use globset::GlobSet;

use crate::glob_overlap::{CompiledGlob, build_glob_set, normalize_pattern};

/// Describes why a lock request was refused due to an overlap with an active lease.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Conflict {
    /// A requested path glob overlaps with a path glob held by an active lease.
    #[error("path glob {requested:?} overlaps with {held:?} held by {owner:?}")]
    Path {
        /// The owner currently holding the conflicting path lock.
        owner: String,
        /// The normalized path glob currently held by `owner`.
        held: String,
        /// The normalized path glob requested by the caller.
        requested: String,
    },
    /// A requested named resource is already held by an active lease.
    #[error("resource {resource:?} is already held by {owner:?}")]
    Resource {
        /// The owner currently holding the conflicting resource.
        owner: String,
        /// The named resource that overlapped (for example `"studio"`).
        resource: String,
    },
}

impl Conflict {
    /// The owner currently holding the conflicting lock.
    pub fn owner(&self) -> &str {
        match self {
            Self::Path { owner, .. } | Self::Resource { owner, .. } => owner,
        }
    }
}

/// Errors returned by [`LockManager::try_acquire`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LockError {
    /// One or more requested path globs or resources overlap with an existing lock.
    #[error("lock conflict: {0}")]
    Conflict(#[from] Conflict),
    /// The owner identifier was empty or whitespace-only.
    #[error("lock owner must not be empty")]
    EmptyOwner,
    /// A requested resource name was empty or whitespace-only.
    #[error("resource name must not be empty")]
    EmptyResource,
    /// A requested path glob was empty, unsafe, or syntactically invalid.
    #[error("invalid path glob {pattern:?}: {reason}")]
    InvalidGlob {
        /// The offending glob pattern.
        pattern: String,
        /// Human-readable reason it was rejected.
        reason: String,
    },
}

impl LockError {
    /// Returns the underlying [`Conflict`] if this error is [`LockError::Conflict`].
    pub fn conflict(&self) -> Option<&Conflict> {
        match self {
            Self::Conflict(conflict) => Some(conflict),
            Self::EmptyOwner | Self::EmptyResource | Self::InvalidGlob { .. } => None,
        }
    }
}

#[derive(Debug)]
struct ActiveLease {
    id: u64,
    owner: String,
    globs: Vec<CompiledGlob>,
    glob_set: GlobSet,
    resources: Vec<String>,
}

#[derive(Debug, Default)]
struct LockState {
    next_id: u64,
    leases: Vec<ActiveLease>,
}

/// Authority that enforces non-overlapping path-glob and named-resource ownership.
///
/// Cloning a [`LockManager`] shares the same underlying lock table, and returned [`LockGuard`]s
/// are `'static` and release their locks automatically when dropped.
#[derive(Debug, Clone, Default)]
pub struct LockManager {
    inner: Arc<Mutex<LockState>>,
}

impl LockManager {
    /// Create a new, empty lock manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempt to acquire locks on all `owns` path globs and `resources` for `owner`.
    ///
    /// Acquisition is atomic: if any path glob or resource overlaps with an active lease, no locks
    /// are acquired and [`LockError::Conflict`] is returned naming who and what overlapped.
    /// The locks remain held until the returned [`LockGuard`] is dropped.
    pub fn try_acquire<I, S, J, R>(
        &self,
        owner: impl Into<String>,
        owns: I,
        resources: J,
    ) -> Result<LockGuard, LockError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        J: IntoIterator<Item = R>,
        R: AsRef<str>,
    {
        let owner = owner.into();
        if owner.trim().is_empty() {
            return Err(LockError::EmptyOwner);
        }

        let mut compiled_globs = Vec::new();
        let mut seen_globs = HashSet::new();
        for raw_glob in owns {
            let compiled = CompiledGlob::parse(raw_glob.as_ref())?;
            if seen_globs.insert(compiled.pattern().to_owned()) {
                compiled_globs.push(compiled);
            }
        }
        let glob_set = build_glob_set(&compiled_globs)?;

        let mut normalized_resources = Vec::new();
        let mut seen_resources = HashSet::new();
        for raw_res in resources {
            let trimmed = raw_res.as_ref().trim();
            if trimmed.is_empty() {
                return Err(LockError::EmptyResource);
            }
            if seen_resources.insert(trimmed.to_owned()) {
                normalized_resources.push(trimmed.to_owned());
            }
        }

        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);

        for lease in &state.leases {
            for requested in &compiled_globs {
                for held in &lease.globs {
                    if held.overlaps(requested) {
                        return Err(LockError::Conflict(Conflict::Path {
                            owner: lease.owner.clone(),
                            held: held.pattern().to_owned(),
                            requested: requested.pattern().to_owned(),
                        }));
                    }
                }
            }
            for requested_res in &normalized_resources {
                if lease.resources.iter().any(|held| held == requested_res) {
                    return Err(LockError::Conflict(Conflict::Resource {
                        owner: lease.owner.clone(),
                        resource: requested_res.clone(),
                    }));
                }
            }
        }

        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        let owned_patterns: Vec<String> = compiled_globs
            .iter()
            .map(|g| g.pattern().to_owned())
            .collect();

        state.leases.push(ActiveLease {
            id,
            owner: owner.clone(),
            globs: compiled_globs,
            glob_set,
            resources: normalized_resources.clone(),
        });

        Ok(LockGuard {
            inner: Arc::clone(&self.inner),
            id,
            owner,
            owns: owned_patterns,
            resources: normalized_resources,
        })
    }

    /// Number of currently active lock leases.
    pub fn active_count(&self) -> usize {
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state.leases.len()
    }

    /// Returns `true` if any active lease's path globs match `path`.
    pub fn is_path_locked(&self, path: &str) -> bool {
        self.owner_of_path(path).is_some()
    }

    /// Returns the owner currently holding a path glob matching `path`, if any.
    pub fn owner_of_path(&self, path: &str) -> Option<String> {
        let normalized = normalize_pattern(path).ok()?;
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .leases
            .iter()
            .find(|lease| lease.glob_set.is_match(&normalized))
            .map(|lease| lease.owner.clone())
    }

    /// Returns the owner currently holding the named `resource`, if any.
    pub fn owner_of_resource(&self, resource: &str) -> Option<String> {
        let trimmed = resource.trim();
        if trimmed.is_empty() {
            return None;
        }
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .leases
            .iter()
            .find(|lease| lease.resources.iter().any(|r| r == trimmed))
            .map(|lease| lease.owner.clone())
    }
}

/// RAII guard representing an active lock lease. Dropping it releases all held globs and resources.
#[derive(Debug)]
pub struct LockGuard {
    inner: Arc<Mutex<LockState>>,
    id: u64,
    owner: String,
    owns: Vec<String>,
    resources: Vec<String>,
}

impl LockGuard {
    /// The owner of this lock lease.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The normalized path globs held by this lease.
    pub fn owns(&self) -> &[String] {
        &self.owns
    }

    /// The named resources held by this lease.
    pub fn resources(&self) -> &[String] {
        &self.resources
    }

    /// Explicitly release this lock lease (equivalent to `drop(guard)`).
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state.leases.retain(|lease| lease.id != self.id);
    }
}
