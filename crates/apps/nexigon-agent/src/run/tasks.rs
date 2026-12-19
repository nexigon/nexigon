//! Supervise session tasks and shut down cancellable work within a grace period.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use futures::FutureExt;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::error;
use tracing::warn;

const TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

type BoxedTask = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'static>>;

/// Identify a task in diagnostics and distinguish the session driver from its children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskKind {
    Connection,
    TcpConnect,
    TcpForward,
    #[cfg(target_os = "linux")]
    Terminal,
    Handler,
    SystemInfo,
    Operations,
    #[cfg(unix)]
    LocalApi,
    #[cfg(all(target_os = "linux", feature = "system-runtime"))]
    SystemRuntime,
    #[cfg(all(target_os = "linux", feature = "system-runtime"))]
    SystemRuntimeRecords,
}

impl TaskKind {
    const fn description(self) -> &'static str {
        match self {
            Self::Connection => "hub connection",
            Self::TcpConnect => "TCP forwarding connection",
            Self::TcpForward => "TCP forwarding relay",
            #[cfg(target_os = "linux")]
            Self::Terminal => "terminal session",
            Self::Handler => "command handler",
            Self::SystemInfo => "system-info publisher",
            Self::Operations => "operation poller",
            #[cfg(unix)]
            Self::LocalApi => "local API listener",
            #[cfg(all(target_os = "linux", feature = "system-runtime"))]
            Self::SystemRuntime => "System Runtime integration",
            #[cfg(all(target_os = "linux", feature = "system-runtime"))]
            Self::SystemRuntimeRecords => "System Runtime record publisher",
        }
    }
}

pub(crate) struct SupervisedTask {
    kind: TaskKind,
    future: BoxedTask,
}

impl SupervisedTask {
    pub(crate) fn new(
        kind: TaskKind,
        future: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    ) -> Self {
        Self {
            kind,
            future: Box::pin(future),
        }
    }

    async fn run(self) -> TaskCompletion {
        let kind = self.kind;
        let result = AssertUnwindSafe(self.future)
            .catch_unwind()
            .await
            .map_err(|payload| {
                anyhow::anyhow!(
                    "{} task panicked: {}",
                    kind.description(),
                    panic_message(payload)
                )
            })
            .and_then(|result| result);
        TaskCompletion { kind, result }
    }
}

pub(crate) struct TaskCompletion {
    kind: TaskKind,
    result: anyhow::Result<()>,
}

pub(crate) fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn spawn_supervised(tasks: &mut JoinSet<TaskCompletion>, task: SupervisedTask) {
    tasks.spawn(task.run());
}

pub(crate) async fn run_until_cancelled<T>(
    cancellation: &CancellationToken,
    future: impl Future<Output = T>,
) -> Option<T> {
    tokio::pin!(future);
    tokio::select! {
        biased;
        () = cancellation.cancelled() => None,
        result = &mut future => Some(result),
    }
}

/// Log a failure or panic of a long-running task when it happens instead of
/// when the agent stops.
pub(crate) fn spawn_background(
    tasks: &mut JoinSet<TaskCompletion>,
    kind: TaskKind,
    future: impl Future<Output = anyhow::Result<()>> + Send + 'static,
) {
    tasks.spawn(async move {
        let completion = SupervisedTask::new(kind, future).run().await;
        if let Err(error) = &completion.result {
            error!(
                task = kind.description(),
                ?error,
                "agent task failed and stays stopped until the agent restarts"
            );
        }
        completion
    });
}

async fn supervise_tasks(
    tasks: &mut JoinSet<TaskCompletion>,
    task_rx: &mut mpsc::Receiver<SupervisedTask>,
    cancellation: &CancellationToken,
) -> anyhow::Result<()> {
    loop {
        tokio::select! {
            biased;
            completion = tasks.join_next() => {
                let Some(completion) = completion else {
                    bail!("agent task group stopped unexpectedly");
                };
                let completion = completion.context("supervised agent task was cancelled")?;
                if completion.kind == TaskKind::Connection {
                    return completion.result;
                }
                match completion.result {
                    Ok(()) => {
                        debug!(task = completion.kind.description(), "agent child task finished");
                    }
                    Err(error) => {
                        warn!(
                            task = completion.kind.description(),
                            ?error,
                            "agent child task failed"
                        );
                    }
                }
            }
            () = cancellation.cancelled() => return Ok(()),
            // The sender can disappear just before the connection task returns.
            // Only its completion carries the session result.
            Some(task) = task_rx.recv() => spawn_supervised(tasks, task),
        }
    }
}

