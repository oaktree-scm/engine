use fuser::{BackgroundSession, Config, MountOption, SessionACL};
use oaktree_core::RepoPath;
use oaktree_crypto::ObjectId;
use oaktree_derive::DeriveError;
use oaktree_storage::{SegmentCas, StorageError};
use std::collections::BTreeSet;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod checkout;
mod contents;
mod control;
mod live_fs;
mod names;
mod overlay;
mod stamp;
mod tree_fs;

pub use checkout::{make_room, write_tree};
pub use control::{Looked, look, take_step};
pub use overlay::{Becomes, Point, Set, Step, own_files};
pub use stamp::FileStamp;
use control::{Control, OnMove};
use live_fs::{Live, LiveFs};
use overlay::Overlay;
use tree_fs::TreeFs;

const THREADS: usize = 8;

pub fn file_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(315_532_800)
}

#[derive(Debug, thiserror::Error)]
pub enum MountError {
    #[error(transparent)]
    Tree(#[from] DeriveError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("could not write the files: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    pub files: BTreeSet<RepoPath>,
    pub directories: BTreeSet<String>,
    pub trouble: Option<String>,
}

#[derive(Default)]
struct Witness(Mutex<Seen>);

impl Witness {
    fn note(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn config(more: &[MountOption]) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::DefaultPermissions,
        MountOption::FSName("oak".to_string()),
        MountOption::Subtype("oak".to_string()),
    ];
    config.mount_options.extend_from_slice(more);
    config.acl = SessionACL::Owner;
    config.n_threads = Some(THREADS);
    config
}

pub struct TreeMount {
    witness: Arc<Witness>,
    session: BackgroundSession,
}

impl TreeMount {
    pub fn start(
        cas: Arc<SegmentCas>,
        tree: ObjectId,
        hidden: Vec<RepoPath>,
        at: &Path,
    ) -> io::Result<Self> {
        let witness = Arc::new(Witness::default());
        let files = TreeFs::new(cas, tree, hidden, Arc::clone(&witness));
        let config = config(&[MountOption::RO]);
        Ok(Self {
            witness,
            session: fuser::spawn_mount(files, at, &config)?,
        })
    }

    pub fn seen(&self) -> Seen {
        self.witness.note().clone()
    }

    pub fn stop(self) -> io::Result<()> {
        self.session.umount_and_join()
    }
}

pub struct LiveMount {
    session: BackgroundSession,
    listener: UnixListener,
    commands: JoinHandle<()>,
}

impl LiveMount {
    pub fn start(
        cas: Arc<SegmentCas>,
        dir: &Path,
        at: &Path,
        on_move: impl Fn(&Point, &[RepoPath]) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let control = Control::open(dir)?;
        let on_move: OnMove = Arc::new(on_move);
        let live = Arc::new(Live::new(Overlay::open(cas, dir)?));
        {
            let state = live.overlay.look();
            if let Some(point) = &state.held.below {
                on_move(point, &state.held.hidden);
            }
        }
        let session = fuser::spawn_mount(LiveFs(Arc::clone(&live)), at, &config(&[]))?;
        let notifier = session.notifier();
        let listener = control.stopper()?;
        let commands = std::thread::spawn(move || control.serve(&live, &notifier, &on_move));
        Ok(Self {
            session,
            listener,
            commands,
        })
    }

    fn end(self, how: impl FnOnce(BackgroundSession) -> io::Result<()>) -> io::Result<()> {
        how(self.session)?;
        rustix::net::shutdown(&self.listener, rustix::net::Shutdown::Both)?;
        self.commands.join().map_err(|_| io::Error::other("the command thread crashed"))
    }

    pub fn wait(self) -> io::Result<()> {
        self.end(BackgroundSession::join)
    }

    pub fn stop(self) -> io::Result<()> {
        self.end(BackgroundSession::umount_and_join)
    }
}

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
