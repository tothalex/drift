//! Views are computed off the UI thread, by a small pool of workers that
//! each hold their own repository handle. Two kinds of work reach them:
//! the file on screen, which jumps the line and is waited on briefly so
//! ordinary files appear without a flash of "loading…", and a short
//! queue of the files the reviewer is likely to open next. Replacing
//! that queue is how stale work is cancelled — nothing is computed for
//! a review that has moved on, except the job already running. No view
//! is computed twice at once: asking for one that is under way waits
//! on that work.

use std::collections::{HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::events::AppEvent;
use crate::forge::model::PrData;
use crate::processor::ViewOptions;
use crate::processor::view::FileView;
use crate::vcs::model::{ChangedFile, Comparison};
use crate::vcs::{self, Vcs};

use super::handoff::Handoff;
use super::{pr, view_cache};

/// A view, or why there is none.
type Computed = Result<FileView, String>;

/// What a view is computed against: the comparison, or — in a pull
/// request session — the forge's data and which threads are folded.
pub struct Context {
    pub cmp: Comparison,
    pub session: Option<(Arc<PrData>, HashSet<String>)>,
}

pub struct Request {
    /// The cache's stamp when the view was asked for; it rides back
    /// with the result so a stale one can be told apart.
    pub stamp: u64,
    pub file: ChangedFile,
    pub options: ViewOptions,
    pub context: Arc<Context>,
}

/// How a request for the shown file ended.
pub enum Fetched {
    Ready(Result<FileView, String>),
    /// Not within the wait: it arrives as [`AppEvent::ViewReady`].
    Pending,
    /// No worker has the repository open — the caller computes.
    Unavailable,
}

pub struct ViewLoader {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

struct State {
    /// The shown file: served before the queue, and the newest request
    /// replaces one no worker has picked up yet.
    urgent: Option<Job>,
    queue: VecDeque<Job>,
    /// What the workers are computing right now — so replanning the
    /// queue doesn't hand out the same view twice, and a request for
    /// one under way can wait on it.
    running: Vec<Running>,
    /// Workers still opening the repository, and those that have.
    starting: usize,
    live: usize,
    closed: bool,
}

impl State {
    /// A worker's next job: the shown file's, then the queue's.
    fn take(&mut self) -> Option<Job> {
        let job = self.urgent.take().or_else(|| self.queue.pop_front())?;
        self.running.push(Running {
            path: job.request.file.path.clone(),
            stamp: job.request.stamp,
            handoff: Arc::clone(&job.handoff),
        });
        Some(job)
    }
}

impl Shared {
    /// A worker is done with a job: its result goes to whoever waits on
    /// it, or comes back for the event channel to carry.
    fn finish(&self, handoff: &Arc<Handoff<Computed>>, result: Computed) -> Option<Computed> {
        let mut state = lock(&self.state);
        if let Some(at) = state
            .running
            .iter()
            .position(|running| Arc::ptr_eq(&running.handoff, handoff))
        {
            state.running.swap_remove(at);
        }
        handoff.settle(result)
    }
}

struct Job {
    request: Request,
    handoff: Arc<Handoff<Computed>>,
}

struct Running {
    path: PathBuf,
    stamp: u64,
    handoff: Arc<Handoff<Computed>>,
}

/// One view is one path at one stamp: the stamp moves whenever what a
/// file's view is computed from does.
fn is_view(request: &Request, path: &Path, stamp: u64) -> bool {
    request.file.path == path && request.stamp == stamp
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ViewLoader {
    /// Start the pool on `root`. Workers open the repository themselves
    /// (handles aren't shared across threads); one whose open fails
    /// simply leaves, and a pool where all did reports
    /// [`Fetched::Unavailable`].
    pub fn spawn(root: PathBuf, tx: Sender<AppEvent>) -> ViewLoader {
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get() / 2)
            .clamp(1, 4);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                urgent: None,
                queue: VecDeque::new(),
                running: Vec::new(),
                starting: workers,
                live: 0,
                closed: false,
            }),
            wake: Condvar::new(),
        });
        for _ in 0..workers {
            let shared = Arc::clone(&shared);
            let root = root.clone();
            let tx = tx.clone();
            std::thread::spawn(move || work(&shared, &root, &tx));
        }
        ViewLoader { shared }
    }

    /// Compute the shown file's view ahead of everything queued, waiting
    /// up to `wait` for it.
    /// Whether a thread other than the caller's can read the repository
    /// at all: not when the root isn't one on disk.
    pub fn available(&self) -> bool {
        self.settled().live > 0
    }

    /// The state once it is known whether anyone will serve: the first
    /// worker has the repository open, or the last has failed to. A
    /// moment at launch, and what makes the answer exact.
    fn settled(&self) -> MutexGuard<'_, State> {
        let mut state = lock(&self.shared.state);
        while state.live == 0 && state.starting > 0 {
            state = self
                .shared
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state
    }

    pub fn fetch(&self, request: Request, wait: Duration) -> Fetched {
        let handoff = {
            let mut state = self.settled();
            if state.live == 0 {
                return Fetched::Unavailable;
            }
            let Request { file, stamp, .. } = &request;
            state
                .queue
                .retain(|job| !is_view(&job.request, &file.path, *stamp));
            let under_way = state
                .running
                .iter()
                .find(|running| is_view(&request, &running.path, running.stamp));
            match under_way {
                Some(running) => {
                    // Marked while the state is locked: a worker hands
                    // its result over under that lock too, so it can't
                    // finish in between and miss the waiter.
                    running.handoff.watch();
                    Arc::clone(&running.handoff)
                }
                None => {
                    let handoff = Handoff::watched();
                    state.urgent = Some(Job {
                        request,
                        handoff: Arc::clone(&handoff),
                    });
                    handoff
                }
            }
        };
        self.shared.wake.notify_all();
        match handoff.wait(wait) {
            Some(result) => Fetched::Ready(result),
            None => Fetched::Pending,
        }
    }

    /// Replace what is queued behind the shown file with `requests`, in
    /// the order they should warm. Their views arrive as
    /// [`AppEvent::ViewReady`].
    pub fn prefetch(&self, requests: Vec<Request>) {
        {
            let mut state = lock(&self.shared.state);
            let queue = requests
                .into_iter()
                .filter(|request| {
                    !state
                        .running
                        .iter()
                        .any(|running| is_view(request, &running.path, running.stamp))
                })
                .map(|request| Job {
                    request,
                    handoff: Handoff::unwatched(),
                })
                .collect();
            state.queue = queue;
        }
        self.shared.wake.notify_all();
    }
}

