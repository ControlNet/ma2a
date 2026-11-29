//! Cancellation expiry stays bounded by `CANCEL_GRACE_MS` across wall-clock rollbacks and clock errors.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ma2a_core::{
    EndpointId, RequestId,
    service::{
        AgentId, AgentMessage, AgentTaskId, AgentTaskReason, AgentTaskState, MAX_LOG_LIMIT,
        MessageRole, ProcessId, ProcessSpec, ProcessStart, ProcessState,
    },
};
use ma2a_store::{
    AgentDefinition, AgentOutput, AgentOutputEffect, AgentTaskCreation, NewAgentTask, NewProcess,
    ProcessTransition, Repository, StoreConfig,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::AgentManager;
use crate::{
    RuntimeClock, RuntimeError,
    error::RuntimeErrorKind,
    processes::ProcessManager,
    store::{STORE_CAPACITY, StoreBackend, StoreClient},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

static NEXT_STATE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct StepClock {
    value: Mutex<Result<i64, ()>>,
}

impl StepClock {
    fn new(now_ms: i64) -> Self {
        Self {
            value: Mutex::new(Ok(now_ms)),
        }
    }

    fn set(&self, next: Result<i64, ()>) {
        if let Ok(mut guard) = self.value.lock() {
            *guard = next;
        }
    }
}

impl RuntimeClock for StepClock {
    fn now_ms(&self) -> Result<i64, RuntimeError> {
        let state = *self
            .value
            .lock()
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Clock))?;
        state.map_err(|()| RuntimeError::new(RuntimeErrorKind::Clock))
    }
}

struct CancelEnv {
    dir: PathBuf,
    config: StoreConfig,
    store: StoreClient,
    store_task: tokio::task::JoinHandle<()>,
    shutdown: CancellationToken,
    clock: Arc<StepClock>,
    processes: ProcessManager,
    manager: AgentManager,
    task: AgentTaskId,
}

impl CancelEnv {
    async fn new(label: &str, started_ms: i64) -> TestResult<Self> {
        let serial = NEXT_STATE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{label}-{:x}-{serial}", std::process::id()));
        ma2a_store::create_private_directory(&dir)?;
        let config = StoreConfig::new(&dir);
        let backend = StoreBackend::open(&config)?;
        let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
        let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
        let store = StoreClient::new(sender);
        let local = store.initialize().await?.endpoint_id;
        let task = seed_running_task(&config, local, started_ms)?;

        let shutdown = CancellationToken::new();
        let clock = Arc::new(StepClock::new(started_ms));
        let clock_dyn: Arc<dyn RuntimeClock> = Arc::clone(&clock) as Arc<dyn RuntimeClock>;
        let processes = ProcessManager::new(
            (local, store.clone(), Arc::clone(&clock_dyn)),
            (&dir, None),
            shutdown.clone(),
        );
        let manager = AgentManager::new(
            (local, store.clone(), clock_dyn),
            ((&dir, &dir), processes.clone()),
            shutdown.clone(),
        );
        Ok(Self {
            dir,
            config,
            store,
            store_task,
            shutdown,
            clock,
            processes,
            manager,
            task,
        })
    }

    fn task_state(&self) -> TestResult<(AgentTaskState, Option<AgentTaskReason>)> {
        let record = Repository::open(&self.config)?
            .agent_task(self.task)?
            .ok_or("task missing")?;
        Ok((record.summary.state, record.summary.reason))
    }

