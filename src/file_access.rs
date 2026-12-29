//! Optional per-compilation file access reporting.
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Accesses {
    pub(crate) reads: BTreeSet<PathBuf>,
    pub(crate) writes: BTreeSet<PathBuf>,
}

tokio::task_local! {
    // Each compilation can move between runtime threads and share a daemon with untracked builds.
    static ACCESSES: RefCell<Accesses>;
}

pub(crate) async fn collect<T>(
    enabled: bool,
    compile: impl Future<Output = T>,
) -> (T, Option<Accesses>) {
    if !enabled {
        return (compile.await, None);
    }
    ACCESSES
        .scope(Default::default(), async {
            let result = compile.await;
            (result, Some(ACCESSES.with(RefCell::take)))
        })
        .await
}

pub(crate) fn active() -> bool {
    ACCESSES.try_with(|_| ()).is_ok()
}

pub(crate) fn read(path: &Path) {
    let _ = ACCESSES.try_with(|a| a.borrow_mut().reads.insert(path.to_owned()));
}

pub(crate) fn write(path: &Path) {
    let _ = ACCESSES.try_with(|a| a.borrow_mut().writes.insert(path.to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tracked_and_untracked_requests_share_no_paths() {
        let (_, ((), files)) = tokio::join!(
            collect(false, async {
                assert!(!active());
                read(Path::new("untracked.h"));
            }),
            collect(true, async {
                read(Path::new("unit.h"));
                tokio::task::yield_now().await;
                read(Path::new("unit.h"));
                write(Path::new("unit.obj"));
            })
        );
        let files = files.unwrap();
        assert_eq!(files.reads, BTreeSet::from([PathBuf::from("unit.h")]));
        assert_eq!(files.writes, BTreeSet::from([PathBuf::from("unit.obj")]));
        assert!(!active());
    }
}
