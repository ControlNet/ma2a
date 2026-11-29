//! An Agent manager over a real Store holding one running task, stopped on demand.

use std::{path::PathBuf, sync::Arc, time::Duration};

use ma2a_core::{
    RequestId,
    service::{
        AgentId, AgentMessage, AgentReply, AgentTaskId, AgentTaskReason, AgentTaskState, FrameKind,
        MAX_LOG_LIMIT, MessageRole, ProcessId, ProcessSpec, ProcessStart, ServiceError,
    },
};
use ma2a_services::{FrameReader, FrameWriter};
use ma2a_store::{
    AgentDefinition, AgentOutput, AgentOutputEffect, AgentTaskCreation, NewAgentTask, Repository,
    StoreConfig,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::AgentManager;
use crate::{
    clock::SystemClock,
    processes::ProcessManager,
    store::{STORE_CAPACITY, StoreBackend, StoreClient},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Bit of the `agent` tool family.
const AGENT_TOOLS: u8 = 32;

struct Live {
    dir: PathBuf,
    config: StoreConfig,
    store: StoreClient,
    store_task: tokio::task::JoinHandle<()>,
    manager: AgentManager,
    shutdown: CancellationToken,
    agent: AgentId,
    generation: u64,
    task: AgentTaskId,
}

impl Live {
    async fn new() -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let dir = std::env::temp_dir().join(format!("ma2a-live-{}", u64::from_le_bytes(nonce)));
        std::fs::create_dir(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(windows)]
        ma2a_store::protect_private_directory(&dir, "test state directory")?;
        let dir = std::fs::canonicalize(&dir)?;
        let config = StoreConfig::new(&dir);
        let backend = StoreBackend::open(&config)?;
        let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
        let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
        let store = StoreClient::new(sender);
        let local = store.initialize().await?.endpoint_id;
        let agent = AgentId::new("helper")?;
        let (generation, task) = running(&config, (&agent, local))?;
        let shutdown = CancellationToken::new();
        let processes = ProcessManager::new(
            (local, store.clone(), Arc::new(SystemClock)),
            (&dir, None),
            shutdown.clone(),
        );
        let manager = AgentManager::new(
            (local, store.clone(), Arc::new(SystemClock)),
            ((&dir, &dir), processes),
            shutdown.clone(),
        );
        Ok(Self {
            dir,
            config,
            store,
            store_task,
            manager,
            shutdown,
            agent,
            generation,
            task,
        })
    }

    /// Records one pending tool call of the running task, as its instance's output.
    fn call(&self, (call, name, args): (&str, &str, &serde_json::Value)) -> TestResult {
        let output = AgentOutput {
            agent: self.agent.clone(),
            generation: self.generation,
            cursor: 100,
            at_ms: 3_000,
        };
        let effect = AgentOutputEffect::ToolCall {
            task: self.task,
            call: call.to_owned(),
            name: name.to_owned(),
            request: serde_json::to_vec(args)?,
            rejection: b"{\"error\":{\"code\":\"concurrency_exceeded\"}}".to_vec(),
        };
        Repository::open(&self.config)?.apply_agent_output(&output, effect)?;
        Ok(())
    }

    async fn finish(self) -> TestResult {
        drop(self.manager);
        self.store.stop().await?;
        self.store_task.await?;
        let _cleanup = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

/// Defines and starts `agent` with a ready instance, and gives it one running task.
fn running(
    config: &StoreConfig,
    (agent, creator): (&AgentId, ma2a_core::EndpointId),
) -> TestResult<(u64, AgentTaskId)> {
    let mut repository = Repository::open(config)?;
    let spec = ProcessSpec::new(Some("/bin/true".to_owned()), Vec::new(), None)?;
    let definition = AgentDefinition {
        id: agent.clone(),
        description: String::new(),
        start: ProcessStart::new(spec, true, MAX_LOG_LIMIT)?.to_bytes()?,
        tools: AGENT_TOOLS,
        max_tasks: 1,
    };
    repository.define_agent(&definition, 1)?;
    repository.set_agent_enabled(agent, (true, 2))?;
    let generation = repository
        .begin_agent_instance(agent, 3)?
        .into_value()
        .and_then(|record| record.instance)
        .ok_or("no instance began")?
        .generation;
    repository.bind_agent_process((agent, generation), ProcessId::from_bytes([4; 16]))?;
    let ready = AgentOutput {
        agent: agent.clone(),
        generation,
        cursor: 1,
        at_ms: 5,
    };
    repository.apply_agent_output(&ready, AgentOutputEffect::Ready)?;
    let task = NewAgentTask {
        id: AgentTaskId::random()?,
        agent: agent.clone(),
        binding: (creator, RequestId::random()?),
        fingerprint: [6; 32],
        from_agent: None,
        input: AgentMessage::text(MessageRole::User, "work")?,
        created_ms: 7,
    };
    let AgentTaskCreation::Created(record) = repository.create_agent_task(&task)?.into_value()
    else {
        return Err("the task was not created".into());
    };
    repository.assign_agent_tasks(agent, 8)?;
    Ok((generation, record.summary.id))
}

#[tokio::test]
async fn a_cancellation_waiting_for_its_agent_ends_when_the_operation_stops() -> TestResult {
    // Given: a running task whose Agent never confirms a cancellation.
    let live = Live::new().await?;
    let stop = CancellationToken::new();
    let stopper = stop.clone();
    let _stopping = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stopper.cancel();
    });

    // When: the operation is stopped while the cancellation waits.
    let request = (live.task, AgentTaskReason::Requested, &stop);
    let cancelled = tokio::time::timeout(
        Duration::from_secs(5),
        live.manager.cancel((None, None), request),
    )
    .await;

    // Then: the answer is at once, and says the end is not known.
    live.finish().await?;
    assert_eq!(
        cancelled
            .map_err(|_| "the cancellation outlived its operation")?
            .err(),
        Some(ServiceError::OutcomeUnknown)
    );
    Ok(())
}

#[tokio::test]
async fn a_tool_call_cut_short_by_shutdown_stays_pending() -> TestResult {
    // Given: a pending call that waits for this Runtime's local API, which never binds.
    let live = Live::new().await?;
    let args = serde_json::json!({
        "endpoint": crate::agents::convert::hex(iroh::SecretKey::generate().public().as_bytes()),
        "agent": "other",
        "task": AgentTaskId::random()?.to_string(),
    });
    live.call(("c1", "agent.get", &args))?;
    live.manager.run_tool((live.task, "c1".to_owned()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    // When: the daemon shuts down.
    live.shutdown.cancel();
    live.manager.0.tasks.close();
    let drained = tokio::time::timeout(Duration::from_secs(2), live.manager.0.tasks.wait()).await;

    // Then: the call ends at once with no answer, so a restart runs it again.
    let recorded = Repository::open(&live.config)?.tool_call((live.task, "c1"))?;
    live.finish().await?;
    drained.map_err(|_| "the call outlived the shutdown")?;
    let recorded = recorded.ok_or("the call was not recorded")?;
    assert_eq!(
        recorded.result, None,
        "the shutdown became the call's answer"
    );
    Ok(())
}

#[tokio::test]
async fn a_committed_cancellation_whose_wait_loses_the_store_is_of_unknown_outcome() -> TestResult {
    // Given: a running task whose cancellation is recorded and waits for its Agent.
    let live = Live::new().await?;
    let (manager, task) = (live.manager.clone(), live.task);
    let cancelling = tokio::spawn(async move {
        let stop = CancellationToken::new();
        let request = (task, AgentTaskReason::Requested, &stop);
        manager.cancel((None, None), request).await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while Repository::open(&live.config)?
        .agent_task(task)?
        .is_some_and(|record| record.cancel.is_none())
    {
        assert!(tokio::time::Instant::now() < deadline, "never recorded");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // When: the store stops, and a change wakes the wait to read the task again.
    live.store.stop().await?;
    live.manager.changed();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), cancelling).await??;

    // Then: the request stands, so its end is unknown rather than refused as if nothing
    // happened.
    drop(live.manager);
    live.store_task.await?;
    let _cleanup = std::fs::remove_dir_all(&live.dir);
    assert_eq!(cancelled.err(), Some(ServiceError::OutcomeUnknown));
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artifact_blob_that_is_no_regular_file_is_refused_without_waiting() -> TestResult {
    // Given: a published artifact whose blob path holds a FIFO nobody writes to.
    let live = Live::new().await?;
    let artifact =
        ma2a_core::service::ArtifactRef::new(("report.txt", "text/plain"), (16, [5; 32]))?;
    Repository::open(&live.config)?.add_agent_artifact(live.task, (&artifact, 10))?;
    let blobs = live.dir.join("agents-v1").join("blobs");
    std::fs::create_dir_all(&blobs)?;
    let blob = blobs.join(crate::agents::convert::hex(&[5; 32]));
    let made = std::process::Command::new("mkfifo").arg(&blob).status()?;
    assert!(made.success(), "mkfifo failed");

    // When
    let read = live
        .manager
        .read_artifact((None, None), ((live.task, "report.txt"), 0));
    let read = tokio::time::timeout(Duration::from_secs(2), read).await;
    if read.is_err() {
        // Release the read still blocked on the FIFO, so the test can end.
        let _writer = std::fs::OpenOptions::new().write(true).open(&blob)?;
    }

    // Then: the blob is a broken store, answered at once.
    live.finish().await?;
    assert_eq!(
        read.map_err(|_| "the read waited on the FIFO")?.err(),
        Some(ServiceError::Internal)
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artifact_blob_that_is_a_link_is_refused_even_to_content_of_its_size() -> TestResult {
    // Given: a published artifact whose blob path is a link to an unrelated file of its size.
    let live = Live::new().await?;
    let artifact =
        ma2a_core::service::ArtifactRef::new(("report.txt", "text/plain"), (16, [6; 32]))?;
    Repository::open(&live.config)?.add_agent_artifact(live.task, (&artifact, 10))?;
    let blobs = live.dir.join("agents-v1").join("blobs");
    std::fs::create_dir_all(&blobs)?;
    let unrelated = live.dir.join("unrelated");
    std::fs::write(&unrelated, b"unrelated secret")?;
    std::os::unix::fs::symlink(
        &unrelated,
        blobs.join(crate::agents::convert::hex(&[6; 32])),
    )?;

    // When
    let read = live
        .manager
        .read_artifact((None, None), ((live.task, "report.txt"), 0))
        .await;

    // Then: no byte of the linked file is answered as the artifact.
    live.finish().await?;
    assert_eq!(read.err(), Some(ServiceError::Internal));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_staging_file_that_vanishes_during_a_sweep_leaves_the_rest_swept() -> TestResult {
    // Given: old orphan blobs, and staging files that appear and vanish meanwhile, as
    // publications outside the sweep's lock make them.
    let live = Live::new().await?;
    let blobs = live.dir.join("agents-v1").join("blobs");
    std::fs::create_dir_all(&blobs)?;
    let old = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    let churning = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let churn = {
        let (blobs, churning) = (blobs.clone(), Arc::clone(&churning));
        std::thread::spawn(move || {
            let mut serial = 0_u64;
            while churning.load(std::sync::atomic::Ordering::Relaxed) {
                let staging = blobs.join(format!(".staging-{}", serial % 64));
                let _created = std::fs::write(&staging, b"x");
                let _removed = std::fs::remove_file(&staging);
                serial += 1;
            }
        })
    };

    // When: the sweep runs again and again.
    let mut kept = 0;
    for round in 0..200 {
        let orphans: Vec<_> = (0..16)
            .map(|index| blobs.join(format!("{round:04}{index:02}")))
            .collect();
        for orphan in &orphans {
            std::fs::File::create(orphan)?.set_modified(old)?;
        }
        live.manager.collect_blobs().await;
        kept += orphans.iter().filter(|orphan| orphan.exists()).count();
    }
    churning.store(false, std::sync::atomic::Ordering::Relaxed);
    churn.join().map_err(|_| "the churn thread panicked")?;

    // Then: every orphan went, whatever vanished beside it.
    live.finish().await?;
    assert_eq!(kept, 0);
    Ok(())
}

#[tokio::test]
async fn a_watch_hears_its_cancellation_while_history_is_still_sent() -> TestResult {
    // Given: an ended task with far more retained events than one batch read.
    let live = Live::new().await?;
    let mut repository = Repository::open(&live.config)?;
    let output = |cursor| AgentOutput {
        agent: live.agent.clone(),
        generation: live.generation,
        cursor,
        at_ms: 3_000,
    };
    for cursor in 100..300 {
        let note = AgentMessage::text(MessageRole::Agent, "note")?;
        let effect = AgentOutputEffect::Message(live.task, note);
        repository.apply_agent_output(&output(cursor), effect)?;
    }
    let ended = AgentOutputEffect::State {
        task: live.task,
        state: AgentTaskState::Completed,
        message: None,
        error: None,
    };
    repository.apply_agent_output(&output(300), ended)?;

    // When: the caller cancels the watch once it is accepted, and reads what follows.
    let (caller, host) = tokio::io::duplex(1_024);
    let (caller_read, caller_write) = tokio::io::split(caller);
    let (mut caller_reader, mut caller_writer) = (
        FrameReader::new(caller_read),
        FrameWriter::new(caller_write),
    );
    let (host_read, host_write) = tokio::io::split(host);
    let (mut host_reader, mut host_writer) =
        (FrameReader::new(host_read), FrameWriter::new(host_write));
    let stop = CancellationToken::new();
    let watched = live.manager.watch(
        ((None, None), &stop, (live.task, 0)),
        (&mut host_reader, &mut host_writer),
    );
    let caller = async {
        let accept = caller_reader.next().await?.ok_or("no accept")?;
        assert_eq!(accept.kind(), FrameKind::Accept);
        caller_writer.frame(FrameKind::Cancel, &[]).await?;
        caller_writer.flush().await?;
        let mut events = 0;
        loop {
            let frame = caller_reader.next().await?.ok_or("no outcome")?;
            if frame.kind() != FrameKind::Data {
                let outcome = AgentReply::decode_outcome(frame.payload())?;
                return Ok::<_, Box<dyn std::error::Error + Send + Sync>>((events, outcome));
            }
            events += 1;
        }
    };
    let (_report, read) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(watched, caller)
    })
    .await?;
    let (events, outcome) = read?;

    // Then: the watch ends cancelled, without sending the rest of the history first.
    live.finish().await?;
    assert_eq!(outcome, Err(ServiceError::Cancelled));
    assert!(
        events < 200,
        "{events} events were sent after the cancellation"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_fails_its_task_at_the_event_bound_is_a_committed_send() -> TestResult {
    // Given: a running task with room for no more durable events.
    let live = Live::new().await?;
    let mut repository = Repository::open(&live.config)?;
    for cursor in 0..u64::from(ma2a_store::MAX_DURABLE_EVENTS) - 2 {
        let output = AgentOutput {
            agent: live.agent.clone(),
            generation: live.generation,
            cursor: 10 + cursor,
            at_ms: 3_000,
        };
        let note = AgentMessage::text(MessageRole::Agent, "note")?;
        repository.apply_agent_output(&output, AgentOutputEffect::Message(live.task, note))?;
    }
    let before = repository.revision()?;

    // When: the operator sends one more message.
    let message = AgentMessage::text(MessageRole::User, "more")?;
    let sent = live.manager.send((None, None), (live.task, message)).await;

    // Then: the send is answered as having failed the task at the revision it committed, not
    // as a send to a task that had already ended.
    let after = repository.revision()?;
    let state = repository.agent_task(live.task)?.ok_or("missing")?.summary;
    live.finish().await?;
    assert!(matches!(sent, Ok(super::Sent::FailedTask(revision)) if revision == after));
    assert_eq!(after, before + 1);
    assert_eq!(state.reason, Some(AgentTaskReason::Limit));
    Ok(())
}

/// Watches `live`'s task from the start until the watch ends, the caller having sent `data`
/// on it; the kinds of the frames the caller read after `accept`, and the outcome among them.
async fn watched(
    live: &Live,
    stop: &CancellationToken,
    data: Option<&[u8]>,
) -> TestResult<(Vec<FrameKind>, Option<Result<AgentReply, ServiceError>>)> {
    let (caller, host) = tokio::io::duplex(1 << 16);
    let (caller_read, caller_write) = tokio::io::split(caller);
    let (mut caller_reader, mut caller_writer) = (
        FrameReader::new(caller_read),
        FrameWriter::new(caller_write),
    );
    let (host_read, host_write) = tokio::io::split(host);
    let (mut host_reader, mut host_writer) =
        (FrameReader::new(host_read), FrameWriter::new(host_write));
    if let Some(data) = data {
        caller_writer
            .data(ma2a_core::service::Channel::Input, data)
            .await?;
        caller_writer.flush().await?;
    }
    let watch = live.manager.watch(
        ((None, None), stop, (live.task, 0)),
        (&mut host_reader, &mut host_writer),
    );
    tokio::time::timeout(Duration::from_secs(10), watch).await?;
    drop((host_reader, host_writer));
    let accept = caller_reader.next().await?.ok_or("no accept")?;
    assert_eq!(accept.kind(), FrameKind::Accept);
    let (mut kinds, mut outcome) = (Vec::new(), None);
    while let Some(frame) = caller_reader.next().await? {
        kinds.push(frame.kind());
        if frame.kind() == FrameKind::Outcome {
            outcome = Some(AgentReply::decode_outcome(frame.payload())?);
        }
    }
    Ok((kinds, outcome))
}

#[tokio::test]
async fn a_watch_the_runtime_stops_ends_unavailable() -> TestResult {
    // Given: a running task with an event to send, and a Runtime that is stopping.
    let live = Live::new().await?;
    let stop = CancellationToken::new();
    stop.cancel();

    // When
    let (kinds, outcome) = watched(&live, &stop, None).await?;

    // Then: the caller is told the watch ended unavailable, not left with a broken stream.
    live.finish().await?;
    assert_eq!(kinds.last(), Some(&FrameKind::Outcome));
    assert_eq!(outcome, Some(Err(ServiceError::Unavailable)));
    Ok(())
}

#[tokio::test]
async fn a_watch_given_anything_but_cancel_ends_invalid_input() -> TestResult {
    // Given: a running task, whose watcher sends data on its watch.
    let live = Live::new().await?;
    let stop = CancellationToken::new();

    // When
    let (_, outcome) = watched(&live, &stop, Some(b"more")).await?;

    // Then
    live.finish().await?;
    assert_eq!(outcome, Some(Err(ServiceError::InvalidInput)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_answer_the_store_refused_once_is_recorded_when_it_recovers() -> TestResult {
    // Given: a pending call of a tool that does not exist, answered at once without any
    // effect, while the Store refuses every change to a tool call.
    let live = Live::new().await?;
    live.call(("c1", "no.such.tool", &serde_json::json!({})))?;
    let sql = rusqlite::Connection::open(live.config.database_path())?;
    sql.execute_batch(
        "CREATE TRIGGER test_tool_answer_failure BEFORE UPDATE ON agent_tool_calls
         BEGIN SELECT RAISE(ABORT, 'injected tool answer failure'); END;",
    )?;

    // When: the call runs, and the Store recovers after the answer was refused.
    live.manager.run_tool((live.task, "c1".to_owned()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    sql.execute_batch("DROP TRIGGER test_tool_answer_failure;")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let recorded = loop {
        let call = Repository::open(&live.config)?.tool_call((live.task, "c1"))?;
        if let Some(result) = call.and_then(|call| call.result) {
            break Some(result);
        }
        if tokio::time::Instant::now() >= deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // Then: the answer the call already computed is recorded, without a restart.
    live.finish().await?;
    let recorded = recorded.ok_or("the answer was never recorded")?;
    assert!(String::from_utf8(recorded)?.contains("invalid_tool"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ready_instance_is_not_overdue_while_the_store_fails_for_a_moment() -> TestResult {
    // Given: a ready instance, and a Store whose reads of instances fail for a moment.
    let live = Live::new().await?;
    let sql = rusqlite::Connection::open(live.config.database_path())?;
    sql.execute_batch("ALTER TABLE agent_instances RENAME TO agent_instances_away;")?;
    let restoring = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        sql.execute_batch("ALTER TABLE agent_instances_away RENAME TO agent_instances;")
    });

    // When: its ready deadline asks whether it is ready.
    let overdue = tokio::time::timeout(
        Duration::from_secs(10),
        live.manager.overdue(&live.agent, live.generation),
    )
    .await;

    // Then: a failed read is no reason to end it.
    restoring.await??;
    live.finish().await?;
    assert_eq!(overdue.ok(), Some(false));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_instance_is_still_followed_while_the_store_fails_for_a_moment() -> TestResult {
    // Given: a live instance, and a Store whose reads of instances fail for a moment.
    let live = Live::new().await?;
    let sql = rusqlite::Connection::open(live.config.database_path())?;
    sql.execute_batch("ALTER TABLE agent_instances RENAME TO agent_instances_away;")?;
    let restoring = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        sql.execute_batch("ALTER TABLE agent_instances_away RENAME TO agent_instances;")
    });

    // When: its link looks the instance up before reaching its supervisor.
    let found = tokio::time::timeout(
        Duration::from_secs(10),
        live.manager.live_instance(&live.agent, live.generation),
    )
    .await;

    // Then: a failed read is no reason to stop following it.
    restoring.await??;
    let generation = live.generation;
    live.finish().await?;
    assert_eq!(
        found.ok().flatten().map(|instance| instance.generation),
        Some(generation)
    );
    Ok(())
}

#[tokio::test]
async fn a_task_and_its_artifacts_are_read_as_of_one_moment() -> TestResult {
    // Given: a running task, its newest event, and a store thread held until it is released.
    let live = Live::new().await?;
    let before = Repository::open(&live.config)?
        .agent_task(live.task)?
        .ok_or("no task")?
        .summary
        .last_seq;
    let (release, held) = std::sync::mpsc::channel::<()>();
    let store = live.store.clone();
    let holding = tokio::spawn(async move { store.processes(move |_| held.recv()).await });
    tokio::task::yield_now().await;

    // When: the task is read, and an artifact published between the reads the store queued.
    let (manager, task) = (live.manager.clone(), live.task);
    let reading = tokio::spawn(async move { manager.details((None, None), task).await });
    tokio::task::yield_now().await;
    let artifact =
        ma2a_core::service::ArtifactRef::new(("report.txt", "text/plain"), (16, [5; 32]))?;
    let store = live.store.clone();
    let publishing = tokio::spawn(async move {
        store
            .processes(move |repository| repository.add_agent_artifact(task, (&artifact, 10)))
            .await
    });
    tokio::task::yield_now().await;
    release.send(())?;
    let _held = holding.await?;
    publishing.await???;
    let details = reading.await??;

    // Then: the artifact is listed exactly when the task's newest event counts it.
    live.finish().await?;
    let seen = (details.artifacts.len(), details.summary.last_seq);
    assert!(
        seen == (0, before) || seen == (1, before + 1),
        "{seen:?} after {before}"
    );
    Ok(())
}

/// Records the bound Process `[4; 16]` as exited in the Store.
fn record_ended_process(live: &Live, process: ProcessId) -> TestResult {
    use ma2a_core::service::{ProcessState, Termination};
    use ma2a_store::{NewProcess, ProcessTransition};

    let mut repository = Repository::open(&live.config)?;
    let local = repository.endpoint()?.ok_or("no endpoint")?.endpoint_id();
    let spec = ProcessSpec::new(Some("/bin/true".to_owned()), Vec::new(), None)?;
    let start = ProcessStart::new(spec, true, MAX_LOG_LIMIT)?.to_bytes()?;
    let new = NewProcess {
        id: process,
        binding: (local, RequestId::random()?),
        fingerprint: [7; 32],
        start: (&start, None),
        secret: [8; 32],
        created_ms: 3,
    };
    repository.create_process(&new)?;
    for (to, termination, at_ms) in [
        (ProcessState::Starting, None, 4),
        (ProcessState::Running, None, 5),
        (ProcessState::Exited, Some(Termination::Exited(0)), 9),
    ] {
        repository.transition_process(
            process,
            ProcessTransition {
                to,
                reason: None,
                termination,
                at_ms,
            },
        )?;
    }
    Ok(())
}

/// Records the bound Process `[4; 16]` as exited and writes `records` to its durable log.
fn write_ended_instance_log(
    live: &Live,
    records: &[(ma2a_core::service::Channel, &[u8])],
) -> TestResult {
    use ma2a_services::supervisor::{log::LogWriter, log_directory};

    let process = ProcessId::from_bytes([4; 16]);
    record_ended_process(live, process)?;
    let dir = live.dir.join("processes-v1").join(process.to_string());
    let mut log = LogWriter::create(&log_directory(&dir), u64::from(MAX_LOG_LIMIT))?;
    for (channel, bytes) in records {
        log.append(*channel, bytes)?;
    }
    log.sync()?;
    Ok(())
}

#[tokio::test]
async fn an_ended_instance_drains_unread_stdout_before_concluding() -> TestResult {
    // Given: a live instance at cursor 1 whose Process already exited after writing a
    // stderr line and a final `completed` line with an inline result, plus a queued task.
    let live = Live::new().await?;
    let mut repository = Repository::open(&live.config)?;
    let local = repository.endpoint()?.ok_or("no endpoint")?.endpoint_id();
    let queued_task = NewAgentTask {
        id: AgentTaskId::random()?,
        agent: live.agent.clone(),
        binding: (local, RequestId::random()?),
        fingerprint: [9; 32],
        from_agent: None,
        input: AgentMessage::text(MessageRole::User, "next")?,
        created_ms: 8,
    };
    let AgentTaskCreation::Created(queued) =
        repository.create_agent_task(&queued_task)?.into_value()
    else {
        return Err("queued task was not created".into());
    };
    drop(repository);

    let completed = serde_json::json!({
        "t": "state",
        "task": live.task.to_string(),
        "state": "completed",
        "message": {"role": "agent", "parts": [{"kind": "text", "text": "drained result"}]},
    });
    let mut payload = serde_json::to_vec(&completed)?;
    payload.push(b'\n');
    write_ended_instance_log(
        &live,
        &[
            (ma2a_core::service::Channel::Output, b"\n"),
            (ma2a_core::service::Channel::Error, b"stderr note\n"),
            (ma2a_core::service::Channel::Output, &payload),
        ],
    )?;

    // When: the link follows the ended instance.
    tokio::time::timeout(
        Duration::from_secs(5),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;

    // Then: the unread completion applied, the queued task stayed queued for the next
    // instance, and the ended instance is concluded.
    let repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    let queued_record = repository
        .agent_task(queued.summary.id)?
        .ok_or("missing queued")?;
    let instance = repository
        .agent(&live.agent)?
        .and_then(|agent| agent.instance)
        .ok_or("missing instance")?;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Completed);
    assert_eq!(
        record.result,
        Some(AgentMessage::text(MessageRole::Agent, "drained result")?)
    );
    assert_eq!(queued_record.summary.state, AgentTaskState::Queued);
    assert!(!instance.is_live());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_store_failure_during_ended_drain_retries_before_concluding() -> TestResult {
    // Given: an ended instance with an unread `completed` line while the Store briefly rejects
    // task event writes.
    let live = Live::new().await?;
    let completed = serde_json::json!({
        "t": "state",
        "task": live.task.to_string(),
        "state": "completed",
        "message": {"role": "agent", "parts": [{"kind": "text", "text": "retried result"}]},
    });
    let mut payload = serde_json::to_vec(&completed)?;
    payload.push(b'\n');
    write_ended_instance_log(
        &live,
        &[
            (ma2a_core::service::Channel::Output, b"\n"),
            (ma2a_core::service::Channel::Output, &payload),
        ],
    )?;
    let sql = rusqlite::Connection::open(live.config.database_path())?;
    sql.execute_batch("ALTER TABLE agent_task_events RENAME TO agent_task_events_away;")?;
    let restoring = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        sql.execute_batch("ALTER TABLE agent_task_events_away RENAME TO agent_task_events;")
    });

    // When: the link follows the instance through the transient failure.
    tokio::time::timeout(
        Duration::from_secs(10),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;
    restoring.await??;

    // Then: the link retried instead of concluding early, and the task completed.
    let record = Repository::open(&live.config)?
        .agent_task(live.task)?
        .ok_or("missing task")?;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Completed);
    assert_eq!(
        record.result,
        Some(AgentMessage::text(MessageRole::Agent, "retried result")?)
    );
    Ok(())
}

#[tokio::test]
async fn a_watch_stopped_mid_event_frame_finishes_the_frame_and_sends_unavailable() -> TestResult {
    use tokio::io::AsyncReadExt as _;

    // Given: a running task with enough queued events to block `writer.data` over a small pipe.
    let live = Live::new().await?;
    let mut repository = Repository::open(&live.config)?;
    let body = "x".repeat(512);
    for cursor in 100..116 {
        let note = AgentMessage::text(MessageRole::Agent, &body)?;
        repository.apply_agent_output(
            &AgentOutput {
                agent: live.agent.clone(),
                generation: live.generation,
                cursor,
                at_ms: 3_000,
            },
            AgentOutputEffect::Message(live.task, note),
        )?;
    }

    let (caller, host) = tokio::io::duplex(256);
    let (caller_read, caller_write) = tokio::io::split(caller);
    let (mut caller_reader, _caller_writer) = (
        FrameReader::new(caller_read),
        FrameWriter::new(caller_write),
    );
    let (host_read, host_write) = tokio::io::split(host);
    let (mut host_reader, mut host_writer) =
        (FrameReader::new(host_read), FrameWriter::new(host_write));
    let stop = CancellationToken::new();
    let watched = async {
        let report = live
            .manager
            .watch(
                ((None, None), &stop, (live.task, 0)),
                (&mut host_reader, &mut host_writer),
            )
            .await;
        drop((host_reader, host_writer));
        report
    };

    // When: the caller reads `accept` and the start of the first `data` frame, then Runtime
    // stops while the rest of that frame is still blocked, and the caller drains the stream.
    let caller = async {
        let accept = caller_reader.next().await?.ok_or("no accept")?;
        assert_eq!(accept.kind(), FrameKind::Accept);
        let mut caller_read = caller_reader.into_inner();
        let mut head = [0_u8; 8];
        caller_read.read_exact(&mut head).await?;
        stop.cancel();
        let mut bytes = head.to_vec();
        caller_read.read_to_end(&mut bytes).await?;
        let mut frames = FrameReader::new(bytes.as_slice());
        let first = frames.next().await?.ok_or("missing first data frame")?;
        assert_eq!(first.kind(), FrameKind::Data);
        let mut outcome = None;
        while let Some(frame) = frames.next().await? {
            if frame.kind() == FrameKind::Outcome {
                outcome = Some(AgentReply::decode_outcome(frame.payload())?);
            }
        }
        TestResult::Ok(outcome)
    };
    let (report, outcome) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(watched, caller)
    })
    .await?;

    // Then: the started frame finished cleanly and `Outcome(Unavailable)` followed.
    live.finish().await?;
    assert_eq!(
        report.end,
        ma2a_services::OperationEnd::Failed(ServiceError::Unavailable)
    );
    assert_eq!(outcome?, Some(Err(ServiceError::Unavailable)));
    Ok(())
}

#[tokio::test]
async fn a_watch_hears_caller_cancel_and_eof_while_event_write_is_blocked() -> TestResult {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    for send_cancel in [true, false] {
        let live = Live::new().await?;
        let after = {
            let mut repository = Repository::open(&live.config)?;
            let initial = repository.agent_task_events(live.task, (0, 64))?;
            let after = initial.last().map_or(0, |event| event.seq);
            let body = "y".repeat(512);
            for cursor in 100..116 {
                let note = AgentMessage::text(MessageRole::Agent, &body)?;
                repository.apply_agent_output(
                    &AgentOutput {
                        agent: live.agent.clone(),
                        generation: live.generation,
                        cursor,
                        at_ms: 3_000,
                    },
                    AgentOutputEffect::Message(live.task, note),
                )?;
            }
            after
        };

        let (caller, host) = tokio::io::duplex(256);
        let (caller_read, caller_write) = tokio::io::split(caller);
        let (mut caller_reader, mut caller_writer) = (
            FrameReader::new(caller_read),
            FrameWriter::new(caller_write),
        );
        let (host_read, host_write) = tokio::io::split(host);
        let (mut host_reader, mut host_writer) =
            (FrameReader::new(host_read), FrameWriter::new(host_write));
        let stop = CancellationToken::new();
        let watched = async {
            let report = live
                .manager
                .watch(
                    ((None, None), &stop, (live.task, after)),
                    (&mut host_reader, &mut host_writer),
                )
                .await;
            drop((host_reader, host_writer));
            report
        };

        let caller = async {
            let accept = caller_reader.next().await?.ok_or("no accept")?;
            assert_eq!(accept.kind(), FrameKind::Accept);
            let mut caller_read = caller_reader.into_inner();
            let mut head = [0_u8; 8];
            caller_read.read_exact(&mut head).await?;
            if send_cancel {
                caller_writer.frame(FrameKind::Cancel, &[]).await?;
                caller_writer.flush().await?;
            } else {
                caller_writer.get_mut().shutdown().await?;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut bytes = head.to_vec();
            caller_read.read_to_end(&mut bytes).await?;
            let mut frames = FrameReader::new(bytes.as_slice());
            let mut data_frames = 0_usize;
            let mut outcome = None;
            while let Some(frame) = frames.next().await? {
                match frame.kind() {
                    FrameKind::Data => data_frames += 1,
                    FrameKind::Outcome => {
                        outcome = Some(AgentReply::decode_outcome(frame.payload())?);
                    }
                    other => return Err(format!("unexpected frame {other:?}").into()),
                }
            }
            TestResult::Ok((data_frames, outcome))
        };
        let (report, caller_res) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(watched, caller)
        })
        .await?;
        let (data_frames, outcome) = caller_res?;
        live.finish().await?;
        assert_eq!(
            report.end,
            ma2a_services::OperationEnd::Failed(ServiceError::Cancelled)
        );
        assert_eq!(
            data_frames, 1,
            "watch kept sending {data_frames} events after caller cancel/EOF"
        );
        assert_eq!(outcome, Some(Err(ServiceError::Cancelled)));
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_log_read_failure_during_ended_drain_retries_before_concluding() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    struct RestorePermissions(PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _restored =
                std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    // Given: an ended instance with an unread `completed` line while its log directory is
    // temporarily unreadable.
    let live = Live::new().await?;
    let completed = serde_json::json!({
        "t": "state",
        "task": live.task.to_string(),
        "state": "completed",
        "message": {"role": "agent", "parts": [{"kind": "text", "text": "retried log result"}]},
    });
    let mut payload = serde_json::to_vec(&completed)?;
    payload.push(b'\n');
    write_ended_instance_log(
        &live,
        &[
            (ma2a_core::service::Channel::Output, b"\n"),
            (ma2a_core::service::Channel::Output, &payload),
        ],
    )?;
    let log_dir = ma2a_services::supervisor::log_directory(
        &live
            .dir
            .join("processes-v1")
            .join(ProcessId::from_bytes([4; 16]).to_string()),
    );
    std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o000))?;
    let restore = RestorePermissions(log_dir.clone());
    let restoring = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o700))
    });

    // When: the link follows the instance through the transient filesystem failure.
    tokio::time::timeout(
        Duration::from_secs(10),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;
    restoring.await??;
    drop(restore);

    // Then: the link retried from the durable cursor instead of concluding early, and the task completed.
    let record = Repository::open(&live.config)?
        .agent_task(live.task)?
        .ok_or("missing task")?;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Completed);
    assert_eq!(
        record.result,
        Some(AgentMessage::text(
            MessageRole::Agent,
            "retried log result"
        )?)
    );
    Ok(())
}

#[cfg(unix)]
fn seed_exited_local_process(
    repository: &mut Repository,
    (local, seed, ended_ms): (ma2a_core::EndpointId, u8, u64),
    start_bytes: &[u8],
) -> TestResult<ProcessId> {
    use ma2a_core::service::ProcessState;
    use ma2a_store::{NewProcess, ProcessTransition};

    let id = ProcessId::from_bytes([seed; 16]);
    repository.create_process(&NewProcess {
        id,
        binding: (local, RequestId::random()?),
        fingerprint: [seed; 32],
        start: (start_bytes, None),
        secret: [0x5a; 32],
        created_ms: 50,
    })?;
    repository.transition_process(
        id,
        ProcessTransition {
            to: ProcessState::Starting,
            reason: None,
            termination: None,
            at_ms: 51,
        },
    )?;
    repository.transition_process(
        id,
        ProcessTransition {
            to: ProcessState::Exited,
            reason: None,
            termination: Some(ma2a_core::service::Termination::Exited(0)),
            at_ms: ended_ms,
        },
    )?;
    Ok(id)
}

#[cfg(unix)]
async fn wait_local_exit(hosted: &ProcessManager, id: ProcessId) -> TestResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let record = hosted.local_record(id).await?.ok_or("missing")?;
        if record.state.is_terminal() {
            return Ok(());
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retention_pressure_skips_processes_bound_to_unconcluded_agent_instances() -> TestResult {
    use ma2a_store::MAX_RETAINED_PROCESSES_PER_CREATOR;

    // Given: an ended Process [4; 16] at ended_ms = 9 holding an unread `completed` result for
    // an unconcluded Agent instance, plus 15 newer ended standalone local Processes filling the
    // 16-Process per-creator retention limit.
    let live = Live::new().await?;
    let completed = serde_json::json!({
        "t": "state",
        "task": live.task.to_string(),
        "state": "completed",
        "message": {"role": "agent", "parts": [{"kind": "text", "text": "surviving result"}]},
    });
    let mut payload = serde_json::to_vec(&completed)?;
    payload.push(b'\n');
    write_ended_instance_log(
        &live,
        &[
            (ma2a_core::service::Channel::Output, b"\n"),
            (ma2a_core::service::Channel::Output, &payload),
        ],
    )?;
    let mut repository = Repository::open(&live.config)?;
    let local = repository.endpoint()?.ok_or("no endpoint")?.endpoint_id();
    let spec = ProcessSpec::new(Some("/bin/true".to_owned()), Vec::new(), None)?;
    let start = ProcessStart::new(spec, false, MAX_LOG_LIMIT)?;
    let start_bytes = start.to_bytes()?;
    let others = u8::try_from(MAX_RETAINED_PROCESSES_PER_CREATOR - 1)?;
    let mut eligible = Vec::new();
    for offset in 0..others {
        let id = seed_exited_local_process(
            &mut repository,
            (local, 10 + offset, 100 + u64::from(offset)),
            &start_bytes,
        )?;
        eligible.push(id);
    }
    drop(repository);

    let hosted = ProcessManager::new(
        (local, live.store.clone(), Arc::new(SystemClock)),
        (
            &live.dir,
            Some(crate::processes::ProcessHosting::in_process()),
        ),
        live.shutdown.clone(),
    );

    // When: another local Process starts before the Agent drains its oldest ended Process.
    let started = hosted
        .start_local(RequestId::random()?, start.clone())
        .await?;
    wait_local_exit(&hosted, started.id).await?;

    // Then: the oldest eligible standalone Process was archived instead of [4; 16], and
    // draining the Agent's Process recovers the original result.
    let bound_id = ProcessId::from_bytes([4; 16]);
    let bound_before = hosted
        .local_record(bound_id)
        .await?
        .ok_or("missing bound")?;
    assert!(bound_before.times.archived_ms.is_none(), "{bound_before:?}");
    let oldest_eligible = eligible.first().copied().ok_or("missing eligible")?;
    let archived_other = hosted
        .local_record(oldest_eligible)
        .await?
        .ok_or("missing other")?;
    assert!(
        archived_other.times.archived_ms.is_some(),
        "{archived_other:?}"
    );

    tokio::time::timeout(
        Duration::from_secs(5),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;
    let recovered = Repository::open(&live.config)?
        .agent_task(live.task)?
        .ok_or("missing task")?;
    assert_eq!(recovered.summary.state, AgentTaskState::Completed);
    assert_eq!(
        recovered.result,
        Some(AgentMessage::text(MessageRole::Agent, "surviving result")?)
    );

    // Once concluded, [4; 16] is eligible and the next local start archives it.
    let next = hosted.start_local(RequestId::random()?, start).await?;
    wait_local_exit(&hosted, next.id).await?;
    let bound_after = hosted
        .local_record(bound_id)
        .await?
        .ok_or("missing bound")?;
    live.shutdown.cancel();
    live.finish().await?;
    assert!(bound_after.times.archived_ms.is_some(), "{bound_after:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permanently_unusable_log_concludes_instead_of_looping_forever() -> TestResult {
    // Given: an ended instance whose log directory was replaced by a regular file.
    let live = Live::new().await?;
    write_ended_instance_log(&live, &[])?;
    let log_dir = ma2a_services::supervisor::log_directory(
        &live
            .dir
            .join("processes-v1")
            .join(ProcessId::from_bytes([4; 16]).to_string()),
    );
    std::fs::remove_dir_all(&log_dir)?;
    std::fs::write(&log_dir, b"not a directory")?;

    // When: the link follows the ended instance.
    tokio::time::timeout(
        Duration::from_secs(5),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;

    // Then: the instance concluded cleanly instead of retrying forever.
    let repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    let instance = repository
        .agent(&live.agent)?
        .and_then(|agent| agent.instance)
        .ok_or("missing instance")?;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Failed);
    assert_eq!(record.summary.reason, Some(AgentTaskReason::AgentLost));
    assert!(!instance.is_live());
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_pressure_refuses_new_start_when_every_ended_process_is_bound() -> TestResult {
    use ma2a_store::MAX_RETAINED_PROCESSES_PER_CREATOR;

    // Given: 16 retained ended local Processes, each bound to an unconcluded Agent instance.
    let live = Live::new().await?;
    write_ended_instance_log(&live, &[])?;
    let mut repository = Repository::open(&live.config)?;
    let local = repository.endpoint()?.ok_or("no endpoint")?.endpoint_id();
    let spec = ProcessSpec::new(Some("/bin/true".to_owned()), Vec::new(), None)?;
    let start = ProcessStart::new(spec, false, MAX_LOG_LIMIT)?;
    let start_bytes = start.to_bytes()?;
    let others = u8::try_from(MAX_RETAINED_PROCESSES_PER_CREATOR - 1)?;
    let mut bound_ids = vec![ProcessId::from_bytes([4; 16])];
    for offset in 0..others {
        let agent = AgentId::new(&format!("bound-{offset}"))?;
        let pid = seed_exited_local_process(
            &mut repository,
            (local, 20 + offset, 100 + u64::from(offset)),
            &start_bytes,
        )?;
        repository.define_agent(
            &AgentDefinition {
                id: agent.clone(),
                description: String::new(),
                start: start_bytes.clone(),
                tools: 0,
                max_tasks: 1,
            },
            1,
        )?;
        repository.set_agent_enabled(&agent, (true, 2))?;
        let generation = repository
            .begin_agent_instance(&agent, 3)?
            .into_value()
            .and_then(|record| record.instance)
            .ok_or("missing instance")?
            .generation;
        repository.bind_agent_process((&agent, generation), pid)?;
        bound_ids.push(pid);
    }
    drop(repository);

    let hosted = ProcessManager::new(
        (local, live.store.clone(), Arc::new(SystemClock)),
        (
            &live.dir,
            Some(crate::processes::ProcessHosting::in_process()),
        ),
        live.shutdown.clone(),
    );

    // When: another local start attempts to make room.
    let attempt = hosted.start_local(RequestId::random()?, start).await;

    // Then: it refuses with ConcurrencyExceeded and leaves every bound Process unarchived.
    assert_eq!(attempt.err(), Some(ServiceError::ConcurrencyExceeded));
    for pid in bound_ids {
        let record = hosted.local_record(pid).await?.ok_or("missing bound")?;
        assert!(record.times.archived_ms.is_none(), "{record:?}");
    }
    live.shutdown.cancel();
    live.finish().await?;
    Ok(())
}

#[cfg(unix)]
fn with_file_size_limit<T>(limit: u64, write: impl FnOnce() -> T) -> TestResult<T> {
    use rustix::process::{Resource, Signal, getrlimit, setrlimit};
    let _caught = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(
        Signal::XFSZ.as_raw(),
    ))?;
    let previous = getrlimit(Resource::Fsize);
    let mut lowered = previous;
    lowered.current = Some(limit);
    setrlimit(Resource::Fsize, lowered)?;
    let result = write();
    setrlimit(Resource::Fsize, previous)?;
    Ok(result)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_log_write_resets_agent_parser_so_cut_line_is_discarded() -> TestResult {
    use ma2a_core::service::{Channel, ProcessState, Termination};
    use ma2a_services::supervisor::{log::LogWriter, log_directory};
    use ma2a_store::{NewProcess, ProcessTransition};

    // Given: a running Agent task whose bound Process writes a JSON line split across a failed
    // log write, followed by a valid completion line.
    let live = Live::new().await?;
    let process = ProcessId::from_bytes([4; 16]);
    let mut repository = Repository::open(&live.config)?;
    let local = repository.endpoint()?.ok_or("no endpoint")?.endpoint_id();
    let spec = ProcessSpec::new(Some("/bin/true".to_owned()), Vec::new(), None)?;
    let start = ProcessStart::new(spec, true, MAX_LOG_LIMIT)?.to_bytes()?;
    let new = NewProcess {
        id: process,
        binding: (local, RequestId::random()?),
        fingerprint: [7; 32],
        start: (&start, None),
        secret: [8; 32],
        created_ms: 3,
    };
    repository.create_process(&new)?;
    for (to, termination, at_ms) in [
        (ProcessState::Starting, None, 4),
        (ProcessState::Running, None, 5),
        (ProcessState::Exited, Some(Termination::Exited(0)), 9),
    ] {
        repository.transition_process(
            process,
            ProcessTransition {
                to,
                reason: None,
                termination,
                at_ms,
            },
        )?;
    }
    drop(repository);

    let dir = live.dir.join("processes-v1").join(process.to_string());
    let mut log = LogWriter::create(&log_directory(&dir), u64::from(MAX_LOG_LIMIT))?;
    log.append(Channel::Output, b"\n")?;
    let cut_prefix = format!(
        r#"{{"t":"state","task":"{}","state":"completed","message":{{"role":"agent","parts":[{{"kind":"text","text":"should "#,
        live.task
    );
    log.append(Channel::Output, cut_prefix.as_bytes())?;
    let file_bytes = u64::try_from((5 + 1) + (5 + cut_prefix.len()))?;
    let failed = with_file_size_limit(file_bytes + 7, || log.append(Channel::Output, b"never "))?;
    assert!(failed.is_err(), "{failed:?}");
    let after_skip = format!(
        "commit\"}}]}}}}\n{{\"t\":\"state\",\"task\":\"{}\",\"state\":\"completed\",\"message\":{{\"role\":\"agent\",\"parts\":[{{\"kind\":\"text\",\"text\":\"valid after skip\"}}]}}}}\n",
        live.task
    );
    log.append(Channel::Output, after_skip.as_bytes())?;
    log.finish()?;

    // When: the link drains the instance output.
    tokio::time::timeout(
        Duration::from_secs(5),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;

    // Then: the cut line was discarded across the gap rather than spliced as "should commit", and
    // the next complete line took effect.
    let repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Completed);
    assert_eq!(
        record.result,
        Some(AgentMessage::text(MessageRole::Agent, "valid after skip")?)
    );
    Ok(())
}

fn ended_sync_failed_status_bytes(exit_code: u32, ended_ms: u64) -> Vec<u8> {
    let mut bytes = b"MA2AST1".to_vec();
    bytes.push(5);
    bytes.push(0);
    bytes.extend_from_slice(&exit_code.to_be_bytes());
    bytes.push(0);
    bytes.extend_from_slice(&ended_ms.to_be_bytes());
    bytes.push(0);
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_sync_failure_drains_readable_result_concludes_and_allows_next_generation()
-> TestResult {
    // Given: an ended instance whose durable log holds a readable completion line, and whose
    // status file records IncompleteLog::SyncFailed.
    let live = Live::new().await?;
    let completed = serde_json::json!({
        "t": "state",
        "task": live.task.to_string(),
        "state": "completed",
        "message": {
            "role": "agent",
            "parts": [{"kind": "text", "text": "sync-failed readable result"}],
        },
    });
    let mut payload = serde_json::to_vec(&completed)?;
    payload.push(b'\n');
    write_ended_instance_log(
        &live,
        &[
            (ma2a_core::service::Channel::Output, b"\n"),
            (ma2a_core::service::Channel::Output, &payload),
        ],
    )?;
    let process_dir = live
        .dir
        .join("processes-v1")
        .join(ProcessId::from_bytes([4; 16]).to_string());
    std::fs::write(
        process_dir.join("status"),
        ended_sync_failed_status_bytes(0, 9),
    )?;

    // When: the link follows the ended instance.
    tokio::time::timeout(
        Duration::from_secs(5),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;

    // Then: the readable result was applied, the instance concluded, and a new generation starts.
    let mut repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    let instance = repository
        .agent(&live.agent)?
        .and_then(|agent| agent.instance)
        .ok_or("missing instance")?;
    let next = repository
        .begin_agent_instance(&live.agent, 100)?
        .into_value()
        .and_then(|agent| agent.instance)
        .ok_or("missing next generation")?;
    let generation = live.generation;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Completed);
    assert_eq!(
        record.result,
        Some(AgentMessage::text(
            MessageRole::Agent,
            "sync-failed readable result"
        )?)
    );
    assert!(!instance.is_live());
    assert_eq!(next.generation, generation + 1);
    assert!(next.is_live());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_status_concludes_ended_instance_and_fails_unresolved_task() -> TestResult {
    // Given: an ended instance whose Process status file is malformed.
    let live = Live::new().await?;
    write_ended_instance_log(&live, &[(ma2a_core::service::Channel::Output, b"\n")])?;
    let process_dir = live
        .dir
        .join("processes-v1")
        .join(ProcessId::from_bytes([4; 16]).to_string());
    std::fs::write(process_dir.join("status"), b"corrupt-status")?;

    // When: the link follows the ended instance.
    tokio::time::timeout(
        Duration::from_secs(5),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;

    // Then: the instance concludes promptly and fails the unresolved task as agent_lost.
    let repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    let instance = repository
        .agent(&live.agent)?
        .and_then(|agent| agent.instance)
        .ok_or("missing instance")?;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Failed);
    assert_eq!(record.summary.reason, Some(AgentTaskReason::AgentLost));
    assert!(!instance.is_live());
    Ok(())
}

#[cfg(unix)]
struct RestorePermissions(PathBuf);

#[cfg(unix)]
impl Drop for RestorePermissions {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _restored = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(unix)]
async fn assert_unreadable_segment_after_non_line_batch_bounds_retries(
    channel: ma2a_core::service::Channel,
    fill: u8,
) -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    use ma2a_core::service::Channel;
    use ma2a_services::supervisor::{
        log::{LogWriter, MAX_RECORD_LEN, SEGMENT_BYTES},
        log_directory,
    };

    if rustix::process::getuid().is_root() {
        return Ok(());
    }

    // Given: an ended instance whose segment 0 holds only non-line-completing bytes on `channel`
    // past the ready cursor, followed by a permanently unreadable rotated segment 1.
    let live = Live::new().await?;
    let process = ProcessId::from_bytes([4; 16]);
    record_ended_process(&live, process)?;

    let dir = live.dir.join("processes-v1").join(process.to_string());
    let log_dir = log_directory(&dir);
    let mut log = LogWriter::create(&log_dir, u64::from(MAX_LOG_LIMIT))?;
    let mut cursor = log.append(Channel::Output, b"\n")?;
    let chunk = vec![fill; usize::try_from(MAX_RECORD_LEN)?];
    let mut segment0_file_bytes = 5_u64 + 1;
    let record_file_bytes = u64::try_from(5 + chunk.len())?;
    while segment0_file_bytes < SEGMENT_BYTES {
        cursor = log.append(channel, &chunk)?;
        segment0_file_bytes += record_file_bytes;
    }
    // One more record rotates into segment 1 starting at `cursor`.
    log.append(channel, b"tail")?;
    log.sync()?;
    let segment1 = log_dir.join(format!("{cursor:020}.seg"));
    std::fs::set_permissions(&segment1, std::fs::Permissions::from_mode(0o000))?;
    let restore = RestorePermissions(segment1);

    // When: the link follows the ended instance.
    tokio::time::timeout(
        Duration::from_secs(10),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;
    drop(restore);

    // Then: bounded retries conclude the dead instance, fail the task as agent_lost, and allow
    // a replacement generation to start.
    let mut repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    let instance = repository
        .agent(&live.agent)?
        .and_then(|agent| agent.instance)
        .ok_or("missing instance")?;
    let next = repository
        .begin_agent_instance(&live.agent, 100)?
        .into_value()
        .and_then(|agent| agent.instance)
        .ok_or("missing next generation")?;
    let generation = live.generation;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Failed);
    assert_eq!(record.summary.reason, Some(AgentTaskReason::AgentLost));
    assert!(!instance.is_live());
    assert_eq!(next.generation, generation + 1);
    assert!(next.is_live());
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permanent_segment_permission_error_bounds_terminal_drain_retries() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::getuid().is_root() {
        return Ok(());
    }

    // Given: an ended instance whose segment file stays permanently unreadable.
    let live = Live::new().await?;
    write_ended_instance_log(&live, &[(ma2a_core::service::Channel::Output, b"\n")])?;
    let segment = ma2a_services::supervisor::log_directory(
        &live
            .dir
            .join("processes-v1")
            .join(ProcessId::from_bytes([4; 16]).to_string()),
    )
    .join(format!("{:020}.seg", 0));
    std::fs::set_permissions(&segment, std::fs::Permissions::from_mode(0o000))?;
    let restore = RestorePermissions(segment);

    // When: the link follows the ended instance.
    tokio::time::timeout(
        Duration::from_secs(10),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;
    drop(restore);

    // Then: bounded retries conclude the dead instance instead of wedging forever.
    let repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    let instance = repository
        .agent(&live.agent)?
        .and_then(|agent| agent.instance)
        .ok_or("missing instance")?;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Failed);
    assert_eq!(record.summary.reason, Some(AgentTaskReason::AgentLost));
    assert!(!instance.is_live());
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stderr_batch_before_unreadable_segment_bounds_terminal_drain_retries() -> TestResult {
    assert_unreadable_segment_after_non_line_batch_bounds_retries(
        ma2a_core::service::Channel::Error,
        b'e',
    )
    .await
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_stdout_before_unreadable_segment_bounds_terminal_drain_retries() -> TestResult {
    assert_unreadable_segment_after_non_line_batch_bounds_retries(
        ma2a_core::service::Channel::Output,
        b'x',
    )
    .await
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_result_in_tail_before_unreadable_segment_is_persisted_and_concludes() -> TestResult
{
    use std::os::unix::fs::PermissionsExt as _;

    use ma2a_core::service::Channel;
    use ma2a_services::supervisor::{
        log::{LogWriter, MAX_RECORD_LEN, SEGMENT_BYTES},
        log_directory,
    };

    if rustix::process::getuid().is_root() {
        return Ok(());
    }

    // Given: an ended instance whose cursor starts within one batch of the end of segment 0,
    // with a complete task result in that tail followed by an unreadable segment 1.
    let live = Live::new().await?;
    let process = ProcessId::from_bytes([4; 16]);
    record_ended_process(&live, process)?;

    let dir = live.dir.join("processes-v1").join(process.to_string());
    let log_dir = log_directory(&dir);
    let mut log = LogWriter::create(&log_dir, u64::from(MAX_LOG_LIMIT))?;
    let mut cursor = log.append(Channel::Output, b"\n")?;
    let chunk = vec![b'e'; usize::try_from(MAX_RECORD_LEN)?];
    let mut segment0_file_bytes = 5_u64 + 1;
    let record_file_bytes = u64::try_from(5 + chunk.len())?;
    while segment0_file_bytes + record_file_bytes < SEGMENT_BYTES {
        cursor = log.append(Channel::Error, &chunk)?;
        segment0_file_bytes += record_file_bytes;
    }

    let tail_start = cursor;
    let mut repository = Repository::open(&live.config)?;
    repository.apply_agent_output(
        &AgentOutput {
            agent: live.agent.clone(),
            generation: live.generation,
            cursor: tail_start,
            at_ms: 6,
        },
        AgentOutputEffect::Ignore,
    )?;
    drop(repository);

    let completed = serde_json::json!({
        "t": "state",
        "task": live.task.to_string(),
        "state": "completed",
        "message": {
            "role": "agent",
            "parts": [{"kind": "text", "text": "tail result before unreadable segment"}],
        },
    });
    let mut payload = serde_json::to_vec(&completed)?;
    payload.push(b'\n');
    cursor = log.append(Channel::Output, &payload)?;
    segment0_file_bytes += u64::try_from(5 + payload.len())?;
    if segment0_file_bytes < SEGMENT_BYTES {
        cursor = log.append(Channel::Error, &chunk)?;
    }
    let second = cursor;
    assert!(
        second - tail_start < 262_144,
        "tail {tail_start}..{second} must fit in one terminal drain batch"
    );
    log.append(Channel::Output, b"unreadable")?;
    log.sync()?;
    let segment1 = log_dir.join(format!("{second:020}.seg"));
    assert!(segment1.exists(), "expected rotation at {second}");
    std::fs::set_permissions(&segment1, std::fs::Permissions::from_mode(0o000))?;
    let restore = RestorePermissions(segment1);

    // When: the link follows the ended instance.
    tokio::time::timeout(
        Duration::from_secs(15),
        live.manager.follow_instance(&live.agent, live.generation),
    )
    .await?;
    drop(restore);

    // Then: the result is persisted, the dead instance concludes within its retry bound, and a
    // replacement generation can start.
    let mut repository = Repository::open(&live.config)?;
    let record = repository.agent_task(live.task)?.ok_or("missing task")?;
    let instance = repository
        .agent(&live.agent)?
        .and_then(|agent| agent.instance)
        .ok_or("missing instance")?;
    let next = repository
        .begin_agent_instance(&live.agent, 100)?
        .into_value()
        .and_then(|agent| agent.instance)
        .ok_or("missing next generation")?;
    let generation = live.generation;
    live.finish().await?;
    assert_eq!(record.summary.state, AgentTaskState::Completed);
    assert_eq!(
        record.result,
        Some(AgentMessage::text(
            MessageRole::Agent,
            "tail result before unreadable segment"
        )?)
    );
    assert!(!instance.is_live());
    assert_eq!(next.generation, generation + 1);
    assert!(next.is_live());
    Ok(())
}

async fn serve_artifact_frames(
    manager: &AgentManager,
    task: AgentTaskId,
    name: &str,
) -> TestResult<Vec<ma2a_services::Frame>> {
    let (caller, host) = tokio::io::duplex(1 << 16);
    let (caller_read, _caller_write) = tokio::io::split(caller);
    let mut caller_reader = FrameReader::new(caller_read);
    let (host_read, host_write) = tokio::io::split(host);
    let (mut host_reader, mut host_writer) =
        (FrameReader::new(host_read), FrameWriter::new(host_write));
    let stop = CancellationToken::new();
    let operation = ((None, None), (task, name.to_owned()), (0, None));
    let served = async move {
        let report = manager
            .serve_artifact((operation, &stop), (&mut host_reader, &mut host_writer))
            .await;
        drop((host_reader, host_writer));
        report
    };
    let reading = async {
        let mut frames = Vec::new();
        while let Some(frame) = caller_reader.next().await? {
            frames.push(frame);
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(frames)
    };
    let (_report, frames) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(served, reading)
    })
    .await?;
    frames
}

fn record_queued_artifact(
    config: &StoreConfig,
    creator: ma2a_core::EndpointId,
    artifact: &ma2a_core::service::ArtifactRef,
) -> TestResult<AgentTaskId> {
    let now_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?;
    let agent = AgentId::new("helper")?;
    let mut repository = Repository::open(config)?;
    let spec = ProcessSpec::new(Some("/bin/true".to_owned()), Vec::new(), None)?;
    let definition = AgentDefinition {
        id: agent.clone(),
        description: String::new(),
        start: ProcessStart::new(spec, true, MAX_LOG_LIMIT)?.to_bytes()?,
        tools: AGENT_TOOLS,
        max_tasks: 1,
    };
    repository.define_agent(&definition, now_ms)?;
    repository.set_agent_enabled(&agent, (true, now_ms))?;
    let new_task = NewAgentTask {
        id: AgentTaskId::random()?,
        agent: agent.clone(),
        binding: (creator, RequestId::random()?),
        fingerprint: [6; 32],
        from_agent: None,
        input: AgentMessage::text(MessageRole::User, "work")?,
        created_ms: now_ms,
    };
    let AgentTaskCreation::Created(record) = repository.create_agent_task(&new_task)?.into_value()
    else {
        return Err("the task was not created".into());
    };
    repository.add_agent_artifact(record.summary.id, (artifact, now_ms))?;
    repository.set_agent_enabled(&agent, (false, now_ms))?;
    Ok(record.summary.id)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_artifact_succeeds_under_symlinked_state_dir_and_refuses_swapped_blobs_link()
-> TestResult {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use ma2a_core::service::{Channel, TransferResult};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _removed = std::fs::remove_dir_all(&self.0);
        }
    }

    // Given: a Runtime started with a state directory beneath a symlinked parent (as macOS
    // `/tmp` and `/var/folders` are), plus one published artifact.
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let base = std::env::temp_dir().join(format!("ma2a-f01-{}", u64::from_le_bytes(nonce)));
    let real_parent = base.join("real");
    let link_parent = base.join("link");
    std::fs::create_dir_all(&real_parent)?;
    let _cleanup = Cleanup(base.clone());
    symlink(&real_parent, &link_parent)?;
    let state_dir = link_parent.join("state");
    std::fs::create_dir(&state_dir)?;
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700))?;

    // Relative state directories are already refused at the Store boundary.
    assert!(
        crate::Runtime::start(StoreConfig::new(std::path::Path::new("relative-state")))
            .await
            .is_err()
    );

    let config = StoreConfig::new(&state_dir);
    let creator = iroh::SecretKey::generate().public().into();
    let payload = b"artifact served across symlinked state dir";
    let hash = *blake3::hash(payload).as_bytes();
    let artifact = ma2a_core::service::ArtifactRef::new(
        ("report.txt", "text/plain"),
        (u64::try_from(payload.len())?, hash),
    )?;
    let task = record_queued_artifact(&config, creator, &artifact)?;
    let agents_dir = real_parent.join("state").join("agents-v1");
    let blobs = agents_dir.join("blobs");
    std::fs::create_dir_all(&blobs)?;
    std::fs::write(blobs.join(crate::agents::convert::hex(&hash)), payload)?;

    let runtime = crate::Runtime::start(config).await?;
    let manager = runtime
        .handle()
        .agents()
        .ok_or("runtime has no AgentManager")?
        .clone();

    // When: serving the artifact remotely under the symlinked state directory, and then again
    // after swapping a symlink in at `agents-v1/blobs`.
    let frames = serve_artifact_frames(&manager, task, "report.txt").await?;
    let moved_blobs = agents_dir.join("blobs-moved");
    std::fs::rename(&blobs, &moved_blobs)?;
    symlink(&moved_blobs, &blobs)?;
    let refused_frames = serve_artifact_frames(&manager, task, "report.txt").await?;
    runtime.shutdown().await?;

    // Then: the symlinked parent state directory served the artifact byte for byte...
    assert_eq!(
        frames.first().map(ma2a_services::Frame::kind),
        Some(FrameKind::Accept),
        "expected Accept frame, got {frames:?}"
    );
    let mut received = Vec::new();
    for frame in frames
        .iter()
        .filter(|frame| frame.kind() == FrameKind::Data)
    {
        let (channel, bytes) = frame.data()?;
        assert_eq!(channel, Channel::Output);
        received.extend_from_slice(bytes);
    }
    assert_eq!(received, payload);
    let outcome = frames.last().ok_or("no outcome frame")?;
    assert_eq!(outcome.kind(), FrameKind::Outcome);
    assert_eq!(
        TransferResult::decode_outcome(outcome.payload())?.map(|result| result.size),
        Ok(u64::try_from(payload.len())?)
    );

    // ...while a symlink swapped in at `agents-v1/blobs` after startup is still refused.
    assert_eq!(
        refused_frames.first().map(ma2a_services::Frame::kind),
        Some(FrameKind::Reject)
    );
    assert_eq!(
        refused_frames.first().ok_or("no reject")?.rejection()?,
        ServiceError::SymlinkRefused
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_artifact_succeeds_under_symlinked_state_dir_and_refuses_swapped_ancestor_links()
-> TestResult {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _removed = std::fs::remove_dir_all(&self.0);
        }
    }

    // Given: a Runtime started with a state directory beneath a symlinked parent, plus one
    // published artifact.
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let base = std::env::temp_dir().join(format!("ma2a-read-walk-{}", u64::from_le_bytes(nonce)));
    let real_parent = base.join("real");
    let link_parent = base.join("link");
    std::fs::create_dir_all(&real_parent)?;
    let _cleanup = Cleanup(base.clone());
    symlink(&real_parent, &link_parent)?;
    let state_dir = link_parent.join("state");
    std::fs::create_dir(&state_dir)?;
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700))?;

    let config = StoreConfig::new(&state_dir);
    let creator = iroh::SecretKey::generate().public().into();
    let payload = b"local artifact read across canonical blob root";
    let hash = *blake3::hash(payload).as_bytes();
    let artifact = ma2a_core::service::ArtifactRef::new(
        ("report.txt", "text/plain"),
        (u64::try_from(payload.len())?, hash),
    )?;
    let task = record_queued_artifact(&config, creator, &artifact)?;
    let real_state = real_parent.join("state");
    let agents_dir = real_state.join("agents-v1");
    let blobs = agents_dir.join("blobs");
    std::fs::create_dir_all(&blobs)?;
    std::fs::write(blobs.join(crate::agents::convert::hex(&hash)), payload)?;

    let runtime = crate::Runtime::start(config).await?;
    let manager = runtime
        .handle()
        .agents()
        .ok_or("runtime has no AgentManager")?
        .clone();

    // When: reading locally under the symlinked parent state directory, then after swapping
    // `agents-v1/blobs` for a symlink, and then after swapping `agents-v1` itself for a symlink.
    let (_, (_, ok_bytes)) = manager
        .read_artifact((None, None), ((task, "report.txt"), 0))
        .await?;

    let moved_blobs = agents_dir.join("blobs-moved");
    std::fs::rename(&blobs, &moved_blobs)?;
    symlink(&moved_blobs, &blobs)?;
    let swapped_blobs = manager
        .read_artifact((None, None), ((task, "report.txt"), 0))
        .await;

    std::fs::remove_file(&blobs)?;
    std::fs::rename(&moved_blobs, &blobs)?;
    let moved_agents = real_state.join("agents-v1-moved");
    std::fs::rename(&agents_dir, &moved_agents)?;
    symlink(&moved_agents, &agents_dir)?;
    let swapped_agents = manager
        .read_artifact((None, None), ((task, "report.txt"), 0))
        .await;
    runtime.shutdown().await?;

    // Then: the canonicalized parent succeeds while any swapped link below state_dir is refused.
    assert_eq!(ok_bytes, payload);
    assert_eq!(swapped_blobs.err(), Some(ServiceError::Internal));
    assert_eq!(swapped_agents.err(), Some(ServiceError::Internal));
    Ok(())
}

#[cfg(windows)]
fn mklink_junction(link: &std::path::Path, target: &std::path::Path) -> TestResult {
    let strip = |path: &std::path::Path| -> String {
        let text = path.to_string_lossy();
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    };
    let status = std::process::Command::new("cmd.exe")
        .args(["/C", "mklink", "/J", &strip(link), &strip(target)])
        .status()?;
    if !status.success() {
        return Err(format!("mklink /J failed: {status}").into());
    }
    Ok(())
}

#[cfg(windows)]
struct JunctionStateDir {
    base: PathBuf,
    state_dir: PathBuf,
    real_state: PathBuf,
    agents_dir: PathBuf,
    blobs: PathBuf,
    task: AgentTaskId,
}

#[cfg(windows)]
impl Drop for JunctionStateDir {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.base);
    }
}

#[cfg(windows)]
fn setup_junction_state_dir(prefix: &str, payload: &[u8]) -> TestResult<JunctionStateDir> {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let base = std::env::temp_dir().join(format!("{prefix}-{}", u64::from_le_bytes(nonce)));
    let real_parent = base.join("real");
    let link_parent = base.join("link");
    std::fs::create_dir_all(&real_parent)?;
    mklink_junction(&link_parent, &real_parent)?;
    let state_dir = link_parent.join("state");
    assert!(
        !state_dir.to_string_lossy().starts_with(r"\\?\"),
        "expected drive-letter state_dir without verbatim prefix, got {}",
        state_dir.display()
    );
    std::fs::create_dir(&state_dir)?;
    ma2a_store::protect_private_directory(&state_dir, "test state directory")?;

    let config = StoreConfig::new(&state_dir);
    let creator = iroh::SecretKey::generate().public().into();
    let hash = *blake3::hash(payload).as_bytes();
    let artifact = ma2a_core::service::ArtifactRef::new(
        ("report.txt", "text/plain"),
        (u64::try_from(payload.len())?, hash),
    )?;
    let task = record_queued_artifact(&config, creator, &artifact)?;
    let real_state = real_parent.join("state");
    let agents_dir = real_state.join("agents-v1");
    let blobs = agents_dir.join("blobs");
    std::fs::create_dir_all(&blobs)?;
    std::fs::write(blobs.join(crate::agents::convert::hex(&hash)), payload)?;
    Ok(JunctionStateDir {
        base,
        state_dir,
        real_state,
        agents_dir,
        blobs,
        task,
    })
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_read_artifact_succeeds_under_junction_state_dir_and_refuses_swapped_ancestor_junctions()
-> TestResult {
    // Given: a Runtime started with a state directory beneath a directory junction, plus one
    // published artifact.
    let payload = b"local artifact read across canonical blob root on windows";
    let setup = setup_junction_state_dir("ma2a-read-win", payload)?;
    let runtime = crate::Runtime::start(StoreConfig::new(&setup.state_dir)).await?;
    let manager = runtime
        .handle()
        .agents()
        .ok_or("runtime has no AgentManager")?
        .clone();

    // When: reading locally under the junction parent, then after swapping `agents-v1/blobs` for
    // a junction, and then after swapping `agents-v1` itself for a junction.
    let (_, (_, ok_bytes)) = manager
        .read_artifact((None, None), ((setup.task, "report.txt"), 0))
        .await?;

    let moved_blobs = setup.agents_dir.join("blobs-moved");
    std::fs::rename(&setup.blobs, &moved_blobs)?;
    mklink_junction(&setup.blobs, &moved_blobs)?;
    let swapped_blobs = manager
        .read_artifact((None, None), ((setup.task, "report.txt"), 0))
        .await;

    std::fs::remove_dir(&setup.blobs)?;
    std::fs::rename(&moved_blobs, &setup.blobs)?;
    let moved_agents = setup.real_state.join("agents-v1-moved");
    std::fs::rename(&setup.agents_dir, &moved_agents)?;
    mklink_junction(&setup.agents_dir, &moved_agents)?;
    let swapped_agents = manager
        .read_artifact((None, None), ((setup.task, "report.txt"), 0))
        .await;
    runtime.shutdown().await?;

    // Then: the canonicalized parent succeeds while any swapped junction below state_dir is refused.
    assert_eq!(ok_bytes, payload);
    assert_eq!(swapped_blobs.err(), Some(ServiceError::Internal));
    assert_eq!(swapped_agents.err(), Some(ServiceError::Internal));
    Ok(())
}

#[cfg(windows)]
async fn exec_spec_output(spec: ProcessSpec) -> TestResult<(String, String)> {
    use ma2a_core::service::{Channel, ExecRequest};

    let exec_request = ExecRequest::new(spec, false, 15_000)?;
    let (caller, host) = tokio::io::duplex(1 << 16);
    let (caller_read, _caller_write) = tokio::io::split(caller);
    let mut caller_reader = FrameReader::new(caller_read);
    let (host_read, host_write) = tokio::io::split(host);
    let (mut host_reader, mut host_writer) =
        (FrameReader::new(host_read), FrameWriter::new(host_write));
    let stop = CancellationToken::new();
    let served_exec = async {
        let report =
            ma2a_services::serve_exec(exec_request, &stop, (&mut host_reader, &mut host_writer))
                .await;
        drop((host_reader, host_writer));
        report
    };
    let read_exec = async {
        let mut frames = Vec::new();
        while let Some(frame) = caller_reader.next().await? {
            frames.push(frame);
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(frames)
    };
    let (_exec_report, exec_frames) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(served_exec, read_exec)
    })
    .await?;
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    for frame in &exec_frames? {
        if frame.kind() == FrameKind::Data {
            match frame.data()? {
                (Channel::Output, chunk) => stdout_bytes.extend_from_slice(chunk),
                (Channel::Error, chunk) => stderr_bytes.extend_from_slice(chunk),
                (Channel::Input, _) => {}
            }
        }
    }
    Ok((
        String::from_utf8_lossy(&stdout_bytes).trim().to_owned(),
        String::from_utf8_lossy(&stderr_bytes).trim().to_owned(),
    ))
}

#[cfg(windows)]
fn assert_artifact_served(frames: &[ma2a_services::Frame], payload: &[u8]) -> TestResult {
    use ma2a_core::service::{Channel, TransferResult};

    assert_eq!(
        frames.first().map(ma2a_services::Frame::kind),
        Some(FrameKind::Accept),
        "expected Accept frame, got {frames:?}"
    );
    let mut received = Vec::new();
    for frame in frames
        .iter()
        .filter(|frame| frame.kind() == FrameKind::Data)
    {
        let (channel, bytes) = frame.data()?;
        assert_eq!(channel, Channel::Output);
        received.extend_from_slice(bytes);
    }
    assert_eq!(received, payload);
    let outcome = frames.last().ok_or("no outcome frame")?;
    assert_eq!(outcome.kind(), FrameKind::Outcome);
    assert_eq!(
        TransferResult::decode_outcome(outcome.payload())?.map(|result| result.size),
        Ok(u64::try_from(payload.len())?)
    );
    Ok(())
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_agent_workspace_avoids_verbatim_prefix_while_artifacts_serve_under_junction()
-> TestResult {
    // Given: a Runtime started with a drive-letter state directory beneath a directory junction,
    // plus one published artifact and one Agent that runs `cmd.exe /C cd`.
    let payload = b"artifact served across junction state dir on windows";
    let setup = setup_junction_state_dir("ma2a-f01-win", payload)?;
    let runtime = crate::Runtime::start(StoreConfig::new(&setup.state_dir)).await?;
    let manager = runtime
        .handle()
        .agents()
        .ok_or("runtime has no AgentManager")?
        .clone();

    let agent = AgentId::new("cmd-probe")?;
    let spec = crate::agents::AgentSpec {
        id: agent.clone(),
        description: String::new(),
        command: ("cmd.exe".to_owned(), vec!["/C".to_owned(), "cd".to_owned()]),
        cwd: None,
        env: Vec::new(),
        tools: 0,
        max_tasks: 1,
    };
    let ((defined, _), _) = manager.define(spec).await?;
    let expected_workspace = setup
        .state_dir
        .join("agents-v1")
        .join(agent.as_str())
        .join("workspace");
    let workspace = manager.workspace(&agent);
    super::private_dir(&workspace)?;
    let start =
        crate::agents::instance::instance_start(&defined.definition, &workspace.to_string_lossy())?;
    let start_cwd = start
        .spec()
        .cwd()
        .ok_or("instance_start omitted cwd")?
        .to_owned();
    let start_env_workspace = start
        .spec()
        .env()
        .iter()
        .find_map(|(name, value)| (name == "MA2A_AGENT_WORKSPACE").then(|| value.clone()))
        .ok_or("instance_start omitted MA2A_AGENT_WORKSPACE")?;

    // When: spawning the Agent's `cmd.exe /C cd` spec through `ma2a_services::serve_exec` (which
    // calls `ma2a_services::process::command`), and serving the artifact under the junction parent
    // (then after swapping `agents-v1/blobs` for a junction).
    let (reported_cwd, stderr_text) = exec_spec_output(start.spec().clone()).await?;
    let frames = serve_artifact_frames(&manager, setup.task, "report.txt").await?;
    let moved_blobs = setup.agents_dir.join("blobs-moved");
    std::fs::rename(&setup.blobs, &moved_blobs)?;
    mklink_junction(&setup.blobs, &moved_blobs)?;
    let refused_frames = serve_artifact_frames(&manager, setup.task, "report.txt").await?;
    runtime.shutdown().await?;

    // Then: neither cwd nor MA2A_AGENT_WORKSPACE carries a `\\?\` verbatim prefix, `cmd.exe /C cd`
    // reports the workspace instead of falling back to `C:\Windows`, and artifacts still serve
    // under the junction parent while refusing a swapped `agents-v1/blobs` junction.
    assert!(
        !start_cwd.starts_with(r"\\?\"),
        "instance_start cwd has verbatim prefix: {start_cwd:?} (env_workspace={start_env_workspace:?}, cmd.exe reported_cwd={reported_cwd:?}, stderr={stderr_text:?})"
    );
    assert_eq!(std::path::Path::new(&start_cwd), expected_workspace);
    assert!(
        !start_env_workspace.starts_with(r"\\?\"),
        "MA2A_AGENT_WORKSPACE has verbatim prefix: {start_env_workspace}"
    );
    assert_eq!(
        std::path::Path::new(&start_env_workspace),
        expected_workspace
    );
    assert!(
        !reported_cwd.starts_with(r"\\?\"),
        "cmd.exe /C cd reported verbatim path: {reported_cwd} (stderr: {stderr_text})"
    );
    assert_eq!(
        std::fs::canonicalize(&reported_cwd)?,
        std::fs::canonicalize(&expected_workspace)?,
        "cmd.exe /C cd reported {reported_cwd:?} instead of workspace {} (stderr: {stderr_text:?})",
        expected_workspace.display()
    );
    assert_artifact_served(&frames, payload)?;
    assert_eq!(
        refused_frames.first().map(ma2a_services::Frame::kind),
        Some(FrameKind::Reject)
    );
    assert_eq!(
        refused_frames.first().ok_or("no reject")?.rejection()?,
        ServiceError::SymlinkRefused
    );
    Ok(())
}
