//! Work — Task + Session. Per work.md.
//!
//! Task is the user-initiated unit, the rollup unit (cost / latency / audit).
//! Session is one agent's bounded execution within a Task. Sessions nest.
//! In tier-1 traffic Task == Session.

use serde::{Deserialize, Serialize};

use crate::domain::auth::IdentityId;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskLifecycle {
    Pending,
    Active,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycle {
    Provisional,
    Active,
    Idle,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub owner: IdentityId,
    pub lifecycle: TaskLifecycle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub task: TaskId,
    pub parent: Option<SessionId>,
    pub lifecycle: SessionLifecycle,
}