impl Drop for ViewLoader {
    fn drop(&mut self) {
        lock(&self.shared.state).closed = true;
        self.shared.wake.notify_all();
    }
}

fn work(shared: &Shared, root: &std::path::Path, tx: &Sender<AppEvent>) {
    let vcs = vcs::detect(root).ok();
    {
        let mut state = lock(&shared.state);
        state.starting -= 1;
        state.live += usize::from(vcs.is_some());
    }
    // Whoever asked first is waiting to learn whether anyone serves.
    shared.wake.notify_all();
    let Some(vcs) = vcs else {
        return;
    };
    loop {
        let job = {
            let mut state = lock(&shared.state);
            loop {
                if state.closed {
                    return;
                }
                if let Some(job) = state.take() {
                    break job;
                }
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let result = compute(vcs.as_ref(), &job.request);
        let Request { stamp, file, .. } = job.request;
        if let Some(result) = shared.finish(&job.handoff, result)
            && tx
                .send(AppEvent::ViewReady {
                    stamp,
                    path: file.path,
                    result,
                })
                .is_err()
        {
            return; // the app is gone
        }
    }
}

fn compute(vcs: &dyn Vcs, request: &Request) -> Result<FileView, String> {
    let Request {
        file,
        options,
        context,
        ..
    } = request;
    // A panic would otherwise take the worker with it and leave the
    // pane waiting on a view that never comes.
    catch_unwind(AssertUnwindSafe(|| match &context.session {
        Some((data, collapsed)) => Ok(pr::compute(data, collapsed, file, vcs, *options)),
        None => {
            view_cache::compute(file, vcs, &context.cmp, *options).map_err(|err| format!("{err:#}"))
        }
    }))
    .unwrap_or_else(|_| Err(format!("computing {} failed", file.path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    use crate::vcs::model::{FileStatus, RevisionId, Scope};

    fn request(path: &str) -> Request {
        Request {
            stamp: 7,
            file: ChangedFile {
                status: FileStatus::Modified,
                path: PathBuf::from(path),
                old_path: None,
            },
            options: ViewOptions::default(),
            context: Arc::new(Context {
                cmp: Comparison {
                    base_label: "main".to_string(),
                    ancestor: RevisionId("0".repeat(40)),
                    work_label: "feature".to_string(),
                    scope: Scope::default(),
                    work: None,
                },
                session: None,
            }),
        }
    }

    #[test]
    fn a_pool_that_cannot_open_the_repository_says_so() {
        let (tx, _rx) = channel();
        let loader = ViewLoader::spawn(PathBuf::from("/nonexistent/repository"), tx);
        // Asked before or after the workers gave up, the answer is the
        // same: compute it yourself.
        assert!(matches!(
            loader.fetch(request("a.rs"), Duration::from_secs(5)),
            Fetched::Unavailable
        ));
        assert!(matches!(
            loader.fetch(request("b.rs"), Duration::from_secs(5)),
            Fetched::Unavailable
        ));
    }

    /// A pool whose one worker is the test itself, taking and finishing
    /// jobs by hand.
    fn hand_driven() -> ViewLoader {
        ViewLoader {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    urgent: None,
                    queue: VecDeque::new(),
                    running: Vec::new(),
                    starting: 0,
                    live: 1,
                    closed: false,
                }),
                wake: Condvar::new(),
            }),
        }
    }

    fn queued(loader: &ViewLoader) -> Vec<PathBuf> {
        let state = lock(&loader.shared.state);
        let paths = state.queue.iter().map(|job| job.request.file.path.clone());
        paths.collect()
    }

    #[test]
    fn a_view_queued_or_under_way_is_never_computed_twice() {
        let loader = hand_driven();
        loader.prefetch(vec![request("a.rs"), request("b.rs"), request("c.rs")]);
        let a = lock(&loader.shared.state).take().expect("a job");
        assert_eq!(a.request.file.path, Path::new("a.rs"));

        // Opened while a worker is on it: no second job, and the result
        // comes straight to whoever is waiting.
        let shared = Arc::clone(&loader.shared);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            shared.finish(&a.handoff, Ok(FileView::Binary)).is_none()
        });
        assert!(matches!(
            loader.fetch(request("a.rs"), Duration::from_secs(30)),
            Fetched::Ready(Ok(FileView::Binary))
        ));
        assert!(worker.join().unwrap(), "the waiter took the result");
        assert!(lock(&loader.shared.state).urgent.is_none());

        // Opened while still queued: it jumps the line instead of
        // waiting there for a second worker.
        assert!(matches!(
            loader.fetch(request("b.rs"), Duration::ZERO),
            Fetched::Pending
        ));
        assert_eq!(queued(&loader), vec![PathBuf::from("c.rs")]);
        let b = lock(&loader.shared.state).take().expect("the urgent job");
        assert_eq!(b.request.file.path, Path::new("b.rs"));

        // Replanning leaves out what a worker already has; its result,
        // with nobody waiting, is the channel's.
        loader.prefetch(vec![request("b.rs"), request("d.rs")]);
        assert_eq!(queued(&loader), vec![PathBuf::from("d.rs")]);
        assert!(
            loader
                .shared
                .finish(&b.handoff, Ok(FileView::Binary))
                .is_some()
        );
        assert!(lock(&loader.shared.state).running.is_empty());
    }
}
