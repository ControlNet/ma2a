//! `ListTasks`: every retained task of the route's Agent this caller may see, filtered,
//! then paged by task ID.

use ma2a_core::service::AgentTaskId;
use serde_json::{Value, json};

use super::{
    backend::Refusal,
    mapping::{self, Detail},
    methods::{detail, task_id},
    rpc::{RpcError, count, flag, optional},
    time,
    view::{self, Served},
};

/// Default page.
const DEFAULT_PAGE: usize = 50;
/// Largest page.
const MAX_PAGE: usize = 100;
/// Maximum serialized response bytes per page; at least one task is always returned.
pub(super) const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// What a listing keeps.
struct Filter<'a> {
    context: Option<&'a str>,
    status: Option<&'a str>,
    changed_after_ms: Option<u64>,
}

impl Filter<'_> {
    fn keeps(&self, task: &Value) -> bool {
        let summary = task.get("task").unwrap_or(task);
        let changed_ms = summary
            .get("changed_at_ms")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let state = summary
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        self.context
            .is_none_or(|context| task_id(summary) == context)
            && self
                .status
                .is_none_or(|status| mapping::state(state) == status)
            && self
                .changed_after_ms
                .is_none_or(|after| changed_ms >= after)
    }
}

/// Whether a task disappeared before its details or events could be read.
fn vanished(refusal: &Refusal) -> bool {
    matches!(refusal.0.as_str(), "not_found" | "unknown_task")
}

/// Most task pages read: a Runtime retains at most 256 unfinished and 1,024 finished tasks,
/// 32 to a page, so a target paging further is not believed.
const MAX_TASK_PAGES: usize = (256 + 1_024) / ma2a_core::service::MAX_TASK_PAGE + 1;

/// Every task of the route's Agent, across all pages.
async fn all(served: Served<'_>) -> Result<Vec<Value>, Refusal> {
    let (mut all, mut after) = (Vec::new(), None::<String>);
    for _ in 0..MAX_TASK_PAGES {
        let (tasks, next) = served.backend.tasks(served.route, after.as_deref()).await?;
        all.extend(tasks);
        after = next;
        if after.is_none() {
            return Ok(all);
        }
    }
    Err(Refusal::named("internal"))
}

#[cfg(test)]
async fn list(served: Served<'_>, params: &Value) -> Result<Value, RpcError> {
    list_with_budget(served, params, (&Value::Null, MAX_RESPONSE_BYTES)).await
}

pub(super) async fn list_for_request(
    served: Served<'_>,
    id: &Value,
    params: &Value,
) -> Result<Value, RpcError> {
    list_with_budget(served, params, (id, MAX_RESPONSE_BYTES)).await
}

pub(super) async fn list_with_budget(
    served: Served<'_>,
    params: &Value,
    (id, budget): (&Value, usize),
) -> Result<Value, RpcError> {
    let refused = |refusal: Refusal| RpcError::refused("ListTasks", &refusal);
    let page_size = count(params, "pageSize")?.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_PAGE).contains(&page_size) {
        return Err(RpcError::invalid_params("`pageSize` is 1 to 100"));
    }
    let changed_after_ms = match optional(params, "statusTimestampAfter")? {
        Some(at) => Some(time::parse(at).ok_or_else(|| {
            RpcError::invalid_params("`statusTimestampAfter` is an ISO 8601 UTC timestamp")
        })?),
        None => None,
    };
    let filter = Filter {
        context: optional(params, "contextId")?,
        status: optional(params, "status")?,
        changed_after_ms,
    };
    let token = optional(params, "pageToken")?;
    // A token is a task ID as listed, in lowercase: any other spelling would sort apart
    // from its task.
    if token.is_some_and(|token| AgentTaskId::parse(token).is_err()) {
        return Err(RpcError::invalid_params(
            "`pageToken` is not from this listing",
        ));
    }
    let artifacts = flag(params, "includeArtifacts")?;
    // A listing includes history only when `historyLength` asks for it.
    let detail = Detail {
        history: Some(detail(params, artifacts)?.history.unwrap_or(0)),
        artifacts,
    };
    // Every parameter is checked before any task is read.
    let all = all(served).await.map_err(refused)?;
    let matching: Vec<&Value> = all.iter().filter(|task| filter.keeps(task)).collect();
    // Tasks are listed in task ID order, so a page continues after its last ID even when
    // that task no longer matches.
    let start = token.map_or(0, |token| {
        matching
            .iter()
            .position(|task| task_id(task).as_str() > token)
            .unwrap_or(matching.len())
    });
    let envelope_bytes = serde_json::to_vec(&super::rpc::success(
        id,
        &json!({
            "tasks": [],
            "nextPageToken": "0".repeat(32),
            "pageSize": page_size,
            "totalSize": matching.len(),
        }),
    ))
    .map_or(usize::MAX, |bytes| bytes.len());
    let mut tasks = Vec::with_capacity(page_size.min(matching.len().saturating_sub(start)));
    let mut used_bytes = 0_usize;
    let mut last_id = None;
    let mut dropped = 0_usize;
    let mut visited = start;
    for summary in matching.iter().skip(start) {
        if tasks.len() >= page_size {
            break;
        }
        let id = task_id(summary);
        let Some(task) = load_task(served, (&filter, detail), (summary, &id))
            .await
            .map_err(refused)?
        else {
            dropped += 1;
            visited += 1;
            continue;
        };
        let task_bytes = serde_json::to_vec(&task).map_or(usize::MAX, |bytes| bytes.len());
        let next_used = used_bytes
            .saturating_add(task_bytes)
            .saturating_add(usize::from(!tasks.is_empty()));
        // Always include at least one task per page so oversized items still advance pagination.
        if !tasks.is_empty() && envelope_bytes.saturating_add(next_used) > budget {
            break;
        }
        used_bytes = next_used;
        visited += 1;
        last_id = Some(id);
        tasks.push(task);
    }
    let next = if visited < matching.len() {
        last_id
    } else {
        None
    };
    Ok(json!({
        "tasks": tasks,
        "nextPageToken": next.unwrap_or_default(),
        "pageSize": page_size,
        "totalSize": matching.len() - dropped,
    }))
}

/// Builds one A2A task for `ListTasks`, returning `None` if it vanished or left `filter`.
async fn load_task(
    served: Served<'_>,
    (filter, detail): (&Filter<'_>, Detail),
    (summary, id): (&Value, &str),
) -> Result<Option<Value>, Refusal> {
    if !detail.artifacts && detail.history.is_none_or(|history| history == 0) {
        let bare = Detail {
            history: Some(0),
            artifacts: false,
        };
        return Ok(Some(mapping::task(
            summary,
            (&[], mapping::Prompt::Absent, served.base),
            bare,
        )));
    }
    // History and artifacts need each task's details; recheck the filter against the
    // fetched details so no returned entry fails the filter on its displayed fields.
    let details = match served.backend.details(served.route, id).await {
        Ok(details) => details,
        Err(refusal) if vanished(&refusal) => return Ok(None),
        Err(refusal) => return Err(refusal),
    };
    if !filter.keeps(&details) {
        return Ok(None);
    }
    match view::of(served, &details, detail).await {
        Ok(task) => Ok(Some(task)),
        Err(refusal) if vanished(&refusal) => Ok(None),
        Err(refusal) => Err(refusal),
    }
}

#[cfg(all(test, unix))]
#[path = "list_budget_tests.rs"]
mod budget_tests;
#[cfg(all(test, unix))]
#[path = "list_local_tests.rs"]
mod local_tests;
#[cfg(test)]
#[path = "list_tests.rs"]
mod tests;
