use crate::live_fs::Live;
use crate::overlay::{Point, Step};
use fuser::Notifier;
use oaktree_core::RepoPath;
use rustix::fs::{Mode, OFlags};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs::Permissions;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SOCKET: &str = "socket";

#[derive(Debug, Serialize, Deserialize)]
enum Ask {
    Look,
    Step(Step),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Looked {
    pub below: Option<Point>,
    pub gone: Vec<RepoPath>,
}

fn socket_in(dir: &Path) -> io::Result<(OwnedFd, PathBuf)> {
    let held = rustix::fs::open(dir, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    let path = PathBuf::from(format!("/proc/self/fd/{}/{SOCKET}", held.as_raw_fd()));
    Ok((held, path))
}

fn send<T: Serialize>(to: &UnixStream, what: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(what)?;
    line.push(b'\n');
    (&*to).write_all(&line)
}

fn receive<T: DeserializeOwned>(from: &UnixStream) -> io::Result<T> {
    let mut line = String::new();
    BufReader::new(from).read_line(&mut line)?;
    if line.is_empty() {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(serde_json::from_str(&line)?)
}

fn ask<T: DeserializeOwned>(dir: &Path, what: &Ask) -> io::Result<T> {
    let (_held, socket) = socket_in(dir)?;
    let stream = UnixStream::connect(socket)?;
    send(&stream, what)?;
    receive::<Result<T, String>>(&stream)?.map_err(io::Error::other)
}

pub fn look(dir: &Path) -> io::Result<Looked> {
    ask(dir, &Ask::Look)
}

pub fn take_step(dir: &Path, step: Step) -> io::Result<Vec<RepoPath>> {
    ask(dir, &Ask::Step(step))
}

pub(crate) type OnMove = Arc<dyn Fn(&Point, &[RepoPath]) + Send + Sync>;

pub(crate) struct Control {
    listener: UnixListener,
}

impl Control {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let (_held, socket) = socket_in(dir)?;
        if UnixStream::connect(&socket).is_ok() {
            return Err(io::Error::new(ErrorKind::AlreadyExists, "this checkout is already mounted"));
        }
        match std::fs::remove_file(&socket) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
        Ok(Self { listener })
    }

    pub fn stopper(&self) -> io::Result<UnixListener> {
        self.listener.try_clone()
    }

    pub fn serve(self, live: &Arc<Live>, notifier: &Notifier, on_move: &OnMove) {
        for stream in self.listener.incoming() {
            let Ok(stream) = stream else {
                return;
            };
            let (live, notifier, on_move) =
                (Arc::clone(live), notifier.clone(), Arc::clone(on_move));
            std::thread::spawn(move || {
                if let Err(error) = answer(&stream, &live, &notifier, &on_move) {
                    tracing::warn!(%error, "a command did not get its answer");
                }
            });
        }
    }
}

fn answer(
    stream: &UnixStream,
    live: &Live,
    notifier: &Notifier,
    on_move: &OnMove,
) -> io::Result<()> {
    match receive(stream)? {
        Ask::Look => {
            let looked = {
                let state = live.overlay.look();
                Looked {
                    below: state.held.below,
                    gone: state.held.gone.iter().cloned().collect(),
                }
            };
            send(stream, &Ok::<_, String>(looked))
        }
        Ask::Step(step) => {
            if let Some(point) = &step.below {
                on_move(point, &step.hidden);
            }
            send(stream, &live.step(&step, notifier).map_err(|error| error.to_string()))
        }
    }
}
