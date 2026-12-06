//! A deterministic single-threaded executor driven by [`ManualClock`].
//!
//! Tasks run only when polled by the executor; when no task is runnable it
//! advances the clock to the earliest pending sleep. [`ManualRuntime`] is
//! also the [`Spawn`] implementation of the tests.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use r402_core::BoxFuture;
use r402_core::settle::Spawn;

use crate::time::ManualClock;

/// A wake flag: set by the waker, cleared by the executor before polling.
#[derive(Debug, Default)]
pub(crate) struct Flag(AtomicBool);

impl Flag {
    pub(crate) fn take(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A future with its wake flag; runnable while the flag is set.
pub(crate) struct Task<T> {
    pub(crate) future: Pin<Box<dyn Future<Output = T> + Send>>,
    pub(crate) flag: Arc<Flag>,
}

impl<T> Task<T> {
    pub(crate) fn new(future: impl Future<Output = T> + Send + 'static) -> Self {
        let flag = Arc::new(Flag::default());
        Waker::from(Arc::clone(&flag)).wake();
        Self {
            future: Box::pin(future),
            flag,
        }
    }

    pub(crate) fn poll(&mut self) -> Poll<T> {
        self.flag.take();
        let waker = Waker::from(Arc::clone(&self.flag));
        self.future.as_mut().poll(&mut Context::from_waker(&waker))
    }
}

/// Returns `Pending` once after waking itself: a scheduling point that lets
/// the executor interleave other tasks.
pub async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

/// The executor of the tests: runs spawned tasks and a main future on a
/// [`ManualClock`]. Spawned tasks outlive the call that spawned them until
/// they finish.
pub struct ManualRuntime {
    clock: Arc<ManualClock>,
    spawned: Mutex<Vec<BoxFuture<'static, ()>>>,
    tasks: Mutex<Vec<Task<()>>>,
}

impl std::fmt::Debug for Task<()> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task")
            .field("runnable", &self.flag.is_set())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ManualRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManualRuntime")
            .field("tasks", &lock(&self.tasks).len())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ManualRuntime {
    /// A runtime on `clock`.
    #[must_use]
    pub fn new(clock: Arc<ManualClock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            spawned: Mutex::new(Vec::new()),
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// Drives `future` and every spawned task until `future` completes,
    /// advancing the clock whenever nothing is runnable.
    ///
    /// # Panics
    ///
    /// When nothing is runnable and no sleep is pending: the future can
    /// never complete.
    pub fn block_on<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let mut main = Task::new(future);
        loop {
            if main.flag.is_set()
                && let Poll::Ready(value) = main.poll()
            {
                return value;
            }
            if !self.step() && !main.flag.is_set() {
                self.advance_or_deadlock();
            }
        }
    }

    /// Runs spawned tasks until all have finished, advancing the clock when
    /// nothing is runnable.
    ///
    /// # Panics
    ///
    /// When tasks remain but nothing is runnable and no sleep is pending.
    pub fn run_until_idle(&self) {
        loop {
            let progressed = self.step();
            if lock(&self.tasks).is_empty() && lock(&self.spawned).is_empty() {
                return;
            }
            if !progressed {
                self.advance_or_deadlock();
            }
        }
    }

    fn advance_or_deadlock(&self) {
        let wake = self.clock.next_wake();
        assert!(
            wake.is_some(),
            "deadlock: nothing runnable and no pending sleep"
        );
        self.clock.advance_to(wake.unwrap_or_default());
    }

    /// Polls every runnable spawned task once (starting newly spawned
    /// ones); returns whether any task ran.
    pub fn step(&self) -> bool {
        let spawned: Vec<Task<()>> = lock(&self.spawned).drain(..).map(Task::new).collect();
        let mut tasks = std::mem::take(&mut *lock(&self.tasks));
        tasks.extend(spawned);
        let mut progressed = false;
        tasks.retain_mut(|task| {
            if !task.flag.is_set() {
                return true;
            }
            progressed = true;
            task.poll().is_pending()
        });
        lock(&self.tasks).extend(tasks);
        progressed
    }
}

impl Spawn for ManualRuntime {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        lock(&self.spawned).push(task);
    }
}
