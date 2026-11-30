//! Cancellation expiry ends a task after its 10 s grace period, including across restarts.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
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
    processes::ProcessManager,
    store::{STORE_CAPACITY, StoreBackend, StoreClient},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

static NEXT_STATE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct StepClock(AtomicI64);

impl StepClock {
    const fn new(now_ms: i64) -> Self {
        Self(AtomicI64::new(now_ms))
    }

    fn set(&self, next: i64) {
        self.0.store(next, Ordering::Relaxed);
    }
}

impl RuntimeClock for StepClock {
    fn now_ms(&self) -> Result<i64, RuntimeError> {
        Ok(self.0.load(Ordering::Relaxed))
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

#[tokio::test]
async fn a_cancelled_task_ends_after_the_grace() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-grace", base).await?;
    env.manager
        .request_cancel((None, None), (env.task, AgentTaskReason::Requested))
        .await?;

    env.clock.set(base + 9_999);
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    env.clock.set(base + 10_000);
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}

#[tokio::test]
async fn a_task_cancelled_before_a_restart_ends_after_the_restart() -> TestResult {
    let base = 1_700_000_000_000;
    let env = CancelEnv::new("ma2a-ce-restart", base).await?;
    // Seed a cancellation persisted before this manager started.
    Repository::open(&env.config)?
        .request_agent_cancel(env.task, (AgentTaskReason::Requested, u64::try_from(base)?))?;

    env.clock.set(base + 4_000);
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    env.clock.set(base + 9_999);
    env.manager.expire_cancels().await;
    assert_eq!(env.task_state()?, (AgentTaskState::Running, None));

    env.clock.set(base + 10_000);
    env.manager.expire_cancels().await;
    let state = env.task_state()?;
    env.finish().await?;

    assert_eq!(
        state,
        (AgentTaskState::Cancelled, Some(AgentTaskReason::Requested))
    );
    Ok(())
}