pub(crate) async fn shutdown_tasks(tasks: &mut JoinSet<TaskCompletion>) {
    let graceful = async {
        while let Some(completion) = tasks.join_next().await {
            match completion {
                Ok(TaskCompletion {
                    result: Err(error),
                    kind,
                }) => {
                    debug!(
                        task = kind.description(),
                        ?error,
                        "agent task failed during shutdown"
                    );
                }
                Ok(TaskCompletion { result: Ok(()), .. }) => {}
                Err(error) => warn!(?error, "agent task join failed during shutdown"),
            }
        }
    };
    if tokio::time::timeout(TASK_SHUTDOWN_GRACE, graceful)
        .await
        .is_err()
    {
        warn!("agent tasks did not stop within the shutdown grace period; aborting");
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                warn!(?error, "agent task join failed after abort");
            }
        }
    }
}

/// The connection owns a bounded queue of tasks accepted for this session.
pub(crate) struct SessionTasks {
    tasks: JoinSet<TaskCompletion>,
    task_rx: mpsc::Receiver<SupervisedTask>,
    cancellation: CancellationToken,
}

impl SessionTasks {
    pub(crate) fn spawn<F>(
        capacity: usize,
        cancellation: CancellationToken,
        start: impl FnOnce(mpsc::Sender<SupervisedTask>, CancellationToken) -> F,
    ) -> Self
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let (task_tx, task_rx) = mpsc::channel(capacity);
        let mut tasks = JoinSet::new();
        let connection = start(task_tx, cancellation.clone());
        spawn_supervised(
            &mut tasks,
            SupervisedTask::new(TaskKind::Connection, connection),
        );
        Self {
            tasks,
            task_rx,
            cancellation,
        }
    }

    pub(crate) async fn supervise(&mut self) -> anyhow::Result<()> {
        supervise_tasks(&mut self.tasks, &mut self.task_rx, &self.cancellation).await
    }

    pub(crate) async fn close(mut self) {
        self.cancellation.cancel();
        drop(self.task_rx);
        shutdown_tasks(&mut self.tasks).await;
    }
}

#[cfg(test)]
mod tests {
    use super::SessionTasks;
    use super::SupervisedTask;
    use super::TaskKind;
    use super::run_until_cancelled;
    use super::shutdown_tasks;
    use super::spawn_supervised;
    use anyhow::Context;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use tokio::sync::mpsc;
    use tokio::sync::oneshot;
    use tokio::task::JoinSet;
    use tokio_util::sync::CancellationToken;

    /// A guard in each child must have dropped before shutdown returns.
    #[tokio::test]
    async fn shutdown_awaits_every_supervised_child() {
        struct ActiveGuard(Arc<AtomicUsize>);

        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let active = Arc::new(AtomicUsize::new(0));
        let cancellation = CancellationToken::new();
        let (ready_tx, mut ready_rx) = mpsc::channel(2);
        let mut tasks = JoinSet::new();
        for kind in [TaskKind::SystemInfo, TaskKind::TcpForward] {
            let active = active.clone();
            let cancellation = cancellation.clone();
            let ready_tx = ready_tx.clone();
            spawn_supervised(
                &mut tasks,
                SupervisedTask::new(kind, async move {
                    active.fetch_add(1, Ordering::SeqCst);
                    let _guard = ActiveGuard(active);
                    ready_tx
                        .send(())
                        .await
                        .context("reporting task readiness")?;
                    cancellation.cancelled().await;
                    Ok(())
                }),
            );
        }
        drop(ready_tx);
        ready_rx.recv().await.expect("first task started");
        ready_rx.recv().await.expect("second task started");
        assert_eq!(active.load(Ordering::SeqCst), 2);

        cancellation.cancel();
        shutdown_tasks(&mut tasks).await;
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(tasks.is_empty());
    }

    /// Closing the last sender must not hide a simultaneous connection failure.
    #[tokio::test]
    async fn connection_task_errors_survive_queue_closure() {
        let mut tasks = SessionTasks::spawn(1, CancellationToken::new(), |sender, _| async move {
            drop(sender);
            tokio::task::yield_now().await;
            anyhow::bail!("sentinel connection failure")
        });
        let error = tasks.supervise().await.unwrap_err();
        assert_eq!(error.to_string(), "sentinel connection failure");
        tasks.close().await;
    }

    /// Cancelling startup drops even a future that never wakes.
    #[tokio::test]
    async fn shutdown_cancels_a_stalled_startup_future() {
        struct StartupGuard(Arc<AtomicBool>);

        impl Drop for StartupGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = oneshot::channel();
        let cancellation = CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let task_dropped = dropped.clone();
        let task = tokio::spawn(async move {
            run_until_cancelled(&task_cancellation, async move {
                let _guard = StartupGuard(task_dropped);
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
            })
            .await
        });
        started_rx.await.expect("startup future did not begin");

        cancellation.cancel();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .expect("stalled startup ignored cancellation")
                .expect("startup task panicked"),
            None
        );
        assert!(dropped.load(Ordering::SeqCst));
    }
}