    async fn finish(self) -> TestResult {
        self.shutdown.cancel();
        drop(self.manager);
        drop(self.processes);
        self.store.stop().await?;
        self.store_task.await?;
        let _cleanup = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

fn seed_running_task(
    config: &StoreConfig,
    local: EndpointId,
    started_ms: i64,
) -> TestResult<AgentTaskId> {
    let started_u64 = u64::try_from(started_ms)?;
    let spec = ProcessSpec::new(Some("/bin/true".to_owned()), Vec::new(), None)?;
    let start_bytes = ProcessStart::new(spec, true, MAX_LOG_LIMIT)?.to_bytes()?;
    let mut repository = Repository::open(config)?;
    let agent = AgentId::new("cancel-clock-test")?;
    repository.define_agent(
        &AgentDefinition {
            id: agent.clone(),
            description: String::new(),
            start: start_bytes.clone(),
            tools: 0,
            max_tasks: 2,
        },
        1,
    )?;
    repository.set_agent_enabled(&agent, (true, 2))?;
    let generation = repository
        .begin_agent_instance(&agent, started_u64)?
        .into_value()
        .and_then(|record| record.instance)
        .ok_or("missing instance")?
        .generation;
    let pid = ProcessId::from_bytes([0x51; 16]);
    repository.create_process(&NewProcess {
        id: pid,
        binding: (local, RequestId::random()?),
        fingerprint: [0x52; 32],
        start: (&start_bytes, None),
        secret: [0x53; 32],
        created_ms: started_u64,
    })?;
    for (to, at_ms) in [
        (ProcessState::Starting, started_u64),
        (ProcessState::Running, started_u64),
    ] {
        repository.transition_process(
            pid,
            ProcessTransition {
                to,
                reason: None,
                termination: None,
                at_ms,
            },
        )?;
    }
    repository.bind_agent_process((&agent, generation), pid)?;
    repository.apply_agent_output(
        &AgentOutput {
            agent: agent.clone(),
            generation,
            cursor: 1,
            at_ms: started_u64,
        },
        AgentOutputEffect::Ready,
    )?;
    let task_id = AgentTaskId::random()?;
    let AgentTaskCreation::Created(task) = repository
        .create_agent_task(&NewAgentTask {
            id: task_id,
            agent: agent.clone(),
            binding: (local, RequestId::random()?),
            fingerprint: [0x54; 32],
            from_agent: None,
            input: AgentMessage::text(MessageRole::User, "work")?,
            created_ms: started_u64,
        })?
        .into_value()
    else {
        return Err("task was not created".into());
    };
    repository.assign_agent_tasks(&agent, started_u64)?;
    Ok(task.summary.id)
}

#[tokio::test(start_paused = true)]
async fn cancel_expiry_stays_bounded_after_wall_clock_rollback() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-back", base).await?;
    env.manager
        .request_cancel((None, None), (env.task, AgentTaskReason::Requested))
        .await?;

    let rolled_back = base - 3_600_000;
    env.clock.set(Ok(rolled_back));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(9_999)).await;
    env.clock.set(Ok(rolled_back + 9_999));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(1)).await;
    env.clock.set(Ok(rolled_back + 10_000));
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_expiry_stays_bounded_when_clock_errors_after_cancel() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-err", base).await?;
    // Seed cancellation directly in the store so no prior good clock reading is cached.
    Repository::open(&env.config)?
        .request_agent_cancel(env.task, (AgentTaskReason::Requested, u64::try_from(base)?))?;

    env.clock.set(Err(()));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(9_999)).await;
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(1)).await;
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_requested_while_clock_errors_keeps_full_grace_then_expires() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-err2", base).await?;
    env.clock.set(Err(()));
    env.manager.expire_cancels().await;

    tokio::time::advance(Duration::from_secs(50)).await;
    env.manager
        .request_cancel((None, None), (env.task, AgentTaskReason::Requested))
        .await?;

    tokio::time::advance(Duration::from_millis(9_999)).await;
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(1)).await;
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_expiry_ignores_wall_clock_rollback_and_correction_inside_grace() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-corr", base).await?;
    env.manager
        .request_cancel((None, None), (env.task, AgentTaskReason::Requested))
        .await?;

    // Step back 1 h at t = 1 s, then correct back to T + 2 s at t = 2 s.
    tokio::time::advance(Duration::from_secs(1)).await;
    env.clock.set(Ok(base - 3_600_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_secs(1)).await;
    env.clock.set(Ok(base + 2_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    // Must remain live at 9 s monotonic elapsed and expire at 10 s.
    tokio::time::advance(Duration::from_secs(7)).await;
    env.clock.set(Ok(base + 9_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_secs(1)).await;
    env.clock.set(Ok(base + 10_000));
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_expiry_does_not_restart_grace_on_late_wall_clock_rollback() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-late", base).await?;
    env.manager
        .request_cancel((None, None), (env.task, AgentTaskReason::Requested))
        .await?;

    // Advance close to the deadline, then roll the wall clock back 1 h.
    tokio::time::advance(Duration::from_secs(9)).await;
    env.clock.set(Ok(base + 9_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    env.clock.set(Ok(base - 3_600_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    // One more monotonic second finishes the 10 s grace despite the rolled-back wall clock.
    tokio::time::advance(Duration::from_secs(1)).await;
    env.clock.set(Ok(base - 3_599_000));
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_expiry_restart_recovery_respects_persisted_stamp_and_monotonic_deadline()
-> TestResult {
    // Remaining grace from persisted wall stamp: 4 s elapsed -> 6 s remaining, immune to later rollback.
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-rec1", base).await?;
    Repository::open(&env.config)?
        .request_agent_cancel(env.task, (AgentTaskReason::Requested, u64::try_from(base)?))?;
    env.clock.set(Ok(base + 4_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    // Roll back and correct inside the remaining 6 s window.
    tokio::time::advance(Duration::from_secs(1)).await;
    env.clock.set(Ok(base - 3_600_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(4_999)).await;
    env.clock.set(Ok(base + 12_000));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(1)).await;
    env.manager.expire_cancels().await;
    let state1 = env.task_state()?;
    env.finish().await?;
    assert_eq!(
        state1,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );

    // Persisted stamp in the future relative to wall clock at recovery gets full 10 s, not early expiry on correction.
    let env2 = CancelEnv::new("ma2a-ce-rec2", base).await?;
    Repository::open(&env2.config)?.request_agent_cancel(
        env2.task,
        (AgentTaskReason::Requested, u64::try_from(base)?),
    )?;
    env2.clock.set(Ok(base - 3_600_000));
    env2.manager.expire_cancels().await;
    assert_eq!(env2.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_secs(2)).await;
    env2.clock.set(Ok(base + 2_000));
    env2.manager.expire_cancels().await;
    assert_eq!(env2.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_secs(7)).await;
    env2.manager.expire_cancels().await;
    assert_eq!(env2.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_secs(1)).await;
    env2.manager.expire_cancels().await;
    let state2 = env2.task_state()?;
    env2.finish().await?;
    assert_eq!(
        state2,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

fn poll_once<F: std::future::Future + Unpin>(future: &mut F) -> std::task::Poll<F::Output> {
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    std::pin::Pin::new(future).poll(&mut cx)
}

async fn block_store_thread(
    store: &StoreClient,
) -> TestResult<(
    std::sync::mpsc::Sender<()>,
    tokio::task::JoinHandle<Result<(), crate::error::RuntimeError>>,
)> {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker_store = store.clone();
    let blocker = tokio::spawn(async move {
        blocker_store
            .processes(move |_| {
                let _sent = started_tx.send(());
                let _released = release_rx.recv();
            })
            .await
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Channel))
    });
    started_rx.await?;
    Ok((release_tx, blocker))
}

#[tokio::test(start_paused = true)]
async fn cancel_expiry_ignores_wall_clock_step_while_requester_is_held_at_reply() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-hold", base).await?;
    let (release_tx, blocker) = block_store_thread(&env.store).await?;

    let mut cancel_fut = Box::pin(
        env.manager
            .commit_cancel(env.task, AgentTaskReason::Requested),
    );
    assert!(
        poll_once(&mut cancel_fut).is_pending(),
        "commit_cancel should suspend waiting on the blocked Store thread"
    );

    release_tx.send(())?;
    blocker.await??;
    // Flush the FIFO Store channel so commit_cancel has committed and sent its reply,
    // while cancel_fut itself remains unpolled at the commit/reply boundary.
    let _rev = env.store.revision().await?;

    env.clock.set(Ok(base + 30_000));
    env.manager.expire_cancels().await;
    assert_eq!(
        env.task_state()?,
        (AgentTaskState::Running, None),
        "wall-clock step before requester resumes must not prematurely expire a live cancel"
    );

    let (change, _) = cancel_fut.await?;
    assert!(matches!(change, ma2a_store::AgentTaskChange::Changed(_)));

    tokio::time::advance(Duration::from_millis(9_999)).await;
    env.clock.set(Ok(base + 39_999));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(1)).await;
    env.clock.set(Ok(base + 40_000));
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_expiry_keeps_full_monotonic_grace_when_requester_is_dropped() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-drop", base).await?;
    let mut changes = env.manager.subscribe();
    changes.mark_unchanged();
    let (release_tx, blocker) = block_store_thread(&env.store).await?;

    let mut cancel_fut = Box::pin(
        env.manager
            .commit_cancel(env.task, AgentTaskReason::Requested),
    );
    assert!(
        poll_once(&mut cancel_fut).is_pending(),
        "commit_cancel should suspend waiting on the blocked Store thread"
    );
    drop(cancel_fut);

    release_tx.send(())?;
    blocker.await??;
    let _rev = env.store.revision().await?;

    assert!(
        changes.has_changed()?,
        "dropped commit_cancel should still wake watchers once committed"
    );

    env.clock.set(Ok(base + 30_000));
    env.manager.expire_cancels().await;
    assert_eq!(
        env.task_state()?,
        (AgentTaskState::Running, None),
        "dropped requester must still arm the full monotonic grace window"
    );

    tokio::time::advance(Duration::from_millis(9_999)).await;
    env.clock.set(Ok(base + 39_999));
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    tokio::time::advance(Duration::from_millis(1)).await;
    env.clock.set(Ok(base + 40_000));
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}
