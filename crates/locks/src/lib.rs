//! Path-glob and resource lock manager.
//!
//! Layer: L2. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

mod glob_overlap;
mod manager;

pub use glob_overlap::CompiledGlob;
pub use manager::{Conflict, LockError, LockGuard, LockManager};

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 2;

#[cfg(test)]
mod tests {
    use super::*;

    const NO_RESOURCES: [&str; 0] = [];
    const NO_PATHS: [&str; 0] = [];

    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 2);
    }

    #[test]
    fn no_overlap_acquires_both() {
        let mgr = LockManager::new();
        let g1 = mgr
            .try_acquire("t1", ["src/server/**"], ["studio"])
            .unwrap();
        let g2 = mgr
            .try_acquire("t2", ["src/client/**"], ["assets"])
            .unwrap();

        assert_eq!(mgr.active_count(), 2);
        assert_eq!(g1.owner(), "t1");
        assert_eq!(g1.owns(), &["src/server/**"]);
        assert_eq!(g1.resources(), &["studio"]);
        assert_eq!(g2.owner(), "t2");
        assert!(mgr.is_path_locked("src/server/Shop/init.luau"));
        assert_eq!(
            mgr.owner_of_path("src/client/Ui.luau").as_deref(),
            Some("t2")
        );
        assert_eq!(mgr.owner_of_resource("studio").as_deref(), Some("t1"));
        assert!(!mgr.is_path_locked("src/shared/Types.luau"));
    }

    #[test]
    fn path_overlap_refused_with_owner_and_patterns() {
        let mgr = LockManager::new();
        let _g1 = mgr
            .try_acquire("task-1", ["src/server/Shop.luau"], NO_RESOURCES)
            .unwrap();

        let err = mgr
            .try_acquire("task-2", ["src/server/Shop.luau"], NO_RESOURCES)
            .unwrap_err();

        assert_eq!(
            err,
            LockError::Conflict(Conflict::Path {
                owner: "task-1".to_owned(),
                held: "src/server/Shop.luau".to_owned(),
                requested: "src/server/Shop.luau".to_owned(),
            })
        );
        assert_eq!(err.conflict().unwrap().owner(), "task-1");
        assert!(err.to_string().contains("task-1"));
        assert!(err.to_string().contains("src/server/Shop.luau"));
        assert_eq!(mgr.active_count(), 1);
    }

    #[test]
    fn resource_overlap_refused_with_owner_and_resource() {
        let mgr = LockManager::new();
        let _g1 = mgr
            .try_acquire("task-1", ["src/server/**"], ["studio"])
            .unwrap();

        let err = mgr
            .try_acquire("task-2", ["src/client/**"], ["studio"])
            .unwrap_err();

        assert_eq!(
            err,
            LockError::Conflict(Conflict::Resource {
                owner: "task-1".to_owned(),
                resource: "studio".to_owned(),
            })
        );
        assert!(err.to_string().contains("task-1"));
        assert!(err.to_string().contains("studio"));
        // Atomic: task-2's non-overlapping path glob must not have been acquired.
        assert_eq!(mgr.active_count(), 1);
        assert!(!mgr.is_path_locked("src/client/Ui.luau"));
    }

    #[test]
    fn release_on_drop_then_reacquire() {
        let mgr = LockManager::new();
        {
            let _g1 = mgr
                .try_acquire("task-1", ["src/server/**"], ["studio"])
                .unwrap();
            assert!(
                mgr.try_acquire("task-2", ["src/server/Shop.luau"], NO_RESOURCES)
                    .is_err()
            );
            assert!(mgr.try_acquire("task-2", NO_PATHS, ["studio"]).is_err());
        }
        assert_eq!(mgr.active_count(), 0);

        let g2 = mgr
            .try_acquire("task-2", ["src/server/Shop.luau"], ["studio"])
            .unwrap();
        assert_eq!(mgr.active_count(), 1);
        g2.release();
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn src_glob_overlaps_file_under_it_both_directions() {
        let mgr = LockManager::new();

        // Hold `src/**`, request a nested file under it.
        let g1 = mgr.try_acquire("t1", ["src/**"], NO_RESOURCES).unwrap();
        let err = mgr
            .try_acquire("t2", ["src/server/Shop/init.luau"], NO_RESOURCES)
            .unwrap_err();
        assert_eq!(
            err,
            LockError::Conflict(Conflict::Path {
                owner: "t1".to_owned(),
                held: "src/**".to_owned(),
                requested: "src/server/Shop/init.luau".to_owned(),
            })
        );
        drop(g1);

        // Hold a nested file under `src/`, then request `src/**`.
        let _g2 = mgr
            .try_acquire("t2", ["src/server/Shop/init.luau"], NO_RESOURCES)
            .unwrap();
        let err = mgr.try_acquire("t3", ["src/**"], NO_RESOURCES).unwrap_err();
        assert_eq!(
            err,
            LockError::Conflict(Conflict::Path {
                owner: "t2".to_owned(),
                held: "src/server/Shop/init.luau".to_owned(),
                requested: "src/**".to_owned(),
            })
        );
    }

    #[test]
    fn glob_vs_glob_overlap_and_disjoint_cases() {
        let mgr = LockManager::new();

        // Crossing globs: `src/**/*.luau` and `src/server/**` both match `src/server/a.luau`.
        let g1 = mgr
            .try_acquire("t1", ["src/**/*.luau"], NO_RESOURCES)
            .unwrap();
        assert!(
            mgr.try_acquire("t2", ["src/server/**"], NO_RESOURCES)
                .is_err()
        );
        drop(g1);

        // Segment wildcard crossing: `src/*.luau` vs `src/foo.*` both match `src/foo.luau`.
        let g2 = mgr.try_acquire("t1", ["src/*.luau"], NO_RESOURCES).unwrap();
        assert!(mgr.try_acquire("t2", ["src/foo.*"], NO_RESOURCES).is_err());

        // Single-star does not cross `/` (literal_separator): `src/*.luau` vs `src/sub/a.luau`.
        let g3 = mgr
            .try_acquire("t3", ["src/sub/a.luau"], NO_RESOURCES)
            .unwrap();

        // Different extensions in same dir: `src/*.luau` vs `src/*.toml`.
        let g4 = mgr.try_acquire("t4", ["src/*.toml"], NO_RESOURCES).unwrap();
        assert_eq!(mgr.active_count(), 3);
        drop((g2, g3, g4));
    }

    #[test]
    fn windows_separators_and_dot_prefixes_are_normalized() {
        let mgr = LockManager::new();
        let _g1 = mgr
            .try_acquire("t1", [r".\src\server\Shop\**"], NO_RESOURCES)
            .unwrap();

        let err = mgr
            .try_acquire("t2", ["src/server/Shop/init.luau"], NO_RESOURCES)
            .unwrap_err();
        assert_eq!(
            err,
            LockError::Conflict(Conflict::Path {
                owner: "t1".to_owned(),
                held: "src/server/Shop/**".to_owned(),
                requested: "src/server/Shop/init.luau".to_owned(),
            })
        );
    }

    #[test]
    fn rejects_invalid_inputs() {
        let mgr = LockManager::new();
        assert_eq!(
            mgr.try_acquire("   ", ["src/**"], NO_RESOURCES)
                .unwrap_err(),
            LockError::EmptyOwner
        );
        assert_eq!(
            mgr.try_acquire("t1", NO_PATHS, ["  "]).unwrap_err(),
            LockError::EmptyResource
        );
        assert!(matches!(
            mgr.try_acquire("t1", [""], NO_RESOURCES).unwrap_err(),
            LockError::InvalidGlob { .. }
        ));
        assert!(matches!(
            mgr.try_acquire("t1", ["../outside/**"], NO_RESOURCES)
                .unwrap_err(),
            LockError::InvalidGlob { .. }
        ));
        assert!(matches!(
            mgr.try_acquire("t1", ["src/[unclosed"], NO_RESOURCES)
                .unwrap_err(),
            LockError::InvalidGlob { .. }
        ));
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn manager_and_guard_are_send_and_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<LockManager>();
        assert_sync::<LockManager>();
        assert_send::<LockGuard>();
        assert_sync::<LockGuard>();
    }
}
