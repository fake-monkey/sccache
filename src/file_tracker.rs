//! FileTracker follows the MSBuild client, while the daemon performs the actual I/O.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Accesses {
    reads: BTreeSet<PathBuf>,
    writes: BTreeSet<PathBuf>,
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

impl Accesses {
    pub(crate) fn replay(self) -> Result<()> {
        for path in self.reads {
            File::open(&path)
                .with_context(|| format!("FileTracker: opening input {}", path.display()))?;
        }
        for path in self.writes {
            // OPEN_EXISTING with write access is enough for a write tlog. Never truncate.
            OpenOptions::new()
                .write(true)
                .open(&path)
                .with_context(|| format!("FileTracker: opening output {}", path.display()))?;
        }
        Ok(())
    }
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

    #[test]
    fn replay_preserves_contents_and_never_creates_missing_outputs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let obj = dir.path().join("unit.obj");
        std::fs::write(&obj, b"cached object")?;
        let mut files = Accesses::default();
        files.writes.insert(obj.clone());
        files.replay()?;
        assert_eq!(std::fs::read(&obj)?, b"cached object");
        std::fs::remove_file(&obj)?;
        let mut files = Accesses::default();
        files.writes.insert(obj.clone());
        let error = files.replay().unwrap_err();
        assert!(error.to_string().contains("unit.obj"));
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        assert!(!obj.exists());
        Ok(())
    }
}
