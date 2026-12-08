//! The writer thread: owns the [`Store`], takes calls from a bounded queue
//! and answers each through a one-shot channel.

use std::num::NonZeroUsize;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

use futures_channel::oneshot;
use r402_core::BoxFuture;
use r402_core::settlement::LedgerError;
use r402_ledger_sql::StorageFault;

use crate::store::Store;

/// A call for the writer thread.
pub(crate) type Job = Box<dyn FnOnce(&mut Store) + Send>;

/// The writer thread and the sending side of its queue. Dropping it closes
/// the queue, lets the thread finish the calls already queued, and joins
/// it; the thread closes the connection when it ends.
pub(crate) struct Writer {
    jobs: Option<SyncSender<Job>>,
    thread: Option<JoinHandle<()>>,
}

fn serve(mut store: Store, jobs: &Receiver<Job>) {
    while let Ok(job) = jobs.recv() {
        job(&mut store);
    }
}

impl Writer {
    /// Starts the writer thread with a queue of `queue` calls.
    pub(crate) fn spawn(store: Store, queue: NonZeroUsize) -> std::io::Result<Self> {
        let (sender, receiver) = sync_channel::<Job>(queue.get());
        let thread = std::thread::Builder::new()
            .name("r402-ledger-sqlite".to_owned())
            .spawn(move || serve(store, &receiver))?;
        Ok(Self {
            jobs: Some(sender),
            thread: Some(thread),
        })
    }

    /// Queues `call` when first polled and resolves with its answer.
    ///
    /// A full queue or a stopped thread is
    /// [`StorageFault::QueueFull`]/[`StorageFault::WriterStopped`], never a
    /// wait. Dropping the future after it was first polled does not cancel
    /// the call: like a process dying after sending a statement, the call
    /// may or may not take effect.
    pub(crate) fn call<T: Send + 'static>(
        &self,
        call: impl FnOnce(&mut Store) -> Result<T, LedgerError> + Send + 'static,
    ) -> BoxFuture<'static, Result<T, LedgerError>> {
        let jobs = self.jobs.clone();
        Box::pin(async move {
            let jobs = jobs.ok_or(StorageFault::WriterStopped)?;
            let (reply, answer) = oneshot::channel();
            let job: Job = Box::new(move |store| drop(reply.send(call(store))));
            jobs.try_send(job).map_err(|error| match error {
                TrySendError::Full(_) => StorageFault::QueueFull,
                TrySendError::Disconnected(_) => StorageFault::WriterStopped,
            })?;
            answer
                .await
                .map_err(|_| LedgerError::from(StorageFault::WriterStopped))?
        })
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}
